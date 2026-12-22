//! `funkuino covers`: extract embedded covers from `files/` into
//! `card-covers/`, at full resolution, for printing cards.
//!
//! New downloads save theirs automatically; this is for a library that was
//! filled some other way. An up-to-date cover is skipped.

use std::path::{Path, PathBuf};

use anyhow::{ensure, Result};
use clap::Parser;

use crate::cli;
use crate::device::Config;
use crate::ffmpeg::{self, make_jpg};
use crate::files::{self, cover_path_for, posix};
use crate::paths;

/// Extract cover images from files/ into card-covers/ for printing cards.
#[derive(Parser)]
#[command(name = "funkuino covers")]
struct Args {
    /// Limit to a subpath under files/ (default: all)
    path: Option<PathBuf>,
    /// Rewrite even up-to-date covers
    #[arg(long)]
    force: bool,
}

pub fn main(args: &[String]) -> i32 {
    let args = Args::parse_from(cli::argv("covers", args));
    cli::report(run(args))
}

fn run(args: Args) -> Result<()> {
    ffmpeg::require("extract cover images")?;
    let library = Config::load(None)?.local_dir;
    // Joining an absolute path replaces the library.
    let root = args.path.map_or_else(|| library.clone(), |path| library.join(path));
    ensure!(root.exists(), "not found: {}", root.display());

    let (mut written, mut skipped, mut without) = (0, 0, 0);
    for mp3 in files::walk(&root, &files::is_mp3)? {
        let Some(dest) = cover_path_for(&mp3, &library) else {
            anyhow::bail!("{} is outside {}", mp3.display(), library.display());
        };
        if !args.force && is_newer(&dest, &mp3) {
            skipped += 1;
        } else if ffmpeg::has_cover(&mp3) && make_jpg(&mp3, &dest, None).is_ok() {
            out!("  cover  {}", posix(dest.strip_prefix(paths::covers_dir())?));
            written += 1;
        } else {
            without += 1;
        }
    }
    out!("\nCovers: {written} written, {skipped} up-to-date, {without} without embedded art.");
    Ok(())
}

fn is_newer(a: &Path, b: &Path) -> bool {
    let modified = |path: &Path| path.metadata().and_then(|m| m.modified()).ok();
    modified(a).is_some_and(|a| Some(a) >= modified(b))
}
