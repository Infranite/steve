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
}
