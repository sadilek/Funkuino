//! The long-running work: syncing, uploading one unit, printing.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use tokio::task::spawn_blocking;

use super::devices::DeviceConn;
use super::reply::{fail, Failure};
use super::Studio;
use crate::backends;
use crate::cards;
use crate::device::{is_unreachable, Client, Config};
use crate::files::{self, join_remote};
use crate::paths;
use crate::print_state::PrintState;
use crate::sync::{claim_box, fat_name, mirror, Options, Planned, Stats};
use crate::sync_state::SyncState;

/// What is running. A box takes one storage operation at a time, and a second
/// print job could mark covers the first one is still working on.
#[derive(Clone, Default)]
pub struct Jobs {
    pub sync: bool,
    pub cards: bool,
    /// Units being uploaded.
    pub units: BTreeSet<String>,
    /// The active box is being switched or reconnected.
    pub changing_device: bool,
}

impl Jobs {
    pub fn uses_device(&self) -> bool {
        self.sync || !self.units.is_empty()
    }
}

/// Keeps syncs from starting while the active box changes, until dropped.
pub struct DeviceChange(Arc<Mutex<Jobs>>);

impl Drop for DeviceChange {
    fn drop(&mut self) {
        super::lock(&self.0).changing_device = false;
    }
}

fn seconds(since: Instant) -> String {
    format!("{:.1}", since.elapsed().as_secs_f64()).replace('.', ",")
}

fn summary(stats: &Stats, start: Instant, dry_run: bool) -> String {
    let uploaded = stats.added + stats.updated + stats.resumed;
    let mut parts = vec![format!("{uploaded} hochgeladen")];
    if stats.seeded > 0 {
        parts.push(format!("{} übernommen", stats.seeded));
    }
    parts.push(format!("{} gelöscht", stats.deleted));
    parts.push(format!("{} unverändert", stats.skipped));
    if stats.failed > 0 {
        parts.push(format!("{} fehlgeschlagen", stats.failed));
    }
    let note = if dry_run { " — Dry-Run" } else { "" };
    format!("Fertig in {} s: {}{note}", seconds(start), parts.join(", "))
}

/// Run something against a box and its upload manifest.
async fn with_manifest<T: Send + 'static>(
    dev: &Arc<DeviceConn>,
    action: impl FnOnce(&Client, &Config, &mut SyncState, &str) -> Result<T> + Send + 'static,
) -> Result<T> {
    let inner = dev.clone();
    dev.with(move |client| {
        inner.learn_info(&client.info()?);
        inner.note_online();
        let _box = claim_box(&inner.key())?;
        let mut state = SyncState::load(&paths::status_dir(), &inner.key(), &inner.cfg.host);
        action(client, &inner.cfg, &mut state, inner.label())
    })
    .await
}

/// Which files a box has, reading each folder at most once.
#[derive(Default)]
struct Present(HashMap<String, BTreeSet<String>>);

impl Present {
    fn has(&mut self, client: &Client, remote: &str) -> Result<bool> {
        let folder =
            remote.rsplit_once('/').map_or("/", |(folder, _)| if folder.is_empty() { "/" } else { folder });
        if !self.0.contains_key(folder) {
            let names = client.list_dir(folder)?.into_iter().filter(|(_, is_dir)| !is_dir);
            let names = names.map(|(name, _)| fat_name(&join_remote(folder, [name]))).collect();
            self.0.insert(folder.into(), names);
        }
        Ok(self.0[folder].contains(&fat_name(remote)))
    }
}

impl Studio {
    /// Reserve the active box for a sync, or for one unit's upload. The answer
    /// holds from then on: switching boxes is refused until the job is over.
    pub fn begin_upload(&self, unit: Option<&str>) -> Result<Arc<DeviceConn>, Failure> {
        let mut jobs = self.jobs();
        if jobs.changing_device {
            return Err(fail(409, "Das Gerät wird gerade gewechselt"));
        }
        if jobs.sync {
            return Err(fail(409, "Sync läuft bereits"));
        }
        match unit {
            None if !jobs.units.is_empty() => return Err(fail(409, "Einzel-Sync läuft noch")),
            None => jobs.sync = true,
            Some(id) if !jobs.units.insert(id.into()) => {
                return Err(fail(409, "Einheit wird bereits synchronisiert"));
            }
            Some(_) => {}
        }
        Ok(self.active_device())
    }

    /// The other way round: None while something is being uploaded.
    pub fn begin_device_change(&self) -> Option<DeviceChange> {
        let mut jobs = self.jobs();
        if jobs.uses_device() || jobs.changing_device {
            return None;
        }
        jobs.changing_device = true;
        Some(DeviceChange(self.jobs.clone()))
    }

    /// Mirror the library. `adopt` is the user's answer about files that are on
    /// the box although Studio never uploaded them: take them over, upload them
    /// anyway, or (None) ask first.
    pub async fn run_sync(
        self: Arc<Self>,
        dev: Arc<DeviceConn>,
        dry_run: bool,
        delete: bool,
        adopt: Option<bool>,
    ) {
        let start = Instant::now();
        match self.sync(&dev, dry_run, delete, adopt).await {
            Ok((stats, device)) => {
                let offer = json!({
                    "t": "sync.offer", "count": stats.adoptable, "bytes": stats.adoptable_bytes,
                    "files": stats.files, "delete": delete, "dryRun": dry_run, "device": device,
                    "offer": dev.place(),
                });
                if stats.adopt_offered {
                    self.log(
                        "sync",
                        &format!(
                            "{} von {} Dateien liegen schon auf der Kiste, Studio hat sie aber nie hochgeladen. \
                             Noch nichts übertragen — bitte wählen.",
                            stats.adoptable, stats.files
                        ),
                    );
                    self.hub.emit(offer);
                } else {
                    self.log("sync", &summary(&stats, start, dry_run));
                    let mut payload = json!(stats);
                    payload["uploaded"] = json!(stats.added + stats.updated + stats.resumed);
                    payload["bytes"] = json!(stats.bytes_sent);
                    self.hub.emit(json!({"t": "sync.done", "stats": payload}));
                    if !device.is_empty() && stats.adoptable > 0 {
                        self.hub.emit(offer); // after a dry run: the same question
                    }
                }
            }
            Err(err) => {
                let reason = if is_unreachable(&err) { "Gerät nicht erreichbar: " } else { "" };
                let reason = format!("{reason}{err:#}");
                self.log("sync", &format!("Abgebrochen nach {} s: {reason}", seconds(start)));
                self.hub.emit(json!({"t": "sync.error", "msg": reason}));
            }
        }
        self.jobs().sync = false;
        self.rescan().await;
        self.hub.state_changed();
    }

    /// The stats, and the box's name if its unknown files are worth asking
    /// about.
    async fn sync(
        self: &Arc<Self>,
        dev: &Arc<DeviceConn>,
        dry_run: bool,
        delete: bool,
        adopt: Option<bool>,
    ) -> Result<(Stats, String)> {
        let studio = self.clone();
        with_manifest(dev, move |client, cfg, state, label| {
            if let Some(warning) = state.load_status.warning("Der Abgleichstand") {
                studio.log("sync", &format!("WARNUNG: {warning}"));
            }
            // Asked only where a missing entry really means "not ours".
            let certain = state.knows_own_uploads();
            if adopt == Some(true) && !certain {
                studio.log("sync", "Übernehmen geht hier nicht: Der Abgleichstand ist unvollständig.");
            }
            let offer = adopt.is_none() && certain;
            let options = Options {
                delete,
                dry_run,
                adopt_existing: adopt == Some(true) && certain,
                offer_adopt: offer,
            };
            let stats = mirror(client, cfg, state, options, &|line| studio.log("sync", line), &|_, _| ())?;
            Ok((stats, if offer { label.into() } else { String::new() }))
        })
        .await
    }

    /// Upload one unit, with a progress ring.
    pub async fn run_unit_sync(self: Arc<Self>, dev: Arc<DeviceConn>, id: String) {
        self.hub.emit(json!({"t": "unit.sync", "id": id, "status": "running"}));
        let (studio, unit) = (self.clone(), id.clone());
        let result =
            with_manifest(&dev, move |client, cfg, state, _| studio.upload_unit(&unit, client, cfg, state))
                .await;
        self.hub.emit(match result {
            Ok(()) => json!({"t": "unit.sync", "id": id, "status": "done"}),
            Err(err) => {
                let reason =
                    if is_unreachable(&err) { "Gerät nicht erreichbar".into() } else { format!("{err:#}") };
                json!({"t": "unit.sync", "id": id, "status": "error", "error": reason})
            }
        });
        self.jobs().units.remove(&id);
        self.rescan().await;
        self.hub.state_changed();
    }

    fn upload_unit(&self, id: &str, client: &Client, cfg: &Config, state: &mut SyncState) -> Result<()> {
        let target = files::locate(&cfg.local_dir, id);
        let paths = if target.is_dir() {
            files::walk(&target, &files::is_mp3)?
        } else {
            Some(target).filter(|t| t.is_file() && files::is_mp3(&files::file_name(t))).into_iter().collect()
        };
        ensure!(!paths.is_empty(), "Keine Dateien für diese Einheit gefunden");
        let report = |fields: Value| {
            let mut message = json!({"t": "unit.sync", "id": id, "status": "progress"});
            message
                .as_object_mut()
                .into_iter()
                .for_each(|m| m.extend(fields.as_object().cloned().unwrap_or_default()));
            self.hub.emit(message);
        };
        let name =
            |file: &Planned| files::posix(file.local.strip_prefix(&cfg.local_dir).unwrap_or(&file.local));

        // First sort out what is there already, so 100 % is what gets sent.
        let mut due = Vec::new();
        let mut present = Present::default();
        for path in paths {
            let file = Planned::new(path, &cfg.local_dir, &cfg.remote_root)?;
            if state.is_unchanged(&file.remote, file.size, file.mtime) && present.has(client, &file.remote)? {
                report(json!({"line": format!("übersprungen: {}", name(&file))}));
            } else {
                due.push(file);
            }
        }
        let total = due.iter().map(|file| file.size).sum::<u64>().max(1) as f64;
        let mut done = 0;
        for file in &due {
            let percent = |sent: u64| ((done + sent) as f64 / total * 1000.0).round() / 10.0;
            report(json!({"line": format!("hochladen: {}", name(file)), "pct": percent(0)}));
            let last = std::cell::Cell::new((Instant::now(), percent(0) as u32));
            state.mark_pending(&file.remote)?;
            client.upload(&file.local, &file.remote, &|sent| {
                // Called for every few KiB: one event per percent, or per 0.5 s.
                let (at, whole) = last.get();
                let now = percent(sent);
                if now as u32 != whole || at.elapsed() >= Duration::from_millis(500) {
                    last.set((Instant::now(), now as u32));
                    report(json!({"pct": now}));
                }
            })?;
            done += file.size;
            state.mark_synced(&file.remote, file.size, file.mtime)?;
        }
        Ok(())
    }

    // --- printing ---

    /// Show a line in a job's log ("sync", "cards").
    fn log(&self, job: &str, line: &str) {
        self.hub.emit(json!({"t": format!("{job}.log"), "line": line}));
    }

    /// Open what a print job made. A refusal goes into its log.
    fn reveal(&self, target: &str) {
        if let Err(problem) = backends::reveal(target) {
            self.log("cards", &format!("Konnte {target} nicht öffnen: {problem:#}"));
        }
    }

    async fn finish_cards(self: &Arc<Self>, code: i32) {
        self.hub.emit(json!({"t": "cards.done", "code": code}));
        self.jobs().cards = false;
        self.rescan().await;
        self.hub.state_changed();
    }

    /// Run `funkuino cards …` with its output in the log.
    pub async fn run_cards(self: Arc<Self>, args: Vec<String>) {
        let studio = self.clone();
        let result = spawn_blocking(move || studio.cards_command(&args)).await;
        let code = match result.map_err(anyhow::Error::from).and_then(|result| result) {
            Ok(code) => code,
            Err(err) => {
                self.log("cards", &format!("FEHLER: {err:#}"));
                -1
            }
        };
        self.finish_cards(code).await;
    }

    fn cards_command(&self, args: &[String]) -> Result<i32> {
        // Only a run this job adds is shown: "nothing new" and --undo add none,
        // and last week's order page must not pop up again.
        let runs_before = PrintState::load().runs.len();
        let (reader, writer) = std::io::pipe()?;
        let mut command = Command::new(paths::own_binary());
        command
            .arg("cards")
            .args(args)
            .current_dir(paths::data_root())
            .env(paths::ENV_DATA_DIR, paths::data_root());
        let mut child = command.stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer).spawn()?;
        drop(command); // it holds the writing end, and reading ends with that
        for line in BufReader::new(reader).split(b'\n') {
            self.log("cards", String::from_utf8_lossy(&line?).trim_end());
        }
        let status = child.wait()?;
        let runs = PrintState::load().runs;
        if let Some(run) = runs.last().filter(|_| status.success() && runs.len() > runs_before) {
            self.reveal(run["url"].as_str().or(run["out"].as_str()).unwrap_or_default());
        }
        Ok(status.code().unwrap_or(-1))
    }

    /// Print the covers picked by hand. The same path the command takes, so
    /// `funkuino cards --undo` reverts it.
    pub async fn print_covers(self: Arc<Self>, rels: Vec<String>, medium: String) -> Result<Value> {
        let studio = self.clone();
        let result = spawn_blocking(move || studio.print_now(&rels, &medium)).await;
        let result = result.map_err(anyhow::Error::from).and_then(|result| result);
        if let Err(err) = &result {
            self.log("cards", &format!("FEHLER: {err:#}"));
        }
        self.finish_cards(if result.is_ok() { 0 } else { -1 }).await;
        result
    }

    fn print_now(&self, rels: &[String], medium: &str) -> Result<Value> {
        let covers: Vec<PathBuf> = rels.iter().map(|rel| files::locate(&paths::covers_dir(), rel)).collect();
        for cover in &covers {
            ensure!(cover.is_file(), "Cover fehlt: {}", cover.display());
            cards::relative_cover(cover).context("Cover liegt nicht in card-covers/")?;
        }
        let _turn = cards::claim_printing()?;
        let backend = backends::load(medium)?;
        let args = backends::default_args(backend.as_ref());
        let artifact = backend.emit(&covers, &args, &|line| self.log("cards", line))?;
        let mut state = PrintState::load();
        if let Some(warning) = state.load_status.warning("Der Druckverlauf") {
            self.log("cards", &format!("WARNUNG: {warning}"));
        }
        let marked = cards::record_run(&mut state, &covers, &artifact)?;
        if marked < covers.len() {
            self.log("cards", &format!("{} Cover nicht gedruckt; sie bleiben neu.", covers.len() - marked));
        }
        self.reveal(&artifact.open);
        Ok(json!({"ok": true, "out": artifact.open, "cards": marked, "backend": medium}))
    }
}
