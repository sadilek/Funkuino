//! Which print medium Studio uses, and whether it may.
//!
//! A medium that sends covers to somebody else's server has a notice, and is
//! usable only once the user accepted it in Studio (`print_consent` in
//! config.json).

use serde::Serialize;
use serde_json::Value;

use super::reply::{fail, Failure};
use crate::backends::{self, Notice};
use crate::paths;

#[derive(Serialize)]
pub struct Medium {
    pub id: String,
    pub label: String,
    pub page: bool,
    pub notice: Option<Notice>,
    pub consented: bool,
}

pub fn consents() -> Vec<String> {
    let config = paths::read_config();
    let accepted = config.get("print_consent").and_then(Value::as_array).into_iter().flatten();
    accepted.filter_map(Value::as_str).map(str::to_string).collect()
}

pub fn all() -> Vec<Medium> {
    let accepted = consents();
    let medium = |backend: Box<dyn backends::Backend>| {
        let notice = backend.notice();
        Medium {
            id: backend.id().into(),
            label: backend.label().into(),
            page: backend.has_pages(),
            consented: notice.is_none() || accepted.iter().any(|id| id == backend.id()),
            notice,
        }
    };
    backends::all().into_iter().map(medium).collect()
}

/// The stored choice, or the default if that is gone or was never accepted.
pub fn preferred(media: &[Medium]) -> String {
    let config = paths::read_config();
    let stored = config.get("print_type").and_then(Value::as_str);
    let usable = media.iter().find(|m| m.consented && Some(m.id.as_str()) == stored);
    usable.map_or(backends::DEFAULT, |m| m.id.as_str()).to_string()
}

/// A medium named in a request. An unknown one is refused rather than replaced
/// by paper: the media cost different money.
pub fn find(id: &str) -> Result<Medium, Failure> {
    all().into_iter().find(|m| m.id == id).ok_or_else(|| fail(400, format!("Unbekannter Drucker: '{id}'")))
}

/// What a print request runs on: the medium it names, else the stored one.
pub fn for_printing(requested: &str) -> Result<String, Failure> {
    let id = if requested.is_empty() { preferred(&all()) } else { requested.into() };
    if !find(&id)?.consented {
        return Err(consent_missing());
    }
    Ok(id)
}

pub fn consent_missing() -> Failure {
    fail(403, "Dieser Druckdienst muss erst bestätigt werden.").with("needsConsent", true)
}
