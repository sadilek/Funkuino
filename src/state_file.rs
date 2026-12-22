//! Reading and writing the manifests so that neither a crash nor a power cut
//! can lose them quietly.

use std::ffi::OsString;
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::paths;

const STATUS_README: &str = "\
Dieser Ordner gehört zur Funkuino-Mediathek.

Hier merkt sich Funkuino, was bereits auf welchem ESPuino liegt, welche
Karten schon gedruckt sind und welche Karte was abspielt (rfid-cards.json,
für alle Geräte gemeinsam). Beim Verschieben oder Sichern der Mediathek also
bitte mitnehmen.

Verloren ist nichts, wenn er fehlt: der nächste Abgleich lädt dann alles erneut
auf das Gerät, im Kartendruck gelten wieder alle Cover als ungedruckt, und die
Kartenzuordnungen werden von den Geräten neu eingelesen.
";

pub fn unix_time() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn with_appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Replace a file's contents so that a power cut cannot leave half a file.
///
/// Temp file and rename is only half of it: the rename can reach the disk
/// before the data does, and what survives is then an *empty* file where the
/// manifest was. So the temp file is synced before the rename, the directory
/// after it.
pub fn write_text_atomically(path: &Path, text: &str) -> Result<()> {
    write_atomically(path, text, false)
}

/// The same for a file only its owner may read.
pub fn write_private_atomically(path: &Path, text: &str) -> Result<()> {
    write_atomically(path, text, true)
}

fn write_atomically(path: &Path, text: &str, private: bool) -> Result<()> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    // Through a symlink, so the link survives the rename.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path.parent().context("path without a folder")?;
    fs::create_dir_all(dir)?;
    // A name of its own: two writers of one temp file would mix their contents.
    let unique = format!(".{}-{}.tmp", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
    let tmp = with_appended(path, &unique);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let written = options.open(&tmp).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    });
    if let Err(err) = written {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    // Windows cannot open a directory to sync it; NTFS journals the rename.
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// How a manifest loaded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadStatus {
    Ok,
    #[default]
    Missing,
    /// Unreadable; the backup stood in.
    Recovered,
    /// Unreadable, and no usable backup.
    Lost,
}

impl LoadStatus {
    /// A sentence for a manifest that did not load cleanly.
    pub fn warning(self, what: &str) -> Option<String> {
        match self {
            LoadStatus::Ok | LoadStatus::Missing => None,
            LoadStatus::Recovered => Some(format!(
                "{what} war beschädigt und wurde aus der Sicherung wiederhergestellt. \
                 Die letzte Sitzung fehlt darin evtl."
            )),
            LoadStatus::Lost => Some(format!(
                "{what} war beschädigt und ließ sich nicht wiederherstellen — die \
                 beschädigte Datei liegt daneben (.corrupt-…)."
            )),
        }
    }
}

fn parse(path: &Path) -> Option<Map<String, Value>> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Load a manifest, falling back to its backup.
///
/// Reading changes nothing on disk, so whoever looks next gets the same answer:
/// Studio reads the manifests for display long before a run writes them. The
/// damaged file is put aside by the save that replaces it.
pub fn read(path: &Path) -> (Map<String, Value>, LoadStatus) {
    if !path.is_file() {
        return (Map::new(), LoadStatus::Missing);
    }
    if let Some(data) = parse(path) {
        return (data, LoadStatus::Ok);
    }
    match parse(&with_appended(path, ".bak")) {
        Some(data) => (data, LoadStatus::Recovered),
        None => (Map::new(), LoadStatus::Lost),
    }
}

/// The file behind a manifest. Keeps one previous-good copy per run, so the
/// worst case is "the last run is missing" rather than a full re-upload.
#[derive(Clone, Debug)]
pub struct StateFile {
    pub path: PathBuf,
    backed_up: bool,
}

impl StateFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path, backed_up: false }
    }

    pub fn save(&mut self, text: &str) -> Result<()> {
        ensure_status_dir()?;
        if !self.backed_up {
            if self.path.is_file() {
                // One that does not parse is kept as evidence, and must not
                // replace the backup.
                let copy = match parse(&self.path) {
                    Some(_) => ".bak".to_string(),
                    None => format!(".corrupt-{}", unix_time() as u64),
                };
                let _ = fs::copy(&self.path, with_appended(&self.path, &copy));
            }
            self.backed_up = true;
        }
        write_text_atomically(&self.path, text)
            .with_context(|| format!("cannot write {}", self.path.display()))
    }
}

/// Create the status folder, with the note that explains what it is.
pub fn ensure_status_dir() -> Result<()> {
    let dir = paths::status_dir();
    fs::create_dir_all(&dir)?;
    let readme = dir.join("README.txt");
    if !readme.exists() {
        let _ = fs::write(readme, STATUS_README);
    }
    Ok(())
}

/// Pretty JSON with a chosen indent (the manifests stay readable and diffable).
pub fn to_json(value: &impl Serialize, indent: &str) -> Result<String> {
    let mut out = Vec::new();
    let format = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    value.serialize(&mut serde_json::Serializer::with_formatter(&mut out, format))?;
    Ok(String::from_utf8(out)?)
}

/// The same value with every object's keys sorted.
pub fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}
