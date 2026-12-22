//! What the browser loads: the page, its script and style, and thumbnails.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use tokio::task::spawn_blocking;

use super::reply::{not_found, Failure};
use super::{lock, Features, Studio};
use crate::files;
use crate::paths;
use crate::render::{jpeg, square_card};

const THUMBS_KEPT: usize = 200;

const INDEX: &str = "index.html";
/// The frontend: name, type, and the copy built into the program.
const ASSETS: [(&str, &str, &str); 3] = [
    (INDEX, "text/html; charset=utf-8", include_str!("../../web/index.html")),
    ("style.css", "text/css; charset=utf-8", include_str!("../../web/style.css")),
    ("app.js", "text/javascript; charset=utf-8", include_str!("../../web/app.js")),
];

/// The parts of the page an optional feature hides, as they stand in index.html.
const CARDS_ONLY: &[&str] = &[r#"<button class="tab" data-tab="karten" role="tab""#];
const AGENT_ONLY: &[&str] =
    &[r#"<button class="tab" data-tab="agent" role="tab""#, r#"<span class="lib-dl""#];

/// A checkout serves its files from disk, so an edit needs only a reload.
fn asset(name: &str) -> Option<(&'static str, Cow<'static, str>)> {
    let (_, content_type, built_in) = ASSETS.iter().find(|(asset, ..)| *asset == name)?;
    let on_disk = paths::checkout().and_then(|root| fs::read_to_string(root.join("web").join(name)).ok());
    Some((content_type, on_disk.map_or(Cow::Borrowed(*built_in), Cow::Owned)))
}

fn version(text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Names the frontend as it is served now. The page carries the one it was
/// loaded with and reloads itself when /api/state names another.
pub fn frontend_version() -> String {
    version(&ASSETS.iter().filter_map(|(name, ..)| asset(name)).map(|(_, text)| text).collect::<String>())
}

/// `no-cache` means "ask every time", which the ETag makes cheap. Without it
/// browsers kept an old script for hours after an update.
fn serve(headers: &HeaderMap, content_type: &'static str, body: String) -> Response {
    let tag = format!("\"{}\"", version(&body));
    let caching = [(CACHE_CONTROL, "no-cache".to_string()), (ETAG, tag.clone())];
    if headers.get(IF_NONE_MATCH).is_some_and(|known| known.as_bytes() == tag.as_bytes()) {
        return (StatusCode::NOT_MODIFIED, caching).into_response();
    }
    (caching, [(CONTENT_TYPE, content_type)], body).into_response()
}

pub async fn index(State(studio): State<Arc<Studio>>, headers: HeaderMap) -> Result<Response, Failure> {
    let (content_type, html) = asset(INDEX).ok_or_else(not_found)?;
    Ok(serve(&headers, content_type, render_index(&html, studio.features())))
}

/// Hidden here rather than by the script, a switched-off part never flashes up
/// while the first state loads.
fn render_index(html: &str, features: Features) -> String {
    let mut html = html.to_string();
    for (enabled, elements) in [(features.cards, CARDS_ONLY), (features.agent, AGENT_ONLY)] {
        for element in elements.iter().filter(|_| !enabled) {
            html = html.replace(element, &format!("{element} hidden"));
        }
    }
    for (name, ..) in ASSETS.iter().filter(|(name, ..)| *name != INDEX) {
        let version = asset(name).map(|(_, text)| version(&text)).unwrap_or_default();
        html = html.replace(&format!("\"/static/{name}\""), &format!("\"/static/{name}?v={version}\""));
    }
    let meta = format!("  <meta name=\"funkuino-frontend\" content=\"{}\">\n</head>", frontend_version());
    html.replacen("</head>", &meta, 1)
}

pub async fn file(Path(name): Path<String>, headers: HeaderMap) -> Result<Response, Failure> {
    let (content_type, text) = asset(&name).ok_or_else(not_found)?;
    Ok(serve(&headers, content_type, text.into_owned()))
}

/// Rendered thumbnails by path, change time and size, the latest used last.
#[derive(Default)]
pub struct Thumbs(VecDeque<(String, Bytes)>);

impl Thumbs {
    fn get(&mut self, key: &str) -> Option<Bytes> {
        let index = self.0.iter().position(|(known, _)| known == key)?;
        let entry = self.0.remove(index)?;
        self.0.push_back(entry);
        self.0.back().map(|(_, image)| image.clone())
    }

    fn put(&mut self, key: String, image: Bytes) {
        self.0.push_back((key, image));
        if self.0.len() > THUMBS_KEPT {
            self.0.pop_front();
        }
    }
}

#[derive(Deserialize)]
pub struct ThumbQuery {
    #[serde(default)]
    rel: String,
    #[serde(default)]
    px: String,
}

pub async fn thumb(
    State(studio): State<Arc<Studio>>,
    Query(query): Query<ThumbQuery>,
) -> Result<Response, Failure> {
    let px = query.px.parse().unwrap_or(320u32).clamp(32, 1024);
    let image = spawn_blocking(move || {
        let covers = paths::covers_dir().canonicalize().ok()?;
        let cover = covers.join(&query.rel).canonicalize().ok()?;
        let meta = cover.metadata().ok().filter(|meta| meta.is_file() && cover.starts_with(&covers))?;
        let key = format!("{}|{}|{px}", query.rel, files::mtime(&meta));
        if let Some(image) = lock(&studio.thumbs).get(&key) {
            return Some(image);
        }
        let image = Bytes::from(jpeg(&square_card(&cover, px, true).ok()?, 85).ok()?);
        lock(&studio.thumbs).put(key, image.clone());
        Some(image)
    });
    let image = image.await.ok().flatten().ok_or_else(not_found)?;
    Ok(([(CONTENT_TYPE, "image/jpeg")], image).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switched_off_features_are_hidden() {
        let html = ASSETS[0].2;
        for element in CARDS_ONLY.iter().chain(AGENT_ONLY) {
            assert_eq!(html.matches(element).count(), 1, "{element}");
        }
        let hidden = |cards, agent| render_index(html, Features { cards, agent }).matches(" hidden").count();
        let base = hidden(true, true);
        assert_eq!(hidden(false, true), base + 1);
        assert_eq!(hidden(true, false), base + 2);
    }

    #[test]
    fn the_page_names_the_version_of_its_files() {
        let html = render_index(ASSETS[0].2, Features { cards: true, agent: true });
        assert!(html.contains(&format!("content=\"{}\"", frontend_version())));
        assert!(html.contains("/static/app.js?v=") && html.contains("/static/style.css?v="));
    }

    #[test]
    fn thumbnails_leave_oldest_first() {
        let mut thumbs = Thumbs::default();
        for i in 0..THUMBS_KEPT {
            thumbs.put(i.to_string(), Bytes::new());
        }
        assert!(thumbs.get("0").is_some());
        thumbs.put("new".into(), Bytes::new());
        assert!(thumbs.get("0").is_some() && thumbs.get("1").is_none());
    }
}
