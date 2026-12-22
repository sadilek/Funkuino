//! What handlers answer with, and how they read a request.

use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

/// An error the page shows: `{"error": …}` plus whatever else it needs.
#[derive(Debug)]
pub struct Failure {
    status: StatusCode,
    body: Value,
}

pub type Reply = Result<Json<Value>, Failure>;

pub fn fail(status: u16, message: impl Into<String>) -> Failure {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    Failure { status, body: json!({"error": message.into()}) }
}

pub fn not_found() -> Failure {
    fail(404, "Nicht gefunden")
}

impl Failure {
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.body[key] = value.into();
        self
    }
}

impl From<anyhow::Error> for Failure {
    fn from(err: anyhow::Error) -> Self {
        fail(500, format!("{err:#}"))
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

/// A request's JSON object. No body at all reads as an empty one, but a broken
/// one is refused: without its `dryRun` a preview would become a real sync.
pub struct Body(pub Map<String, Value>);

impl<S: Send + Sync> FromRequest<S> for Body {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Response> {
        let bytes = Bytes::from_request(request, state).await.map_err(IntoResponse::into_response)?;
        if bytes.is_empty() {
            return Ok(Body(Map::new()));
        }
        let object = serde_json::from_slice(&bytes).map(Body);
        object.map_err(|_| fail(400, "Die Anfrage ist kein JSON-Objekt").into_response())
    }
}

impl Body {
    /// A trimmed string; empty when missing.
    pub fn text(&self, key: &str) -> &str {
        self.0.get(key).and_then(Value::as_str).unwrap_or_default().trim()
    }

    /// False when missing; anything but true or false is refused.
    pub fn flag(&self, key: &str) -> Result<bool, Failure> {
        match self.get(key) {
            None => Ok(false),
            Some(value) => value.as_bool().ok_or_else(|| fail(400, format!("{key} muss true/false sein"))),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|value| !value.is_null())
    }
}
