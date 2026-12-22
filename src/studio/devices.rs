//! The connections to the boxes.
//!
//! Studio keeps one to every configured box, not only to the one the switcher
//! shows: card assignments go out to a box as soon as it is reachable, and the
//! switcher can say which are online. Each connection is
//!
//! * a passive websocket, which hears cards being placed and what is playing,
//!   and whose silence is how a box counts as offline, and
//! * an HTTP client behind a lock, because a box takes one storage operation at
//!   a time.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, ensure, Result};
use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::task::{spawn_blocking, AbortHandle};
use tokio::time::{interval, sleep, timeout};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use super::Studio;
use crate::device::{
    self, card_tag, control_frame, describe_io_error, is_unreachable, Client, Config, Device, CMD_STOP,
};
use crate::files::relative_remote;
use crate::rfid_cards::{Card, CardRegistry, Table};
use crate::state_file::unix_time;

const PING_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The stock web page pings this often too.
const KEEPALIVE: Duration = Duration::from_secs(3);
/// When to read a box's cards again after that failed.
const RECONCILE_RETRIES: [Duration; 4] =
    [Duration::from_secs(2), Duration::from_secs(10), Duration::from_secs(60), Duration::from_secs(300)];
/// Without a frame for this long the box counts as gone.
const SILENCE: Duration = Duration::from_secs(12);
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// What a box plays, as the page wants it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Player {
    pub playing: bool,
    pub unit_id: Option<String>,
    pub name: String,
    pub pause_play: bool,
}

#[derive(Default)]
pub struct DeviceState {
    /// From /info; the box's identity once known.
    pub mac: String,
    pub info: Option<Value>,
    pub reachable: bool,
    /// Was it ever tried?
    pub attempted: bool,
    /// Why the last attempt failed.
    pub error: Option<String>,
    /// To send on the websocket; None while it is down.
    frames: Option<mpsc::UnboundedSender<String>>,
    /// When its card table was last reconciled (unix time).
    pub cards_checked: Option<f64>,
    /// Counts the websocket connections, so work begun for one that has ended
    /// can tell.
    connection: u64,
    pub player: Player,
    last_unit: Option<String>,
}

impl DeviceState {
    pub fn is_listening(&self) -> bool {
        self.frames.is_some()
    }
}

pub struct DeviceConn {
    pub device: Device,
    pub cfg: Config,
    state: Mutex<DeviceState>,
    /// Built on first use, since resolving the name can take seconds.
    client: Arc<tokio::sync::Mutex<Option<Client>>>,
    listener: Mutex<Option<AbortHandle>>,
    /// Replaced by another connection, after its settings changed.
    retired: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DeviceConn {
    pub fn new(device: Device, base: &Config) -> Arc<Self> {
        Arc::new(DeviceConn {
            cfg: Config { host: device.host.clone(), ..base.clone() },
            device,
            state: Mutex::default(),
            client: Arc::default(),
            listener: Mutex::default(),
            retired: AtomicBool::new(false),
        })
    }

    pub fn label(&self) -> &str {
        self.device.label()
    }

    pub fn state(&self) -> MutexGuard<'_, DeviceState> {
        lock(&self.state)
    }

    /// Its key in the sync manifests and the card table.
    pub fn key(&self) -> String {
        let state = self.state();
        if state.mac.is_empty() {
            self.cfg.host.clone()
        } else {
            state.mac.clone()
        }
    }

    /// Which box, and which folder on it: what an answer about its files is
    /// tied to.
    pub fn place(&self) -> String {
        format!("{} {}", self.key(), self.cfg.remote_root)
    }

    /// Do something with the box, once nothing else does. The lock goes along
    /// into the thread, so an abandoned request cannot let a second operation
    /// start beside its own.
    pub async fn with<T: Send + 'static>(
        &self,
        action: impl FnOnce(&Client) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let mut slot = self.client.clone().lock_owned().await;
        ensure!(!self.is_retired(), "Die Geräteeinstellungen wurden inzwischen geändert.");
        let cfg = self.cfg.clone();
        spawn_blocking(move || {
            let result = action(slot.get_or_insert_with(|| Client::new(&cfg)));
            if result.as_ref().is_err_and(is_unreachable) {
                *slot = None; // look its address up again: it may have a new one
            }
            result
        })
        .await?
    }

    /// Read /info and remember it.
    pub async fn refresh_info(&self) -> Result<Value> {
        self.with(|client| client.info()).await.inspect(|info| self.learn_info(info))
    }

    pub fn learn_info(&self, info: &Value) {
        let mut state = self.state();
        if let Some(mac) = info["wifi"]["macAddress"].as_str().filter(|mac| !mac.is_empty()) {
            state.mac = mac.into();
        }
        state.info = Some(info.clone());
    }

    pub fn note_online(&self) {
        let mut state = self.state();
        state.reachable = true;
        state.attempted = true;
    }

    pub fn send(&self, frame: &Value) -> bool {
        self.state().frames.as_ref().is_some_and(|frames| frames.send(frame.to_string()).is_ok())
    }

    pub async fn stop_playing(&self) -> Result<()> {
        let frame = control_frame(CMD_STOP);
        if self.send(&frame) {
            return Ok(());
        }
        let mut socket = connect(&self.cfg.host).await.map_err(|reason| anyhow!(reason))?;
        socket.send(Message::text(frame.to_string())).await?;
        // The box handles it only while the connection stands.
        sleep(Duration::from_millis(500)).await;
        Ok(socket.close(None).await?)
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Stop listening, wait for a running operation to finish, and let none
    /// begin after it.
    pub async fn disconnect(&self) {
        self.stop_listening();
        self.retired.store(true, Ordering::SeqCst);
        self.client.lock().await.take();
    }

    pub fn stop_listening(&self) {
        if let Some(listener) = lock(&self.listener).take() {
            listener.abort();
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Open the box's websocket, or say why not.
async fn connect(host: &str) -> Result<Socket, String> {
    let host = host.to_string();
    let address =
        spawn_blocking(move || device::resolve_address(&host)).await.map_err(|err| err.to_string())?;
    match timeout(CONNECT_TIMEOUT, connect_async(format!("ws://{address}/ws"))).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(WsError::Io(err))) => Err(describe_io_error(&err)),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err("keine Antwort (Zeitüberschreitung)".into()),
    }
}

impl Studio {
    /// Connect to every box, in the background.
    pub fn start_devices(self: &Arc<Self>) {
        for dev in self.devices().list {
            let (studio, listened) = (self.clone(), dev.clone());
            let task = tokio::spawn(async move { studio.listen(listened).await });
            *lock(&dev.listener) = Some(task.abort_handle());
        }
    }

    pub async fn ping_device(&self, dev: &DeviceConn) -> Option<Value> {
        match dev.with(|client| client.info_within(PING_TIMEOUT)).await {
            Ok(info) => {
                dev.learn_info(&info);
                dev.note_online();
                self.note_success(dev);
                Some(info)
            }
            Err(err) => {
                {
                    let mut state = dev.state();
                    state.reachable = false;
                    state.attempted = true;
                }
                self.note_failure(dev, format!("{err:#}"));
                None
            }
        }
    }

    /// Keep why a box is offline, and say so once per new reason: the listener
    /// retries for ever, and a line each time would bury everything else.
    fn note_failure(&self, dev: &DeviceConn, reason: String) {
        if dev.state().error.as_ref() == Some(&reason) {
            return;
        }
        err!("{} ({}) nicht erreichbar: {reason}", dev.label(), dev.cfg.host);
        dev.state().error = Some(reason);
        self.hub.state_changed();
    }

    fn note_success(&self, dev: &DeviceConn) {
        if dev.state().error.take().is_some() {
            err!("{} ({}) wieder erreichbar", dev.label(), dev.cfg.host);
        }
    }

    /// Reachability as the websocket sees it, reported only when it changes.
    fn set_reachable(&self, dev: &DeviceConn, reachable: bool) {
        {
            let mut state = dev.state();
            if state.attempted && state.reachable == reachable {
                return;
            }
            state.reachable = reachable;
            state.attempted = true;
        }
        self.hub.state_changed();
    }

    async fn listen(self: Arc<Self>, dev: Arc<DeviceConn>) {
        let mut retry = RETRY_MIN;
        loop {
            match connect(&dev.cfg.host).await {
                Ok(socket) => {
                    retry = RETRY_MIN;
                    self.note_success(&dev);
                    let reason = self.converse(&dev, socket).await;
                    if let Some(reason) = reason {
                        self.note_failure(&dev, reason);
                    }
                }
                Err(reason) => self.note_failure(&dev, reason),
            }
            dev.state().frames = None;
            self.reset_player(&dev);
            self.set_reachable(&dev, false);
            sleep(retry).await;
            retry = (retry * 2).min(RETRY_MAX);
        }
    }

    /// Listen until the connection ends; the reason, if it broke.
    async fn converse(self: &Arc<Self>, dev: &Arc<DeviceConn>, socket: Socket) -> Option<String> {
        let (frames, mut outgoing) = mpsc::unbounded_channel();
        let connection = {
            let mut state = dev.state();
            state.frames = Some(frames);
            state.connection += 1;
            state.connection
        };
        self.set_reachable(dev, true);
        let (studio, connected) = (self.clone(), dev.clone());
        tokio::spawn(async move {
            let _ = connected.refresh_info().await;
            // Without its card table a box gets no assignments at all, so one
            // failed read must not have to wait for the next connect.
            for pause in RECONCILE_RETRIES.into_iter().map(Some).chain([None]) {
                let Err(err) = studio.reconcile_cards(&connected).await else { return };
                let Some(pause) = pause else {
                    return err!("WARNUNG: Karten von {} nicht gelesen: {err:#}", connected.label());
                };
                sleep(pause).await;
                let state = connected.state();
                if state.connection != connection || !state.is_listening() || connected.is_retired() {
                    return;
                }
            }
        });

        let (mut sink, mut stream) = socket.split();
        dev.send(&json!({"trackinfo": {}})); // what is playing right now?
        let mut keepalive = interval(KEEPALIVE);
        let mut deadline = Box::pin(sleep(SILENCE));
        loop {
            let sent = tokio::select! {
                message = stream.next() => {
                    deadline.set(sleep(SILENCE));
                    match message {
                        Some(Ok(Message::Text(text))) => self.handle_frame(dev, &text),
                        Some(Ok(Message::Close(_)) | Err(WsError::Protocol(_))) | None => return None,
                        Some(Ok(_)) => {}
                        Some(Err(WsError::Io(err))) => return Some(describe_io_error(&err)),
                        Some(Err(err)) => return Some(err.to_string()),
                    }
                    Ok(())
                }
                () = &mut deadline => return Some("keine Antwort (Zeitüberschreitung)".into()),
                _ = keepalive.tick() => sink.send(Message::text(r#"{"ping":{"ping":"ping"}}"#)).await,
                Some(frame) = outgoing.recv() => sink.send(Message::text(frame)).await,
            };
            if let Err(err) = sent {
                return Some(err.to_string());
            }
        }
    }

    fn handle_frame(&self, dev: &DeviceConn, text: &str) {
        let frame: Value = serde_json::from_str(text).unwrap_or_default();
        if let Some(tag) = frame.get("rfidId").and_then(card_tag) {
            self.card_placed(dev, tag);
        } else if let Some(track) = frame.get("trackinfo") {
            self.track_changed(dev, track);
        }
    }

    /// Assignments are shared, so the page offers the same whichever box it was;
    /// it names the box when there are several.
    fn card_placed(&self, dev: &DeviceConn, tag: String) {
        let assignment = self.assignment(&tag);
        let several = self.devices().list.len() > 1;
        self.hub.emit(json!({
            "t": "rfid.card",
            "id": tag,
            "known": assignment.is_some(),
            "device": several.then(|| dev.label()),
            "assignment": assignment.map(|a| json!({
                "fileOrUrl": a["fileOrUrl"], "playMode": a["playMode"], "unitId": a["unitId"],
            })),
        }));
    }

    fn track_changed(&self, dev: &DeviceConn, track: &Value) {
        const NO_PLAYLIST: i64 = 0;
        let mode = track["playMode"].as_i64().unwrap_or(NO_PLAYLIST);
        if mode == NO_PLAYLIST || track["numberOfTracks"].as_i64().unwrap_or(0) == 0 {
            return self.reset_player(dev);
        }
        let name = track["name"].as_str().unwrap_or_default();
        let paused = track["pausePlay"].as_bool().unwrap_or(false);
        let found = self.playing_unit(dev, name);
        // The name flips between the path and the ID3 title, which says
        // nothing about the unit; then it is still the last one.
        let unit_id = {
            let mut state = dev.state();
            if found.is_some() {
                state.last_unit = found;
            }
            state.last_unit.clone()
        };
        self.set_player(dev, Player { playing: !paused, unit_id, name: name.into(), pause_play: paused });
    }

    /// The unit behind a track's name, if that is a path: the file itself, or
    /// the innermost folder unit around it.
    fn playing_unit(&self, dev: &DeviceConn, name: &str) -> Option<String> {
        static POSITION: OnceLock<Regex> = OnceLock::new();
        let position = POSITION.get_or_init(|| Regex::new(r"^\(\d+/\d+\):\s*").unwrap()); // "(1/12): "
        let name = position.replace(name, "");
        let path = relative_remote(name.trim(), &dev.cfg.remote_root).filter(|_| name.contains('/'))?;
        let units = self.units();
        let holds = |id: &str| path == id || path.strip_prefix(id).is_some_and(|rest| rest.starts_with('/'));
        units.iter().map(|unit| &unit.id).filter(|id| holds(id)).max_by_key(|id| id.len()).cloned()
    }

    fn reset_player(&self, dev: &DeviceConn) {
        dev.state().last_unit = None;
        self.set_player(dev, Player::default());
    }

    /// Kept for every box, shown for the active one.
    fn set_player(&self, dev: &DeviceConn, player: Player) {
        if std::mem::replace(&mut dev.state().player, player.clone()) != player
            && self.active_device().device.id == dev.device.id
        {
            self.emit_player(&player);
        }
    }

    pub fn emit_player(&self, player: &Player) {
        let mut message = json!(player);
        message["t"] = "player".into();
        self.hub.emit(message);
    }

    // --- the shared card table ---

    /// Bring a box's card table in line with the shared one (see `rfid_cards`).
    /// Runs at every connect, so a box that was off catches up. Fails if the
    /// box's table could not be read.
    async fn reconcile_cards(self: &Arc<Self>, dev: &Arc<DeviceConn>) -> Result<()> {
        let (learned, changed) = {
            let _turn = self.card_turn.lock().await;
            if dev.state().mac.is_empty() {
                dev.refresh_info().await?;
            }
            let raw = dev.with(|client| client.cards()).await?;
            ensure!(!dev.is_retired(), "Die Geräteeinstellungen wurden inzwischen geändert.");
            let root = &dev.cfg.remote_root;
            let table: Table = raw
                .iter()
                .filter_map(|entry| Some((card_tag(&entry["id"])?, Card::from_device(entry, root)?)))
                .collect();
            let before = self.registry().clone();
            let plan = self.registry().plan(&dev.key(), table, &dev.cfg.host);
            let (mut pushed, mut removed) = (0, 0);
            for (tag, card) in &plan.push {
                pushed += usize::from(self.send_card_to(dev, tag, Some(card)).await);
            }
            for tag in &plan.delete {
                removed += usize::from(self.send_card_to(dev, tag, None).await);
            }
            let failed = plan.push.len() + plan.delete.len() - pushed - removed;
            // At every reconnect, and mostly there is nothing new to write down.
            let after = self.registry().clone();
            let changed = !after.same_as(&before);
            if changed {
                if let Err(err) = self.store_registry(after).await {
                    err!("WARNUNG: Kartenzuordnung nicht gespeichert: {err:#}");
                }
            }
            // The first time in a run, its MAC may just have become known, and
            // with it which upload manifest is its own.
            let first = dev.state().cards_checked.replace(unix_time()).is_none();
            if pushed + removed + failed + plan.learned.len() > 0 {
                out!(
                    "Karten {}: {} übernommen, {pushed} übertragen, {removed} entfernt, {failed} fehlgeschlagen",
                    dev.label(),
                    plan.learned.len()
                );
            }
            (!plan.learned.is_empty(), changed || first)
        };
        if changed {
            self.rescan().await;
        }
        self.hub.state_changed();
        if learned {
            // Taught at this box: hand it to the others that are online.
            for other in self.devices().list {
                if other.device.id != dev.device.id && other.state().is_listening() {
                    self.clone().start_reconcile(other);
                }
            }
        }
        Ok(())
    }

    /// Not inlined above: a function that awaits itself has no finite type.
    fn start_reconcile(self: Arc<Self>, dev: Arc<DeviceConn>) {
        tokio::spawn(async move {
            if let Err(err) = self.reconcile_cards(&dev).await {
                err!("WARNUNG: Karten von {} nicht gelesen: {err:#}", dev.label());
            }
        });
    }

    /// Store (or, with None, remove) one card on one box, and note it. False if
    /// that failed: it then stays open until the next connect.
    async fn send_card_to(&self, dev: &DeviceConn, tag: &str, card: Option<&Card>) -> bool {
        let id = tag.to_string();
        let entry = card.map(|card| {
            let mut entry = card.to_device(&dev.cfg.remote_root);
            entry["id"] = json!(tag);
            entry
        });
        let sent = dev
            .with(move |client| match entry {
                Some(entry) => client.set_card(&entry),
                None => client.delete_card(&id),
            })
            .await;
        if sent.is_ok() {
            self.registry().confirm(&dev.key(), tag, card);
        }
        sent.is_ok()
    }

    /// Change the shared table for one card and tell the boxes. Returns the
    /// labels of those that do not have it yet. If the change cannot be saved
    /// it is not made at all.
    pub async fn change_card(
        &self,
        tag: &str,
        change: impl FnOnce(&mut CardRegistry),
    ) -> Result<Vec<String>> {
        let _turn = self.card_turn.lock().await;
        let mut registry = self.registry().clone();
        change(&mut registry);
        self.store_registry(registry).await?;
        Ok(self.distribute_card(tag).await)
    }

    /// Send a card's current state to every box that is online; the labels of
    /// those that still lack it. Only while holding `card_turn`.
    async fn distribute_card(&self, tag: &str) -> Vec<String> {
        let card = self.registry().cards.get(tag).cloned();
        let devices = self.devices().list;
        for dev in &devices {
            let current = {
                let state = dev.state();
                // Only of a box read in this run do we know what it has.
                state.is_listening() && state.cards_checked.is_some()
            };
            if current && self.registry().seen_card(&dev.key(), tag) != card.as_ref() {
                self.send_card_to(dev, tag, card.as_ref()).await;
            }
        }
        let registry = self.registry().clone();
        if let Err(err) = self.store_registry(registry).await {
            err!("WARNUNG: Kartenzuordnung nicht gespeichert: {err:#}");
        }
        let lacks = |dev: &&Arc<DeviceConn>| self.pending_cards(dev).contains(tag);
        devices.iter().filter(lacks).map(|dev| dev.label().to_string()).collect()
    }

    /// The cards a box does not have yet.
    pub fn pending_cards(&self, dev: &DeviceConn) -> BTreeSet<String> {
        let mac = dev.state().mac.clone();
        let registry = self.registry();
        let key = registry.key_for(&mac, &dev.cfg.host);
        registry.pending(key.as_deref())
    }
}
