//! Per-member settings (`member_settings`) scoped by `(workspace_id, user_id)`.

use sea_query::{Expr, ExprTrait, OnConflict, Query};
use steve_types::settings::{AWAY_HOURS_KEY, allowed};

use crate::{R, Read, Result, StoreError, W};

pub struct MemberSettings<'a, C>(pub &'a mut C);

impl R<'_> {
    pub fn member_settings(&mut self) -> MemberSettings<'_, Self> {
        MemberSettings(self)
    }
}

impl W<'_> {
    pub fn member_settings(&mut self) -> MemberSettings<'_, Self> {
        MemberSettings(self)
    }
}

impl<C: Read> MemberSettings<'_, C> {
    /// Explicit per-member `awayH` override (`"0" | "2" | "4" | "8"`), or `None` for the schema default.
    pub fn away_hours(&mut self, ws: &str, user: &str) -> Result<Option<String>> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column("away_hours")
                    .from("member_settings")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("user_id").eq(user)),
                |row| row.get::<Option<String>>(0),
            )?
            .flatten())
    }

    /// Monotonic workspace notification read cursor for `(ws, user)` (`0` when no cursor has been recorded).
    pub fn notify_seen_at(&mut self, ws: &str, user: &str) -> Result<i64> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column("notify_seen_at")
                    .from("member_settings")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("user_id").eq(user)),
                |row| row.get::<i64>(0),
            )?
            .unwrap_or(0))
    }

    /// Last time `(ws, user)` dismissed or left the first-screen attention view (`None` on first visit).
    pub fn attention_seen_at(&mut self, ws: &str, user: &str) -> Result<Option<i64>> {
        let seen = self
            .0
            .one(
                Query::select()
                    .column("attention_seen_at")
                    .from("member_settings")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("user_id").eq(user)),
                |row| row.get::<i64>(0),
            )?
            .unwrap_or(0);
        Ok((seen > 0).then_some(seen))
    }
}

impl MemberSettings<'_, W<'_>> {
    /// Persist `(ws, user)`'s `awayH` threshold while preserving `notify_seen_at`.
    pub fn set_away_hours(&mut self, ws: &str, user: &str, hours: &str, now: i64) -> Result<()> {
        if !allowed(AWAY_HOURS_KEY, hours) {
            return Err(StoreError::Rejected(format!(
                "invalid awayH value: {hours}"
            )));
        }
        self.0.exec(
            Query::insert()
                .into_table("member_settings")
                .columns([
                    "workspace_id",
                    "user_id",
                    "away_hours",
                    "notify_seen_at",
                    "updated",
                ])
                .values_panic([
                    ws.into(),
                    user.into(),
                    hours.into(),
                    0_i64.into(),
                    now.into(),
                ])
                .on_conflict(
                    OnConflict::columns(["workspace_id", "user_id"])
                        .update_columns(["away_hours", "updated"])
                        .to_owned(),
                ),
        )?;
        Ok(())
    }

    /// Advance `(ws, user)`'s notification read cursor monotonically (`max(existing, at)`),
    /// returning `(seen, advanced)` where `advanced` is true only if the stored cursor increased.
    pub fn mark_notify_seen(
        &mut self,
        ws: &str,
        user: &str,
        at: i64,
        now: i64,
    ) -> Result<(i64, bool)> {
        if at < 0 {
            return Err(StoreError::Rejected(format!(
                "negative notify_seen_at: {at}"
            )));
        }
        let prev = self.notify_seen_at(ws, user)?;
        let existing = Expr::col(("member_settings", "notify_seen_at"));
        self.0.exec(
            Query::insert()
                .into_table("member_settings")
                .columns(["workspace_id", "user_id", "notify_seen_at", "updated"])
                .values_panic([ws.into(), user.into(), at.into(), now.into()])
                .on_conflict(
                    OnConflict::columns(["workspace_id", "user_id"])
                        .value(
                            "notify_seen_at",
                            Expr::case(existing.clone().gte(at), existing.clone()).finally(at),
                        )
                        .value(
                            "updated",
                            Expr::case(existing.gte(at), Expr::col(("member_settings", "updated")))
                                .finally(now),
                        )
                        .to_owned(),
                ),
        )?;
        let seen = self.notify_seen_at(ws, user)?;
        Ok((seen, seen > prev))
    }

    /// Seed the initial notification read cursor when creating a workspace or joining a member.
    pub fn init_notify_seen(&mut self, ws: &str, user: &str, at: i64) -> Result<()> {
        let clamped = std::cmp::max(at, 0);
        self.0.exec(
            Query::insert()
                .into_table("member_settings")
                .columns(["workspace_id", "user_id", "notify_seen_at", "updated"])
                .values_panic([ws.into(), user.into(), clamped.into(), clamped.into()])
                .on_conflict(
                    OnConflict::columns(["workspace_id", "user_id"])
                        .do_nothing()
                        .to_owned(),
                ),
        )?;
        Ok(())
    }

    /// Advance `(ws, user)`'s attention seen timestamp monotonically (`max(existing, at)`),
    /// preserving `away_hours` and `notify_seen_at`.
    pub fn mark_attention_seen(&mut self, ws: &str, user: &str, at: i64, now: i64) -> Result<i64> {
        if at < 0 {
            return Err(StoreError::Rejected(format!(
                "negative attention_seen_at: {at}"
            )));
        }
        let existing = Expr::col(("member_settings", "attention_seen_at"));
        self.0.exec(
            Query::insert()
                .into_table("member_settings")
                .columns(["workspace_id", "user_id", "attention_seen_at", "updated"])
                .values_panic([ws.into(), user.into(), at.into(), now.into()])
                .on_conflict(
                    OnConflict::columns(["workspace_id", "user_id"])
                        .value(
                            "attention_seen_at",
                            Expr::case(existing.clone().gte(at), existing.clone()).finally(at),
                        )
                        .value(
                            "updated",
                            Expr::case(existing.gte(at), Expr::col(("member_settings", "updated")))
                                .finally(now),
                        )
                        .to_owned(),
                ),
        )?;
        Ok(self.attention_seen_at(ws, user)?.unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use crate::{NoPublisher, Store};

    #[test]
    fn attention_seen_at_is_monotonic_per_member_and_preserves_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("steve.sqlite3");
        let store = Store::open(&db, NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| {
                crate::UserRows(w).insert("u1", "default", "sub1", "Alice", "owner", 1)?;
                crate::UserRows(w).insert("u2", "default", "sub2", "Bob", "member", 1)?;
                w.members().add("default", "u1", "owner", 1)?;
                w.members().add("default", "u2", "member", 1)?;
                w.member_settings()
                    .set_away_hours("default", "u1", "4", 10)?;
                w.member_settings()
                    .mark_notify_seen("default", "u1", 500, 10)?;
                assert_eq!(
                    w.member_settings().attention_seen_at("default", "u1")?,
                    None
                );
                assert_eq!(
                    w.member_settings().attention_seen_at("default", "u2")?,
                    None
                );

                let first = w
                    .member_settings()
                    .mark_attention_seen("default", "u1", 1_000, 1_000)?;
                assert_eq!(first, 1_000);
                // Older timestamp never regresses attention_seen_at.
                let older = w
                    .member_settings()
                    .mark_attention_seen("default", "u1", 700, 1_100)?;
                assert_eq!(older, 1_000);
                assert_eq!(
                    w.member_settings().attention_seen_at("default", "u2")?,
                    None
                );
                assert_eq!(
                    w.member_settings().away_hours("default", "u1")?,
                    Some("4".into())
                );
                assert_eq!(w.member_settings().notify_seen_at("default", "u1")?, 500);
                Ok::<(), crate::StoreError>(())
            })
            .unwrap();
    }
}
