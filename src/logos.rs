//! Platform logos: which one to use, and drawing one when none exists.

use crate::{
    App,
    db::text,
    error::{Fail, Res},
    pictures::{KEPT, id_in},
    tmdb::{Kind, list, s},
    tracker::{OTHER, is_studio},
    vals,
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use image::{DynamicImage, ImageFormat, ImageReader, Limits, Rgba, RgbaImage, imageops};
use std::io::Cursor;

const SIZE: u32 = 256;

/// Movies show the studio and television shows the streaming service, so "Paramount" needs one of each.
const MOVIE: &str = "movie:";

/// The name a logo is stored under.
pub fn slot(kind: Kind, platform: &str) -> String {
    // A film released by a streaming service uses that service's usual logo.
    if kind == Kind::Movie && is_studio(platform) { format!("{MOVIE}{platform}") } else { platform.into() }
}

/// What drawn logos are stored as. Changing the name when their look changes means older ones are drawn again.
const DRAWN: &str = "framed";

#[derive(Clone)]
pub enum Logo {
    Png { bytes: Vec<u8>, custom: bool },
    Emoji { id: String, url: String },
    None,
}

/// One card on the Logos page.
pub struct Card {
    pub kind: Kind,
    pub platform: String,
    pub slot: String,
    pub logo: Logo,
}

impl Card {
    /// "Other" is left out because its logo differs from title to title.
    pub fn missing(&self) -> bool {
        matches!(self.logo, Logo::None) && self.platform != OTHER
    }
}

impl App {
    /// A card for every Studio/Platform option on any connected tracker, television first.
    pub async fn logo_cards(&self) -> Res<Vec<Card>> {
        let mut platforms = vec![];
        for t in self.trackers().await? {
            for p in self.fields(&t.source).await?.into_iter().filter(|f| f.name == "Studio/Platform").flat_map(|f| f.options) {
                if !platforms.contains(&p) {
                    platforms.push(p);
                }
            }
        }
        // Paramount and MGM make films and also run streaming services, so they appear in both groups.
        let both = ["Paramount", "MGM"];
        let mut out = vec![];
        for kind in [Kind::Tv, Kind::Movie] {
            for p in platforms.iter().filter(|p| is_studio(p) == (kind == Kind::Movie) || (kind == Kind::Tv && both.contains(&p.as_str()))) {
                let slot = slot(kind, p);
                out.push(Card { kind, platform: p.clone(), logo: self.logo(&slot).await?, slot });
            }
        }
        Ok(out)
    }

    /// Fetches a logo for every card without one. One failure must not stop the rest.
    pub async fn fetch_missing_logos(&self) -> Res<(usize, Vec<String>)> {
        let (mut got, mut failed) = (0, vec![]);
        for c in self.logo_cards().await?.into_iter().filter(Card::missing) {
            let one = async {
                let mut maker = self.maker_by_name(c.kind, &c.platform).await?;
                if maker.is_none() && c.kind == Kind::Tv {
                    // An option the app doesn't know could be a studio as easily as a network.
                    maker = self.maker_by_name(Kind::Movie, &c.platform).await?;
                }
                self.draw_logo(&c.slot, maker.as_deref(), true).await
            };
            match one.await {
                Ok(Logo::Png { .. }) => got += 1,
                Ok(_) => failed.push(c.platform),
                Err(f) => {
                    f.log();
                    failed.push(c.platform);
                }
            }
        }
        Ok((got, failed))
    }

    async fn stored_logo(&self, platform: &str, kind: &str) -> Res<Option<Vec<u8>>> {
        let r = self.db().row("SELECT png FROM logos WHERE platform = ? AND kind = ?", vals![platform, kind]).await?;
        let Some(kept) = r.map(|r| text(&r, "png")) else { return Ok(None) };
        match kept.strip_prefix(KEPT) {
            Some(id) => Ok(Some(self.picture_bytes(id).await?.1)),
            // Logos saved by earlier versions are in the table itself.
            None => Ok(B64.decode(kept).ok()),
        }
    }

    /// The logo the app holds, without asking Notion for one. A drawn logo is only used if nobody chose their own.
    pub async fn kept_logo(&self, platform: &str) -> Res<Option<Vec<u8>>> {
        match self.stored_logo(platform, "custom").await? {
            Some(png) => Ok(Some(png)),
            None => self.stored_logo(platform, DRAWN).await,
        }
    }

    pub async fn save_logo(&self, platform: &str, kind: &str, png: &[u8]) -> Res<()> {
        let kept = self.save_picture(png.to_vec()).await?;
        let id = id_in(&kept).unwrap_or_default();
        self.db()
            .put("UPDATE logos SET kind = ?, png = ? WHERE platform = ?", "INSERT INTO logos (kind, png, platform) VALUES (?, ?, ?)", vals![kind, format!("{KEPT}{id}"), platform])
            .await
    }

    /// Moves logos saved by earlier versions in with the other pictures.
    pub async fn gather_logos(&self) -> Res<()> {
        for r in self.db().rows("SELECT platform, kind, png FROM logos", &[]).await? {
            if let Some(png) = B64.decode(text(&r, "png")).ok().filter(|_| !text(&r, "png").starts_with(KEPT)) {
                self.save_logo(&text(&r, "platform"), &text(&r, "kind"), &png).await?;
            }
        }
        Ok(())
    }

    /// A custom logo always wins, and nothing here ever replaces one.
    pub async fn logo(&self, platform: &str) -> Res<Logo> {
        if let Some(bytes) = self.stored_logo(platform, "custom").await? {
            return Ok(Logo::Png { bytes, custom: true });
        }
        if let Some((id, url)) = self.workspace_emoji(platform).await {
            return Ok(Logo::Emoji { id, url });
        }
        if let Some(bytes) = self.stored_logo(platform, DRAWN).await? {
            return Ok(Logo::Png { bytes, custom: false });
        }
        Ok(Logo::None)
    }

    /// Changes whenever this logo does, without reading the picture itself.
    pub async fn logo_mark(&self, platform: &str) -> Res<String> {
        let kept = self.db().row("SELECT kind, png FROM logos WHERE platform = ?", vals![platform]).await?;
        let custom = kept.as_ref().is_some_and(|r| text(r, "kind") == "custom");
        if !custom && let Some((id, _)) = self.workspace_emoji(platform).await {
            return Ok(id);
        }
        Ok(kept.map(|r| text(&r, "png")).unwrap_or_default())
    }

    /// Draws a logo from TMDB and, if asked, keeps it for next time.
    pub async fn draw_logo(&self, slot: &str, maker: Option<&str>, keep: bool) -> Res<Logo> {
        let app = match slot.starts_with(MOVIE) {
            true => None,
            false => {
                let apps = self.tmdb("watch/providers/tv", &[("watch_region", "US")]).await?;
                list(&apps["results"]).iter().find(|p| p["provider_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(slot))).and_then(|p| s(&p["logo_path"]))
            }
        };
        let png = match (app, maker) {
            (Some(path), _) => square(&self.tmdb_image(&path).await?)?,
            (None, Some(path)) => tile(&self.tmdb_image(path).await?)?,
            (None, None) => return Ok(Logo::None),
        };
        if keep {
            self.save_logo(slot, DRAWN, &png).await?;
        }
        Ok(Logo::Png { bytes: png, custom: false })
    }

    async fn workspace_emoji(&self, platform: &str) -> Option<(String, String)> {
        if self.own() {
            return None;
        }
        let mut cache = self.emoji.lock().await;
        if cache.as_ref().is_none_or(|(at, _)| at.elapsed().as_secs() > 600) {
            let list_of = self.notion_get("custom_emojis?page_size=100").await.ok()?;
            let all = list(&list_of["results"]).iter().filter_map(|e| Some((squash(&s(&e["name"])?), s(&e["id"])?, s(&e["url"]).unwrap_or_default()))).collect();
            *cache = Some((std::time::Instant::now(), all));
        }
        cache.as_ref()?.1.iter().filter_map(|e| Some((emoji_rank(&e.0, platform)?, e))).min_by_key(|(rank, _)| *rank).map(|(_, (_, id, url))| (id.clone(), url.clone()))
    }
}

/// How well an emoji's squashed name suits a platform, lowest best. None if it's for something else.
fn emoji_rank(name: &str, platform: &str) -> Option<usize> {
    let own = squash(platform);
    // The Lorehounds named these emojis after the service rather than the platform option.
    let other = match own.as_str() {
        "amazon" => Some("prime"),
        "hbomax" => Some("hbo"),
        _ => None,
    };
    [Some(own.as_str()), other].into_iter().flatten().position(|n| name == n || name.strip_prefix('s') == Some(n))
}

fn squash(name: &str) -> String {
    name.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// The most pixels an image may have. Each takes at least four bytes once it is opened, however small the file is.
const PIXELS: u64 = 3000 * 1700;

pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?.into_dimensions().ok()
}

fn openable(size: (u32, u32)) -> bool {
    u64::from(size.0) * u64::from(size.1) <= PIXELS
}

/// Decodes an untrusted image. Size limits stop small files that expand to fill memory, and
/// SVG is not accepted because it can carry scripts.
pub fn read(bytes: &[u8]) -> Res<RgbaImage> {
    let bad = |_| Fail::bad("That image could not be read. Use a PNG, JPEG or WebP file up to 4096 pixels wide.");
    if dimensions(bytes).is_some_and(|d| !openable(d)) {
        return Err(Fail::bad("That image is too large. Use one of at most 5 megapixels, such as 2200 by 2200."));
    }
    let mut r = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|_| Fail::bad("That image could not be read."))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(48 << 20);
    r.limits(limits);
    Ok(r.decode().map_err(bad)?.into_rgba8())
}

/// How wide artwork is kept, in pixels.
const WIDE: u32 = 1600;

/// Makes very large artwork small enough to load quickly. Anything already reasonable is kept exactly as it was.
pub fn lighter(bytes: Vec<u8>) -> Vec<u8> {
    const FINE: usize = 1 << 20;
    if bytes.len() <= FINE {
        return bytes;
    }
    // Large dimensions would need more memory than the app is usually given, so those are kept as they are.
    let Some((w, h)) = dimensions(&bytes).filter(|d| openable(*d)) else { return bytes };
    let Ok(img) = read(&bytes) else { return bytes };
    let img = if w > WIDE { imageops::resize(&img, WIDE, (h * WIDE / w).max(1), imageops::FilterType::Triangle) } else { img };
    jpeg(img).ok().filter(|made| made.len() < bytes.len()).unwrap_or(bytes)
}

/// Artwork someone uploaded: no wider than it is ever shown, and made anew, which leaves out what cameras add, such as where a photo was taken.
pub fn artwork(bytes: &[u8]) -> Res<Vec<u8>> {
    let img = read(bytes)?;
    let (w, h) = img.dimensions();
    let img = if w > WIDE { imageops::resize(&img, WIDE, (h * WIDE / w).max(1), imageops::FilterType::Triangle) } else { img };
    // JPEG has no clear areas, and turns them black.
    if img.pixels().any(|p| p[3] < 255) { encode(img) } else { jpeg(img) }
}

fn jpeg(img: RgbaImage) -> Res<Vec<u8>> {
    let mut out = Cursor::new(vec![]);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 86)
        .encode_image(&DynamicImage::ImageRgba8(img).into_rgb8())
        .map_err(|e| Fail::new(500, "The picture could not be saved.").detail(e))?;
    Ok(out.into_inner())
}

/// Draws what stands in for missing artwork, for places that can't lay out a page: a poster over a blurred copy of itself, or a logo on a plain color.
pub fn stand_in(picture: &[u8], poster: bool, back: [u8; 3], size: (u32, u32)) -> Res<Vec<u8>> {
    let img = read(picture)?;
    let (w, h) = img.dimensions();
    let mut out = if poster {
        let band = (w * size.1 / size.0).clamp(1, h);
        // Shrinking it to a few pixels and back is a blur that costs next to nothing.
        let mut tiny = imageops::resize(&*imageops::crop_imm(&img, 0, (h - band) / 2, w, band), 24, 14, imageops::FilterType::Triangle);
        tiny.pixels_mut().for_each(|p| *p = Rgba([0, 1, 2, 3].map(|i| if i == 3 { 255 } else { (p[i] as f32 * 0.55) as u8 })));
        imageops::resize(&tiny, size.0, size.1, imageops::FilterType::CatmullRom)
    } else {
        RgbaImage::from_pixel(size.0, size.1, Rgba([back[0], back[1], back[2], 255]))
    };
    let scale = (if poster { size.1 as f32 } else { 200.0 } / h as f32).min(size.0 as f32 / w as f32);
    let to = |n: u32| ((n as f32 * scale) as u32).max(1);
    let front = imageops::resize(&img, to(w), to(h), imageops::FilterType::Lanczos3);
    imageops::overlay(&mut out, &front, (size.0 as i64 - front.width() as i64) / 2, (size.1 as i64 - front.height() as i64) / 2);
    jpeg(out)
}

/// How much of a pixel lies inside a centred rounded square. Fading over one pixel keeps the curve smooth.
fn inside(x: u32, y: u32, side: f32, radius: f32) -> f32 {
    let from_corner = |v: u32| ((v as f32 + 0.5 - SIZE as f32 / 2.0).abs() - (side / 2.0 - radius)).max(0.0);
    (radius - from_corner(x).hypot(from_corner(y)) + 0.5).clamp(0.0, 1.0)
}

/// Gives a logo the look of the tracker's own ones: rounded, inside a white border, with a thin
/// clear margin. The sizes were measured from those images.
fn frame(img: &RgbaImage) -> RgbaImage {
    const OUTER: (f32, f32) = (248.0, 50.0);
    const INNER: (f32, f32) = (220.0, 38.0);
    let side = INNER.0 as u32;
    let logo = centred(&imageops::resize(img, side, side, imageops::FilterType::Lanczos3), Rgba([255; 4]));
    RgbaImage::from_fn(SIZE, SIZE, |x, y| {
        let (p, show) = (logo.get_pixel(x, y), inside(x, y, INNER.0, INNER.1));
        let mix = |c: u8| (c as f32 * show + 255.0 * (1.0 - show)).round() as u8;
        Rgba([mix(p[0]), mix(p[1]), mix(p[2]), (inside(x, y, OUTER.0, OUTER.1) * 255.0).round() as u8])
    })
}

pub fn encode(img: RgbaImage) -> Res<Vec<u8>> {
    let mut out = Cursor::new(vec![]);
    DynamicImage::ImageRgba8(img).write_to(&mut out, ImageFormat::Png).map_err(|e| Fail::new(500, "The logo could not be saved.").detail(e))?;
    Ok(out.into_inner())
}

fn fit(img: &RgbaImage, side: u32) -> RgbaImage {
    let scale = side as f32 / img.width().max(img.height()).max(1) as f32;
    let to = |n: u32| ((n as f32 * scale) as u32).max(1);
    imageops::resize(img, to(img.width()), to(img.height()), imageops::FilterType::Lanczos3)
}

fn centred(img: &RgbaImage, back: Rgba<u8>) -> RgbaImage {
    let mut out = RgbaImage::from_pixel(SIZE, SIZE, back);
    imageops::overlay(&mut out, img, (SIZE - img.width()) as i64 / 2, (SIZE - img.height()) as i64 / 2);
    out
}

/// An uploaded logo: kept in the shape it was made, but re-encoded, which also drops any hidden data in the original file.
pub fn custom(bytes: &[u8]) -> Res<Vec<u8>> {
    encode(centred(&fit(&read(bytes)?, SIZE), Rgba([0, 0, 0, 0])))
}

/// The server's own logo, in its own shape and no larger than a sharp screen needs. Every page has it, so its size matters.
pub fn wordmark(bytes: &[u8]) -> Res<Vec<u8>> {
    const MOST: (u32, u32) = (840, 400);
    let img = read(bytes)?;
    let (w, h) = img.dimensions();
    let scale = (MOST.0 as f32 / w as f32).min(MOST.1 as f32 / h as f32);
    let to = |n: u32| ((n as f32 * scale) as u32).max(1);
    encode(if scale < 1.0 { imageops::resize(&img, to(w), to(h), imageops::FilterType::Lanczos3) } else { img })
}

fn square(bytes: &[u8]) -> Res<Vec<u8>> {
    encode(frame(&centred(&fit(&read(bytes)?, SIZE), Rgba([255; 4]))))
}

/// A wide wordmark centred on whichever of black or white makes it easier to see.
fn tile(bytes: &[u8]) -> Res<Vec<u8>> {
    let img = read(bytes)?;
    let (sum, n) = img.pixels().filter(|p| p[3] > 128).fold((0f32, 0f32), |(sum, n), p| (sum + 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32, n + 1.0));
    let back = if sum / n.max(1.0) > 110.0 { Rgba([0, 0, 0, 255]) } else { Rgba([255, 255, 255, 255]) };
    encode(frame(&centred(&fit(&img, SIZE * 82 / 100), back)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        RgbaImage::from_pixel(w, h, Rgba(c)).write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn emoji_names() {
        assert_eq!(emoji_rank(&squash("s_prime"), "Amazon"), Some(1));
        assert_eq!(emoji_rank(&squash("s_hbo"), "HBO Max"), Some(1));
        assert_eq!(emoji_rank(&squash("HBO Max"), "HBO Max"), Some(0));
        assert_eq!(emoji_rank(&squash("s_max"), "HBO Max"), None);
        assert_eq!(emoji_rank(&squash("s_netflix"), "Netflix"), Some(0));
        assert_eq!(emoji_rank(&squash("s_prime"), "Netflix"), None);
    }

    #[test]
    fn logos_are_square_pngs() {
        for made in [custom(&png(600, 200, [9, 9, 9, 255])).unwrap(), tile(&png(600, 200, [255; 4])).unwrap(), square(&png(80, 80, [1, 2, 3, 255])).unwrap()] {
            assert_eq!(read(&made).unwrap().dimensions(), (SIZE, SIZE));
        }
        let dark_back = read(&tile(&png(600, 200, [255; 4])).unwrap()).unwrap();
        assert_eq!(dark_back.get_pixel(128, 40).0, [0, 0, 0, 255]);
        assert_eq!((dark_back.get_pixel(128, 10).0, dark_back.get_pixel(0, 0)[3], dark_back.get_pixel(12, 12)[3]), ([255; 4], 0, 0), "white border, clear corners");
        // Where the left edge starts on a few rows of the tracker's own icons, so a change to the corner is noticed.
        for (y, edge) in [(9, 31), (15, 22), (21, 16), (27, 11), (33, 8), (39, 6), (60, 4)] {
            let ours = (0..SIZE).find(|x| dark_back.get_pixel(*x, y)[3] > 128).unwrap();
            assert!(ours.abs_diff(edge) <= 1, "row {y} starts at {ours}, not {edge}");
        }
    }

    #[test]
    fn wordmarks_keep_their_shape() {
        let size = |w, h| dimensions(&wordmark(&png(w, h, [9; 4])).unwrap()).unwrap();
        assert_eq!((size(635, 285), size(1680, 200), size(100, 800), size(3000, 1)), ((635, 285), (840, 100), (50, 400), (840, 1)));
        assert!(wordmark(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_err());
    }

    #[test]
    fn stand_ins_are_as_wide_as_artwork() {
        for (w, h, poster) in [(342, 513, true), (256, 256, false), (2000, 10, true), (10, 2000, true)] {
            let made = stand_in(&png(w, h, [200, 90, 30, 255]), poster, [1, 2, 3], (780, 439)).unwrap();
            assert_eq!(dimensions(&made), Some((780, 439)), "{w} by {h}");
        }
    }

    #[test]
    fn uploaded_artwork_is_made_anew() {
        let made = artwork(&png(2000, 1000, [9, 9, 9, 255])).unwrap();
        assert_eq!((dimensions(&made), crate::pictures::mime_of(&made)), (Some((1600, 800)), Some("image/jpeg")));
        let clear = artwork(&png(300, 200, [9, 9, 9, 0])).unwrap();
        assert_eq!((dimensions(&clear), crate::pictures::mime_of(&clear)), (Some((300, 200)), Some("image/png")));
        assert!(artwork(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_err());
    }

    #[test]
    fn hostile_files_are_refused() {
        assert!(custom(b"<svg xmlns='http://www.w3.org/2000/svg'><script/></svg>").is_err());
        assert!(custom(&png(5000, 1, [0; 4])).is_err());
        assert!(custom(&png(3000, 3000, [0; 4])).is_err(), "small as a file, but not once it's open");
        assert!(custom(b"").is_err());
    }
}
