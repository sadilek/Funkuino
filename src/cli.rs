//! `funkuino <command> [args…]`: finds the command and runs it.
//!
//! Besides the built-in commands, anything executable in
//! `<data folder>/extensions/` is one: `extensions/topic.py` is
//! `funkuino topic`. That is the place for private or machine-local tools.
//!
//! One spelling for everything is what the Studio agent's permission rules rely
//! on: they match the text of a command line, and keeping the *subcommand* in
//! it stops an "always allow" for one command from covering them all.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

use crate::files::{self, file_name, file_stem, has_extension};
use crate::paths::{self, is_executable, which, ENV_CONFIG_DIR, ENV_DATA_DIR};

type Main = fn(&[String]) -> i32;

const COMMANDS: &[(&str, Main, &str)] = &[
    ("cards", crate::cards::main, "print the covers of new titles as RFID cards"),
    ("covers", crate::covers::main, "extract embedded title images into card-covers/"),
    ("download", crate::download::main, "fetch audio into files/"),
    ("prepare", crate::prepare::main, "merge a folder of tracks into one Hörspiel"),
    ("studio", crate::studio::main, "the web interface"),
    ("sync", crate::sync::main, "mirror files/ onto the ESPuino"),
];

/// The arguments as clap wants them, the program's name first.
pub fn argv(command: &str, args: &[String]) -> Vec<String> {
    std::iter::once(format!("funkuino {command}")).chain(args.iter().cloned()).collect()
}

/// Turn a command's result into its exit status.
pub fn report(result: Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(err) => {
            err!("ERROR: {err:#}");
            1
        }
    }
}

pub fn main() -> i32 {
    let args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    let mut args = args.as_slice();

    // Applied as environment before anything asks where the folders are, and so
    // that child processes agree.
    while let [flag, value, rest @ ..] = args {
        match flag.as_str() {
            "--config-dir" => std::env::set_var(ENV_CONFIG_DIR, value),
            "--data-dir" => std::env::set_var(ENV_DATA_DIR, value),
            _ => break,
        }
        args = rest;
    }

    let Some((name, args)) = args.split_first() else {
        usage();
        return 2;
    };
    match name.as_str() {
        "-h" | "--help" | "help" => {
            usage();
            return 0;
        }
        "-V" | "--version" => {
            out!("funkuino {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        _ => {}
    }
    if let Some((_, run, _)) = COMMANDS.iter().find(|(command, ..)| command == name) {
        return run(args);
    }
    if let Some((_, script)) = extensions().into_iter().find(|(extension, _)| extension == name) {
        return run_extension(&script, args);
    }
    err!("funkuino: unknown command '{name}'");
    if name == "python" {
        err!("(Funkuino no longer contains Python; use your own python3.)");
    }
    usage();
    2
}

fn usage() {
    err!("Usage: funkuino [--config-dir DIR] [--data-dir DIR] <command> [args…]");
    err!("\nGlobal options:");
    err!("  --config-dir DIR    where the installation's config.json lives");
    err!("  --data-dir DIR      the media library, covers, manifests");
    err!("\nCommands:");
    for (name, _, about) in COMMANDS {
        err!("  {name:<9} {about}");
    }
    let extensions = extensions();
    if !extensions.is_empty() {
        err!("\nExtensions ({}):", paths::extensions_dir().display());
        for (name, _) in extensions {
            err!("  {name}");
        }
    }
}

/// What the extensions folder adds: Python scripts, and anything executable.
fn extensions() -> Vec<(String, PathBuf)> {
    files::entries(&paths::extensions_dir())
        .unwrap_or_default()
        .into_iter()
        .filter(|(path, is_dir)| !is_dir && !file_name(path).starts_with(['.', '_']))
        .filter(|(path, _)| has_extension(path, "py") || is_program(path))
        .map(|(path, _)| (file_stem(&path), path))
        .collect()
}

/// Windows has no executable bit; there the extension decides.
fn is_program(path: &Path) -> bool {
    if cfg!(windows) {
        ["exe", "bat", "cmd"].iter().any(|e| has_extension(path, e))
    } else {
        is_executable(path) && !has_extension(path, "json")
    }
}

/// The command that starts an extension, with `funkuino` on its PATH and both
/// folders in its environment.
pub fn extension_command(script: &Path) -> Command {
    let mut command = if has_extension(script, "py") {
        let python = ["python3", "python"].into_iter().find_map(which).unwrap_or_else(|| "python3".into());
        let mut command = Command::new(python);
        command.arg(script);
        command
    } else {
        Command::new(script)
    };
    command.env(ENV_CONFIG_DIR, paths::config_dir()).env(ENV_DATA_DIR, paths::data_root());
    command.env("PATH", path_with_funkuino());
    command
}

/// PATH with this installation's `funkuino` first.
pub fn path_with_funkuino() -> OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    // In a checkout the built binary's folder holds `funkuino` too.
    let own = paths::own_binary().parent().map(Path::to_path_buf);
    std::env::join_paths(own.into_iter().chain(std::env::split_paths(&path))).unwrap_or(path)
}

fn run_extension(script: &Path, args: &[String]) -> i32 {
    let mut command = extension_command(script);
    command.args(args);
    #[cfg(unix)]
    let err = {
        use std::os::unix::process::CommandExt;
        command.exec() // only returns if it failed
    };
    #[cfg(not(unix))]
    let err = match command.status() {
        Ok(status) => return status.code().unwrap_or(1),
        Err(err) => err,
    };
    err!("ERROR: cannot run {}: {err}", script.display());
    1
}
