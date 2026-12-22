//! One running Claude Code CLI, spoken to in its stream-json protocol.
//!
//! Each side writes one JSON object per line. Besides the conversation there
//! are *control requests* in both directions: we initialise and interrupt; the
//! CLI asks whether a tool may run (`can_use_tool`) and reports the hooks we
//! registered (`hook_callback`). Its stdin stays open for as long as the
//! session lives, because the answers to those travel over it too.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::paths::{home, which};

const START_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Decides whether a tool may run: (tool, input) -> the protocol's answer.
pub type Decide = Arc<dyn Fn(String, Value) -> BoxFuture<'static, Value> + Send + Sync>;
/// Answers the PreToolUse hook for Bash.
pub type Hook = fn(&Value) -> Value;

/// The CLI is the user's own installation.
pub fn find_cli() -> Option<PathBuf> {
    which("claude").or_else(|| {
        let candidates = [
            home().join(".local/bin/claude"),
            "/usr/local/bin/claude".into(),
            "/opt/homebrew/bin/claude".into(),
            home().join(".claude/local/claude"),
            home().join(".npm-global/bin/claude"),
        ];
        candidates.into_iter().find(|path| path.is_file())
    })
}

pub struct Options<'a> {
    pub model: &'a str,
    /// Appended to Claude Code's own system prompt.
    pub system_prompt: &'a str,
    pub allow: &'a [String],
    pub ask: &'a [String],
    /// Continue this conversation.
    pub resume: Option<&'a str>,
    pub cwd: &'a Path,
    pub env: Vec<(&'static str, std::ffi::OsString)>,
}

fn command(options: &Options) -> Result<Command> {
    let cli = find_cli().context("Claude Code CLI nicht gefunden")?;
    let mut command = Command::new(cli);
    command
        .args(["--output-format", "stream-json", "--input-format", "stream-json", "--verbose"])
        .arg(format!("--append-system-prompt={}", options.system_prompt))
        .arg(format!("--allowedTools={}", options.allow.join(",")))
        .arg(format!("--model={}", options.model))
        // Tool approvals come to us as control requests.
        .arg("--permission-prompt-tool=stdio")
        .arg("--permission-mode=auto")
        .arg(format!("--settings={}", json!({"permissions": {"ask": options.ask}})))
        // The project's CLAUDE.md, not the user's own settings.
        .arg("--setting-sources=project");
    if let Some(id) = options.resume {
        command.arg(format!("--resume={id}"));
    }
    command.current_dir(options.cwd).envs(options.env.iter().cloned());
    // Set when Studio itself was started from a Claude Code session, and makes
    // the CLI refuse to run inside another.
    command.env_remove("CLAUDECODE");
    Ok(command)
}

/// Does the CLI still have a conversation? It deletes old ones, and resuming a
/// missing one fails the whole turn.
pub fn has_transcript(id: &str) -> bool {
    let config =
        crate::paths::env_value("CLAUDE_CONFIG_DIR").map_or_else(|| home().join(".claude"), PathBuf::from);
    let file = format!("{id}.jsonl");
    // One folder per working directory.
    let folders = std::fs::read_dir(config.join("projects")).into_iter().flatten().flatten();
    folders.map(|folder| folder.path().join(&file)).any(|path| path.is_file())
}

/// The CLI's own answer that it will not do something.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

type Waiting = HashMap<String, oneshot::Sender<Result<Value>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The sending side. Cloned into whoever needs to talk while a turn runs.
#[derive(Clone)]
pub struct Control {
    lines: mpsc::UnboundedSender<String>,
    waiting: Arc<Mutex<Waiting>>,
    next_id: Arc<AtomicU64>,
}

impl Control {
    fn send(&self, message: &Value) -> Result<()> {
        self.lines.send(message.to_string()).map_err(|_| anyhow!("Claude Code läuft nicht mehr"))
    }

    async fn request(&self, request: Value) -> Result<Value> {
        let id = format!("req_{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (answer, answered) = oneshot::channel();
        lock(&self.waiting).insert(id.clone(), answer);
        self.send(&json!({"type": "control_request", "request_id": id, "request": request}))?;
        let answer = timeout(CONTROL_TIMEOUT, answered).await;
        lock(&self.waiting).remove(&id);
        answer.context("Claude Code antwortet nicht")?.context("Claude Code hat sich beendet")?
    }

    /// Start a turn.
    pub fn user_message(&self, text: &str) -> Result<()> {
        self.send(&json!({
            "type": "user",
            "message": {"role": "user", "content": text},
            "parent_tool_use_id": null,
            "session_id": "default",
        }))
    }

    pub async fn interrupt(&self) -> Result<()> {
        self.request(json!({"subtype": "interrupt"})).await.map(|_| ())
    }
}

pub struct Claude {
    pub control: Control,
    /// The conversation. Ends when the CLI does.
    pub messages: mpsc::UnboundedReceiver<Value>,
    /// None only once dropped.
    child: Option<Child>,
    errors: Arc<Mutex<String>>,
}

impl Claude {
    pub async fn start(options: &Options<'_>, decide: Decide, hook: Hook) -> Result<Self> {
        let mut child = command(options)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Claude Code lässt sich nicht starten")?;
        let stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let mut stderr = child.stderr.take().context("no stderr")?;

        let (lines, outgoing) = mpsc::unbounded_channel();
        tokio::spawn(write_lines(stdin, outgoing));
        let errors = Arc::new(Mutex::new(String::new()));
        let collected = errors.clone();
        tokio::spawn(async move {
            let mut buffer = [0; 4096];
            while let Ok(n @ 1..) = stderr.read(&mut buffer).await {
                let mut text = lock(&collected);
                text.push_str(&String::from_utf8_lossy(&buffer[..n]));
                let excess = text.len().saturating_sub(2000);
                let cut = (excess..=text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(0);
                text.drain(..cut);
            }
        });

        let control = Control { lines, waiting: Arc::default(), next_id: Arc::default() };
        let (messages, incoming) = mpsc::unbounded_channel();
        let reader = Reader { control: control.clone(), messages, decide, hook, deciding: HashMap::new() };
        tokio::spawn(reader.run(BufReader::new(stdout)));

        let mut claude = Claude { control, messages: incoming, child: Some(child), errors };
        let hooks = json!({"PreToolUse": [{"matcher": "Bash", "hookCallbackIds": ["hook_0"]}]});
        let hello = claude.control.request(json!({"subtype": "initialize", "hooks": hooks}));
        match timeout(START_TIMEOUT, hello).await {
            Ok(Ok(_)) => Ok(claude),
            // It runs and said why it will not; otherwise it has gone.
            Ok(Err(err)) if err.is::<Refused>() => Err(err),
            _ => Err(claude.failure().await),
        }
    }

    /// Why the CLI went away, in its own words if it left any.
    pub async fn failure(&mut self) -> anyhow::Error {
        let exit = async { self.child.as_mut()?.wait().await.ok() };
        let status = timeout(EXIT_TIMEOUT, exit).await.ok().flatten();
        let status = status.map_or_else(|| "keine Antwort".into(), |status| status.to_string());
        let said = lock(&self.errors).trim().to_string();
        let separator = if said.is_empty() { "" } else { ": " };
        anyhow!("Claude Code hat sich unerwartet beendet ({status}){separator}{said}")
    }
}

impl Drop for Claude {
    /// Asked first, so it can stop the commands it is running, and killed if it
    /// does not listen.
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: a plain system call; the pid is still ours, because the
            // child has not been waited for.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
        #[cfg(not(unix))]
        let _ = child.start_kill();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if timeout(EXIT_TIMEOUT, child.wait()).await.is_err() {
                    let _ = child.kill().await;
                }
            });
        }
    }
}

async fn write_lines(mut stdin: ChildStdin, mut lines: mpsc::UnboundedReceiver<String>) {
    while let Some(mut line) = lines.recv().await {
        line.push('\n');
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
    }
}

struct Reader {
    control: Control,
    messages: mpsc::UnboundedSender<Value>,
    decide: Decide,
    hook: Hook,
    /// Open permission requests, so the CLI can withdraw one.
    deciding: HashMap<String, AbortHandle>,
}

impl Reader {
    async fn run(mut self, mut stdout: BufReader<tokio::process::ChildStdout>) {
        // Read as bytes: one odd character must not end the conversation.
        let mut line = Vec::new();
        while let Ok(1..) = stdout.read_until(b'\n', &mut line).await {
            if let Ok(message) = serde_json::from_slice(&line) {
                self.handle(message);
            }
            line.clear();
        }
        for (_, task) in self.deciding.drain() {
            task.abort();
        }
        lock(&self.control.waiting).clear(); // wakes everyone who waits
    }

    fn handle(&mut self, mut message: Value) {
        let id = |value: &Value| value["request_id"].as_str().unwrap_or_default().to_string();
        match message["type"].as_str() {
            Some("control_response") => {
                let response = &mut message["response"];
                if let Some(answer) = lock(&self.control.waiting).remove(&id(response)) {
                    let _ = answer.send(if response["subtype"] == "error" {
                        Err(Refused(response["error"].as_str().unwrap_or("Fehler").into()).into())
                    } else {
                        Ok(response["response"].take())
                    });
                }
            }
            Some("control_request") => self.answer(id(&message), message["request"].take()),
            Some("control_cancel_request") => {
                if let Some(task) = self.deciding.remove(&id(&message)) {
                    task.abort();
                }
            }
            _ => {
                let _ = self.messages.send(message);
            }
        }
    }

    fn answer(&mut self, id: String, mut request: Value) {
        let respond = |control: &Control, response: Value| {
            let _ = control.send(&json!({"type": "control_response", "response": response}));
        };
        match request["subtype"].as_str() {
            Some("can_use_tool") => {
                let tool = request["tool_name"].as_str().unwrap_or_default().to_string();
                let decision = (self.decide)(tool, request["input"].take());
                let (control, request_id) = (self.control.clone(), id.clone());
                let task = tokio::spawn(async move {
                    let decision = decision.await;
                    respond(
                        &control,
                        json!({"subtype": "success", "request_id": request_id, "response": decision}),
                    );
                });
                self.deciding.retain(|_, task| !task.is_finished());
                self.deciding.insert(id, task.abort_handle());
            }
            Some("hook_callback") => {
                let answer = (self.hook)(&request["input"]);
                respond(&self.control, json!({"subtype": "success", "request_id": id, "response": answer}));
            }
            other => {
                let error = format!("unsupported request: {}", other.unwrap_or("?"));
                respond(&self.control, json!({"subtype": "error", "request_id": id, "error": error}));
            }
        }
    }
}
