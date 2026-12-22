//! The Claude agent embedded in Studio: runs the user's own Claude Code CLI and
//! turns its conversation into events for the browser.
//!
//! `claude` speaks the CLI's protocol, `session` is one conversation, `policy`
//! says what it may do, and `shell` reads command lines for that.

mod claude;
mod policy;
mod session;
mod shell;

use std::fs;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

pub use claude::find_cli;
pub use session::{CardKind, Session};

use crate::files;
use crate::studio::hub::Hub;
use session::{logs_dir, now, short_id};

/// What every session needs from Studio.
pub struct Shared {
    pub hub: Arc<Hub>,
    /// Is a sync of Studio's own talking to the box?
    pub sync_running: Box<dyn Fn() -> bool + Send + Sync>,
    /// Never logged, never sent to the browser.
    token: Mutex<Option<String>>,
    warned: Mutex<bool>,
}

impl Shared {
    fn token(&self) -> Option<String> {
        self.token.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn warn_once(&self, text: &str) {
        if !std::mem::replace(&mut *self.warned.lock().unwrap_or_else(PoisonError::into_inner), true) {
            err!("{text}");
        }
    }
}

pub struct Agent {
    shared: Arc<Shared>,
    /// Oldest first.
    sessions: Mutex<Vec<Arc<Session>>>,
}

impl Agent {
    pub fn new(
        hub: Arc<Hub>,
        token: Option<String>,
        sync_running: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let shared = Shared { hub, sync_running, token: Mutex::new(token), warned: Mutex::new(false) };
        Agent { shared: Arc::new(shared), sessions: Mutex::default() }
    }

    fn sessions(&self) -> MutexGuard<'_, Vec<Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bring back the sessions of earlier runs, dormant: no process, nothing
    /// spent until the next message.
    pub fn restore(&self) {
        let logs = files::with_extension(&logs_dir(), "jsonl");
        let mut found: Vec<_> =
            logs.iter().filter_map(|log| Session::restore(self.shared.clone(), log)).collect();
        found.sort_by(|a, b| a.created.total_cmp(&b.created));
        found.iter().for_each(|session| session.settle());
        *self.sessions() = found;
    }

    pub fn has_token(&self) -> bool {
        self.shared.token().is_some()
    }

    /// Sessions that already run keep the token they started with.
    pub fn set_token(&self, token: Option<String>) {
        *self.shared.token.lock().unwrap_or_else(PoisonError::into_inner) = token;
    }

    pub fn start_intake(&self, model: &str, url: &str) -> String {
        self.start("url", model, url, policy::intake_prompt(url), url)
    }

    pub fn start_chat(&self, model: &str, text: &str) -> String {
        self.start(
            "chat",
            model,
            text.trim().lines().next().unwrap_or("Chat"),
            policy::chat_prompt(text),
            text,
        )
    }

    fn start(&self, kind: &str, model: &str, label: &str, query: String, echo: &str) -> String {
        let label: String = label.chars().take(60).collect();
        let session = Session::new(self.shared.clone(), &short_id(), kind, model, &label, now());
        session.save_meta();
        self.sessions().push(session.clone());
        session.post(query, echo.into());
        session.id.clone()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions().iter().find(|session| session.id == id).cloned()
    }

    pub fn remove(&self, id: &str) -> bool {
        let mut sessions = self.sessions();
        let Some(index) = sessions.iter().position(|session| session.id == id) else { return false };
        let session = sessions.remove(index);
        session.close();
        session.delete_log();
        true
    }

    pub fn summaries(&self) -> Vec<Value> {
        self.sessions().iter().map(|session| session.summary()).collect()
    }

    pub fn poll_progress(&self) {
        // Cloned, so the list is not locked while files are read.
        let sessions = self.sessions().clone();
        sessions.iter().for_each(|session| session.poll_progress());
    }

    pub fn shutdown(&self) {
        self.sessions().drain(..).for_each(|session| session.close());
    }
}

/// Drop progress files a killed run left behind.
pub fn remove_stale_progress() {
    for file in files::with_extension(crate::paths::config_dir(), "json") {
        if files::file_name(&file).starts_with("progress-") {
            let _ = fs::remove_file(file);
        }
    }
}
