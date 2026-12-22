//! A simulated ESPuino on localhost, for trying things without the hardware.
//!
//! It speaks the part of the device API Funkuino uses: `/info`, the card table,
//! `/explorer`, `/exploreraudio` and the websocket. A Studio device may carry a
//! port (`127.0.0.1:8181`), so several can run side by side. With a state file
//! its cards and files survive a restart, which plays "offline, then back".
//!
//! `POST /_fake/card?id=<12 digits>` places a card: it is announced as the
//! reader would, and "plays" if it is assigned.

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use unicode_normalization::UnicodeNormalization;

type Params = Query<BTreeMap<String, String>>;
type Shared = State<Arc<FakeBox>>;

#[derive(Default)]
pub struct Contents {
    pub cards: BTreeMap<String, Value>,
    /// Path -> size.
    pub files: BTreeMap<String, u64>,
    /// What was asked of the box, in order ("upload /a.mp3").
    pub log: Vec<String>,
    /// Uploads whose path contains this fail with HTTP 500.
    pub refuse: Option<String>,
    /// How many times reading the card table still fails.
    pub refuse_cards: u32,
}

pub struct FakeBox {
    pub name: String,
    pub mac: String,
    contents: Mutex<Contents>,
    state_file: Option<PathBuf>,
    frames: broadcast::Sender<Value>,
    verbose: bool,
}

/// A stable MAC address per name (FNV-1a).
fn mac_for(name: &str) -> String {
    let hash =
        name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    hash.to_be_bytes()[..6].iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

impl FakeBox {
    pub fn new(name: &str, state_file: Option<PathBuf>, verbose: bool) -> Arc<Self> {
        let saved: Value = state_file
            .as_ref()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let entries = |key: &str| saved[key].as_object().cloned().unwrap_or_default();
        let contents = Contents {
            cards: entries("cards").into_iter().collect(),
            files: entries("files").into_iter().map(|(k, v)| (k, v.as_u64().unwrap_or(0))).collect(),
            ..Contents::default()
        };
        Arc::new(FakeBox {
            name: name.into(),
            mac: mac_for(name),
            contents: Mutex::new(contents),
            state_file,
            frames: broadcast::channel(32).0,
            verbose,
        })
    }

    pub fn contents(&self) -> MutexGuard<'_, Contents> {
        self.contents.lock().unwrap()
    }

    /// Change something, note it, and save.
    fn change(&self, note: String, change: impl FnOnce(&mut Contents)) {
        let mut contents = self.contents();
        change(&mut contents);
        if self.verbose {
            println!("[{}] {note}", self.name);
        }
        contents.log.push(note);
        if let Some(path) = &self.state_file {
            let state = json!({"cards": contents.cards, "files": contents.files});
            fs::write(path, format!("{state:#}")).unwrap();
        }
    }

    /// Put a card on the reader; true if the box knows it.
    pub fn place_card(&self, tag: &str) -> bool {
        self.change(format!("placed {tag}"), |_| ());
        let _ = self.frames.send(json!({"rfidId": tag}));
        let card = self.contents().cards.get(tag).cloned();
        if let Some(path) = card.as_ref().and_then(|card| card["fileOrUrl"].as_str()) {
            let mode = card.as_ref().unwrap()["playMode"].clone();
            let playing = json!({"playMode": mode, "numberOfTracks": 1, "name": path, "pausePlay": false});
            let _ = self.frames.send(json!({"trackinfo": playing}));
        }
        card.is_some()
    }

    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        axum::serve(listener, self.router()).await.unwrap();
    }

    /// Run on a free port in a thread of its own, for as long as the process
    /// lives.
    pub fn spawn(name: &str) -> (Arc<Self>, SocketAddr) {
        let fake = FakeBox::new(name, None, false);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let served = fake.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async { served.serve(TcpListener::from_std(listener).unwrap()).await });
        });
        (fake, address)
    }

    fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/info", get(info))
            .route("/rfid", get(cards).post(set_card).delete(delete_card))
            .route("/explorer", get(list).post(upload).delete(delete))
            .route("/exploreraudio", post(play))
            .route("/ws", get(socket))
            .route("/_fake/card", post(place))
            .layer(DefaultBodyLimit::disable())
            .with_state(self)
    }
}

async fn info(State(fake): Shared) -> Json<Value> {
    Json(json!({
        "software": {"version": "Software-revision: 20261120-DEV (fake)", "branch": "dev"},
        "hardware": {"model": "Simulator"},
        "memory": {"freeHeap": 123456},
        "wifi": {"ip": "127.0.0.1", "macAddress": fake.mac, "rssi": -52},
        "battery": {"chargeLevel": 87, "currVoltage": 3.31},
        "hostname": fake.name,
    }))
}

async fn cards(State(fake): Shared) -> Response {
    let mut contents = fake.contents();
    if contents.refuse_cards > 0 {
        contents.refuse_cards -= 1;
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let with_id = |(tag, card): (&String, &Value)| {
        let mut entry = Map::from_iter([("id".to_string(), json!(tag))]);
        entry.extend(card.as_object().cloned().unwrap_or_default());
        Value::Object(entry)
    };
    Json(contents.cards.iter().map(with_id).collect::<Value>()).into_response()
}

async fn set_card(State(fake): Shared, Json(body): Json<Value>) -> Response {
    let Some(tag) = body["id"].as_str().filter(|tag| !tag.is_empty()) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Missing tag id").into_response();
    };
    let card = if body["modId"].is_null() {
        let path: String = body["fileOrUrl"].as_str().unwrap_or("0").nfc().collect();
        json!({"fileOrUrl": path, "playMode": body["playMode"], "lastPlayPos": 0, "trackLastPlayed": 0})
    } else {
        json!({"modId": body["modId"]})
    };
    fake.change(format!("card {tag} -> {}", card["fileOrUrl"].as_str().unwrap_or("mod")), |contents| {
        contents.cards.insert(tag.into(), card.clone());
    });
    Json(card).into_response()
}

async fn delete_card(State(fake): Shared, Query(params): Params) -> &'static str {
    let tag = param(&params, "id");
    fake.change(format!("card {tag} removed"), |contents| {
        contents.cards.remove(tag);
    });
    "OK"
}

fn param<'a>(params: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    params.get(key).map_or("", String::as_str)
}

async fn list(State(fake): Shared, Query(params): Params) -> Response {
    let dir = param(&params, "path").trim_matches('/');
    let prefix = if dir.is_empty() { "/".to_string() } else { format!("/{dir}/") };
    let mut names: BTreeMap<String, bool> = BTreeMap::new();
    for rest in fake.contents().files.keys().filter_map(|path| path.strip_prefix(&prefix)) {
        let (name, below) = rest.split_once('/').map_or((rest, false), |(name, _)| (name, true));
        *names.entry(name.into()).or_default() |= below;
    }
    if names.is_empty() && !dir.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut listing = vec![json!({"name": "/", "root": "sd"})];
    listing.extend(names.iter().map(|(name, dir)| match dir {
        true => json!({"name": name, "dir": true}),
        false => json!({"name": name}),
    }));
    Json(listing).into_response()
}

async fn upload(State(fake): Shared, Query(params): Params, headers: HeaderMap, body: Bytes) -> Response {
    let path: String = param(&params, "path").nfc().collect();
    if fake.contents().refuse.as_ref().is_some_and(|part| path.contains(part)) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    // Like the real one: without this type it says OK and drops the body.
    if headers.get("content-type").is_some_and(|t| t == "application/octet-stream") {
        fake.change(format!("upload {path}"), |contents| {
            contents.files.insert(path, body.len() as u64);
        });
    }
    "OK".into_response()
}

async fn delete(State(fake): Shared, Query(params): Params) -> &'static str {
    let path = param(&params, "path");
    fake.change(format!("delete {path}"), |contents| {
        contents.files.retain(|file, _| file != path && !file.starts_with(&format!("{path}/")));
    });
    "OK"
}

async fn play(State(fake): Shared, Query(params): Params) -> &'static str {
    fake.change(format!("play {} mode {}", param(&params, "path"), param(&params, "playmode")), |_| ());
    "OK"
}

async fn place(State(fake): Shared, Query(params): Params) -> Json<Value> {
    Json(json!({"ok": true, "known": fake.place_card(param(&params, "id"))}))
}

async fn socket(State(fake): Shared, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|socket| talk(fake, socket))
}

async fn talk(fake: Arc<FakeBox>, mut socket: WebSocket) {
    let mut frames = fake.frames.subscribe();
    loop {
        let answer = tokio::select! {
            Ok(frame) = frames.recv() => Some(frame),
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => {
                    let request: Value = serde_json::from_str(&text).unwrap_or_default();
                    if request.get("ping").is_some() {
                        Some(json!({"pong": "pong"}))
                    } else if request.get("trackinfo").is_some() {
                        Some(json!({"trackinfo": {"playMode": 0, "numberOfTracks": 0}}))
                    } else {
                        fake.change(format!("command {}", request["controls"]["action"]), |_| ());
                        None
                    }
                }
                Some(Ok(_)) => None,
                Some(Err(_)) | None => return,
            },
        };
        if let Some(answer) = answer {
            if socket.send(Message::Text(answer.to_string().into())).await.is_err() {
                return;
            }
        }
    }
}
