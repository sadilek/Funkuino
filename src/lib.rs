//! Funkuino: manage an ESPuino over the network.
//!
//! One program, `funkuino <command>`; the binary is a thin shell around this
//! library so the integration tests can reach the parts.

#[macro_use]
pub mod console;

pub mod agent;
pub mod backends;
pub mod cards;
pub mod cli;
pub mod covers;
pub mod device;
pub mod download;
pub mod ffmpeg;
pub mod files;
pub mod library;
pub mod paths;
pub mod prepare;
pub mod print_state;
pub mod progress;
pub mod render;
pub mod rfid_cards;
pub mod run_lock;
pub mod state_file;
pub mod studio;
pub mod sync;
pub mod sync_state;
pub mod ytdlp;
