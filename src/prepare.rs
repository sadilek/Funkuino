//! `funkuino prepare`: merge a folder of tracks into one Hörspiel file.
//!
//! One card plays one linear recording, so the parts are joined into a single
//! MP3 behind a spoken title. Nothing is re-encoded: the intro is rendered to
//! the tracks' exact sample rate and channels, and the rest is copied.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{ensure, Context, Result};
use clap::Parser;
use regex::Regex;

use crate::ffmpeg::{self, ffmpeg, make_jpg};
use crate::files::{self, cover_path_for, file_name};
use crate::paths;

/// An embedded cover sits at the very start of a file and the box reads all of
/// it before any audio, so a big one makes the first seconds stutter.
const MAX_EMBEDDED_COVER_PX: u32 = 500;

/// The name is ignored by sync and Studio, should a run be killed.
const WORK_DIR: &str = ".__dl_prepare__";

/// Format a title so `say` pauses where a reader would:
/// "Pumuckl - Das verkaufte Bett" -> "Pumuckl. Das verkaufte Bett."
/// Hyphens within a word stay.
pub fn spoken_title(title: &str) -> String {
    static SEPARATOR: OnceLock<Regex> = OnceLock::new();
    let separator = SEPARATOR.get_or_init(|| Regex::new(r"\s+[-–—]\s+|\s*[:|]\s*").unwrap());
    let text = separator.replace_all(title, ". ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_matches([' ', '.']);
    if text.is_empty() {
        String::new()
    } else {
        format!("{text}.")
    }
}

pub struct Audiobook<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    /// What to speak first; None for no intro.
    pub intro: Option<&'a str>,
    /// macOS voice. The system default sounds far better than the named ones.
    pub voice: Option<&'a str>,
    /// Bitrate of the intro in kbps.
    pub quality: u32,
    pub output: PathBuf,
    /// Where the printable title image goes, if one is wanted.
    pub cover: Option<PathBuf>,
    pub embed_cover: bool,
}

/// Merge every mp3 in `folder` into `book.output`, then remove the parts.
///
/// The output must not exist yet: it might be an earlier merge whose parts are
/// long gone, or (on a drive that ignores case) one of the parts.
pub fn make_audiobook(folder: &Path, book: &Audiobook) -> Result<()> {
    let tracks = files::with_extension(folder, "mp3");
    ensure!(!tracks.is_empty(), "No mp3 tracks to merge in {}", folder.display());
    ensure!(
        !book.output.exists(),
        "{} already exists. Pick another --title, or move that file away first.",
        book.output.display()
    );
    out!("Merging {} track(s) -> {}", tracks.len(), file_name(&book.output));

    let work = folder.join(WORK_DIR);
    let _ = fs::remove_dir_all(&work);
    fs::create_dir(&work)?;
    let result = merge(folder, &work, &tracks, book);
    let _ = fs::remove_dir_all(&work);
    result?;

    let mib = book.output.metadata()?.len() as f64 / 1_048_576.0;
    out!("Done: {}  ({mib:.1} MiB)", book.output.display());
    Ok(())
}

fn merge(folder: &Path, work: &Path, tracks: &[PathBuf], book: &Audiobook) -> Result<()> {
    let mut parts = Vec::new();
    if let Some(text) = book.intro {
        out!("  spoken intro: '{text}'");
        let intro = work.join("intro.mp3");
        if speak(text, &intro, ffmpeg::audio_format(&tracks[0]), book)? {
            parts.push(intro);
        }
    }
    parts.extend_from_slice(tracks);

    let cover_source = find_cover_source(folder, tracks);
    if let Some(dest) = &book.cover {
        match &cover_source {
            None => {
                out!("  WARNING: no cover written, the tracks came without a thumbnail or embedded image")
            }
            Some(src) => match make_jpg(src, dest, None) {
                Ok(()) => out!("  cover -> {}", dest.display()),
                Err(err) => out!("  WARNING: no cover written, {err:#}"),
            },
        }
    }
    let embedded = work.join("cover.jpg");
    let embed = book.embed_cover
        && cover_source.is_some_and(|src| make_jpg(&src, &embedded, Some(MAX_EMBEDDED_COVER_PX)).is_ok());

    let list = work.join("list.txt");
    let lines = parts.iter().map(|part| {
        let part = paths::resolve(part);
        format!("file '{}'\n", part.to_string_lossy().replace('\'', r"'\''"))
    });
    fs::write(&list, lines.collect::<String>())?;

    let merged = work.join("out.mp3");
    let mut command = ffmpeg();
    command.args(["-f", "concat", "-safe", "0", "-i"]).arg(&list);
    if embed {
        command.arg("-i").arg(&embedded);
    }
    command.args(["-map", "0:a"]);
    if embed {
        command.args(["-map", "1:v", "-disposition:v", "attached_pic"]);
    }
    command.args(["-c", "copy", "-id3v2_version", "3"]);
    for (tag, value) in
        [("album_artist", book.artist), ("album", book.album), ("artist", book.artist), ("title", book.title)]
    {
        command.arg("-metadata").arg(format!("{tag}={value}"));
    }
    ffmpeg::run(command.arg(&merged))?;

    if let Some(dir) = book.output.parent() {
        fs::create_dir_all(dir)?;
    }
    files::move_new(&merged, &book.output)
        .with_context(|| format!("cannot write {}", book.output.display()))?;
    // Only now that the result is in place.
    for track in tracks {
        fs::remove_file(track)?;
    }
    Ok(())
}

/// Render the spoken intro, with a moment of silence after it. False if this
/// machine cannot speak: the merge then goes on without one.
fn speak(text: &str, dest: &Path, (rate, channels): (u32, u32), book: &Audiobook) -> Result<bool> {
    let aiff = dest.with_extension("aiff");
    let mut say = Command::new("say");
    say.arg("-o").arg(&aiff);
    if let Some(voice) = book.voice {
        say.args(["-v", voice]);
    }
    // `--` so that a title starting with a dash is not taken for an option.
    let spoken = say.args(["--", text]).stdin(Stdio::null()).output();
    let problem = match spoken {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(err) => Some(format!("say: {err}")),
    };
    if let Some(problem) = problem {
        out!("  (skipping spoken intro: {problem})");
        return Ok(false);
    }
    let mut command = ffmpeg();
    command.arg("-i").arg(&aiff).args(["-af", "apad=pad_dur=0.7"]);
    command.args(["-ar", &rate.to_string(), "-ac", &channels.to_string()]);
    command.args(["-c:a", "libmp3lame", "-b:a", &format!("{}k", book.quality)]);
    ffmpeg::run(command.arg(dest))?;
    Ok(true)
}

/// A downloaded thumbnail in the folder, else the first track's embedded cover.
fn find_cover_source(folder: &Path, tracks: &[PathBuf]) -> Option<PathBuf> {
    ["jpg", "jpeg", "png", "webp"]
        .iter()
        .find_map(|extension| files::with_extension(folder, extension).into_iter().next())
        .or_else(|| tracks.first().filter(|track| ffmpeg::has_cover(track)).cloned())
}

/// Merge a folder of mp3 tracks into one audiobook file.
#[derive(Parser)]
#[command(name = "funkuino prepare")]
struct Args {
    /// Folder containing the mp3 tracks
    folder: PathBuf,
    /// Audiobook title (default: folder name)
    #[arg(long)]
    title: Option<String>,
    /// Artist / author (default: title)
    #[arg(long)]
    artist: Option<String>,
    /// Skip the spoken title intro
    #[arg(long)]
    no_tts: bool,
    /// Exact text to speak (default: derived from the title)
    #[arg(long)]
    intro: Option<String>,
    /// macOS 'say' voice (default: system voice)
    #[arg(long)]
    voice: Option<String>,
    /// MP3 bitrate for the intro
    #[arg(long, default_value_t = 128)]
    quality: u32,
    /// Also embed a small cover in the audio (off by default)
    #[arg(long)]
    embed_cover: bool,
}

pub fn main(args: &[String]) -> i32 {
    let args = Args::parse_from(crate::cli::argv("prepare", args));
    crate::cli::report(run(args))
}

fn run(args: Args) -> Result<()> {
    ffmpeg::require("merge audio tracks")?;
    ensure!(args.folder.is_dir(), "not a folder: {}", args.folder.display());
    let folder = paths::resolve(&args.folder);
    let title = match args.title {
        Some(title) => title,
        None => folder.file_name().context("the folder has no name")?.to_string_lossy().into_owned(),
    };
    let name = files::safe_name(&title); // the title itself goes into the tags
    let output = folder.join(format!("{name}.mp3"));
    let cover = cover_path_for(&output, &paths::library_dir())
        .unwrap_or_else(|| paths::covers_dir().join(format!("{name}.jpg")));
    let intro = args.intro.unwrap_or_else(|| spoken_title(&title));
    make_audiobook(
        &folder,
        &Audiobook {
            title: &title,
            artist: args.artist.as_deref().unwrap_or(&title),
            album: &title,
            intro: (!args.no_tts).then_some(intro.as_str()),
            voice: args.voice.as_deref(),
            quality: args.quality,
            output,
            cover: Some(cover),
            embed_cover: args.embed_cover,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_never_replaces_a_file() {
        let folder = tempfile::tempdir().unwrap();
        let output = folder.path().join("Geschichte.mp3");
        fs::write(&output, "an earlier merge").unwrap();
        fs::write(folder.path().join("01.mp3"), "new").unwrap();
        let book = Audiobook {
            title: "Geschichte",
            artist: "",
            album: "",
            intro: None,
            voice: None,
            quality: 128,
            output: output.clone(),
            cover: None,
            embed_cover: false,
        };
        let refusal = make_audiobook(folder.path(), &book).unwrap_err().to_string();
        assert!(refusal.contains("already exists"), "{refusal}");
        assert_eq!(fs::read_to_string(&output).unwrap(), "an earlier merge");
        assert!(folder.path().join("01.mp3").exists());
    }

    #[test]
    fn separators_become_pauses() {
        for (title, spoken) in [
            ("Pumuckl - Das verkaufte Bett", "Pumuckl. Das verkaufte Bett."),
            ("Bibi und Tina: Das  Fohlen", "Bibi und Tina. Das Fohlen."),
            ("Ritter-Rost", "Ritter-Rost."),
            ("Ende.", "Ende."),
            (" . ", ""),
        ] {
            assert_eq!(spoken_title(title), spoken);
        }
    }
}
