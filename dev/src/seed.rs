//! A small demo library: one song, one Hörspiel and one album.

use std::fs;
use std::path::Path;

use image::{Rgb, RgbImage};

type Unit = (&'static str, Option<(&'static str, [u8; 3])>);

/// Audio path, and the cover's path and colour. Spelled as the naming
/// conventions in CLAUDE.md say: anything else shows up as the wrong kind.
const UNITS: &[Unit] = &[
    (
        "Lieder/Rolf Zuckowski - Wie schön dass du geboren bist.mp3",
        Some(("Lieder/Rolf Zuckowski - Wie schön dass du geboren bist.jpg", [198, 84, 60])),
    ),
    (
        "Die Sonnenblume/001 - Der grosse Regen.mp3",
        Some(("Die Sonnenblume/001 - Der grosse Regen.jpg", [66, 116, 168])),
    ),
    (
        "Rolf Zuckowski - Meine Lieder/01 Der Herbst ist da.mp3",
        Some(("Rolf Zuckowski - Meine Lieder.jpg", [120, 140, 76])),
    ),
    ("Rolf Zuckowski - Meine Lieder/02 Winterkinder.mp3", None),
];

/// Fill a data folder. Existing files stay. The audio is silent, so this works
/// without ffmpeg.
pub fn seed_library(data: &Path) {
    let fresh = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        !path.exists()
    };
    for (audio, cover) in UNITS {
        let path = data.join("files").join(audio);
        if fresh(&path) {
            let mut frame = vec![0xff, 0xfb, 0x90, 0x00];
            frame.resize(40_004, 0);
            fs::write(&path, frame).unwrap();
        }
        let Some((cover, colour)) = cover else { continue };
        let path = data.join("card-covers").join(cover);
        if fresh(&path) {
            // 16:9 with a square centre, like the thumbnails `cards` trims.
            let image = RgbImage::from_fn(1280, 720, |x, _| {
                Rgb(if (280..1000).contains(&x) { *colour } else { [18, 18, 20] })
            });
            image.save(&path).unwrap();
        }
    }
}
