//! Running yt-dlp, which does the actual fetching.
//!
//! It is a separate program on purpose: sites change, and an outdated yt-dlp
//! must be updatable without a new Funkuino.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::paths::{self, is_executable, which};
use crate::progress::{Progress, Update};

/// Marks our own lines in yt-dlp's output.
const PROGRESS_MARK: &str = "@funkuino ";

/// The copy that came with this installation (the macOS app, or the same
/// Python environment for a pipx install), else the one on PATH.
fn find() -> Option<PathBuf> {
    let bundled = paths::own_binary().with_file_name(format!("yt-dlp{}", std::env::consts::EXE_SUFFIX));
    Some(bundled).filter(|p| is_executable(p)).or_else(|| which("yt-dlp"))
}

fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew install yt-dlp"
    } else if cfg!(windows) {
        "winget install yt-dlp.yt-dlp"
    } else {
        "pipx install yt-dlp"
    }
}

/// Cookies, for content that needs a logged-in account.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct Cookies {
    /// Forwarded to yt-dlp: use this browser's cookies for content that needs a
    /// logged-in account
    #[arg(long, value_name = "BROWSER")]
    cookies_from_browser: Option<String>,
    /// Use a cookies.txt file
    #[arg(long, value_name = "FILE")]
    cookies: Option<PathBuf>,
}

fn command(cookies: &Cookies) -> Result<Command> {
    let program = find().with_context(|| {
        format!("yt-dlp is required, but it is not on PATH. Install it with: {}", install_hint())
    })?;
    let mut command = Command::new(program);
    // The user's own yt-dlp settings (an output template, say) would break the
    // library's naming.
    command.arg("--ignore-config").stdin(Stdio::null());
    if let Some(browser) = &cookies.cookies_from_browser {
        command.arg("--cookies-from-browser").arg(browser);
    }
    if let Some(file) = &cookies.cookies {
        command.arg("--cookies").arg(file);
    }
    Ok(command)
}

fn probe(url: &str, cookies: &Cookies, flags: &[&str]) -> Result<Value> {
    let mut command = command(cookies)?;
    command.args(["-J", "--no-warnings"]).args(flags).args(["--", url]);
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{}", stderr.trim().trim_start_matches("ERROR: "));
    }
    serde_json::from_slice(&output.stdout).context("yt-dlp printed no metadata")
}

/// The cheap look: single or playlist, titles, how many entries.
pub fn probe_flat(url: &str, cookies: &Cookies) -> Result<Value> {
    probe(url, cookies, &["--flat-playlist"])
}

/// Everything about one item. Premium-only tracks hide their formats without
/// cookies but not their tags, which are all a probe needs.
pub fn probe_full(url: &str, cookies: &Cookies) -> Result<Value> {
    probe(url, cookies, &["--ignore-no-formats-error"])
}

pub struct Download<'a> {
    pub urls: &'a [String],
    pub dir: &'a Path,
    /// yt-dlp output template, relative to `dir`.
    pub template: &'a str,
    pub quality: u32,
    /// Keep the thumbnail next to the audio (the caller turns it into the card
    /// cover) and write title and artist tags.
    pub cover: bool,
    pub embed_cover: bool,
    pub cookies: &'a Cookies,
}

/// Fetch as MP3. Single failures do not stop a playlist; the answer is whether
/// there were none, and the caller checks what arrived.
pub fn download(job: &Download, progress: &Progress) -> Result<bool> {
    std::fs::create_dir_all(job.dir)?;
    let mut command = command(job.cookies)?;
    command.args([
        "--ignore-errors",
        "--format",
        "bestaudio/best",
        "--extract-audio",
        "--audio-format",
        "mp3",
    ]);
    command.args(["--audio-quality", &format!("{}K", job.quality)]);
    command.arg("--paths").arg(job.dir).args(["--output", job.template]);
    // YouTube gates many formats behind a JavaScript challenge; this fetches
    // the official solver, run by deno.
    command.args(["--remote-components", "ejs:github"]);
    if job.cover {
        command.args([
            "--embed-metadata",
            "--no-embed-chapters",
            "--no-embed-info-json",
            "--write-thumbnail",
        ]);
        if job.embed_cover {
            command.args(["--convert-thumbnails", "jpg", "--embed-thumbnail"]);
        }
    }
    if !progress.is_active() {
        return Ok(command.arg("--").args(job.urls).status()?.success());
    }

    // Studio shows a bar of its own, so instead of yt-dlp's the output carries
    // one JSON object per step.
    command.args(["--newline", "--progress", "--progress-template"]);
    command.arg(format!(
        "download:{PROGRESS_MARK}[%(progress.{{status,downloaded_bytes,total_bytes,total_bytes_estimate}})j,\
         %(info.{{playlist_index,autonumber,n_entries,playlist_count,track,title}})j]"
    ));
    let mut child = command.arg("--").args(job.urls).stdout(Stdio::piped()).spawn()?;
    let stdout = child.stdout.take().context("no output from yt-dlp")?;
    for line in BufReader::new(stdout).split(b'\n') {
        let line = line?;
        let line = String::from_utf8_lossy(&line);
        match line.trim().strip_prefix(PROGRESS_MARK).map(serde_json::from_str) {
            Some(Ok(report)) => progress.update(parse_progress(&report)),
            Some(Err(_)) => {}
            None => out!("{}", line.trim_end()),
        }
    }
    Ok(child.wait()?.success())
}

fn parse_progress(report: &Value) -> Update {
    let (state, info) = (&report[0], &report[1]);
    // yt-dlp's estimates are floats; 0 means "unknown" throughout.
    let number = |value: &Value| value.as_f64().map(|n| n as u64).filter(|n| *n > 0);
    Update {
        item: number(&info["playlist_index"]).or_else(|| number(&info["autonumber"])),
        total: number(&info["n_entries"]).or_else(|| number(&info["playlist_count"])),
        title: [&info["track"], &info["title"]].into_iter().find_map(Value::as_str).map(str::to_string),
        bytes: number(&state["downloaded_bytes"]),
        bytes_total: number(&state["total_bytes"]).or_else(|| number(&state["total_bytes_estimate"])),
        finished: state["status"] == "finished",
    }
}
