//! What an installation seeds in zh-CN and a person may edit later: the name of the workspace `default`, the
//! role, speaking style and rules of the main Bot `steve` (and, beside Steve's own source, of the Bot `dev`
//! and the description of its project), and the introduction and speaking style of the default channel
//! persona. The seeding code writes [`text`] (zh-CN): models read these.
//!
//! Callers pass `is_en` (derived from the request locale at the API boundary) so a value that is
//! still unchanged from the seed is shown in English when `is_en` is true ([`shown`], [`show`])
//! and translated back to the zh-CN seed when sent back unchanged ([`stored`], [`store`]).

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{Map, Value};

pub const WORKSPACE_NAME: &str = "store.seed.workspace_name";
pub const STEVE_ROLE: &str = "store.seed.steve_role";
pub const STEVE_PERSONA: &str = "store.seed.steve_persona";
pub const STEVE_RULES: &str = "store.seed.steve_rules";
pub const DEV_ROLE: &str = "store.seed.dev_role";
pub const DEV_PERSONA: &str = "store.seed.dev_persona";
pub const DEV_RULES: &str = "store.seed.dev_rules";
pub const STEVE_PROJECT: &str = "store.seed.steve_project";
/// The default persona's role, without a person's name (addresses are resolved per audience).
pub const PERSONA_INTRO: &str = "store.seed.persona_intro";

/// The seeded texts of each field, by the object they are in.
pub const WORKSPACE: &[(&str, &[&str])] = &[("name", &[WORKSPACE_NAME])];
pub const BOT: &[(&str, &[&str])] = &[
    ("role", &[STEVE_ROLE, DEV_ROLE]),
    ("persona", &[STEVE_PERSONA, DEV_PERSONA]),
    ("rules", &[STEVE_RULES, DEV_RULES]),
];
pub const PROJECT: &[(&str, &[&str])] = &[("description", &[STEVE_PROJECT])];
/// A persona's speaking style is its Bot's when it is seeded.
pub const PERSONA: &[(&str, &[&str])] = &[
    ("intro", &[PERSONA_INTRO]),
    ("soul", &[STEVE_PERSONA, DEV_PERSONA]),
];

#[derive(Deserialize)]
struct Entry {
    zh: String,
    en: String,
}

fn catalog() -> &'static HashMap<String, Entry> {
    static CATALOG: OnceLock<HashMap<String, Entry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("seeded.json")).expect("valid seeded.json")
    })
}

fn entry(key: &str) -> &Entry {
    catalog()
        .get(key)
        .unwrap_or_else(|| panic!("unknown seeded key: {key}"))
}

/// The seed `key` as it is stored (zh-CN).
pub fn text(key: &str) -> String {
    entry(key).zh.clone()
}

/// The default persona's introduction as it is stored.
pub fn persona_intro() -> String {
    text(PERSONA_INTRO)
}

/// A stored value that is still one of `keys`' seeds, in English when `is_en` is true; `None`
/// otherwise or for anything else.
pub fn shown(stored_val: &str, keys: &[&str], is_en: bool) -> Option<String> {
    if !is_en {
        return None;
    }
    keys.iter()
        .map(|k| entry(k))
        .find(|e| e.zh == stored_val)
        .map(|e| e.en.clone())
}

/// A value from a page that matches one of `keys`' English seeds, as the zh-CN seed is stored;
/// `None` for anything else.
pub fn stored(sent: &str, keys: &[&str]) -> Option<String> {
    keys.iter()
        .map(|k| entry(k))
        .find(|e| e.en == sent)
        .map(|e| e.zh.clone())
}

/// [`shown`] over the string `fields` of `o`, in place.
pub fn show(o: &mut Map<String, Value>, fields: &[(&str, &[&str])], is_en: bool) {
    if !is_en {
        return;
    }
    for (field, keys) in fields {
        if let Some(Value::String(s)) = o.get_mut(*field)
            && let Some(x) = shown(s, keys, true)
        {
            *s = x;
        }
    }
}

/// [`stored`] over the string `fields` of `o`, in place.
pub fn store(o: &mut Map<String, Value>, fields: &[(&str, &[&str])]) {
    for (field, keys) in fields {
        if let Some(Value::String(s)) = o.get_mut(*field)
            && let Some(x) = stored(s, keys)
        {
            *s = x;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_seeded_value_reads_in_the_language_and_goes_back_as_seeded() {
        let seed = json!({
            "name": "Steve",
            "role": text(STEVE_ROLE),
            "persona": text(STEVE_PERSONA),
            "rules": text(STEVE_RULES),
        });
        let mut zh = seed.as_object().unwrap().clone();
        show(&mut zh, BOT, false);
        assert_eq!(Value::Object(zh), seed, "zh-CN is byte-identical");
        let mut shown_en = seed.as_object().unwrap().clone();
        show(&mut shown_en, BOT, true);
        assert_eq!(shown_en["name"], "Steve");
        assert_eq!(
            shown_en["role"],
            "Your assistant: understands requests, hands out work, reports back"
        );
        assert!(!shown_en["rules"].as_str().unwrap().contains('。'));
        let mut back = shown_en.clone();
        store(&mut back, BOT);
        assert_eq!(Value::Object(back), seed);
    }

    #[test]
    fn an_edited_value_is_left_as_written() {
        for v in ["我的助手", "My helper", "你的助手：理解需求、分派、汇报。"] {
            assert_eq!(shown(v, &[STEVE_ROLE], true), None);
            assert_eq!(stored(v, &[STEVE_ROLE]), None);
        }
    }

    #[test]
    fn the_persona_intro_does_not_freeze_a_persons_name() {
        let zh = persona_intro();
        assert_eq!(zh, "我是 Steve，负责接收和分派事情。");
        let e = shown(&zh, &[PERSONA_INTRO], true).unwrap();
        assert_eq!(e, "I'm Steve; I take in and hand out work.");
        assert_eq!(stored(&e, &[PERSONA_INTRO]).as_deref(), Some(zh.as_str()));
        assert_eq!(shown(&zh, &[PERSONA_INTRO], false), None);
    }

    #[test]
    fn the_seeds_are_what_installations_have() {
        assert_eq!(text(WORKSPACE_NAME), "个人");
        assert_eq!(text(STEVE_ROLE), "你的助手：理解需求、分派、汇报");
        assert_eq!(text(DEV_PERSONA), "直接、话少");
        assert_eq!(
            text(STEVE_PROJECT),
            "Steve 自己的代码：Rust Hub、Web 界面、发布与运维脚本"
        );
    }
}
