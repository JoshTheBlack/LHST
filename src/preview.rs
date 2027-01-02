//! What other apps show when someone pastes a link to a title: its card, as a picture.
//!
//! The picture's address is made from everything drawn on it. Chat apps keep a picture for as long as its address
//! stays the same, so a title that changes gets a new one.

use crate::{
    App,
    auth::Visitor,
    board::for_visitor,
    brand,
    crypto::hash,
    db::json,
    error::{Fail, Res},
    model::{Entry, Icon},
    outgoing::Card,
    paint,
    store::Title,
    tmdb::image,
    tracker::Tracker,
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use maud::{Html as Markup, html};
use std::{collections::VecDeque, sync::Arc};

/// Pictures kept in memory, since several servers of a chat app often ask for the same one at once. Each takes up to 1 MB.
const KEPT: usize = 6;
/// Pictures drawn in a minute for everyone together, as anyone can ask for them and each is some work.
const DRAWN: u32 = 40;

/// The last few pictures, by title and version.
pub type Kept = VecDeque<(String, Bytes)>;

impl App {
    /// Changes whenever the card would look different.
    pub async fn card_version(&self, c: &Card) -> Res<String> {
        // Notion signs its addresses anew every hour, in the part after the question mark.
        let steady = |u: &str| if self.own() { u.to_string() } else { u.split('?').next().unwrap_or_default().to_string() };
        let icon = match &c.icon {
            Some(Icon::Image(u)) => steady(u),
            Some(Icon::Emoji(e)) => e.clone(),
            None => self.logo_mark(&c.slot()).await?,
        };
        let look = brand::current();
        let all = json(&(paint::STYLE, look.version(), &c.title, c.title_at, &c.lines, c.later(), c.cover.as_deref().map(steady), &c.poster, icon));
        Ok(hash(&all).chars().take(16).collect())
    }

    /// A title's card as visitors see it, and its version.
    pub async fn public_card(self: &Arc<Self>, e: &Entry, t: &Tracker, own: Option<&Title>) -> Res<(Card, String)> {
        let mut e = e.clone();
        for_visitor(self, None, std::iter::once(&mut e)).await?;
        let c = self.card_of(&e, t, own).await?;
        let version = self.card_version(&c).await?;
        Ok((c, version))
    }

    /// A link to a title with its name, written the way chats take it. With the card's version in it, a title that changed gets a new preview.
    pub fn shared(&self, e: &Entry, version: Option<&str>) -> String {
        let mut name = String::new();
        for c in title_of(e).chars() {
            if matches!(c, '\\' | '[' | ']' | '*' | '_' | '~' | '`' | '|') {
                name.push('\\');
            }
            name.push(c);
        }
        format!("[{name}]({}{})", self.title_link(&e.row.page_id), version.map_or(String::new(), |v| format!("?card={v}")))
    }

    /// The part of a title page's head that other apps read.
    pub fn preview(&self, e: &Entry, c: &Card, version: &str) -> Markup {
        let picture = if c.can_be_drawn() {
            Some(self.cfg.link(&format!("/card/{}/{version}.png", e.row.page_id)))
        } else {
            // Its artwork then, unless the address is one of Notion's, which soon stop working.
            let cover = c.cover.as_ref().filter(|_| self.own()).map(|u| if u.starts_with('/') { self.cfg.link(u) } else { u.clone() });
            cover.or_else(|| c.poster.as_ref().map(|p| image(p, "w780")))
        };
        let look = &brand::current().look;
        html! {
            meta property="og:type" content="website";
            meta property="og:site_name" content=(look.name);
            meta property="og:title" content=(title_of(e));
            meta property="og:url" content=(self.title_link(&e.row.page_id));
            meta name="theme-color" content=(look.accent);
            @if let Some(p) = &picture {
                meta property="og:image" content=(p);
                @if c.can_be_drawn() {
                    meta property="og:image:type" content="image/png";
                    meta property="og:image:width" content=(paint::SIZE.0);
                    meta property="og:image:height" content=(paint::SIZE.1);
                }
                meta property="og:image:alt" content=(c.spoken());
                meta name="twitter:card" content="summary_large_image";
            } @else {
                // Without a picture, the words have to do.
                meta property="og:description" content=(c.overview);
            }
        }
    }
}

fn title_of(e: &Entry) -> String {
    let title = if e.row.title.is_empty() { "Unnamed" } else { &e.row.title };
    if e.row.season.is_empty() { title.into() } else { format!("{title} · {}", e.row.season) }
}

/// A title's card as a picture. An outdated address gets the present one, which is then not to be kept for long.
pub async fn show(State(app): State<Arc<App>>, _v: Visitor, Path((id, file)): Path<(String, String)>) -> Res<Response> {
    let _turn = app.visitors_turn().await?;
    let (mut e, t) = if app.own() { app.title_page(&id).await? } else { app.title_for_visitor(&id).await? };
    // The same for everyone, because it is passed on to others.
    for_visitor(&app, None, std::iter::once(&mut e)).await?;
    let own = if app.own() { Some(app.own_title(&id).await?) } else { None };
    let c = app.card_of(&e, &t, own.as_ref()).await?;
    let version = app.card_version(&c).await?;
    let key = format!("{id}/{version}");
    let answer = |png: Bytes, lasting: bool| {
        let keep = if lasting && file == format!("{version}.png") { "public, max-age=604800, immutable" } else { "no-store" };
        ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, keep)], png).into_response()
    };
    // Held while drawing, so that one picture is drawn at a time and never twice.
    let mut kept = app.cards.lock().await;
    if let Some((_, png)) = kept.iter().find(|(k, _)| *k == key) {
        return Ok(answer(png.clone(), true));
    }
    app.allow_up_to("cards", DRAWN)?;
    let (png, whole) = app.painted(&c, &app.logo_of(&c).await).await.ok_or_else(|| Fail::new(404, "There's nothing at this address."))?;
    let png = Bytes::from(png);
    // One whose artwork couldn't be had right now is better next time.
    if whole {
        kept.truncate(KEPT - 1);
        kept.push_front((key, png.clone()));
    }
    Ok(answer(png, whole))
}
