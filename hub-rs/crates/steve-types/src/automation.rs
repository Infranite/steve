//! Group 8 owns events and reasons for flows, flow runs, signals and calendars.
//! Associated ID labels (FlowId, FlowRunId, SignalId, CalendarId) are all defined centrally in `id.rs`.

use crate::*;
use serde::Serialize;

reasons! {
    pub enum CalendarReason = "calendar" {
        NotIcs = not_ics [Invalid] (),
        Subscribed = subscribed [Conflict] (),
        FreeBusyOnly = free_busy_only [Invalid] (),
    }
    retired {}
}

pub const REASONS: &[ReasonSet] = &[CalendarReason::SET];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AutomationEvent {
    #[serde(rename = "signal")]
    Signal { id: SignalId, ws: WorkspaceId },
    #[serde(rename = "flow")]
    Flow { id: FlowId, ws: WorkspaceId },
    #[serde(rename = "run")]
    Run {
        id: FlowRunId,
        flow_id: FlowId,
        ws: WorkspaceId,
    },
    #[serde(rename = "calendar")]
    Calendar { id: CalendarId, ws: WorkspaceId },
}

impl Scoped for AutomationEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Signal { ws, .. } => Scope::Ws(ws.clone()),
            Self::Flow { ws, .. } => Scope::Ws(ws.clone()),
            Self::Run { ws, .. } => Scope::Ws(ws.clone()),
            Self::Calendar { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl AutomationEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Signal { .. } => "signal",
            Self::Flow { .. } => "flow",
            Self::Run { .. } => "run",
            Self::Calendar { .. } => "calendar",
        }
    }
}

impl AutomationEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Signal { id, .. } => Some(id.as_str()),
            Self::Flow { id, .. } => Some(id.as_str()),
            Self::Run { id, .. } => Some(id.as_str()),
            Self::Calendar { id, .. } => Some(id.as_str()),
        }
    }
}
