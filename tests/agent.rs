//! The agent, with a stand-in for the Claude Code CLI that speaks its protocol.
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use common::{wait_until, Lab, Studio};
use serde_json::{json, Value};

/// Answers the handshake. A message with "sync" in it makes it ask for
/// permission first, "die" makes it crash.
const CLAUDE: &str = r#"#!/bin/sh
echo "$@" >> "$FUNKUINO_CONFIG_DIR/claude-args"
if [ -e "$FUNKUINO_CONFIG_DIR/slow" ]; then exec sleep 20; fi
field() { printf '%s' "$1" | sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p"; }
say() { printf '%s\n' "$1"; }
finish() {
  say "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"$1\"}]}}"
  say '{"type":"result","is_error":false,"num_turns":1,"total_cost_usd":0,"session_id":"s1"}'
}
while read -r line; do
  case "$line" in
    *'"control_request"'*)
      say "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$(field "$line" request_id)\",\"response\":{}}}" ;;
    *'"behavior":"allow"'*) finish erlaubt ;;
    *'"behavior":"deny"'*) finish abgelehnt ;;
    *'"type":"user"'*die*) echo "out of coffee" >&2; exit 3 ;;
    *'"type":"user"'*sync*)
      say '{"type":"control_request","request_id":"p1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"funkuino sync"}}}' ;;
    *'"type":"user"'*) finish hallo ;;
  esac
done
"#;

fn studio(lab: &Lab) -> Studio {
    let bin = lab.config().join("bin");
    if !bin.exists() {
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join("claude"), CLAUDE).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(lab.config().join("credentials.env"), "SDK_TOKEN=not-a-token\n").unwrap();
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    lab.studio_with(|command| {
        command.env("PATH", path);
    })
}

fn event(studio: &mut Studio, kind: &str) -> Value {
    studio.event(kind, |e| e["t"] == "agent.event" && e["event"]["k"] == kind)["event"].clone()
}

fn chat(studio: &Studio, text: &str) -> String {
    let (status, reply) = studio.post("/api/agent/sessions", json!({"kind": "chat", "text": text}));
    assert_eq!(status, 200, "{reply}");
    format!("/api/agent/sessions/{}", reply["id"].as_str().unwrap())
}

#[test]
fn a_sync_needs_a_click() {
    let lab = Lab::new(&[]);
    let mut studio = studio(&lab);
    let session = chat(&studio, "sync bitte");
    for (allow, outcome) in [(true, "erlaubt"), (false, "abgelehnt")] {
        let card = event(&mut studio, "permission");
        let answer = json!({"requestId": card["requestId"], "allow": allow});
        assert_eq!(studio.post(&format!("{session}/permission"), answer.clone()).0, 200);
        assert_eq!(event(&mut studio, "text")["text"], outcome);
        assert_eq!(studio.post(&format!("{session}/permission"), answer).0, 409, "answered already");
        studio.post(&format!("{session}/message"), json!({"text": "sync nochmal"}));
    }
}

#[test]
fn a_session_survives_a_crash_of_the_cli_and_a_restart() {
    let lab = Lab::new(&[]);
    let session = {
        let mut studio = studio(&lab);
        let session = chat(&studio, "die");
        let error = event(&mut studio, "result")["error"].to_string();
        assert!(error.contains("out of coffee"), "{error}");
        studio.post(&format!("{session}/message"), json!({"text": "wieder da?"}));
        assert_eq!(event(&mut studio, "text")["text"], "hallo");
        studio.post(&format!("{session}/message"), json!({"text": "sync"}));
        event(&mut studio, "permission");
        studio.terminate();
        assert!(studio.process.wait().unwrap().success());
        session
    };

    let studio = studio(&lab);
    let kept = studio.get(&format!("{session}/events"));
    assert_eq!(kept["status"], "interrupted");
    let events = kept["events"].to_string();
    assert!(events.contains("hallo") && events.contains("Nicht mehr aktiv"), "{events}");
    let starts =
        || fs::read_to_string(lab.config().join("claude-args")).unwrap().matches("--output-format").count();
    let before = starts();
    studio.post(&format!("{session}/message"), json!({"text": "weiter"}));
    wait_until("the answer", || studio.get(&format!("{session}/events"))["status"] == "done");
    assert_eq!(starts(), before + 1, "the CLI runs only once there is something to do");

    let id = session.rsplit('/').next().unwrap();
    let log = lab.config().join("agent-sessions").join(format!("{id}.jsonl"));
    assert!(log.exists());
    let deleted = Studio::agent().delete(format!("http://{}{session}", studio.address)).call().unwrap();
    assert_eq!(deleted.status(), 200);
    assert!(!log.exists());
}

#[test]
fn stop_works_while_the_cli_is_still_starting() {
    let lab = Lab::new(&[]);
    fs::write(lab.config().join("slow"), "").unwrap();
    let mut studio = studio(&lab);
    let session = chat(&studio, "hallo");
    event(&mut studio, "user");
    wait_until("the CLI to start", || lab.config().join("claude-args").exists());
    assert_eq!(studio.post(&format!("{session}/interrupt"), json!({})).0, 200);
    assert_eq!(event(&mut studio, "result")["error"], "Abgebrochen");

    fs::remove_file(lab.config().join("slow")).unwrap();
    studio.post(&format!("{session}/message"), json!({"text": "jetzt"}));
    assert_eq!(event(&mut studio, "text")["text"], "hallo");
}

#[test]
fn the_token_stays_on_the_server() {
    let lab = Lab::new(&[]);
    let studio = studio(&lab);
    assert_eq!(studio.post("/api/agent/token", json!({"token": "sk-secret"})).0, 200);
    assert!(fs::read_to_string(lab.config().join("credentials.env")).unwrap().contains("sk-secret"));
    let mode = lab.config().join("credentials.env").metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "readable by its owner only");
    let seen = [studio.get("/api/state"), studio.get("/api/settings")].map(|v| v.to_string()).concat();
    assert!(!seen.contains("sk-secret") && !seen.contains("not-a-token"));
    assert_eq!(studio.post("/api/agent/token", json!({"token": ""})).0, 200);
    assert_eq!(studio.post("/api/agent/sessions", json!({"kind": "chat", "text": "x"})).0, 503);
}
