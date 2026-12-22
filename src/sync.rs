//! `funkuino sync`: a one-way, rsync-style mirror of `files/` onto a box.
//!
//! A directory listing says which files exist there, the manifest says which
//! changed here since. What is new or changed is uploaded, one at a time;
//! `--delete` also removes what no longer exists locally.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{ensure, Result};
use clap::Parser;
use serde::Serialize;

use crate::device::{self, Client, Config};
use crate::files::{self, is_ignored, join_remote};
use crate::paths;
use crate::run_lock::{self, RunLock};
use crate::sync_state::SyncState;

/// Written by the box itself; `--delete` never touches it.
const PROTECTED: &str = "/backup.txt";

/// Uploads below this size need no progress bar.
const PROGRESS_FROM: u64 = 1_000_000;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Stats {
    pub added: u64,
    pub updated: u64,
    /// Interrupted before, uploaded again.
    pub resumed: u64,
    pub skipped: u64,
    /// Adopted: already on the box and trusted as complete.
    pub seeded: u64,
    pub deleted: u64,
    pub failed: u64,
    pub bytes_sent: u64,
    /// Local files considered.
    pub files: u64,
    /// On the box, but not in our manifest.
    pub adoptable: u64,
    pub adoptable_bytes: u64,
    /// Stopped before the first upload to ask (see `Options::offer_adopt`).
    pub adopt_offered: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub delete: bool,
    pub dry_run: bool,
    /// Trust files the manifest does not know. We cannot verify that they are
    /// complete, so only on an explicit choice.
    pub adopt_existing: bool,
    /// Studio: if there are such files, return right after the listing so the
    /// user can choose. A dry run always completes and only counts them.
    pub offer_adopt: bool,
}

/// A local file and where it belongs on the box.
#[derive(Clone, Debug)]
pub struct Planned {
    pub local: PathBuf,
    pub remote: String,
    pub size: u64,
    pub mtime: i64,
}

impl Planned {
    pub fn new(local: PathBuf, library: &Path, remote_root: &str) -> Result<Self> {
        let meta = local.metadata()?;
        let remote = join_remote(remote_root, [files::posix(local.strip_prefix(library)?)]);
        Ok(Planned { remote, size: meta.len(), mtime: files::mtime(&meta) as i64, local })
    }
}

pub fn mirror(
    client: &Client,
    cfg: &Config,
    state: &mut SyncState,
    options: Options,
    log: &dyn Fn(&str),
    progress: &dyn Fn(&Planned, u64),
) -> Result<Stats> {
    let library = &cfg.local_dir;
    ensure!(library.is_dir(), "Local directory does not exist: {}", library.display());

    log("Indexing device (fast listing) ...");
    let (remote_files, remote_dirs) = client.remote_index(&cfg.remote_root)?;

    let plan = files::walk(library, &|name| !is_ignored(name))?
        .into_iter()
        .map(|path| Planned::new(path, library, &cfg.remote_root))
        .collect::<Result<Vec<_>>>()?;

    let mut stats = Stats { files: plan.len() as u64, ..Stats::default() };
    for file in plan.iter().filter(|f| state.get(&f.remote).is_none() && remote_files.contains(&f.remote)) {
        stats.adoptable += 1;
        stats.adoptable_bytes += file.size;
    }
    if options.offer_adopt && stats.adoptable > 0 && !options.adopt_existing && !options.dry_run {
        stats.adopt_offered = true;
        return Ok(stats);
    }

    let present: BTreeSet<String> = remote_files.iter().map(|path| fat_name(path)).collect();
    for file in &plan {
        let exists = remote_files.contains(&file.remote);
        // Unchanged since its upload, but only worth skipping while it is
        // there: the box may have got a new or freshly formatted card.
        if state.is_unchanged(&file.remote, file.size, file.mtime)
            && present.contains(&fat_name(&file.remote))
        {
            stats.skipped += 1;
            continue;
        }
        if state.get(&file.remote).is_none() && exists && options.adopt_existing {
            if !options.dry_run {
                state.adopt(&file.remote, file.size, file.mtime);
            }
            stats.seeded += 1;
            continue;
        }
        let (action, counter) = if state.is_pending(&file.remote) {
            ("resume", &mut stats.resumed)
        } else if exists {
            ("update", &mut stats.updated)
        } else {
            ("add", &mut stats.added)
        };
        log(&format!("  {action:>6}  {}  ({} B)", file.remote, thousands(file.size)));
        if !options.dry_run {
            // Intent before, success after: an interrupted upload is retried.
            state.mark_pending(&file.remote)?;
            if let Err(err) = client.upload(&file.local, &file.remote, &|sent| progress(file, sent)) {
                // Stays pending for the next run; one bad upload must not
                // abort the rest.
                log(&format!("  FAILED  {}: {err:#}", file.remote));
                stats.failed += 1;
                continue;
            }
            state.mark_synced(&file.remote, file.size, file.mtime)?;
        }
        *counter += 1;
        stats.bytes_sent += file.size;
    }

    if options.delete {
        delete_extras(
            client,
            cfg,
            state,
            &plan,
            (&remote_files, &remote_dirs),
            options.dry_run,
            &mut stats,
            log,
        )?;
    }
    if !options.dry_run {
        state.completed()?;
    }
    Ok(stats)
}

/// A remote path the way the SD card tells names apart: FAT ignores case and
/// drops dots and spaces at the end. Compared literally, a file whose name the
/// card changed would look missing and be sent again at every sync.
pub fn fat_name(remote: &str) -> String {
    let parts = remote.split('/').map(|part| part.trim_end_matches(['.', ' ']).to_lowercase());
    parts.collect::<Vec<_>>().join("/")
}

/// Take a box for one run. It does one storage operation at a time, and its
/// manifest is rewritten around every upload.
pub fn claim_box(id: &str) -> Result<RunLock> {
    let name = SyncState::file_name(id);
    run_lock::claim(
        name.trim_end_matches(".json"),
        "Mit diesem ESPuino läuft gerade schon ein Abgleich (in Studio, im Terminal oder durch den Agenten).",
    )
}

#[allow(clippy::too_many_arguments)]
fn delete_extras(
    client: &Client,
    cfg: &Config,
    state: &mut SyncState,
    plan: &[Planned],
    (remote_files, remote_dirs): (&BTreeSet<String>, &BTreeSet<String>),
    dry_run: bool,
    stats: &mut Stats,
    log: &dyn Fn(&str),
) -> Result<()> {
    // An empty local side means a wrong path or an unmounted disk.
    if plan.is_empty() {
        log("Refusing to delete: no local files found (safety guard).");
        return Ok(());
    }
    let local_files: BTreeSet<&str> = plan.iter().map(|f| f.remote.as_str()).collect();
    for path in remote_files.iter().filter(|p| !local_files.contains(p.as_str()) && *p != PROTECTED) {
        log(&format!("  delete  {path}"));
        if !dry_run {
            client.delete(path)?;
            state.forget(path)?;
        }
        stats.deleted += 1;
    }

    let mut local_dirs = BTreeSet::new();
    collect_dirs(&cfg.local_dir, &cfg.remote_root, &mut local_dirs)?;
    let mut extra: Vec<&String> = remote_dirs.difference(&local_dirs).collect();
    extra.sort_by_key(|path| std::cmp::Reverse(path.matches('/').count())); // deepest first
    for path in extra {
        log(&format!("   rmdir  {path}"));
        if !dry_run {
            if let Err(err) = client.delete(path) {
                log(&format!("          could not remove {path}: {err:#}"));
            }
        }
    }
    Ok(())
}

/// Every local folder's path on the box, empty ones included.
fn collect_dirs(dir: &Path, remote: &str, out: &mut BTreeSet<String>) -> Result<()> {
    for (path, is_dir) in files::entries(dir)? {
        // An ignored one may be the work folder of a download, gone by now.
        let name = files::file_name(&path);
        if is_dir && !is_ignored(&name) {
            let remote = join_remote(remote, [name]);
            if !path.is_symlink() {
                collect_dirs(&path, &remote, out)?;
            }
            out.insert(remote);
        }
    }
    Ok(())
}

pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Mirror files/ onto the ESPuino over HTTP.
#[derive(Parser)]
#[command(name = "funkuino sync")]
struct Args {
    /// ESPuino hostname or IP
    #[arg(long)]
    host: Option<String>,
    /// A device set up in Studio, by name (default: the one chosen in Studio)
    #[arg(long)]
    device: Option<String>,
    /// Local directory to mirror from
    #[arg(long)]
    local_dir: Option<PathBuf>,
    /// Remote root directory on the device
    #[arg(long)]
    remote_root: Option<String>,
    /// Delete device files/dirs that no longer exist locally
    #[arg(long)]
    delete: bool,
    /// Show planned changes without modifying the device
    #[arg(long)]
    dry_run: bool,
    /// Trust files already on the device as complete without uploading
    /// (one-time seeding of a pre-populated device; off by default so partial
    /// leftovers are re-uploaded)
    #[arg(long)]
    adopt_existing: bool,
}

pub fn main(args: &[String]) -> i32 {
    let args = Args::parse_from(crate::cli::argv("sync", args));
    let mut cfg = match Config::load(args.device.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            let known = device::saved_devices(&paths::read_config());
            let names: Vec<&str> = known.iter().map(|d| d.label()).collect();
            err!("ERROR: {err} Eingerichtet: {}", names.join(", "));
            return 2;
        }
    };
    if let Some(host) = args.host {
        cfg.host = host;
    }
    if let Some(dir) = args.local_dir {
        cfg.local_dir = dir;
    }
    if let Some(root) = args.remote_root {
        cfg.remote_root = root;
    }

    let client = Client::new(&cfg);
    let info = match client.info() {
        Ok(info) => info,
        Err(err) => {
            err!("ERROR: cannot reach ESPuino at {}: {err:#}", cfg.host);
            return 1;
        }
    };
    // The MAC is the box's identity, however it was reached.
    let mac = info["wifi"]["macAddress"].as_str().unwrap_or_default();
    out!(
        "ESPuino sync -> {} [{}]  (local: {})",
        cfg.host,
        if mac.is_empty() { "MAC unknown" } else { mac },
        cfg.local_dir.display()
    );
    if args.dry_run {
        out!("DRY RUN - no changes will be made.\n");
    }

    let id = if mac.is_empty() { &cfg.host } else { mac };
    let _box = match claim_box(id) {
        Ok(lock) => lock,
        Err(err) => {
            err!("ERROR: {err:#}");
            return 1;
        }
    };
    let mut state = SyncState::load(&paths::status_dir(), id, &cfg.host);
    if let Some(warning) = state.load_status.warning("Der Abgleichstand") {
        // Loud: otherwise the full upload that follows looks like a bug.
        out!("WARNUNG: {warning}");
    }

    let start = Instant::now();
    let options = Options {
        delete: args.delete,
        dry_run: args.dry_run,
        adopt_existing: args.adopt_existing,
        offer_adopt: false,
    };
    let bar = ProgressBar::new();
    let log = |line: &str| {
        bar.finish();
        out!("{line}");
    };
    let result = mirror(&client, &cfg, &mut state, options, &log, &|file, sent| bar.show(file, sent));
    bar.finish();
    let stats = match result {
        Ok(stats) => stats,
        Err(err) => {
            err!("ERROR: {err:#}");
            return 1;
        }
    };

    out!(
        "\nDone in {:.1}s: {} added, {} updated, {} re-uploaded, {} already-present, {} unchanged, \
         {} deleted, {} failed, {:.1} MiB sent.",
        start.elapsed().as_secs_f64(),
        stats.added,
        stats.updated,
        stats.resumed,
        stats.seeded,
        stats.skipped,
        stats.deleted,
        stats.failed,
        stats.bytes_sent as f64 / 1_048_576.0
    );
    if args.dry_run && stats.adoptable > 0 && !args.adopt_existing {
        out!(
            "NOTE: {} file(s) listed as 'update' are already on the device but were never uploaded by \
             this tool (e.g. a card filled at a computer). If they are complete copies, \
             --adopt-existing takes them over instead of uploading them again.",
            stats.adoptable
        );
    }
    if stats.failed > 0 {
        err!("NOTE: {} file(s) failed and stay pending; run ./sync again to retry.", stats.failed);
    }
    0
}

/// A one-line upload bar, on a terminal only.
struct ProgressBar {
    enabled: bool,
    open: Cell<bool>,
}

impl ProgressBar {
    fn new() -> Self {
        ProgressBar { enabled: io::stdout().is_terminal(), open: Cell::new(false) }
    }

    fn show(&self, file: &Planned, sent: u64) {
        if !self.enabled || file.size < PROGRESS_FROM {
            return;
        }
        const WIDTH: usize = 24;
        let mut label = file.remote.rsplit('/').next().unwrap_or_default().to_string();
        if label.chars().count() > 34 {
            label = label.chars().take(31).chain("...".chars()).collect();
        }
        let done = sent as f64 / file.size as f64;
        print!(
            "\r    [{:<WIDTH$}] {:3.0}%  {:>6}/{} KiB  {label}",
            "#".repeat((done * WIDTH as f64) as usize),
            done * 100.0,
            sent / 1024,
            file.size / 1024
        );
        let _ = io::stdout().flush();
        self.open.set(true);
    }

    fn finish(&self) {
        if self.open.replace(false) {
            println!();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_compare_as_on_the_sd_card() {
        assert_eq!(super::fat_name("/Folge 1./Ärger .MP3"), "/folge 1/ärger .mp3");
        assert_ne!(super::fat_name("/a/b"), super::fat_name("/ab"));
    }

    #[test]
    fn thousands_are_grouped() {
        for (n, text) in [(0, "0"), (999, "999"), (1000, "1,000"), (1234567, "1,234,567")] {
            assert_eq!(super::thousands(n), text);
        }
    }
}
