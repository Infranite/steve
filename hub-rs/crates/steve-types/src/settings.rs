//! Workspace settings schema: single source of truth shared by `steve-core`, `steve-hub`,
//! and generated TypeScript bindings (`web/src/gen/settings-schema.ts`).

use std::fmt;
use std::sync::LazyLock;

use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const RAW_SCHEMA: &str = include_str!("workspace_settings.json");

/// Value labels in declaration order, serialized as a JSON object map.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingLabels(pub Vec<(String, String)>);

impl SettingLabels {
    pub fn entries(&self) -> &[(String, String)] {
        &self.0
    }

    pub fn get(&self, value: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == value)
            .map(|(_, v)| v.as_str())
    }
}

impl Serialize for SettingLabels {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for SettingLabels {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;
        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = SettingLabels;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of setting values to display labels")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((k, v)) = access.next_entry::<String, String>()? {
                    entries.push((k, v));
                }
                Ok(SettingLabels(entries))
            }
        }
        deserializer.deserialize_map(EntriesVisitor)
    }
}

/// Storage scope of a setting in `workspace_settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingScope {
    #[default]
    Workspace,
    Member,
}

/// Who may modify a setting. `Member`: any workspace member (member-scoped keys apply to themselves only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingEditor {
    Member,
    WorkspaceOwner,
}

/// Key for per-member away summary threshold in [`WorkspaceSettingsSchema`].
pub const AWAY_HOURS_KEY: &str = "awayH";
/// Default value for [`AWAY_HOURS_KEY`] when a member has not configured an override.
pub const AWAY_HOURS_DEFAULT: &str = "4";
/// Key for workspace Feishu auto-poll quiet hours in [`WorkspaceSettingsSchema`].
pub const QUIET_HOURS_KEY: &str = "quiet";
/// Stored code value that disables Feishu auto-poll quiet hours.
pub const QUIET_HOURS_OFF: &str = "off";
/// Default value for [`QUIET_HOURS_KEY`] when unset or unrecognized.
pub const QUIET_HOURS_DEFAULT: &str = "23:00 – 08:00";

/// One workspace setting's contract: key, allowed values, default, and optional value labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingSpec {
    pub key: String,
    pub label: String,
    pub values: Vec<String>,
    pub def: String,
    pub live: bool,
    #[serde(default)]
    pub scope: SettingScope,
    pub editor: SettingEditor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<SettingLabels>,
}

impl SettingSpec {
    /// Display label for `value`, or `value` itself when no override label exists.
    pub fn label_of<'a>(&'a self, value: &'a str) -> &'a str {
        self.labels
            .as_ref()
            .and_then(|l| l.get(value))
            .unwrap_or(value)
    }

    /// Whether `value` is allowed for this setting.
    pub fn allows(&self, value: &str) -> bool {
        self.values.iter().any(|v| v == value)
    }
}

/// Complete workspace settings schema grouped by category, in wire order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSettingsSchema {
    pub general: Vec<SettingSpec>,
    pub items: Vec<SettingSpec>,
    pub myconn: Vec<SettingSpec>,
    pub look: Vec<SettingSpec>,
    pub data: Vec<SettingSpec>,
}

impl WorkspaceSettingsSchema {
    pub fn categories(&self) -> [(&'static str, &[SettingSpec]); 5] {
        [
            ("general", &self.general),
            ("items", &self.items),
            ("myconn", &self.myconn),
            ("look", &self.look),
            ("data", &self.data),
        ]
    }

    pub fn category(&self, name: &str) -> Option<&[SettingSpec]> {
        match name {
            "general" => Some(&self.general),
            "items" => Some(&self.items),
            "myconn" => Some(&self.myconn),
            "look" => Some(&self.look),
            "data" => Some(&self.data),
            _ => None,
        }
    }

    /// Look up one setting spec by key inside this schema.
    pub fn find(&self, key: &str) -> Option<&SettingSpec> {
        self.categories()
            .into_iter()
            .flat_map(|(_, specs)| specs.iter())
            .find(|spec| spec.key == key)
    }

    /// Whether `value` is allowed for workspace setting `key` inside this schema.
    pub fn allowed(&self, key: &str, value: &str) -> bool {
        self.find(key).is_some_and(|spec| spec.allows(value))
    }

    /// Whether `key` is stored per `(workspace_id, user_id)` member inside this schema.
    pub fn is_member_scoped(&self, key: &str) -> bool {
        self.find(key)
            .is_some_and(|spec| spec.scope == SettingScope::Member)
    }

    /// Whether changing `key` requires a workspace owner (`workspace_members.role == "owner"`).
    pub fn requires_workspace_owner(&self, key: &str) -> bool {
        self.find(key)
            .is_some_and(|spec| spec.editor == SettingEditor::WorkspaceOwner)
    }
}

static SCHEMA: LazyLock<WorkspaceSettingsSchema> = LazyLock::new(|| {
    serde_json::from_str(RAW_SCHEMA).expect("valid embedded workspace_settings.json")
});

static SCHEMA_JSON: LazyLock<String> =
    LazyLock::new(|| serde_json::to_string(&*SCHEMA).expect("serialize workspace settings schema"));

static ALL_SPECS: LazyLock<Vec<SettingSpec>> = LazyLock::new(|| {
    SCHEMA
        .categories()
        .into_iter()
        .flat_map(|(_, specs)| specs.iter().cloned())
        .collect()
});

/// Parsed workspace settings schema.
pub fn schema() -> &'static WorkspaceSettingsSchema {
    &SCHEMA
}

/// Compact JSON served by `GET /api/settings/schema`.
pub fn schema_json() -> &'static str {
    &SCHEMA_JSON
}

/// All setting specs flattened in schema order.
pub fn specs() -> &'static [SettingSpec] {
    &ALL_SPECS
}

/// Specs of one category (`general | items | myconn | look | data`).
pub fn category(name: &str) -> Option<&'static [SettingSpec]> {
    SCHEMA.category(name)
}

/// Look up one setting spec by key.
pub fn find(key: &str) -> Option<&'static SettingSpec> {
    ALL_SPECS.iter().find(|spec| spec.key == key)
}

/// Whether `value` is allowed for workspace setting `key`.
pub fn allowed(key: &str, value: &str) -> bool {
    find(key).is_some_and(|spec| spec.allows(value))
}

/// Whether `key` is stored per `(workspace_id, user_id)` member instead of workspace-wide.
pub fn is_member_scoped(key: &str) -> bool {
    find(key).is_some_and(|spec| spec.scope == SettingScope::Member)
}

/// Whether changing `key` requires a workspace owner (`workspace_members.role == "owner"`).
pub fn requires_workspace_owner(key: &str) -> bool {
    find(key).is_some_and(|spec| spec.editor == SettingEditor::WorkspaceOwner)
}

/// `(key, def)` pairs in schema order.
pub fn defaults() -> impl Iterator<Item = (&'static str, &'static str)> {
    ALL_SPECS
        .iter()
        .map(|spec| (spec.key.as_str(), spec.def.as_str()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn schema_is_well_formed_and_round_trips() {
        assert_eq!(specs().len(), 11);
        assert_eq!(category("look"), Some(&[][..]));
        let mut keys = BTreeSet::new();
        for spec in specs() {
            assert!(keys.insert(&spec.key), "duplicate setting key {}", spec.key);
            assert!(
                spec.allows(&spec.def),
                "default {:?} of {} must be in values {:?}",
                spec.def,
                spec.key,
                spec.values
            );
            assert!(
                !(spec.scope == SettingScope::Member
                    && spec.editor == SettingEditor::WorkspaceOwner),
                "setting {} cannot combine member scope with workspace_owner editor",
                spec.key
            );
        }
        assert!(find("reduceMotion").is_none());
        assert!(!allowed("reduceMotion", "开"));
        assert!(!allowed("reduceMotion", "关"));
        assert!(find("lang").is_none());
        assert!(find("home").is_none());
        assert!(!allowed("lang", "简体中文"));
        assert!(!allowed("lang", "English"));
        assert!(!allowed("home", "对话"));
        assert!(!allowed("home", "待处理"));
        assert!(!allowed("home", "事项"));
        assert!(!allowed("tz", "UTC"));
        assert!(!allowed("tz", "Mars/Base"));
        assert!(allowed("noExecutor", "ask"));
        assert!(allowed("noExecutor", "steve"));
        assert!(!allowed("noExecutor", "auto"));
        assert!(allowed("quotaAutoHandoff", "on"));
        assert!(allowed("quotaAutoHandoff", "off"));
        assert!(!allowed("quotaAutoHandoff", "maybe"));
        assert!(allowed("quotaWaitMinutes", "0"));
        assert!(allowed("quotaWaitMinutes", "15"));
        assert!(!allowed("quotaWaitMinutes", "7"));
        assert!(!allowed("fontSize", "大"));
        assert!(!allowed("fontSize", "标准"));
        assert!(!allowed("handoff", "70"));
        assert!(!allowed("handoff", "80"));
        assert!(!allowed("nope", "x"));
        assert!(is_member_scoped(AWAY_HOURS_KEY));
        assert!(!is_member_scoped("archDays"));
        assert!(!is_member_scoped("nope"));
        assert!(requires_workspace_owner("quiet"));
        assert!(requires_workspace_owner("noExecutor"));
        assert!(!requires_workspace_owner("archDays"));
        assert!(!requires_workspace_owner(AWAY_HOURS_KEY));
        assert!(!requires_workspace_owner("nope"));
        assert_eq!(
            find(QUIET_HOURS_KEY).map(|spec| spec.def.as_str()),
            Some(QUIET_HOURS_DEFAULT)
        );
        assert_eq!(
            find(AWAY_HOURS_KEY).map(|spec| spec.def.as_str()),
            Some(AWAY_HOURS_DEFAULT)
        );

        let mut extended = schema().clone();
        extended.items.push(SettingSpec {
            key: "customGuard".into(),
            label: "Custom guard".into(),
            values: vec!["off".into(), "on".into()],
            def: "off".into(),
            live: true,
            scope: SettingScope::Workspace,
            editor: SettingEditor::WorkspaceOwner,
            labels: None,
        });
        assert!(extended.requires_workspace_owner("customGuard"));
        assert!(!requires_workspace_owner("customGuard"));

        assert!(category("notify").is_none());
        let myconn = category("myconn").expect("myconn category");
        assert_eq!(myconn.len(), 1);
        assert_eq!(myconn[0].key, "quiet");
        assert_eq!(myconn[0].label, "飞书自动拉取的安静时段");

        let parsed: WorkspaceSettingsSchema =
            serde_json::from_str(schema_json()).expect("reparse schema_json");
        assert_eq!(parsed, *schema());
        assert_eq!(serde_json::to_string(&parsed).unwrap(), schema_json());
    }

    #[test]
    fn setting_spec_rejects_missing_editor_and_quiet_stores_off_code() {
        let missing_editor = r#"{
            "key": "noEditor",
            "label": "No Editor",
            "values": ["a", "b"],
            "def": "a",
            "live": true
        }"#;
        let res = serde_json::from_str::<SettingSpec>(missing_editor);
        assert!(
            res.is_err(),
            "SettingSpec must require explicit `editor` instead of defaulting: {res:?}"
        );
        assert!(
            allowed("quiet", "off"),
            "quiet must accept ASCII code `off`"
        );
        assert!(
            !allowed("quiet", "关闭"),
            "quiet must reject UI Chinese literal `关闭`"
        );
    }
}
