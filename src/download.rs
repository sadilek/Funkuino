//! `funkuino download`: fetch audio into `files/` in the library's conventions.
//!
//! * song: `Lieder/<Artist> - <Title>.mp3`
//! * album: `<Artist> - <Album>/<NN> <Title>.mp3`, the index as wide as the
//!   track count needs, so the album's order is kept
//! * Hörspiel: `<Series>/<NNN> - <Title>.mp3`, all parts merged into one file
//!   behind a spoken "<Series>. <Title>."
//!
//! A single video is a song and a playlist an album, unless `--audiobook` says
//! otherwise: the source cannot tell. Every message is written for whoever runs
//! this, which is often the Studio agent: where a download lands, whether the
//! folder exists, where the cover went or why there is none.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::cli;
use crate::device::Config;
use crate::ffmpeg::{self, make_jpg};
use crate::files::{self, cover_path_for, file_name, file_stem, posix, safe_name};
use crate::prepare::{self, Audiobook};
use crate::progress::Progress;
use crate::ytdlp::{self, Cookies};

const LOGIN_HINT: &str =
    "If the source needs a logged-in account, retry with --cookies-from-browser <browser> \
                          (see yt-dlp docs).";

/// Download audio into files/ in the ESPuino naming conventions.
#[derive(Parser)]
#[command(name = "funkuino download")]
struct Args {
    /// Video/playlist URL (anything yt-dlp supports). With --audiobook, several
    /// are merged in the order given
    #[arg(required = true, value_name = "URL")]
    urls: Vec<String>,
    /// Download nothing: print the metadata needed to classify and name the URL
    /// (entries, first track's tags, default names) as JSON
    #[arg(long)]
    probe: bool,
    /// Hörspiel mode: merge all parts into one file with a spoken intro
    #[arg(long)]
    audiobook: bool,
    /// Artist (song/album)
    #[arg(long)]
    artist: Option<String>,
    /// Album name (album mode)
    #[arg(long)]
    album: Option<String>,
    /// Series / Reihe (audiobook mode)
    #[arg(long)]
    series: Option<String>,
    /// Song title, or episode title (audiobook)
    #[arg(long)]
    title: Option<String>,
    /// Episode number / Folge (audiobook)
    #[arg(long)]
    number: Option<u32>,
    /// Audiobook: exact spoken intro text (default: '<Series>. <Title>.')
    #[arg(long)]
    intro: Option<String>,
    /// Collection folder for single songs
    #[arg(long, default_value = "Lieder")]
    into: String,
    /// MP3 bitrate in kbps
    #[arg(long, default_value_t = 128)]
    quality: u32,
    /// No cover at all (no card-covers/ image, no tags)
    #[arg(long)]
    no_cover: bool,
    /// Also embed a small cover in the audio (default: only save the full-res
    /// image to card-covers/, since the device has no display)
    #[arg(long)]
    embed_cover: bool,
    /// Audiobook: skip the spoken intro
    #[arg(long)]
    no_tts: bool,
    #[command(flatten)]
    cookies: Cookies,
    /// Run ./sync afterwards
    #[arg(long)]
    sync: bool,
}

pub fn main(args: &[String]) -> i32 {
    let args = Args::parse_from(cli::argv("download", args));
    let sync = args.sync && !args.probe;
    let code = cli::report(run(&args));
    if code != 0 || !sync {
        return code;
    }
    out!("\n--- syncing to device ---");
    crate::sync::main(&[])
}

fn run(args: &Args) -> Result<()> {
    ensure!(
        args.urls.len() == 1 || args.audiobook,
        "several URLs need --audiobook, which merges them into one file."
    );
    let url = &args.urls[0];
    if args.probe {
        out!("{}", crate::state_file::to_json(&probe(args, &read_url(args, url)?), " ")?);
        return Ok(());
    }
    // Before the first request: without ffmpeg a long download ends in nothing.
    ffmpeg::require("convert downloaded audio to MP3")?;

    let library = Config::load(None)?.local_dir;
    let progress = Progress::from_env();
    progress.phase("probe");
    if args.urls.len() > 1 {
        audiobook(args, args.urls.len() as u64, &library, &progress)?;
    } else {
        out!("Probing {url} ...");
        let flat = read_url(args, url)?;
        if args.audiobook {
            audiobook(args, track_count(&flat), &library, &progress)?;
        } else if is_playlist(&flat) {
            album(args, &flat, &library, &progress)?;
        } else {
            song(args, &flat, &library, &progress)?;
        }
    }
    progress.phase("done");
    if !args.sync {
        out!("\nDone. Run ./sync to upload to the device.");
    }
    Ok(())
}

// --- metadata and names ------------------------------------------------------

fn read_url(args: &Args, url: &str) -> Result<Value> {
    ytdlp::probe_flat(url, &args.cookies).context("could not read the URL")
}

fn is_playlist(info: &Value) -> bool {
    info["_type"] == "playlist"
}

fn entries(flat: &Value) -> Vec<&Value> {
    flat["entries"].as_array().into_iter().flatten().filter(|e| e.is_object()).collect()
}

fn track_count(flat: &Value) -> u64 {
    flat["playlist_count"].as_u64().filter(|n| *n > 0).unwrap_or(entries(flat).len().max(1) as u64)
}

/// The first non-empty field.
fn first<'a>(info: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| info[*key].as_str().filter(|text| !text.is_empty()))
}

/// YouTube Music titles its album playlists "Album - <name>".
fn strip_album_prefix(title: &str) -> &str {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r"(?i)^(?:Album|EP|Single)\s*[-–]\s*").unwrap());
    prefix.find(title).map_or(title, |m| &title[m.end()..])
}

fn song_names(args: &Args, info: &Value) -> (String, String) {
    let artist =
        args.artist.as_deref().or_else(|| first(info, &["artist", "creator", "uploader", "channel"]));
    let title = args.title.as_deref().or_else(|| first(info, &["track", "title"]));
    (safe_name(artist.unwrap_or("Unknown")), safe_name(title.unwrap_or("Unknown")))
}

/// The flags, else the first track's tags, else the playlist title. A playlist
/// itself names no artist; the real names are in the tags of its tracks.
fn album_names(
    args: &Args,
    flat: &Value,
    first_track: impl FnOnce() -> Result<Value>,
) -> Result<(String, String)> {
    let track = if args.artist.is_some() && args.album.is_some() { Value::Null } else { first_track()? };
    let artist = args
        .artist
        .as_deref()
        .or_else(|| first(&track, &["album_artist", "artist", "creator", "uploader", "channel"]))
        .unwrap_or("Unknown");
    let album = args
        .album
        .as_deref()
        .or_else(|| first(&track, &["album"]))
        .unwrap_or_else(|| strip_album_prefix(first(flat, &["title"]).unwrap_or("Album")));
    Ok((safe_name(artist), safe_name(album)))
}

fn probe_first(args: &Args, flat: &Value) -> Result<Value> {
    let entries = entries(flat);
    let Some(entry) = entries.first() else { return Ok(Value::Null) };
    let url = first(entry, &["url", "id"]).context("the first track has no address")?;
    ytdlp::probe_full(url, &args.cookies)
}

/// What the intake needs to classify and name a URL, as one object.
fn probe(args: &Args, flat: &Value) -> Value {
    let playlist = is_playlist(flat);
    let track = if playlist {
        probe_first(args, flat).unwrap_or_else(|err| {
            err!("WARNING: could not read the first track: {err:#}");
            Value::Null
        })
    } else {
        flat.clone() // only playlists are flattened: a single is complete
    };
    let mut tags = Map::new();
    for key in [
        "title",
        "track",
        "artist",
        "album_artist",
        "album",
        "release_year",
        "channel",
        "uploader",
        "duration",
    ] {
        if !matches!(&track[key], Value::Null) && track[key] != "" && track[key] != 0 {
            tags.insert(key.into(), track[key].clone());
        }
    }
    if let Some(text) = first(&track, &["description"]) {
        tags.insert("description".into(), text.chars().take(300).collect::<String>().into());
    }

    let mut out = Map::from_iter([("url".to_string(), json!(args.urls[0]))]);
    if !playlist {
        let (artist, title) = song_names(args, &track);
        out.insert("type".into(), "single".into());
        out.insert("track".into(), tags.into());
        out.insert("song_default".into(), format!("Lieder/{artist} - {title}.mp3").into());
        return out.into();
    }
    let entries = entries(flat);
    let durations: Option<Vec<f64>> =
        entries.iter().map(|e| e["duration"].as_f64().filter(|seconds| *seconds > 0.0)).collect();
    out.insert("type".into(), "playlist".into());
    out.insert("title".into(), flat["title"].clone());
    out.insert("channel".into(), json!(first(flat, &["channel", "uploader"])));
    out.insert("count".into(), track_count(flat).into());
    out.insert(
        "total_minutes".into(),
        json!(durations.filter(|d| !d.is_empty()).map(|d| (d.iter().sum::<f64>() / 60.0).round() as u64)),
    );
    let listed = entries.iter().enumerate().map(|(i, entry)| {
        let title = entry["title"].as_str().unwrap_or("?");
        format!("{:>3}  {}  {title}", i + 1, minutes(entry["duration"].as_f64()))
    });
    out.insert("entries".into(), listed.collect());
    out.insert("first_track".into(), tags.into());
    let names = album_names(args, flat, || Ok(track));
    if let Ok((artist, album)) = names {
        out.insert("album_default".into(), format!("{artist} - {album}/").into());
    }
    out.retain(|_, value| !value.is_null());
    out.into()
}

fn minutes(seconds: Option<f64>) -> String {
    match seconds {
        Some(s) if s > 0.0 => format!("{}:{:02}", s as u64 / 60, s as u64 % 60),
        _ => "?:??".into(),
    }
}

// --- where it lands ----------------------------------------------------------

/// [1, 2, 3, 5] -> "001-003, 005"
fn ranges(numbers: &BTreeSet<u32>) -> String {
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for &n in numbers {
        match spans.last_mut() {
            Some((_, end)) if *end + 1 == n => *end = n,
            _ => spans.push((n, n)),
        }
    }
    let spans = spans.iter().map(|(a, b)| if a == b { format!("{a:03}") } else { format!("{a:03}-{b:03}") });
    spans.collect::<Vec<_>>().join(", ")
}

/// The Folge number of a "012 - Title.mp3".
fn folge_number(name: &str) -> Option<u32> {
    name.get(3..6).filter(|sep| *sep == " - ")?;
    name[..3].parse().ok()
}

/// Say which folder a download lands in and what is there already, so nobody
/// has to look. When `given` cannot be a file name, say how it is spelled.
fn describe_target(folder: &Path, library: &Path, given: Option<&str>, tagged: bool) -> Result<()> {
    if let Some(given) = given.filter(|name| files::unsafe_chars().is_match(name)) {
        let tags = if tagged { format!("; the tags keep \"{given}\"") } else { String::new() };
        out!(
            "NOTE: \"{given}\" is spelled \"{}\" in folder and file names (/\\:*?\"<>| are not allowed there){tags}",
            safe_name(given)
        );
    }
    let rel = posix(folder.strip_prefix(library)?);
    if !folder.is_dir() {
        out!("Folder: {rel}/ -> new folder");
        return Ok(());
    }
    let count = files::walk(folder, &files::is_mp3)?.len();
    let numbers: BTreeSet<u32> =
        files::with_extension(folder, "mp3").iter().filter_map(|f| folge_number(&file_name(f))).collect();
    let folgen = if numbers.is_empty() { String::new() } else { format!(" (Folgen {})", ranges(&numbers)) };
    out!("Folder: {rel}/ -> existing folder, {count} file(s){folgen}");
    Ok(())
}

/// A download's own folder, `<parent>/.__dl_<key>_<pid>__`: a parallel run must
/// not see (or clean up) this run's partial files. Removed when dropped.
struct WorkDir {
    path: PathBuf,
    /// Held for as long as the run lives, and released by the system even if it
    /// is killed. That is how others tell a live work dir from a dead one.
    _lock: File,
}

const LOCK_FILE: &str = "lock";

impl WorkDir {
    /// Also reports whether another live run holds the same key. The own folder
    /// is created *before* looking, so of two runs that start together at least
    /// one sees the other.
    fn claim(parent: &Path, key: &str) -> Result<(Self, bool)> {
        let prefix = format!(".__dl_{key}_");
        let path = parent.join(format!("{prefix}{}__", std::process::id()));
        fs::create_dir_all(&path)?;
        let lock = File::create(path.join(LOCK_FILE))?;
        lock.try_lock().context("cannot lock the work folder")?;
        let own = WorkDir { path, _lock: lock };

        let mut busy = false;
        for (other, is_dir) in files::entries(parent)? {
            if is_dir && other != own.path && file_name(&other).starts_with(&prefix) {
                if is_alive(&other) {
                    busy = true;
                } else {
                    let _ = fs::remove_dir_all(other);
                }
            }
        }
        Ok((own, busy))
    }
}

fn is_alive(work: &Path) -> bool {
    match File::open(work.join(LOCK_FILE)) {
        Ok(lock) => lock.try_lock().is_err(),
        // Created a moment ago and not locked yet?
        Err(_) => work.metadata().and_then(|m| m.modified()).is_ok_and(|at| {
            SystemTime::now().duration_since(at).unwrap_or_default() < Duration::from_secs(60)
        }),
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// --- covers ------------------------------------------------------------------

fn sibling_image(mp3: &Path) -> Option<PathBuf> {
    ["jpg", "jpeg", "png", "webp"].iter().map(|e| mp3.with_extension(e)).find(|image| image.exists())
}

/// Say where the card cover went, or that there is none.
fn write_cover(source: Option<&Path>, dest: &Path) {
    match source.map(|src| make_jpg(src, dest, None)) {
        None => out!("WARNING: no cover written, the download came without a thumbnail or embedded image"),
        Some(Ok(())) => out!("cover -> {}", dest.display()),
        Some(Err(err)) => out!("WARNING: no cover written, {err:#}"),
    }
}

/// Remove what yt-dlp left next to the audio this run (thumbnails, partials).
fn cleanup_leftovers(dir: &Path, since: SystemTime) {
    const LEFTOVERS: &[&str] = &["webp", "jpg", "jpeg", "png", "part", "ytdl", "temp", "tmp"];
    for (path, is_dir) in files::entries(dir).unwrap_or_default() {
        let fresh =
            path.metadata().and_then(|m| m.modified()).is_ok_and(|at| at + Duration::from_secs(1) >= since);
        if !is_dir && fresh && LEFTOVERS.iter().any(|e| files::has_extension(&path, e)) {
            let _ = fs::remove_file(path);
        }
    }
}

// --- the three kinds ---------------------------------------------------------

/// True if yt-dlp reports no failure.
fn fetch(args: &Args, dir: &Path, template: &str, progress: &Progress) -> Result<bool> {
    ytdlp::download(
        &ytdlp::Download {
            urls: &args.urls,
            dir,
            template,
            quality: args.quality,
            cover: !args.no_cover,
            embed_cover: args.embed_cover,
            cookies: &args.cookies,
        },
        progress,
    )
}

fn song(args: &Args, info: &Value, library: &Path, progress: &Progress) -> Result<()> {
    let (artist, title) = song_names(args, info);
    let into = Path::new(&args.into);
    ensure!(
        into.components().all(|part| matches!(part, Component::Normal(_))),
        "--into names a folder inside files/, not {}.",
        into.display()
    );
    let dir = library.join(into);
    let target = dir.join(format!("{artist} - {title}.mp3"));
    let rel = posix(target.strip_prefix(library)?);
    out!("Song -> {rel}");
    describe_target(&dir, library, args.artist.as_deref(), false)?;
    ensure!(
        !target.exists(),
        "{rel} already exists. Pick another --title, or remove the existing file first to replace it."
    );
    let (work, _) = WorkDir::claim(&dir, "song")?;
    progress.phase("download");
    progress.item(1, 1, &title);
    let template = format!("{}.%(ext)s", file_stem(&target).replace('%', "%%"));
    fetch(args, &work.path, &template, progress)?;

    let downloaded = files::with_extension(&work.path, "mp3");
    let Some(mp3) = downloaded.first() else { bail!("nothing was downloaded. {LOGIN_HINT}") };
    let image = sibling_image(mp3);
    match files::move_new(mp3, &target) {
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            bail!("{rel} appeared while downloading (another run?); kept that one.")
        }
        moved => moved?,
    }
    if !args.no_cover {
        let source = image.or_else(|| ffmpeg::has_cover(&target).then(|| target.clone()));
        let dest = cover_path_for(&target, library).context("the song is outside the library")?;
        write_cover(source.as_deref(), &dest);
    }
    Ok(())
}

fn album(args: &Args, flat: &Value, library: &Path, progress: &Progress) -> Result<()> {
    let count = track_count(flat);
    let (artist, album) = album_names(args, flat, || probe_first(args, flat))?;
    let width = count.to_string().len();
    let dir = library.join(format!("{artist} - {album}"));
    out!("Album -> {}/  ({count} tracks, index width {width})", file_name(&dir));
    let given: Vec<&str> = [&args.artist, &args.album].into_iter().flatten().map(String::as_str).collect();
    describe_target(&dir, library, Some(&given.join(" - ")), false)?;

    let since = SystemTime::now();
    progress.phase("download");
    progress.item(0, count, "");
    // The folder may hold tracks already, so those say nothing about this run.
    let tracks = || -> Vec<(PathBuf, u64, Option<SystemTime>)> {
        let found = files::with_extension(&dir, "mp3").into_iter();
        found
            .filter_map(|mp3| {
                let meta = mp3.metadata().ok()?;
                Some((mp3, meta.len(), meta.modified().ok()))
            })
            .collect()
    };
    let before = tracks();
    let complete =
        fetch(args, &dir, &format!("%(playlist_index)0{width}d %(track,title)s.%(ext)s"), progress)?;
    let arrived = complete || tracks() != before;

    // The whole folder plays from one card, so one image, not one per track.
    if !args.no_cover {
        let tracks = files::with_extension(&dir, "mp3");
        let source = tracks
            .iter()
            .find_map(|mp3| sibling_image(mp3).or_else(|| ffmpeg::has_cover(mp3).then(|| mp3.clone())));
        let dest = cover_path_for(&dir, library).context("the album is outside the library")?;
        write_cover(source.as_deref(), &dest);
    }
    cleanup_leftovers(&dir, since);
    ensure!(arrived && !tracks().is_empty(), "nothing was downloaded. {LOGIN_HINT}");
    if !complete {
        err!("WARNING: not every track could be downloaded; the messages above say which. {LOGIN_HINT}");
    }
    Ok(())
}

fn audiobook(args: &Args, parts: u64, library: &Path, progress: &Progress) -> Result<()> {
    let (Some(series), Some(title), Some(number)) = (&args.series, &args.title, args.number) else {
        bail!("--audiobook needs --series, --title and --number.");
    };
    let folge = format!("{number:03}");
    let dir = library.join(safe_name(series));
    let output = dir.join(format!("{folge} - {}.mp3", safe_name(title)));
    let intro = args.intro.clone().unwrap_or_else(|| prepare::spoken_title(&format!("{series} - {title}")));

    out!("Hörspiel -> {}   intro: '{intro}'", posix(output.strip_prefix(library)?));
    describe_target(&dir, library, Some(series), true)?;
    let result = (|| {
        // Two runs of one number would end in the same file.
        let (work, busy) = WorkDir::claim(&dir, &folge)?;
        ensure!(
            !busy,
            "Folge {folge} of {} is being downloaded by another run right now. Choose another --number, or wait \
             for that run.",
            file_name(&dir)
        );
        // After the claim: a run that has just finished no longer holds one,
        // but its file is there.
        let existing = files::with_extension(&dir, "mp3");
        if let Some(taken) = existing.iter().find(|f| file_name(f).starts_with(&format!("{folge} - "))) {
            bail!(
                "Folge {folge} is taken: {}. Choose another --number (ask if unsure), or remove the existing file \
                 first to replace it.",
                posix(taken.strip_prefix(library)?)
            );
        }
        progress.phase("download");
        progress.item(0, parts, "");
        fetch(args, &work.path, "%(autonumber)03d %(title)s.%(ext)s", progress)?;
        let tracks = files::with_extension(&work.path, "mp3").len() as u64;
        ensure!(tracks > 0, "no tracks were downloaded — nothing to merge. {LOGIN_HINT}");
        if tracks < parts {
            err!("WARNING: only {tracks} of {parts} parts were downloaded; the others are missing from the file.");
        }
        progress.phase("merge");
        prepare::make_audiobook(
            &work.path,
            &Audiobook {
                title,
                artist: series,
                album: series,
                intro: (!args.no_tts).then_some(intro.as_str()),
                voice: None,
                quality: args.quality,
                cover: if args.no_cover { None } else { cover_path_for(&output, library) },
                output,
                embed_cover: args.embed_cover && !args.no_cover,
            },
        )
    })();
    let _ = fs::remove_dir(&dir); // only succeeds if we created it and it stayed empty
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_titles_lose_their_kind() {
        assert_eq!(strip_album_prefix("Album - Meine Lieder"), "Meine Lieder");
        assert_eq!(strip_album_prefix("Albumblatt"), "Albumblatt");
    }

    #[test]
    fn folgen_are_summarised() {
        assert_eq!(ranges(&[1, 2, 3, 5, 100, 101].into()), "001-003, 005, 100-101");
        assert_eq!(folge_number("012 - Titel.mp3"), Some(12));
        assert_eq!(folge_number("12 - Titel.mp3"), None);
        assert_eq!(folge_number("01 Ä.mp3"), None);
    }

    #[test]
    fn only_live_work_dirs_count_as_busy() {
        let parent = tempfile::tempdir().unwrap();
        let dead = parent.path().join(".__dl_007_1__");
        fs::create_dir(&dead).unwrap();
        File::create(dead.join(LOCK_FILE)).unwrap();
        let (work, busy) = WorkDir::claim(parent.path(), "007").unwrap();
        assert!(!busy && !dead.exists() && work.path.is_dir());

        let live = parent.path().join(".__dl_007_2__");
        fs::create_dir(&live).unwrap();
        let lock = File::create(live.join(LOCK_FILE)).unwrap();
        lock.try_lock().unwrap();
        assert!(is_alive(&live));
        drop(lock);
        assert!(!is_alive(&live));

        let path = work.path.clone();
        drop(work);
        assert!(!path.exists());
    }
}
