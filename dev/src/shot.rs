//! Screenshots of Studio without a browser window.
//!
//! It starts its own Studio on a throwaway library (the real one, its manifests
//! and the agent's token are never touched) and one headless Chrome, driven
//! over the DevTools protocol. `chrome --headless --screenshot` would do for
//! the first view only: Studio's tabs need a click, and that form often fails
//! to exit.

use std::env;
use std::error::Error;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::seed::seed_library;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const DEFAULT_CHROME: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

/// Headless screenshots of Funkuino Studio.
#[derive(clap::Args)]
pub struct Args {
    /// Tabs to capture
    #[arg(default_value = "bibliothek", value_parser = ["bibliothek", "agent", "sync", "karten"])]
    views: Vec<String>,
    /// Output directory (default: dev/shots/)
    #[arg(long)]
    out: Option<PathBuf>,
    /// Library to point Studio at (default: a throwaway one)
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Do not seed demo content into the throwaway library
    #[arg(long)]
    empty: bool,
    /// Hide ffmpeg from Studio, to capture the warning banner
    #[arg(long)]
    no_ffmpeg: bool,
    #[arg(long, default_value_t = 1400)]
    width: u32,
    #[arg(long, default_value_t = 900)]
    height: u32,
    /// Device pixel ratio
    #[arg(long, default_value_t = 2.0)]
    scale: f64,
    /// Seconds to wait after a load or click before capturing
    #[arg(long, default_value_t = 1.2)]
    settle: f64,
    /// Leave Studio and Chrome running, and print the address
    #[arg(long)]
    keep: bool,
}

/// Stopped when dropped, unless kept.
struct Process {
    child: Child,
    keep: bool,
}

impl Process {
    fn start(command: &mut Command, keep: bool) -> Result<Self> {
        let child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        Ok(Process { child, keep })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.keep {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn wait_for(url: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if ureq::get(url).call().is_ok() {
            return Ok(());
        }
        sleep(Duration::from_millis(200));
    }
    Err(format!("{url} did not come up").into())
}

struct Devtools {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    last_id: u64,
}

impl Devtools {
    fn connect(port: u16) -> Result<Self> {
        let targets: Value =
            ureq::get(format!("http://127.0.0.1:{port}/json/list")).call()?.body_mut().read_json()?;
        let page = targets.as_array().and_then(|all| all.iter().find(|t| t["type"] == "page"));
        let url = page.and_then(|p| p["webSocketDebuggerUrl"].as_str()).ok_or("Chrome shows no page")?;
        Ok(Devtools { socket: tungstenite::connect(url)?.0, last_id: 0 })
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.last_id += 1;
        let request = json!({"id": self.last_id, "method": method, "params": params});
        self.socket.send(Message::Text(request.to_string().into()))?;
        loop {
            // Events arrive in between; ours carries the id.
            let reply: Value = serde_json::from_str(self.socket.read()?.to_text()?).unwrap_or_default();
            if reply["id"] == self.last_id {
                return if reply["error"].is_null() {
                    Ok(reply["result"].clone())
                } else {
                    Err(format!("{method}: {}", reply["error"]).into())
                };
            }
        }
    }
}

pub fn run(args: Args) -> Result<()> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().ok_or("no checkout")?;
    let chrome = env::var("FUNKUINO_CHROME").unwrap_or_else(|_| DEFAULT_CHROME.into());
    if !Path::new(&chrome).exists() {
        return Err(format!("no Chrome at {chrome}; set FUNKUINO_CHROME to its path").into());
    }
    let out = args.out.unwrap_or_else(|| checkout.join("dev/shots"));
    fs::create_dir_all(&out)?;
    let scratch = env::temp_dir().join("funkuino-shot");
    let data =
        args.data_dir.clone().unwrap_or_else(|| scratch.join(if args.empty { "empty" } else { "library" }));
    fs::create_dir_all(&data)?;
    if args.data_dir.is_none() && !args.empty {
        seed_library(&data);
    }

    let (port, debug_port) = (free_port()?, free_port()?);
    let mut studio = Command::new(checkout.join("bin/funkuino"));
    // Its own config folder keeps the real credentials out, and the made-up
    // host keeps it away from a real box.
    studio.env("FUNKUINO_CONFIG_DIR", scratch.join("config")).env("FUNKUINO_DATA_DIR", &data);
    studio.args(["studio", "--no-browser", "--host", "funkuino-demo.invalid", "--port", &port.to_string()]);
    if args.no_ffmpeg {
        let path = env::var_os("PATH").unwrap_or_default();
        studio.env(
            "PATH",
            env::join_paths(env::split_paths(&path).filter(|dir| !dir.join("ffmpeg").exists()))?,
        );
    }
    let studio = Process::start(&mut studio, args.keep)?;
    let chrome = Process::start(
        Command::new(chrome)
            .args(["--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check"])
            .args(["--hide-scrollbars", &format!("--remote-debugging-port={debug_port}")])
            .arg(format!("--user-data-dir={}", scratch.join("chrome").display()))
            .arg("about:blank"),
        args.keep,
    )?;

    let url = format!("http://127.0.0.1:{port}/");
    wait_for(&url)?;
    wait_for(&format!("http://127.0.0.1:{debug_port}/json/version"))?;
    let mut page = Devtools::connect(debug_port)?;
    let settle = || sleep(Duration::from_secs_f64(args.settle));
    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({"width": args.width, "height": args.height, "deviceScaleFactor": args.scale, "mobile": false}),
    )?;
    page.call("Page.navigate", json!({"url": url}))?;
    settle();
    for view in &args.views {
        let click = format!("document.querySelector('.tab[data-tab=\"{view}\"]').click()");
        page.call("Runtime.evaluate", json!({"expression": click}))?;
        settle();
        let shot = page.call("Page.captureScreenshot", json!({"format": "png"}))?;
        let file = out.join(format!("{view}.png"));
        fs::write(&file, BASE64_STANDARD.decode(shot["data"].as_str().ok_or("no image")?)?)?;
        println!("{}", file.display());
    }
    if args.keep {
        println!("\nStill running: {url}  (library: {})", data.display());
        println!("Stop with: kill {} {}", studio.child.id(), chrome.child.id());
    }
    Ok(())
}
