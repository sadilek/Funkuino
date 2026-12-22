//! Opt-in download progress for Studio.
//!
//! With `FUNKUINO_PROGRESS_FILE` set (Studio does so per agent session) the
//! current state is written to that file, at most twice a second:
//!
//! ```json
//! {"phase": "probe|download|merge|done", "item": 1, "total": 12,
//!  "title": "…", "bytes": 1, "bytesTotal": 2, "ts": 0.0}
//! ```
//!
//! Without the variable nothing here does anything.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::paths::env_value;
use crate::state_file::unix_time;

pub const ENV_VAR: &str = "FUNKUINO_PROGRESS_FILE";
const MIN_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    phase: &'static str,
    item: u64,
    total: u64,
    title: String,
    bytes: u64,
    bytes_total: Option<u64>,
    ts: f64,
}

/// What yt-dlp reports about the file in flight; None leaves a value alone.
#[derive(Default)]
pub struct Update {
    pub item: Option<u64>,
    pub total: Option<u64>,
    pub title: Option<String>,
    pub bytes: Option<u64>,
    pub bytes_total: Option<u64>,
    pub finished: bool,
}

pub struct Progress {
    path: Option<PathBuf>,
    snapshot: RefCell<Snapshot>,
    written: Cell<Option<Instant>>,
}

impl Progress {
    pub fn from_env() -> Self {
        Progress {
            path: env_value(ENV_VAR).map(PathBuf::from),
            snapshot: RefCell::new(Snapshot { phase: "probe", ..Snapshot::default() }),
            written: Cell::new(None),
        }
    }

    pub fn is_active(&self) -> bool {
        self.path.is_some()
    }

    pub fn phase(&self, phase: &'static str) {
        self.snapshot.borrow_mut().phase = phase;
        self.write(true);
    }

    pub fn item(&self, item: u64, total: u64, title: &str) {
        {
            let mut snapshot = self.snapshot.borrow_mut();
            let phase = snapshot.phase;
            *snapshot = Snapshot { phase, item, total, title: title.into(), ..Snapshot::default() };
        }
        self.write(true);
    }

    pub fn update(&self, update: Update) {
        {
            let mut snapshot = self.snapshot.borrow_mut();
            snapshot.item = update.item.unwrap_or(snapshot.item);
            snapshot.total = update.total.unwrap_or(snapshot.total);
            snapshot.title = update.title.unwrap_or_else(|| std::mem::take(&mut snapshot.title));
            if let Some(bytes) = update.bytes {
                snapshot.bytes = bytes;
                snapshot.bytes_total = if update.finished { Some(bytes) } else { update.bytes_total };
            }
        }
        self.write(update.finished);
    }

    /// Best effort: a download must never fail over its progress display.
    fn write(&self, now: bool) {
        let Some(path) = &self.path else { return };
        if !now && self.written.get().is_some_and(|at| at.elapsed() < MIN_INTERVAL) {
            return;
        }
        self.written.set(Some(Instant::now()));
        self.snapshot.borrow_mut().ts = unix_time();
        let tmp = path.with_extension("tmp");
        if let Ok(text) = serde_json::to_string(&*self.snapshot.borrow()) {
            // Renamed into place, so the reader never sees half of it.
            let _ = fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, path));
        }
    }
}
