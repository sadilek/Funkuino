//! One conversation: its log, the cards waiting for the user, and the worker
//! that feeds it to Claude Code one turn at a time.
//!
//! A session is an append-only file, `<config dir>/agent-sessions/<id>.jsonl`:
//! the events exactly as the browser replays them, plus `{"meta": …}` records of
//! which the last one counts. The meta holds Claude Code's own session id, so
//! the first turn after a restart continues that conversation. The log is ours
//! rather than a view of the CLI's transcript because the CLI deletes those
//! after a while, and they do not record what the user saw.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::claude::{self, Claude, Control};
use super::{policy, Shared};
use crate::paths;
use crate::state_file::unix_time;

/// In a session that was mid-turn when Studio stopped. Nothing goes on by
/// itself: that spends quota and touches the library.
const INTERRUPTED: &str =
    "Studio wurde beendet, während der Agent arbeitete. Schreib eine Nachricht, um weiterzumachen.";
const FORGOTTEN: &str =
    "Claude hat den Verlauf dieser Session nicht mehr (Claude Code löscht alte Verläufe). Der \
                         Agent beginnt ohne Erinnerung an das Bisherige.";

const CANCELLED: &str = "Abgebrochen";

fn is_active(status: &str) -> bool {
    ["running", "waiting_user"].contains(&status)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKind {
    Question,
    Permission,
}

struct Turn {
    /// What Claude gets, and what the user sees as their message.
    query: String,
    echo: String,
}

struct State {
    status: String,
    /// `{"seq", "event"}`, as logged and as replayed.
    events: Vec<Value>,
    claude_session: Option<String>,
    /// What "always allow" covers.
    always: BTreeSet<String>,
    cards: HashMap<String, (CardKind, oneshot::Sender<Value>)>,
    progress: Value,
    progress_seen: Option<std::time::SystemTime>,
    /// Worth looking at the progress file: a turn runs, or has just ended.
    progress_expected: bool,
    /// To the running CLI, if there is one.
    control: Option<Control>,
    worker: Option<JoinHandle<()>>,
}

pub struct Session {
    pub id: String,
    kind: String,
    model: String,
    label: String,
    pub created: f64,
    log: PathBuf,
    progress_file: PathBuf,
    shared: Arc<Shared>,
    /// Stop pressed while the CLI is still starting and cannot be told.
    cancelled: Notify,
    turns: mpsc::UnboundedSender<Turn>,
    queue: Mutex<Option<mpsc::UnboundedReceiver<Turn>>>,
    state: Mutex<State>,
}

pub fn logs_dir() -> PathBuf {
    paths::config_dir().join("agent-sessions")
}

pub fn short_id() -> String {
    Uuid::new_v4().simple().to_string()[..8].into()
}

impl Session {
    pub fn new(
        shared: Arc<Shared>,
        id: &str,
        kind: &str,
        model: &str,
        label: &str,
        created: f64,
    ) -> Arc<Self> {
        let (turns, queue) = mpsc::unbounded_channel();
        Arc::new(Session {
            id: id.into(),
            kind: kind.into(),
            model: model.into(),
            label: label.into(),
            created,
            log: logs_dir().join(format!("{id}.jsonl")),
            progress_file: paths::config_dir().join(format!("progress-{id}.json")),
            shared,
            cancelled: Notify::new(),
            turns,
            queue: Mutex::new(Some(queue)),
            state: Mutex::new(State {
                status: "running".into(),
                events: Vec::new(),
                claude_session: None,
                always: BTreeSet::new(),
                cards: HashMap::new(),
                progress: Value::Null,
                progress_seen: None,
                progress_expected: false,
                control: None,
                worker: None,
            }),
        })
    }

    /// A session of an earlier run, dormant until the next message. None if the
    /// file is not one, or belongs to another library: the CLI files its
    /// transcripts by working directory, so that could not be continued.
    pub fn restore(shared: Arc<Shared>, log: &Path) -> Option<Arc<Self>> {
        let text = fs::read(log).ok()?;
        let (mut meta, mut events) = (Value::Null, Vec::new());
        for line in String::from_utf8_lossy(&text).lines() {
            // A crash can tear the last line.
            let Ok(mut record) = serde_json::from_str::<Value>(line) else { continue };
            if record["meta"].is_object() {
                meta = record["meta"].take();
            } else if record["seq"].is_u64() && record["event"].is_object() {
                events.push(record);
            }
        }
        let id = log.file_stem()?.to_str()?;
        if meta["id"] != id || meta["dataDir"] != paths::data_root().to_string_lossy().as_ref() {
            return None;
        }
        let field = |key: &str, default: &str| meta[key].as_str().unwrap_or(default).to_string();
        let created = meta["created"].as_f64().unwrap_or_default();
        if !text.ends_with(b"\n") {
            // Close the torn line, or it would swallow the next one written.
            let _ = OpenOptions::new().append(true).open(log).and_then(|mut file| file.write_all(b"\n"));
        }
        let session = Session::new(
            shared,
            id,
            &field("kind", "chat"),
            &field("model", "sonnet"),
            &field("label", "Session"),
            created,
        );
        {
            let mut state = session.state();
            state.claude_session = meta["claudeSession"].as_str().map(str::to_string);
            state.always = serde_json::from_value(meta["always"].take()).unwrap_or_default();
            state.events = events;
        }
        Some(session)
    }

    /// Close what the previous run left open.
    pub fn settle(&self) {
        let mut state = self.state();
        let mut open: Vec<Value> = Vec::new();
        let mut status = "done".to_string();
        for event in state.events.iter().map(|record| &record["event"]) {
            match event["k"].as_str() {
                Some("question" | "permission") => open.push(event["requestId"].clone()),
                Some("resolved") => open.retain(|id| *id != event["requestId"]),
                Some("status") => status = event["status"].as_str().unwrap_or("done").into(),
                _ => {}
            }
        }
        state.status = status;
        for id in open {
            let label = "Nicht mehr aktiv (Studio wurde beendet)";
            self.emit(&mut state, json!({"k": "resolved", "requestId": id, "expired": true, "label": label}));
        }
        if is_active(&state.status) {
            self.emit(&mut state, json!({"k": "notice", "text": INTERRUPTED}));
            self.set_status(&mut state, "interrupted");
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // --- the log ---

    /// Send an event to the browser and keep it. Under the state lock, so the
    /// order in the log is the order of the sequence numbers.
    fn emit(&self, state: &mut State, event: Value) {
        let seq = self.shared.hub.emit(json!({"t": "agent.event", "sessionId": self.id, "event": event}));
        let record = json!({"seq": seq, "event": event});
        self.append(&record);
        state.events.push(record);
    }

    fn set_status(&self, state: &mut State, status: &str) {
        state.status = status.into();
        self.emit(state, json!({"k": "status", "status": status}));
    }

    pub fn save_meta(&self) {
        self.write_meta(&self.state());
    }

    fn write_meta(&self, state: &State) {
        self.append(&json!({"meta": {
            "id": self.id,
            "kind": self.kind,
            "model": self.model,
            "label": self.label,
            "created": self.created,
            "dataDir": paths::data_root(),
            "claudeSession": state.claude_session,
            "always": state.always,
        }}));
    }

    fn append(&self, record: &Value) {
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(logs_dir())?;
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log)?
                .write_all(format!("{record}\n").as_bytes())
        };
        if let Err(err) = write() {
            self.shared.warn_once(&format!("warning: cannot save agent session {}: {err}", self.id));
        }
    }

    pub fn events_since(&self, since: u64) -> Value {
        let state = self.state();
        let events: Vec<&Value> =
            state.events.iter().filter(|e| e["seq"].as_u64().is_some_and(|s| s > since)).collect();
        json!({"events": events, "status": state.status})
    }

    pub fn summary(&self) -> Value {
        let state = self.state();
        json!({"id": self.id, "label": self.label, "model": self.model, "status": state.status,
               "progress": state.progress, "created": self.created})
    }

    /// Pass on the download progress a command of this session reported since
    /// the last look.
    pub fn poll_progress(&self) {
        {
            let mut state = self.state();
            if !state.progress_expected {
                return;
            }
            // Once more after the turn, for the last snapshot.
            state.progress_expected = is_active(&state.status);
        }
        let Ok(modified) = self.progress_file.metadata().and_then(|meta| meta.modified()) else { return };
        let mut state = self.state();
        if state.progress_seen == Some(modified) {
            return;
        }
        let Some(progress) =
            fs::read(&self.progress_file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            return;
        };
        state.progress_seen = Some(modified);
        state.progress = progress.clone();
        self.shared.hub.emit(json!({"t": "intake.progress", "sessionId": self.id, "progress": progress}));
    }

    // --- cards ---

    /// Show a card and wait for the user. Null if it was withdrawn.
    async fn ask(self: &Arc<Self>, kind: CardKind, mut card: Value) -> Value {
        let id = short_id();
        let (answer, answered) = oneshot::channel();
        {
            let mut state = self.state();
            card["requestId"] = json!(id);
            state.cards.insert(id.clone(), (kind, answer));
            self.emit(&mut state, card);
            self.set_status(&mut state, "waiting_user");
        }
        // Dropped without an answer when the CLI withdraws the request or dies.
        let _open = OpenCard { session: self.clone(), id };
        answered.await.unwrap_or_default()
    }

    /// The user's answer; false if the card is not open any more.
    pub fn resolve(&self, id: &str, kind: CardKind, value: Value) -> bool {
        let mut state = self.state();
        if state.cards.get(id).is_none_or(|(open, _)| *open != kind) {
            return false;
        }
        self.close_card(&mut state, id, value);
        true
    }

    fn close_card(&self, state: &mut State, id: &str, value: Value) {
        let Some((kind, answer)) = state.cards.remove(id) else { return };
        let label = match kind {
            CardKind::Question => answer_label(&value),
            CardKind::Permission if value["interrupted"] == true => "Abgebrochen".into(),
            CardKind::Permission if value["allow"] != true => "Abgelehnt".into(),
            CardKind::Permission if value["always"] == true => "Immer erlaubt".into(),
            CardKind::Permission => "Erlaubt".into(),
        };
        self.emit(state, json!({"k": "resolved", "requestId": id, "label": label}));
        if state.cards.is_empty() {
            self.set_status(state, "running");
        }
        let _ = answer.send(value);
    }

    /// Answer the CLI's question whether a tool may run.
    async fn decide(self: Arc<Self>, tool: String, input: Value) -> Value {
        if tool == "AskUserQuestion" {
            let questions = input["questions"].clone();
            let answers =
                self.ask(CardKind::Question, json!({"k": "question", "questions": questions})).await;
            let answers = if answers.is_object() { answers } else { json!({}) };
            // The questions have to go back along with the answers.
            return json!({"behavior": "allow", "updatedInput": {"questions": questions, "answers": answers}});
        }
        let deny = |message: &str| json!({"behavior": "deny", "message": message});
        if policy::is_sync(&tool, &input) && (self.shared.sync_running)() {
            return deny("Sync läuft bereits");
        }
        let pattern = policy::always_pattern(&tool, &input);
        if pattern.as_ref().is_some_and(|pattern| self.state().always.contains(pattern)) {
            return json!({"behavior": "allow", "updatedInput": input});
        }
        let card = json!({
            "k": "permission",
            "tool": tool,
            "input": input,
            "summary": summarize_input(&tool, &input),
            "pattern": pattern, // null hides "Immer erlauben"
        });
        let decision = self.ask(CardKind::Permission, card).await;
        if decision["allow"] != true {
            return deny("Vom Nutzer abgelehnt");
        }
        // The card may have been open for a while.
        if policy::is_sync(&tool, &input) && (self.shared.sync_running)() {
            return deny("Sync läuft bereits");
        }
        if let Some(pattern) = pattern.filter(|_| decision["always"] == true) {
            let mut state = self.state();
            state.always.insert(pattern);
            self.write_meta(&state);
        }
        json!({"behavior": "allow", "updatedInput": input})
    }

    // --- turns ---

    /// Queue a turn; they run one after the other.
    pub fn post(self: &Arc<Self>, query: String, echo: String) {
        let _ = self.turns.send(Turn { query, echo });
        if let Some(queue) = self.queue.lock().unwrap_or_else(PoisonError::into_inner).take() {
            self.state().worker = Some(tokio::spawn(self.clone().work(queue)));
        }
    }

    async fn work(self: Arc<Self>, mut queue: mpsc::UnboundedReceiver<Turn>) {
        let mut claude: Option<Claude> = None;
        let mut busy = false;
        loop {
            let message = async {
                match &mut claude {
                    Some(claude) => claude.messages.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                // First, so a CLI that has gone is noticed before a turn is
                // sent to it.
                biased;
                message = message => match message {
                    Some(message) => {
                        if self.translate(&message) {
                            busy = false;
                        }
                    }
                    // The CLI is gone. The next turn starts another, which
                    // resumes the conversation.
                    None => {
                        self.state().control = None;
                        if let Some(mut dead) = claude.take().filter(|_| busy) {
                            self.fail(&dead.failure().await);
                        }
                        busy = false;
                    }
                },
                turn = queue.recv(), if !busy => {
                    let Some(turn) = turn else { return };
                    busy = self.begin(&mut claude, turn).await;
                }
            }
        }
    }

    /// Send a turn, starting the CLI if needed. True once it is on its way.
    async fn begin(self: &Arc<Self>, claude: &mut Option<Claude>, turn: Turn) -> bool {
        {
            let mut state = self.state();
            state.progress_expected = true;
            self.set_status(&mut state, "running");
            self.emit(&mut state, json!({"k": "user", "text": turn.echo}));
        }
        if claude.is_none() {
            let started = tokio::select! {
                biased;
                () = self.cancelled.notified() => Err(anyhow::anyhow!(CANCELLED)),
                started = self.connect() => started,
            };
            match started {
                Ok(started) => {
                    self.state().control = Some(started.control.clone());
                    *claude = Some(started);
                }
                Err(err) => {
                    self.fail(&err);
                    return false;
                }
            }
        }
        let sent = claude.as_ref().map(|claude| claude.control.user_message(&turn.query));
        if let Some(Err(err)) = sent {
            self.fail(&err);
            return false;
        }
        true
    }

    fn fail(&self, err: &anyhow::Error) {
        let mut state = self.state();
        self.emit(&mut state, json!({"k": "result", "error": format!("{err:#}")}));
        self.set_status(&mut state, "error");
    }

    async fn connect(self: &Arc<Self>) -> anyhow::Result<Claude> {
        let mut resume = self.state().claude_session.clone();
        if resume.as_ref().is_some_and(|id| !claude::has_transcript(id)) {
            self.emit(&mut self.state(), json!({"k": "notice", "text": FORGOTTEN}));
            resume = None;
        }
        let token = self.shared.token();
        let (allow, ask) = policy::rules();
        let options = claude::Options {
            model: &self.model,
            system_prompt: &policy::system_prompt(),
            allow: &allow,
            ask: &ask,
            resume: resume.as_deref(),
            cwd: paths::data_root(),
            env: vec![
                ("CLAUDE_CODE_OAUTH_TOKEN", token.unwrap_or_default().into()),
                // The permission rules match the bare name `funkuino`.
                ("PATH", crate::cli::path_with_funkuino()),
                (paths::ENV_DATA_DIR, paths::data_root().into()),
                (paths::ENV_CONFIG_DIR, paths::config_dir().into()),
                (crate::progress::ENV_VAR, self.progress_file.clone().into()),
            ],
        };
        let session = self.clone();
        let decide = Arc::new(move |tool, input| {
            Box::pin(session.clone().decide(tool, input)) as futures_util::future::BoxFuture<'static, Value>
        });
        Claude::start(&options, decide, policy::gate).await
    }

    /// Turn a message from the CLI into events. True if it ended the turn.
    fn translate(&self, message: &Value) -> bool {
        let mut state = self.state();
        let blocks = message["message"]["content"].as_array().into_iter().flatten();
        match message["type"].as_str() {
            Some("system") if message["subtype"] == "init" => self.note_claude_session(&mut state, message),
            Some("assistant") => {
                for block in blocks {
                    match block["type"].as_str() {
                        Some("text")
                            if block["text"].as_str().is_some_and(|text| !text.trim().is_empty()) =>
                        {
                            self.emit(&mut state, json!({"k": "text", "text": block["text"]}));
                        }
                        Some("tool_use") => {
                            let name = block["name"].as_str().unwrap_or_default();
                            let summary = summarize_input(name, &block["input"]);
                            self.emit(&mut state, json!({"k": "tool", "name": name, "summary": summary}));
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for block in blocks.filter(|block| block["type"] == "tool_result") {
                    self.emit(
                        &mut state,
                        json!({"k": "tool_result", "summary": summarize_result(&block["content"])}),
                    );
                }
            }
            Some("result") => {
                self.note_claude_session(&mut state, message);
                let failed = message["is_error"] == true;
                // Without a text after an interrupt, which counts as failed too.
                let said = message["result"].as_str().filter(|text| !text.is_empty());
                let error = failed.then(|| said.unwrap_or(CANCELLED));
                self.emit(
                    &mut state,
                    json!({"k": "result", "costUsd": message["total_cost_usd"], "turns": message["num_turns"],
                           "error": error}),
                );
                self.set_status(&mut state, if failed { "error" } else { "done" });
                return true;
            }
            _ => {}
        }
        false
    }

    fn note_claude_session(&self, state: &mut State, message: &Value) {
        let id = message["session_id"].as_str().filter(|id| !id.is_empty());
        if id.is_some() && id != state.claude_session.as_deref() {
            state.claude_session = id.map(str::to_string);
            self.write_meta(state);
        }
    }

    /// Stop the running turn. Fails if Claude Code does not react.
    pub async fn interrupt(&self) -> anyhow::Result<()> {
        let control = {
            let mut state = self.state();
            for id in state.cards.keys().cloned().collect::<Vec<_>>() {
                let question = state.cards[&id].0 == CardKind::Question;
                let answer = if question { json!({}) } else { json!({"allow": false, "interrupted": true}) };
                self.close_card(&mut state, &id, answer);
            }
            if state.control.is_none() && is_active(&state.status) {
                self.cancelled.notify_one();
            }
            state.control.clone()
        };
        match control {
            Some(control) => control.interrupt().await,
            None => Ok(()),
        }
    }

    /// Stop working. The log stays, unless deleted with `delete_log`.
    pub fn close(&self) {
        let worker = {
            let mut state = self.state();
            // Left open in the log, so the next start says why they expired.
            state.cards.clear();
            state.control = None;
            state.worker.take()
        };
        if let Some(worker) = worker {
            worker.abort(); // drops the CLI, which ends it
        }
        let _ = fs::remove_file(&self.progress_file);
    }

    pub fn delete_log(&self) {
        let _ = fs::remove_file(&self.log);
    }
}

/// Closes a card nobody can answer any more.
struct OpenCard {
    session: Arc<Session>,
    id: String,
}

impl Drop for OpenCard {
    fn drop(&mut self) {
        let mut state = self.session.state();
        if state.cards.remove(&self.id).is_some() {
            let id = &self.id;
            self.session.emit(&mut state, json!({"k": "resolved", "requestId": id, "label": CANCELLED}));
            // The CLI withdrew it and goes on.
            if state.cards.is_empty() && state.status == "waiting_user" {
                self.session.set_status(&mut state, "running");
            }
        }
    }
}

pub fn now() -> f64 {
    unix_time()
}

fn answer_label(answers: &Value) -> String {
    let text = |value: &Value| value.as_str().map_or_else(|| value.to_string(), str::to_string);
    let picked: Vec<String> = answers
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, answer)| match answer {
            Value::Array(several) => several.iter().map(text).collect::<Vec<_>>().join("/"),
            one => text(one),
        })
        .collect();
    if picked.is_empty() {
        "Abgebrochen".into()
    } else {
        format!("Beantwortet: {}", picked.join(" · "))
    }
}

/// One line that says what a tool call does.
fn summarize_input(tool: &str, input: &Value) -> String {
    if tool == "Bash" {
        return input["command"].as_str().unwrap_or_default().trim().into();
    }
    ["file_path", "path", "pattern", "url", "notebook_path"]
        .iter()
        .find_map(|key| input[*key].as_str().filter(|text| !text.is_empty()))
        .map_or_else(|| input.to_string().chars().take(200).collect(), str::to_string)
}

fn summarize_result(content: &Value) -> String {
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            parts.iter().filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join(" ")
        }
        _ => String::new(),
    };
    text.trim().replace('\n', " ").chars().take(200).collect()
}
