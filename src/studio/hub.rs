//! Events on their way to every open browser tab.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::state_file::unix_time;

/// How far a stalled tab may fall behind before it loses its oldest events.
const BACKLOG: usize = 500;

pub struct Hub {
    events: broadcast::Sender<Arc<str>>,
    seq: Mutex<u64>,
}

impl Default for Hub {
    fn default() -> Self {
        Hub {
            events: broadcast::channel(BACKLOG).0,
            // Starts at the clock (ms), not 0, so it keeps rising across
            // restarts: agent sessions come back with the numbers of the run
            // that logged them, and a tab left open skips any it has seen.
            seq: Mutex::new((unix_time() * 1000.0) as u64),
        }
    }
}

impl Hub {
    /// Number a message and send it to every tab. Usable from any thread.
    pub fn emit(&self, mut message: Value) -> u64 {
        // Held while sending, so tabs get the numbers in order.
        let mut seq = self.seq.lock().unwrap_or_else(PoisonError::into_inner);
        *seq += 1;
        message["seq"] = json!(*seq);
        let _ = self.events.send(message.to_string().into()); // no tab is fine
        *seq
    }

    /// The state behind /api/state is not what it was.
    pub fn state_changed(&self) {
        self.emit(json!({"t": "state.changed"}));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.events.subscribe()
    }
}
