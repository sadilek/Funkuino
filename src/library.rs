//! The library as Studio shows it: one *unit* per RFID card, with the state of
//! each step from download to card.
//!
//! What counts as a unit follows from the naming conventions in `files/`:
//!
//! * `Lieder/…` : every mp3 is a song
//! * `<Artist> - <Album>/`, or a folder with a `.album` marker: one album
//! * any other folder is a series: each subfolder a "Folge", each mp3 a
//!   Hörspiel
//! * a loose mp3: other
//!
//! The states come from the manifests the commands use, so they say exactly
//! what `sync` and `cards` would do.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;
use serde_json::Value;

use crate::files::{self, file_name, file_stem, is_ignored, join_remote, nfc, posix};
use crate::print_state::{CoverStamp, PrintState};
use crate::rfid_cards::Table;
use crate::sync_state::SyncState;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Song,
    Hoerspiel,
    Album,
    Folge,
    Other,
}

impl Kind {
    /// The firmware's play mode for a new card: 1 single track, 3 audiobook
    /// (remembers its position), 5 the folder in order.
    pub fn default_play_mode(self) -> i64 {
        match self {
            Kind::Song => 1,
            Kind::Hoerspiel | Kind::Other => 3,
            Kind::Album | Kind::Folge => 5,
        }
    }

    pub fn is_folder(self) -> bool {
        matches!(self, Kind::Album | Kind::Folge)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Cover {
    pub rel: String,
    pub status: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct Unit {
    /// Path relative to the library, composed; also what its card points at.
    pub id: String,
    pub kind: Kind,
    pub series: String,
    pub title: String,
    pub files: usize,
    pub bytes: u64,
    pub mtime: f64,
    pub cover: Cover,
    pub sync: &'static str,
    pub print: &'static str,
    /// Assigned card ids; absent while no table is known, so the page can show
    /// "unknown" instead of "none".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cards: Option<Vec<String>>,
    /// The boxes that lack one of those cards; Studio fills it in.
    #[serde(rename = "cardsPending", skip_serializing_if = "Option::is_none")]
    pub cards_pending: Option<Vec<String>>,
}

/// Unit id -> card ids, from the shared table.
pub fn cards_by_unit(cards: &Table) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (tag, card) in cards {
        if let Some(path) = card.path() {
            out.entry(nfc(path)).or_default().push(tag.clone());
        }
    }
    out
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestInfo {
    pub host: String,
    pub device_id: String,
    pub file_mtime: f64,
}

/// A box's upload manifest. Once its MAC is known only its own counts: another
/// one would show what a different box has. Before that, the one last written
/// for its address, else (with one configured box) the newest.
pub fn pick_manifest(
    dir: &Path,
    mac: &str,
    host: &str,
    newest_fallback: bool,
) -> Option<(SyncState, ManifestInfo)> {
    let mut candidates: Vec<(SystemTime, PathBuf)> = files::with_extension(dir, "json")
        .into_iter()
        .filter(|path| file_name(path).starts_with("sync-"))
        .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
        .collect();
    candidates.sort_by_key(|(modified, _)| Reverse(*modified));

    let written_for = |path: &Path| {
        // Only peeking: a broken file is left for `SyncState::load` to handle.
        let data: Option<Value> = fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
        data.is_some_and(|data| data["host"] == host)
    };
    let mut paths = candidates.iter().map(|(_, path)| path);
    let chosen = if mac.is_empty() {
        paths
            .clone()
            .find(|path| !host.is_empty() && written_for(path))
            .or_else(|| paths.next().filter(|_| newest_fallback))?
    } else {
        paths.find(|path| file_name(path) == SyncState::file_name(mac))?
    };

    let id = file_stem(chosen);
    let state = SyncState::load(dir, id.strip_prefix("sync-").unwrap_or(&id), "");
    let info = ManifestInfo {
        host: state.host.clone(),
        device_id: state.device_id.clone(),
        file_mtime: chosen.metadata().map(|m| files::mtime(&m)).unwrap_or_default(),
    };
    Some((state, info))
}

pub struct Scanner<'a> {
    pub library: &'a Path,
    pub covers: &'a Path,
    pub remote_root: &'a str,
    pub sync: Option<&'a SyncState>,
    pub print: &'a PrintState,
    pub cards: Option<&'a HashMap<String, Vec<String>>>,
}

impl Scanner<'_> {
    /// All units, newest first.
    pub fn scan(&self) -> Vec<Unit> {
        let mut units: Vec<Unit> = Vec::new();
        let mp3s = |dir: &Path| files::walk(dir, &files::is_mp3).unwrap_or_default();
        for (path, is_dir) in files::entries(self.library).unwrap_or_default() {
            let name = file_name(&path);
            if is_ignored(&name) {
                continue;
            }
            if !is_dir {
                if files::is_mp3(&name) {
                    units.extend(self.unit(Kind::Other, "", &file_stem(&path), &path, vec![path.clone()]));
                }
            } else if name == "Lieder" {
                units.extend(mp3s(&path).into_iter().filter_map(|mp3| {
                    self.unit(Kind::Song, "Lieder", &file_stem(&mp3), &mp3, vec![mp3.clone()])
                }));
            } else if name.contains(" - ") || path.join(".album").is_file() {
                let (artist, album) = name.split_once(" - ").unwrap_or((&name, &name));
                units.extend(self.unit(Kind::Album, artist, album, &path, mp3s(&path)));
            } else {
                for (child, is_dir) in files::entries(&path).unwrap_or_default() {
                    let child_name = file_name(&child);
                    if is_ignored(&child_name) {
                        continue;
                    }
                    if is_dir {
                        units.extend(self.unit(Kind::Folge, &name, &child_name, &child, mp3s(&child)));
                    } else if files::is_mp3(&child_name) {
                        units.extend(self.unit(
                            Kind::Hoerspiel,
                            &name,
                            &file_stem(&child),
                            &child,
                            vec![child.clone()],
                        ));
                    }
                }
            }
        }
        units.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        units
    }

    fn unit(&self, kind: Kind, series: &str, title: &str, path: &Path, files: Vec<PathBuf>) -> Option<Unit> {
        // A file may vanish between listing and here.
        let files: Vec<(PathBuf, fs::Metadata)> =
            files.into_iter().filter_map(|file| Some((file.clone(), file.metadata().ok()?))).collect();
        if files.is_empty() {
            return None;
        }
        let id = posix(path.strip_prefix(self.library).ok()?);
        let cover_rel =
            if kind.is_folder() { format!("{id}.jpg") } else { posix(&Path::new(&id).with_extension("jpg")) };
        let cover = files::locate(self.covers, &cover_rel).metadata().ok().filter(fs::Metadata::is_file);
        let id = nfc(&id);
        Some(Unit {
            kind,
            series: nfc(series),
            title: nfc(title),
            files: files.len(),
            bytes: files.iter().map(|(_, m)| m.len()).sum(),
            mtime: files.iter().map(|(_, m)| files::mtime(m)).fold(0.0, f64::max),
            cover: Cover {
                rel: nfc(&cover_rel),
                status: if cover.is_some() { "present" } else { "missing" },
            },
            sync: self.sync_status(&files),
            print: cover.map_or("no_cover", |meta| {
                let stamp = CoverStamp { rel: cover_rel, size: meta.len(), mtime: files::mtime(&meta) };
                self.print.status(&stamp).label()
            }),
            cards: self.cards.map(|cards| cards.get(&id).cloned().unwrap_or_default()),
            cards_pending: None,
            id,
        })
    }

    fn sync_status(&self, files: &[(PathBuf, fs::Metadata)]) -> &'static str {
        let Some(state) = self.sync else { return "unknown" };
        let (mut pending, mut unchanged) = (0, 0);
        for (file, meta) in files {
            let Ok(rel) = file.strip_prefix(self.library) else { continue };
            let remote = join_remote(self.remote_root, [posix(rel)]);
            if state.is_pending(&remote) {
                pending += 1;
            } else if state.is_unchanged(&remote, meta.len(), files::mtime(meta) as i64) {
                unchanged += 1;
            }
        }
        match (pending, unchanged) {
            (_, n) if n == files.len() => "synced",
            (0, 0) => "unsynced",
            (0, _) => "partial",
            _ => "pending",
        }
    }
}
