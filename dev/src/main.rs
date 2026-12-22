//! `cargo run -p funkuino-dev -- <tool>`

use std::error::Error;
use std::path::PathBuf;

use clap::Parser;
use funkuino_dev::{fake::FakeBox, icon, seed::seed_library, shot};

#[derive(Parser)]
#[command(about = "Tools for working on Funkuino itself")]
enum Tool {
    /// Run a simulated ESPuino on localhost
    FakeEspuino {
        #[arg(long)]
        port: u16,
        /// Host name it reports; its MAC address follows from it
        #[arg(long, default_value = "ESPuino")]
        name: String,
        /// JSON file that keeps its cards and files
        #[arg(long)]
        state: Option<PathBuf>,
    },
    /// Fill a data folder with a small demo library
    Seed { data_dir: PathBuf },
    /// Draw the macOS app's icon (.icns)
    Icon { out: PathBuf },
    /// Screenshot Studio headlessly
    Shot(shot::Args),
}

fn main() -> Result<(), Box<dyn Error>> {
    match Tool::parse() {
        Tool::FakeEspuino { port, name, state } => {
            let fake = FakeBox::new(&name, state, true);
            println!("[{name}] listening on 127.0.0.1:{port} (MAC {})", fake.mac);
            tokio::runtime::Runtime::new()?.block_on(async {
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
                fake.serve(listener).await;
                Ok(())
            })
        }
        Tool::Seed { data_dir } => {
            seed_library(&data_dir);
            Ok(())
        }
        Tool::Icon { out } => icon::write(&out),
        Tool::Shot(args) => shot::run(args),
    }
}
