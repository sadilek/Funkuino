//! `funkuino cards`: put the covers that have no card yet onto one.
//!
//! This command selects the covers, hands them to a medium (`backends`) and
//! records what was printed. Without arguments that is everything new since the
//! last time, on A4 sheets.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use clap::{ArgAction, CommandFactory, FromArgMatches, Parser};
use regex::Regex;
use serde::Serialize;

use crate::backends::{self, Artifact};
use crate::cli;
use crate::files::{self, file_name, has_extension, is_ignored, posix};
use crate::paths;
use crate::print_state::{CoverStamp, PrintState, Printed};
use crate::run_lock::{self, RunLock};

/// Every cover image under `root`, sorted. Images count as ignored for sync, so
/// only folders are filtered by that.
pub fn collect_covers(root: &Path) -> Vec<PathBuf> {
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) {
        for (path, is_dir) in files::entries(dir).unwrap_or_default() {
            let name = file_name(&path);
            if is_dir {
                if !name.starts_with('.') && !is_ignored(&name) && !path.is_symlink() {
                    visit(&path, out);
                }
            } else if has_extension(&path, "jpg") && !name.starts_with("._") {
                out.push(path);
            }
        }
    }
    let mut found = Vec::new();
    visit(root, &mut found);
    found.sort();
    found
}

/// A cover's path below `card-covers/`, as the print history spells it.
pub fn relative_cover(cover: &Path) -> Result<String> {
    let covers = paths::covers_dir();
    if let Ok(rel) = cover.strip_prefix(&covers) {
        if rel.components().all(|part| matches!(part, Component::Normal(_))) {
            return Ok(posix(rel)); // most are, so thousands need no look at the disk
        }
    }
    let covers = paths::resolve(&covers);
    let cover = paths::resolve(cover);
    let rel = cover
        .strip_prefix(&covers)
        .with_context(|| format!("{} is not below {}", cover.display(), covers.display()));
    Ok(posix(rel?))
}

fn stamp(cover: &Path) -> Result<CoverStamp> {
    Ok(stamp_and_meta(cover)?.0)
}

fn stamp_and_meta(cover: &Path) -> Result<(CoverStamp, fs::Metadata)> {
    let meta = cover.metadata().with_context(|| format!("cannot read {}", cover.display()))?;
    Ok((CoverStamp { rel: relative_cover(cover)?, size: meta.len(), mtime: files::mtime(&meta) }, meta))
}

/// One print run at a time: each reads the history, prints for a while and
/// writes the history back.
pub fn claim_printing() -> Result<RunLock> {
    run_lock::claim("cards", "Es läuft gerade schon ein Druckauftrag (in Studio oder im Terminal).")
}

/// A cover with its print status, for Studio's picker.
#[derive(Serialize)]
pub struct CoverItem {
    pub rel: String,
    pub printed: &'static str,
    /// When the file appeared, where the system knows; else its mtime.
    pub birthtime: f64,
    pub size: u64,
    pub mtime: f64,
}

pub fn cover_items(state: &PrintState) -> Vec<CoverItem> {
    let item = |cover: PathBuf| {
        let (stamp, meta) = stamp_and_meta(&cover).ok()?;
        let created = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let created = created.map(|d| d.as_secs_f64());
        Some(CoverItem {
            printed: state.status(&stamp).label(),
            birthtime: created.unwrap_or(stamp.mtime),
            size: stamp.size,
            mtime: stamp.mtime,
            rel: files::nfc(&stamp.rel),
        })
    };
    collect_covers(&paths::covers_dir()).into_iter().filter_map(item).collect()
}

/// How many covers wait to be printed. Asked with every page state, so it does
/// no more than it has to.
pub fn count_new(state: &PrintState) -> usize {
    let is_new = |cover: &PathBuf| stamp(cover).is_ok_and(|stamp| state.status(&stamp) != Printed::Yes);
    collect_covers(&paths::covers_dir()).iter().filter(|cover| is_new(cover)).count()
}

/// Write a finished run into the print history; returns how many covers it
/// marked. The one place that does, whoever printed on whatever medium. Only
/// what the medium placed is marked: a card a service refused must stay new, or
/// it would never be ordered again.
pub fn record_run(state: &mut PrintState, covers: &[PathBuf], artifact: &Artifact) -> Result<usize> {
    let covers = artifact.placed.as_deref().unwrap_or(covers);
    let stamps = covers.iter().map(|cover| stamp(cover)).collect::<Result<Vec<_>>>()?;
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    state.mark_run(&stamps, &now, artifact.run.clone());
    state.save()?;
    Ok(covers.len())
}

#[derive(Parser)]
#[command(name = "funkuino cards")]
struct Args {
    /// Limit to a subpath under card-covers/ (default: all)
    path: Option<PathBuf>,
    /// Include already-printed covers, not only new ones
    #[arg(long)]
    all: bool,
    /// List what would be printed; write and mark nothing
    #[arg(long)]
    dry_run: bool,
    /// Produce the output but do not mark covers as printed
    #[arg(long)]
    no_mark: bool,
    /// Forget print history (optionally limited to PATH) and exit
    #[arg(long)]
    reset: bool,
    /// Revert the most recent run: its covers count as new again and its
    /// auto-generated sheet is removed. Repeat to step further back
    #[arg(long)]
    undo: bool,
    /// Which medium to print on
    #[arg(long, default_value = backends::DEFAULT)]
    backend: String,
    /// Open the result when done (default)
    #[arg(long, overrides_with = "no_open", action = ArgAction::SetTrue)]
    open: bool,
    /// Do not open the result, e.g. on a machine without a browser
    #[arg(long)]
    no_open: bool,
}

/// A medium owns its flags, so it has to be known before the arguments can be
/// parsed at all.
fn peek_backend(args: &[String]) -> &str {
    let mut found = backends::DEFAULT;
    for (i, arg) in args.iter().enumerate() {
        if let Some(name) = arg.strip_prefix("--backend=") {
            found = name;
        } else if arg == "--backend" {
            found = args.get(i + 1).map_or(found, String::as_str);
        }
    }
    found
}

pub fn main(args: &[String]) -> i32 {
    cli::report(run(args))
}

fn run(args: &[String]) -> Result<()> {
    let backend = backends::load(peek_backend(args))?;
    let about = format!("Lay card covers out for printing ({}).", backend.label());
    let matches = backend.add_flags(Args::command().about(about)).get_matches_from(cli::argv("cards", args));
    let args = Args::from_arg_matches(&matches)?;

    let _turn = (!args.dry_run).then(claim_printing).transpose()?;
    let mut state = PrintState::load();
    if let Some(warning) = state.load_status.warning("Der Druckverlauf") {
        out!("WARNUNG: {warning}");
    }
    if backend.preflight(&matches, &mut state)? {
        return Ok(());
    }
    // Joining an absolute path replaces the covers folder.
    let root = args.path.as_ref().map_or_else(paths::covers_dir, |path| paths::covers_dir().join(path));
    if args.reset {
        return reset(&mut state, args.path.as_ref().map(|_| relative_cover(&root)).transpose()?);
    }
    if args.undo {
        return undo(&mut state);
    }

    anyhow::ensure!(root.exists(), "not found: {}", root.display());
    let all = collect_covers(&root);
    if all.is_empty() {
        out!("No cover images (*.jpg) found under {}.", root.display());
        return Ok(());
    }
    let mut covers = Vec::new();
    for cover in &all {
        if args.all || state.status(&stamp(cover)?) != Printed::Yes {
            covers.push(cover.clone());
        }
    }
    if covers.is_empty() {
        out!(
            "Nothing new to print ({} cover(s) already printed). Use --all to reprint, or --reset to forget history.",
            all.len()
        );
        return Ok(());
    }

    out!("{} {} for {}:", covers.len(), if args.all { "cover(s)" } else { "new cover(s)" }, backend.label());
    for cover in &covers {
        out!("  {}", relative_cover(cover)?);
    }
    if args.dry_run {
        if let Some(extra) = backend.describe(&covers, &matches)? {
            out!("\n{extra}");
        }
        out!("\n(dry run — nothing written)");
        return Ok(());
    }

    let artifact = backend.emit(&covers, &matches, &|line| out!("{line}"))?;
    if args.no_mark {
        out!("(--no-mark: manifest unchanged; these covers still count as new.)");
    } else {
        let marked = record_run(&mut state, &covers, &artifact)?;
        out!(
            "Marked {marked} cover(s) as printed (undo with ./cards --undo, or ./cards --reset to redo all)."
        );
        if marked < covers.len() {
            out!("NOTE: {} cover(s) were not placed and still count as new.", covers.len() - marked);
        }
    }
    if !args.no_open {
        if let Err(problem) = backends::reveal(&artifact.open) {
            err!("(could not open it: {problem:#})");
        }
    }
    Ok(())
}

fn reset(state: &mut PrintState, rel: Option<String>) -> Result<()> {
    let rel = rel.unwrap_or_default();
    let count = state.forget_under(&rel);
    state.save()?;
    let scope = if rel.is_empty() { String::new() } else { format!(" under '{rel}'") };
    out!("Forgot print history for {count} cover(s){scope}. They now count as new.");
    Ok(())
}

/// A name `backends::pdf` gives by itself.
fn is_sheet_name(name: &str) -> bool {
    static NAME: OnceLock<Regex> = OnceLock::new();
    NAME.get_or_init(|| Regex::new(r"^cards-\d{8}-\d{6}(-\d+)?\.pdf$").unwrap()).is_match(name)
}

fn undo(state: &mut PrintState) -> Result<()> {
    let Some(run) = state.undo_last() else {
        out!("No print run to undo.");
        return Ok(());
    };
    state.save()?;
    out!(
        "Undid the print run from {}: {} cover(s) count as new again.",
        run["at"].as_str().unwrap_or("?"),
        run["changes"].as_object().map_or(0, |changes| changes.len())
    );
    if let Some(sheet) = run["out"].as_str().map(Path::new).filter(|sheet| sheet.exists()) {
        // Only our own timestamped sheet, never a file placed with --out.
        if sheet.parent().map(paths::resolve) == Some(paths::resolve(&paths::print_sheets_dir()))
            && is_sheet_name(&file_name(sheet))
        {
            fs::remove_file(sheet)?;
            out!("Removed the superseded sheet {}.", file_name(sheet));
        } else {
            out!("(Left {} in place — delete it yourself if not needed.)", sheet.display());
        }
    }
    if let Some(url) = run["url"].as_str() {
        // An order lives at the service and cannot be taken back from here.
        out!(
            "NOTE: the order at {url} is not cancelled — it stays there as a draft with its cards. Ordering these \
             covers again starts a second order; delete the cards on that page first (on the command line, --uuid {} \
             adds to this order instead and skips the cards already in it).",
            url.trim_end_matches('/').rsplit('/').next().unwrap_or_default()
        );
    }
    Ok(())
}
