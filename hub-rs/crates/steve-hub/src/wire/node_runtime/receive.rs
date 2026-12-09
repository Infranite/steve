//! T3, receiving: a batch of the Node's events ([`Sink`]) is applied as it comes, in one
//! transaction, and what is applied is acknowledged once it committed.
//!
//! Each stream's events go in order of their position: one at or below what is applied is a
//! resend (skipped), one past the next position waits for the Node to send what comes before it
//! (the stream stops there; the Node sends what was not acknowledged again). Each event is applied
//! in a scope of its own: one that fails is rolled back alone and faults its stream for good (its
//! session is told), while the batch's other streams go on. A faulted stream's events are
//! acknowledged unapplied, so the Node lets them go.

use super::*;
use steve_store::{Fault, FaultNote};

/// The Hub's side of the Node's event stream.
pub struct Sink(pub std::sync::Weak<NodeRuntime>);

#[async_trait]
impl EventSink for Sink {
    async fn commit(&self, batch: EventBatch) -> ApiResult<EventAck> {
        let Some(rt) = self.0.upgrade() else {
            return Err(Error::new(Code::Unavailable, "the hub is gone"));
        };
        tokio::task::spawn_blocking(move || {
            rt.receive(&batch)
                .map_err(|e| Error::new(Code::Internal, e.to_string()))
        })
        .await
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?
    }
}

impl NodeRuntime {
    // ── T3: receiving ──

    /// Applies a batch from the Node; acknowledges, per stream, what is applied (and what a faulted
    /// stream received). What was applied is told after the commit, in the order it was applied
    /// ([`Self::tell_later`]), without holding up the acknowledgement.
    pub(super) fn receive(&self, batch: &EventBatch) -> Result<EventAck, StoreError> {
        if batch.events.is_empty() {
            // the Node checking the Hub is there: nothing to write
            return Ok(EventAck { durable: vec![] });
        }
        let started = std::time::Instant::now();
        let received = self.clock.now();
        // the streams in the order they first come, each with its events by position
        let mut streams: Vec<(&StreamId, &Epoch, Vec<&NodeEvent>)> = vec![];
        for e in &batch.events {
            let (stream, epoch) = (&e.cursor.stream, &e.cursor.epoch);
            match streams
                .iter_mut()
                .find(|(s, x, _)| *s == stream && *x == epoch)
            {
                Some((_, _, evs)) => evs.push(e),
                None => streams.push((stream, epoch, vec![e])),
            }
        }
        for (_, _, evs) in &mut streams {
            evs.sort_by_key(|e| e.cursor.seq);
        }
        let mut tools_missing = 0u64;
        let mut classifier_warn = 0u64;
        let mut classifier_error = 0u64;
        let mut cancel_upgrades = 0u64;
        let (ack, applied) = self.write(|w| {
            tools_missing = 0;
            classifier_warn = 0;
            classifier_error = 0;
            cancel_upgrades = 0;
            let mut durable = vec![];
            let mut applied = false;
            for (stream, epoch, evs) in &streams {
                let k = StreamKey {
                    node: self.node_id.as_str(),
                    stream: stream.as_str(),
                    epoch: epoch.as_str(),
                };
                let session = evs.iter().find_map(|e| ev_session(e));
                let st = w.streams().open(k, session.as_deref())?;
                let (mut at, mut faulted, mut heard) = (st.applied, st.faulted, 0);
                for e in evs {
                    let seq = e.cursor.seq as i64;
                    heard = heard.max(seq);
                    if faulted || seq <= at {
                        continue;
                    }
                    if seq != at + 1 {
                        break;
                    }
                    let mark = self.staged_mark();
                    match w.scope(|w| self.apply_one(w, e, received)) {
                        Ok(upgraded) => {
                            if upgraded {
                                cancel_upgrades += 1;
                            }
                            applied = true;
                            at = seq;
                            match &e.body {
                                EventBody::Diagnostic { code, .. }
                                    if code == STEVE_TOOLS_MISSING =>
                                {
                                    tools_missing += 1;
                                }
                                EventBody::Diagnostic { code, severity, .. }
                                    if code == AUTO_MODE_CLASSIFIER_UNAVAILABLE =>
                                {
                                    if matches!(severity, Severity::Error) {
                                        classifier_error += 1;
                                    } else {
                                        classifier_warn += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                        // the database failing is not this event's fault: the whole batch
                        // rolls back and the Node sends it again
                        Err(why) if why.is_storage_failure() => return Err(why),
                        Err(why) => {
                            self.unstage(mark);
                            self.fault(w, k, e, &why, received)?;
                            faulted = true;
                        }
                    }
                }
                if at > st.applied {
                    w.streams().applied(k, at)?;
                }
                let acked = if faulted { heard.max(at) } else { at };
                if acked > 0 {
                    durable.push(Watermark {
                        stream: (*stream).clone(),
                        epoch: (*epoch).clone(),
                        seq: acked as u64,
                    });
                }
            }
            Ok((EventAck { durable }, applied))
        })?;
        if tools_missing > 0 {
            metrics::counter!("steve_session_steve_tools_missing_total").increment(tools_missing);
        }
        if classifier_warn > 0 {
            metrics::counter!(
                "steve_session_auto_mode_unavailable_total",
                "severity" => "warning",
            )
            .increment(classifier_warn);
        }
        if classifier_error > 0 {
            metrics::counter!(
                "steve_session_auto_mode_unavailable_total",
                "severity" => "error",
            )
            .increment(classifier_error);
        }
        if cancel_upgrades > 0 {
            metrics::counter!("steve_hub_node_cancel_upgrade_dispatched_total")
                .increment(cancel_upgrades);
        }
        self.meters.commits.increment(1);
        self.meters.events.record(batch.events.len() as f64);
        self.meters.seconds.record(started.elapsed().as_secs_f64());
        if applied {
            self.wake_send.notify_one();
        }
        Ok(ack)
    }

    /// `e` could not be applied (`why`): its stream is faulted with it, and the session it carries,
    /// if one of this Node's, is told once that its Node events stop and its open turn is never
    /// run again ([`Self::is_uncertain`]); its realtime output has a gap from here.
    fn fault(
        &self,
        w: &mut W<'_>,
        k: StreamKey<'_>,
        e: &NodeEvent,
        why: &StoreError,
        received: i64,
    ) -> Result<(), StoreError> {
        let session = ev_session(e);
        let reason = why.to_string();
        let fresh = w.streams().fault(
            k,
            Fault::Failed,
            FaultNote {
                session: session.as_deref(),
                event: Some(e.id.as_str()),
                reason: Some(&reason),
            },
        )?;
        if !fresh {
            return Ok(());
        }
        tracing::error!(
            "node {}: stream {} epoch {} seq {} ({}) not applied: {reason}; the stream is faulted",
            k.node,
            k.stream,
            k.epoch,
            e.cursor.seq,
            e.id
        );
        self.realtime_gap_in(w, e, received)?;
        let Some(session) = session else {
            return Ok(());
        };
        if w.runtime().on_node(&session, self.node_id.as_str())? {
            // `faulted`: the page offers the way forward (a new session, or closing this one)
            w.events().add(
                &session,
                "system",
                json!({
                    "text": steve_i18n::t!("hub.node.faulted"),
                    "faulted": true,
                }),
                None,
                received,
            )?;
        }
        Ok(())
    }
}
