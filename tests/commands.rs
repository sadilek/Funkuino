//! The commands as a user runs them, against a simulated box.

mod common;

use std::fs;

use common::{Lab, SONG};
use serde_json::json;

#[test]
fn sync_uploads_what_is_missing_and_nothing_twice() {
    let lab = Lab::new(&["Anna"]);
    let dry = lab.run(&["sync", "--dry-run"]);
    assert!(dry.ok, "{}", dry.text);
    assert!(lab.boxes[0].contents().files.is_empty());

    let first = lab.run(&["sync"]);
    assert!(first.ok, "{}", first.text);
    let song = format!("/{SONG}");
    let size = lab.data().join("files").join(SONG).metadata().unwrap().len();
    assert_eq!(lab.boxes[0].contents().files.len(), 4);
    assert_eq!(lab.boxes[0].contents().files[&song], size);

    lab.boxes[0].contents().log.clear();
    assert!(lab.run(&["sync"]).ok);
    assert!(lab.boxes[0].contents().log.iter().all(|line| !line.starts_with("upload")));

    fs::write(lab.data().join("files").join(SONG), b"changed").unwrap();
    assert!(lab.run(&["sync"]).ok);
    assert_eq!(lab.boxes[0].contents().files[&song], 7);
}

#[test]
fn a_box_with_an_empty_card_gets_everything_again() {
    let lab = Lab::new(&["Anna"]);
    assert!(lab.run(&["sync"]).ok);
    // FAT keeps the case a folder was first created with, so a file may be
    // listed under a slightly different name than it was sent to.
    {
        let mut contents = lab.boxes[0].contents();
        let size = contents.files.remove(&format!("/{SONG}")).unwrap();
        contents.files.insert(format!("/{}", SONG.replace("Lieder/", "LIEDER/")), size);
        contents.log.clear();
    }
    let uploads = || lab.boxes[0].contents().log.iter().filter(|line| line.starts_with("upload")).count();
    assert!(lab.run(&["sync"]).ok);
    assert_eq!(uploads(), 0);

    lab.boxes[0].contents().files.clear();
    assert!(lab.run(&["sync"]).ok);
    assert_eq!(uploads(), 4);
}

#[test]
fn a_box_is_synced_by_one_run_at_a_time() {
    let lab = Lab::new(&["Anna"]);
    assert!(lab.run(&["sync"]).ok);
    let locks = lab.config().join("locks");
    let lock = fs::read_dir(&locks).unwrap().next().unwrap().unwrap().path();
    let held = fs::File::open(lock).unwrap();
    held.try_lock().unwrap();
    let refused = lab.run(&["sync"]);
    assert!(!refused.ok && refused.text.contains("schon ein Abgleich"), "{}", refused.text);
    drop(held);
    assert!(lab.run(&["sync"]).ok);
}

#[test]
fn sync_deletes_only_when_told_and_never_everything() {
    let lab = Lab::new(&["Anna"]);
    {
        let mut contents = lab.boxes[0].contents();
        contents.files.insert("/old/x.mp3".into(), 1);
        contents.files.insert("/backup.txt".into(), 1);
    }
    let has = |path: &str| lab.boxes[0].contents().files.contains_key(path);
    assert!(lab.run(&["sync"]).ok);
    assert!(has("/old/x.mp3"));
    assert!(lab.run(&["sync", "--delete"]).ok);
    assert!(!has("/old/x.mp3") && has("/backup.txt") && has(&format!("/{SONG}")));

    // An unmounted library looks empty; that must not empty the box.
    fs::rename(lab.data().join("files"), lab.data().join("away")).unwrap();
    fs::create_dir(lab.data().join("files")).unwrap();
    lab.run(&["sync", "--delete"]);
    assert!(has(&format!("/{SONG}")));
}

#[test]
fn an_upload_that_was_not_confirmed_is_repeated() {
    let lab = Lab::new(&["Anna"]);
    lab.boxes[0].contents().refuse = Some("Wie schön".into());
    let failed = lab.run(&["sync"]);
    assert!(failed.text.contains("1 failed"), "{}", failed.text);

    // The box kept a truncated file, as it does when the power goes.
    let song = format!("/{SONG}");
    {
        let mut contents = lab.boxes[0].contents();
        contents.refuse = None;
        contents.files.insert(song.clone(), 5);
    }
    assert!(lab.run(&["sync"]).ok);
    assert!(lab.boxes[0].contents().files[&song] > 5);
}

#[test]
fn files_put_there_by_hand_are_trusted_only_on_request() {
    let lab = Lab::new(&["Anna"]);
    assert!(lab.run(&["sync"]).ok);
    fs::rename(lab.data().join("status"), lab.data().join("lost")).unwrap();
    lab.boxes[0].contents().log.clear();
    assert!(lab.run(&["sync", "--adopt-existing"]).ok);
    let uploads = || lab.boxes[0].contents().log.iter().filter(|line| line.starts_with("upload")).count();
    assert_eq!(uploads(), 0);

    fs::rename(lab.data().join("status"), lab.data().join("lost-too")).unwrap();
    assert!(lab.run(&["sync"]).ok);
    assert_eq!(uploads(), 4);
}

#[test]
fn a_second_box_is_synced_by_name() {
    let lab = Lab::new(&["Anna", "Ben"]);
    assert!(lab.run(&["sync", "--device", "ben"]).ok);
    assert!(lab.boxes[0].contents().files.is_empty());
    assert_eq!(lab.boxes[1].contents().files.len(), 4);
    assert!(!lab.run(&["sync", "--device", "Clara"]).ok);
}

#[test]
fn cards_prints_new_covers_once_and_undo_takes_them_back() {
    let lab = Lab::new(&[]);
    let sheets = || fs::read_dir(lab.data().join("print-sheets")).map_or(0, Iterator::count);
    let first = lab.run(&["cards", "--no-open"]);
    assert!(first.ok, "{}", first.text);
    assert_eq!(sheets(), 1);
    assert_eq!(lab.json("status/print-history.json")["runs"][0]["changes"].as_object().unwrap().len(), 3);

    lab.run(&["cards", "--no-open"]);
    assert_eq!(sheets(), 1, "nothing was new");

    assert!(lab.run(&["cards", "--undo"]).ok);
    assert_eq!(sheets(), 0);
    assert!(lab.run(&["cards", "--no-open", "Lieder"]).ok);
    assert_eq!(lab.json("status/print-history.json")["runs"][0]["changes"].as_object().unwrap().len(), 1);
}

#[test]
fn undo_leaves_a_sheet_the_user_named() {
    let lab = Lab::new(&[]);
    let own = lab.data().join("print-sheets/geburtstag.pdf");
    assert!(lab.run(&["cards", "--no-open", "--out", own.to_str().unwrap()]).ok);
    assert!(lab.run(&["cards", "--undo"]).ok);
    assert!(own.exists());
}

/// With stand-ins for yt-dlp, which fails every download, and ffmpeg.
#[cfg(unix)]
#[test]
fn a_failed_album_is_an_error_although_its_folder_has_tracks() {
    use std::os::unix::fs::PermissionsExt;

    let lab = Lab::new(&[]);
    let bin = lab.config().join("bin");
    fs::create_dir(&bin).unwrap();
    let ytdlp = r#"#!/bin/sh
case "$*" in
*" -J "*) echo '{"_type": "playlist", "title": "x", "entries": [{"url": "u", "title": "t"}]}' ;;
*) exit 1 ;;
esac
"#;
    for (name, script) in
        [("yt-dlp", ytdlp), ("ffmpeg", "#!/bin/sh\necho libmp3lame\n"), ("ffprobe", "#!/bin/sh\n")]
    {
        fs::write(bin.join(name), script).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let download = |args: &[&str]| {
        let mut command = lab.command(&["download", "https://x.invalid/list"]);
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let output = command.args(args).env("PATH", path).output().unwrap();
        (output.status.success(), String::from_utf8_lossy(&output.stderr).into_owned())
    };
    let (artist, album) = common::ALBUM.split_once(" - ").unwrap();
    let (ok, text) = download(&["--artist", artist, "--album", album]);
    assert!(!ok && text.contains("nothing was downloaded"), "{text}");
}

/// The plugin protocol, as `backends/plugin.rs` describes it.
#[cfg(unix)]
#[test]
fn a_print_medium_can_be_a_program_in_the_data_folder() {
    use std::os::unix::fs::PermissionsExt;

    let lab = Lab::new(&[]);
    let folder = lab.data().join("extensions/card_backends");
    fs::create_dir_all(&folder).unwrap();
    let script = r#"#!/bin/sh
case "$1" in
info) echo '{"label": "Sticker"}' ;;
describe) echo "would stick" ;;
emit)
  first=$(sed 's/.*"covers":\["\([^"]*\)".*/\1/')
  echo "sticking" >&2
  printf '{"run": {"type": "sticker", "url": "http://x.invalid/1"}, "open": "", "placed": ["%s"]}' "$first" ;;
esac
"#;
    fs::write(folder.join("sticker"), script).unwrap();
    fs::set_permissions(folder.join("sticker"), fs::Permissions::from_mode(0o755)).unwrap();

    let dry = lab.run(&["cards", "--backend", "sticker", "--dry-run"]);
    assert!(dry.text.contains("would stick"), "{}", dry.text);
    let run = lab.run(&["cards", "--backend", "sticker", "--no-open"]);
    assert!(run.ok && run.text.contains("sticking"), "{}", run.text);
    let recorded = &lab.json("status/print-history.json")["runs"][0];
    assert_eq!(recorded["type"], "sticker");
    // What it did not place stays new.
    assert_eq!(recorded["changes"].as_object().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn an_extension_is_a_command_and_can_call_funkuino() {
    use std::os::unix::fs::PermissionsExt;

    let lab = Lab::new(&[]);
    let script = lab.data().join("extensions/hello");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::write(&script, "#!/bin/sh\necho \"hello $1\"; funkuino --version; echo \"$FUNKUINO_DATA_DIR\"\n")
        .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let output = lab.run(&["hello", "you"]);
    assert!(output.ok, "{}", output.text);
    assert!(output.text.contains("hello you") && output.text.contains(env!("CARGO_PKG_VERSION")));
    assert!(!lab.run(&["nothing"]).ok);
}

#[test]
fn a_damaged_manifest_is_recovered_and_kept() {
    let lab = Lab::new(&["Anna"]);
    assert!(lab.run(&["sync"]).ok);
    fs::write(lab.data().join("files/loose.mp3"), b"x").unwrap();
    assert!(lab.run(&["sync"]).ok); // leaves a .bak of the state before
    let files = || {
        fs::read_dir(lab.data().join("status"))
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
    };
    let manifest = files().find(|name| name.starts_with("sync-") && name.ends_with(".json")).unwrap();
    fs::write(lab.data().join("status").join(&manifest), "").unwrap();

    lab.boxes[0].contents().log.clear();
    let output = lab.run(&["sync"]);
    assert!(output.ok && output.text.contains("beschädigt"), "{}", output.text);
    let uploads = lab.boxes[0].contents().log.iter().filter(|line| line.starts_with("upload")).count();
    assert!(uploads <= 1, "the backup lacks at most the last run");
    assert!(files().any(|name| name.contains(".corrupt-")));
    assert_eq!(lab.json(&format!("status/{manifest}"))["files"].as_object().unwrap().len(), 5);
    assert_ne!(lab.json(&format!("status/{manifest}")), json!({}));
}
