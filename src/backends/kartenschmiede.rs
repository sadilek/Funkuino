//! Cards from a card service: turns the covers into a *draft* order at a
//! Kartenschmiede, a small shop with a card printer. The customer reviews and
//! pays on the order's page; nothing here can spend money.
//!
//! Only the service's customer API is used, where the order's uuid is the
//! credential. The order's page is noted on the run in the print history, and
//! nowhere else.
//!
//! The server defaults to the reference deployment, on purpose: that shop is
//! where the cards come from. `--server`, `KARTENSCHMIEDE_SERVER` or
//! `kartenschmiede_server` in config.json point elsewhere. Another *kind* of
//! service would be a backend of its own.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{json, Map, Value};
use ureq::Agent;
use uuid::Uuid;

use super::{Artifact, Backend, Notice};
use crate::cards::relative_cover;
use crate::files::posix;
use crate::paths::{self, env_value};
use crate::print_state::PrintState;

const DEFAULT_SERVER: &str = "https://kartenschmiede.home.tilman.baumann.name";
const ENV_SERVER: &str = "KARTENSCHMIEDE_SERVER";
const CONFIG_KEY: &str = "kartenschmiede_server";
/// What a run in the print history says it is; a sheet has no type.
const RUN_TYPE: &str = "pvc";

pub struct Kartenschmiede;

fn server(args: Option<&ArgMatches>) -> String {
    let saved = || paths::read_config().get(CONFIG_KEY).and_then(Value::as_str).map(str::to_string);
    args.and_then(|args| args.get_one::<String>("server").cloned())
        .or_else(|| env_value(ENV_SERVER))
        .or_else(saved)
        .filter(|server| !server.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVER.into())
        .trim_end_matches('/')
        .to_string()
}

struct Shop {
    agent: Agent,
    server: String,
}

struct Reply {
    status: u16,
    text: String,
    request: String,
}

impl Reply {
    fn json(self) -> Result<Value> {
        if self.status >= 400 {
            let detail: String =
                self.text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
            let detail = if detail.is_empty() { "(no body)" } else { &detail };
            bail!("{} -> HTTP {}: {detail}", self.request, self.status);
        }
        serde_json::from_str(&self.text).context("the service answered something that is not JSON")
    }
}

impl Shop {
    fn new(server: String) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            // Refused, not followed: a redirect turns a POST into a GET, which
            // creates nothing and still looks like a success.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(Duration::from_secs(5)))
            // Adding a card renders it right away, so it takes seconds.
            .timeout_global(Some(Duration::from_secs(120)));
        Shop { agent: config.build().into(), server }
    }

    fn call(&self, method: &str, path: &str, body: Option<(&str, Vec<u8>)>) -> Result<Reply> {
        let url = format!("{}{path}", self.server);
        let result = match body {
            None => self.agent.get(&url).call(),
            Some((content_type, data)) => self.agent.post(&url).content_type(content_type).send(&data),
        };
        let mut response = result.map_err(|err| anyhow::anyhow!("{} not reachable ({err})", self.server))?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let target =
                response.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or("somewhere else");
            bail!(
                "{} redirects to {target} — use that address instead (--server, or {ENV_SERVER}); a redirect drops \
                 the method and the path, so an order sent through it would create nothing",
                self.server
            );
        }
        Ok(Reply { status, text: response.body_mut().read_to_string()?, request: format!("{method} {path}") })
    }

    fn config(&self) -> Result<Value> {
        self.call("GET", "/api/shop/config", None)?.json()
    }

    /// Create an order under an id of our choosing; false if it exists already,
    /// which is how `--uuid` adds to an earlier one.
    fn create_order(&self, order: &str) -> Result<bool> {
        let body = json!({"uuid": order}).to_string().into_bytes();
        let reply = self.call("POST", "/api/prefixes", Some(("application/json", body)))?;
        if reply.status == 409 {
            return Ok(false);
        }
        if reply.status >= 400 {
            reply.json()?;
        }
        Ok(true)
    }

    /// The names of the cards in an order; one nobody has written yet is empty.
    fn card_names(&self, order: &str) -> Result<Vec<String>> {
        let reply = self.call("GET", &format!("/api/prefixes/{order}/cards"), None)?;
        if reply.status == 404 {
            return Ok(Vec::new());
        }
        let cards = reply.json()?;
        let cards = cards["cards"].as_array().into_iter().flatten();
        Ok(cards.map(|card| card["name"].as_str().unwrap_or_default().to_string()).collect())
    }

    /// Add one single-sided card: the image as it is on disk, plus its name. The
    /// service fits it to the card.
    fn add_card(&self, order: &str, name: &str, image: &[u8]) -> Result<()> {
        let boundary = format!("funkuino-{}", Uuid::new_v4().simple());
        let mut body = Vec::new();
        for (field, value) in [("name", name), ("back", "none")] {
            let part = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n"
            );
            body.extend_from_slice(part.as_bytes());
        }
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"card.jpg\"\r\n\
             Content-Type: image/jpeg\r\n\r\n"
        );
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(image);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let content_type = format!("multipart/form-data; boundary={boundary}");
        self.call("POST", &format!("/api/prefixes/{order}/cards"), Some((&content_type, body)))?.json()?;
        Ok(())
    }
}

/// What the shop charges and whether it can deliver.
fn shop_summary(config: &Value) -> String {
    let euros = |cents: &Value| cents.as_i64().map_or("?".into(), |c| format!("{:.2}", c as f64 / 100.0));
    let or = |value: &Value, default: &str| value.as_str().unwrap_or(default).to_string();
    let enabled = config["enabled"].as_bool().unwrap_or(false);
    let mut lines = vec![format!(
        "payment: {}  currency: {}",
        if enabled { "enabled" } else { "disabled" },
        or(&config["currency"], "?")
    )];
    for price in config["prices"].as_array().into_iter().flatten().filter(|p| p.is_object()) {
        let stock = if price["available"].as_bool().unwrap_or(false) { "in stock" } else { "NOT in stock" };
        lines.push(format!(
            "{}: {} per {} ({stock})",
            or(&price["ribbon"], "?"),
            euros(&price["price_cents"]),
            or(&price["unit"], "card")
        ));
    }
    if config["shipping_cents"].is_i64() {
        let countries: Vec<&str> =
            config["countries"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let to = if countries.is_empty() { String::new() } else { format!(", to {}", countries.join(", ")) };
        lines.push(format!("shipping: {}{to}", euros(&config["shipping_cents"])));
    }
    lines.join("\n")
}

/// The uuid an order's page ends in (`…/p/<uuid>`).
fn order_id(url: &str) -> &str {
    url.trim_end_matches('/').rsplit('/').next().unwrap_or_default()
}

struct Order {
    id: String,
    url: String,
    at: String,
    covers: BTreeSet<String>,
}

/// The orders the print history remembers, newest first. Runs are merged by
/// uuid, not by address: one order reached through two addresses is one order,
/// and the newest address is the one to open.
fn orders(state: &PrintState) -> Vec<Order> {
    let mut orders: Vec<Order> = Vec::new();
    for run in &state.runs {
        let Some(url) = run["url"].as_str() else { continue };
        let id = order_id(url);
        let index = orders.iter().position(|order| order.id == id).unwrap_or_else(|| {
            orders.push(Order {
                id: id.into(),
                url: String::new(),
                at: String::new(),
                covers: BTreeSet::new(),
            });
            orders.len() - 1
        });
        let order = &mut orders[index];
        order.url = url.into();
        order.at = run["at"].as_str().unwrap_or(&order.at).into();
        order.covers.extend(run["changes"].as_object().into_iter().flatten().map(|(cover, _)| cover.clone()));
    }
    orders.sort_by(|a, b| b.at.cmp(&a.at));
    orders
}

impl Backend for Kartenschmiede {
    fn id(&self) -> &str {
        "kartenschmiede"
    }

    fn label(&self) -> &str {
        "Kartenschmiede (RFID-Karte)"
    }

    fn notice(&self) -> Option<Notice> {
        let url = server(None);
        let host = url.split_once("://").map_or(url.as_str(), |(_, host)| host).to_string();
        Some(Notice {
            title: "Kartenschmiede: ein Dienst außerhalb von Funkuino".into(),
            text: vec![
                "Kartenschmiede ist ein kleiner Kartendruck-Dienst eines unabhängigen Betreibers, nicht Teil von \
                 Funkuino. Er druckt eure Cover auf Plastik-RFID-Karten und schickt sie euch zu; bestellt und \
                 bezahlt wird auf seiner eigenen Bestellseite."
                    .into(),
                format!(
                    "Beim Bestellen schickt Funkuino die ausgewählten Cover-Bilder und ihre Namen (Ordner und Titel \
                     aus eurer Bibliothek) an den Server {host}. Was dort mit den Daten geschieht, bestimmt sein \
                     Betreiber."
                ),
            ],
            link_text: host,
            url,
        })
    }

    fn add_flags(&self, command: clap::Command) -> clap::Command {
        command.args([
            Arg::new("uuid").long("uuid").help("Add to this order instead of creating a new one"),
            Arg::new("server").long("server").value_name("URL").help(format!(
                "Base URL of the card service (default: ${ENV_SERVER} or \"{CONFIG_KEY}\" in config.json, else \
                 {DEFAULT_SERVER})"
            )),
            Arg::new("list")
                .long("list")
                .action(ArgAction::SetTrue)
                .help("List the orders the print history remembers and exit"),
            Arg::new("forget").long("forget").value_name("UUID").help(
                "Drop UUID's order page from the print history and exit (the order itself and its covers are \
                 untouched)",
            ),
        ])
    }

    fn preflight(&self, args: &ArgMatches, state: &mut PrintState) -> Result<bool> {
        let history = PrintState::path();
        let history = history.display();
        if let Some(wanted) = args.get_one::<String>("forget") {
            let mut dropped = 0;
            for run in state.runs.iter_mut().filter_map(Value::as_object_mut) {
                let url = run.get("url").and_then(Value::as_str);
                if url.is_some_and(|url| order_id(url).eq_ignore_ascii_case(wanted.trim())) {
                    run.shift_remove("url");
                    run.shift_remove("type");
                    dropped += 1;
                }
            }
            ensure!(dropped > 0, "no order page for {wanted} in the print history ({history}) — see --list.");
            state.save()?;
            out!(
                "Forgot the order page {wanted} in {dropped} print run(s). The order itself is untouched, and its \
                 covers stay printed."
            );
            return Ok(true);
        }
        if !args.get_flag("list") {
            return Ok(false);
        }
        let orders = orders(state);
        if orders.is_empty() {
            out!("No orders in the print history ({history}).");
            return Ok(true);
        }
        out!("{} order(s) in the print history ({history}):", orders.len());
        for order in orders {
            out!("  {}  {} cover(s)  {}", order.at, order.covers.len(), order.id);
            out!("      {}", order.url);
        }
        Ok(true)
    }

    fn describe(&self, _covers: &[PathBuf], args: &ArgMatches) -> Result<Option<String>> {
        let server = server(Some(args));
        let summary = shop_summary(&Shop::new(server.clone()).config()?);
        Ok(Some(format!(
            "{server}\n{summary}\nCard face: the cover image as it is on disk, untouched — the service fits and \
             renders it (no trim, no crop)."
        )))
    }

    fn emit(&self, covers: &[PathBuf], args: &ArgMatches, log: &dyn Fn(&str)) -> Result<Artifact> {
        let order = match args.get_one::<String>("uuid") {
            Some(id) => {
                ensure!(Uuid::parse_str(id).is_ok(), "--uuid wants a uuid, not '{id}'.");
                id.clone()
            }
            None => Uuid::new_v4().to_string(),
        };
        let shop = Shop::new(server(Some(args)));
        let created = shop.create_order(&order)?;
        log(&format!(
            "\n{}: order {order} ({}).",
            shop.server,
            if created { "created" } else { "already existed" }
        ));

        // Every card costs money, so a second run must not add one twice.
        let present = shop.card_names(&order)?;
        let (mut placed, mut failed) = (Vec::new(), Vec::new());
        for cover in covers {
            let rel = relative_cover(cover)?;
            // Without `.jpg`: this is what a person reads on the order page.
            let name = posix(&Path::new(&rel).with_extension(""));
            if present.contains(&name) {
                log(&format!("  in the order already: {rel}"));
            } else if let Err(err) =
                fs::read(cover).map_err(Into::into).and_then(|image| shop.add_card(&order, &name, &image))
            {
                log(&format!("  FAILED  {rel}: {err:#}"));
                failed.push(rel);
                continue;
            } else {
                log(&format!("  card    {rel}"));
            }
            placed.push(cover.clone());
        }
        ensure!(!placed.is_empty(), "nothing was added to the order; {} cover(s) failed.", failed.len());

        let url = format!("{}/p/{order}", shop.server);
        let total = shop.card_names(&order).map_or(placed.len(), |cards| cards.len());
        log(&format!("\nOrder has {total} card(s)."));
        if !failed.is_empty() {
            log(&format!(
                "NOTE: {} cover(s) failed; they still count as new: {}",
                failed.len(),
                failed.join(", ")
            ));
        }
        log(&format!("\nReview and pay here: {url}"));
        Ok(Artifact {
            run: Map::from_iter([("type".into(), RUN_TYPE.into()), ("url".into(), url.clone().into())]),
            open: url,
            placed: Some(placed),
        })
    }
}
