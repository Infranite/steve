//! What the projection knows of each kind: which views are hot, and how its owner reads them.

use std::sync::OnceLock;

use steve_store::{Store, Views};
use steve_types::{SessionView, View, ViewKind};

/// The coordinators configured on this Hub. A bound session without one is parked, and still owns
/// its execution slot. Like RoutedRuntime, a remote coordinator may exist before a link comes up.
#[derive(Clone, Default)]
pub(crate) struct RuntimeRoutes {
    pub(crate) local: Option<String>,
    pub(crate) remote: bool,
}

impl RuntimeRoutes {
    pub(crate) fn apply(&self, s: &mut SessionView) {
        if let Some(n) = &s.node_id {
            let id = n.as_str();
            s.busy |= self.local.as_deref() != Some(id)
                && (id == steve_store::runtime::HUB_NODE || !self.remote);
        }
    }

    pub(crate) fn apply_to(&self, v: &mut View) {
        if let View::Session(s) = v {
            self.apply(s);
        }
    }
}

/// The hot views of every workspace (loading, rebuilding, reconciling).
pub(super) fn hot_all(store: &Store, routes: &RuntimeRoutes) -> steve_store::Result<Vec<View>> {
    store.read(|r| {
        let mut out: Vec<View> = r
            .decision_views()
            .open()?
            .into_iter()
            .map(View::Decision)
            .collect();
        let items = r.item_views().hot_isolated()?;
        record_skipped_items(&items.skipped, "hot");
        out.extend(items.views.into_iter().map(View::Item));
        out.extend(r.session_views().hot()?.into_iter().map(View::Session));
        out.extend(r.message_views().hot()?.into_iter().map(View::Message));
        for v in &mut out {
            routes.apply_to(v);
            if let View::Decision(d) = v {
                crate::api::slim::strip_decision_view_fences(d);
            }
        }
        Ok(out)
    })
}

pub(crate) fn read_by_id(
    store: &Store,
    routes: &RuntimeRoutes,
    k: ViewKind,
    ws: &str,
    ids: &[String],
) -> steve_store::Result<Vec<View>> {
    store.read(|r| of_with_isolation(r, routes, k, ws, ids, false))
}

pub(super) fn read_by_id_isolated(
    store: &Store,
    routes: &RuntimeRoutes,
    k: ViewKind,
    ws: &str,
    ids: &[String],
) -> steve_store::Result<Vec<View>> {
    store.read(|r| of(r, routes, k, ws, ids))
}

fn record_skipped_items(skipped: &[steve_store::views::SkippedItemRow], phase: &'static str) {
    for row in skipped {
        tracing::error!(
            ws = %row.ws,
            item_id = %row.id,
            phase,
            reason = row.error.reason_code(),
            error = %row.error,
            "projection: skipping item row with unreadable source"
        );
        metrics::counter!(
            "steve_projection_skipped_rows_total",
            "kind" => "item",
            "reason" => row.error.reason_code()
        )
        .increment(1);
    }
}

pub(super) fn of(
    r: &mut impl Views,
    routes: &RuntimeRoutes,
    k: ViewKind,
    ws: &str,
    ids: &[String],
) -> steve_store::Result<Vec<View>> {
    of_with_isolation(r, routes, k, ws, ids, true)
}

fn of_with_isolation(
    r: &mut impl Views,
    routes: &RuntimeRoutes,
    k: ViewKind,
    ws: &str,
    ids: &[String],
    isolate: bool,
) -> steve_store::Result<Vec<View>> {
    let mut views: Vec<View> = match k {
        ViewKind::Decision => r
            .decision_views()
            .of(ws, ids)?
            .into_iter()
            .map(View::Decision)
            .collect(),
        ViewKind::Item if isolate => {
            let items = r.item_views().of_isolated(ws, ids)?;
            record_skipped_items(&items.skipped, "of");
            items.views.into_iter().map(View::Item).collect()
        }
        ViewKind::Item => r
            .item_views()
            .of(ws, ids)?
            .into_iter()
            .map(View::Item)
            .collect(),
        ViewKind::Message => r
            .message_views()
            .of(ws, ids)?
            .into_iter()
            .map(View::Message)
            .collect(),
        ViewKind::Session => r
            .session_views()
            .of(ws, ids)?
            .into_iter()
            .map(View::Session)
            .collect(),
    };
    for v in &mut views {
        routes.apply_to(v);
        if let View::Decision(d) = v {
            crate::api::slim::strip_decision_view_fences(d);
        }
    }
    Ok(views)
}

/// Whether the projection keeps `v` (the same definition as the web client's `table.ts`).
pub(super) fn is_hot(v: &View) -> bool {
    match v {
        View::Decision(d) => d.status == steve_types::DecisionStatus::Open,
        View::Item(i) => !i.archived,
        View::Session(s) => s.status != "ended",
        View::Message(_) => true,
    }
}

/// The projection's metrics of one kind, registered once.
pub(super) struct Meters {
    pub delay_seconds: metrics::Histogram,
    pub flush_seconds: metrics::Histogram,
    pub flush_entities: metrics::Histogram,
    pub upserts: metrics::Counter,
    pub removes: metrics::Counter,
    pub entities: metrics::Gauge,
    pub bytes: metrics::Gauge,
    pub reconcile_diff: metrics::Counter,
}

pub(super) fn meters(k: ViewKind) -> &'static Meters {
    static ALL: OnceLock<Vec<Meters>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        ViewKind::ALL
            .iter()
            .map(|k| {
                let kind = k.as_str();
                Meters {
                    delay_seconds: metrics::histogram!("steve_projection_delay_seconds", "kind" => kind),
                    flush_seconds: metrics::histogram!("steve_projection_flush_seconds", "kind" => kind),
                    flush_entities: metrics::histogram!("steve_projection_flush_entities", "kind" => kind),
                    upserts: metrics::counter!("steve_projection_patch_ops_total", "kind" => kind, "op" => "upsert"),
                    removes: metrics::counter!("steve_projection_patch_ops_total", "kind" => kind, "op" => "remove"),
                    entities: metrics::gauge!("steve_projection_entities", "kind" => kind),
                    bytes: metrics::gauge!("steve_projection_bytes", "kind" => kind),
                    reconcile_diff: metrics::counter!("steve_projection_reconcile_diff_total", "kind" => kind),
                }
            })
            .collect()
    });
    &all[ViewKind::ALL
        .iter()
        .position(|x| *x == k)
        .expect("a listed kind")]
}
