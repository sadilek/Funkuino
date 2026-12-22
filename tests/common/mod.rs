//! A throwaway installation: a small library, a config folder and simulated
//! boxes. Nothing here can reach a real one.
#![allow(dead_code)] // every test file uses its own part of this

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use funkuino_dev::{fake::FakeBox, seed::seed_library};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::{self, stream::MaybeTlsStream, Message, WebSocket};

pub const SONG: &str = "Lieder/Rolf Zuckowski - Wie schön dass du geboren bist.mp3";
pub const ALBUM: &str = "Rolf Zuckowski - Meine Lieder";
pub const CARD: &str = "123456789012";

const PATIENCE: Duration = Duration::from_secs(15);

pub fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < PATIENCE, "gave up waiting: {what}");
        sleep(Duration::from_millis(20));
    }
}

pub struct Lab {
    dir: TempDir,
    pub boxes: Vec<Arc<FakeBox>>,
}

pub struct Output {
    pub ok: bool,
    pub text: String,
}

impl Lab {
    /// With one box per name; the first is the active one.
    pub fn new(names: &[&str]) -> Self {
        let lab = Lab { dir: TempDir::new().unwrap(), boxes: Vec::new() };
        seed_library(&lab.data());
        fs::create_dir(lab.config()).unwrap();
        let (boxes, devices): (Vec<_>, Vec<_>) = names
            .iter()
            .map(|name| {
                let (fake, address) = FakeBox::spawn(name);
                (fake, json!({"id": name, "name": name, "host": address.to_string()}))
            })
            .unzip();
        fs::write(lab.config().join("config.json"), json!({"devices": devices}).to_string()).unwrap();
        Lab { boxes, ..lab }
    }

    pub fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    pub fn config(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_funkuino"));
        command.args(args).env("FUNKUINO_DATA_DIR", self.data()).env("FUNKUINO_CONFIG_DIR", self.config());
        for name in ["HOST", "LOCAL_DIR", "REMOTE_ROOT", "HTTP_USER", "HTTP_PASSWORD"] {
            command.env_remove(format!("ESPUINO_{name}"));
        }
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        let output = self.command(args).stdin(Stdio::null()).output().unwrap();
        let text =
            [output.stdout, output.stderr].map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).concat();
        Output { ok: output.status.success(), text }
    }

    pub fn json(&self, path: &str) -> Value {
        serde_json::from_slice(&fs::read(self.data().join(path)).unwrap()).unwrap()
    }

    /// Studio, up and answering, with a tab open.
    pub fn studio(&self) -> Studio {
        self.studio_with(|_| ())
    }

    pub fn studio_with(&self, adjust: impl FnOnce(&mut Command)) -> Studio {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let mut command = self.command(&["studio", "--no-browser", "--port", &free.port().to_string()]);
        adjust(&mut command);
        let process = command.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let address = free.to_string();
        wait_until("Studio to start", || std::net::TcpStream::connect(&address).is_ok());
        let (tab, _) = tungstenite::connect(format!("ws://{address}/ws")).unwrap();
        if let MaybeTlsStream::Plain(stream) = tab.get_ref() {
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
        }
        Studio { address, process, tab }
    }
}

pub struct Studio {
    pub address: String,
    pub process: Child,
    pub tab: WebSocket<MaybeTlsStream<std::net::TcpStream>>,
}

impl Drop for Studio {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Studio {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn agent() -> ureq::Agent {
        ureq::Agent::config_builder().http_status_as_error(false).build().into()
    }

    pub fn get(&self, path: &str) -> Value {
        Self::agent().get(self.url(path)).call().unwrap().body_mut().read_json().unwrap_or_default()
    }

    pub fn get_text(&self, path: &str) -> (u16, String) {
        let mut response = Self::agent().get(self.url(path)).call().unwrap();
        (response.status().as_u16(), response.body_mut().read_to_string().unwrap())
    }

    /// Status and body.
    pub fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.post_with(path, body, &[])
    }

    pub fn post_with(&self, path: &str, body: Value, headers: &[(&str, &str)]) -> (u16, Value) {
        let mut request = Self::agent().post(self.url(path));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send_json(body).unwrap();
        (response.status().as_u16(), response.body_mut().read_json().unwrap_or_default())
    }

    /// Read events until one matches.
    pub fn event(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.tab.read().unwrap_or_else(|err| panic!("no event '{what}': {err}"));
            if let Message::Text(text) = message {
                let event: Value = serde_json::from_str(&text).unwrap();
                if matches(&event) {
                    return event;
                }
            }
        }
    }

    pub fn unit(&self, id: &str) -> Value {
        let state = self.get("/api/state");
        state["units"].as_array().unwrap().iter().find(|unit| unit["id"] == id).cloned().unwrap()
    }

    #[cfg(unix)]
    pub fn terminate(&self) {
        let status = Command::new("kill").arg(self.process.id().to_string()).status();
        assert!(status.unwrap().success());
    }
}
