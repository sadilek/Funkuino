//! Where things live: the user's data, the installation's settings, and (in a
//! checkout) the project itself.
//!
//! The data folder holds the library, covers, print sheets and manifests. It
//! resolves as `FUNKUINO_DATA_DIR` > `data_dir` in config.json > the checkout
//! the binary was built in > `~/Funkuino`. The config directory holds what
//! belongs to this installation rather than to the library, credentials above
//! all: a media library gets copied and shared, a token should not ride along.
//!
//! Both are resolved once, on first use, so the dispatcher can still apply
//! `--config-dir` / `--data-dir` to the environment before anything asks.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};

use crate::state_file::{write_private_atomically, write_text_atomically};

pub const ENV_CONFIG_DIR: &str = "FUNKUINO_CONFIG_DIR";
pub const ENV_DATA_DIR: &str = "FUNKUINO_DATA_DIR";

/// The project's CLAUDE.md, which doubles as the embedded agent's knowledge.
pub const KNOWLEDGE: &str = include_str!("../CLAUDE.md");

/// A non-empty environment variable.
pub fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

pub fn home() -> PathBuf {
    env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

fn expand_user(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') => home().join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

/// Absolute, with symlinks resolved as far as the path exists; the rest is
/// normalised by name. Unlike `fs::canonicalize` it accepts a path that is yet
/// to be created.
pub fn resolve(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut resolved = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => {
                resolved.push(other);
                if let Ok(real) = fs::canonicalize(&resolved) {
                    resolved = real;
                }
            }
        }
    }
    resolved
}

fn default_config_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        home().join("Library/Application Support/Funkuino")
    } else if cfg!(windows) {
        env_value("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join("AppData/Roaming"))
            .join("Funkuino")
    } else {
        env_value("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"))
            .join("funkuino")
    }
}

pub fn config_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| env_value(ENV_CONFIG_DIR).map_or_else(default_config_dir, |d| expand_user(&d)))
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

/// The checkout this binary was built in, if it runs from one.
pub fn checkout() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let exe = fs::canonicalize(env::current_exe().ok()?).ok()?;
        exe.ancestors()
            .skip(1)
            .take(5)
            .find(|dir| {
                ["Cargo.toml", "bin/funkuino", "web/index.html"].iter().all(|f| dir.join(f).is_file())
            })
            .map(Path::to_path_buf)
    })
    .as_deref()
}

pub fn data_root() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        if let Some(dir) = env_value(ENV_DATA_DIR) {
            return resolve(&expand_user(&dir));
        }
        if let Some(dir) = read_config().get("data_dir").and_then(Value::as_str).filter(|d| !d.is_empty()) {
            return resolve(&expand_user(dir));
        }
        checkout().map_or_else(|| home().join("Funkuino"), Path::to_path_buf)
    })
}

pub fn library_dir() -> PathBuf {
    data_root().join("files")
}

/// Full-resolution title images, mirroring the layout of `files/`.
pub fn covers_dir() -> PathBuf {
    data_root().join("card-covers")
}

pub fn print_sheets_dir() -> PathBuf {
    data_root().join("print-sheets")
}

/// The manifests. Not hidden on purpose: whoever copies a library by hand
/// takes the folders they can see, and losing this one means uploading
/// everything again and reprinting every card.
pub fn status_dir() -> PathBuf {
    data_root().join("status")
}

pub fn extensions_dir() -> PathBuf {
    data_root().join("extensions")
}

/// A per-installation side file (`.agent-allow.json`, `CLAUDE.local.md`): in
/// the data folder, else in the checkout.
pub fn data_or_checkout(name: &str) -> PathBuf {
    let in_data = data_root().join(name);
    match checkout() {
        Some(root) if !in_data.exists() => root.join(name),
        _ => in_data,
    }
}

/// This program, for running one of its commands as a child process. Not a
/// PATH lookup: PATH may hold a different installation.
pub fn own_binary() -> PathBuf {
    env::current_exe().and_then(fs::canonicalize).unwrap_or_else(|_| PathBuf::from("funkuino"))
}

/// Find an executable on PATH.
pub fn which(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", env::consts::EXE_SUFFIX);
    env::split_paths(&env::var_os("PATH")?).map(|dir| dir.join(&file)).find(|p| is_executable(p))
}

#[cfg(unix)]
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub fn is_executable(path: &Path) -> bool {
    path.is_file()
}

// --- config.json -------------------------------------------------------------

/// config.json, or empty when it is missing or does not parse. It has several
/// writers (the macOS app's setup screen, Studio's settings dialog), so every
/// reader tolerates a broken file instead of failing.
pub fn read_config() -> Map<String, Value> {
    fs::read_to_string(config_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Held while one of the settings files is read, changed and written back.
static SETTINGS: Mutex<()> = Mutex::new(());

/// Merge values into config.json, keeping every other key; null removes a key.
///
/// A file that exists but does not parse is left alone: rewriting it would
/// silently drop the data folder setting.
pub fn update_config(changes: Map<String, Value>) -> Result<()> {
    let _turn = SETTINGS.lock().unwrap_or_else(PoisonError::into_inner);
    let path = config_file();
    let mut config: Map<String, Value> = if path.is_file() {
        serde_json::from_str(&fs::read_to_string(&path)?).context("config.json ist kein JSON-Objekt")?
    } else {
        Map::new()
    };
    for (key, value) in changes {
        if value.is_null() {
            config.shift_remove(&key);
        } else {
            config.insert(key, value);
        }
    }
    write_text_atomically(&path, &format!("{}\n", serde_json::to_string_pretty(&config)?))
}

// --- credentials.env ---------------------------------------------------------

/// Where secrets are written.
fn credentials_file() -> PathBuf {
    config_dir().join("credentials.env")
}

/// Simple `KEY=VALUE` lines.
fn parse_env(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| {
            let value = value.trim();
            let inside = |quote: char| value.strip_prefix(quote)?.strip_suffix(quote);
            let value = inside('"').or_else(|| inside('\'')).unwrap_or(value);
            (key.trim().to_string(), value.to_string())
        })
        .collect()
}

/// A secret. `.env` in the data folder or the checkout is still read, for older
/// setups. Looked up per key: the first file that names it decides, also when
/// it names it as empty.
pub fn credential(key: &str) -> Option<String> {
    let legacy = [Some(data_root()), checkout()].into_iter().flatten().map(|dir| dir.join(".env"));
    std::iter::once(credentials_file())
        .chain(legacy)
        .find_map(|file| parse_env(&fs::read_to_string(file).ok()?).remove(key))
        .filter(|value| !value.is_empty())
}

/// Store a secret, or clear it with an empty one, leaving the other lines
/// alone. A cleared one stays as `KEY=`, or an older `.env` would show through.
pub fn store_credential(key: &str, value: &str) -> Result<()> {
    if value.contains(['\n', '\r']) {
        bail!("Zeilenumbrüche sind hier nicht erlaubt");
    }
    let _turn = SETTINGS.lock().unwrap_or_else(PoisonError::into_inner);
    let path = credentials_file();
    let old = match fs::read_to_string(&path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            // Writing now would drop the other credentials in it.
            return Err(err).with_context(|| format!("{} ist nicht lesbar", path.display()));
        }
        text => text.unwrap_or_default(),
    };
    let others = old.lines().filter(|line| line.split_once('=').is_none_or(|(k, _)| k.trim() != key));
    let mut lines: Vec<String> = others.map(str::to_string).collect();
    // Quoted where reading it back would otherwise trim it.
    let quote = if value.trim() != value || value.starts_with(['"', '\'']) { "\"" } else { "" };
    lines.push(format!("{key}={quote}{value}{quote}"));
    write_private_atomically(&path, &format!("{}\n", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_may_have_comments_quotes_and_empty_values() {
        let read = parse_env("# SDK_TOKEN=old\nSDK_TOKEN = \"a=b\"\nEMPTY=\nnonsense\nX=\" \"y' \"\nY='\n");
        assert_eq!((read["SDK_TOKEN"].as_str(), read["EMPTY"].as_str(), read.len()), ("a=b", "", 4));
        assert_eq!((read["X"].as_str(), read["Y"].as_str()), (" \"y' ", "'"));
    }
}
