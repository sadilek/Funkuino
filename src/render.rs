//! Turning covers into square cards, and cards into printable A4 pages.
//!
//! The physical workflow: print a sheet, stick a round RFID tag behind each
//! image, laminate the page, cut. Cards sit edge to edge, so every cut serves
//! two of them, and grey ticks in the margins let a ruler be laid across.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{ImageReader, Rgb, RgbImage};

const DPI: f64 = 300.0;
const A4_CM: (f64, f64) = (21.0, 29.7);
/// Home printers cannot print to the paper's edge.
const PAGE_MARGIN_CM: f64 = 0.7;
const MARK_LEN_CM: f64 = 0.45;
const MARK_WIDTH: u32 = 2;
const MARK_COLOUR: Rgb<u8> = Rgb([170, 170, 170]);
const JPEG_QUALITY: u8 = 90;
/// How far a pixel may be from the corner's colour and still be border.
const TRIM_TOLERANCE: u32 = 24;

pub const DEFAULT_CARD_CM: f64 = 6.0;
pub const DEFAULT_COLS: u32 = 3;

fn cm(value: f64) -> u32 {
    (value / 2.54 * DPI).round() as u32
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub card_cm: f64,
    pub cols: u32,
    pub rows: u32,
}

impl Default for Layout {
    fn default() -> Self {
        Layout::new(DEFAULT_CARD_CM, DEFAULT_COLS).expect("the default layout fits")
    }
}

impl Layout {
    /// As many rows as fit on A4.
    pub fn new(card_cm: f64, cols: u32) -> Result<Self> {
        let usable = |edge: f64| cm(edge) - 2 * cm(PAGE_MARGIN_CM);
        let card = cm(card_cm);
        ensure!(card > 0 && cols > 0, "a sheet needs at least one column of cards with a size.");
        ensure!(
            cols.saturating_mul(card) <= usable(A4_CM.0),
            "{cols} columns of {card_cm} cm do not fit across A4."
        );
        Ok(Layout { card_cm, cols, rows: (usable(A4_CM.1) / card).max(1) })
    }

    pub fn per_page(&self) -> usize {
        (self.cols * self.rows) as usize
    }
}

/// The part of an image inside its uniform border. YouTube pads a square cover
/// to 16:9 with bars of one colour.
fn without_border(image: &RgbImage) -> (Range<u32>, Range<u32>) {
    let background = image.get_pixel(0, 0).0;
    let (width, height) = image.dimensions();
    // Inside out, so the first pixel found sets both ends.
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for (px, py, pixel) in image.enumerate_pixels() {
        let [r, g, b] = [0, 1, 2].map(|i| u32::from(pixel.0[i].abs_diff(background[i])));
        // Luma of the difference, ITU-R 601.
        if (r * 19595 + g * 38470 + b * 7471 + 0x8000) >> 16 > TRIM_TOLERANCE {
            (left, right) = (left.min(px), right.max(px + 1));
            (top, bottom) = (top.min(py), bottom.max(py + 1));
        }
    }
    if left >= right {
        (0..width, 0..height)
    } else {
        (left..right, top..bottom)
    }
}

/// A cover as a square of `size` pixels: border trimmed, centred, scaled.
pub fn square_card(path: &Path, size: u32, trim: bool) -> Result<RgbImage> {
    let image = ImageReader::open(path)
        .and_then(ImageReader::with_guessed_format)
        .map_err(anyhow::Error::from)
        .and_then(|reader| Ok(reader.decode()?))
        .with_context(|| format!("cannot read the image {}", path.display()))?
        .into_rgb8();
    ensure!(image.width() > 0 && image.height() > 0, "the image {} is empty", path.display());
    let (x, y) = if trim { without_border(&image) } else { (0..image.width(), 0..image.height()) };
    let (width, height) = (x.end - x.start, y.end - y.start);
    let side = width.min(height);
    let square =
        imageops::crop_imm(&image, x.start + (width - side) / 2, y.start + (height - side) / 2, side, side)
            .to_image();
    if side == size {
        return Ok(square);
    }
    Ok(imageops::resize(&square, size, size, FilterType::Lanczos3))
}

pub fn jpeg(image: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality).encode_image(image)?;
    Ok(out)
}

/// The covers on one A4 page, row by row, the block centred on the paper.
fn page(covers: &[PathBuf], layout: Layout, marks: bool, trim: bool) -> Result<RgbImage> {
    let (page_w, page_h, card) = (cm(A4_CM.0), cm(A4_CM.1), cm(layout.card_cm));
    let rows = (covers.len() as u32).div_ceil(layout.cols);
    // One card taller than the paper still prints, from the top.
    let (left, top) = ((page_w - layout.cols * card) / 2, page_h.saturating_sub(rows * card) / 2);
    let mut page = RgbImage::from_pixel(page_w, page_h, Rgb([255; 3]));
    for (i, cover) in (0..).zip(covers) {
        let (row, col) = (i / layout.cols, i % layout.cols);
        let image = square_card(cover, card, trim)?;
        imageops::replace(&mut page, &image, (left + col * card).into(), (top + row * card).into());
    }
    if marks {
        draw_cut_marks(&mut page, (left, top), card, layout.cols, rows);
    }
    Ok(page)
}

/// A tick at every card edge, on both sides of the paper.
fn draw_cut_marks(page: &mut RgbImage, (left, top): (u32, u32), card: u32, cols: u32, rows: u32) {
    let (width, height) = page.dimensions();
    let len = cm(MARK_LEN_CM);
    let mut fill = |x: Range<u32>, y: Range<u32>| {
        for py in y.start..y.end.min(height) {
            for px in x.start..x.end.min(width) {
                page.put_pixel(px, py, MARK_COLOUR);
            }
        }
    };
    let across = |centre: u32| centre.saturating_sub(MARK_WIDTH / 2)..centre + MARK_WIDTH - MARK_WIDTH / 2;
    for x in (0..=cols).map(|i| across(left + i * card)) {
        fill(x.clone(), 0..len);
        fill(x, height - len..height);
    }
    for y in (0..=rows).map(|i| across(top + i * card)) {
        fill(0..len, y.clone());
        fill(width - len..width, y);
    }
}

/// Lay the covers out and write them as a PDF; returns the number of pages.
///
/// Per page that is one JPEG at its printed size, little enough to do by hand.
/// Page by page, because one takes 26 MB before it is compressed.
pub fn write_sheets(
    covers: &[PathBuf],
    layout: Layout,
    marks: bool,
    trim: bool,
    path: &Path,
    log: &dyn Fn(&str),
) -> Result<usize> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // Under another name until it is complete: a cover may turn out unreadable.
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = write_pdf(covers, layout, marks, trim, &partial, log)
        .and_then(|pages| fs::rename(&partial, path).map(|()| pages).map_err(Into::into));
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written
}

fn write_pdf(
    covers: &[PathBuf],
    layout: Layout,
    marks: bool,
    trim: bool,
    path: &Path,
    log: &dyn Fn(&str),
) -> Result<usize> {
    let chunks = covers.chunks(layout.per_page());
    let count = chunks.len();
    let mut pdf = Pdf { out: BufWriter::new(File::create(path)?), written: 0, offsets: Vec::new() };
    pdf.write(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")?;
    pdf.object(b"<< /Type /Catalog /Pages 2 0 R >>")?;
    let kids: Vec<String> = (0..count).map(|i| format!("{} 0 R", 3 + 3 * i)).collect();
    pdf.object(format!("<< /Type /Pages /Count {count} /Kids [{}] >>", kids.join(" ")).as_bytes())?;
    for (number, chunk) in (1..).zip(chunks) {
        let page = page(chunk, layout, marks, trim)?;
        let id = pdf.offsets.len() + 1;
        let [w, h] = [page.width(), page.height()].map(|px| f64::from(px) * 72.0 / DPI);
        pdf.object(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w:.2} {h:.2}] /Contents {} 0 R \
                 /Resources << /XObject << /Im {} 0 R >> >> >>",
                id + 1,
                id + 2
            )
            .as_bytes(),
        )?;
        pdf.stream("", format!("q {w:.2} 0 0 {h:.2} 0 0 cm /Im Do Q").as_bytes())?;
        let image = format!(
            " /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 \
             /Filter /DCTDecode",
            page.width(),
            page.height()
        );
        pdf.stream(&image, &jpeg(&page, JPEG_QUALITY)?)?;
        log(&format!("  page {number}: {} card(s)", chunk.len()));
    }
    pdf.finish()?;
    Ok(count)
}

struct Pdf<W: Write> {
    out: W,
    written: usize,
    offsets: Vec<usize>,
}

impl<W: Write> Pdf<W> {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes)?;
        self.written += bytes.len();
        Ok(())
    }

    fn object(&mut self, body: &[u8]) -> Result<()> {
        self.offsets.push(self.written);
        self.write(format!("{} 0 obj\n", self.offsets.len()).as_bytes())?;
        self.write(body)?;
        self.write(b"\nendobj\n")
    }

    fn stream(&mut self, entries: &str, data: &[u8]) -> Result<()> {
        let mut body = format!("<< /Length {}{entries} >>\nstream\n", data.len()).into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.object(&body)
    }

    fn finish(mut self) -> Result<()> {
        let (start, count) = (self.written, self.offsets.len() + 1);
        let mut tail = format!("xref\n0 {count}\n0000000000 65535 f \n");
        for offset in &self.offsets {
            tail.push_str(&format!("{offset:010} 00000 n \n"));
        }
        tail.push_str(&format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"));
        self.write(tail.as_bytes())?;
        Ok(self.out.flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twelve_cards_fit_on_a_page() {
        assert_eq!((Layout::default().rows, Layout::default().per_page()), (4, 12));
        assert!(Layout::new(6.0, 4).is_err());
        assert!(Layout::new(0.0, 3).is_err());
        assert!(Layout::new(6.0, 0).is_err());
    }

    #[test]
    fn bars_are_trimmed_before_squaring() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.png");
        // 160x90 black, with a red 90x90 square in the middle.
        RgbImage::from_fn(
            160,
            90,
            |x, _| if (35..125).contains(&x) { Rgb([200, 0, 0]) } else { Rgb([0; 3]) },
        )
        .save(&path)
        .unwrap();
        let card = square_card(&path, 90, true).unwrap();
        assert!(card.pixels().all(|p| p.0 == [200, 0, 0]));
        assert_eq!(square_card(&path, 40, false).unwrap().dimensions(), (40, 40));
    }

    #[test]
    fn a_plain_image_has_no_border() {
        let image = RgbImage::from_pixel(5, 4, Rgb([9; 3]));
        assert_eq!(without_border(&image), (0..5, 0..4));
    }
}
