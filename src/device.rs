//! Talking to an ESPuino over the HTTP API its own web interface uses
//! (`http://<host>/swagger`), plus which boxes are set up.
//!
//! Quirks this module works around, all learnt the hard way (CLAUDE.md has the
//! full story):
//!
//! * mDNS is slow, and the server closes every connection, so each request
//!   would pay ~5 s for `espuino.local`. The name is resolved **once**.
//! * One storage operation at a time. Uploads are strictly sequential, and a
//!   download is never left half read: that wedges the SD writer.
//! * There is no cheap way to learn a remote file's size, hence the manifest in
//!   `sync_state`.
//! * FTP is useless here (it cannot list), so it is not used.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use ureq::http::Response;
use ureq::{Agent, Body, SendBody};

use crate::files::{join_remote, nfc};
use crate::paths::{self, env_value};

pub const DEFAULT_HOST: &str = "espuino.local";
pub const DEFAULT_REMOTE_ROOT: &str = "/";
const HTTP_PORT: u16 = 80;

/// Control command (firmware `src/values.h`), sent as
/// `{"controls":{"action":<code>}}` over the websocket.
pub const CMD_STOP: u32 = 182;

const TIMEOUT: Duration = Duration::from_secs(15);
/// The slowest upload still considered alive.
const MIN_UPLOAD_RATE: u64 = 40 * 1024;
const UPLOAD_ATTEMPTS: u32 = 3;

// --- which boxes are set up --------------------------------------------------

/// One configured ESPuino. Several can share a library (one box per child).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub host: String,
}

impl Device {
    /// The single device of an installation that only has the older `host` key.
    pub fn unnamed(host: &str) -> Self {
        Device { id: "default".into(), name: String::new(), host: host.into() }
    }

    /// What people call it: its name, else its address.
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.host
        } else {
            &self.name
        }
    }
}

fn text<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The configured devices, never empty. Malformed entries are skipped.
pub fn saved_devices(config: &Map<String, Value>) -> Vec<Device> {
    let mut devices: Vec<Device> = Vec::new();
    for entry in config.get("devices").and_then(Value::as_array).into_iter().flatten() {
        let Some(entry) = entry.as_object() else { continue };
        let (Some(id), Some(host)) = (text(entry, "id"), text(entry, "host")) else { continue };
        if devices.iter().all(|d| d.id != id) {
            let name = text(entry, "name").unwrap_or_default().trim().to_string();
            devices.push(Device { id: id.into(), name, host: host.into() });
        }
    }
    if devices.is_empty() {
        devices.push(Device::unnamed(text(config, "host").unwrap_or(DEFAULT_HOST)));
    }
    devices
}

/// The device Studio's switcher points at; the first if unset or gone.
pub fn active_device(config: &Map<String, Value>) -> Device {
    let devices = saved_devices(config);
    let wanted = text(config, "active_device");
    devices.iter().find(|d| Some(d.id.as_str()) == wanted).unwrap_or(&devices[0]).clone()
}

/// A saved device by id or (ignoring case) name.
pub fn find_device(key: &str, config: &Map<String, Value>) -> Option<Device> {
    let devices = saved_devices(config);
    devices
        .iter()
        .find(|d| d.id == key)
        .or_else(|| devices.iter().find(|d| d.name.to_lowercase() == key.to_lowercase()))
        .cloned()
}

// --- settings ----------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub local_dir: PathBuf,
    pub remote_root: String,
    pub http_user: Option<String>,
    pub http_password: Option<String>,
}

impl Config {
    /// Saved settings, overlaid with `ESPUINO_*` environment variables.
    ///
    /// The saved ones are what Studio's settings dialog writes, so every
    /// command talks to the box set up there. `device` picks another by id or
    /// name, and then beats `ESPUINO_HOST`.
    pub fn load(device: Option<&str>) -> Result<Self> {
        let config = paths::read_config();
        let host = match device {
            Some(key) => {
                find_device(key, &config)
                    .with_context(|| format!("Kein Gerät namens '{key}' eingerichtet."))?
                    .host
            }
            None => env_value("ESPUINO_HOST").unwrap_or_else(|| active_device(&config).host),
        };
        let saved = |key: &str| text(&config, key).map(str::to_string);
        Ok(Config {
            host,
            local_dir: env_value("ESPUINO_LOCAL_DIR").map_or_else(paths::library_dir, PathBuf::from),
            remote_root: env_value("ESPUINO_REMOTE_ROOT")
                .or_else(|| saved("remote_root"))
                .unwrap_or_else(|| DEFAULT_REMOTE_ROOT.into()),
            http_user: env_value("ESPUINO_HTTP_USER").or_else(|| saved("http_user")),
            http_password: env_value("ESPUINO_HTTP_PASSWORD")
                .or_else(|| paths::credential("ESPUINO_HTTP_PASSWORD")),
        })
    }
}

/// `name:port` -> (name, port); a bare name or an IPv6 address keeps port 80.
/// A port lets a box sit behind a port forward, or be a simulated one.
pub fn split_host(host: &str) -> (&str, u16) {
    host.split_once(':')
        .filter(|(name, _)| !name.is_empty())
        .and_then(|(name, port)| Some((name, port.parse().ok()?)))
        .unwrap_or((host, HTTP_PORT))
}

/// `http`-less base address with the name already resolved to an IPv4 address,
/// or unchanged when that fails (the request then reports why).
pub fn resolve_address(host: &str) -> String {
    let (name, port) = split_host(host);
    let address = (name, port).to_socket_addrs().ok().and_then(|mut found| found.find(|a| a.is_ipv4()));
    address.map_or_else(|| format!("{name}:{port}"), |a| a.to_string())
}

// --- errors ------------------------------------------------------------------

#[derive(Debug)]
pub enum DeviceError {
    /// Nothing answered. The text says why, as far as the system tells.
    Unreachable(String),
    /// The box answered with an error status.
    Status {
        request: String,
        code: u16,
    },
    Other(String),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            DeviceError::Unreachable(reason) => write!(f, "{reason}"),
            DeviceError::Status { request, code } => write!(f, "HTTP {code} ({request})"),
            DeviceError::Other(text) => write!(f, "{text}"),
        }
    }
}

impl std::error::Error for DeviceError {}

/// Did this fail because the box could not be reached at all?
pub fn is_unreachable(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref(), Some(DeviceError::Unreachable(_)))
}

/// A short, human answer to "why is this box offline?".
pub fn describe_io_error(err: &io::Error) -> String {
    let Some(code) = err.raw_os_error() else {
        let text = err.to_string();
        // How std reports a failed name lookup.
        if let Some(reason) = text.strip_prefix("failed to lookup address information: ") {
            return format!("Name nicht auflösbar ({reason})");
        }
        return match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                "keine Antwort (Zeitüberschreitung)".into()
            }
            _ => text,
        };
    };
    let full = err.to_string();
    let plain = full.split(" (os error").next().unwrap_or(&full).to_string();
    // Measured: a box that is off answers "Host is down" (64). "No route to
    // host" (65) for a LAN address is macOS's Local Network block, which spares
    // ping and curl and once hit a terminal tab older than an iTerm update.
    if cfg!(target_os = "macos") && code == 65 {
        return format!(
            "{plain} — macOS blockiert das lokale Netz für diesen Prozess. Studio aus einem neuen \
             Terminalfenster starten oder die Freigabe „Lokales Netzwerk“ prüfen"
        );
    }
    plain
}

impl From<ureq::Error> for DeviceError {
    fn from(err: ureq::Error) -> Self {
        match err {
            ureq::Error::Io(io) => DeviceError::Unreachable(describe_io_error(&io)),
            ureq::Error::Timeout(_) => DeviceError::Unreachable("keine Antwort (Zeitüberschreitung)".into()),
            ureq::Error::HostNotFound => DeviceError::Unreachable("Name nicht auflösbar".into()),
            ureq::Error::ConnectionFailed => DeviceError::Unreachable("Verbindung fehlgeschlagen".into()),
            other => DeviceError::Other(other.to_string()),
        }
    }
}

type Reply = Result<Response<Body>, DeviceError>;

// --- the client --------------------------------------------------------------

/// A blocking client for one box. Callers must not run two storage operations
/// at once.
pub struct Client {
    agent: Agent,
    address: String,
    authorization: Option<String>,
}

/// Counts what the HTTP layer reads out of the request body.
struct ProgressReader<'a> {
    data: io::Take<File>,
    sent: u64,
    progress: &'a dyn Fn(u64),
}

impl Read for ProgressReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.data.read(buf)?;
        if n > 0 {
            self.sent += n as u64;
            (self.progress)(self.sent);
        }
        Ok(n)
    }
}

fn basic_auth(user: &str, password: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::from("Basic ");
    for chunk in format!("{user}:{password}").as_bytes().chunks(3) {
        let bits = chunk.iter().fold(0u32, |acc, b| acc << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(bits >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Client {
    /// Resolves the name, which can take seconds.
    pub fn new(cfg: &Config) -> Self {
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into();
        Client {
            agent,
            address: resolve_address(&cfg.host),
            authorization: cfg
                .http_user
                .as_ref()
                .map(|user| basic_auth(user, cfg.http_password.as_deref().unwrap_or_default())),
        }
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        json: Option<&Value>,
        timeout: Duration,
    ) -> Reply {
        let mut request = ureq::http::Request::builder().method(method).uri(self.url(path, query));
        if let Some(auth) = &self.authorization {
            request = request.header("Authorization", auth);
        }
        let body = match json {
            Some(value) => {
                request = request.header("Content-Type", "application/json");
                value.to_string()
            }
            None => String::new(),
        };
        let request = request.body(body).map_err(|e| DeviceError::Other(e.to_string()))?;
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(Some(timeout))
            .allow_non_standard_methods(true)
            .build();
        Ok(self.agent.run(request)?)
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> String {
        let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={}", percent_encode(v))).collect();
        let mark = if query.is_empty() { "" } else { "?" };
        format!("http://{}{path}{mark}{}", self.address, query.join("&"))
    }

    fn checked(request: &str, reply: Reply) -> Reply {
        let reply = reply?;
        match reply.status().as_u16() {
            code if code >= 400 => Err(DeviceError::Status { request: request.into(), code }),
            _ => Ok(reply),
        }
    }

    fn read_json(reply: Response<Body>) -> Result<Value, DeviceError> {
        Ok(reply.into_body().read_json()?)
    }

    /// Device, software and hardware details; `wifi.macAddress` identifies it.
    pub fn info(&self) -> Result<Value> {
        self.info_within(TIMEOUT)
    }

    pub fn info_within(&self, timeout: Duration) -> Result<Value> {
        let reply = Self::checked("GET /info", self.call("GET", "/info", &[], None, timeout))?;
        Ok(Self::read_json(reply)?)
    }

    /// A directory's entries as (name, is_dir). One that does not exist yet
    /// comes back as 404 or 501, which means empty.
    pub fn list_dir(&self, path: &str) -> Result<Vec<(String, bool)>> {
        let reply = self.call("GET", "/explorer", &[("path", path)], None, TIMEOUT)?;
        if matches!(reply.status().as_u16(), 404 | 501) {
            // The top always exists, unless the box has lost its card. Calling
            // that empty would send the whole library.
            anyhow::ensure!(path != "/", "Der ESPuino kann seine SD-Karte nicht lesen.");
            return Ok(Vec::new());
        }
        let listing = Self::read_json(Self::checked("GET /explorer", Ok(reply))?)?;
        Ok(listing
            .as_array()
            .into_iter()
            .flatten()
            // The first element is a marker: {"name":"/","root":"sd"}.
            .filter(|entry| entry.get("root").is_none())
            .filter_map(|entry| {
                let name = entry["name"].as_str().filter(|n| !["", "/", ".", ".."].contains(n))?;
                Some((name.to_string(), entry["dir"].as_bool().unwrap_or(false)))
            })
            .collect())
    }

    /// Every remote path under `root`, as (files, dirs).
    pub fn remote_index(&self, root: &str) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
        let (mut files, mut dirs) = (BTreeSet::new(), BTreeSet::new());
        let mut open = vec![join_remote(root, [""; 0])];
        while let Some(dir) = open.pop() {
            for (name, is_dir) in self.list_dir(&dir)? {
                let path = join_remote(&dir, [name]);
                if is_dir {
                    // Two folders may differ only in how an accent is written
                    // and are one here; listing it twice costs the box time.
                    if dirs.insert(path.clone()) {
                        open.push(path);
                    }
                } else {
                    files.insert(path);
                }
            }
        }
        Ok((files, dirs))
    }

    /// Upload one file; parent folders are created by the box. `progress` gets
    /// the bytes sent so far.
    ///
    /// The box writes to its card more slowly than the network delivers, so
    /// sending a large body blocks. A short fixed timeout would cut it off and
    /// leave a truncated file, hence one scaled to the size.
    pub fn upload(&self, local: &Path, remote: &str, progress: &dyn Fn(u64)) -> Result<()> {
        let mut attempt = 1;
        loop {
            let file = File::open(local).with_context(|| format!("cannot read {}", local.display()))?;
            let size = file.metadata()?.len();
            let timeout = TIMEOUT.max(Duration::from_secs(size / MIN_UPLOAD_RATE)) + TIMEOUT;
            // Never more than announced, should the file still be growing.
            let mut body = ProgressReader { data: file.take(size), sent: 0, progress };
            let mut request = self
                .agent
                .post(self.url("/explorer", &[("path", remote)]))
                .config()
                .timeout_global(Some(timeout))
                .build()
                // Without this type the box answers 200 and drops the body.
                .header("Content-Type", "application/octet-stream")
                // Explicit, so the body is not sent chunked.
                .header("Content-Length", size.to_string());
            if let Some(auth) = &self.authorization {
                request = request.header("Authorization", auth);
            }
            let reply = request.send(SendBody::from_reader(&mut body)).map_err(DeviceError::from);
            match Self::checked("POST /explorer", reply) {
                Ok(_) => return Ok(()),
                // The box resets a connection now and then; a second upload
                // simply overwrites.
                Err(DeviceError::Unreachable(_)) if attempt < UPLOAD_ATTEMPTS => {
                    attempt += 1;
                    thread::sleep(Duration::from_millis(1500));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Delete a file or a whole directory. The firmware stops playback first.
    pub fn delete(&self, path: &str) -> Result<()> {
        Self::checked(
            "DELETE /explorer",
            self.call("DELETE", "/explorer", &[("path", path)], None, TIMEOUT),
        )?;
        Ok(())
    }

    pub fn play(&self, path: &str, play_mode: u32) -> Result<()> {
        let query = [("path", path), ("playmode", &play_mode.to_string())];
        Self::checked("POST /exploreraudio", self.call("POST", "/exploreraudio", &query, None, TIMEOUT))?;
        Ok(())
    }

    /// The box's card table, as raw entries. Anything but a list is a failure:
    /// taken for an empty table, it would have every card stored again, which
    /// resets their saved play positions.
    pub fn cards(&self) -> Result<Vec<Value>> {
        let reply = Self::checked("GET /rfid", self.call("GET", "/rfid", &[], None, TIMEOUT))?;
        match Self::read_json(reply)? {
            Value::Array(items) => Ok(items),
            _ => bail!("Der ESPuino hat keine Kartenliste geliefert."),
        }
    }

    /// Store one card. This also resets its saved play position.
    pub fn set_card(&self, entry: &Value) -> Result<()> {
        Self::checked("POST /rfid", self.call("POST", "/rfid", &[], Some(entry), TIMEOUT))?;
        Ok(())
    }

    pub fn delete_card(&self, tag: &str) -> Result<()> {
        Self::checked("DELETE /rfid", self.call("DELETE", "/rfid", &[("id", tag)], None, TIMEOUT))?;
        Ok(())
    }
}

/// A card's id as the 12 digits it has, also where a box sends it as a number.
pub fn card_tag(id: &Value) -> Option<String> {
    let number = || id.as_u64().map(|number| format!("{number:012}"));
    id.as_str().filter(|tag| !tag.is_empty()).map(str::to_string).or_else(number)
}

/// The websocket frame that triggers a control command.
pub fn control_frame(action: u32) -> Value {
    json!({"controls": {"action": action}})
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// A device address as typed or pasted ("http://espuino.local/").
pub fn clean_host(value: &str) -> Result<String> {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    static ADDRESS: OnceLock<Regex> = OnceLock::new();
    let scheme = SCHEME.get_or_init(|| Regex::new("(?i)^https?://").unwrap());
    let address = ADDRESS.get_or_init(|| Regex::new(r"^[A-Za-z0-9.:\[\]-]+$").unwrap());
    let host = scheme.replace(value.trim(), "").trim_end_matches('/').to_string();
    anyhow::ensure!(!host.is_empty(), "Jedes Gerät braucht eine Adresse.");
    anyhow::ensure!(
        address.is_match(&host),
        "Die Geräteadresse ist ein Name wie espuino.local oder eine IP-Adresse."
    );
    Ok(nfc(&host))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn hosts_may_carry_a_port() {
        assert_eq!(split_host("espuino.local"), ("espuino.local", 80));
        assert_eq!(split_host("127.0.0.1:8181"), ("127.0.0.1", 8181));
        assert_eq!(split_host("fe80::1"), ("fe80::1", 80));
    }

    #[test]
    fn devices_fall_back_to_the_single_host() {
        assert_eq!(saved_devices(&config(json!({})))[0].host, DEFAULT_HOST);
        assert_eq!(saved_devices(&config(json!({"host": "10.0.0.5", "devices": "x"})))[0].host, "10.0.0.5");
        let two = config(json!({
            "devices": [{"id": "a", "name": " Kim ", "host": "h1"}, {"id": "a", "host": "h2"},
                        {"id": "b", "name": "Alex", "host": "h3"}, {"host": "h4"}, 5],
            "active_device": "b",
        }));
        assert_eq!(saved_devices(&two).len(), 2);
        assert_eq!(saved_devices(&two)[0].name, "Kim");
        assert_eq!(active_device(&two).host, "h3");
        assert_eq!(find_device("KIM", &two).unwrap().id, "a");
        assert!(find_device("nobody", &two).is_none());
    }

    #[test]
    fn card_ids_are_text() {
        assert_eq!(card_tag(&json!("012345678901")).unwrap(), "012345678901");
        assert_eq!(card_tag(&json!(12345678901_u64)).unwrap(), "012345678901");
        assert!(card_tag(&json!("")).is_none() && card_tag(&Value::Null).is_none());
    }

    #[test]
    fn basic_auth_is_base64() {
        assert_eq!(basic_auth("esp32", "esp32"), "Basic ZXNwMzI6ZXNwMzI=");
        assert_eq!(basic_auth("a", ""), "Basic YTo=");
        assert_eq!(basic_auth("Aladdin", "open sesame"), "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
    }

    #[test]
    fn pasted_addresses_are_cleaned() {
        assert_eq!(clean_host(" HTTP://espuino.local/ ").unwrap(), "espuino.local");
        assert!(clean_host("  ").is_err());
        assert!(clean_host("a b").is_err());
    }
}
