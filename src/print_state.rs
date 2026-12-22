//! Which covers have already been printed (`status/print-history.json`).
//!
//! Printing is independent of any box, so there is one history per library. It
//! records size and mtime per printed cover, which is what lets a bare
//! `funkuino cards` mean "everything new since last time", plus one undo entry
//! per run.

use std::path::PathBuf;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::files::nfc;
use crate::paths;
use crate::state_file::{self, LoadStatus, StateFile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Printed {
    Yes,
    /// Printed before, but the image has changed since.
    Changed,
    No,
}

impl Printed {
    pub fn label(self) -> &'static str {
        match self {
            Printed::Yes => "printed",
            Printed::Changed => "changed",
            Printed::No => "new",
        }
    }
}

/// A cover as the history records it: path below `card-covers/`, size, mtime.
#[derive(Clone, Debug)]
pub struct CoverStamp {
    pub rel: String,
    pub size: u64,
    pub mtime: f64,
}

pub struct PrintState {
    file: StateFile,
    printed: Map<String, Value>,
    /// Newest last. Each holds `at`, `changes` (cover -> the entry it had
    /// before, null if none) and `out` (a sheet) or `url` (an order's page).
    pub runs: Vec<Value>,
    pub load_status: LoadStatus,
}

fn marks_something(run: &Value) -> bool {
    run["changes"].as_object().is_some_and(|c| !c.is_empty())
}

impl PrintState {
    pub fn path() -> PathBuf {
        paths::status_dir().join("print-history.json")
    }

    pub fn load() -> Self {
        Self::load_from(Self::path())
    }

    pub fn load_from(path: PathBuf) -> Self {
        let (mut data, load_status) = state_file::read(&path);
        let mut take = |key: &str| data.remove(key).unwrap_or_default();
        PrintState {
            file: StateFile::new(path),
            printed: serde_json::from_value(take("printed")).unwrap_or_default(),
            runs: serde_json::from_value(take("runs")).unwrap_or_default(),
            load_status,
        }
    }

    pub fn save(&mut self) -> Result<()> {
        let payload = state_file::sorted(json!({"printed": self.printed, "runs": self.runs}));
        self.file.save(&state_file::to_json(&payload, "  ")?)
    }

    pub fn status(&self, cover: &CoverStamp) -> Printed {
        match self.printed.get(&nfc(&cover.rel)) {
            None => Printed::No,
            // Filesystems round timestamps differently.
            Some(entry)
                if entry["size"].as_u64() == Some(cover.size)
                    && (entry["mtime"].as_f64().unwrap_or(0.0) - cover.mtime).abs() < 1.0 =>
            {
                Printed::Yes
            }
            Some(_) => Printed::Changed,
        }
    }

    /// Mark covers printed and append one undo entry for the batch. `fields`
    /// says what the run produced (`out`, or `type` and `url`).
    pub fn mark_run(&mut self, covers: &[CoverStamp], when: &str, fields: Map<String, Value>) {
        let mut changes = Map::new();
        for cover in covers {
            let key = nfc(&cover.rel);
            let before = self.printed.insert(key.clone(), json!({"size": cover.size, "mtime": cover.mtime}));
            changes.entry(key).or_insert(before.unwrap_or(Value::Null));
        }
        let mut run =
            Map::from_iter([("at".into(), json!(when)), ("changes".into(), Value::Object(changes))]);
        run.extend(fields);
        self.runs.push(Value::Object(run));
    }

    /// Revert the newest run and return it. One that marks nothing any more is
    /// an order's page kept by `forget_under`, and is skipped.
    pub fn undo_last(&mut self) -> Option<Value> {
        let index = self.runs.iter().rposition(marks_something)?;
        let run = self.runs.remove(index);
        for (key, before) in run["changes"].as_object().into_iter().flatten() {
            if before.is_null() {
                self.printed.remove(key);
            } else {
                self.printed.insert(key.clone(), before.clone());
            }
        }
        Some(run)
    }

    pub fn last_run(&self) -> Option<&Value> {
        self.runs.iter().rev().find(|run| marks_something(run))
    }

    /// Forget covers at or below `prefix` (empty: all) and return how many. The
    /// undo history is pruned too, so a later undo cannot bring one back. A run
    /// with an order's page stays: the order exists whatever the history says,
    /// and the page is noted nowhere else.
    pub fn forget_under(&mut self, prefix: &str) -> usize {
        let prefix = nfc(prefix);
        let keep = |key: &String| {
            !(prefix.is_empty()
                || key.strip_prefix(prefix.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/')))
        };
        let before = self.printed.len();
        self.printed.retain(|key, _| keep(key));
        for run in &mut self.runs {
            if let Some(changes) = run["changes"].as_object_mut() {
                changes.retain(|key, _| keep(key));
            }
        }
        self.runs.retain(|run| marks_something(run) || run["url"].is_string());
        before - self.printed.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(rel: &str, size: u64) -> CoverStamp {
        CoverStamp { rel: rel.into(), size, mtime: 100.0 }
    }

    fn empty() -> PrintState {
        PrintState::load_from(PathBuf::from("/nonexistent/print-history.json"))
    }

    #[test]
    fn undo_restores_the_state_before_each_run() {
        let mut state = empty();
        state.mark_run(&[stamp("a.jpg", 1)], "t1", Map::new());
        state.mark_run(&[stamp("a.jpg", 2), stamp("b.jpg", 1)], "t2", Map::new());
        assert_eq!(state.status(&stamp("a.jpg", 1)), Printed::Changed);
        assert_eq!(state.undo_last().unwrap()["at"], "t2");
        assert_eq!(state.status(&stamp("a.jpg", 1)), Printed::Yes);
        assert_eq!(state.status(&stamp("b.jpg", 1)), Printed::No);
        state.undo_last();
        assert_eq!(state.status(&stamp("a.jpg", 1)), Printed::No);
        assert!(state.undo_last().is_none());
    }

    #[test]
    fn forgetting_prunes_undo_but_keeps_order_pages() {
        let mut state = empty();
        state.mark_run(&[stamp("Bibi/1.jpg", 1), stamp("Bibi2/1.jpg", 1)], "t1", Map::new());
        let order = Map::from_iter([("url".to_string(), json!("https://shop/p/1"))]);
        state.mark_run(&[stamp("Bibi/2.jpg", 1)], "t2", order);
        assert_eq!(state.forget_under("Bibi"), 2);
        assert_eq!(state.runs.len(), 2);
        assert_eq!(state.undo_last().unwrap()["at"], "t1");
        assert!(state.undo_last().is_none());
        assert_eq!(state.runs.len(), 1);
    }
}
