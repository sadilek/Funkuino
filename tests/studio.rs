//! Studio as the browser sees it, against simulated boxes.

mod common;

use std::fs;

use common::{wait_until, Lab, Studio, ALBUM, CARD, SONG};
use serde_json::json;

fn connected(studio: &Studio, boxes: usize) {
    wait_until("all boxes to connect", || {
        let state = studio.get("/api/state");
        let online = state["devices"].as_array().unwrap().iter().filter(|d| d["reachable"] == true).count();
        online == boxes && state["rfid"]["listening"] == true
    });
}

#[test]
fn a_sync_shows_up_on_the_box_and_in_the_library() {
    let lab = Lab::new(&["Anna"]);
    let mut studio = lab.studio();
    connected(&studio, 1);
    assert_eq!(studio.unit(SONG)["sync"], "unknown", "no box was ever synced");

    let (status, reply) = studio.post("/api/units/sync", json!({"id": SONG}));
    assert_eq!((status, &reply["started"]), (200, &json!(true)));
    studio.event("unit done", |e| e["t"] == "unit.sync" && e["status"] == "done");
    assert_eq!(lab.boxes[0].contents().files.len(), 1);
    wait_until("the unit to count as synced", || studio.unit(SONG)["sync"] == "synced");

    assert_eq!(studio.post("/api/sync", json!({"delete": true})).0, 400, "deleting needs a confirmation");
    studio.post("/api/sync", json!({}));
    let done = studio.event("sync done", |e| e["t"] == "sync.done");
    assert_eq!(done["stats"]["uploaded"], 3);
    assert_eq!(lab.boxes[0].contents().files.len(), 4);
}

#[test]
fn a_box_filled_by_hand_is_asked_about_first() {
    let lab = Lab::new(&["Anna"]);
    lab.boxes[0].contents().files.insert(format!("/{SONG}"), 40_004);
    let mut studio = lab.studio();
    studio.post("/api/sync", json!({}));
    let offer = studio.event("the question", |e| e["t"] == "sync.offer");
    assert_eq!((&offer["count"], &offer["files"]), (&json!(1), &json!(4)));
    assert_eq!(lab.boxes[0].contents().files.len(), 1, "nothing is uploaded before the answer");

    wait_until("the job to end", || studio.get("/api/state")["jobs"]["sync"] == false);
    studio.post("/api/sync", json!({"adopt": true}));
    let done = studio.event("sync done", |e| e["t"] == "sync.done");
    assert_eq!((&done["stats"]["seeded"], &done["stats"]["uploaded"]), (&json!(1), &json!(3)));
}

#[test]
fn an_answer_counts_for_the_box_it_was_asked_about() {
    let lab = Lab::new(&["Anna", "Ben"]);
    lab.boxes[0].contents().files.insert(format!("/{SONG}"), 5);
    let mut studio = lab.studio();
    connected(&studio, 2);
    studio.post("/api/sync", json!({}));
    let offer = studio.event("the question", |e| e["t"] == "sync.offer")["offer"].clone();
    wait_until("the job to end", || studio.get("/api/state")["jobs"]["sync"] == false);
    assert_eq!(studio.post("/api/device/select", json!({"id": "Ben"})).0, 200);
    assert_eq!(studio.post("/api/sync", json!({"adopt": true, "offer": offer})).0, 409);
    assert!(lab.boxes[1].contents().files.is_empty());
    assert_eq!(studio.post("/api/device/select", json!({"id": "Anna"})).0, 200);
    assert_eq!(studio.post("/api/sync", json!({"adopt": true, "offer": offer})).0, 200);
}

/// Looking at a damaged manifest must not use up the warning that its entries
/// are incomplete: a file it lacks may be our own broken upload.
#[test]
fn files_are_not_offered_for_adoption_after_a_damaged_manifest() {
    let lab = Lab::new(&["Anna"]);
    assert!(lab.run(&["sync"]).ok);
    fs::write(lab.data().join("files/neu.mp3"), "a longer file").unwrap();
    assert!(lab.run(&["sync"]).ok);
    let status = lab.data().join("status");
    let names = fs::read_dir(&status).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap());
    let manifest = names.into_iter().find(|n| n.starts_with("sync-") && n.ends_with(".json")).unwrap();
    fs::write(status.join(manifest), "{").unwrap();
    lab.boxes[0].contents().files.insert("/neu.mp3".into(), 1);

    let mut studio = lab.studio();
    connected(&studio, 1);
    assert_eq!(studio.unit(SONG)["sync"], "synced", "the backup says so");
    studio.post("/api/sync", json!({}));
    studio.event("the warning", |e| e["t"] == "sync.log" && e.to_string().contains("beschädigt"));
    let end = studio.event("the end", |e| e["t"] == "sync.done" || e["t"] == "sync.offer");
    assert_eq!(end["t"], "sync.done");
    assert_eq!(lab.boxes[0].contents().files["/neu.mp3"], 13);
}

#[test]
fn an_assignment_that_cannot_be_saved_is_not_made() {
    let lab = Lab::new(&["Anna"]);
    fs::write(lab.data().join("status"), "in the way").unwrap();
    let studio = lab.studio();
    connected(&studio, 1);
    let assign = || studio.post("/api/rfid/assign", json!({"tagId": CARD, "unitId": ALBUM})).0;
    assert_eq!(assign(), 500);
    assert_eq!(studio.get("/api/rfid/assignments")["assignments"], json!([]));
    assert!(lab.boxes[0].contents().cards.is_empty());
    fs::remove_file(lab.data().join("status")).unwrap();
    assert_eq!(assign(), 200);
}

#[test]
fn a_box_whose_cards_cannot_be_read_is_asked_again() {
    let lab = Lab::new(&["Anna"]);
    lab.boxes[0].contents().refuse_cards = 1;
    let studio = lab.studio();
    connected(&studio, 1);
    let (_, reply) = studio.post("/api/rfid/assign", json!({"tagId": CARD, "unitId": ALBUM}));
    assert_eq!(reply["pending"], json!(["Anna"]));
    wait_until("the card to arrive", || lab.boxes[0].contents().cards.contains_key(CARD));
}

#[test]
fn a_broken_request_does_nothing() {
    let lab = Lab::new(&["Anna"]);
    let studio = lab.studio();
    let send = |body: &str| {
        let url = format!("http://{}/api/sync", studio.address);
        Studio::agent().post(url).send(body).unwrap().status().as_u16()
    };
    for body in [r#"{"dryRun": tr"#, "[]", r#"{"dryRun": "true"}"#] {
        assert_eq!(send(body), 400, "{body}");
    }
    assert!(lab.boxes[0].contents().files.is_empty());
}

#[test]
fn an_older_env_file_is_read_until_a_value_is_set_or_cleared() {
    let lab = Lab::new(&[]);
    fs::write(lab.data().join(".env"), "ESPUINO_HTTP_PASSWORD=geheim\n").unwrap();
    let studio = lab.studio();
    let is_set = || studio.get("/api/settings")["settings"]["http_password"]["saved"].clone();
    assert_eq!(is_set(), true);
    assert_eq!(studio.post("/api/agent/token", json!({"token": "abc"})).0, 200);
    assert_eq!(is_set(), true, "another secret was stored elsewhere");
    assert_eq!(studio.post("/api/agent/token", json!({})).0, 400);
    assert_eq!(studio.post("/api/settings", json!({"http_password": ""})).0, 200);
    assert_eq!(is_set(), false);
}

#[test]
fn a_card_assigned_once_reaches_every_box() {
    let lab = Lab::new(&["Anna", "Ben"]);
    let mut studio = lab.studio();
    connected(&studio, 2);
    lab.boxes[1].place_card(CARD);
    let placed = studio.event("the card", |e| e["t"] == "rfid.card");
    assert_eq!(
        (&placed["id"], &placed["known"], &placed["device"]),
        (&json!(CARD), &json!(false), &json!("Ben"))
    );

    let (status, reply) = studio.post("/api/rfid/assign", json!({"tagId": CARD, "unitId": ALBUM}));
    assert_eq!((status, &reply["pending"]), (200, &json!([])));
    for fake in &lab.boxes {
        let card = fake.contents().cards[CARD].clone();
        assert_eq!((&card["fileOrUrl"], &card["playMode"]), (&json!(format!("/{ALBUM}")), &json!(5)));
    }
    assert_eq!(studio.unit(ALBUM)["cards"], json!([CARD]));

    assert_eq!(studio.post("/api/rfid/unassign", json!({"tagId": CARD})).0, 200);
    assert!(lab.boxes.iter().all(|fake| fake.contents().cards.is_empty()));
    assert_eq!(studio.post("/api/rfid/assign", json!({"tagId": "12", "unitId": ALBUM})).0, 400);
}

#[test]
fn a_card_taught_at_one_box_reaches_the_other() {
    let lab = Lab::new(&["Anna", "Ben"]);
    let card = json!({"id": CARD, "fileOrUrl": format!("/{SONG}"), "playMode": 1});
    lab.boxes[0].contents().cards.insert(CARD.into(), card.clone());
    let studio = lab.studio();
    connected(&studio, 2);
    wait_until("Ben to learn the card", || lab.boxes[1].contents().cards.contains_key(CARD));
    assert_eq!(studio.unit(SONG)["cards"], json!([CARD]));
}

#[test]
fn settings_apply_at_once_and_defaults_are_not_written() {
    let lab = Lab::new(&["Anna", "Ben"]);
    let studio = lab.studio();
    connected(&studio, 2);
    let (status, reply) = studio.post(
        "/api/settings",
        json!({"cards_enabled": false, "open_browser": true, "remote_root": "mp3/", "http_password": "geheim"}),
    );
    assert_eq!(status, 200);
    assert_eq!(reply["settings"]["remote_root"]["value"], "/mp3");
    assert!(!reply.to_string().contains("geheim"));
    assert_eq!(studio.get_text("/api/cards/covers").0, 404);
    assert!(studio.get_text("/").1.contains(r#"data-tab="karten" role="tab" hidden"#));

    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(lab.config().join("config.json")).unwrap()).unwrap();
    assert_eq!((&config["remote_root"], &config["cards_enabled"]), (&json!("/mp3"), &json!(false)));
    assert!(config.get("open_browser").is_none() && !config.to_string().contains("geheim"));

    assert_eq!(studio.post("/api/device/select", json!({"id": "Ben"})).0, 200);
    let sync = lab.run(&["sync"]);
    assert!(sync.ok, "{}", sync.text);
    assert!(lab.boxes[0].contents().files.is_empty());
    assert!(lab.boxes[1].contents().files.contains_key(&format!("/mp3/{SONG}")));
}

#[test]
fn other_websites_cannot_use_it() {
    let lab = Lab::new(&[]);
    let studio = lab.studio();
    let try_with =
        |header: (&str, &str)| studio.post_with("/api/prefs", json!({"librarySort": "alpha"}), &[header]).0;
    assert_eq!(try_with(("Origin", "http://evil.example")), 403);
    assert_eq!(try_with(("Origin", "http://localhost")), 403, "another server on this machine");
    assert_eq!(try_with(("Host", "evil.example")), 403);
    let read = Studio::agent().get(format!("http://{}/api/state", studio.address));
    assert_eq!(read.header("Host", "evil.example").call().unwrap().status(), 403, "nor read it");
    assert_eq!(try_with(("Origin", &format!("http://{}", studio.address))), 200);
    let request = tokio_tungstenite::tungstenite::http::Request::get(format!("ws://{}/ws", studio.address))
        .header("Host", &studio.address)
        .header("Origin", "http://evil.example")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(())
        .unwrap();
    assert!(tokio_tungstenite::tungstenite::connect(request).is_err());
}

#[cfg(unix)]
#[test]
fn it_stops_at_once_though_a_tab_is_open() {
    let lab = Lab::new(&["Anna"]);
    let mut studio = lab.studio();
    let start = std::time::Instant::now();
    studio.terminate();
    let code = loop {
        match studio.tab.read() {
            Ok(tokio_tungstenite::tungstenite::Message::Close(frame)) => {
                break frame.map(|f| u16::from(f.code))
            }
            Ok(_) => {}
            Err(err) => panic!("{err}"),
        }
    };
    let _ = studio.tab.flush();
    assert_eq!(code, Some(1001));
    assert!(studio.process.wait().unwrap().success());
    assert!(start.elapsed().as_secs() < 3);
}
