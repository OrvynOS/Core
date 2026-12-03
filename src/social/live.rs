//! Live events for Orvyn Social's apps: a new notification (with the unread count), a direct
//! message, someone typing, a message read. The API streams a member's events to their open apps
//! (GET /api/social/stream); apps that can't stream poll, so nothing depends on this.
//!
//! Events live in this process only: each API instance streams what happened through it, and the
//! apps' polling covers the rest.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::broadcast;

/// (subject, event)
pub type Event = (String, Value);

static BUS: LazyLock<broadcast::Sender<Event>> = LazyLock::new(|| broadcast::channel(2048).0);

/// Send an event to one member's open apps. Nobody listening is fine.
pub fn publish(subject: &str, event: Value) {
    let _ = BUS.send((subject.to_string(), event));
}

/// Every event; the stream keeps the ones for its member.
pub fn subscribe() -> broadcast::Receiver<Event> {
    BUS.subscribe()
}

const TYPING_FOR: Duration = Duration::from_secs(6);

/// Who's typing in which conversation, and since when.
static TYPING: LazyLock<Mutex<HashMap<(i64, String), Instant>>> = LazyLock::new(Default::default);

pub fn set_typing(conversation: i64, subject: &str) {
    let mut t = TYPING.lock().unwrap();
    t.retain(|_, at| at.elapsed() < TYPING_FOR);
    t.insert((conversation, subject.to_string()), Instant::now());
}

pub fn stop_typing(conversation: i64, subject: &str) {
    TYPING.lock().unwrap().remove(&(conversation, subject.to_string()));
}

/// Whether `subject` typed in the conversation in the last few seconds.
pub fn is_typing(conversation: i64, subject: &str) -> bool {
    TYPING.lock().unwrap().get(&(conversation, subject.to_string())).is_some_and(|at| at.elapsed() < TYPING_FOR)
}
