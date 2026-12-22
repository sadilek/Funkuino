//! Funkuino Studio: the local web app over everything else.
//!
//! One process on localhost serves the page (`web/`), keeps a connection to
//! every box (`devices`), runs syncs and print jobs (`jobs`) and hosts the
//! agent (`crate::agent`). `api` holds the endpoints, `page` what the browser
//! loads, `hub` the events that keep open tabs current. All state lives in the
//! manifests the commands use; Studio adds none of its own.

mod api;
mod devices;
pub mod hub;
mod jobs;
mod media;
mod page;
mod reply;
mod settings;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::IntoFuture;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::{interval, timeout};

use crate::agent::{self, Agent};
use crate::backends;
use crate::cli;
use crate::device::{active_device, saved_devices, Config, Device};
use crate::ffmpeg;
use crate::library::{cards_by_unit, pick_manifest, ManifestInfo, Scanner, Unit};
use crate::paths;
use crate::print_state::PrintState;
use crate::rfid_cards::{Card, CardRegistry};
use devices::DeviceConn;
use hub::Hub;
use jobs::Jobs;
use settings::{DEFAULT_PORT, SETTINGS};

/// How long a stop waits for open requests. Jobs are no requests, and what they
/// were uploading is marked pending in the manifest, so nothing needs longer.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// The boxes and which of them the page acts on.
#[derive(Clone)]
pub struct Devices {
    pub list: Vec<Arc<DeviceConn>>,
    pub active: Arc<DeviceConn>,
}

/// The two optional parts of the page.
#[derive(Clone, Copy, serde::Serialize)]
pub struct Features {
    pub cards: bool,
    pub agent: bool,
}

/// The library as last scanned.
#[derive(Clone, Default)]
struct Library {
    units: Arc<Vec<Unit>>,
    manifest: Option<ManifestInfo>,
}

pub struct Studio {
    pub hub: Arc<Hub>,
    agent: Agent,
    port: u16,
    /// Matters only at the start; the settings dialog shows it.
    open_browser: bool,
    features: Mutex<Features>,
    /// Settings pinned for this run -> the option or variable that did it.
    overrides: BTreeMap<&'static str, String>,
    devices: Mutex<Devices>,
    registry: Mutex<CardRegistry>,
    /// Held by whatever changes the card table, from reading it to saving it and
    /// telling the boxes. Otherwise a box being read just then could undo it.
    card_turn: tokio::sync::Mutex<()>,
    /// Held from reading the settings to writing them, so two tabs cannot undo
    /// each other's changes.
    settings_turn: tokio::sync::Mutex<()>,
    jobs: Arc<Mutex<Jobs>>,
    library: Mutex<Option<Library>>,
    /// Held during a scan, so an older one cannot replace a newer one's result.
    /// Counts the scans asked for that a finished one has answered.
    scan_turn: tokio::sync::Mutex<u64>,
    scans_wanted: AtomicU64,
    ffmpeg: Mutex<Option<ffmpeg::Status>>,
    thumbs: Mutex<page::Thumbs>,
    /// Turns true when Studio stops.
    stopping: watch::Sender<bool>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Studio {
    fn new(start: Start, base: &Config) -> Arc<Self> {
        let mut registry = CardRegistry::load();
        if let Some(warning) = registry.load_status.warning("Die Kartenzuordnung") {
            err!("WARNUNG: {warning}");
            // Later saves only happen when something changes.
            if let Err(err) = registry.save() {
                err!("WARNUNG: {err:#}");
            }
        }
        let hub = Arc::new(Hub::default());
        let jobs = Arc::new(Mutex::new(Jobs::default()));
        let sync_running = {
            let jobs = jobs.clone();
            Box::new(move || lock(&jobs).uses_device())
        };
        Arc::new(Studio {
            agent: Agent::new(hub.clone(), paths::credential("SDK_TOKEN"), sync_running),
            hub,
            port: start.port,
            open_browser: start.open_browser,
            features: Mutex::new(start.features),
            devices: Mutex::new(connections(base, start.overrides.contains_key("host"))),
            overrides: start.overrides,
            registry: Mutex::new(registry),
            card_turn: Default::default(),
            settings_turn: Default::default(),
            jobs,
            library: Mutex::default(),
            scan_turn: Default::default(),
            scans_wanted: AtomicU64::new(0),
            ffmpeg: Mutex::default(),
            thumbs: Mutex::default(),
            stopping: watch::Sender::new(false),
        })
    }

    pub fn devices(&self) -> Devices {
        lock(&self.devices).clone()
    }

    pub fn active_device(&self) -> Arc<DeviceConn> {
        lock(&self.devices).active.clone()
    }

    pub fn features(&self) -> Features {
        *lock(&self.features)
    }

    pub fn jobs(&self) -> MutexGuard<'_, Jobs> {
        lock(&self.jobs)
    }

    // --- the library ---

    /// As last scanned; empty before the first scan.
    pub fn units(&self) -> Arc<Vec<Unit>> {
        lock(&self.library).as_ref().map(|library| library.units.clone()).unwrap_or_default()
    }

    /// Scan the library again. Of several who wait for a running scan to end,
    /// the first scans for all.
    pub async fn rescan(self: &Arc<Self>) {
        let wanted = self.scans_wanted.fetch_add(1, Ordering::SeqCst) + 1;
        let mut answered = self.scan_turn.lock().await;
        if *answered >= wanted {
            return;
        }
        let answers = self.scans_wanted.load(Ordering::SeqCst);
        let studio = self.clone();
        match spawn_blocking(move || studio.scan()).await {
            Ok(library) => *lock(&self.library) = Some(library),
            Err(err) => err!("WARNUNG: Bibliothek nicht gelesen: {err}"),
        }
        *answered = answers;
    }

    fn scan(&self) -> Library {
        let devices = self.devices();
        let active = &devices.active;
        let (known, table, pending) = {
            let registry = self.registry();
            (registry.known(), registry.cards.clone(), self.pending_by_label(&registry, &devices.list))
        };
        // Before any table is known: "unknown", not "none".
        let cards = known.then(|| cards_by_unit(&table));
        let mac = active.state().mac.clone();
        // With one box, the newest manifest is its own.
        let manifest = pick_manifest(&paths::status_dir(), &mac, &active.cfg.host, devices.list.len() == 1);
        let mut units = Scanner {
            library: &active.cfg.local_dir,
            covers: &paths::covers_dir(),
            remote_root: &active.cfg.remote_root,
            sync: manifest.as_ref().map(|(state, _)| state),
            print: &PrintState::load(),
            cards: cards.as_ref(),
        }
        .scan();
        for unit in &mut units {
            if let Some(cards) = &unit.cards {
                let lacks = |tags: &BTreeSet<String>| cards.iter().any(|tag| tags.contains(tag));
                let labels = pending.iter().filter(|(_, tags)| lacks(tags)).map(|(label, _)| label.clone());
                unit.cards_pending = Some(labels.collect());
            }
        }
        Library { units: Arc::new(units), manifest: manifest.map(|(_, info)| info) }
    }

    fn pending_by_label(
        &self,
        registry: &CardRegistry,
        devices: &[Arc<DeviceConn>],
    ) -> BTreeMap<String, BTreeSet<String>> {
        let pending = |dev: &Arc<DeviceConn>| {
            let mac = dev.state().mac.clone();
            registry.pending(registry.key_for(&mac, &dev.cfg.host).as_deref())
        };
        devices.iter().map(|dev| (dev.label().to_string(), pending(dev))).collect()
    }

    // --- cards ---

    pub fn registry(&self) -> MutexGuard<'_, CardRegistry> {
        lock(&self.registry)
    }

    /// Replace the card table with a changed copy, once that is on disk. Only
    /// while holding `card_turn`. Written from the copy, so nobody who just
    /// wants to look up a card waits for the disk.
    async fn store_registry(&self, mut changed: CardRegistry) -> Result<()> {
        let changed = spawn_blocking(move || changed.save().map(|()| changed)).await??;
        *self.registry() = changed;
        Ok(())
    }

    /// A card as the page sees it: the active box's path, and the unit it plays.
    pub fn assignment(&self, tag: &str) -> Option<Value> {
        let card = self.registry().cards.get(tag).cloned()?;
        Some(self.describe_cards(&HashMap::from([(tag.to_string(), card)])).remove(0))
    }

    fn describe_cards<'a>(&self, cards: impl IntoIterator<Item = (&'a String, &'a Card)>) -> Vec<Value> {
        let root = self.active_device().cfg.remote_root.clone();
        let units = self.units();
        let ids: BTreeSet<&str> = units.iter().map(|unit| unit.id.as_str()).collect();
        let describe = |(tag, card): (&String, &Card)| {
            let fields = card.to_device(&root);
            json!({
                "id": tag,
                "fileOrUrl": fields["fileOrUrl"],
                "playMode": fields["playMode"],
                "modId": fields["modId"],
                "unitId": card.path().filter(|path| ids.contains(path)),
            })
        };
        cards.into_iter().map(describe).collect()
    }

    /// Reconnect to the boxes as now configured. The card table stays: it
    /// belongs to the library, not to a box.
    async fn reconnect(self: &Arc<Self>) -> Result<()> {
        let base = Config::load(None)?;
        for dev in self.devices().list {
            dev.disconnect().await;
        }
        let connected = connections(&base, self.overrides.contains_key("host"));
        *lock(&self.devices) = connected;
        self.show_active_player();
        self.rescan().await; // the base folder decides what a card's path means
        self.start_devices();
        Ok(())
    }

    fn show_active_player(&self) {
        let player = self.active_device().state().player.clone();
        self.emit_player(&player);
    }

    /// Serve until told to stop.
    async fn run(self: Arc<Self>, listener: TcpListener) -> Result<()> {
        agent::remove_stale_progress();
        self.agent.restore();
        self.rescan().await;
        self.start_devices();

        let studio = self.clone();
        tokio::spawn(async move {
            let mut ticks = interval(Duration::from_millis(500));
            loop {
                ticks.tick().await;
                studio.agent.poll_progress();
            }
        });

        let studio = self.clone();
        let stopped = async move {
            stop_signal().await;
            studio.stopping.send_replace(true);
        };
        let mut server = tokio::spawn(
            axum::serve(listener, api::router(self.clone())).with_graceful_shutdown(stopped).into_future(),
        );
        let mut stopping = self.stopping.subscribe();
        tokio::select! {
            result = &mut server => return Ok(result??),
            _ = stopping.wait_for(|stop| *stop) => {}
        }
        drop(stopping);
        // Every open tab holds a subscription until its socket is closed.
        let _ = timeout(STOP_GRACE, async { tokio::join!(server, self.stopping.closed()) }).await;
        self.agent.shutdown();
        self.devices().list.iter().for_each(|dev| dev.stop_listening());
        Ok(())
    }
}

/// The boxes to connect to. `--host` pins a single one for this run.
fn connections(base: &Config, pinned: bool) -> Devices {
    let config = paths::read_config();
    let mut devices = saved_devices(&config);
    let mut active = active_device(&config).id;
    if pinned {
        let known = devices.into_iter().find(|d| d.host == base.host);
        devices = vec![known.unwrap_or_else(|| Device::unnamed(&base.host))];
        active = devices[0].id.clone();
    }
    let list: Vec<_> = devices.into_iter().map(|device| DeviceConn::new(device, base)).collect();
    let active = list.iter().find(|dev| dev.device.id == active).unwrap_or(&list[0]).clone();
    Devices { list, active }
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// The local web interface. Options override the saved settings (Studio's
/// settings dialog) for this run.
#[derive(Parser)]
#[command(name = "funkuino studio")]
struct Args {
    /// Port to bind (saved setting, default 8800)
    #[arg(long)]
    port: Option<u16>,
    /// ESPuino device host/IP
    #[arg(long)]
    host: Option<String>,
    /// Open a browser tab on start (saved setting, default yes)
    #[arg(long, overrides_with = "no_browser")]
    browser: bool,
    /// Do not open a browser tab
    #[arg(long)]
    no_browser: bool,
    /// Show the card-printing tab and column (saved setting, default yes)
    #[arg(long, overrides_with = "no_cards")]
    cards: bool,
    /// Hide card printing
    #[arg(long)]
    no_cards: bool,
    /// Show the agent tab (saved setting, default yes)
    #[arg(long, overrides_with = "no_agent")]
    agent: bool,
    /// Hide the agent
    #[arg(long)]
    no_agent: bool,
}

/// How this run was started: options first, then what is saved.
struct Start {
    port: u16,
    open_browser: bool,
    features: Features,
    overrides: BTreeMap<&'static str, String>,
}

impl Start {
    fn new(args: &Args) -> Self {
        let mut overrides = BTreeMap::new();
        for setting in SETTINGS {
            if let Some(env) = setting.env.filter(|env| paths::env_value(env).is_some()) {
                overrides.insert(setting.key, env.to_string());
            }
        }
        if args.host.is_some() {
            overrides.insert("host", "--host".into());
        } else if paths::env_value("ESPUINO_HOST").is_some() {
            overrides.insert("host", "ESPUINO_HOST".into());
        }
        let saved = |key: &str| SETTINGS.iter().find(|s| s.key == key).map(|s| s.saved()).unwrap_or_default();
        let mut switch = |key: &'static str, name: &str, on: bool, off: bool| {
            if on || off {
                overrides.insert(key, format!("--{}{name}", if off { "no-" } else { "" }));
                return on;
            }
            saved(key).as_bool().unwrap_or(true)
        };
        let open_browser = switch("open_browser", "browser", args.browser, args.no_browser);
        let features = Features {
            cards: switch("cards_enabled", "cards", args.cards, args.no_cards),
            agent: switch("agent_enabled", "agent", args.agent, args.no_agent),
        };
        if args.port.is_some() {
            overrides.insert("port", "--port".into());
        }
        let saved_port = || saved("port").as_u64().and_then(|port| u16::try_from(port).ok());
        let port = args.port.or_else(saved_port).unwrap_or(DEFAULT_PORT);
        Start { port, open_browser, features, overrides }
    }
}

/// Exit once the process that started us is gone. The macOS app stops its
/// server when it quits, but not when it crashes or is killed, and an orphan
/// would keep the port and the connection to the box.
fn exit_with_parent() {
    #[cfg(unix)]
    {
        use std::os::unix::process::parent_id;
        use std::{process, thread};
        let parent = parent_id();
        thread::spawn(move || {
            while parent_id() == parent {
                thread::sleep(Duration::from_secs(1));
            }
            process::exit(0);
        });
    }
}

pub fn main(args: &[String]) -> i32 {
    cli::report(run(args))
}

fn run(args: &[String]) -> Result<()> {
    if paths::env_value("FUNKUINO_EXIT_WITH_PARENT").is_some() {
        exit_with_parent();
    }
    let args = Args::parse_from(cli::argv("studio", args));
    let start = Start::new(&args);
    if let Some(host) = &args.host {
        // Through the environment, so the commands the agent runs talk to the
        // same box. Nothing else runs yet that could be reading it.
        std::env::set_var("ESPUINO_HOST", host);
    }
    let base = Config::load(None)?;
    let (port, open_browser) = (start.port, start.open_browser);
    let url = format!("http://127.0.0.1:{port}/");

    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(async {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.with_context(|| {
            format!(
                "Cannot listen on port {port}. Is Studio running already ({url})? --port picks another one"
            )
        })?;
        let studio = Studio::new(start, &base);
        let describe = |dev: &Arc<DeviceConn>| match dev.device.name.as_str() {
            "" => dev.cfg.host.clone(),
            name => format!("{name} ({})", dev.cfg.host),
        };
        let devices: Vec<String> = studio.devices().list.iter().map(describe).collect();
        let agent = if studio.agent.has_token() { "on" } else { "no token" };
        out!("Funkuino Studio at {url}  (device: {}, agent: {agent})", devices.join(", "));
        if paths::which("ffmpeg").is_none() {
            err!("WARNING: ffmpeg not found — downloads and merging will fail.");
            err!("         Install it with:  {}", ffmpeg::install_hint());
        }
        if open_browser {
            let url = url.clone();
            spawn_blocking(move || backends::reveal(&url));
        }
        studio.run(listener).await
    });
    // Not waiting for a device call that is still under way.
    runtime.shutdown_timeout(Duration::from_millis(200));
    result
}
