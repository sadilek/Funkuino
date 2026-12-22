//! A print medium that is not shipped: any program in
//! `<data folder>/extensions/card_backends/`, its file name (without
//! extension) being its id. A `.py` file is run with python3.
//!
//! It is started with one argument and talks JSON:
//!
//! * `info` prints `{"label": "…", "page": false, "notice": null}`. A medium
//!   that sends covers to a third party describes that in `notice`
//!   (`title`, `text`: list of paragraphs, `url`, `linkText`).
//! * `describe` reads `{"covers": ["/abs/path.jpg"], "args": ["…"]}` from stdin
//!   and prints text for the dry run.
//! * `emit` reads the same, does the work, and prints
//!   `{"run": {"out": "…"} or {"type": "…", "url": "…"}, "open": "…",
//!   "placed": ["/abs/path.jpg"]}`. `placed` may be left out when every cover
//!   made it.
//!
//! `args` holds what followed `--` on the command line. What it writes to
//! stderr is shown as the log, and an exit status other than 0 is a failure.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{mpsc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use anyhow::{ensure, Context, Result};
use clap::{Arg, ArgMatches};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{Artifact, Backend, Notice};
use crate::cli::extension_command;
use crate::files::{file_name, file_stem};

/// `info` must answer quickly: Studio asks while building a page.
const INFO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Deserialize)]
struct Info {
    label: String,
    #[serde(default)]
    page: bool,
    #[serde(default)]
    notice: Option<Notice>,
}

pub struct Plugin {
    id: String,
    path: PathBuf,
    info: Info,
}

#[derive(Deserialize)]
struct Emitted {
    #[serde(default)]
    run: Map<String, Value>,
    #[serde(default)]
    open: String,
    placed: Option<Vec<PathBuf>>,
}

impl Plugin {
    /// None if it does not describe itself.
    pub fn load(path: &Path) -> Option<Self> {
        // Asked for on every page load, so remembered until the file changes.
        type Known = HashMap<PathBuf, (SystemTime, Option<Info>)>;
        static KNOWN: Mutex<Option<Known>> = Mutex::new(None);

        if file_name(path).starts_with(['.', '_']) {
            return None;
        }
        let modified = path.metadata().and_then(|m| m.modified()).ok()?;
        let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        let remembered = known().get_or_insert_default().get(path).filter(|(at, _)| *at == modified).cloned();
        let info = match remembered {
            Some((_, info)) => info,
            None => {
                // Not under the lock, so a slow one holds up only its own page.
                let info = read_info(path);
                known().get_or_insert_default().insert(path.into(), (modified, info.clone()));
                info
            }
        };
        Some(Plugin { id: file_stem(path), path: path.into(), info: info? })
    }

    fn run(&self, action: &str, covers: &[PathBuf], args: &ArgMatches, log: &dyn Fn(&str)) -> Result<String> {
        let extra: Vec<&String> = args.get_many("extra").into_iter().flatten().collect();
        let request = json!({"covers": covers, "args": extra}).to_string();
        let mut child = extension_command(&self.path)
            .arg(action)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot start {}", self.path.display()))?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let mut stdout = child.stdout.take().context("no stdout")?;
        let stderr = child.stderr.take().context("no stderr")?;
        // Its own threads: either side may block while the other pipe is full.
        thread::spawn(move || stdin.write_all(request.as_bytes()));
        let answer = thread::spawn(move || {
            let mut text = String::new();
            stdout.read_to_string(&mut text).map(|_| text)
        });
        for line in BufReader::new(stderr).split(b'\n') {
            log(String::from_utf8_lossy(&line?).trim_end());
        }
        let status = child.wait()?;
        ensure!(status.success(), "{} failed ({status}).", self.info.label);
        Ok(answer.join().ok().context("no answer")??)
    }
}

fn read_info(path: &Path) -> Option<Info> {
    let mut child = extension_command(path)
        .arg("info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Read on the side: it may write more than the pipe holds, and something it
    // started may keep the pipe open after it has exited.
    let (done, answer) = mpsc::channel();
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        let _ = done.send(text);
    });
    let answer = answer.recv_timeout(INFO_TIMEOUT);
    let _ = child.kill(); // it has answered, or had its time
    let _ = child.wait();
    serde_json::from_slice(&answer.ok()?).ok()
}

impl Backend for Plugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn label(&self) -> &str {
        &self.info.label
    }

    fn has_pages(&self) -> bool {
        self.info.page
    }

    fn notice(&self) -> Option<Notice> {
        self.info.notice.clone()
    }

    fn add_flags(&self, command: clap::Command) -> clap::Command {
        command.arg(Arg::new("extra").last(true).num_args(0..).help("Passed on to the backend"))
    }

    fn describe(&self, covers: &[PathBuf], args: &ArgMatches) -> Result<Option<String>> {
        let text = self.run("describe", covers, args, &|line| err!("{line}"))?;
        Ok(Some(text.trim().to_string()).filter(|text| !text.is_empty()))
    }

    fn emit(&self, covers: &[PathBuf], args: &ArgMatches, log: &dyn Fn(&str)) -> Result<Artifact> {
        let answer = self.run("emit", covers, args, log)?;
        let emitted: Emitted = serde_json::from_str(&answer)
            .with_context(|| format!("{} did not say what it produced", self.info.label))?;
        Ok(Artifact { run: emitted.run, open: emitted.open, placed: emitted.placed })
    }
}
