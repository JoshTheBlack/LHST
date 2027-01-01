//! The name, pictures and colors of whoever runs this server. An administrator picks three colors,
//! and every other shade is worked out from them, here and in the stylesheet.

use crate::{
    App,
    admin::Upload,
    auth::{Admin, User, check_csrf},
    crypto,
    db::json,
    error::{Fail, Res},
    logos,
    pages::{csrf, page},
    vals,
};
use axum::{
    body::Bytes,
    extract::{Multipart, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use maud::{Html as Markup, html};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock, RwLock};
use utoipa::ToSchema;

/// What an administrator chooses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Look {
    /// Shown in the browser's tab, on the sign-in page, and in place of the logo when there is none.
    pub name: String,
    /// The color behind everything, as `#rrggbb`. Text turns dark or light to suit it.
    pub background: String,
    /// The color of buttons and of whatever is selected, as `#rrggbb`.
    pub accent: String,
    /// The color of what airs next and of things that need attention, as `#rrggbb`.
    pub highlight: String,
}

impl Default for Look {
    fn default() -> Self {
        Self { name: "Show Tracker".into(), background: "#01343b".into(), accent: "#d3cdca".into(), highlight: "#e2b27c".into() }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Image {
    /// The wide logo in the menu and on the sign-in page.
    Logo,
    /// The small square one in the browser's tab.
    Icon,
}

impl Image {
    /// What it is saved under in the settings.
    fn setting(self) -> &'static str {
        match self {
            Image::Logo => "brand_logo",
            Image::Icon => "brand_icon",
        }
    }
}

/// The look in use, ready to be sent. The pictures are small, and kept here because every page shows them to everyone.
pub struct Brand {
    pub look: Look,
    theme: Theme,
    logo: Option<(Bytes, u32, u32)>,
    icon: Option<Bytes>,
    /// Part of every address below, so browsers fetch them again as soon as something changes.
    version: String,
}

/// The colors of a card, as red, green and blue.
pub struct Shades {
    pub base: [u8; 3],
    pub ink: [u8; 3],
    pub gentle: [u8; 3],
    pub deep: [u8; 3],
    /// Behind a title that has yet to start.
    pub later: [u8; 3],
    pub tag: [u8; 3],
}

/// Shared by the whole program, because pages are also made where there is no access to the app, such as for errors.
static CURRENT: LazyLock<RwLock<Arc<Brand>>> = LazyLock::new(|| RwLock::new(Arc::new(Brand::new(Look::default(), None, None))));

pub fn current() -> Arc<Brand> {
    CURRENT.read().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Brand {
    fn new(look: Look, logo: Option<Vec<u8>>, icon: Option<Vec<u8>>) -> Self {
        // A look saved by another version might not pass today's rules, and the app has to show something.
        let (look, theme) = match Theme::of(&look) {
            Ok(t) => (look, t),
            Err(_) => (Look { name: look.name, ..Look::default() }, Theme::default()),
        };
        let version =
            crypto::hash(&[theme.css(), logo.as_deref().map(crypto::hash_bytes).unwrap_or_default(), icon.as_deref().map(crypto::hash_bytes).unwrap_or_default()].concat());
        let logo = logo.and_then(|b| logos::dimensions(&b).map(|(w, h)| (b.into(), w, h)));
        Self { look, theme, logo, icon: icon.map(Into::into), version: version.chars().take(12).collect() }
    }

    fn at(&self, file: &str) -> String {
        format!("/assets/{file}?v={}", self.version)
    }

    pub fn has(&self, image: Image) -> bool {
        match image {
            Image::Logo => self.logo.is_some(),
            Image::Icon => self.icon.is_some(),
        }
    }

    /// The shades `app.css` works out from the theme, for what is drawn outside a browser.
    pub fn shades(&self) -> Shades {
        let (base, ink) = (self.theme.background.lab(), self.theme.text.lab());
        let rise = if self.theme.dark() { 1.0 } else { -0.5 };
        let shade = |up: f32, tint: f32| Color::from_lab([base[0] + up * rise, base[1] * tint, base[2] * tint]);
        let gentle = Color::from_lab([0, 1, 2].map(|i| ink[i] * 0.86 + base[i] * 0.14));
        let bytes = |c: Color| [c.0, c.1, c.2];
        Shades {
            base: bytes(self.theme.background),
            ink: bytes(self.theme.text),
            gentle: bytes(gentle),
            deep: bytes(shade(-0.018, 1.0)),
            later: bytes(shade(0.077, 1.1)),
            tag: bytes(shade(0.13, 1.2)),
        }
    }

    /// What goes in the head of every page.
    pub fn head(&self) -> Markup {
        html! {
            meta name="color-scheme" content=(self.theme.scheme());
            link rel="stylesheet" href=(self.at("theme.css")) data-theme;
            link rel="icon" href=(self.icon_link());
        }
    }

    /// Changes whenever the look does.
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn icon_link(&self) -> String {
        self.at(if self.icon.is_some() { "icon.png" } else { "icon.svg" })
    }

    /// The logo, if there is one, for places that do without when there isn't.
    pub fn mark(&self, alt: &str) -> Option<Markup> {
        self.logo.as_ref().map(|(_, w, h)| html! { img .mark src=(self.at("logo.png")) alt=(alt) width=(w) height=(h); })
    }

    /// The logo, or the name in its place.
    pub fn mark_or_name(&self) -> Markup {
        self.mark(&self.look.name).unwrap_or_else(|| html! { span .name { (self.look.name) } })
    }

    /// The files whose contents depend on the look.
    pub fn file(&self, name: &str) -> Option<(&'static str, Bytes)> {
        Some(match name {
            "theme.css" => (CSS, self.theme.css().into()),
            "logo.png" => ("image/png", self.logo.as_ref()?.0.clone()),
            "icon.png" => ("image/png", self.icon.clone()?),
            "icon.svg" => ("image/svg+xml", self.theme.icon().into()),
            _ => return None,
        })
    }
}

// ---- Colors ----

const CSS: &str = "text/css; charset=utf-8";

#[derive(Clone, Copy, Debug, PartialEq)]
struct Color(u8, u8, u8);

/// How much light a part of a color stands for, from 0 to 1.
fn linear(v: u8) -> f32 {
    match f32::from(v) / 255.0 {
        v if v <= 0.04045 => v / 12.92,
        v => ((v + 0.055) / 1.055).powf(2.4),
    }
}

const LIGHT_TEXT: Color = Color(0xe9, 0xef, 0xef);
const DARK_TEXT: Color = Color(0x1a, 0x1d, 0x1e);

impl Color {
    /// Only the exact form is accepted, because this ends up inside a stylesheet.
    fn read(s: &str) -> Option<Self> {
        let hex = s.strip_prefix('#').filter(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
        let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
        Some(Self(r, g, b))
    }

    /// The color in Oklab, where equal steps look equal. The constants are those of the CSS standard.
    fn lab(self) -> [f32; 3] {
        let [r, g, b] = [self.0, self.1, self.2].map(linear);
        let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
        let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
        let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
        [0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s, 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s, 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s]
    }

    fn from_lab([l, a, b]: [f32; 3]) -> Self {
        let long = (l + 0.396_337_78 * a + 0.215_803_76 * b).powi(3);
        let mid = (l - 0.105_561_346 * a - 0.063_854_17 * b).powi(3);
        let short = (l - 0.089_484_18 * a - 1.291_485_5 * b).powi(3);
        let byte = |v: f32| {
            let v = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
            (v.clamp(0.0, 1.0) * 255.0).round() as u8
        };
        Self(
            byte(4.076_741_7 * long - 3.307_711_6 * mid + 0.230_969_94 * short),
            byte(-1.268_438 * long + 2.609_757_4 * mid - 0.341_319_4 * short),
            byte(-0.004_196_086_3 * long - 0.703_418_6 * mid + 1.707_614_7 * short),
        )
    }

    /// Relative luminance, as the web accessibility guidelines define it.
    fn brightness(self) -> f32 {
        0.2126 * linear(self.0) + 0.7152 * linear(self.1) + 0.0722 * linear(self.2)
    }

    /// From 1 for the same color to 21 for black on white.
    fn contrast(self, other: Self) -> f32 {
        let (a, b) = (self.brightness(), other.brightness());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// What to write in on top of this color: `like` if that can be read, or else black or white.
    fn text(self, like: Self) -> Self {
        let (black, white) = (Self(0, 0, 0), Self(255, 255, 255));
        if self.contrast(like) >= READABLE {
            like
        } else if self.contrast(black) > self.contrast(white) {
            black
        } else {
            white
        }
    }
}

impl std::fmt::Display for Color {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

/// The least contrast the accessibility guidelines allow for text, and for things that aren't text.
const READABLE: f32 = 4.5;
const VISIBLE: f32 = 3.0;
/// Higher for the background, because panels are a little lighter or darker than it, and hints are fainter than the text.
const COMFORTABLE: f32 = 8.0;

struct Theme {
    background: Color,
    text: Color,
    accent: Color,
    highlight: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::of(&Look::default()).expect("the look the app comes with passes its own rules")
    }
}

impl Theme {
    /// Refuses colors that would leave something unreadable, as that could include the page for changing them back.
    fn of(look: &Look) -> Res<Self> {
        let read = |what: &str, v: &str| Color::read(v).ok_or_else(|| Fail::bad(format!("The {what} has to be a color like #01343b.")));
        let (background, accent, highlight) = (read("background", &look.background)?, read("accent", &look.accent)?, read("highlight", &look.highlight)?);
        let text = if background.contrast(LIGHT_TEXT) > background.contrast(DARK_TEXT) { LIGHT_TEXT } else { DARK_TEXT };
        if background.contrast(text) < COMFORTABLE {
            return Err(Fail::bad("Text would be hard to read on that background. Pick a darker or a lighter one."));
        }
        let towards = if text == LIGHT_TEXT { "lighter" } else { "darker" };
        if background.contrast(accent) < VISIBLE {
            return Err(Fail::bad(format!("The accent is too close to the background. Pick a {towards} one.")));
        }
        if background.contrast(highlight) < READABLE {
            return Err(Fail::bad(format!("The highlight is too close to the background. Pick a {towards} one.")));
        }
        Ok(Self { background, text, accent, highlight })
    }

    fn dark(&self) -> bool {
        self.text == LIGHT_TEXT
    }

    fn scheme(&self) -> &'static str {
        if self.dark() { "dark" } else { "light" }
    }

    fn css(&self) -> String {
        let Self { background, text, accent, highlight } = self;
        // Raised things are lighter than a dark background, and a little darker than a light one.
        let rise = if self.dark() { "1" } else { "-.5" };
        format!(
            ":root {{ color-scheme: {}; --base: {background}; --ink: {text}; --accent: {accent}; --on-accent: {}; --highlight: {highlight}; --on-highlight: {}; --rise: {rise}; }}\n",
            self.scheme(),
            accent.text(*background),
            highlight.text(*background),
        )
    }

    /// A screen with a line of dates, for a server without an icon of its own.
    fn icon(&self) -> String {
        let Self { background, accent, highlight, .. } = self;
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 32 32\"><rect width=\"32\" height=\"32\" rx=\"7\" fill=\"{background}\"/>\
             <rect x=\"5.5\" y=\"7.5\" width=\"21\" height=\"14\" rx=\"2.5\" fill=\"none\" stroke=\"{accent}\" stroke-width=\"2\"/>\
             <path d=\"M11 25.5h10M9.5 12h7\" stroke=\"{accent}\" stroke-width=\"2\" stroke-linecap=\"round\"/>\
             <path d=\"M14.5 17h8\" stroke=\"{highlight}\" stroke-width=\"2\" stroke-linecap=\"round\"/></svg>"
        )
    }
}

// ---- Changing it ----

impl App {
    /// Puts the saved look into use.
    pub async fn load_brand(&self) -> Res<()> {
        let look = self.setting("brand").await?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
        let picture = async |i: Image| Ok::<_, Fail>(self.setting(i.setting()).await?.and_then(|v| B64.decode(v).ok()));
        let brand = Brand::new(look, picture(Image::Logo).await?, picture(Image::Icon).await?);
        *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(brand);
        Ok(())
    }

    /// Saves whatever is given. A picture given as `None` is removed.
    pub async fn change_brand(&self, by: &User, look: Option<Look>, images: Vec<(Image, Option<Bytes>)>) -> Res<()> {
        // Everything is checked before anything is saved, so a bad picture doesn't leave half a change.
        let look = match look {
            Some(l) => {
                let name = l.name.split_whitespace().collect::<Vec<_>>().join(" ");
                if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
                    return Err(Fail::bad("The name has to be from 1 to 60 characters long."));
                }
                Theme::of(&l)?;
                Some(Look { name, ..l })
            }
            None => None,
        };
        let mut ready = vec![];
        for (which, file) in images {
            let made = match (which, file) {
                (_, None) => None,
                (_, Some(f)) if f.is_empty() => return Err(Fail::bad("Choose an image first.")),
                (Image::Logo, Some(f)) => Some(logos::wordmark(&f)?),
                (Image::Icon, Some(f)) => Some(logos::custom(&f)?),
            };
            ready.push((which, made));
        }

        let _only = self.editing.lock().await;
        let before = current();
        let mut changed = vec![];
        if let Some(l) = look {
            if l.name != before.look.name {
                changed.push("name");
            }
            if (&l.background, &l.accent, &l.highlight) != (&before.look.background, &before.look.accent, &before.look.highlight) {
                changed.push("colors");
            }
            self.save_setting("brand", &json(&l)).await?;
        }
        for (which, made) in ready {
            match made {
                Some(png) => self.save_setting(which.setting(), &B64.encode(png)).await?,
                None if !before.has(which) => continue,
                // Removed rather than emptied, so nothing of the old picture stays behind.
                None => drop(self.db().run("DELETE FROM settings WHERE name = ?", vals![which.setting()]).await?),
            }
            changed.push(if which == Image::Logo { "logo" } else { "icon" });
        }
        self.load_brand().await?;
        if !changed.is_empty() {
            self.record(&by.name, &format!("Changed the branding: {}", changed.join(", "))).await;
        }
        Ok(())
    }
}

pub async fn show(State(_): State<Arc<App>>, Admin(user): Admin) -> Html<String> {
    let brand = current();
    let look = &brand.look;
    let color = |name: &str, label: &str, hint: &str, value: &str| {
        html! { label .field { span { (label) } input type="color" name=(name) value=(value); em .hint { (hint) } } }
    };
    let picture = |which: Image, name: &str, label: &str, hint: &str, now: Option<Markup>| {
        html! {
            div .field {
                label { span { (label) } input type="file" name=(name) accept="image/png,image/jpeg,image/webp"; em .hint { (hint) } }
                div .shown data-shows=(name) { @if let Some(x) = now { (x) } }
                @if brand.has(which) { button .quiet name="do" value={ "no-" (name) } { "Remove " (label.to_lowercase()) } }
            }
        }
    };
    page(
        &user,
        "Branding",
        "/admin/branding",
        html! {
            h1 { "Branding" }
            form #branding .panel method="post" enctype="multipart/form-data" {
                (csrf(&user))
                // Pressing Enter uses the first button, which would otherwise be one that removes a picture.
                button .hidden name="do" value="save" tabindex="-1" aria-hidden="true" { "Save" }
                label .field { span { "Name" } input name="name" required maxlength="60" value=(look.name); }
                div .grid {
                    (color("background", "Background", "Dark or light. Text follows.", &look.background))
                    (color("accent", "Accent", "Buttons and selections.", &look.accent))
                    (color("highlight", "Highlight", "What airs next.", &look.highlight))
                }
                // Samples of what these colors are used for and this page has none of.
                div .field { span { "Preview" } div .shown.sampler { span .pill { "Drama" } span .count { "3" } span .flag { "Airs next" } } }
                p .notice.bad role="alert" hidden data-problem {}
                div .inline {
                    (picture(Image::Logo, "logo", "Logo", "Wide, on a clear background. The name is shown without one.", brand.mark("")))
                    (picture(Image::Icon, "icon", "Icon", "Square, for the browser's tab.", Some(html! { img src=(brand.icon_link()) alt="" width="64" height="64"; })))
                }
                div .actions {
                    button .main name="do" value="save" { "Save" }
                    button .quiet name="do" value="reset" formnovalidate { "Reset the colors" }
                }
            }
        },
    )
}

/// The stylesheet for colors that haven't been saved, or why they can't be. The page is its own preview.
pub async fn preview(_a: Admin, Query(look): Query<Colors>) -> Response {
    match Theme::of(&look.named(String::new())) {
        Ok(t) => ([(header::CONTENT_TYPE, CSS)], t.css()).into_response(),
        Err(f) => (StatusCode::BAD_REQUEST, f.message).into_response(),
    }
}

#[derive(Deserialize)]
pub struct Colors {
    background: String,
    accent: String,
    highlight: String,
}

impl Colors {
    fn named(self, name: String) -> Look {
        Look { name, background: self.background, accent: self.accent, highlight: self.highlight }
    }
}

pub async fn change(State(app): State<Arc<App>>, Admin(user): Admin, headers: HeaderMap, form: Multipart) -> Res<Redirect> {
    let mut sent = Upload::read(form).await?;
    check_csrf(&app, &headers, &user, &sent.text("csrf"))?;
    let (look, images) = match sent.text("do").as_str() {
        "save" => {
            let colors = Colors { background: sent.text("background"), accent: sent.text("accent"), highlight: sent.text("highlight") };
            // A browser sends an empty file for each one that wasn't chosen.
            let images = [(Image::Logo, "logo"), (Image::Icon, "icon")].map(|(i, name)| (i, sent.file(name)));
            (Some(colors.named(sent.text("name"))), images.into_iter().filter(|(_, f)| !f.is_empty()).map(|(i, f)| (i, Some(f))).collect())
        }
        "reset" => (Some(Look { name: current().look.name.clone(), ..Look::default() }), vec![]),
        "no-logo" => (None, vec![(Image::Logo, None)]),
        "no-icon" => (None, vec![(Image::Icon, None)]),
        _ => return Err(Fail::bad("The form was not understood.")),
    };
    app.change_brand(&user, look, images).await?;
    Ok(Redirect::to("/admin/branding"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(background: &str, accent: &str, highlight: &str) -> Look {
        Look { name: "Test".into(), background: background.into(), accent: accent.into(), highlight: highlight.into() }
    }

    #[test]
    fn only_plain_colors_reach_the_stylesheet() {
        for bad in ["", "red", "#fff", "01343b", "#01343b;", "#01343b}body{}", "#01343é", "#+1343b", "#01343b "] {
            assert!(Color::read(bad).is_none(), "{bad}");
            assert!(
                Theme::of(&look(bad, "#ffffff", "#ffffff")).is_err()
                    && Theme::of(&look("#000000", bad, "#ffffff")).is_err()
                    && Theme::of(&look("#000000", "#ffffff", bad)).is_err()
            );
        }
        assert_eq!(Color::read("#01343B").unwrap().to_string(), "#01343b");
    }

    #[test]
    fn text_follows_the_background() {
        let css = |b, a, h| Theme::of(&look(b, a, h)).unwrap().css();
        let dark = Theme::default().css();
        assert!(dark.contains("color-scheme: dark") && dark.contains("--ink: #e9efef") && dark.contains("--on-accent: #01343b"));
        let light = css("#f6f3ec", "#7a1f2b", "#8a4b00");
        assert!(light.contains("color-scheme: light") && light.contains("--ink: #1a1d1e") && light.contains("--on-accent: #f6f3ec"));
        // Too close to the background to be written in with it, though fine as a button.
        assert!(css("#000000", "#666666", "#ffffff").contains("--on-accent: #ffffff"));
    }

    #[test]
    fn unreadable_looks_are_refused() {
        assert!(Theme::of(&look("#808080", "#ffffff", "#ffffff")).is_err(), "neither light nor dark");
        assert!(Theme::of(&look("#01343b", "#01343b", "#e2b27c")).is_err(), "buttons that can't be seen");
        assert!(Theme::of(&look("#01343b", "#d3cdca", "#06444c")).is_err(), "words that can't be read");
        // One that was saved anyway keeps its name and falls back to the usual colors.
        let b = Brand::new(look("nonsense", "", ""), None, None);
        assert_eq!((b.look.name.as_str(), b.look.background.as_str()), ("Test", "#01343b"));
    }

    #[test]
    fn a_change_changes_the_addresses() {
        let (a, b) = (Brand::new(Look::default(), None, None), Brand::new(look("#000000", "#ffffff", "#ffffff"), None, None));
        assert_ne!(a.at("theme.css"), b.at("theme.css"));
        assert!(a.file("logo.png").is_none() && a.file("icon.png").is_none() && a.file("icon.svg").is_some());
    }
}
