//! ffmpeg, the one dependency that cannot be supplied outside the macOS app.
//!
//! Everything that touches audio shells out to it, so a missing one is checked
//! for up front and answered with an install command, never discovered halfway
//! through a long download.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Serialize;

use crate::paths::which;

/// How to get ffmpeg on this platform.
pub fn install_hint() -> String {
    if cfg!(target_os = "macos") {
        return "brew install ffmpeg   (the Funkuino app brings its own)".into();
    }
    if cfg!(windows) {
        return "winget install Gyan.FFmpeg".into();
    }
    let release = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let ids: Vec<&str> =
        release.lines().filter(|l| l.starts_with("ID=") || l.starts_with("ID_LIKE=")).collect();
    let ids = ids.join(" ");
    const MANAGERS: &[(&[&str], &str)] = &[
        (&["debian", "ubuntu"], "sudo apt install ffmpeg"),
        (&["fedora", "rhel", "centos"], "sudo dnf install ffmpeg"),
        (&["arch"], "sudo pacman -S ffmpeg"),
        (&["suse"], "sudo zypper install ffmpeg"),
        (&["alpine"], "sudo apk add ffmpeg"),
    ];
    MANAGERS
        .iter()
        .find(|(names, _)| names.iter().any(|name| ids.contains(name)))
        .map_or("install ffmpeg with your distribution's package manager", |(_, command)| command)
        .into()
}

/// Fail with an instruction when ffmpeg is missing.
pub fn require(purpose: &str) -> Result<()> {
    if which("ffmpeg").is_none() {
        bail!(
            "ffmpeg is required to {purpose}, but it is not on PATH.\n       Install it with:  {}",
            install_hint()
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub path: Option<PathBuf>,
    /// A build without libmp3lame is "installed" and then fails every single
    /// conversion we do.
    pub mp3: bool,
    pub hint: Option<String>,
}

pub fn status() -> Status {
    let path = which("ffmpeg");
    let mp3 = path.as_ref().is_some_and(|ffmpeg| {
        quiet(Command::new(ffmpeg).args(["-hide_banner", "-encoders"]))
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("libmp3lame"))
    });
    Status { path, mp3, hint: (!mp3).then(install_hint) }
}

fn quiet(command: &mut Command) -> std::io::Result<Output> {
    command.stdin(Stdio::null()).output()
}

fn output(command: &mut Command) -> Result<Output> {
    let name = command.get_program().to_string_lossy().into_owned();
    quiet(command).with_context(|| format!("{name} is not installed. Install it with: {}", install_hint()))
}

/// Run ffmpeg and turn a failure into an error holding the end of its output.
pub fn run(command: &mut Command) -> Result<()> {
    let result = output(command)?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let stderr = stderr.trim();
        let skip = stderr.chars().count().saturating_sub(800);
        bail!("ffmpeg failed:\n{}", stderr.chars().skip(skip).collect::<String>());
    }
    Ok(())
}

pub fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-v", "error", "-y"]);
    command
}

fn ffprobe(mp3: &Path, streams: &str, entries: &str) -> String {
    let mut command = Command::new("ffprobe");
    command.args(["-v", "error", "-select_streams", streams, "-show_entries", entries]);
    command.args(["-of", "default=noprint_wrappers=1:nokey=1"]).arg(mp3);
    quiet(&mut command).map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default()
}

/// (sample rate, channels) of the first audio stream.
pub fn audio_format(mp3: &Path) -> (u32, u32) {
    let probed = ffprobe(mp3, "a:0", "stream=sample_rate,channels");
    let mut values = probed.split_whitespace().map(|v| v.parse().ok());
    (values.next().flatten().unwrap_or(44100), values.next().flatten().unwrap_or(2))
}

pub fn has_cover(mp3: &Path) -> bool {
    ffprobe(mp3, "v", "stream=codec_type").contains("video")
}

/// Write a JPEG at `dest` from `src`, an image or an audio file with an
/// embedded cover. Full resolution unless `max_px` limits the width. A failure
/// says why: an ffmpeg without the thumbnail's decoder fails right here.
pub fn make_jpg(src: &Path, dest: &Path, max_px: Option<u32>) -> Result<()> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut command = ffmpeg();
    command.arg("-i").arg(src).args(["-an", "-frames:v", "1"]);
    if let Some(px) = max_px {
        command.args(["-vf", &format!("scale='min({px},iw)':-2")]);
    }
    let result = output(command.args(["-c:v", "mjpeg"]).arg(dest))?;
    if result.status.success() && dest.metadata().is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    // The first error is the cause ("… no decoder found for: webp"), the rest
    // is ffmpeg giving up on the output.
    static ORIGIN: OnceLock<Regex> = OnceLock::new();
    let origin = ORIGIN.get_or_init(|| Regex::new(r"^\[[^\]]*\]\s*").unwrap()); // "[vist#0:0/webp @ 0x…] "
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    let reason = stderr.trim().lines().next().unwrap_or("no image");
    bail!(
        "ffmpeg could not convert {}: {}",
        src.file_name().unwrap_or_default().to_string_lossy(),
        origin.replace(reason, "")
    )
}
