//! Paired Nodes (N2): pairing codes kept only as their sha256, the Node's public key, its state and
//! the generation that fences its connections. Every write takes the caller's transaction.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::{Result, W};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NodeRow {
    pub node_id: String,
    pub owner: String,
    pub name: String,
    #[serde(skip)]
    pub pubkey: Vec<u8>,
    pub fingerprint: String,
    pub state: String,
    pub generation: i64,
    pub incarnation: Option<i64>,
    pub local: bool,
    pub created: i64,
    pub last_seen: Option<i64>,
    pub revoked_at: Option<i64>,
    pub revoked_by: Option<String>,
    /// How many sessions it runs at once, as its owner set it ([`crate::runtime::session_room_on`]).
    pub max_sessions: i64,
    /// Whether its owner's sessions load the owner's personal harness configuration on this
    /// machine ([`set_owner_context`]); `None` follows the Hub's default ([`owner_context_default`]).
    pub owner_context: Option<bool>,
    /// `auto` | `notify` | `off`, as its owner set it; `None`: the Hub's default
    /// ([`upgrade_default`]).
    pub upgrade_policy: Option<String>,
    /// What its machine is, as it last said (`node.host`, JSON).
    #[serde(skip)]
    pub host: Option<String>,
    /// How its latest link reached the Hub (JSON; [`set_link`]).
    #[serde(skip)]
    pub link: Option<String>,
}

const COLS: &str = "node_id,owner,name,pubkey,fingerprint,state,generation,incarnation,local,created,last_seen,revoked_at,revoked_by,max_sessions,owner_context,upgrade_policy,host,link";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<NodeRow> {
    Ok(NodeRow {
        node_id: r.get(0)?,
        owner: r.get(1)?,
        name: r.get(2)?,
        pubkey: r.get(3)?,
        fingerprint: r.get(4)?,
        state: r.get(5)?,
        generation: r.get(6)?,
        incarnation: r.get(7)?,
        local: r.get::<_, i64>(8)? != 0,
        created: r.get(9)?,
        last_seen: r.get(10)?,
        revoked_at: r.get(11)?,
        revoked_by: r.get(12)?,
        max_sessions: r.get(13)?,
        owner_context: r.get::<_, Option<i64>>(14)?.map(|v| v != 0),
        upgrade_policy: r.get(15)?,
        host: r.get(16)?,
        link: r.get(17)?,
    })
}

/// Tells whoever shows `node_id` that it changed (G5: `{type:"node", id, user}`, to its owner), after
/// the commit. Nothing for a Node that is not there.
pub fn changed(tx: &mut W<'_>, node_id: &str) -> Result<()> {
    let owner: Option<String> = tx
        .conn
        .query_row("SELECT owner FROM nodes WHERE node_id=?", [node_id], |r| {
            r.get(0)
        })
        .optional()?;
    if let Some(user) = owner {
        tx.emit(steve_types::DomainEvent::from(
            steve_types::DevicesEvent::Node {
                id: node_id.into(),
                user: user.into(),
            },
        ));
    }
    Ok(())
}

/// `true` (and the Node's owner told, [`changed`]) when `n` rows were written.
fn told(tx: &mut W<'_>, node_id: &str, n: usize) -> Result<bool> {
    if n == 1 {
        changed(tx, node_id)?;
    }
    Ok(n == 1)
}

/// A one-time code for `created_by`, valid until `expires`.
pub fn create_pairing(
    tx: &mut W<'_>,
    code_hash: &str,
    created_by: &str,
    now: i64,
    expires: i64,
) -> Result<()> {
    create_pairing_as(tx, code_hash, created_by, now, expires, false)
}

/// `confirmed`: the Node this code pairs is active at once (the Hub's own remote install, which
/// its owner authorised), not pending until the fingerprint is confirmed.
pub fn create_pairing_as(
    tx: &mut W<'_>,
    code_hash: &str,
    created_by: &str,
    now: i64,
    expires: i64,
    confirmed: bool,
) -> Result<()> {
    tx.conn.execute(
        "INSERT INTO node_pairings(code_hash,created_by,created,expires,confirmed) VALUES (?,?,?,?,?)",
        params![code_hash, created_by, now, expires, confirmed],
    )?;
    Ok(())
}

pub struct NewNode<'a> {
    pub node_id: &'a str,
    pub name: &'a str,
    pub pubkey: &'a [u8; 32],
    pub fingerprint: &'a str,
}

/// Claims a code and registers the Node as `pending` (`active` for a code made `confirmed`), owned
/// by whoever made the code. One atomic update: a wrong, used or expired code all give `None`, and
/// two claims of one code never both win.
pub fn claim_pairing(
    tx: &mut W<'_>,
    code_hash: &str,
    n: &NewNode<'_>,
    now: i64,
) -> Result<Option<String>> {
    let claimed: Option<(String, bool)> = tx.conn
        .query_row(
            "UPDATE node_pairings SET claimed_at=?1, node_id=?2
             WHERE code_hash=?3 AND claimed_at IS NULL AND expires>?1 RETURNING created_by, confirmed",
            params![now, n.node_id, code_hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((owner, confirmed)) = claimed else {
        return Ok(None);
    };
    let state = if confirmed { "active" } else { "pending" };
    tx.conn.execute(
        "INSERT INTO nodes(node_id,owner,name,pubkey,fingerprint,state,created) VALUES (?,?,?,?,?,?,?)",
        params![n.node_id, owner, n.name, &n.pubkey[..], n.fingerprint, state, now],
    )?;
    changed(tx, n.node_id)?;
    Ok(Some(owner))
}

/// `from` → `to` for the owner's Node (confirm: pending → active, pause, resume).
pub fn set_state(tx: &mut W<'_>, node_id: &str, owner: &str, from: &str, to: &str) -> Result<bool> {
    let n = tx.conn.execute(
        "UPDATE nodes SET state=?4 WHERE node_id=?1 AND owner=?2 AND state=?3",
        params![node_id, owner, from, to],
    )?;
    told(tx, node_id, n)
}

/// Revoked for good, and the generation moves on so that no live link of it may act again.
pub fn revoke(tx: &mut W<'_>, node_id: &str, owner: &str, now: i64) -> Result<bool> {
    let n = tx.conn.execute(
        "UPDATE nodes SET state='revoked', revoked_at=?3, revoked_by=?2, generation=generation+1
         WHERE node_id=?1 AND owner=?2 AND state!='revoked'",
        params![node_id, owner, now],
    )?;
    told(tx, node_id, n)
}

pub fn rename(tx: &mut W<'_>, node_id: &str, owner: &str, name: &str) -> Result<bool> {
    let n = tx.conn.execute(
        "UPDATE nodes SET name=?3 WHERE node_id=?1 AND owner=?2",
        params![node_id, owner, name],
    )?;
    told(tx, node_id, n)
}

/// The owner sets how many sessions their Node runs at once (1 to
/// [`crate::runtime::SESSIONS_MAX`]). False: not theirs, or out of range.
pub fn set_max_sessions(tx: &mut W<'_>, node_id: &str, owner: &str, n: i64) -> Result<bool> {
    if !(1..=crate::runtime::SESSIONS_MAX).contains(&n) {
        return Ok(false);
    }
    let n = tx.conn.execute(
        "UPDATE nodes SET max_sessions=?3 WHERE node_id=?1 AND owner=?2 AND local=0 AND state!='revoked'",
        params![node_id, owner, n],
    )?;
    told(tx, node_id, n)
}

/// The owner chooses whether their sessions on their Node load their personal harness
/// configuration there (`None`: as the Hub's default says). Any of their Nodes, the Hub's own
/// included. False: not theirs, or revoked.
pub fn set_owner_context(
    tx: &mut W<'_>,
    node_id: &str,
    owner: &str,
    on: Option<bool>,
) -> Result<bool> {
    let n = tx.conn.execute(
        "UPDATE nodes SET owner_context=?3 WHERE node_id=?1 AND owner=?2 AND state!='revoked'",
        params![node_id, owner, on],
    )?;
    told(tx, node_id, n)
}

/// The setting that holds the Hub's default for every Node without a choice of its own (`on` |
/// `off`); it was each workspace's `ownerContext` setting until migration 095 moved it here.
const OWNER_CONTEXT_DEFAULT_KEY: &str = "node.owner_context";

/// Whether a session of `node`'s owner there loads the owner's personal harness configuration:
/// the Node's own choice, else the Hub's default ([`owner_context_default`]).
pub(crate) fn owner_context_on(c: &Connection, node: &str) -> Result<bool> {
    let own: Option<Option<i64>> = c
        .query_row(
            "SELECT owner_context FROM nodes WHERE node_id=?",
            [node],
            |r| r.get(0),
        )
        .optional()?;
    match own {
        Some(Some(v)) => Ok(v != 0),
        _ => owner_context_default_on(c),
    }
}

/// The Hub's default for Nodes without their own choice: on unless the owner turned it off.
pub(crate) fn owner_context_default_on(c: &Connection) -> Result<bool> {
    let v: Option<String> = c
        .query_row(
            "SELECT value FROM settings WHERE workspace_id='default' AND key=?",
            [OWNER_CONTEXT_DEFAULT_KEY],
            |r| r.get(0),
        )
        .optional()?;
    Ok(v.as_deref() != Some("off"))
}

pub fn set_owner_context_default(tx: &mut W<'_>, on: bool, now: i64) -> Result<()> {
    tx.conn.execute(
        "INSERT INTO settings(workspace_id,key,value,updated) VALUES ('default',?1,?2,?3)
         ON CONFLICT(workspace_id,key) DO UPDATE SET value=excluded.value, updated=excluded.updated",
        params![OWNER_CONTEXT_DEFAULT_KEY, if on { "on" } else { "off" }, now],
    )?;
    Ok(())
}

/// What the Hub does when a Node runs another build than the Hub: upgrade it (`auto`), say so
/// (`notify`) or nothing (`off`).
pub const UPGRADE_POLICIES: &[&str] = &["auto", "notify", "off"];
/// The setting that holds the Hub's default policy.
const UPGRADE_DEFAULT_KEY: &str = "node.upgrade_policy";
/// Without a setting: say so, upgrade only when the owner asks.
pub const UPGRADE_DEFAULT: &str = "notify";

/// `policy` `None`: back to the Hub's default.
pub fn set_upgrade_policy(
    tx: &mut W<'_>,
    node_id: &str,
    owner: &str,
    policy: Option<&str>,
) -> Result<bool> {
    if policy.is_some_and(|p| !UPGRADE_POLICIES.contains(&p)) {
        return Ok(false);
    }
    let n = tx.conn.execute(
        "UPDATE nodes SET upgrade_policy=?3 WHERE node_id=?1 AND owner=?2 AND local=0 AND state!='revoked'",
        params![node_id, owner, policy],
    )?;
    told(tx, node_id, n)
}

/// The Hub's default policy for Nodes without their own.
pub(crate) fn upgrade_default_on(c: &Connection) -> Result<String> {
    let v: Option<String> = c
        .query_row(
            "SELECT value FROM settings WHERE workspace_id='default' AND key=?",
            [UPGRADE_DEFAULT_KEY],
            |r| r.get(0),
        )
        .optional()?;
    Ok(v.filter(|p| UPGRADE_POLICIES.contains(&p.as_str()))
        .unwrap_or_else(|| UPGRADE_DEFAULT.into()))
}

pub fn set_upgrade_default(tx: &mut W<'_>, policy: &str, now: i64) -> Result<bool> {
    if !UPGRADE_POLICIES.contains(&policy) {
        return Ok(false);
    }
    tx.conn.execute(
        "INSERT INTO settings(workspace_id,key,value,updated) VALUES ('default',?1,?2,?3)
         ON CONFLICT(workspace_id,key) DO UPDATE SET value=excluded.value, updated=excluded.updated",
        params![UPGRADE_DEFAULT_KEY, policy, now],
    )?;
    Ok(true)
}

/// One upgrade of a Node the Hub ran (`node_upgrades`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UpgradeRow {
    pub operation_id: String,
    pub node_id: String,
    pub version: String,
    pub commit_sha: String,
    pub target: String,
    pub from_version: Option<String>,
    /// The artifact id the Node fetches it by.
    pub artifact: String,
    /// The archive on the Hub's disk.
    #[serde(skip)]
    pub file: String,
    pub sha256: String,
    pub size: i64,
    pub requested_by: String,
    pub force: bool,
    /// `preparing` | `staging` | `staged` | `draining` | `switching` | `succeeded` | `failed` |
    /// `rolled_back` | `abandoned` | `unknown`.
    pub phase: String,
    pub error: Option<String>,
    pub created: i64,
    pub updated: i64,
}

/// Phases after which nothing more happens to an upgrade.
pub const UPGRADE_DONE: &[&str] = &["succeeded", "failed", "rolled_back", "abandoned", "unknown"];

const UCOLS: &str = "operation_id,node_id,version,commit_sha,target,from_version,artifact,file,sha256,size,requested_by,force,phase,error,created,updated";

fn upgrade_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UpgradeRow> {
    Ok(UpgradeRow {
        operation_id: r.get(0)?,
        node_id: r.get(1)?,
        version: r.get(2)?,
        commit_sha: r.get(3)?,
        target: r.get(4)?,
        from_version: r.get(5)?,
        artifact: r.get(6)?,
        file: r.get(7)?,
        sha256: r.get(8)?,
        size: r.get(9)?,
        requested_by: r.get(10)?,
        force: r.get::<_, i64>(11)? != 0,
        phase: r.get(12)?,
        error: r.get(13)?,
        created: r.get(14)?,
        updated: r.get(15)?,
    })
}

/// A new upgrade, unless the Node has one unfinished (`false`).
pub fn upgrade_insert(tx: &mut W<'_>, u: &UpgradeRow) -> Result<bool> {
    let open: i64 = tx.conn.query_row(
        &format!(
            "SELECT count(*) FROM node_upgrades WHERE node_id=? AND phase NOT IN ({})",
            UPGRADE_DONE
                .iter()
                .map(|p| format!("'{p}'"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        [&u.node_id],
        |r| r.get(0),
    )?;
    if open > 0 {
        return Ok(false);
    }
    tx.conn.execute(
        &format!("INSERT INTO node_upgrades ({UCOLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)"),
        params![
            u.operation_id,
            u.node_id,
            u.version,
            u.commit_sha,
            u.target,
            u.from_version,
            u.artifact,
            u.file,
            u.sha256,
            u.size,
            u.requested_by,
            u.force as i64,
            u.phase,
            u.error,
            u.created,
            u.updated
        ],
    )?;
    changed(tx, &u.node_id)?;
    Ok(true)
}

/// Moves an unfinished upgrade on; a finished one stays as it ended (`false`).
pub fn upgrade_phase(
    tx: &mut W<'_>,
    operation_id: &str,
    phase: &str,
    error: Option<&str>,
    now: i64,
) -> Result<bool> {
    let n = tx.conn.execute(
        &format!(
            "UPDATE node_upgrades SET phase=?2, error=?3, updated=?4 WHERE operation_id=?1 AND phase NOT IN ({})",
            UPGRADE_DONE.iter().map(|p| format!("'{p}'")).collect::<Vec<_>>().join(",")
        ),
        params![operation_id, phase, error, now],
    )?;
    if n == 1 {
        let node: Option<String> = tx
            .conn
            .query_row(
                "SELECT node_id FROM node_upgrades WHERE operation_id=?",
                [operation_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(node) = node {
            changed(tx, &node)?;
        }
    }
    Ok(n == 1)
}

/// Reconciles the latest settled non-succeeded upgrade record for `node_id` when the Node actually
/// reports running that target version (for example after a switch succeeded despite a prior Hub
/// timeout or restart, or after an operator completed the switch to that exact version).
/// Returns the prior row when a stale record was corrected to `succeeded`.
pub fn upgrade_reconcile_observed(
    tx: &mut W<'_>,
    node_id: &str,
    version: &str,
    now: i64,
) -> Result<Option<UpgradeRow>> {
    let Some(latest) = upgrade_latest_on(&tx.conn, node_id)? else {
        return Ok(None);
    };
    if !matches!(
        latest.phase.as_str(),
        "failed" | "rolled_back" | "abandoned" | "unknown"
    ) || latest.version != version
    {
        return Ok(None);
    }
    let n = tx.conn.execute(
        "UPDATE node_upgrades SET phase='succeeded', error=NULL, updated=?2 WHERE operation_id=?1",
        params![latest.operation_id, now],
    )?;
    if n == 1 {
        changed(tx, node_id)?;
        return Ok(Some(latest));
    }
    Ok(None)
}

/// Marks an unfinished upgrade as forced (its owner asked to switch it now).
pub fn upgrade_force(tx: &mut W<'_>, operation_id: &str) -> Result<bool> {
    Ok(tx.conn.execute(
        &format!(
            "UPDATE node_upgrades SET force=1 WHERE operation_id=?1 AND phase NOT IN ({})",
            UPGRADE_DONE
                .iter()
                .map(|p| format!("'{p}'"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        params![operation_id],
    )? == 1)
}

pub(crate) fn upgrade_get_on(c: &Connection, operation_id: &str) -> Result<Option<UpgradeRow>> {
    Ok(c.query_row(
        &format!("SELECT {UCOLS} FROM node_upgrades WHERE operation_id=?"),
        [operation_id],
        upgrade_row,
    )
    .optional()?)
}

/// The Node's latest upgrade.
pub(crate) fn upgrade_latest_on(c: &Connection, node_id: &str) -> Result<Option<UpgradeRow>> {
    Ok(c.query_row(
        &format!(
            "SELECT {UCOLS} FROM node_upgrades WHERE node_id=? ORDER BY created DESC, rowid DESC LIMIT 1"
        ),
        [node_id],
        upgrade_row,
    )
    .optional()?)
}

/// Upgrades not finished (after a Hub restart: to settle, never to run again).
pub(crate) fn upgrades_open_on(c: &Connection) -> Result<Vec<UpgradeRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {UCOLS} FROM node_upgrades WHERE phase NOT IN ({}) ORDER BY created",
        UPGRADE_DONE
            .iter()
            .map(|p| format!("'{p}'"))
            .collect::<Vec<_>>()
            .join(",")
    ))?;
    let v = st
        .query_map([], upgrade_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// One removal of a Node from its machine its owner asked for (`node_removals`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemovalRow {
    pub operation_id: String,
    pub node_id: String,
    pub requested_by: String,
    pub grace_secs: i64,
    /// `requested` | `draining` | `cancelling` | `ready` | `confirming` | `removed` |
    /// `unconfirmed` | `failed` | `manual`.
    pub phase: String,
    pub error: Option<String>,
    pub created: i64,
    pub updated: i64,
}

/// Phases after which nothing more happens to a removal: `removed` (the Node confirmed and was
/// unpaired), `unconfirmed` (it did not confirm: offline, or too slow), `failed` (it refused or
/// failed), `manual` (it cannot remove itself).
pub const REMOVAL_DONE: &[&str] = &["removed", "unconfirmed", "failed", "manual"];

const RCOLS: &str = "operation_id,node_id,requested_by,grace_secs,phase,error,created,updated";

fn removal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RemovalRow> {
    Ok(RemovalRow {
        operation_id: r.get(0)?,
        node_id: r.get(1)?,
        requested_by: r.get(2)?,
        grace_secs: r.get(3)?,
        phase: r.get(4)?,
        error: r.get(5)?,
        created: r.get(6)?,
        updated: r.get(7)?,
    })
}

fn removal_done_sql() -> String {
    REMOVAL_DONE
        .iter()
        .map(|p| format!("'{p}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A new removal, unless the Node has one unfinished (`false`).
pub fn removal_insert(tx: &mut W<'_>, r: &RemovalRow) -> Result<bool> {
    let open: i64 = tx.conn.query_row(
        &format!(
            "SELECT count(*) FROM node_removals WHERE node_id=? AND phase NOT IN ({})",
            removal_done_sql()
        ),
        [&r.node_id],
        |x| x.get(0),
    )?;
    if open > 0 {
        return Ok(false);
    }
    tx.conn.execute(
        &format!("INSERT INTO node_removals ({RCOLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)"),
        params![
            r.operation_id,
            r.node_id,
            r.requested_by,
            r.grace_secs,
            r.phase,
            r.error,
            r.created,
            r.updated
        ],
    )?;
    changed(tx, &r.node_id)?;
    Ok(true)
}

/// Moves an unfinished removal on; a finished one stays as it ended (`false`).
pub fn removal_phase(
    tx: &mut W<'_>,
    operation_id: &str,
    phase: &str,
    error: Option<&str>,
    now: i64,
) -> Result<bool> {
    let node: Option<String> = tx
        .conn
        .query_row(
            &format!(
                "UPDATE node_removals SET phase=?2, error=?3, updated=?4
                 WHERE operation_id=?1 AND phase NOT IN ({}) RETURNING node_id",
                removal_done_sql()
            ),
            params![operation_id, phase, error, now],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(node) = &node {
        changed(tx, node)?;
    }
    Ok(node.is_some())
}

pub(crate) fn removal_get_on(c: &Connection, operation_id: &str) -> Result<Option<RemovalRow>> {
    Ok(c.query_row(
        &format!("SELECT {RCOLS} FROM node_removals WHERE operation_id=?"),
        [operation_id],
        removal_row,
    )
    .optional()?)
}

/// The Node's latest removal.
pub(crate) fn removal_latest_on(c: &Connection, node_id: &str) -> Result<Option<RemovalRow>> {
    Ok(c.query_row(
        &format!(
            "SELECT {RCOLS} FROM node_removals WHERE node_id=? ORDER BY created DESC, rowid DESC LIMIT 1"
        ),
        [node_id],
        removal_row,
    )
    .optional()?)
}

/// Removals not finished (after a Hub restart: to settle, never to run on).
pub(crate) fn removals_open_on(c: &Connection) -> Result<Vec<RemovalRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {RCOLS} FROM node_removals WHERE phase NOT IN ({}) ORDER BY created",
        removal_done_sql()
    ))?;
    let v = st
        .query_map([], removal_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// A new link of an active or paused Node: the next generation, the incarnation it reported, and
/// the one before (a change means the Node restarted). `None`: it may not connect.
pub struct Link {
    pub generation: i64,
    pub paused: bool,
    pub previous_incarnation: Option<i64>,
}

pub fn begin_link(
    tx: &mut W<'_>,
    node_id: &str,
    incarnation: i64,
    now: i64,
) -> Result<Option<Link>> {
    let prev: Option<Option<i64>> = tx
        .conn
        .query_row(
            "SELECT incarnation FROM nodes WHERE node_id=? AND state IN ('active','paused')",
            [node_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(previous_incarnation) = prev else {
        return Ok(None);
    };
    let got: Option<(i64, String)> = tx
        .conn
        .query_row(
            "UPDATE nodes SET generation=generation+1, incarnation=?2, last_seen=?3
             WHERE node_id=?1 AND state IN ('active','paused') RETURNING generation, state",
            params![node_id, incarnation, now],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(got.map(|(generation, state)| Link {
        generation,
        paused: state == "paused",
        previous_incarnation,
    }))
}

pub(crate) fn get_on(c: &Connection, node_id: &str) -> Result<Option<NodeRow>> {
    Ok(c.query_row(
        &format!("SELECT {COLS} FROM nodes WHERE node_id=?"),
        [node_id],
        row,
    )
    .optional()?)
}

/// The generation and state the guards compare a link with.
pub(crate) fn list_for_owner_on(c: &Connection, owner: &str) -> Result<Vec<NodeRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {COLS} FROM nodes WHERE owner=? ORDER BY created, node_id"
    ))?;
    let v = st
        .query_map([owner], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// Every Node that may connect (active or paused), for the fleet.
pub(crate) fn list_live_on(c: &Connection) -> Result<Vec<NodeRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {COLS} FROM nodes WHERE state IN ('active','paused') ORDER BY created, node_id"
    ))?;
    let v = st
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// `safe_detail`: nothing secret (never a code, never a key), nothing outside the Hub's own words.
pub fn audit(
    tx: &mut W<'_>,
    node_id: Option<&str>,
    actor: Option<&str>,
    what: &str,
    safe_detail: Option<&str>,
    now: i64,
) -> Result<()> {
    tx.conn.execute(
        "INSERT INTO node_audit(at,node_id,actor,what,safe_detail) VALUES (?,?,?,?,?)",
        params![now, node_id, actor, what, safe_detail],
    )?;
    Ok(())
}

/// Token ledger per Node (sessions + Node-attributed gateway/research calls), for the current
/// minute and the workspace's local day.
pub(crate) fn session_tokens_on(
    c: &Connection,
    workspace: &str,
    today: &str,
    minute_day: &str,
    minute: i64,
    now: i64,
) -> Result<std::collections::BTreeMap<String, (i64, i64)>> {
    // Reasoning is already included in output. The indexed day range also covers a minute
    // spanning midnight. Unattributed records (empty node_id and no runtime_sessions row) stay out.
    let mut stmt = c.prepare_cached(
        "WITH ledger AS (
            SELECT CASE WHEN u.node_id <> '' THEN u.node_id ELSE COALESCE(r.node_id, '') END AS node_id,
                   u.ts, u.day,
                   COALESCE(u.input,0) + COALESCE(u.output,0) +
                   COALESCE(u.cache_read,0) + COALESCE(u.cache_write,0) AS tokens
            FROM usage_records u LEFT JOIN runtime_sessions r ON r.session_id=u.session_id
            WHERE u.workspace_id=?1 AND u.day BETWEEN ?3 AND ?2 AND u.ts<=?5
              AND (u.node_id <> '' OR r.node_id IS NOT NULL)
         )
         SELECT node_id, SUM(CASE WHEN ts>?4 THEN tokens ELSE 0 END),
                         SUM(CASE WHEN day=?2 THEN tokens ELSE 0 END)
         FROM ledger WHERE node_id <> '' GROUP BY node_id",
    )?;
    let rows = stmt.query_map(params![workspace, today, minute_day, minute, now], |r| {
        Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A tag as stored: trimmed, lower case, letters, digits, `-`, `_`, `.` and `:` only, at most 40
/// characters; `None` for anything else.
pub fn tag_of(raw: &str) -> Option<String> {
    let t = raw.trim().to_lowercase();
    (!t.is_empty()
        && t.chars().count() <= 40
        && t.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')))
    .then_some(t)
}

/// Every Node's tags, by Node.
pub(crate) fn all_tags_on(
    c: &Connection,
) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    let mut st = c.prepare("SELECT node_id, tag FROM node_tags ORDER BY node_id, tag")?;
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (n, t) = r?;
        out.entry(n).or_default().push(t);
    }
    Ok(out)
}

/// Replaces `node_id`'s tags (the valid ones of `tags`); returns what is stored now.
pub fn set_tags(tx: &mut W<'_>, node_id: &str, tags: &[String]) -> Result<Vec<String>> {
    tx.conn
        .execute("DELETE FROM node_tags WHERE node_id = ?", [node_id])?;
    let mut kept: Vec<String> = tags.iter().filter_map(|t| tag_of(t)).collect();
    kept.sort();
    kept.dedup();
    for t in &kept {
        tx.conn.execute(
            "INSERT INTO node_tags(node_id, tag) VALUES (?, ?)",
            params![node_id, t],
        )?;
    }
    Ok(kept)
}

/// All Node tags `item_id` requires (sorted, deduplicated).
pub(crate) fn item_tags_on(c: &Connection, item_id: &str) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT tag FROM item_node_tags WHERE item_id = ? ORDER BY tag")?;
    let v = st
        .query_map([item_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

/// The Nodes that carry ALL of `tags` (AND semantics). Empty input returns an empty vec.
pub(crate) fn with_all_tags_on(c: &Connection, tags: &[String]) -> Result<Vec<String>> {
    let mut normalized: Vec<String> = Vec::with_capacity(tags.len());
    for raw in tags {
        let Some(tag) = tag_of(raw) else {
            return Ok(Vec::new());
        };
        if !normalized.contains(&tag) {
            normalized.push(tag);
        }
    }
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = std::iter::repeat_n("?", normalized.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT node_id FROM node_tags WHERE tag IN ({placeholders}) GROUP BY node_id HAVING COUNT(DISTINCT tag) = ? ORDER BY node_id"
    );
    let mut st = c.prepare(&sql)?;
    let mut params: Vec<rusqlite::types::Value> = normalized
        .iter()
        .map(|t| rusqlite::types::Value::Text(t.clone()))
        .collect();
    params.push(rusqlite::types::Value::Integer(normalized.len() as i64));
    let v = st
        .query_map(rusqlite::params_from_iter(params), |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

/// Replaces all required Node tags for `item_id`; returns `false` without mutating if any
/// non-empty tag is invalid.
pub fn set_item_tags(w: &mut crate::W<'_>, item_id: &str, tags: &[String]) -> Result<bool> {
    use sea_query::{Expr, ExprTrait, Query};
    let mut kept = Vec::with_capacity(tags.len());
    for raw in tags {
        if raw.trim().is_empty() {
            continue;
        }
        let Some(tag) = tag_of(raw) else {
            return Ok(false);
        };
        kept.push(tag);
    }
    kept.sort();
    kept.dedup();
    w.exec(
        Query::delete()
            .from_table("item_node_tags")
            .and_where(Expr::col("item_id").eq(item_id)),
    )?;
    for tag in &kept {
        w.exec(
            Query::insert()
                .into_table("item_node_tags")
                .columns(["item_id", "tag"])
                .values_panic([item_id.into(), tag.into()]),
        )?;
    }
    Ok(true)
}

pub fn list_for_owner(r: &mut impl crate::Read, owner: &str) -> Result<Vec<NodeRow>> {
    list_for_owner_on(r.connection(), owner)
}

pub fn all_tags(
    r: &mut impl crate::Read,
) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
    all_tags_on(r.connection())
}

pub fn owner_context_default(r: &mut impl crate::Read) -> Result<bool> {
    owner_context_default_on(r.connection())
}

pub fn item_tags(r: &mut impl crate::Read, item_id: &str) -> Result<Vec<String>> {
    item_tags_on(r.connection(), item_id)
}

pub fn with_all_tags(r: &mut impl crate::Read, tags: &[String]) -> Result<Vec<String>> {
    with_all_tags_on(r.connection(), tags)
}

pub fn get(r: &mut impl crate::Read, node_id: &str) -> Result<Option<NodeRow>> {
    get_on(r.connection(), node_id)
}

pub fn list_live(r: &mut impl crate::Read) -> Result<Vec<NodeRow>> {
    list_live_on(r.connection())
}

pub fn removal_get(r: &mut impl crate::Read, operation_id: &str) -> Result<Option<RemovalRow>> {
    removal_get_on(r.connection(), operation_id)
}

pub fn removals_open(r: &mut impl crate::Read) -> Result<Vec<RemovalRow>> {
    removals_open_on(r.connection())
}

pub fn removal_latest(r: &mut impl crate::Read, node_id: &str) -> Result<Option<RemovalRow>> {
    removal_latest_on(r.connection(), node_id)
}

pub fn upgrade_get(r: &mut impl crate::Read, operation_id: &str) -> Result<Option<UpgradeRow>> {
    upgrade_get_on(r.connection(), operation_id)
}

pub fn upgrade_latest(r: &mut impl crate::Read, node_id: &str) -> Result<Option<UpgradeRow>> {
    upgrade_latest_on(r.connection(), node_id)
}

pub fn upgrades_open(r: &mut impl crate::Read) -> Result<Vec<UpgradeRow>> {
    upgrades_open_on(r.connection())
}

pub fn upgrade_default(r: &mut impl crate::Read) -> Result<String> {
    upgrade_default_on(r.connection())
}

pub fn owner_context(r: &mut impl crate::Read, node: &str) -> Result<bool> {
    owner_context_on(r.connection(), node)
}

pub fn session_tokens(
    r: &mut impl crate::Read,
    workspace: &str,
    today: &str,
    minute_day: &str,
    minute: i64,
    now: i64,
) -> Result<std::collections::BTreeMap<String, (i64, i64)>> {
    session_tokens_on(r.connection(), workspace, today, minute_day, minute, now)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessOverrideState {
    Enabled,
    Disabled,
}

impl HarnessOverrideState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "enabled" => Some(Self::Enabled),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessOverrideRow {
    pub node_id: String,
    pub harness_id: String,
    pub state: HarnessOverrideState,
    pub updated_at: i64,
    pub undo_until: Option<i64>,
}

pub fn list_harness_overrides(
    r: &mut impl crate::Read,
    node_id: &str,
) -> Result<std::collections::BTreeMap<String, HarnessOverrideRow>> {
    let mut stmt = r.connection().prepare(
        "SELECT node_id, harness_id, override_state, updated_at, undo_until
         FROM node_harness_state WHERE node_id = ?1",
    )?;
    let rows = stmt.query_map([node_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut out = std::collections::BTreeMap::new();
    for item in rows {
        let (node_id, harness_id, raw_state, updated_at, undo_until) = item?;
        if let Some(state) = HarnessOverrideState::parse(&raw_state) {
            out.insert(
                harness_id.clone(),
                HarnessOverrideRow {
                    node_id,
                    harness_id,
                    state,
                    updated_at,
                    undo_until,
                },
            );
        }
    }
    Ok(out)
}

pub fn list_all_harness_overrides(
    r: &mut impl crate::Read,
) -> Result<std::collections::BTreeMap<(String, String), HarnessOverrideRow>> {
    let mut stmt = r.connection().prepare(
        "SELECT node_id, harness_id, override_state, updated_at, undo_until FROM node_harness_state",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<i64>>(4)?,
        ))
    })?;
    let mut out = std::collections::BTreeMap::new();
    for item in rows {
        let (node_id, harness_id, raw_state, updated_at, undo_until) = item?;
        if let Some(state) = HarnessOverrideState::parse(&raw_state) {
            out.insert(
                (node_id.clone(), harness_id.clone()),
                HarnessOverrideRow {
                    node_id,
                    harness_id,
                    state,
                    updated_at,
                    undo_until,
                },
            );
        }
    }
    Ok(out)
}

pub fn set_harness_override(
    tx: &mut W<'_>,
    node_id: &str,
    harness_id: &str,
    state: HarnessOverrideState,
    now: i64,
    undo_until: Option<i64>,
) -> Result<()> {
    tx.conn.execute(
        "INSERT INTO node_harness_state (node_id, harness_id, override_state, updated_at, undo_until)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(node_id, harness_id) DO UPDATE SET
           override_state = excluded.override_state,
           updated_at = excluded.updated_at,
           undo_until = excluded.undo_until",
        params![node_id, harness_id, state.as_str(), now, undo_until],
    )?;
    changed(tx, node_id)?;
    Ok(())
}

pub fn clear_harness_override(tx: &mut W<'_>, node_id: &str, harness_id: &str) -> Result<bool> {
    let n = tx.conn.execute(
        "DELETE FROM node_harness_state WHERE node_id = ?1 AND harness_id = ?2",
        params![node_id, harness_id],
    )?;
    told(tx, node_id, n)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMaintenanceLog<'a> {
    pub at: i64,
    pub node_id: &'a str,
    pub actor: &'a str,
    pub category: &'a str,
    pub action: &'a str,
    pub target: Option<&'a str>,
    pub outcome: &'a str,
    pub summary: &'a str,
    pub detail: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceLogRow {
    pub id: i64,
    pub at: i64,
    pub node_id: String,
    pub node_name: String,
    pub actor: String,
    pub category: String,
    pub action: String,
    pub target: Option<String>,
    pub outcome: String,
    pub summary: String,
    pub detail: Option<String>,
}

pub fn append_maintenance_log(tx: &mut W<'_>, entry: NewMaintenanceLog<'_>) -> Result<i64> {
    tx.conn.execute(
        "INSERT INTO node_maintenance_log (at, node_id, actor, category, action, target, outcome, summary, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            entry.at,
            entry.node_id,
            entry.actor,
            entry.category,
            entry.action,
            entry.target,
            entry.outcome,
            entry.summary,
            entry.detail,
        ],
    )?;
    Ok(tx.conn.last_insert_rowid())
}

pub fn list_maintenance_log(
    r: &mut impl crate::Read,
    node_id: Option<&str>,
    limit: usize,
) -> Result<Vec<MaintenanceLogRow>> {
    let cap = i64::try_from(limit.clamp(1, 200)).unwrap_or(50);
    let mut stmt = r.connection().prepare(
        "SELECT id, at, node_id, node_name, actor, category, action, target, outcome, summary, detail
         FROM (
           SELECT m.id AS id,
                  m.at AS at,
                  m.node_id AS node_id,
                  COALESCE(n.name, m.node_id) AS node_name,
                  m.actor AS actor,
                  m.category AS category,
                  m.action AS action,
                  m.target AS target,
                  m.outcome AS outcome,
                  m.summary AS summary,
                  m.detail AS detail
           FROM node_maintenance_log m
           LEFT JOIN nodes n ON n.node_id = m.node_id
           WHERE (?1 IS NULL OR m.node_id = ?1)
           UNION ALL
           SELECT -a.rowid AS id,
                  a.at AS at,
                  COALESCE(a.node_id, '') AS node_id,
                  COALESCE(n.name, a.node_id, '') AS node_name,
                  COALESCE(a.actor, 'system') AS actor,
                  'node' AS category,
                  a.what AS action,
                  a.node_id AS target,
                  'recorded' AS outcome,
                  COALESCE(a.safe_detail, a.what) AS summary,
                  a.safe_detail AS detail
           FROM node_audit a
           LEFT JOIN nodes n ON n.node_id = a.node_id
           WHERE (?1 IS NULL OR a.node_id = ?1)
             AND a.node_id IS NOT NULL
         )
         ORDER BY at DESC, id DESC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![node_id, cap], |row| {
        Ok(MaintenanceLogRow {
            id: row.get(0)?,
            at: row.get(1)?,
            node_id: row.get(2)?,
            node_name: row.get(3)?,
            actor: row.get(4)?,
            category: row.get(5)?,
            action: row.get(6)?,
            target: row.get(7)?,
            outcome: row.get(8)?,
            summary: row.get(9)?,
            detail: row.get(10)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Distinct 30-day session counts per Node and per `(Node, Harness)` via one batched query.
pub fn session_counts_30d(
    r: &mut impl crate::Read,
    since_ms: i64,
) -> Result<(
    std::collections::BTreeMap<String, u32>,
    std::collections::BTreeMap<(String, String), u32>,
)> {
    let mut stmt = r.connection().prepare(
        "SELECT r.node_id, COALESCE(s.harness, ''), COUNT(DISTINCT r.session_id)
         FROM runtime_sessions r
         JOIN sessions s ON s.id = r.session_id
         WHERE s.created >= ?1 OR s.updated >= ?1
         GROUP BY r.node_id, COALESCE(s.harness, '')",
    )?;
    let rows = stmt.query_map([since_ms], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut by_node = std::collections::BTreeMap::new();
    let mut by_node_harness = std::collections::BTreeMap::new();
    for row in rows {
        let (node_id, harness, count) = row?;
        let c = u32::try_from(count.max(0)).unwrap_or(u32::MAX);
        *by_node.entry(node_id.clone()).or_insert(0) += c;
        if !harness.is_empty() {
            by_node_harness.insert((node_id, harness), c);
        }
    }
    Ok((by_node, by_node_harness))
}

/// Queued/waiting turns or messages currently targeting each Node, in one batched query.
pub fn queued_sessions_by_node(
    r: &mut impl crate::Read,
) -> Result<std::collections::BTreeMap<String, u32>> {
    let mut stmt = r.connection().prepare(
        "SELECT r.node_id, COUNT(DISTINCT q.session_id)
         FROM queued q
         JOIN runtime_sessions r ON r.session_id = q.session_id
         GROUP BY r.node_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut out = std::collections::BTreeMap::new();
    for row in rows {
        let (node_id, count) = row?;
        out.insert(node_id, u32::try_from(count.max(0)).unwrap_or(u32::MAX));
    }
    Ok(out)
}

#[cfg(test)]
mod node_redesign_store_tests {
    use super::*;
    use crate::{NoPublisher, Store};

    #[test]
    fn harness_overrides_maintenance_log_and_session_counts_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let ws = "default";

        store
            .write(|w| {
                w.conn.execute(
                    "INSERT INTO nodes(node_id, owner, name, pubkey, fingerprint, state, created) VALUES ('n1', 'u1', 'mac-studio', zeroblob(32), 'fp1', 'active', 1000)",
                    [],
                )?;
                set_harness_override(
                    w,
                    "n1",
                    "kimi-code",
                    HarnessOverrideState::Disabled,
                    2000,
                    Some(2000 + 86_400_000),
                )?;
                set_harness_override(
                    w,
                    "n1",
                    "codex",
                    HarnessOverrideState::Enabled,
                    2100,
                    None,
                )?;
                audit(w, Some("n1"), Some("owner"), "confirm", Some("confirmed node"), 2200)?;
                append_maintenance_log(
                    w,
                    NewMaintenanceLog {
                        at: 2300,
                        node_id: "n1",
                        actor: "system",
                        category: "upgrade",
                        action: "auto_upgrade",
                        target: Some("codex"),
                        outcome: "succeeded",
                        summary: "upgraded codex",
                        detail: None,
                    },
                )?;
                w.conn.execute(
                    "INSERT INTO sessions(id, workspace_id, cwd, harness, status, created, updated) VALUES
                     ('s_recent', ?1, '.', 'codex', 'ready', 9000, 9500),
                     ('s_old', ?1, '.', 'claude-code', 'ready', 100, 200)",
                    [ws],
                )?;
                w.conn.execute(
                    "INSERT INTO runtime_sessions(session_id, node_id, workspace_ref, node_session_id, config_revision, phase, updated) VALUES
                     ('s_recent', 'n1', '{}', 'ns1', 'r1', 'ready', 9500),
                     ('s_old', 'n1', '{}', 'ns2', 'r1', 'ready', 200)",
                    [],
                )?;
                w.conn.execute(
                    "INSERT INTO queued(id, session_id, text, via, created) VALUES ('q1', 's_recent', 'hi', 'web', 9600)",
                    [],
                )?;
                Ok::<(), crate::StoreError>(())
            })
            .unwrap();

        let (by_node, all_overrides, log_entries, counts, queued) = store
            .read(|r| {
                let by_node = list_harness_overrides(r, "n1")?;
                let all_overrides = list_all_harness_overrides(r)?;
                let log_entries = list_maintenance_log(r, Some("n1"), 20)?;
                let counts = session_counts_30d(r, 5000)?;
                let queued = queued_sessions_by_node(r)?;
                Ok::<_, crate::StoreError>((by_node, all_overrides, log_entries, counts, queued))
            })
            .unwrap();

        assert_eq!(by_node["kimi-code"].state, HarnessOverrideState::Disabled);
        assert_eq!(by_node["kimi-code"].undo_until, Some(2000 + 86_400_000));
        assert_eq!(by_node["codex"].state, HarnessOverrideState::Enabled);
        assert_eq!(all_overrides.len(), 2);

        assert_eq!(log_entries.len(), 2);
        assert_eq!(log_entries[0].action, "auto_upgrade");
        assert_eq!(log_entries[0].node_name, "mac-studio");
        assert_eq!(log_entries[1].action, "confirm");
        assert!(log_entries[1].id < 0);

        assert_eq!(counts.0.get("n1").copied(), Some(1));
        assert_eq!(
            counts.1.get(&("n1".into(), "codex".into())).copied(),
            Some(1)
        );
        assert_eq!(queued.get("n1").copied(), Some(1));

        store
            .write(|w| {
                assert!(clear_harness_override(w, "n1", "kimi-code")?);
                assert!(!clear_harness_override(w, "n1", "kimi-code")?);
                Ok::<(), crate::StoreError>(())
            })
            .unwrap();
        let after = store.read(|r| list_harness_overrides(r, "n1")).unwrap();
        assert!(!after.contains_key("kimi-code"));
        assert!(after.contains_key("codex"));
    }
}
