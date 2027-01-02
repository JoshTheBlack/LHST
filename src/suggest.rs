//! Lets anyone who can open Browse suggest a title. It goes to Requests, where an editor decides.
//!
//! Only titles TMDB knows can be suggested, and the app reads everything about them there itself. Apart from a name,
//! which is cut short, nothing a visitor writes is kept.

use crate::{
    App,
    auth::{Visitor, now},
    error::{Fail, Res},
    hooks::caller,
    pages::{Ways, on_tmdb, page_with, poster, public_page},
    requests::{Outcome, Wish, line},
    tmdb::{self, Hit, Kind, list, s},
};
use axum::{
    Form,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderMap, request::Parts},
    response::{Html, IntoResponse, Redirect, Response},
};
use maud::{Html as Markup, html};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

const NAME: &str = "Suggest a title";
/// What a request says it came through.
const HERE: &str = "the Suggest page";
/// The most suggestions that can wait at once. Fewer than the queue holds, so that visitors can't keep other apps out of it.
const ROOM: usize = 100;
/// How many titles one visitor can suggest in an hour.
const HOURLY: u32 = 10;
/// How often one visitor, and all of them together, can have TMDB asked something in a minute.
const LOOKS: (u32, u32) = (30, 120);

/// Whether suggestions are open. Kept here because every page for visitors has to know.
static OPEN: AtomicBool = AtomicBool::new(false);
/// When each visitor's hour began, and how much they suggested in it.
static SENT: LazyLock<Mutex<HashMap<String, (i64, u32)>>> = LazyLock::new(Default::default);

pub fn is_open() -> bool {
    OPEN.load(Relaxed)
}

impl App {
    pub async fn load_suggesting(&self) -> Res<()> {
        OPEN.store(self.setting("suggestions").await?.as_deref() != Some("no"), Relaxed);
        Ok(())
    }

    /// Queues a title from TMDB for an editor.
    pub async fn suggest(&self, through: &str, kind: Kind, id: u64, season: Option<u32>, person: &str) -> Res<Outcome> {
        let d = self.title(kind, id).await?;
        // One more than TMDB has, because the next season is often known before it is listed there.
        if kind == Kind::Tv && season.is_some_and(|n| n == 0 || n > newest(&d) + 1) {
            return Err(Fail::bad("That show doesn't have that season."));
        }
        let mut wish = Wish::of(kind, id, season.filter(|_| kind == Kind::Tv), line(&person.into(), 60));
        let of_season = list(&d["seasons"]).iter().find(|v| season.is_some() && v["season_number"].as_u64() == season.map(u64::from)).cloned().unwrap_or(Value::Null);
        wish.fill_in(&d, &of_season);
        self.ask(through, wish).await
    }

    async fn visitors_look(&self, who: &str) -> Res<()> {
        self.allow_up_to(&format!("looking {who}"), LOOKS.0)?;
        self.allow_up_to("visitors looking", LOOKS.1)
    }
}

fn newest(d: &Value) -> u32 {
    list(&d["seasons"]).iter().filter_map(|v| v["season_number"].as_u64()).max().unwrap_or(0) as u32
}

/// Counts a suggestion, unless this visitor had their share.
fn count(who: &str) -> Res<()> {
    let mut map = SENT.lock().unwrap_or_else(|e| e.into_inner());
    let time = now();
    map.retain(|_, (since, _)| time - *since < 3600);
    let (since, n) = map.entry(who.into()).or_insert((time, 0));
    if *n >= HOURLY {
        return Err(Fail::busy((*since + 3600 - time).max(1) as u64, "That's a lot of suggestions. Please come back in an hour."));
    }
    *n += 1;
    Ok(())
}

/// Who is suggesting. Nobody gets this far while suggestions are off.
pub struct Guest {
    visitor: Visitor,
    /// Where they are calling from, for the limits. Not kept with what they suggest.
    from: String,
}

impl FromRequestParts<Arc<App>> for Guest {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Response> {
        if !is_open() {
            return Err(Fail::new(404, "Suggestions are closed at the moment.").into_response());
        }
        let visitor = Visitor::from_request_parts(parts, app).await?;
        Ok(Self { visitor, from: caller(&parts.headers, &parts.extensions) })
    }
}

impl Guest {
    async fn page(&self, app: &App, body: Markup) -> Res<Html<String>> {
        Ok(match &self.visitor.0 {
            Some(u) => page_with(u, NAME, "/suggest", &Ways::default(), body),
            None => {
                let years = app.trackers().await?.iter().map(|t| (format!("/?t={}", t.id), t.year.to_string(), false)).collect();
                public_page(NAME, &Ways { years, ..Default::default() }, body)
            }
        })
    }
}

fn kind_of(v: &str) -> Res<Kind> {
    match v {
        "tv" => Ok(Kind::Tv),
        "movie" => Ok(Kind::Movie),
        _ => Err(Fail::new(404, "There's nothing at this address.")),
    }
}

#[derive(Deserialize)]
pub struct Find {
    #[serde(default)]
    q: String,
    /// What became of the last suggestion.
    #[serde(default)]
    done: String,
}

pub async fn search(State(app): State<Arc<App>>, guest: Guest, Query(f): Query<Find>) -> Res<Html<String>> {
    let q = f.q.trim();
    let mut hits = vec![];
    if !q.is_empty() {
        app.visitors_look(&guest.from).await?;
        hits = app.search(q).await?;
        app.mark_listed(&mut hits).await?;
    }
    let said = match f.done.as_str() {
        "queued" => "Thank you! An editor will take a look.",
        "known" => "Thank you! That one was suggested before, so the editors know about it.",
        "listed" => "Good news: that one is on the tracker already.",
        _ => "",
    };
    guest
        .page(
            &app,
            html! {
                h1 { (NAME) }
                @if !said.is_empty() { p .notice role="status" { (said) } }
                p .soft { "Is something missing from the tracker? Find it here, and an editor will decide whether to add it." }
                form .search method="get" action="/suggest" role="search" {
                    input type="search" name="q" value=(q) placeholder="Search by title" aria-label="Title" required maxlength="100" autofocus[q.is_empty()];
                    button .main { "Search" }
                }
                @if !q.is_empty() && hits.is_empty() { p .empty { "Nothing matches “" (q) "”. Check the spelling, or try the original title." } }
                @if !hits.is_empty() {
                    ul .list.panel {
                        @for h in &hits {
                            @let done = h.kind == Kind::Movie && !h.added.is_empty();
                            li .beside .done[done] {
                                a href={ "/suggest/" (h.kind.path()) "/" (h.tmdb_id) } {
                                    (poster(h.poster.as_ref()))
                                    span .what { strong { (h.title) } small { (h.year) " · " @if h.kind == Kind::Tv { "TV" } @else { "Movie" } } }
                                    span .go { @if done { "On the tracker ✓" } @else if !h.added.is_empty() { (h.added.join(", ")) " on the tracker →" } @else { "Suggest →" } }
                                }
                                (on_tmdb(h.kind, h.tmdb_id))
                            }
                        }
                    }
                }
            },
        )
        .await
}

pub async fn choose(State(app): State<Arc<App>>, guest: Guest, Path((kind, id)): Path<(String, u64)>) -> Res<Html<String>> {
    let kind = kind_of(&kind)?;
    app.visitors_look(&guest.from).await?;
    let d = app.title(kind, id).await?;
    let (name, date) = if kind == Kind::Tv { ("name", "first_air_date") } else { ("title", "release_date") };
    let mut hit = [Hit {
        kind,
        tmdb_id: id,
        title: s(&d[name]).unwrap_or_default(),
        year: tmdb::day(&d[date]).map_or(String::new(), |d| d.year().to_string()),
        poster: None,
        overview: String::new(),
        added: vec![],
    }];
    app.mark_listed(&mut hit).await?;
    let listed = |n: u32| hit[0].added.contains(&format!("S{n:02}"));
    let here = kind == Kind::Movie && !hit[0].added.is_empty();
    let mut seasons: Vec<(u32, String)> = list(&d["seasons"])
        .iter()
        .filter_map(|v| {
            // Season 0 is TMDB's bucket for specials.
            let n = v["season_number"].as_u64().filter(|n| *n > 0)? as u32;
            let year = s(&v["air_date"]).and_then(|a| a.get(..4).map(|y| format!(" ({y})"))).unwrap_or_default();
            Some((n, format!("Season {n}{year}{}", if listed(n) { ", on the tracker" } else { "" })))
        })
        .collect();
    seasons.reverse();
    let next = newest(&d) + 1;
    // The newest one that isn't there yet, or else the one after it.
    let usual = seasons.iter().map(|x| x.0).find(|n| !listed(*n)).filter(|n| !seasons.iter().any(|(o, _)| o > n && listed(*o))).unwrap_or(next);
    guest
        .page(
            &app,
            html! {
                p .crumb { a href="/suggest" { "← Search" } }
                h1 { (NAME) }
                form .panel.suggestion method="post" action="/suggest" {
                    input type="hidden" name="kind" value=(kind.path());
                    input type="hidden" name="id" value=(id);
                    div .row {
                        (poster(s(&d["poster_path"]).filter(|p| tmdb::is_image_path(p)).as_ref()))
                        span .what {
                            strong { (s(&d[name]).unwrap_or_default()) }
                            small { (tmdb::day(&d[date]).map_or("No date yet".into(), |d| d.year().to_string())) " · " @if kind == Kind::Tv { "TV" } @else { "Movie" } " · " (on_tmdb(kind, id)) }
                            @if let Some(o) = s(&d["overview"]) { p { (o) } }
                        }
                    }
                    @if kind == Kind::Tv {
                        label .field.short { span { "Season" }
                            select name="season" {
                                @for (n, label) in &seasons { option value=(n) selected[*n == usual] disabled[listed(*n)] { (label) } }
                                @if !listed(next) { option value=(next) selected[next == usual] { "Season " (next) ", not listed yet" } }
                                option value="" { "Not sure" }
                            }
                        }
                    }
                    // Whoever is signed in has a name already.
                    @if !here && guest.visitor.0.is_none() { label .field.short { span { "Your name (optional)" } input name="name" maxlength="60" autocomplete="nickname"; } }
                    @if here { p { "It's on the tracker already." } } @else { button .main { "Suggest it" } }
                }
            },
        )
        .await
}

#[derive(Deserialize)]
pub struct Sent {
    kind: String,
    id: u64,
    #[serde(default)]
    season: String,
    #[serde(default)]
    name: String,
}

pub async fn send(State(app): State<Arc<App>>, guest: Guest, headers: HeaderMap, Form(f): Form<Sent>) -> Res<Redirect> {
    // There is no session to tie the form to, but browsers say when another site is behind it.
    if headers.get("sec-fetch-site").is_some_and(|v| v != "same-origin" && v != "none") {
        return Err(Fail::new(403, "Suggestions can only be sent from this site."));
    }
    let season = match f.season.as_str() {
        "" => None,
        n => Some(n.parse().map_err(|_| Fail::bad("That isn't a season."))?),
    };
    let kind = kind_of(&f.kind)?;
    app.visitors_look(&guest.from).await?;
    if app.waiting_through(HERE).await? >= ROOM {
        return Err(Fail::busy(3600, "The editors have a lot of suggestions to go through. Please try again later."));
    }
    count(&guest.from)?;
    let person = guest.visitor.0.as_ref().map_or(f.name.as_str(), |u| &u.name);
    let done = match app.suggest(HERE, kind, f.id, season, person).await? {
        Outcome::Queued => "queued",
        Outcome::AlreadyOnTracker => "listed",
        // Whether it was dismissed is between the editors.
        Outcome::AlreadyWaiting | Outcome::Ignored => "known",
    };
    Ok(Redirect::to(&format!("/suggest?done={done}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_visitor_gets_a_share() {
        assert!((0..HOURLY).all(|_| count("a").is_ok()));
        assert_eq!(count("a").unwrap_err().status, 429);
        assert!(count("b").is_ok());
    }
}
