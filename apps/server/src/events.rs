//! State-change events for `GET /api/v1/events`.
//!
//! Event IDs are `<epoch>-<seq>`. The epoch is random per server start, and
//! the bus keeps the most recent events. A client that reconnects with
//! `Last-Event-ID` gets what it missed replayed in order, or a single
//! `resync` event when that is impossible (the server restarted, or too many
//! events went by); it should then reload its state.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

const REPLAY: usize = 1024;

/// A state change.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub seq: u64,
    pub kind: &'static str,
    pub id: Uuid,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What a new subscriber gets.
pub struct Subscription {
    /// The reconnecting client cannot be brought up to date by replay.
    pub resync: bool,
    /// Missed events, oldest first.
    pub replay: Vec<Event>,
    pub live: broadcast::Receiver<Event>,
}

pub struct EventBus {
    epoch: u32,
    seq: AtomicU64,
    recent: Mutex<VecDeque<Event>>,
    tx: broadcast::Sender<Event>,
    closed: watch::Sender<bool>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let mut epoch = [0u8; 4];
        getrandom::getrandom(&mut epoch).expect("system random source");
        Self {
            epoch: u32::from_le_bytes(epoch),
            seq: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::with_capacity(REPLAY)),
            tx: broadcast::channel(256).0,
            closed: watch::channel(false).0,
        }
    }

    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// The SSE id of `event`.
    pub fn event_id(&self, event: &Event) -> String {
        format!("{:08x}-{}", self.epoch, event.seq)
    }

    pub fn publish(
        &self,
        kind: &'static str,
        id: Uuid,
        state: impl Into<String>,
        detail: Option<String>,
    ) {
        // Held across buffering and sending, so a subscriber sees each event
        // exactly once: either in its replay or on its live receiver.
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let event = Event {
            seq: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
            kind,
            id,
            state: state.into(),
            detail,
        };
        if recent.len() == REPLAY {
            recent.pop_front();
        }
        recent.push_back(event.clone());
        let _ = self.tx.send(event);
    }

    /// Subscribes, replaying what a client holding `last_event_id` missed.
    pub fn subscribe(&self, last_event_id: Option<&str>) -> Subscription {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let live = self.tx.subscribe();
        let Some(raw) = last_event_id else {
            return Subscription {
                resync: false,
                replay: Vec::new(),
                live,
            };
        };
        let parsed = raw.split_once('-').and_then(|(epoch, seq)| {
            Some((
                u32::from_str_radix(epoch, 16).ok()?,
                seq.parse::<u64>().ok()?,
            ))
        });
        let current = self.seq.load(Ordering::SeqCst);
        let replay = match parsed {
            Some((epoch, seen)) if epoch == self.epoch && seen <= current => {
                let oldest = recent.front().map_or(current + 1, |e| e.seq);
                // Everything after `seen` must still be buffered.
                (seen + 1 >= oldest || seen == current).then(|| {
                    recent
                        .iter()
                        .filter(|e| e.seq > seen)
                        .cloned()
                        .collect::<Vec<_>>()
                })
            }
            _ => None,
        };
        match replay {
            Some(replay) => Subscription {
                resync: false,
                replay,
                live,
            },
            None => Subscription {
                resync: true,
                replay: Vec::new(),
                live,
            },
        }
    }

    /// Resolves once [`Self::close`] is called.
    pub fn closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rx = self.closed.subscribe();
        async move {
            let _ = rx.wait_for(|closed| *closed).await;
        }
    }

    /// Ends open event streams so the admin listener can drain.
    pub fn close(&self) {
        self.closed.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_only_what_was_missed() {
        let bus = EventBus::new();
        bus.publish("job", Uuid::nil(), "queued", None);
        let first = bus.event_id(&bus.recent.lock().unwrap()[0]);
        bus.publish("job", Uuid::nil(), "running", None);
        bus.publish("job", Uuid::nil(), "succeeded", None);
        let sub = bus.subscribe(Some(&first));
        assert!(!sub.resync);
        let states: Vec<_> = sub.replay.iter().map(|e| e.state.as_str()).collect();
        assert_eq!(states, ["running", "succeeded"]);
    }

    #[test]
    fn up_to_date_client_gets_nothing() {
        let bus = EventBus::new();
        bus.publish("job", Uuid::nil(), "queued", None);
        let last = bus.event_id(&bus.recent.lock().unwrap()[0]);
        let sub = bus.subscribe(Some(&last));
        assert!(!sub.resync);
        assert!(sub.replay.is_empty());
    }

    #[test]
    fn other_epoch_or_garbage_or_overflow_resyncs() {
        let bus = EventBus::new();
        bus.publish("job", Uuid::nil(), "queued", None);
        let other = format!("{:08x}-1", bus.epoch().wrapping_add(1));
        assert!(bus.subscribe(Some(&other)).resync);
        assert!(bus.subscribe(Some("garbage")).resync);
        assert!(
            bus.subscribe(Some(&format!("{:08x}-99", bus.epoch())))
                .resync
        );

        let bus = EventBus::new();
        bus.publish("job", Uuid::nil(), "0", None);
        let first = bus.event_id(&bus.recent.lock().unwrap()[0]);
        for i in 0..REPLAY + 5 {
            bus.publish("job", Uuid::nil(), i.to_string(), None);
        }
        assert!(bus.subscribe(Some(&first)).resync);
    }

    #[tokio::test]
    async fn live_events_follow_the_replay_without_gaps() {
        let bus = EventBus::new();
        bus.publish("job", Uuid::nil(), "a", None);
        let first = bus.event_id(&bus.recent.lock().unwrap()[0]);
        bus.publish("job", Uuid::nil(), "b", None);
        let mut sub = bus.subscribe(Some(&first));
        bus.publish("job", Uuid::nil(), "c", None);
        assert_eq!(sub.replay.len(), 1);
        assert_eq!(sub.live.recv().await.unwrap().state, "c");
    }
}
