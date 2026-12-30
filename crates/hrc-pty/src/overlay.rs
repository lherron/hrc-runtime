//! One picture over the seat's terminal, with a ✕ to close it (T-18135 §2).
//! It is two Kitty images drawn only in the viewers: the screen model never
//! holds them, so captures and the program's own pictures are unaffected.
//! Mouse settings are never changed; the ✕ shows while the program already
//! tracks the mouse.
use anyhow::{Context, ensure};
use base64::Engine;

const PNG_LIMIT: usize = 2 * 1024 * 1024;
/// Kitty image ids no program in a seat is expected to use.
const PICTURE: u32 = 0x4852_4301;
const CLOSE: u32 = 0x4852_4302;
/// The picture's first cell, 1-based, and the ✕'s size in cells (a square).
const ORIGIN: u16 = 2;
const CLOSE_CELLS: (u16, u16) = (4, 2);
const CLOSE_PX: u32 = 64;
/// Output that can drop images from a viewer's terminal: clears, resets,
/// screen switches, and Kitty deletes.
const DROPS: [&[u8]; 6] = [
    b"\x1b[2J",
    b"\x1b[22J",
    b"\x1bc",
    b"?1049",
    b"?1047",
    b"a=d",
];
const TAIL: usize = 8;

/// What the viewers still owe the picture at the next safe point.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Owed {
    /// Put both images back in place; the viewers hold their pixels.
    Place,
    /// Send the pixels too.
    Send,
}

pub(crate) struct Overlay {
    png: String,
    pixels: (u32, u32),
    /// The cells the picture must fit inside.
    bounds: (u16, u16),
    pub(crate) owed: Option<Owed>,
    /// The picture's cells and whether it had a ✕, as last drawn.
    drawn: Option<((u16, u16), bool)>,
    /// The end of the last output, so a clear split across reads is seen.
    tail: Vec<u8>,
}

/// What every viewer can show.
pub(crate) struct Canvas {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) cell_px: Option<(u32, u32)>,
}

pub(crate) enum Hit {
    Picture,
    Close,
}

impl Overlay {
    pub(crate) fn new(png: &str, cols: u16, rows: u16) -> anyhow::Result<Self> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png)
            .context("bad_request: png is not base64")?;
        ensure!(
            bytes.len() <= PNG_LIMIT,
            "bad_request: png is larger than 2 MiB"
        );
        let reader = png::Decoder::new(std::io::Cursor::new(&bytes))
            .read_info()
            .context("bad_request: not a PNG")?;
        Ok(Overlay {
            png: png.to_owned(),
            pixels: reader.info().size(),
            bounds: (cols, rows),
            owed: Some(Owed::Send),
            drawn: None,
            tail: Vec::new(),
        })
    }

    /// The cells the picture takes: the largest that fit its bounds and the
    /// terminal, in the PNG's own proportions.
    pub(crate) fn fit(&self, on: &Canvas) -> (u16, u16) {
        let cols = self.bounds.0.min(on.cols.saturating_sub(4)).max(1);
        let rows = self.bounds.1.min(on.rows.saturating_sub(6)).max(1);
        let (cell_w, cell_h) = on.cell_px.filter(|c| c.0 > 0 && c.1 > 0).unwrap_or((1, 2));
        // The PNG's size in cells, before scaling.
        let wide = f64::from(self.pixels.0) / f64::from(cell_w);
        let high = f64::from(self.pixels.1) / f64::from(cell_h);
        let scale = (f64::from(cols) / wide).min(f64::from(rows) / high);
        (
            ((wide * scale).round() as u16).clamp(1, cols),
            ((high * scale).round() as u16).clamp(1, rows),
        )
    }

    pub(crate) fn owe(&mut self, owed: Owed) {
        self.owed = self.owed.max(Some(owed));
    }

    /// Any output may have moved the picture; some output also drops it.
    pub(crate) fn saw_output(&mut self, chunk: &[u8]) {
        self.tail.extend_from_slice(chunk);
        let dropped = DROPS
            .iter()
            .any(|d| self.tail.windows(d.len()).any(|w| w == *d));
        let keep = if dropped {
            0
        } else {
            TAIL.min(self.tail.len())
        };
        self.tail.drain(..self.tail.len() - keep);
        self.owe(if dropped { Owed::Send } else { Owed::Place });
    }

    /// Bytes that draw the picture and, when `closable`, its ✕. They move the
    /// cursor; the caller puts it back.
    pub(crate) fn draw(&mut self, owed: Owed, on: &Canvas, closable: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if owed == Owed::Send {
            transmit(&mut out, PICTURE, &self.png);
            transmit(&mut out, CLOSE, close_png());
        }
        let (cols, rows) = self.fit(on);
        self.drawn = Some(((cols, rows), closable));
        place(&mut out, PICTURE, (ORIGIN, ORIGIN), (cols, rows), 1000);
        if closable {
            place(
                &mut out,
                CLOSE,
                (close_col(cols), ORIGIN),
                CLOSE_CELLS,
                1001,
            );
        } else {
            // Lower-case `d=i`: take it off the screen, keep its pixels.
            out.extend(format!("\x1b_Ga=d,d=i,i={CLOSE},q=2\x1b\\").into_bytes());
        }
        out
    }

    /// Bytes that take both images off the screen and out of memory. They
    /// need no cursor move.
    pub(crate) fn erase() -> Vec<u8> {
        format!("\x1b_Ga=d,d=I,i={PICTURE},q=2\x1b\\\x1b_Ga=d,d=I,i={CLOSE},q=2\x1b\\").into_bytes()
    }

    /// What a press at this 1-based cell lands on.
    pub(crate) fn hit(&self, col: u16, row: u16) -> Option<Hit> {
        let ((cols, rows), closable) = self.drawn?;
        let within = |x: u16, size: (u16, u16)| {
            (x..x + size.0).contains(&col) && (ORIGIN..ORIGIN + size.1).contains(&row)
        };
        if closable && within(close_col(cols), CLOSE_CELLS) {
            Some(Hit::Close)
        } else {
            within(ORIGIN, (cols, rows)).then_some(Hit::Picture)
        }
    }
}

/// The ✕ sits in the picture's top right corner.
fn close_col(cols: u16) -> u16 {
    ORIGIN + cols.saturating_sub(CLOSE_CELLS.0)
}

fn transmit(out: &mut Vec<u8>, id: u32, png: &str) {
    let chunks = png.as_bytes().chunks(4096);
    let last = chunks.len().saturating_sub(1);
    for (i, chunk) in chunks.enumerate() {
        let more = u8::from(i < last);
        let keys = if i == 0 {
            format!("a=t,f=100,i={id},q=2,m={more}")
        } else {
            format!("m={more},q=2")
        };
        out.extend(format!("\x1b_G{keys};").into_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
}

/// The same image and placement id moves the placement instead of adding one.
fn place(out: &mut Vec<u8>, id: u32, (col, row): (u16, u16), (c, r): (u16, u16), z: i32) {
    out.extend(
        format!("\x1b[{row};{col}H\x1b_Ga=p,i={id},p=1,c={c},r={r},z={z},C=1,q=2\x1b\\")
            .into_bytes(),
    );
}

/// A white ✕ on a dark disc, as a base64 PNG.
fn close_png() -> &'static str {
    static PNG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PNG.get_or_init(|| {
        let mid = f64::from(CLOSE_PX) / 2.0;
        let cover = |distance: f64| (0.5 - distance).clamp(0.0, 1.0);
        let mut pixels = Vec::with_capacity((CLOSE_PX * CLOSE_PX * 4) as usize);
        for y in 0..CLOSE_PX {
            for x in 0..CLOSE_PX {
                let (dx, dy) = (f64::from(x) + 0.5 - mid, f64::from(y) + 0.5 - mid);
                let disc = cover(dx.hypot(dy) - mid * 0.88);
                // Distance to the nearer diagonal, each arm ending short.
                let (a, b) = ((dx - dy).abs() / 2f64.sqrt(), (dx + dy).abs() / 2f64.sqrt());
                let arm = cover((a.min(b) - mid * 0.09).max(a.max(b) - mid * 0.46));
                let shade = (30.0 + 225.0 * arm) as u8;
                pixels.extend_from_slice(&[shade, shade, shade, (disc * 235.0) as u8]);
            }
        }
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, CLOSE_PX, CLOSE_PX);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut w| w.write_image_data(&pixels))
            .expect("a PNG in memory");
        base64::engine::general_purpose::STANDARD.encode(bytes)
    })
}

/// One viewer's input, minus the left clicks that belong to the picture.
#[derive(Default)]
pub(crate) struct Clicks {
    /// The start of a mouse report whose end is in a later read.
    held: Vec<u8>,
    /// A press on the picture was taken, so its drag and release are too.
    pressed: bool,
}

impl Clicks {
    /// Returns what the program should get. `press` says whether a left press
    /// at a cell belongs to the picture, and acts on it.
    pub(crate) fn filter(
        &mut self,
        read: &[u8],
        mut press: impl FnMut(u16, u16) -> bool,
    ) -> Vec<u8> {
        let mut bytes = std::mem::take(&mut self.held);
        bytes.extend_from_slice(read);
        let mut out = Vec::with_capacity(bytes.len());
        let mut rest = &bytes[..];
        while let Some(at) = rest.windows(3).position(|w| w == b"\x1b[<") {
            out.extend_from_slice(&rest[..at]);
            rest = &rest[at..];
            let digits = rest[3..]
                .iter()
                .take_while(|b| b.is_ascii_digit() || **b == b';')
                .count();
            let Some(end) = rest.get(3 + digits) else {
                // A report is under 24 bytes; anything longer is not one.
                if rest.len() < 24 {
                    self.held = rest.to_vec();
                    return out;
                }
                break;
            };
            let report = &rest[..digits + 4];
            if !self.takes(&rest[3..3 + digits], *end, &mut press) {
                out.extend_from_slice(report);
            }
            rest = &rest[report.len()..];
        }
        out.extend_from_slice(rest);
        out
    }

    fn takes(&mut self, params: &[u8], end: u8, press: &mut impl FnMut(u16, u16) -> bool) -> bool {
        let numbers: Vec<u16> = std::str::from_utf8(params)
            .unwrap_or("")
            .split(';')
            .filter_map(|n| n.parse().ok())
            .collect();
        let [button, col, row] = numbers[..] else {
            return false;
        };
        // Shift, alt and control (4, 8, 16) don't change which button it is.
        match (button & !0b1_1100, end) {
            (0, b'M') => {
                self.pressed = press(col, row);
                self.pressed
            }
            (0, b'm') => std::mem::take(&mut self.pressed),
            (32, b'M') => self.pressed,
            _ => false,
        }
    }
}
