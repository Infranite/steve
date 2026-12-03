//! Cached per-session handles aligned 1:1 with the Hub's official `steve_plugin_*` metric family.
//!
//! All handles are bound once at session creation to a Hub-trusted `plugin` label (never raw
//! untrusted remote `hello` text, and never PII such as space/message/user IDs).

use std::collections::HashMap;
use std::sync::Mutex;

use steve_channel_api::{DriverMetricsSnapshot, MAX_METRIC_LATENCY_SAMPLES};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cached `steve_plugin_*` metric handles for one active `channel.v2` wire session.
pub struct PluginSessionMeters {
    plugin: metrics::SharedString,
    calls: Mutex<HashMap<(&'static str, &'static str), metrics::Counter>>,
    durations: Mutex<HashMap<&'static str, metrics::Histogram>>,
    inbound_backlog: metrics::Gauge,
    upstream_requests: metrics::Counter,
    upstream_errors: metrics::Counter,
    upstream_latency: metrics::Histogram,
    inbound_events: metrics::Counter,
    outbound_events: metrics::Counter,
    queue_depth: metrics::Gauge,
    upstream_connected: metrics::Gauge,
    upstream_reconnects: metrics::Counter,
}

impl PluginSessionMeters {
    pub fn new(plugin: impl Into<metrics::SharedString>) -> Self {
        let plugin = plugin.into();
        Self {
            inbound_backlog: metrics::gauge!(
                "steve_plugin_inbound_backlog",
                "plugin" => plugin.clone()
            ),
            upstream_requests: metrics::counter!(
                "steve_plugin_upstream_requests_total",
                "plugin" => plugin.clone()
            ),
            upstream_errors: metrics::counter!(
                "steve_plugin_upstream_errors_total",
                "plugin" => plugin.clone()
            ),
            upstream_latency: metrics::histogram!(
                "steve_plugin_upstream_latency_seconds",
                "plugin" => plugin.clone()
            ),
            inbound_events: metrics::counter!(
                "steve_plugin_inbound_events_total",
                "plugin" => plugin.clone()
            ),
            outbound_events: metrics::counter!(
                "steve_plugin_outbound_events_total",
                "plugin" => plugin.clone()
            ),
            queue_depth: metrics::gauge!(
                "steve_plugin_queue_depth",
                "plugin" => plugin.clone()
            ),
            upstream_connected: metrics::gauge!(
                "steve_plugin_upstream_connected",
                "plugin" => plugin.clone()
            ),
            upstream_reconnects: metrics::counter!(
                "steve_plugin_upstream_reconnects_total",
                "plugin" => plugin.clone()
            ),
            plugin,
            calls: Mutex::new(HashMap::new()),
            durations: Mutex::new(HashMap::new()),
        }
    }

    pub fn record_call(&self, method: &'static str, result: &'static str, elapsed_secs: f64) {
        lock(&self.calls)
            .entry((method, result))
            .or_insert_with(|| {
                metrics::counter!(
                    "steve_plugin_calls_total",
                    "plugin" => self.plugin.clone(),
                    "method" => method,
                    "result" => result
                )
            })
            .increment(1);
        lock(&self.durations)
            .entry(method)
            .or_insert_with(|| {
                metrics::histogram!(
                    "steve_plugin_call_seconds",
                    "plugin" => self.plugin.clone(),
                    "method" => method
                )
            })
            .record(elapsed_secs);
    }

    pub fn set_inbound_backlog(&self, queued: usize) {
        self.inbound_backlog.set(queued as f64);
    }

    /// Forwards a validated `metrics.report` snapshot directly into the Hub's `steve_plugin_*`
    /// metric handles.
    pub fn record_forwarded(&self, snap: &DriverMetricsSnapshot) {
        if snap.upstream_requests > 0 {
            self.upstream_requests.increment(snap.upstream_requests);
        }
        if snap.upstream_errors > 0 {
            self.upstream_errors.increment(snap.upstream_errors);
        }
        for &ms in snap
            .upstream_latency_ms
            .iter()
            .take(MAX_METRIC_LATENCY_SAMPLES)
        {
            if ms.is_finite() && ms >= 0.0 {
                self.upstream_latency.record(ms / 1000.0);
            }
        }
        if snap.inbound_events > 0 {
            self.inbound_events.increment(snap.inbound_events);
        }
        if snap.outbound_events > 0 {
            self.outbound_events.increment(snap.outbound_events);
        }
        if let Some(depth) = snap.inbound_queue_depth {
            self.queue_depth.set(depth as f64);
        }
        if let Some(connected) = snap.upstream_connected {
            self.upstream_connected
                .set(if connected { 1.0 } else { 0.0 });
        }
        if snap.reconnects > 0 {
            self.upstream_reconnects.increment(snap.reconnects);
        }
    }
}
