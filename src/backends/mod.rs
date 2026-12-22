//! Print media: who puts a cover on a card.
//!
//! `cards` owns *which* covers are due and marks them printed; a medium owns
//! what a card looks like and where it goes. Shipped are A4 sheets (`pdf`) and
//! a card service (`kartenschmiede`). Anything else is a program in
//! `<data folder>/extensions/card_backends/` (see `plugin`).

mod kartenschmiede;
mod pdf;
mod plugin;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::ArgMatches;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::files;
use crate::paths;
use crate::print_state::PrintState;

pub const DEFAULT: &str = "pdf";

/// What a run produced.
#[derive(Debug, Default)]
pub struct Artifact {
    /// Goes into the run's entry in the print history: `out` for a sheet, `type`
    /// and `url` for an order, which is then the only record of it.
    pub run: Map<String, Value>,
    /// A file or address to show the user.
    pub open: String,
    /// The covers that made it onto the medium; None for all of them.
    pub placed: Option<Vec<PathBuf>>,
}

/// What to tell the user before their covers first go to a third party. Studio
/// shows it, in German like the label, and offers the medium only once it was
/// accepted.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub title: String,
    pub text: Vec<String>,
    pub url: String,
    pub link_text: String,
}

pub trait Backend: Send + Sync {
    /// Its name on the command line and in config.json.
    fn id(&self) -> &str;
    fn label(&self) -> &str;
    /// Prints on pages, so the UI counts how many cards fill one.
    fn has_pages(&self) -> bool {
        false
    }
    fn notice(&self) -> Option<Notice> {
        None
    }
    fn add_flags(&self, command: clap::Command) -> clap::Command {
        command
    }
    /// Handle a flag that is about the medium's own records rather than about
    /// covers. True if that was all there is to do.
    fn preflight(&self, _args: &ArgMatches, _state: &mut PrintState) -> Result<bool> {
        Ok(false)
    }
    /// More to say in a dry run.
    fn describe(&self, covers: &[PathBuf], args: &ArgMatches) -> Result<Option<String>>;
    fn emit(&self, covers: &[PathBuf], args: &ArgMatches, log: &dyn Fn(&str)) -> Result<Artifact>;
}

/// All media, the default first. A shipped name wins over a plugin's, and a
/// plugin that does not answer is left out.
pub fn all() -> Vec<Box<dyn Backend>> {
    let mut found: Vec<Box<dyn Backend>> = vec![Box::new(pdf::Pdf), Box::new(kartenschmiede::Kartenschmiede)];
    let shipped = found.len();
    for (path, is_dir) in files::entries(&paths::extensions_dir().join("card_backends")).unwrap_or_default() {
        if is_dir {
            continue;
        }
        if let Some(plugin) = plugin::Plugin::load(&path) {
            if found.iter().all(|backend| backend.id() != plugin.id()) {
                found.push(Box::new(plugin));
            }
        }
    }
    found[shipped..].sort_by(|a, b| a.id().cmp(b.id()));
    found
}

pub fn load(id: &str) -> Result<Box<dyn Backend>> {
    let all = all();
    let known: Vec<String> = all.iter().map(|backend| backend.id().to_string()).collect();
    match all.into_iter().find(|backend| backend.id() == id) {
        Some(backend) => Ok(backend),
        None => bail!("unknown backend '{id}'. Available: {}.", known.join(", ")),
    }
}

/// A medium's flags at their defaults, for a run without a command line.
pub fn default_args(backend: &dyn Backend) -> ArgMatches {
    backend.add_flags(clap::Command::new("cards")).get_matches_from(["cards"])
}

/// Show a finished run (or any page) to the user: a file in whatever opens it,
/// an address in the browser.
pub fn reveal(target: &str) -> Result<()> {
    if target.is_empty() {
        return Ok(());
    }
    let failed = |reason: String| bail!("{reason}");
    if cfg!(any(target_os = "macos", windows)) {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("rundll32");
            command.arg("url.dll,FileProtocolHandler");
            command
        } else {
            Command::new("/usr/bin/open")
        };
        let result = command.arg(target).stdin(Stdio::null()).output()?;
        if !result.status.success() {
            let reason = String::from_utf8_lossy(&result.stderr).trim().to_string();
            return failed(if reason.is_empty() { result.status.to_string() } else { reason });
        }
        return Ok(());
    }
    // It may become the browser or viewer itself and then runs until that is
    // closed, so only a failure right at the start is waited for.
    let mut command = Command::new("xdg-open");
    command.arg(target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = command.spawn().context("xdg-open")?;
    let (done, ended) = mpsc::channel();
    thread::spawn(move || done.send(child.wait()));
    match ended.recv_timeout(Duration::from_secs(2)) {
        Ok(status) if !status.as_ref().is_ok_and(|status| status.success()) => {
            failed(format!("xdg-open: {}", status?))
        }
        _ => Ok(()),
    }
}
