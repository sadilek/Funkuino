//! The default medium: square cards on sheets of A4, to laminate and cut.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Arg, ArgAction, ArgMatches};
use serde_json::Map;

use super::{Artifact, Backend};
use crate::paths;
use crate::render::{self, Layout, DEFAULT_CARD_CM, DEFAULT_COLS};

pub struct Pdf;

fn layout(args: &ArgMatches) -> Result<Layout> {
    let cols = args.get_one("cols").copied().unwrap_or(DEFAULT_COLS);
    Layout::new(args.get_one("card-cm").copied().unwrap_or(DEFAULT_CARD_CM), cols)
}

/// Named after the time, and a second run within one second gets a suffix:
/// undoing a run deletes its sheet, so it must not be another run's too.
fn free_sheet() -> PathBuf {
    let name = format!("cards-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let names = std::iter::once(name.clone()).chain((2..).map(|i| format!("{name}-{i}")));
    let mut sheets = names.map(|name| paths::print_sheets_dir().join(format!("{name}.pdf")));
    sheets.find(|sheet| !sheet.exists()).expect("numbers do not run out")
}

/// Only whole sheets can be laminated, so say what a partial one lacks.
fn partial_page_note(count: usize, per_page: usize) -> Option<String> {
    let on_last = count % per_page;
    (on_last > 0).then(|| {
        format!(
            "NOTE: the last page has {on_last}/{per_page} cards. Add {} more cover(s) for a full page — or \
             './cards --undo' to drop this run, download more, and reprint a full sheet.",
            per_page - on_last
        )
    })
}

impl Backend for Pdf {
    fn id(&self) -> &str {
        "pdf"
    }

    fn label(&self) -> &str {
        "A4-Bogen (Papier)"
    }

    fn has_pages(&self) -> bool {
        true
    }

    fn add_flags(&self, command: clap::Command) -> clap::Command {
        let flag = |name: &'static str, help: &'static str| Arg::new(name).long(name).help(help);
        command.args([
            flag("cols", "Cards per row").value_parser(clap::value_parser!(u32)).default_value("3"),
            flag("card-cm", "Card edge length in centimetres")
                .value_parser(clap::value_parser!(f64))
                .default_value("6"),
            flag("no-marks", "Do not draw cut-guide tick marks").action(ArgAction::SetTrue),
            flag("no-trim", "Do not trim solid side bars before squaring").action(ArgAction::SetTrue),
            flag("out", "Output PDF path (default: print-sheets/cards-<timestamp>.pdf)")
                .value_parser(clap::value_parser!(PathBuf)),
        ])
    }

    fn describe(&self, covers: &[PathBuf], args: &ArgMatches) -> Result<Option<String>> {
        let layout = layout(args)?;
        let mut text = format!(
            "A4 sheet: {} per row, {size}x{size} cm, {} per page ({} rows).",
            layout.cols,
            layout.per_page(),
            layout.rows,
            size = layout.card_cm
        );
        if let Some(note) = partial_page_note(covers.len(), layout.per_page()) {
            text = format!("{text}\n{note}");
        }
        Ok(Some(text))
    }

    fn emit(&self, covers: &[PathBuf], args: &ArgMatches, log: &dyn Fn(&str)) -> Result<Artifact> {
        let layout = layout(args)?;
        let out = args.get_one::<PathBuf>("out").cloned().unwrap_or_else(free_sheet);
        // Absolute, because the history is read from other folders too.
        let out = std::path::absolute(out)?;
        let (marks, trim) = (!args.get_flag("no-marks"), !args.get_flag("no-trim"));
        let pages = render::write_sheets(covers, layout, marks, trim, &out, log)?;
        log(&format!("\nWrote {}  ({pages} page(s), {} card(s)).", out.display(), covers.len()));
        if let Some(note) = partial_page_note(covers.len(), layout.per_page()) {
            log(&note);
        }
        let out = out.to_string_lossy().into_owned();
        Ok(Artifact { run: Map::from_iter([("out".into(), out.clone().into())]), open: out, placed: None })
    }
}
