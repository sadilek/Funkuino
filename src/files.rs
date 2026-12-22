//! The library on disk: which files count, how they are walked, and how a
//! local path maps to a cover and to a path on the device.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::paths;

/// Names that stay on the computer: system cruft, our own markers, and cover
/// images, which the box has no display for.
pub fn is_ignored(name: &str) -> bool {
    const EXACT: &[&str] = &[
        ".DS_Store",
        ".Spotlight-V100",
        ".Trashes",
        ".fseventsd",
        ".TemporaryItems",
        ".apdisk",
        "@eaDir",
        "Thumbs.db",
        "desktop.ini",
        ".git",
        // Marks a folder as an album (see library.rs).
        ".album",
    ];
    // `.__dl_*` is the work dir of a running download (download.rs).
    const PREFIXES: &[&str] = &["._", ".__dl_"];
    const SUFFIXES: &[&str] = &[".tmp", ".jpg", ".jpeg", ".png", ".gif", ".bmp", ".webp"];
    EXACT.contains(&name)
        || PREFIXES.iter().any(|p| name.starts_with(p))
        || SUFFIXES.iter().any(|s| name.ends_with(s))
}

pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

pub fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

pub fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

pub fn file_stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// A relative path with `/` between its parts, whatever the platform uses.
pub fn posix(path: &Path) -> String {
    path.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// A folder's entries sorted by name, as (path, is_dir).
pub fn entries(dir: &Path) -> Result<Vec<(PathBuf, bool)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        // The listing already says what it is; only a link has to be followed.
        let is_dir = match entry.file_type() {
            Ok(kind) if !kind.is_symlink() => kind.is_dir(),
            _ => path.is_dir(),
        };
        found.push((path, is_dir));
    }
    found.sort_by(|a, b| a.0.file_name().cmp(&b.0.file_name()));
    Ok(found)
}

/// Every file below `root` that `keep` accepts by name: a folder's own files
/// first, then its subfolders, each sorted. Ignored folders are skipped and
/// symlinked ones are not followed.
pub fn walk(root: &Path, keep: &dyn Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
    fn visit(dir: &Path, keep: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>) -> Result<()> {
        let mut dirs = Vec::new();
        for (path, is_dir) in entries(dir)? {
            let name = file_name(&path);
            if is_dir {
                if !is_ignored(&name) && !path.is_symlink() {
                    dirs.push(path);
                }
            } else if keep(&name) {
                out.push(path);
            }
        }
        dirs.iter().try_for_each(|dir| visit(dir, keep, out))
    }
    let mut out = Vec::new();
    if root.is_dir() {
        visit(root, keep, &mut out)?;
    }
    Ok(out)
}

pub fn is_mp3(name: &str) -> bool {
    has_extension(Path::new(name), "mp3") && !is_ignored(name)
}

/// The files directly in `dir` with one of these extensions, sorted by name.
pub fn with_extension(dir: &Path, extension: &str) -> Vec<PathBuf> {
    entries(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|(path, is_dir)| {
            !is_dir && has_extension(path, extension) && !file_name(path).starts_with("._")
        })
        .map(|(path, _)| path)
        .collect()
}

/// One path component: umlauts and spaces stay, what no file name can hold
/// becomes `_`.
pub fn safe_name(name: &str) -> String {
    let name = unsafe_chars().replace_all(name, "_");
    let name = name.trim_matches([' ', '.']);
    if name.is_empty() { "untitled" } else { name }.to_string()
}

pub fn unsafe_chars() -> &'static Regex {
    static CHARS: OnceLock<Regex> = OnceLock::new();
    CHARS.get_or_init(|| Regex::new(r#"[/\\:*?"<>|\x00-\x1f]"#).unwrap())
}

/// Move a file to a name that must be free. Renaming would replace whatever a
/// parallel run has put there since anyone looked.
pub fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => fs::remove_file(from),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        // A drive without hard links (exFAT, some network shares).
        Err(_) if to.exists() => Err(io::ErrorKind::AlreadyExists.into()),
        Err(_) => fs::rename(from, to),
    }
}

/// The file behind a composed relative path, as a manifest or the page names
/// it. macOS finds it under either spelling; elsewhere a library copied from a
/// Mac has decomposed names, which only a look into the folders matches.
pub fn locate(root: &Path, rel: &str) -> PathBuf {
    let direct = root.join(rel);
    if cfg!(target_os = "macos") || rel.is_ascii() || direct.exists() {
        return direct;
    }
    locate_composed(root, rel).unwrap_or(direct)
}

fn locate_composed(root: &Path, rel: &str) -> Option<PathBuf> {
    rel.split('/').try_fold(root.to_path_buf(), |dir, part| {
        let found = entries(&dir).ok()?.into_iter().find(|(path, _)| nfc(&file_name(path)) == nfc(part));
        found.map(|(path, _)| path)
    })
}

pub fn mtime(meta: &fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

/// The cover image of an audio file or album folder: the same relative path
/// under `card-covers/`, as `.jpg`. None if it lies outside the library.
pub fn cover_path_for(media: &Path, library: &Path) -> Option<PathBuf> {
    let media = paths::resolve(media);
    let rel = media.strip_prefix(paths::resolve(library)).ok()?;
    let stem = if media.is_dir() { file_name(rel) } else { file_stem(rel) };
    Some(paths::covers_dir().join(rel).with_file_name(format!("{stem}.jpg")))
}

/// Join remote path parts into an absolute, normalised device path.
///
/// The device needs a leading slash, but `base` (the configured root folder)
/// need not have one: a relative "mp3/…" is accepted by the box and silently
/// plays nothing. The result is composed Unicode (NFC), which is what the
/// device stores, while macOS hands out decomposed names: without that every
/// accented file would look missing and be uploaded again.
pub fn join_remote<S: AsRef<str>>(base: &str, parts: impl IntoIterator<Item = S>) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut add = |text: &str| {
        for part in text.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    out.pop();
                }
                name => out.push(nfc(name)),
            }
        }
    };
    add(base);
    for part in parts {
        add(part.as_ref());
    }
    format!("/{}", out.join("/"))
}

/// Device path -> path relative to the box's root folder, composed; None when
/// it lies outside. The inverse of `join_remote`. Outside must not mean
/// "unchanged": "/Lieder/x.mp3" would then claim the title "Lieder/x.mp3" that
/// actually lives at "/mp3/Lieder/x.mp3".
pub fn relative_remote(device_path: &str, remote_root: &str) -> Option<String> {
    let path = nfc(device_path.trim_start_matches('/'));
    let root = nfc(remote_root.trim_matches('/'));
    let rel = if root.is_empty() { path } else { path.strip_prefix(&format!("{root}/"))?.to_string() };
    (!rel.is_empty()).then_some(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths_are_absolute_composed_and_normalised() {
        assert_eq!(join_remote("/", ["Lieder", "a.mp3"]), "/Lieder/a.mp3");
        assert_eq!(join_remote("mp3", ["x"]), "/mp3/x");
        assert_eq!(join_remote("/mp3/", ["", ".", "a/b"]), "/mp3/a/b");
        assert_eq!(join_remote("/", ["Fru\u{308}hling"]), "/Fr\u{fc}hling");
        assert_eq!(join_remote("/", [""; 0]), "/");
    }

    #[test]
    fn relative_is_the_inverse_and_refuses_outsiders() {
        assert_eq!(relative_remote("/mp3/Lieder/x.mp3", "/mp3").as_deref(), Some("Lieder/x.mp3"));
        assert_eq!(relative_remote("/Lieder/x.mp3", "/mp3"), None);
        assert_eq!(relative_remote("/mp3s/x.mp3", "/mp3"), None);
        assert_eq!(relative_remote("/Lieder/x.mp3", "/").as_deref(), Some("Lieder/x.mp3"));
    }

    #[test]
    fn names_become_file_names() {
        assert_eq!(safe_name("Die drei ??? Kids"), "Die drei ___ Kids");
        assert_eq!(safe_name(" .Größe/Maß. "), "Größe_Maß");
        assert_eq!(safe_name("../Anderes"), "_Anderes");
        assert_eq!(safe_name("..."), "untitled");
    }

    #[test]
    fn decomposed_names_are_found_by_their_composed_path() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("Fru\u{308}hling/Scho\u{308}n.mp3");
        fs::create_dir(file.parent().unwrap()).unwrap();
        fs::write(&file, "x").unwrap();
        assert_eq!(locate_composed(root.path(), "Fr\u{fc}hling/Sch\u{f6}n.mp3"), Some(file));
        assert_eq!(locate_composed(root.path(), "Fr\u{fc}hling/Nichts.mp3"), None);
    }

    #[test]
    fn moving_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b] = ["a", "b"].map(|name| dir.path().join(name));
        fs::write(&a, "a").unwrap();
        move_new(&a, &b).unwrap();
        fs::write(&a, "again").unwrap();
        assert!(move_new(&a, &b).is_err());
        assert_eq!(fs::read_to_string(&b).unwrap(), "a");
        assert!(a.exists());
    }

    #[test]
    fn ignored_names() {
        for name in [".DS_Store", "._x.mp3", ".__dl_001_42__", "cover.jpg", "a.tmp", ".album"] {
            assert!(is_ignored(name), "{name}");
        }
        for name in ["01 Lied.mp3", "Folge 1", "jpg", ".hidden"] {
            assert!(!is_ignored(name), "{name}");
        }
    }
}
