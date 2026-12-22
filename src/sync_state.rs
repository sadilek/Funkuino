//! The upload manifest: what was last sent to each box.
//!
//! A box cannot report file sizes cheaply, so "did this file change?" is
//! answered by a local record of size and mtime at upload. There is one per
//! box, keyed by MAC address, so a box reached by name or by IP shares one.
//!
//! An upload writes a `pending` marker *before* it starts and size+mtime after
//! it is confirmed. An interrupted one is therefore sent again, never trusted.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::state_file::{self, LoadStatus, StateFile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Pending,
    Synced { size: u64, mtime: i64 },
}

impl Entry {
    fn from_json(value: &Value) -> Option<Self> {
        if value["pending"].as_bool().unwrap_or(false) {
            return Some(Entry::Pending);
        }
        let mtime =
            value["mtime"].as_i64().or_else(|| value["mtime"].as_f64().map(|m| m as i64)).unwrap_or(0);
        Some(Entry::Synced { size: value["size"].as_u64()?, mtime })
    }

    fn to_json(self) -> Value {
        match self {
            Entry::Pending => json!({"pending": true}),
            Entry::Synced { size, mtime } => json!({"size": size, "mtime": mtime}),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SyncState {
    file: StateFile,
    pub device_id: String,
    /// The address last used to reach the box; a label only.
    pub host: String,
    files: BTreeMap<String, Entry>,
    pub load_status: LoadStatus,
    /// Came out of a damaged manifest, and no run has completed since.
    uncertain: bool,
}

impl SyncState {
    pub fn file_name(device_id: &str) -> String {
        let safe: String = device_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
            .collect();
        format!("sync-{}.json", if safe.is_empty() { "device" } else { &safe })
    }

    pub fn load(dir: &Path, device_id: &str, host: &str) -> Self {
        let path = dir.join(Self::file_name(device_id));
        let (data, load_status) = state_file::read(&path);
        let field = |key: &str| data.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let empty = Map::new();
        let saved = data.get("files").and_then(Value::as_object).unwrap_or(&empty);
        let mut files = BTreeMap::new();
        // Keys used to follow a root folder without its leading slash; an
        // absolute key was written later and wins.
        for (key, value) in saved
            .iter()
            .filter(|(k, _)| !k.starts_with('/'))
            .chain(saved.iter().filter(|(k, _)| k.starts_with('/')))
        {
            if let Some(entry) = Entry::from_json(value) {
                files.insert(format!("/{}", key.trim_start_matches('/')), entry);
            }
        }
        SyncState {
            device_id: field("device_id").unwrap_or(device_id).to_string(),
            host: if host.is_empty() { field("host").unwrap_or_default() } else { host }.to_string(),
            file: StateFile::new(path),
            files,
            load_status,
            uncertain: data.get("uncertain") == Some(&Value::Bool(true))
                || matches!(load_status, LoadStatus::Recovered | LoadStatus::Lost),
        }
    }

    pub fn save(&mut self) -> Result<()> {
        let files: Map<String, Value> = self.files.iter().map(|(k, e)| (k.clone(), e.to_json())).collect();
        let mut payload = json!({"device_id": self.device_id, "host": self.host, "files": files});
        if self.uncertain {
            payload["uncertain"] = true.into();
        }
        self.file.save(&state_file::to_json(&payload, " ")?)
    }

    /// Whether a file on the box that this manifest lacks was put there by
    /// someone else. Our own uploads always leave a pending marker first, but a
    /// recovered or lost manifest may have lost it, so such a file could be our
    /// own truncated upload. That stays so until a run went through completely.
    pub fn knows_own_uploads(&self) -> bool {
        !self.uncertain
    }

    /// A whole mirror went through: every local file has an entry again.
    pub fn completed(&mut self) -> Result<()> {
        self.uncertain = false;
        self.save()
    }

    pub fn get(&self, remote: &str) -> Option<Entry> {
        self.files.get(remote).copied()
    }

    /// An upload was started and never confirmed.
    pub fn is_pending(&self, remote: &str) -> bool {
        self.get(remote) == Some(Entry::Pending)
    }

    /// Fully uploaded, same size, and not modified since.
    pub fn is_unchanged(&self, remote: &str, size: u64, mtime: i64) -> bool {
        matches!(self.get(remote), Some(Entry::Synced { size: s, mtime: m }) if s == size && m >= mtime)
    }

    /// Persisted at once, so a crash mid-upload is remembered.
    pub fn mark_pending(&mut self, remote: &str) -> Result<()> {
        self.files.insert(remote.into(), Entry::Pending);
        self.save()
    }

    pub fn mark_synced(&mut self, remote: &str, size: u64, mtime: i64) -> Result<()> {
        self.adopt(remote, size, mtime);
        self.save()
    }

    /// Trust a file already on the box. Not saved per call: an interrupted run
    /// derives it again.
    pub fn adopt(&mut self, remote: &str, size: u64, mtime: i64) {
        self.files.insert(remote.into(), Entry::Synced { size, mtime });
    }

    pub fn forget(&mut self, remote: &str) -> Result<()> {
        self.files.remove(remote);
        self.save()
    }
}
