//! Draws a title's card as a picture, for places that can't lay out a page, such as a chat. The letters, colors and
//! spaces are those of the cards on Browse in `app.css`, so a change there belongs here too.

use crate::{
    brand::{self, Shades},
    dates::long,
    logos,
    model::{Cell, Tag},
    view::words,
};
use ab_glyph_rasterizer::{Rasterizer, point};
use image::{Rgba, RgbaImage, imageops};
use std::sync::LazyLock;
use ttf_parser::{
    Face, GlyphId, OutlineBuilder,
    gpos::{PairAdjustment, PositioningSubtable},
};

/// Pixels in the picture for each one on the page, so that it stays sharp when it's enlarged.
const SHARP: f32 = 2.0;
/// Every card has the same shape. Discord shows no picture higher than 350 pixels and shrinks those that are, so
/// cards of different heights would come out with different widths and sizes of letters.
const WIDTH: f32 = 425.0;
const HEIGHT: f32 = 396.0;
/// How big the picture is, unless a title has more fields than fit.
pub const SIZE: (u32, u32) = ((WIDTH * SHARP) as u32, (HEIGHT * SHARP) as u32);
/// To be raised whenever cards are drawn differently, so that chat apps fetch them again.
pub const STYLE: u32 = 1;
/// The artwork gets what the words leave, between these: enough to recognize it, and all of a 16:9 picture.
const COVER: (f32, f32) = (120.0, 239.0);
/// Above and below the words.
const ABOVE: f32 = 12.8;
const BELOW: f32 = 16.0;
/// Left and right of the words, and between two lines of them.
const SIDE: f32 = 14.4;
const GAP: f32 = 5.6;
const RADIUS: f32 = 6.0;
const ICON: f32 = 24.0;
/// The most lines one field gets, which is fewer when they don't all fit.
const LINES: usize = 12;

/// Inter, with only the letters of European languages.
static FONTS: LazyLock<Option<[Face<'static>; 2]>> = LazyLock::new(|| {
    let read = |f: &'static [u8]| Face::parse(f, 0).ok();
    Some([read(include_bytes!("../assets/vendor/inter-4.1-regular.ttf"))?, read(include_bytes!("../assets/vendor/inter-4.1-semibold.ttf"))?])
});

pub enum Art {
    Picture(Vec<u8>),
    /// A poster, which is shown whole in front of a blur of itself.
    Poster(Vec<u8>),
    /// A logo on the site's own colors.
    Logo(Vec<u8>),
    None,
}

pub struct Card<'a> {
    pub title: &'a str,
    /// How many of the lines come before the title.
    pub title_at: usize,
    pub icon: Option<&'a [u8]>,
    pub art: Art,
    pub lines: &'a [(String, Cell)],
    /// Whether it has yet to start. Those cards are a little lighter.
    pub later: bool,
}

/// How a run of letters looks.
#[derive(Clone, Copy)]
struct Style {
    size: f32,
    /// The height of a line.
    line: f32,
    color: [u8; 3],
}

impl Style {
    /// From the top of a line to what its letters stand on. The font's own height is centred in the line.
    fn base(&self, f: &Face) -> f32 {
        let em = self.size / f32::from(f.units_per_em());
        let (up, down) = (f32::from(f.ascender()) * em, -f32::from(f.descender()) * em);
        (self.line - up - down) / 2.0 + up
    }
}

enum Piece {
    /// Letters, and whether each is bold.
    Word(Vec<(char, bool)>),
    Pill(String, [u8; 3], [u8; 3]),
}

enum Mark {
    Letter { glyph: GlyphId, bold: bool, x: f32, y: f32, size: f32, color: [u8; 3] },
    Pill { x: f32, y: f32, w: f32, h: f32, color: [u8; 3] },
}

/// How much closer together two letters go than their widths say.
fn kerning(f: &Face, a: GlyphId, b: GlyphId) -> f32 {
    let Some(table) = f.tables().gpos else { return 0.0 };
    for lookup in table.lookups {
        for t in lookup.subtables.into_iter::<PositioningSubtable>() {
            let PositioningSubtable::Pair(p) = t else { continue };
            let Some(at) = p.coverage().get(a) else { continue };
            let found = match p {
                PairAdjustment::Format1 { sets, .. } => sets.get(at).and_then(|s| s.get(b)).map(|v| v.0),
                PairAdjustment::Format2 { classes, matrix, .. } => matrix.get((classes.0.get(a), classes.1.get(b))).map(|v| v.0),
            };
            if let Some(v) = found {
                return f32::from(v.x_advance);
            }
        }
    }
    0.0
}

struct Page<'a> {
    fonts: &'a [Face<'static>; 2],
    marks: Vec<Mark>,
    y: f32,
    /// The most lines one field gets.
    lines: usize,
}

impl Page<'_> {
    fn font(&self, bold: bool) -> &Face<'static> {
        &self.fonts[usize::from(bold)]
    }

    /// Places letters from `x` on, and returns where the next would go.
    fn letters(&self, word: &[(char, bool)], x: f32, y: f32, s: Style, out: &mut Vec<Mark>) -> f32 {
        let (mut x, mut before) = (x, None);
        for &(c, bold) in word {
            let f = self.font(bold);
            let em = s.size / f32::from(f.units_per_em());
            let glyph = f.glyph_index(c).unwrap_or_default();
            if let Some((b, g)) = before
                && b == bold
            {
                x += kerning(f, g, glyph) * em;
            }
            out.push(Mark::Letter { glyph, bold, x, y, size: s.size, color: s.color });
            x += f32::from(f.glyph_hor_advance(glyph).unwrap_or(0)) * em;
            before = Some((bold, glyph));
        }
        x
    }

    fn width(&self, word: &[(char, bool)], s: Style) -> f32 {
        self.letters(word, 0.0, 0.0, s, &mut vec![])
    }

    /// Writes from side to side, and then goes on below.
    fn write(&mut self, pieces: Vec<Piece>, left: f32, s: Style) {
        const PAD: f32 = 7.2;
        let right = WIDTH - 1.0 - SIDE;
        let fonts = self.fonts;
        let regular = &fonts[0];
        let base = s.base(regular);
        let space = self.width(&[(' ', false)], s);
        let small = Style { size: 12.48, line: 18.1, color: s.color };
        let (mut x, mut line, mut marks) = (left, 1, vec![]);
        let mut queue: std::collections::VecDeque<Piece> = pieces.into();
        while let Some(p) = queue.pop_front() {
            let wide = match &p {
                Piece::Word(w) => self.width(w, s),
                Piece::Pill(t, ..) => self.width(&t.chars().map(|c| (c, false)).collect::<Vec<_>>(), small) + 2.0 * PAD,
            };
            if x > left && x + wide > right {
                if line >= self.lines {
                    self.letters(&[('…', false)], x - space, self.y + base, s, &mut marks);
                    break;
                }
                (x, line) = (left, line + 1);
                self.y += s.line;
            }
            match p {
                // A word wider than the card is broken where it has to be.
                Piece::Word(mut w) if left + wide > right && w.len() > 1 => {
                    // Counted from the start, because what's left of the word can be very long.
                    let mut fits = 1;
                    while fits + 1 < w.len() && left + self.width(&w[..=fits], s) <= right {
                        fits += 1;
                    }
                    let rest = w.split_off(fits);
                    queue.push_front(Piece::Word(rest));
                    x = self.letters(&w, x, self.y + base, s, &mut marks) + space;
                }
                Piece::Word(w) => x = self.letters(&w, x, self.y + base, s, &mut marks) + space,
                Piece::Pill(t, back, color) => {
                    let (top, text) = (self.y + base - small.base(regular), t.chars().map(|c| (c, false)).collect::<Vec<_>>());
                    marks.push(Mark::Pill { x, y: top, w: wide, h: small.line, color: back });
                    self.letters(&text, x + PAD, self.y + base, Style { color, ..small }, &mut marks);
                    x += wide + space;
                }
            }
        }
        self.y += s.line;
        self.marks.extend(marks);
    }
}

fn tag(t: &Tag, look: &Shades) -> Piece {
    let back = match t.color.as_str() {
        "gray" => 0x4c5a5d,
        "brown" => 0x66493a,
        "orange" => 0x7a4c22,
        "yellow" => 0x6d5a21,
        "green" => 0x2a6247,
        "blue" => 0x26567d,
        "purple" => 0x57427a,
        "pink" => 0x733f5f,
        "red" => 0x7a3b37,
        _ => return Piece::Pill(t.name.clone(), look.tag, look.ink),
    };
    let [_, r, g, b] = u32::to_be_bytes(back);
    Piece::Pill(t.name.clone(), [r, g, b], [0xe4, 0xec, 0xec])
}

fn pieces(c: &Cell, look: &Shades) -> Vec<Piece> {
    let letters: Vec<(char, bool)> = match c {
        Cell::Tags(t) => return t.iter().map(|t| tag(t, look)).collect(),
        Cell::Text(runs) => runs.iter().flat_map(|r| r.text.chars().map(|c| (c, r.bold))).collect(),
        Cell::Dates { start, end: Some(e) } => format!("{} → {}", long(start), long(e)).chars().map(|c| (c, false)).collect(),
        Cell::Dates { start, end: None } => long(start).chars().map(|c| (c, false)).collect(),
        other => words(other).chars().map(|c| (c, false)).collect(),
    };
    split(&letters)
}

fn split(letters: &[(char, bool)]) -> Vec<Piece> {
    letters.split(|(c, _)| c.is_whitespace() && *c != '\u{a0}').filter(|w| !w.is_empty()).map(|w| Piece::Word(w.to_vec())).collect()
}

fn mix(under: &mut Rgba<u8>, over: [u8; 3], much: f32) {
    for (u, o) in under.0.iter_mut().zip(over) {
        *u = (f32::from(*u) + (f32::from(o) - f32::from(*u)) * much.clamp(0.0, 1.0)).round() as u8;
    }
}

/// How much of a pixel lies inside a rounded rectangle.
fn covered(x: f32, y: f32, (left, top, w, h): (f32, f32, f32, f32), radius: f32) -> f32 {
    let from = |v: f32, start: f32, long: f32| (v - start - long / 2.0).abs() - (long / 2.0 - radius);
    let (dx, dy) = (from(x, left, w), from(y, top, h));
    (radius - dx.max(0.0).hypot(dy.max(0.0)) - dx.max(dy).min(0.0) + 0.5).clamp(0.0, 1.0)
}

/// Lays a picture over another, with rounded corners.
fn place(out: &mut RgbaImage, img: &RgbaImage, x: f32, y: f32, radius: f32, strength: f32) {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let (left, top) = (x.round() as u32, y.round() as u32);
    for (px, py, p) in img.enumerate_pixels() {
        if let Some(under) = out.get_pixel_mut_checked(left + px, top + py) {
            let much = f32::from(p[3]) / 255.0 * strength * covered(px as f32 + 0.5, py as f32 + 0.5, (0.0, 0.0, w, h), radius);
            mix(under, [p[0], p[1], p[2]], much);
        }
    }
}

fn scaled(img: &RgbaImage, w: f32, h: f32) -> RgbaImage {
    imageops::resize(img, (w.round() as u32).max(1), (h.round() as u32).max(1), imageops::FilterType::CatmullRom)
}

/// All of a picture, as large as fits.
fn whole(img: &RgbaImage, w: f32, h: f32) -> RgbaImage {
    let by = (w / img.width() as f32).min(h / img.height() as f32);
    scaled(img, img.width() as f32 * by, img.height() as f32 * by)
}

/// The middle of a picture, filling all of the space.
fn filling(img: &RgbaImage, w: f32, h: f32) -> RgbaImage {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let by = (w / iw).max(h / ih);
    let (cw, ch) = (((w / by).round() as u32).clamp(1, img.width()), ((h / by).round() as u32).clamp(1, img.height()));
    scaled(&imageops::crop_imm(img, (img.width() - cw) / 2, (img.height() - ch) / 2, cw, ch).to_image(), w, h)
}

/// What stands in for artwork when there's only a logo, or not even that.
fn plain_cover(out: &mut RgbaImage, cover: f32, logo: Option<RgbaImage>, look: &Shades) {
    let (w, h) = (WIDTH * SHARP, cover * SHARP);
    for y in 0..h as u32 {
        for x in 0..out.width() {
            let far = ((x as f32 - w / 2.0) / (w * 1.2)).hypot(y as f32 / (h * 1.4));
            let (from, to, at) = if far < 0.6 { (look.tag, look.base, far / 0.6) } else { (look.base, look.deep, (far - 0.6) / 0.4) };
            let mut p = Rgba([from[0], from[1], from[2], 255]);
            mix(&mut p, to, at);
            out.put_pixel(x, y, p);
        }
    }
    let mark = brand::current().file("logo.png").and_then(|(_, b)| logos::read(&b).ok());
    if let Some(l) = &logo {
        let l = whole(l, 84.0 * SHARP, 84.0 * SHARP);
        let side = 84.0 * SHARP;
        let (left, top, radius) = ((w - side) / 2.0, (h - side) / 2.0 + 6.0 * SHARP, 16.0 * SHARP);
        for (x, y, p) in out.enumerate_pixels_mut().filter(|(_, y, _)| (*y as f32) < h) {
            // How far this is from the logo's edge, which a soft shadow fades across.
            let (dx, dy) = ((x as f32 - left - side / 2.0).abs() - side / 2.0 + radius, (y as f32 - top - side / 2.0).abs() - side / 2.0 + radius);
            let far = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
            mix(p, [0; 3], 0.35 / (1.0 + (far / (6.5 * SHARP)).exp()));
        }
        place(out, &l, (w - l.width() as f32) / 2.0, (h - l.height() as f32) / 2.0, 16.0 * SHARP, 1.0);
        if let Some(m) = mark {
            let m = whole(&m, 54.0 * SHARP, 40.0 * SHARP);
            place(out, &m, w - 10.0 * SHARP - m.width() as f32, h - 8.0 * SHARP - m.height() as f32, 0.0, 0.4);
        }
    } else if let Some(m) = mark {
        let m = whole(&m, 130.0 * SHARP, 130.0 * SHARP);
        place(out, &m, (w - m.width() as f32) / 2.0, (h - m.height() as f32) / 2.0, 0.0, 0.55);
    }
}

/// Follows a letter's outline.
struct Pen {
    r: Rasterizer,
    at: (f32, f32),
    start: (f32, f32),
    em: f32,
    left: f32,
    top: f32,
}

impl Pen {
    fn to(&self, x: f32, y: f32) -> (f32, f32) {
        (x * self.em + self.left, self.top - y * self.em)
    }
}

impl OutlineBuilder for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.at = self.to(x, y);
        self.start = self.at;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.to(x, y);
        self.r.draw_line(point(self.at.0, self.at.1), point(p.0, p.1));
        self.at = p;
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (c, p) = (self.to(x1, y1), self.to(x, y));
        self.r.draw_quad(point(self.at.0, self.at.1), point(c.0, c.1), point(p.0, p.1));
        self.at = p;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (c, d, p) = (self.to(x1, y1), self.to(x2, y2), self.to(x, y));
        self.r.draw_cubic(point(self.at.0, self.at.1), point(c.0, c.1), point(d.0, d.1), point(p.0, p.1));
        self.at = p;
    }
    fn close(&mut self) {
        self.r.draw_line(point(self.at.0, self.at.1), point(self.start.0, self.start.1));
        self.at = self.start;
    }
}

fn draw(out: &mut RgbaImage, f: &Face, glyph: GlyphId, x: f32, y: f32, size: f32, color: [u8; 3]) {
    let Some(b) = f.glyph_bounding_box(glyph) else { return };
    let em = size * SHARP / f32::from(f.units_per_em());
    let (x, y) = (x * SHARP, y * SHARP);
    let (left, top) = ((x + f32::from(b.x_min) * em).floor() - 1.0, (y - f32::from(b.y_max) * em).floor() - 1.0);
    let (w, h) = ((f32::from(b.x_max) - f32::from(b.x_min)) * em + 4.0, (f32::from(b.y_max) - f32::from(b.y_min)) * em + 4.0);
    let mut pen = Pen { r: Rasterizer::new(w as usize, h as usize), at: (0.0, 0.0), start: (0.0, 0.0), em, left: x - left, top: y - top };
    f.outline_glyph(glyph, &mut pen);
    pen.r.for_each_pixel_2d(|px, py, much| {
        let (px, py) = (left + px as f32, top + py as f32);
        if much > 0.0
            && px >= 0.0
            && py >= 0.0
            && let Some(under) = out.get_pixel_mut_checked(px as u32, py as u32)
        {
            // Browsers make light letters a little stronger than their outlines.
            mix(under, color, much.powf(0.8));
        }
    });
}

/// The words of a card from the top down, and how far down the icon is.
fn written<'a>(c: &Card, fonts: &'a [Face<'static>; 2], look: &Shades, icon: bool, lines: usize) -> (Page<'a>, f32) {
    let mut page = Page { fonts, marks: vec![], y: 0.0, lines };
    let text = Style { size: 13.76, line: 21.33, color: look.gentle };
    let bold = Style { size: 15.68, line: 21.95, color: look.ink };
    let left = 1.0 + SIDE;
    let mut icon_at = 0.0;
    // Tags share a row with those of the next field, which leaves more room for words.
    let mut tags = vec![];
    for i in 0..=c.lines.len() {
        let title = i == c.title_at.min(c.lines.len());
        let next = c.lines.get(i).map(|(_, v)| v);
        if !tags.is_empty() && (title || !matches!(next, Some(Cell::Tags(_)))) {
            page.write(std::mem::take(&mut tags), left, text);
            page.y += GAP;
        }
        if title {
            icon_at = page.y;
            let name: Vec<_> = if c.title.is_empty() { "Unnamed" } else { c.title }.chars().map(|c| (c, true)).collect();
            page.write(split(&name), if icon { left + ICON + 8.0 } else { left }, bold);
            page.y = page.y.max(icon_at + if icon { ICON } else { 0.0 }) + GAP;
        }
        let Some(v) = next else { continue };
        let all = pieces(v, look);
        if matches!(v, Cell::Tags(_)) {
            tags.extend(all);
        } else if !all.is_empty() {
            page.write(all, left, text);
            page.y += GAP;
        }
    }
    if !tags.is_empty() {
        page.write(tags, left, text);
        page.y += GAP;
    }
    page.y -= GAP;
    (page, icon_at)
}

/// Whether the font has every letter of these.
pub fn can_write(title: &str, lines: &[(String, Cell)]) -> bool {
    let known = |t: &str| FONTS.as_ref().is_some_and(|f| t.chars().all(|c| c.is_whitespace() || f[0].glyph_index(c).is_some()));
    known(title) && lines.iter().all(|(_, v)| known(&words(v)))
}

/// The card as a PNG. Nothing if it has letters the font doesn't, which a chat app can show better itself.
pub fn card(c: &Card) -> Option<Vec<u8>> {
    let fonts = FONTS.as_ref()?;
    let look = brand::current().shades();
    if !can_write(c.title, c.lines) {
        return None;
    }
    let icon = c.icon.and_then(|b| logos::read(b).ok());
    let room = HEIGHT - 2.0 - ABOVE - BELOW - COVER.0;
    let mut most = LINES;
    let (page, icon_at) = loop {
        let done = written(c, fonts, &look, icon.is_some(), most);
        if done.0.y <= room || most == 2 {
            break done;
        }
        most -= 1;
    };
    let cover = (COVER.0 + room - page.y).clamp(COVER.0, COVER.1);
    // Where the words begin.
    let down = 1.0 + cover + ABOVE;
    let (w, h) = (WIDTH * SHARP, ((down + page.y + BELOW + 1.0).max(HEIGHT) * SHARP).round());
    let back = if c.later { look.later } else { look.deep };
    let mut out = RgbaImage::from_pixel(w as u32, h as u32, Rgba([back[0], back[1], back[2], 255]));
    match &c.art {
        Art::Picture(b) => match logos::read(b) {
            Ok(img) => place(&mut out, &filling(&img, w, (cover + 1.0) * SHARP), 0.0, 0.0, 0.0, 1.0),
            Err(_) => plain_cover(&mut out, cover, icon.clone(), &look),
        },
        Art::Poster(b) => match logos::stand_in(b, true, [0; 3], (w as u32, ((cover + 1.0) * SHARP) as u32)).and_then(|b| logos::read(&b)) {
            Ok(img) => place(&mut out, &img, 0.0, 0.0, 0.0, 1.0),
            Err(_) => plain_cover(&mut out, cover, icon.clone(), &look),
        },
        Art::Logo(b) => plain_cover(&mut out, cover, logos::read(b).ok(), &look),
        Art::None => plain_cover(&mut out, cover, None, &look),
    }
    if let Some(i) = icon {
        let (left, y) = (1.0 + SIDE, down + icon_at);
        let side = ICON * SHARP;
        let i = whole(&i, side, side);
        place(&mut out, &i, left * SHARP + (side - i.width() as f32) / 2.0, y * SHARP + (side - i.height() as f32) / 2.0, 4.0 * SHARP, 1.0);
    }
    for m in &page.marks {
        match *m {
            Mark::Pill { x, y, w, h, color } => {
                let (x, y, w, h) = (x * SHARP, (down + y) * SHARP, w * SHARP, h * SHARP);
                for py in y as u32..=(y + h) as u32 {
                    for px in x as u32..=(x + w) as u32 {
                        if let Some(p) = out.get_pixel_mut_checked(px, py) {
                            mix(p, color, covered(px as f32 + 0.5, py as f32 + 0.5, (x, y, w, h), 4.0 * SHARP));
                        }
                    }
                }
            }
            Mark::Letter { glyph, bold, x, y, size, color } => draw(&mut out, &fonts[usize::from(bold)], glyph, x, down + y, size, color),
        }
    }
    // The border, and nothing at all outside the rounded corners.
    for (x, y, p) in out.enumerate_pixels_mut() {
        let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
        let inner = covered(x, y, (SHARP, SHARP, w - 2.0 * SHARP, h - 2.0 * SHARP), (RADIUS - 1.0) * SHARP);
        if inner < 1.0 {
            let mut edge = Rgba([back[0], back[1], back[2], 255]);
            mix(&mut edge, look.ink, 0.17);
            mix(p, [edge[0], edge[1], edge[2]], 1.0 - inner);
            p[3] = (covered(x, y, (0.0, 0.0, w, h), RADIUS * SHARP) * 255.0).round() as u8;
        }
    }
    logos::encode(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(title: &str, text: &str) -> Option<Vec<u8>> {
        let lines = [("Category".into(), Cell::Tags(vec![Tag { name: "Television".into(), color: "blue".into() }])), ("Logline".into(), Cell::Plain(text.into()))];
        card(&Card { title, title_at: 0, icon: None, art: Art::None, lines: &lines, later: false })
    }

    #[test]
    fn cards_have_one_shape() {
        let size = |t: &str| logos::dimensions(&plain("Shōgun", t).unwrap()).unwrap();
        for text in ["", "Short.", &"Quite a lot of words. ".repeat(25), &"word ".repeat(5000), &"w".repeat(900)] {
            assert_eq!(size(text), SIZE);
        }
    }

    #[test]
    fn tags_share_a_row_and_long_text_is_cut() {
        let fonts = FONTS.as_ref().unwrap();
        let look = brand::current().shades();
        let tag = |n: &str| (String::new(), Cell::Tags(vec![Tag { name: n.into(), color: "blue".into() }]));
        let high = |lines: &[(String, Cell)], most| written(&Card { title: "x", title_at: 0, icon: None, art: Art::None, lines, later: false }, fonts, &look, false, most).0.y;
        assert_eq!(high(&[tag("S03"), tag("Thu")], 12), high(&[tag("S03")], 12));
        let text = [(String::new(), Cell::Plain("word ".repeat(500)))];
        assert!(high(&text, 4) < high(&text, 5));
    }

    #[test]
    fn unknown_letters_are_left_to_others() {
        assert!(plain("오징어 게임", "x").is_none());
        assert!(plain("", "").is_some());
    }

    #[test]
    fn letters_are_kerned() {
        let f = &FONTS.as_ref().unwrap()[0];
        let g = |c| f.glyph_index(c).unwrap();
        assert!(kerning(f, g('A'), g('V')) < 0.0);
        assert_eq!(kerning(f, g('n'), g('n')), 0.0);
    }
}
