//! The endpoints. What the page may expect of each is documented by its use in
//! `web/app.js`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{HOST, ORIGIN};
use axum::http::{HeaderMap, Method};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::spawn_blocking;
use tokio::time::interval;

use super::reply::{fail, not_found, Body, Failure, Reply};
use super::settings::{devices_config, validate_devices, PASSWORD_KEY, SETTINGS};
use super::{lock, media, page, Studio};
use crate::agent::{find_cli, CardKind, Session};
use crate::backends;
use crate::cards;
use crate::device::{active_device, is_unreachable, saved_devices};
use crate::ffmpeg;
use crate::files::join_remote;
use crate::paths;
use crate::print_state::PrintState;
use crate::render::Layout;
use crate::rfid_cards::{Card, MOD_ID_MIN};

type App = State<Arc<Studio>>;

pub fn router(studio: Arc<Studio>) -> Router {
    Router::new()
        .route("/", get(page::index))
        .route("/static/{name}", get(page::file))
        .route("/thumb", get(page::thumb))
        .route("/ws", get(socket))
        .route("/api/state", get(state))
        .route("/api/device/ping", post(ping))
        .route("/api/device/select", post(select_device))
        .route("/api/sync", post(sync))
        .route("/api/units/sync", post(sync_unit))
        .route("/api/units/play", post(play_unit))
        .route("/api/player/stop", post(stop_player))
        .route("/api/cards/covers", get(covers))
        .route("/api/cards/print", post(print_new))
        .route("/api/cards/render", post(print_selected))
        .route("/api/cards/undo", post(undo_print))
        .route("/api/cards/notice-open", post(open_notice))
        .route("/api/rfid/assignments", get(assignments))
        .route("/api/rfid/assign", post(assign))
        .route("/api/rfid/unassign", post(unassign))
        .route("/api/prefs", post(save_prefs))
        .route("/api/settings", get(show_settings).post(save_settings))
        .route("/api/agent/token", post(save_token))
        .route("/api/agent/sessions", post(start_session))
        .route("/api/agent/sessions/{id}", delete(delete_session))
        .route("/api/agent/sessions/{id}/events", get(session_events))
        .route("/api/agent/sessions/{id}/message", post(session_message))
        .route("/api/agent/sessions/{id}/answer", post(session_answer))
        .route("/api/agent/sessions/{id}/permission", post(session_permission))
        .route("/api/agent/sessions/{id}/interrupt", post(session_interrupt))
        .layer(middleware::from_fn_with_state(studio.clone(), guard))
        .with_state(studio)
}

/// Every website the user visits can send requests to localhost. The Host header
/// stops DNS rebinding, with which a page could read the answers too. Requests
/// that change something, and the event stream, must also come from our own
/// page: the Origin header stops other sites. A missing Origin is fine (curl).
async fn guard(State(studio): App, request: Request, next: Next) -> Response {
    let reads = [Method::GET, Method::HEAD, Method::OPTIONS].contains(request.method());
    let any_origin = reads && request.uri().path() != "/ws";
    if let Err(refusal) = check_source(request.headers(), studio.port, any_origin) {
        return refusal.into_response();
    }
    if reads {
        return next.run(request).await;
    }
    // On a task of its own: a tab closed half-way must not leave a card stored
    // but not sent, or a print job marked as running for ever.
    match tokio::spawn(next.run(request)).await {
        Ok(response) => response,
        Err(err) => fail(500, err.to_string()).into_response(),
    }
}

fn check_source(headers: &HeaderMap, port: u16, any_origin: bool) -> Result<(), Failure> {
    let header = |name| headers.get(name).map(|value| value.to_str().unwrap_or("?").to_lowercase());
    if header(HOST).is_some_and(|host| !is_local(&host, port)) {
        return Err(fail(403, "Ungültiger Host"));
    }
    // With the port: without one it is another server on this machine, on 80.
    let ours = |origin: &str| {
        origin
            .strip_prefix("http://")
            .is_some_and(|host| host.ends_with(&format!(":{port}")) && is_local(host, port))
    };
    if !any_origin && header(ORIGIN).is_some_and(|origin| !ours(&origin)) {
        return Err(fail(403, "Ungültige Origin"));
    }
    Ok(())
}

fn is_local(host: &str, port: u16) -> bool {
    let name = host.strip_suffix(&format!(":{port}")).unwrap_or(host);
    ["127.0.0.1", "localhost", "[::1]"].contains(&name)
}

// --- events ------------------------------------------------------------------

async fn socket(State(studio): App, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|socket| push_events(studio, socket))
}

async fn push_events(studio: Arc<Studio>, mut socket: WebSocket) {
    let mut events = studio.hub.subscribe();
    let mut stopping = studio.stopping.subscribe();
    let mut heartbeat = interval(Duration::from_secs(30));
    let mut heard = true;
    loop {
        let sent = tokio::select! {
            event = events.recv() => match event {
                Ok(event) => socket.send(Message::Text(event.as_ref().into())).await,
                // It fell behind and lost some; go on with what is left.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            },
            // The page sends nothing; this notices it leaving.
            message = socket.recv() => match message {
                Some(Ok(_)) => { heard = true; continue }
                _ => return,
            },
            _ = heartbeat.tick() => {
                if !std::mem::take(&mut heard) {
                    return; // no pong since the last one
                }
                socket.send(Message::Ping(Default::default())).await
            }
            () = async { let _ = stopping.wait_for(|stop| *stop).await; } => {
                let frame = CloseFrame { code: close_code::AWAY, reason: "Studio stopped".into() };
                let _ = socket.send(Message::Close(Some(frame))).await;
                return;
            }
        };
        if sent.is_err() {
            return;
        }
    }
}

// --- state -------------------------------------------------------------------

#[derive(Deserialize)]
struct StateQuery {
    #[serde(default)]
    refresh: String,
}

async fn state(State(studio): App, Query(query): Query<StateQuery>) -> Reply {
    if !query.refresh.is_empty() || lock(&studio.library).is_none() {
        studio.rescan().await;
    }
    let payload = spawn_blocking(move || studio.state_payload()).await;
    payload.map(Json).map_err(|err| fail(500, err.to_string()))
}

impl Studio {
    fn state_payload(&self) -> Value {
        let library = lock(&self.library).clone().unwrap_or_default();
        let jobs = self.jobs().clone();
        let media = media::all();
        let config = paths::read_config();
        let sort = config.get("library_sort").and_then(Value::as_str).filter(|s| LIBRARY_SORTS.contains(s));

        let active = self.active_device();
        let (device, listening, player) = {
            let dev = active.state();
            let device = dev.attempted.then(|| {
                json!({
                    "reachable": dev.reachable, "info": dev.info, "host": active.cfg.host,
                    "id": active.device.id, "name": active.device.name, "label": active.label(),
                    "error": dev.error.as_ref().filter(|_| !dev.reachable),
                })
            });
            (device, dev.is_listening(), dev.player.clone())
        };

        let cli = find_cli();
        let mut agent = json!({
            "available": self.agent.has_token(),
            "sessions": self.agent.summaries(),
            "tokenSet": self.agent.has_token(),
            "cli": cli,
        });
        if !self.agent.has_token() {
            agent["reason"] = match cli {
                Some(_) => "Kein Zugangstoken hinterlegt.",
                None => "Claude Code CLI nicht gefunden und kein Token hinterlegt.",
            }
            .into();
        }

        json!({
            "units": *library.units,
            "syncManifest": library.manifest,
            "device": device,
            "jobs": {"sync": jobs.sync, "cards": jobs.cards, "unitSync": jobs.units},
            "agent": agent,
            "cardsBacklog": {
                // From the files, not the last scan: a cover may be newer.
                "newCovers": if self.features().cards { cards::count_new(&PrintState::load()) } else { 0 },
                "perPage": Layout::default().per_page(),
            },
            "devices": self.devices_payload(),
            "rfid": {"listening": listening},
            "player": player,
            "tools": {"ffmpeg": self.ffmpeg_status()},
            "features": self.features(),
            "prefs": {"librarySort": sort.unwrap_or(LIBRARY_SORTS[0]), "printType": media::preferred(&media)},
            "cards": {"printTypes": media},
            "frontend": page::frontend_version(),
        })
    }

    fn devices_payload(&self) -> Vec<Value> {
        let devices = self.devices();
        let known = self.registry().known();
        let describe = |dev: &Arc<super::DeviceConn>| {
            let pending = if known { self.pending_cards(dev).len() } else { 0 };
            let state = dev.state();
            json!({
                "id": dev.device.id, "name": dev.device.name, "label": dev.label(), "host": dev.cfg.host,
                "active": dev.device.id == devices.active.device.id,
                "reachable": state.reachable, "attempted": state.attempted,
                "error": state.error.as_ref().filter(|_| !state.reachable),
                "cardsPending": pending,
            })
        };
        devices.list.iter().map(describe).collect()
    }

    /// Asked once, since it runs a program. Only a missing one is looked for
    /// again: the user may be installing it right now.
    fn ffmpeg_status(&self) -> ffmpeg::Status {
        let mut cached = lock(&self.ffmpeg);
        match &*cached {
            Some(status) if status.path.is_some() => status.clone(),
            _ => cached.insert(ffmpeg::status()).clone(),
        }
    }

    // --- features that can be switched off ---

    fn need_cards(&self) -> Result<(), Failure> {
        self.features().cards.then_some(()).ok_or_else(not_found)
    }

    fn need_agent(&self) -> Result<(), Failure> {
        self.features().agent.then_some(()).ok_or_else(not_found)
    }

    fn session(&self, id: &str) -> Result<Arc<Session>, Failure> {
        self.need_token()?;
        self.agent.get(id).ok_or_else(not_found)
    }

    fn need_token(&self) -> Result<(), Failure> {
        self.need_agent()?;
        self.agent.has_token().then_some(()).ok_or_else(|| fail(503, "Kein Zugangstoken hinterlegt"))
    }
}

// --- devices -----------------------------------------------------------------

async fn ping(State(studio): App) -> Reply {
    let dev = studio.active_device();
    if let Some(info) = studio.ping_device(&dev).await {
        return Ok(Json(json!({"reachable": true, "info": info})));
    }
    let reason = dev.state().error.as_ref().map(|reason| format!(": {reason}")).unwrap_or_default();
    Err(fail(503, format!("Gerät nicht erreichbar{reason}")))
}

/// Which box the page acts on. Saved, so `funkuino sync` follows.
async fn select_device(State(studio): App, body: Body) -> Reply {
    let id = body.text("id").to_string();
    let _turn = studio.settings_turn.lock().await;
    let devices = studio.devices();
    let Some(chosen) = devices.list.iter().find(|dev| dev.device.id == id) else {
        return Err(fail(404, "Gerät nicht gefunden"));
    };
    if id != devices.active.device.id {
        // It would finish on one box and be reported on the other.
        let _change = studio
            .begin_device_change()
            .ok_or_else(|| fail(409, "Während eines Syncs lässt sich das Gerät nicht wechseln."))?;
        if !studio.overrides.contains_key("host") {
            let changes = devices_config(&saved_devices(&paths::read_config()), Some(&id));
            paths::update_config(changes)
                .map_err(|err| fail(500, format!("Konnte die Auswahl nicht speichern: {err:#}")))?;
        }
        lock(&studio.devices).active = chosen.clone();
        studio.show_active_player();
        studio.rescan().await; // what is synced differs per box
        studio.hub.state_changed();
    }
    Ok(Json(json!({"ok": true, "id": id})))
}

// --- syncing and playing -----------------------------------------------------

async fn sync(State(studio): App, body: Body) -> Reply {
    let (dry_run, delete) = (body.flag("dryRun")?, body.flag("delete")?);
    let adopt = match body.get("adopt") {
        None => None,
        Some(Value::Bool(adopt)) => Some(*adopt),
        Some(_) => return Err(fail(400, "adopt muss true/false sein")),
    };
    // A dry run only shows what would go.
    if delete && !dry_run && !body.flag("confirm")? {
        return Err(fail(400, "Löschen erfordert confirm:true"));
    }
    let dev = studio.begin_upload(None)?;
    // The answer to a question about files on a box counts for that box only;
    // another tab may have switched since.
    let offer = body.text("offer");
    if !offer.is_empty() && offer != dev.place() {
        studio.jobs().sync = false;
        return Err(fail(409, "Das Gerät wurde inzwischen gewechselt. Bitte neu synchronisieren."));
    }
    tokio::spawn(studio.run_sync(dev, dry_run, delete, adopt));
    Ok(Json(json!({"started": true, "dryRun": dry_run})))
}

async fn sync_unit(State(studio): App, body: Body) -> Reply {
    let id = body.text("id").to_string();
    if studio.units().iter().all(|unit| unit.id != id) {
        return Err(fail(400, "Einheit nicht gefunden"));
    }
    let dev = studio.begin_upload(Some(&id))?;
    tokio::spawn(studio.run_unit_sync(dev, id.clone()));
    Ok(Json(json!({"started": true, "id": id})))
}

async fn play_unit(State(studio): App, body: Body) -> Reply {
    let id = body.text("id");
    let units = studio.units();
    let unit = units.iter().find(|unit| unit.id == id).ok_or_else(|| fail(400, "Einheit nicht gefunden"))?;
    // It would wait behind the whole upload.
    if studio.jobs().uses_device() {
        return Err(fail(409, "Andere Aktion läuft"));
    }
    let dev = studio.active_device();
    let path = join_remote(&dev.cfg.remote_root, [id]);
    let mode = unit.kind.default_play_mode();
    let target = path.clone();
    match dev.with(move |client| client.play(&target, mode as u32)).await {
        Ok(()) => Ok(Json(json!({"ok": true, "path": path, "playMode": mode}))),
        Err(err) if is_unreachable(&err) => Err(fail(503, "Gerät nicht erreichbar")),
        Err(err) => Err(fail(500, format!("Wiedergabe fehlgeschlagen: {err:#}"))),
    }
}

async fn stop_player(State(studio): App) -> Reply {
    let stopped = studio.active_device().stop_playing().await;
    stopped.map(|()| Json(json!({"ok": true}))).map_err(|_| fail(503, "Gerät nicht erreichbar"))
}

// --- printing ----------------------------------------------------------------

impl Studio {
    fn begin_cards(&self) -> Result<(), Failure> {
        if std::mem::replace(&mut self.jobs().cards, true) {
            return Err(fail(409, "Karten-Job läuft bereits"));
        }
        Ok(())
    }

    fn start_cards(self: Arc<Self>, args: &[&str]) -> Reply {
        self.begin_cards()?;
        tokio::spawn(self.run_cards(args.iter().map(|arg| arg.to_string()).collect()));
        Ok(Json(json!({"started": true})))
    }
}

/// Some media ask a server or run a plugin to describe themselves.
async fn usable_medium(body: &Body) -> Result<String, Failure> {
    let requested = body.text("printType").to_string();
    spawn_blocking(move || media::for_printing(&requested)).await.map_err(|err| fail(500, err.to_string()))?
}

async fn print_new(State(studio): App, body: Body) -> Reply {
    studio.need_cards()?;
    let medium = usable_medium(&body).await?;
    // --no-open: Studio opens the result itself, and only a new one.
    let mut args = vec!["--no-open", "--backend", &medium];
    if body.flag("dryRun")? {
        args.push("--dry-run");
    }
    studio.start_cards(&args)
}

async fn undo_print(State(studio): App) -> Reply {
    studio.need_cards()?;
    studio.start_cards(&["--undo"])
}

async fn print_selected(State(studio): App, body: Body) -> Reply {
    studio.need_cards()?;
    let rels = body.get("rels").and_then(Value::as_array).into_iter().flatten();
    let rels: Vec<String> =
        rels.filter_map(Value::as_str).filter(|rel| !rel.is_empty()).map(str::to_string).collect();
    if rels.is_empty() {
        return Err(fail(400, "Keine Cover ausgewählt"));
    }
    let medium = usable_medium(&body).await?;
    studio.begin_cards()?;
    Ok(Json(studio.print_covers(rels, medium).await?))
}

async fn covers(State(studio): App) -> Reply {
    studio.need_cards()?;
    let payload = spawn_blocking(|| {
        let state = PrintState::load();
        let mut covers = cards::cover_items(&state);
        covers.sort_by(|a, b| b.birthtime.total_cmp(&a.birthtime));
        let last = state.last_run().map(|run| {
            let count = run["changes"].as_object().map_or(0, Map::len);
            json!({"at": run["at"], "out": run["out"], "count": count})
        });
        json!({"covers": covers, "perPage": Layout::default().per_page(), "lastRun": last})
    });
    payload.await.map(Json).map_err(|err| fail(500, err.to_string()))
}

/// Open the page a medium's notice links to. By the server, since the macOS
/// app's web view opens no windows; and only the medium's own address, never
/// one from the request.
async fn open_notice(State(studio): App, body: Body) -> Reply {
    studio.need_cards()?;
    let id = body.text("printType").to_string();
    let opened = spawn_blocking(move || {
        let medium = media::all().into_iter().find(|medium| medium.id == id);
        let notice = medium.and_then(|medium| medium.notice).filter(|notice| !notice.url.is_empty());
        backends::reveal(&notice.ok_or_else(|| fail(404, "kein Link"))?.url).map_err(Failure::from)
    });
    opened.await.map_err(|err| fail(500, err.to_string()))??;
    Ok(Json(json!({"ok": true})))
}

// --- cards -------------------------------------------------------------------

async fn assignments(State(studio): App) -> Reply {
    let table = studio.registry().cards.clone();
    let dev = studio.active_device();
    let (listening, fetched) = {
        let state = dev.state();
        (state.is_listening(), state.cards_checked)
    };
    Ok(Json(
        json!({"listening": listening, "assignments": studio.describe_cards(&table), "fetchedAt": fetched}),
    ))
}

fn card_id(body: &Body) -> Result<String, Failure> {
    let id = body.text("tagId");
    if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(fail(400, "Ungültige Karten-ID (genau 12 Ziffern)"));
    }
    Ok(id.into())
}

async fn assign(State(studio): App, body: Body) -> Reply {
    let tag = card_id(&body)?;
    let units = studio.units();
    let unit = units.iter().find(|unit| unit.id == body.text("unitId"));
    let unit = unit.ok_or_else(|| fail(400, "Einheit nicht gefunden"))?;
    let play_mode = match body.get("playMode") {
        None => Some(unit.kind.default_play_mode()),
        Some(mode) => mode.as_i64().or_else(|| mode.as_str()?.trim().parse().ok()),
    };
    let play_mode = play_mode.filter(|mode| (1..MOD_ID_MIN).contains(mode));
    let play_mode = play_mode.ok_or_else(|| fail(400, "Ungültiger Abspielmodus"))?;
    let card = Card::Path { path: unit.id.clone(), play_mode };
    let on_device = card.to_device(&studio.active_device().cfg.remote_root);
    // The box separates the fields of its card table with them.
    if on_device["fileOrUrl"].as_str().is_some_and(|path| path.contains(['^', '#'])) {
        return Err(fail(400, "Pfad enthält unzulässige Zeichen (^ oder #)"));
    }

    let pending = studio.change_card(&tag, |registry| registry.assign(&tag, card)).await;
    let pending = pending.map_err(|err| fail(500, format!("Zuordnung nicht gespeichert: {err:#}")))?;
    studio.rescan().await;
    studio.hub.state_changed();
    studio.hub.emit(json!({"t": "rfid.assigned", "tagId": tag, "unitId": unit.id}));
    Ok(Json(json!({
        "ok": true,
        "pending": pending,
        "assignment": {"id": tag, "fileOrUrl": on_device["fileOrUrl"], "playMode": play_mode},
    })))
}

async fn unassign(State(studio): App, body: Body) -> Reply {
    let tag = card_id(&body)?;
    let existing = studio.assignment(&tag).ok_or_else(|| fail(404, "Karte ist nicht zugeordnet"))?;
    let pending = studio.change_card(&tag, |registry| registry.unassign(&tag)).await;
    let pending = pending.map_err(|err| fail(500, format!("Löschen nicht gespeichert: {err:#}")))?;
    studio.rescan().await;
    studio.hub.state_changed();
    studio.hub.emit(json!({"t": "rfid.unassigned", "tagId": tag, "unitId": existing["unitId"]}));
    Ok(Json(json!({"ok": true, "tagId": tag, "unitId": existing["unitId"], "pending": pending})))
}

// --- preferences and settings ------------------------------------------------

/// The first is the default.
const LIBRARY_SORTS: [&str; 2] = ["date", "alpha"];

/// Choices made in passing. Kept in config.json, not in the browser: its storage
/// belongs to an address including the port, and the macOS app gets a new port at
/// every start.
async fn save_prefs(State(studio): App, body: Body) -> Reply {
    let _turn = studio.settings_turn.lock().await;
    let mut changes = Map::new();
    if body.0.contains_key("librarySort") {
        let sort = body.text("librarySort");
        if !LIBRARY_SORTS.contains(&sort) {
            return Err(fail(400, "unbekannte Sortierung"));
        }
        changes.insert("library_sort".into(), sort.into());
    }
    if body.0.contains_key("printType") {
        let id = body.text("printType").to_string();
        if !id.is_empty() {
            let wanted = id.clone();
            let found = spawn_blocking(move || media::find(&wanted)).await;
            let medium = found.map_err(|err| fail(500, err.to_string()))??;
            if !medium.consented {
                // The dialog about it sends the consent along with the choice.
                if !body.flag("consent")? {
                    return Err(media::consent_missing());
                }
                let mut consents = media::consents();
                consents.push(id.clone());
                consents.sort();
                consents.dedup();
                changes.insert("print_consent".into(), json!(consents));
            }
        }
        changes.insert("print_type".into(), if id.is_empty() { Value::Null } else { id.into() });
    }
    if changes.is_empty() {
        return Err(fail(400, "nichts zu speichern"));
    }
    paths::update_config(changes)
        .map_err(|err| fail(500, format!("Konnte config.json nicht schreiben: {err:#}")))?;
    Ok(Json(json!({"ok": true})))
}

async fn show_settings(State(studio): App) -> Reply {
    Ok(Json(studio.settings_payload()))
}

impl Studio {
    /// What is in force now. The password is only ever reported as set or not.
    fn effective(&self, key: &str) -> Value {
        let cfg = &self.active_device().cfg;
        match key {
            "remote_root" => cfg.remote_root.clone().into(),
            "http_user" => cfg.http_user.clone().unwrap_or_default().into(),
            "http_password" => cfg.http_password.is_some().into(),
            "cards_enabled" => self.features().cards.into(),
            "agent_enabled" => self.features().agent.into(),
            "port" => self.port.into(),
            _ => self.open_browser.into(),
        }
    }

    fn settings_payload(&self) -> Value {
        let describe = |setting: &super::settings::Setting| {
            let saved = setting.saved();
            let saved = if setting.key == "http_password" { json!(saved != "") } else { saved };
            let entry = json!({
                "value": self.effective(setting.key), "saved": saved, "override": self.overrides.get(setting.key),
            });
            (setting.key.to_string(), entry)
        };
        let config = paths::read_config();
        let pinned = self.overrides.get("host");
        json!({
            "settings": SETTINGS.iter().map(describe).collect::<Map<_, _>>(),
            "devices": {
                "saved": saved_devices(&config),
                "active": active_device(&config).id,
                "override": pinned,
                "overrideHost": pinned.map(|_| self.active_device().cfg.host.clone()),
            },
            "dataDir": paths::data_root(),
            "configFile": paths::config_file(),
        })
    }
}

/// Save the dialog, and apply at once what can be: the boxes and the optional
/// features, unless pinned for this run.
async fn save_settings(State(studio): App, body: Body) -> Reply {
    let _turn = studio.settings_turn.lock().await;
    let invalid = |err: anyhow::Error| fail(400, err.to_string());
    let config = paths::read_config();
    let saved = saved_devices(&config);
    let pinned = |key: &str| studio.overrides.contains_key(key);
    let mut device_change = false;
    let mut changes = Map::new();
    let mut password = None;
    let mut features = studio.features();

    for setting in SETTINGS {
        let Some(value) = body.0.get(setting.key) else { continue };
        let value = setting.validate(value).map_err(invalid)?;
        device_change |= setting.is_device() && !pinned(setting.key) && value != setting.saved();
        match (setting.key, value.as_bool()) {
            ("cards_enabled", Some(on)) if !pinned(setting.key) => features.cards = on,
            ("agent_enabled", Some(on)) if !pinned(setting.key) => features.agent = on,
            _ => {}
        }
        if setting.key == "http_password" {
            password = Some(value.as_str().unwrap_or_default().to_string());
        } else {
            changes.insert(setting.key.into(), setting.stored(value));
        }
    }
    if let Some(devices) = body.0.get("devices") {
        let devices = validate_devices(devices, &saved).map_err(invalid)?;
        device_change |= !pinned("host") && devices != saved;
        changes.extend(devices_config(&devices, config.get("active_device").and_then(Value::as_str)));
    }
    let change = device_change.then(|| studio.begin_device_change());
    if matches!(change, Some(None)) {
        return Err(fail(409, "Während eines Syncs lässt sich das Gerät nicht ändern."));
    }

    let written = paths::update_config(changes).and_then(|()| match &password {
        Some(password) => paths::store_credential(PASSWORD_KEY, password),
        None => Ok(()),
    });
    written.map_err(|err| fail(500, format!("Konnte die Einstellungen nicht speichern: {err:#}")))?;

    *lock(&studio.features) = features;
    if device_change {
        studio.reconnect().await?;
    }
    studio.hub.state_changed();
    Ok(Json(studio.settings_payload()))
}

// --- agent -------------------------------------------------------------------

/// Store or clear the agent's access token. New sessions use it at once.
async fn save_token(State(studio): App, body: Body) -> Reply {
    studio.need_agent()?;
    // An empty one clears it, but a missing one is a mistake.
    let token = body.get("token").and_then(Value::as_str).ok_or_else(|| fail(400, "token fehlt"))?.trim();
    paths::store_credential("SDK_TOKEN", token)
        .map_err(|err| fail(500, format!("Konnte credentials.env nicht schreiben: {err:#}")))?;
    let available = !token.is_empty();
    studio.agent.set_token(available.then(|| token.to_string()));
    studio.hub.state_changed();
    Ok(Json(json!({"ok": true, "available": available})))
}

async fn start_session(State(studio): App, body: Body) -> Reply {
    studio.need_token()?;
    let model = Some(body.text("model")).filter(|model| !model.is_empty()).unwrap_or("sonnet");
    let (url, text) = (body.text("url"), body.text("text"));
    let id = match (body.text("kind"), url, text) {
        ("url", "", _) => return Err(fail(400, "url fehlt")),
        ("url", url, _) => studio.agent.start_intake(model, url),
        (_, _, "") => return Err(fail(400, "text fehlt")),
        (_, _, text) => studio.agent.start_chat(model, text),
    };
    Ok(Json(json!({"id": id})))
}

async fn delete_session(State(studio): App, Path(id): Path<String>) -> Reply {
    studio.need_agent()?;
    if !studio.agent.remove(&id) {
        return Err(not_found());
    }
    studio.hub.state_changed(); // for other tabs
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: String,
}

async fn session_events(
    State(studio): App,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> Reply {
    Ok(Json(studio.session(&id)?.events_since(query.since.parse().unwrap_or(0))))
}

async fn session_message(State(studio): App, Path(id): Path<String>, body: Body) -> Reply {
    let session = studio.session(&id)?;
    let text = body.text("text").to_string();
    if text.is_empty() {
        return Err(fail(400, "text fehlt"));
    }
    session.post(text.clone(), text);
    Ok(Json(json!({"ok": true})))
}

fn resolve(session: &Session, body: &Body, kind: CardKind, value: Value) -> Reply {
    if !session.resolve(body.text("requestId"), kind, value) {
        return Err(fail(409, "Anfrage nicht mehr offen"));
    }
    Ok(Json(json!({"ok": true})))
}

async fn session_answer(State(studio): App, Path(id): Path<String>, body: Body) -> Reply {
    let answers = body.get("answers").cloned().unwrap_or_else(|| json!({}));
    resolve(&*studio.session(&id)?, &body, CardKind::Question, answers)
}

async fn session_permission(State(studio): App, Path(id): Path<String>, body: Body) -> Reply {
    let decision = json!({"allow": body.flag("allow")?, "always": body.flag("always")?});
    resolve(&*studio.session(&id)?, &body, CardKind::Permission, decision)
}

async fn session_interrupt(State(studio): App, Path(id): Path<String>) -> Reply {
    studio.session(&id)?.interrupt().await?;
    Ok(Json(json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_address_is_local() {
        for host in ["127.0.0.1", "localhost:8800", "[::1]:8800"] {
            assert!(is_local(host, 8800), "{host}");
        }
        for host in
            ["localhost:8801", "evil.example", "localhost.evil.example:8800", "127.0.0.1:8800:8800", ""]
        {
            assert!(!is_local(host, 8800), "{host}");
        }
    }
}
