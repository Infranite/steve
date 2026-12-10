//! Persona bindings: which persona speaks for a bot account
//! (`space_id = ''`, the account default) and, optionally, in one space. The effective persona of a
//! space = space binding ?? account default ?? the workspace's default persona “Steve”.
//!
//! Accounts of your own (`mode=self`) never use a persona: you speak as yourself, so they have no
//! rows here and setting one is `400`.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use steve_modules::ApiError;
use steve_store::base::Viewer;
use steve_store::channel_personas::bindings as repo;
use steve_store::channel_spaces::{account_settings, rows};
use steve_store::connections::{self, lifecycle};
use steve_store::{Read, W};

use crate::ChannelResult;
use crate::personas::{self, PersonaRow, UsedAccount, UsedBy, UsedSpace};
use crate::spaces::{Mode, SpaceRow};

/// `400` for a persona on an account of your own (PATCH /channels and PATCH /spaces).
pub const SELF_NO_PERSONA: &str = "以你本人接入的账号用你自己的身份说话，不能设对外身份";

/// The account behind a connection and the connection's mode: `channel_settings.mode`, or — before
/// the settings exist — `self` when the account belongs to a user's own contact (like the inbound
/// pipeline decides).
pub fn connection_account(
    r: &mut impl Read,
    ws: &str,
    conn: &str,
) -> ChannelResult<(String, Mode)> {
    let source = connections::Connections::new(r)
        .source(ws, conn)?
        .ok_or_else(|| ApiError::not_found("连接"))?;
    let stored = account_settings::channel_mode(r, ws, conn)?;
    let mode = match stored.as_deref() {
        Some(_) => account_settings::resolve_mode(stored.as_deref(), false),
        None => {
            let is_personal = lifecycle::personal_user(r, ws, conn)?.is_some();
            account_settings::resolve_mode(None, is_personal)
        }
    };
    Ok((source.account_id, mode))
}

/// The live persona bound at `(account, space)` (`space = ""` for the account default).
fn bound(
    r: &mut impl Read,
    ws: &str,
    account: &str,
    space: &str,
) -> ChannelResult<Option<PersonaRow>> {
    let Some(id) = repo::bound_id(r, ws, account, space)? else {
        return Ok(None);
    };
    Ok(personas::get(r, &id)?.filter(|p| !p.deleted))
}

/// Where an effective persona comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Bound to this space on its own.
    Space,
    /// The account's default.
    Account,
    /// Nothing bound: the workspace's default persona.
    Default,
}

/// The persona that speaks in a space.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub persona: PersonaRow,
    pub source: Source,
}

impl Effective {
    /// `Space.persona.inherited`: not bound to the space itself.
    pub fn inherited(&self) -> bool {
        self.source != Source::Space
    }
}

/// The effective persona of a space. `None` for spaces of your own accounts, or when the
/// workspace has no default persona yet (no Bot to seed it with).
pub fn effective(r: &mut impl Read, space: &SpaceRow) -> ChannelResult<Option<Effective>> {
    // disconnected: nobody speaks there any more
    if space.connection_id.is_empty() {
        return Ok(None);
    }
    let ws = &space.workspace_id;
    let (account, mode) = connection_account(r, ws, &space.connection_id)?;
    if mode == Mode::Own {
        return Ok(None);
    }
    if let Some(p) = bound(r, ws, &account, &space.id)? {
        return Ok(Some(Effective {
            persona: p,
            source: Source::Space,
        }));
    }
    account_effective(r, ws, &account)
}

fn account_effective(
    r: &mut impl Read,
    ws: &str,
    account: &str,
) -> ChannelResult<Option<Effective>> {
    if let Some(p) = bound(r, ws, account, "")? {
        return Ok(Some(Effective {
            persona: p,
            source: Source::Account,
        }));
    }
    Ok(personas::default_persona(r, ws)?.map(|p| Effective {
        persona: p,
        source: Source::Default,
    }))
}

/// `{id, name}` of a persona as shown on accounts; `inherited` only on spaces.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PersonaRef {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherited: Option<bool>,
}

/// `Space.persona`: `{id, name, inherited}`, `null` for your own accounts.
pub fn space_persona(r: &mut impl Read, space: &SpaceRow) -> ChannelResult<Option<PersonaRef>> {
    Ok(effective(r, space)?.map(|e| PersonaRef {
        inherited: Some(e.inherited()),
        id: e.persona.id,
        name: e.persona.name,
    }))
}

/// `ChannelAccount.persona`: the account's default persona, `null` for your own accounts.
pub fn account_persona(
    r: &mut impl Read,
    ws: &str,
    conn: &str,
) -> ChannelResult<Option<PersonaRef>> {
    let (account, mode) = connection_account(r, ws, conn)?;
    if mode == Mode::Own {
        return Ok(None);
    }
    Ok(account_effective(r, ws, &account)?.map(|e| PersonaRef {
        id: e.persona.id,
        name: e.persona.name,
        inherited: None,
    }))
}

/// The persona bound to the space itself (not inherited), for revisions.
pub fn space_binding(r: &mut impl Read, space: &SpaceRow) -> ChannelResult<Option<String>> {
    if space.connection_id.is_empty() {
        return Ok(None);
    }
    let (account, _) = connection_account(r, &space.workspace_id, &space.connection_id)?;
    Ok(bound(r, &space.workspace_id, &account, &space.id)?.map(|p| p.id))
}

/// Sets (`Some`) or clears (`None` = follow the account) the space's own persona. Your own
/// accounts' spaces → `400`; the persona must be a live one of this workspace. Publishes `space`.
/// The caller writes the space's revision.
pub fn set_space(
    w: &mut W<'_>,
    space: &SpaceRow,
    persona: Option<&str>,
    now: i64,
) -> ChannelResult<()> {
    let ws = &space.workspace_id;
    let (account, mode) = connection_account(w, ws, &space.connection_id)?;
    if let Some(persona) = persona {
        if mode == Mode::Own {
            return Err(ApiError::rule(steve_i18n::t!(
                "channels.error.self_no_persona"
            )));
        }
        personas::own(w, ws, persona)?;
    }
    match persona {
        Some(persona) => repo::bind(w, ws, &account, &space.id, persona, now)?,
        None => repo::clear(w, ws, &account, &space.id)?,
    }
    w.emit(steve_types::ChannelsEvent::Space {
        id: space.id.clone().into(),
        ws: ws.clone().into(),
        kind: steve_types::SpaceEventKind::Config,
    });
    Ok(())
}

/// Sets a bot account's default persona (`POST /channels`, `PATCH /channels/:id` with
/// `persona_id`). Your own accounts → `400`. Seeds the default persona if needed. Publishes
/// `channel`; the caller writes the channel's revision.
pub fn set_account_default(
    w: &mut W<'_>,
    viewer: &Viewer,
    conn: &str,
    persona: &str,
    now: i64,
) -> ChannelResult<()> {
    let ws = &viewer.ws;
    let (account, mode) = connection_account(w, ws, conn)?;
    if mode == Mode::Own {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.self_no_persona"
        )));
    }
    personas::own(w, ws, persona)?;
    personas::ensure_default(w, ws, now)?;
    repo::bind(w, ws, &account, "", persona, now)?;
    w.emit(steve_types::ChannelsEvent::Channel {
        id: conn.into(),
        ws: ws.clone().into(),
    });
    Ok(())
}

fn used_by_map(
    r: &mut impl Read,
    account_ws: &str,
    space_ws: &str,
    viewer: &Viewer,
    personas: &[PersonaRow],
    space_personas_override: Option<&[PersonaRow]>,
) -> ChannelResult<HashMap<String, UsedBy>> {
    let mut out: HashMap<String, UsedBy> = personas
        .iter()
        .map(|p| (p.id.clone(), UsedBy::default()))
        .collect();
    if personas.is_empty() {
        return Ok(out);
    }

    let has_acct_bots = account_settings::has_any_bot_connection(r, account_ws)?;
    let has_space_bots = if space_ws == account_ws {
        has_acct_bots
    } else {
        account_settings::has_any_bot_connection(r, space_ws)?
    };
    if !has_acct_bots && !has_space_bots {
        return Ok(out);
    }

    let account_live_ids: HashSet<&str> = personas.iter().map(|p| p.id.as_str()).collect();
    let account_default_id: Option<&str> = personas
        .iter()
        .find(|p| p.is_default)
        .map(|p| p.id.as_str());

    let space_personas = space_personas_override.unwrap_or(personas);
    let space_live_ids: HashSet<&str> = space_personas.iter().map(|p| p.id.as_str()).collect();
    let space_default_id: Option<&str> = space_personas
        .iter()
        .find(|p| p.is_default)
        .map(|p| p.id.as_str());

    let acct_bindings = if has_acct_bots {
        Some(repo::list_map(r, account_ws)?)
    } else {
        None
    };
    let space_bindings_owned = if has_space_bots && space_ws != account_ws {
        Some(repo::list_map(r, space_ws)?)
    } else {
        None
    };
    let space_bindings = if space_ws == account_ws {
        acct_bindings.as_ref()
    } else {
        space_bindings_owned.as_ref()
    };

    let resolve_account = |bindings: &HashMap<String, HashMap<String, String>>,
                           live_ids: &HashSet<&str>,
                           default_id: Option<&str>,
                           account: &str|
     -> Option<String> {
        match bindings.get(account).and_then(|m| m.get("")) {
            Some(id) if live_ids.contains(id.as_str()) => Some(id.clone()),
            _ => default_id.map(str::to_owned),
        }
    };

    let mut conn_account_cache: HashMap<String, (String, Mode)> = HashMap::new();
    if let Some(acct_bindings) = acct_bindings.as_ref() {
        let bot_rows = account_settings::visible_bot_accounts(r, account_ws, viewer)?;
        for bot in bot_rows {
            if space_ws == account_ws {
                conn_account_cache
                    .entry(bot.connection_id)
                    .or_insert_with(|| (bot.account_id.clone(), Mode::Bot));
            }
            if let Some(pid) = resolve_account(
                acct_bindings,
                &account_live_ids,
                account_default_id,
                &bot.account_id,
            ) && let Some(bucket) = out.get_mut(&pid)
            {
                bucket.accounts.push(UsedAccount {
                    account_id: bot.account_id,
                    name: if bot.display_name.is_empty() {
                        bot.handle_display
                    } else {
                        bot.display_name
                    },
                });
            }
        }
    }

    if let Some(space_bindings) = space_bindings {
        for s in rows::list_active_voices(r, space_ws)? {
            if s.connection_id.is_empty() {
                continue;
            }
            let (account, mode) = match conn_account_cache.get(&s.connection_id) {
                Some(entry) => entry.clone(),
                None => {
                    let entry = connection_account(r, space_ws, &s.connection_id)?;
                    conn_account_cache.insert(s.connection_id.clone(), entry.clone());
                    entry
                }
            };
            if mode == Mode::Own {
                continue;
            }
            let (pid, own) = match space_bindings.get(&account).and_then(|m| m.get(&s.id)) {
                Some(id) if space_live_ids.contains(id.as_str()) => (Some(id.clone()), true),
                _ => (
                    resolve_account(space_bindings, &space_live_ids, space_default_id, &account),
                    false,
                ),
            };
            if let Some(pid) = pid
                && let Some(bucket) = out.get_mut(&pid)
            {
                bucket.spaces.push(UsedSpace {
                    own,
                    id: s.id,
                    name: s.name,
                });
            }
        }
    }

    Ok(out)
}

/// Batched `Persona.used_by` for every live persona in the workspace: loads bot connections,
/// visible accounts, active space voices, and persona bindings in fixed O(1) queries.
pub fn used_by_all(
    r: &mut impl Read,
    viewer: &Viewer,
    personas: &[PersonaRow],
) -> ChannelResult<HashMap<String, UsedBy>> {
    used_by_map(r, &viewer.ws, &viewer.ws, viewer, personas, None)
}

/// `Persona.used_by`: bot accounts whose default it is (for the default persona also those with
/// no default bound), and the active spaces the viewer sees where it speaks.
pub fn used_by(r: &mut impl Read, viewer: &Viewer, p: &PersonaRow) -> ChannelResult<UsedBy> {
    if p.deleted {
        return Ok(UsedBy::default());
    }
    let account_personas = personas::list(r, &p.workspace_id)?;
    let space_personas = if p.workspace_id != viewer.ws {
        Some(personas::list(r, &viewer.ws)?)
    } else {
        None
    };
    let mut all = used_by_map(
        r,
        &p.workspace_id,
        &viewer.ws,
        viewer,
        &account_personas,
        space_personas.as_deref(),
    )?;
    Ok(all.remove(&p.id).unwrap_or_default())
}
