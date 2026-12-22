//! Funkuino.icns, drawn from the wave in Studio's wordmark.
//!
//! There is no logo file to convert: the mark in the web page is three bars
//! (`.wave i` in style.css). This redraws them at every icon size.

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use image::{Rgba, RgbaImage};

// From style.css (converted from oklch): --accent on the dark --surface.
const TOP: [f64; 3] = [46.0, 38.0, 31.0];
const BOTTOM: [f64; 3] = [33.0, 27.0, 22.0];
const ACCENT: [f64; 3] = [190.0, 86.0, 33.0];
/// Bar heights as a fraction of the icon: short, tall, short.
const BARS: [f64; 3] = [0.34, 0.62, 0.44];
const BAR_WIDTH: f64 = 0.116;
const GAP: f64 = 0.072;

/// How much of a pixel lies in a rounded rectangle around (cx, cy), from the
/// distance to its edge.
fn coverage(point: (f64, f64), centre: (f64, f64), half: (f64, f64), radius: f64) -> f64 {
    let x = (point.0 - centre.0).abs() - half.0 + radius;
    let y = (point.1 - centre.1).abs() - half.1 + radius;
    let distance = x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - radius;
    (0.5 - distance).clamp(0.0, 1.0)
}

fn render(size: u32) -> RgbaImage {
    let edge = f64::from(size);
    let middle = edge / 2.0;
    let step = BAR_WIDTH + GAP;
    RgbaImage::from_fn(size, size, |x, y| {
        let point = (f64::from(x) + 0.5, f64::from(y) + 0.5);
        let bar = BARS.iter().enumerate().map(|(i, height)| {
            let centre = (middle + (i as f64 - 1.0) * step * edge, middle);
            let half = (BAR_WIDTH * edge / 2.0, height * edge / 2.0);
            coverage(point, centre, half, half.0)
        });
        let bar = bar.fold(0.0, f64::max);
        let down = point.1 / edge;
        let colour = [0, 1, 2].map(|i| {
            let ground = TOP[i] + (BOTTOM[i] - TOP[i]) * down;
            (ground + (ACCENT[i] - ground) * bar).round() as u8
        });
        let shape = coverage(point, (middle, middle), (middle, middle), edge * 0.225);
        Rgba([colour[0], colour[1], colour[2], (shape * 255.0).round() as u8])
    })
}

pub fn write(out: &Path) -> Result<(), Box<dyn Error>> {
    let set = out.with_extension("iconset");
    fs::create_dir_all(&set)?;
    for base in [16, 32, 128, 256, 512] {
        render(base).save(set.join(format!("icon_{base}x{base}.png")))?;
        render(base * 2).save(set.join(format!("icon_{base}x{base}@2x.png")))?;
    }
    let status = Command::new("iconutil").args(["-c", "icns", "-o"]).arg(out).arg(&set).status()?;
    fs::remove_dir_all(&set)?;
    if !status.success() {
        return Err(format!("iconutil: {status}").into());
    }
    Ok(())
}
