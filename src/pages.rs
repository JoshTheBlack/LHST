//! The pages people use to add shows and movies. All HTML is built here with maud, which escapes every value.
//! Nothing here depends on JavaScript: each step is an ordinary form or link.

use crate::{
    App, Outside,
    auth::{Editor, Fields, Submitted, User, Visitor},
    brand, crypto,
    dates::today,
    draw::stand,
    error::{Fail, Res},
    logos::Logo,
    model::{Field, Row},
    pictures::id_in,
    refresh, requests,
    tmdb::{self, Kind, is_image_path},
    tracker::{Content, Draft, MAX_VIDEOS, NewEntry, Tracker, Values, Video, origin, text_in, youtube_key},
};
use axum::{
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use maud::{DOCTYPE, Html as Markup, html};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

type AppState = State<Arc<App>>;

/// Backdrops shown before "More artwork" is opened.
const FIRST_IMAGES: usize = 12;
/// Trailers shown before "More videos" is opened.
const FIRST_VIDEOS: usize = 5;

/// Browsers keep the stylesheet and script for a day, so their address changes whenever they do.
static VERSION: LazyLock<String> = LazyLock::new(|| crypto::hash(concat!(include_str!("../assets/app.css"), include_str!("../assets/app.js"))).chars().take(12).collect());

/// Dragging comes from SortableJS, kept in this repository so that nothing is ever loaded from elsewhere.
const SORTABLE: &str = "sortable-1.15.7.min.js";

fn shell(title: &str, more: Markup, body: Markup, arranging: bool) -> Html<String> {
    let brand = brand::current();
    Html(
        html! {
            (DOCTYPE)
            html lang="en" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    title { (title) " · " (brand.look.name) }
                    (brand.head())
                    (more)
                    link rel="stylesheet" href={ "/assets/app.css?v=" (*VERSION) };
                    @if arranging { script src={ "/assets/" (SORTABLE) } defer {} }
                    script src={ "/assets/app.js?v=" (*VERSION) } defer {}
                }
                body { (body) }
            }
        }
        .into_string(),
    )
}

fn credits() -> Markup {
    html! {
        footer {
            "This product uses the TMDB API but is not endorsed or certified by TMDB. Streaming logos come from JustWatch. Air times come from "
            a href="https://www.tvmaze.com" rel="noopener noreferrer" { "TVmaze" } "."
        }
    }
}

fn home_link() -> Markup {
    html! { a .brand href="/" { (brand::current().mark_or_name()) } }
}

/// Pages that are needed less often, grouped into menus.
const MANAGE: [(&str, &str); 5] =
    [("/admin/trackers", "Trackers"), ("/admin/trash", "Trash"), ("/admin/layout", "Layout"), ("/admin/logos", "Logos"), ("/admin/webhooks", "Webhooks")];
const ADMIN: [(&str, &str); 4] = [("/admin/people", "People"), ("/admin/settings", "Settings"), ("/admin/branding", "Branding"), ("/admin/activity", "Activity")];
const YOURS: [(&str, &str); 1] = [("/admin/keys", "API keys")];

/// Where Browse can go from here, each as its address, its name and whether it is the present one.
#[derive(Default)]
pub struct Ways {
    pub years: Vec<(String, String, bool)>,
    pub views: Vec<(String, String, bool)>,
    /// Whether the page lists them itself. The strip then waits until that list is out of sight.
    pub on_page: bool,
}

impl Ways {
    /// A thin strip under the menu that names the year and the view, and opens to the others when it is
    /// pointed at, tapped or reached with the keyboard. Visitors have the years in the menu when there is room.
    fn strip(&self, visitor: bool) -> Markup {
        let way = |label: &str, list: &[(String, String, bool)], spare: bool| {
            let now = list.iter().find(|x| x.2).map_or(label, |x| x.1.as_str());
            html! {
                div .way.spare[spare] role="group" aria-label=(label) {
                    button type="button" { span { (now) } }
                    div .options { div { @for (to, name, here) in list { a href=(to) aria-current=[here.then_some("true")] { (name) } } } }
                }
            }
        };
        html! {
            @if self.years.len() > 1 || self.views.len() > 1 {
                nav .ways.on-page[self.on_page] aria-label="Years and views" {
                    @if self.years.len() > 1 { (way("Years", &self.years, visitor)) }
                    @if self.views.len() > 1 { (way("Views", &self.views, false)) }
                }
            }
        }
    }
}

pub fn page(user: &User, title: &str, here: &str, body: Markup) -> Html<String> {
    page_with(user, title, here, &Ways::default(), body)
}

pub fn page_with(user: &User, title: &str, here: &str, ways: &Ways, body: Markup) -> Html<String> {
    let link = |to: &str, name: &str| html! { a href=(to) aria-current=[(here == to).then_some("page")] { (name) } };
    let counted = |to: &str, name: &str, count: &AtomicUsize| {
        let n = count.load(Relaxed);
        html! { a href=(to) aria-current=[(here == to).then_some("page")] { (name) @if n > 0 { " " span .count { (n) } } } }
    };
    let links = |list: &[(&str, &str)]| html! { @for (to, name) in list { (link(to, name)) } };
    let sign_out = || html! { form method="post" action="/logout" { (csrf(user)) button { "Sign out" } } };
    // The shared name makes the browser close one menu when another is opened.
    let menu = |name: &str, list: &[(&str, &str)], last: Option<Markup>| {
        html! {
            details .menu name="menu" {
                summary .here[list.iter().any(|(to, _)| *to == here)] { span { (name) } }
                div .drop { (links(list)) @if let Some(x) = last { (x) } }
            }
        }
    };
    shell(
        title,
        html! {},
        html! {
            a .skip href="#main" { "Skip to content" }
            header .top.signed-in {
                (home_link())
                nav aria-label="Main" {
                    (link("/", "Browse"))
                    (link("/add", "Add a title"))
                    (counted("/updates", "Updates", &refresh::WAITING))
                    (counted("/requests", "Requests", &requests::WAITING))
                    span .wide-only {
                        (menu("Manage", &MANAGE, None))
                        @if user.admin { (menu("Admin", &ADMIN, None)) }
                    }
                }
                div .wide-only.yours { (menu(&user.name, &YOURS, Some(sign_out()))) }
                // Small screens get everything in one menu. The styles show one arrangement or the other.
                details .menu.narrow-only name="menu" {
                    summary .here[MANAGE.iter().chain(&ADMIN).chain(&YOURS).any(|(to, _)| *to == here)] { span { "Menu" } }
                    div .drop {
                        small { "Manage" }
                        (links(&MANAGE))
                        @if user.admin { small { "Admin" } (links(&ADMIN)) }
                        small { (user.name) }
                        (links(&YOURS))
                        (sign_out())
                    }
                }
            }
            (ways.strip(false))
            main #main { (body) }
            (credits())
        },
        here == "/admin/layout",
    )
}

/// What people see without signing in: the logo, the years and a way to sign in.
pub fn public_page(title: &str, ways: &Ways, body: Markup) -> Html<String> {
    public_page_with(title, ways, html! {}, body)
}

/// The same with something more in the head.
pub fn public_page_with(title: &str, ways: &Ways, head: Markup, body: Markup) -> Html<String> {
    shell(
        title,
        head,
        html! {
            a .skip href="#main" { "Skip to content" }
            header .top {
                (home_link())
                nav aria-label="Years" { @if ways.years.len() > 1 { @for (to, name, here) in &ways.years { a href=(to) aria-current=[here.then_some("true")] { (name) } } } }
                span .ask { @if crate::suggest::is_open() { a href="/suggest" { "Suggest a title" } } a .button href="/login" { "Sign in" } }
            }
            (ways.strip(true))
            main #main { (body) }
            (credits())
        },
        false,
    )
}

pub fn csrf(user: &User) -> Markup {
    html! { input type="hidden" name="csrf" value=(user.csrf); }
}

pub fn message(title: &str, text: &str) -> Html<String> {
    shell(title, html! {}, html! { main .lone { div .panel { h1 { (title) } p { (text) } p { a .button href="/" { "Back to the start" } } } } }, false)
}

pub fn login(next: &str) -> Html<String> {
    let brand = brand::current();
    let next: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
    shell(
        "Sign in",
        html! {},
        html! {
            main .lone {
                // The heading says the name already.
                @if let Some(logo) = brand.mark("") { (logo) }
                h1 { (brand.look.name) }
                p .soft { "For the people who keep the tracker up to date." }
                a .button.main href={ "/auth/start?next=" (next) } { "Sign in" }
            }
        },
        false,
    )
}

pub async fn asset(Path(file): Path<String>) -> Response {
    const KEEP: (header::HeaderName, &str) = (header::CACHE_CONTROL, "public, max-age=86400");
    if let Some((kind, bytes)) = brand::current().file(&file) {
        return ([(header::CONTENT_TYPE, kind), KEEP], bytes).into_response();
    }
    let (kind, bytes): (_, &'static [u8]) = match file.as_str() {
        "app.css" => ("text/css; charset=utf-8", include_bytes!("../assets/app.css")),
        "app.js" => ("text/javascript; charset=utf-8", include_bytes!("../assets/app.js")),
        SORTABLE => ("text/javascript; charset=utf-8", include_bytes!("../assets/vendor/sortable-1.15.7.min.js")),
        _ => return Fail::new(404, "There's nothing at this address.").into_response(),
    };
    ([(header::CONTENT_TYPE, kind), KEEP], bytes).into_response()
}

pub fn logo_link(slot: &str) -> String {
    format!("/logo/{}", url::form_urlencoded::byte_serialize(slot.as_bytes()).collect::<String>().replace('+', "%20"))
}

pub async fn logo(State(app): AppState, _v: Visitor, Path(platform): Path<String>) -> Res<Response> {
    match app.kept_logo(&platform).await? {
        Some(bytes) => Ok(([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "private, max-age=300")], bytes).into_response()),
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

// ---- Search ----

#[derive(Deserialize)]
pub struct Find {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tracker: String,
    /// The page just added, which gets its own row at the top.
    #[serde(default)]
    added: String,
    /// Set when it couldn't be put in every year it runs through.
    #[serde(default)]
    problem: String,
    /// Set to include the past year, which otherwise isn't fetched.
    #[serde(default)]
    past: String,
    #[serde(default)]
    tab: String,
    /// The request this is for, if any. It goes along until the title is saved.
    #[serde(default)]
    request: String,
}

/// An address that takes the request along.
fn with(to: &str, request: &str) -> String {
    if request.is_empty() || !request.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return to.into();
    }
    format!("{to}{}request={request}", if to.contains('?') { '&' } else { '?' })
}

fn request_input(request: &str) -> Markup {
    html! { @if !request.is_empty() { input type="hidden" name="request" value=(request); } }
}

/// The way out of adding something, back to where it began.
fn back(request: &str) -> Markup {
    html! { p .crumb { @if request.is_empty() { a href="/add" { "← Search" } } @else { a href="/requests" { "← Requests" } } } }
}

pub fn poster(path: Option<&String>) -> Markup {
    html! {
        @if let Some(p) = path { img .poster src=(tmdb::image(p, "w154")) alt="" width="44" height="66" loading="lazy"; }
        @else { span .poster.blank {} }
    }
}

/// Leads to a title's page on TMDB, in a window of its own so that nobody loses their place.
pub fn on_tmdb(kind: Kind, id: u64) -> Markup {
    html! { a .tmdb href=(kind.page(id)) target="_blank" rel="noopener noreferrer" title="Read about it on TMDB" { "TMDB\u{a0}↗" } }
}

pub async fn home(State(app): AppState, Editor(user): Editor, Query(f): Query<Find>) -> Res<Html<String>> {
    if app.trackers().await?.is_empty() {
        return Ok(page(
            &user,
            "Welcome",
            "/add",
            html! {
                h1 { @if app.own() { "Add the first year" } @else { "Connect your tracker" } }
                @if app.own() {
                    div .panel {
                        p { "Titles are grouped by the year they start. Add one to begin." }
                        a .button.main href={ "/admin/trackers/new/" (today().year()) } { "Set up " (today().year()) }
                        @if user.admin { p .soft { "Searching also needs a TMDB key, under " a href="/admin/settings" { "Settings" } "." } }
                    }
                } @else { div .panel {
                    @if user.admin {
                        p { "Two things are needed before titles can be added:" }
                        ol {
                            li { a href="/admin/settings" { "Add the Notion and TMDB keys" } " (skip this if they were set when the app was installed)" }
                            li { a href="/admin/trackers" { "Choose the Notion tracker" } }
                        }
                    } @else { p { a href="/admin/trackers" { "Connect the Notion tracker" } " to get started. If that asks for a key, an administrator needs to add it under Settings." } }
                } }
            },
        ));
    }
    let mut hits = app.search(&f.q).await?;
    app.mark_added(&mut hits).await?;
    let wish = if f.request.is_empty() { None } else { app.request(&f.request).await? };
    let overview = if f.q.is_empty() { Some(overview(&app, &user, &f).await?) } else { None };
    Ok(page(
        &user,
        "Add a title",
        "/add",
        html! {
            @if wish.is_some() { (back(&f.request)) }
            h1 { "Add a show or movie" }
            @if let Some(w) = &wish { p .notice { "Choose the title that was asked for: " (w.told()) @if let Some(y) = w.year { " (" (y) ")" } "." } }
            form .search method="get" action="/add" role="search" {
                (request_input(&f.request))
                input type="search" name="q" value=(f.q) placeholder="Search by title" aria-label="Title" required maxlength="100" autofocus[f.q.is_empty()];
                button .main { "Search" }
            }
            p .soft { "Not on TMDB? " a href=(with(&format!("/add/by-hand?title={}&ask=1", url::form_urlencoded::byte_serialize(f.q.as_bytes()).collect::<String>()), &f.request)) { "Add it by hand" } }
            @if let Some(o) = overview { (o) }
            @else if hits.is_empty() {
                p .empty { "Nothing on TMDB matches “" (f.q) "”. Check the spelling, or try the original title." }
            } @else {
                ul .list.panel {
                    @for h in &hits {
                        @let done = h.kind == Kind::Movie && !h.added.is_empty();
                        li .beside .done[done] {
                            a href=(with(&format!("/add/{}/{}", h.kind.path(), h.tmdb_id), &f.request)) {
                                (poster(h.poster.as_ref()))
                                span .what {
                                    strong { (h.title) }
                                    small { (h.year) " · " @if h.kind == Kind::Tv { "TV" } @else { "Movie" } }
                                }
                                span .go {
                                    @if done { "Added ✓" }
                                    @else if !h.added.is_empty() { (h.added.join(", ")) " added · Seasons →" }
                                    @else if h.kind == Kind::Tv { "Seasons →" }
                                    @else { "Add →" }
                                }
                            }
                            (on_tmdb(h.kind, h.tmdb_id))
                        }
                    }
                }
            }
        },
    ))
}

/// What shows below an empty search: the title just added, what starts next, and every title by month.
async fn overview(app: &App, user: &User, f: &Find) -> Res<Markup> {
    let trackers = app.trackers().await?;
    let added = app.just_added(user, &f.added).await?;
    let today = today();
    let this_month = today.strftime("%Y-%m").to_string();
    // A title added to an earlier month must still be visible in the list.
    let past = !f.past.is_empty() || added.as_ref().is_some_and(|a| !a.row.start.is_empty() && month(&a.row) < this_month.as_str());
    let from = if past { today.saturating_sub(jiff::Span::new().years(1)).strftime("%Y-%m").to_string() } else { this_month.clone() };
    let (mut rows, mut problems) = (vec![], vec![]);
    // Years that can't hold anything shown are not fetched. The main tracker also holds undated titles.
    let oldest = today.year() as i64 - past as i64;
    for t in trackers.iter().filter(|t| t.main || t.year >= oldest) {
        match app.tracker_rows(&t.source).await {
            Ok(r) => rows.extend(r),
            Err(f) => {
                problems.push(format!("{}: {}", t.name, f.message));
                f.log();
            }
        }
    }
    // Notion can take a moment to list a new row, so it is put in by hand when missing.
    if let Some(a) = added.as_ref().filter(|a| !rows.iter().any(|r| r.page_id == a.row.page_id)) {
        rows.push(a.row.clone());
    }
    rows.sort_by(|a, b| (a.start.is_empty(), &a.start, &a.title).cmp(&(b.start.is_empty(), &b.start, &b.title)));
    // A show that runs into another year has a row in both, and is still one show.
    rows.dedup_by(|b, a| !a.start.is_empty() && !a.season.is_empty() && (&a.start, &a.title, &a.season) == (&b.start, &b.title, &b.season));
    let on_movies = added.as_ref().map_or(f.tab == "movies", |a| is_movie(&a.row));
    let open = added.as_ref().map_or(this_month.as_str(), |a| month(&a.row));
    Ok(html! {
        @if let Some(a) = &added {
            section .added aria-label="Just added" {
                div .panel.list {
                    div .row {
                        span .what role="status" {
                            strong { a href={ "/title/" (a.row.page_id) } { (a.row.title) } }
                            small { "Added" @if !a.to.is_empty() { " to " (a.to) } @if !a.row.season.is_empty() { " · " (a.row.season) } }
                        }
                        @if !app.own() && crate::tracker::web_link(&a.row.url, true).is_ok() { a .button href=(a.row.url) target="_blank" rel="noopener noreferrer" { "Open in Notion ↗" } }
                        a .button href="/add" { "Add another" }
                        @if a.can_undo {
                            form method="post" action="/undo" { (csrf(user)) input type="hidden" name="page_id" value=(a.row.page_id); button .quiet { "Undo" } }
                        }
                    }
                }
            }
        }
        @if !f.problem.is_empty() && added.is_some() { p .notice.bad role="alert" { "It ran into the next year, but couldn't be added to that tracker. Search for it again and choose that tracker to retry." } }
        @for p in &problems { p .notice { (p) } }
        (coming_up(&rows, &today.to_string()))
        (index(&rows, &from, open, on_movies, past))
    })
}

fn tracker_row(r: &Row) -> Markup {
    html! {
        li { a href={ "/title/" (r.page_id) } {
            time .date datetime=(r.start) data-local=[(!r.start.is_empty()).then_some("short")] { @if r.start.is_empty() { "TBD" } @else { (pretty(&r.start)) } }
            span .what { strong { (r.title) } small { (r.platform) @if !r.season.is_empty() { " · " (r.season) } } }
            span .go { "View →" }
        } }
    }
}

/// Expects rows in date order.
fn coming_up(rows: &[Row], today: &str) -> Markup {
    let next: Vec<_> = rows.iter().filter(|r| r.start.as_str() >= today).take(8).collect();
    html! {
        section {
            h2 { "Coming up" }
            @if next.is_empty() { p .empty { "Nothing on the trackers starts after today." } }
            @else { ul .list.panel { @for r in next { (tracker_row(r)) } } }
        }
    }
}

fn is_movie(r: &Row) -> bool {
    r.category.contains("Movie")
}

/// The month a row starts in, such as `2026-12`, or nothing when it has no date.
fn month(r: &Row) -> &str {
    r.start.get(..7).unwrap_or_default()
}

/// Every title from one month onward, with television and movies on separate tabs. Expects rows in date order.
fn index(rows: &[Row], from: &str, open: &str, on_movies: bool, past: bool) -> Markup {
    let (movies, tv): (Vec<&Row>, Vec<&Row>) = rows.iter().filter(|r| r.start.is_empty() || month(r) >= from).partition(|r| is_movie(r));
    html! {
        section #index {
            h2 { "All titles" small { (month_name(from)) " onward" } }
            div .tabs {
                // Browsers may otherwise restore the last tab over the one chosen here.
                input .hidden #tab-tv type="radio" name="tab" autocomplete="off" checked[!on_movies];
                label for="tab-tv" { "TV " small { (tv.len()) } }
                input .hidden #tab-movies type="radio" name="tab" autocomplete="off" checked[on_movies];
                label for="tab-movies" { "Movies " small { (movies.len()) } }
                @for (class, rows) in [("tv", &tv), ("movies", &movies)] {
                    div .tab.(class) {
                        p .earlier {
                            @if past { a href={ "/add?tab=" (class) "#index" } { "Hide earlier months" } }
                            @else { a href={ "/add?past=1&tab=" (class) "#index" } { "Show the past year" } }
                        }
                        @if rows.is_empty() { p .empty { "Nothing here yet." } }
                        @for group in rows.chunk_by(|a, b| month(a) == month(b)) {
                            details .month open[month(group[0]) == open] {
                                summary { (month_name(month(group[0]))) " " small { (group.len()) } }
                                ul .list { @for r in group { (tracker_row(r)) } }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn month_name(month: &str) -> String {
    format!("{month}-01").parse::<jiff::civil::Date>().map_or("No date yet".into(), |d| d.strftime("%B %Y").to_string())
}

fn pretty(date: &str) -> String {
    date.get(..10).and_then(|d| d.parse::<jiff::civil::Date>().ok()).map_or(date.into(), |d| d.strftime("%b %-d").to_string())
}

fn kind_of(path: &str) -> Res<Kind> {
    match path {
        "tv" => Ok(Kind::Tv),
        "movie" => Ok(Kind::Movie),
        _ => Err(Fail::new(404, "There's nothing at this address.")),
    }
}

pub async fn choose(State(app): AppState, Editor(user): Editor, Path((kind, id)): Path<(String, u64)>, Query(f): Query<Find>) -> Res<Response> {
    if kind_of(&kind)? == Kind::Movie {
        let d = app.draft(Some(&f.tracker), Kind::Movie, id, None).await?;
        return editor(&app, &user, &d, None, None, &f.request).await;
    }
    // The season is known already when a request names it.
    if !f.request.is_empty()
        && let Some(n) = app.request(&f.request).await?.and_then(|w| w.season)
    {
        return Ok(Redirect::to(&with(&format!("/add/tv/{id}/{n}"), &f.request)).into_response());
    }
    let d = app.title(Kind::Tv, id).await?;
    let seasons = app.seasons(&d).await?;
    let title = d["name"].as_str().unwrap_or_default();
    let next = seasons.iter().map(|x| x.number).max().unwrap_or(0) + 1;
    Ok(page(
        &user,
        title,
        "",
        html! {
            (back(&f.request))
            h1 { (title) }
            p .soft { "Which season are you adding? " (on_tmdb(Kind::Tv, id)) }
            @if seasons.is_empty() { p .empty { "TMDB doesn't list any seasons for this show yet." } }
            ul .list.panel {
                @for x in seasons.iter().rev() {
                    li .done[x.in_tracker.is_some()] {
                        a href=(with(&format!("/add/tv/{id}/{}", x.number), &f.request)) {
                            (poster(x.poster.as_ref()))
                            span .what {
                                strong { (x.name) }
                                small { (x.air_date.as_deref().unwrap_or("No date yet")) " · " (x.episodes) @if x.episodes == 1 { " episode" } @else { " episodes" } }
                            }
                            span .go { @if x.in_tracker.is_some() { "In tracker ✓" } @else { "Add →" } }
                        }
                    }
                }
            }
            // Works without a script, because the number is part of the question and not of the address.
            form .panel.another action={ "/add/tv/" (id) "/other" } {
                h2 { "A season TMDB doesn't list" }
                p .soft { "The form opens with what's known about the show, and you fill in the rest." }
                div .inline {
                    @if !f.tracker.is_empty() { input type="hidden" name="tracker" value=(f.tracker); }
                    (request_input(&f.request))
                    label .field.short { span { "Season" } input type="number" name="season" value=(next) min="1" max="200" required; }
                    button { "Add this season" }
                }
            }
        },
    )
    .into_response())
}

#[derive(Deserialize)]
pub struct ByHand {
    #[serde(default)]
    title: String,
    #[serde(default)]
    kind: String,
    /// Text, because the box can be left empty.
    #[serde(default)]
    season: String,
    /// Set when the name came from a search and the rest is still to be asked.
    #[serde(default)]
    ask: String,
    #[serde(default)]
    request: String,
}

/// Adding something TMDB doesn't have: first what it is, then the same form as for any other title.
pub async fn by_hand(State(app): AppState, Editor(user): Editor, Query(q): Query<ByHand>) -> Res<Response> {
    if !q.title.trim().is_empty() && q.ask.is_empty() {
        let d = app.draft_by_hand(None, kind_of(&q.kind)?, &q.title, q.season.trim().parse().ok().filter(|n| *n <= 200)).await?;
        return editor(&app, &user, &d, None, None, &q.request).await;
    }
    Ok(page(
        &user,
        "Add a title by hand",
        "/add",
        html! {
            (back(&q.request))
            h1 { "Add a title by hand" }
            p .soft { "For something TMDB doesn't have. Nothing gets filled in or kept up to date until TMDB has it too. That's checked every week once titles are kept in this app." }
            form .panel action="/add/by-hand" {
                (request_input(&q.request))
                label .field { span { "Title" } input name="title" value=(q.title) required maxlength="300" autofocus; }
                div .inline {
                    label .field.short { span { "Kind" } select name="kind" { option value="tv" { "Show" } option value="movie" selected[q.kind == "movie"] { "Movie" } } }
                    label .field.short { span { "Season" } input type="number" name="season" value=(q.season) min="1" max="200"; }
                }
                p .soft { "Leave the season empty for a movie or a limited series." }
                div .actions { button .main { "Continue" } }
            }
        },
    )
    .into_response())
}

#[derive(Deserialize)]
pub struct Other {
    season: u32,
    #[serde(default)]
    tracker: String,
    #[serde(default)]
    request: String,
}

pub async fn other_season(_: Editor, Path((kind, id)): Path<(String, u64)>, Query(o): Query<Other>) -> Res<Redirect> {
    kind_of(&kind)?;
    if !(1..=200).contains(&o.season) {
        return Err(Fail::bad("Please enter a season from 1 to 200."));
    }
    let q = if o.tracker.is_empty() { String::new() } else { format!("?{}", url::form_urlencoded::Serializer::new(String::new()).append_pair("tracker", &o.tracker).finish()) };
    Ok(Redirect::to(&with(&format!("/add/{kind}/{id}/{}{q}", o.season), &o.request)))
}

pub async fn choose_season(State(app): AppState, Editor(user): Editor, Path((kind, id, season)): Path<(String, u64, u32)>, Query(f): Query<Find>) -> Res<Response> {
    let kind = kind_of(&kind)?;
    let d = app.draft(Some(&f.tracker), kind, id, Some(season)).await?;
    editor(&app, &user, &d, None, None, &f.request).await
}

// ---- Review form ----

fn entry_inputs(user: &User, kind: Kind, id: Option<u64>, season: Option<u32>, request: &str) -> Markup {
    html! {
        (csrf(user))
        (request_input(request))
        input type="hidden" name="kind" value=(kind.path());
        // A title that isn't on TMDB has none.
        @if let Some(id) = id { input type="hidden" name="id" value=(id); }
        @if let Some(n) = season { input type="hidden" name="season" value=(n); }
    }
}

/// Lets the page show YouTube's thumbnails, and one cover that is hosted somewhere other than TMDB.
pub fn allow_image(mut r: Response, cover: Option<&str>) -> Response {
    let mut hosts = "https://i.ytimg.com".to_string();
    if let Some(o) = cover.and_then(origin) {
        hosts = format!("{hosts} {o}");
    }
    r.extensions_mut().insert(Outside { images: hosts, players: false });
    r
}

pub fn thumbnail(link: &str) -> Markup {
    html! {
        @if let Some(k) = youtube_key(link) { img src={ "https://i.ytimg.com/vi/" (k) "/mqdefault.jpg" } alt="" width="320" height="180" loading="lazy" referrerpolicy="no-referrer"; }
        @else { span .blank { "Video" } }
    }
}

/// Videos to tick, the likeliest first.
pub fn video_list(videos: &[Video], title: Kind, chosen: &[String]) -> Markup {
    // Ticked videos are always in view, even when they come from further down the list.
    let (first, rest): (Vec<_>, Vec<_>) = videos.iter().enumerate().partition(|(i, v)| *i < FIRST_VIDEOS || chosen.contains(&v.url));
    let item = |v: &Video| {
        html! {
            li {
                label {
                    input type="checkbox" name="video" value=(v.url) checked[chosen.contains(&v.url)];
                    (thumbnail(&v.url))
                    span .what {
                        strong { (v.name) }
                        small {
                            @match (v.season, title) {
                                (Some(n), _) => { "Season " (n) " · " }
                                (None, Kind::Tv) => { "Whole show · " }
                                _ => {}
                            }
                            (v.kind) @if !v.published.is_empty() { " · " (v.published) }
                        }
                    }
                }
                a .go href=(v.url) target="_blank" rel="noopener noreferrer" aria-label={ "Watch " (v.name) } { "Watch ↗" }
            }
        }
    };
    html! {
        @if !first.is_empty() { ul .list.videos { @for (_, v) in &first { (item(v)) } } }
        @if !rest.is_empty() {
            details { summary { "More videos (" (rest.len()) ")" } ul .list.videos { @for (_, v) in &rest { (item(v)) } } }
        }
    }
}

/// Choosing which videos a new row gets. The first one ticked also fills the Trailer field.
fn video_picker(d: &Draft, chosen: &[String]) -> Markup {
    let outside = chosen.iter().find(|c| !d.videos.iter().any(|v| v.url == **c)).map(String::as_str).unwrap_or_default();
    html! {
        section .panel {
            h2 { "Trailers" @if d.tmdb_id.is_some() { small { (d.videos.len()) " to choose from" } } }
            @if !d.videos.is_empty() { p .soft { "Ticked videos play on the title's page, in this order. The first also goes in the Trailer field. Choose up to " (MAX_VIDEOS) "." } }
            @if let Some(n) = d.notes.get("Trailer").filter(|_| chosen.len() == 1 && d.videos.first().is_some_and(|v| v.url == chosen[0])) { p .notice { (n) } }
            (video_list(&d.videos, d.kind, chosen))
            label .field { span { @if d.videos.is_empty() { "Link to a video" } @else { "Or link to another video" } }
                input type="url" name="video" value=(outside) placeholder="https://" pattern="https://.*" maxlength="500";
                em .hint { @if d.videos.is_empty() { "It plays on the title's page and goes in the Trailer field." } @else { "This is added to the ones ticked above." } }
            }
        }
    }
}

/// Choosing artwork. `keep` shows the present picture as a choice when it isn't one of TMDB's. `without` is what a title with no artwork is shown with.
pub fn art_picker(backdrops: &[String], cover: Option<&str>, keep: Option<&str>, without: &Markup) -> Markup {
    let chosen = cover.and_then(|c| c.strip_prefix("https://image.tmdb.org/t/p/original")).unwrap_or_default();
    let elsewhere = cover.filter(|_| !backdrops.iter().any(|b| b == chosen));
    let keep = keep.filter(|_| elsewhere.is_some());
    // Uploaded a moment ago, for a title that isn't saved yet.
    let uploaded = elsewhere.filter(|c| keep.is_none() && id_in(c).is_some());
    let linked = elsewhere.filter(|_| keep.is_none() && uploaded.is_none());
    // The chosen image is always in view, even when it comes from further down TMDB's list.
    let (mut first, mut rest): (Vec<&String>, Vec<&String>) = (backdrops.iter().take(FIRST_IMAGES).collect(), backdrops.iter().skip(FIRST_IMAGES).collect());
    if let Some(i) = rest.iter().position(|b| *b == chosen) {
        first.insert(0, rest.remove(i));
    }
    let picture = |b: &String, i: usize| {
        html! {
            label .art {
                input type="radio" name="cover" value=(b) checked[b == chosen] aria-label={ "Artwork " (i + 1) };
                img src=(tmdb::image(b, "w300")) alt="" width="300" height="169" loading="lazy";
            }
        }
    };
    html! {
        div .arts {
            @if let Some(k) = keep {
                label .art { input type="radio" name="cover" value="keep" checked aria-label="Keep the present artwork"; img src=(k) alt="" width="300" height="169" referrerpolicy="no-referrer"; }
            }
            @if let Some(u) = uploaded {
                label .art { input type="radio" name="cover" value=(u) checked aria-label="The uploaded artwork"; img src=(u) alt="" width="300" height="169"; }
            }
            @for (i, b) in first.iter().enumerate() { (picture(b, i)) }
            label .art.none { input type="radio" name="cover" value="" checked[linked.is_some() || cover.is_none()]; (without) small { "No artwork" } }
            // It counts as chosen for as long as there is a file in it.
            label .art.upload {
                input type="file" name="file" accept="image/png,image/jpeg,image/webp" data-across="1600" aria-label="Upload artwork";
                svg viewBox="0 0 24 24" width="30" height="30" aria-hidden="true" { path d="M12 16V4M7 9l5-5 5 5M4 15v5h16v-5" {} }
                small { "Upload" }
            }
        }
        @if !rest.is_empty() {
            details {
                summary { "More artwork (" (rest.len()) ")" }
                div .arts { @for (i, b) in rest.iter().enumerate() { (picture(b, i + first.len())) } }
            }
        }
        label .field { span { "Or link to another image" }
            input type="url" name="cover_url" value=(linked.unwrap_or_default()) placeholder="https://" pattern="https://.*";
            em .hint { "This replaces the choice above." }
        }
    }
}

/// The poster a title that isn't saved yet will be shown with if it has no artwork. Titles in Notion have nowhere to keep one.
fn poster_link(app: &App, path: Option<&str>) -> Option<String> {
    path.filter(|_| app.own()).map(|p| tmdb::image(p, "w342"))
}

fn png_link(l: Logo) -> Option<String> {
    match l {
        Logo::Png { bytes, .. } => Some(format!("data:image/png;base64,{}", STANDARD.encode(bytes))),
        _ => None,
    }
}

async fn editor(app: &App, user: &User, d: &Draft, edited: Option<&NewEntry>, problem: Option<&str>, request: &str) -> Res<Response> {
    let trackers = app.trackers().await?;
    let values = edited.map_or(&d.values, |e| &e.values);
    let poster = poster_link(app, d.poster.as_deref());
    let logo = if poster.is_none() { png_link(app.entry_logo(values, d.kind, d.tmdb_id).await) } else { None };
    let without = stand(poster, logo);
    let cover = edited.map_or(d.cover.as_deref(), |e| e.cover.as_deref());
    let season = d.season.map(|n| n.to_string()).unwrap_or_default();
    let here = match d.tmdb_id {
        Some(id) if season.is_empty() => format!("/add/{}/{id}", d.kind.path()),
        Some(id) => format!("/add/{}/{id}/{season}", d.kind.path()),
        None => {
            let title = text_in(values, "Title");
            let q = [("kind", d.kind.path()), ("title", title), ("season", &season)];
            format!("/add/by-hand?{}", url::form_urlencoded::Serializer::new(String::new()).extend_pairs(q).finish())
        }
    };
    let here: String = url::form_urlencoded::byte_serialize(with(&here, request).as_bytes()).collect();
    let asked = edited.and_then(|e| e.tracker.as_deref()).unwrap_or_default();
    let has_trailer = d.fields.iter().any(|f| f.name == "Trailer");
    let chosen = match (edited, values.get("Trailer")) {
        (Some(e), _) if !e.videos.is_empty() => e.videos.clone(),
        (_, Some(Content::One(v))) if !v.is_empty() => vec![v.clone()],
        _ => vec![],
    };
    let small = |f: &&Field| !matches!(f.kind.as_str(), "rich_text" | "multi_select") && f.kind != "url";
    let body = html! {
        (back(request))
        h1 { (d.heading) }
        p .soft { "Everything here can be changed, and nothing is sent until you've seen a preview." @if let Some(id) = d.tmdb_id { " " (on_tmdb(d.kind, id)) } }
        @if let Some(y) = d.missing_year {
            div .notice {
                p { "This starts in " (y) ", and there's no " (y) " tracker yet." }
                a .button href={ "/admin/trackers/new/" (y) "?next=" (here) } { "Set up the " (y) " tracker" }
            }
        }
        @if !d.makes_years.is_empty() {
            p .notice { "There's no " (d.makes_years.iter().map(i64::to_string).collect::<Vec<_>>().join(" or ")) " tracker yet. It's made when you add this." }
        }
        @if let Some(p) = problem { p .notice.bad role="alert" { (p) } }
        @if let Some(r) = &d.existing {
            p .notice { "This looks like it's already in the tracker: " a href={ "/title/" (r.page_id) } target="_blank" { (r.title) " " (r.season) } "." }
        }
        form method="post" action="/preview" enctype="multipart/form-data" {
            (entry_inputs(user, d.kind, d.tmdb_id, d.season, request))
            // Pressing Enter in a text box uses the first button, so that one must be the safe default.
            button .hidden tabindex="-1" aria-hidden="true" { "Preview" }
            section .panel {
                h2 { "Artwork" @if d.tmdb_id.is_some() { small { (d.backdrops.len()) " on TMDB" } } }
                (art_picker(&d.backdrops, cover, None, &without))
            }
            section .panel {
                h2 { "Details" }
                label .field { span { "Tracker" }
                    select name="tracker" {
                        option value="" selected[asked.is_empty()] {
                            "By start date" @if d.missing_year.is_none() && asked.is_empty() { " (" (d.tracker.name) ")" }
                        }
                        @for t in &trackers { option value=(t.id) selected[t.id == asked] { (t.name) } }
                    }
                }
                div .grid { @for f in d.fields.iter().filter(small) { (input(f, values, &d.notes)) } }
            }
            (video_picker(d, &chosen))
            // Tells the next page that this tracker has the field, which the first video then fills.
            @if has_trailer { input type="hidden" name="f:Trailer" value=""; }
            section .panel {
                h2 { "Description and links" }
                @for f in d.fields.iter().filter(|f| !small(f) && f.name != "Trailer") {
                    div id=[(f.name == "Logline").then_some("logline")] { (input(f, values, &d.notes)) }
                    @if f.name == "Logline" {
                        @let now = text_in(values, "Logline");
                        p .picks { span { (now.chars().count()) " characters" } }
                        @if !d.texts.is_empty() {
                            ul .list.texts {
                                @for t in &d.texts {
                                    li .row {
                                        span .what { strong { (t.label) } small { (t.text.chars().count()) " characters" } p { (t.text) } }
                                        @if t.text == now { span .tag { "In use" } }
                                        @else { button formaction="/review#logline" name="use" value=(t.from) { "Use this" } }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            div .actions { button .main { "Preview" } a .button href=(if request.is_empty() { "/add" } else { "/requests" }) { "Cancel" } }
        }
    };
    Ok(allow_image(page(user, &d.heading, "", body).into_response(), cover))
}

pub fn input(f: &Field, values: &Values, notes: &BTreeMap<String, String>) -> Markup {
    let name = format!("f:{}", f.name);
    let one = text_in(values, &f.name);
    let note = html! { @if let Some(n) = notes.get(&f.name) { em { (n) } } };
    let required = f.kind == "title";
    match f.kind.as_str() {
        "select" => {
            let new = !one.is_empty() && !f.options.iter().any(|o| o == one);
            html! { label .field { span { (f.label) }
                select name=(name) {
                    option value="" { "–" }
                    @if new { option value={ "+" (one) } selected { (one) " (new)" } }
                    @for o in &f.options { option value=(o) selected[o == one] { (o) } }
                }
                @if new { em { "“" (one) "” isn't one of the choices yet. Saving will create it." } }
                (note)
            } }
        }
        "multi_select" => {
            let many: &[String] = if let Some(Content::Many(v)) = values.get(&f.name) { v } else { &[] };
            html! { fieldset { legend { (f.label) }
                div .chips { @for o in &f.options { label { input type="checkbox" name={ "m:" (f.name) } value=(o) checked[many.contains(o)]; span { (o) } } } }
                (note)
            } }
        }
        "date" => {
            let (start, end) = match values.get(&f.name) {
                Some(Content::Range { start, end }) => (start.as_str(), end.as_deref().unwrap_or_default()),
                _ => ("", ""),
            };
            html! { fieldset .wide { legend { (f.label) }
                div .pair {
                    label .field { span { "First" } input type="date" name={ "s:" (f.name) } value=(start); }
                    label .field { span { "Last" } input type="date" name={ "e:" (f.name) } value=(end); }
                }
                (note)
            } }
        }
        "rich_text" => html! { label .field { span { (f.label) } textarea name=(name) rows="3" maxlength="10000" { (one) } (note) } },
        "url" => html! { label .field { span { (f.label) } input type="url" name=(name) value=(one) placeholder="https://"; (note) } },
        "checkbox" => html! { label .tick { input type="checkbox" name=(name) value="true" checked[one == "true"]; span { (f.label) } } },
        kind => html! { label .field.wide[required] { span { (f.label) }
            input type=(match kind { "email" => "email", "number" => "number", "time" => "time", _ => "text" }) name=(name) value=(one) required[required] maxlength="300"; @if kind == "time" { em .hint { "US Eastern. Visitors see it in their own time zone." } } (note)
        } },
    }
}

/// Field values from a form, and the names of fields given an option the field doesn't have yet.
/// Values are only sorted here; checking happens before saving.
pub fn values(f: &Fields) -> Res<(Values, Vec<String>)> {
    let mut values = Values::new();
    let mut new_options = vec![];
    for (k, v) in &f.0 {
        let Some((part, name)) = k.split_once(':') else { continue };
        let name = name.to_string();
        match part {
            "s" => {
                let end = f.get(&format!("e:{name}"));
                values.insert(name, Content::Range { start: v.clone(), end: (!end.is_empty()).then(|| end.into()) });
            }
            // Every choice of a multi-select arrives under the same name with this prefix.
            "m" => match values.entry(name).or_insert_with(|| Content::Many(vec![])) {
                Content::Many(list) => list.push(v.clone()),
                _ => return Err(Fail::bad("The form was not understood.")),
            },
            "f" => {
                let v = match v.strip_prefix('+') {
                    Some(v) => {
                        new_options.push(name.clone());
                        v
                    }
                    None => v,
                };
                values.insert(name, Content::One(v.into()));
            }
            _ => {}
        }
    }
    Ok((values, new_options))
}

/// The artwork chosen in a form: nothing to leave it alone, or an empty text for none.
pub fn cover_of(f: &Fields) -> Res<Option<String>> {
    Ok(match (f.get("cover_url"), f.get("cover")) {
        ("", "keep") => None,
        ("", "") => Some(String::new()),
        ("", p) if is_image_path(p) => Some(tmdb::image(p, "original")),
        ("", p) if id_in(p).is_some() => Some(p.into()),
        ("", _) => return Err(Fail::bad("That artwork could not be used.")),
        (u, _) => Some(u.into()),
    })
}

/// The same, keeping the picture if one was uploaded.
pub async fn chosen_cover(app: &App, s: &Submitted) -> Res<Option<String>> {
    if s.file.is_empty() || !s.form.get("cover_url").is_empty() { cover_of(&s.form) } else { app.keep_artwork(&s.file).await.map(Some) }
}

/// The title in a form, with any uploaded artwork.
async fn sent(app: &App, s: &Submitted) -> Res<NewEntry> {
    let mut e = entry(&s.form)?;
    e.cover = chosen_cover(app, s).await?.filter(|c| !c.is_empty());
    Ok(e)
}

fn entry(f: &Fields) -> Res<NewEntry> {
    let (mut values, new_options) = values(f)?;
    let videos: Vec<String> = f.0.iter().filter(|(k, v)| k == "video" && !v.trim().is_empty()).map(|(_, v)| v.trim().to_string()).collect();
    if let Some(t) = values.get_mut("Trailer") {
        *t = Content::One(videos.first().cloned().unwrap_or_default());
    }
    let cover = cover_of(f)?.filter(|c| !c.is_empty());
    Ok(NewEntry {
        tracker: Some(f.get("tracker").into()),
        kind: kind_of(f.get("kind"))?,
        tmdb_id: match f.get("id") {
            "" => None,
            id => Some(id.parse().map_err(|_| Fail::bad("The form was not understood."))?),
        },
        season: f.get("season").parse().ok(),
        cover,
        videos,
        values,
        new_options,
        allow_duplicate: f.get("allow_duplicate") == "yes",
        request: Some(f.get("request").to_string()).filter(|r| !r.is_empty()),
    })
}

async fn edit_again(app: &App, user: &User, e: &NewEntry, problem: Option<&str>) -> Res<Response> {
    let d = app.draft_of(e).await?;
    editor(app, user, &d, Some(e), problem, e.request.as_deref().unwrap_or_default()).await
}

/// Back to the form with the person's edits intact, optionally swapping in a different logline.
pub async fn review(State(app): AppState, s: Submitted) -> Res<Response> {
    let mut e = sent(&app, &s).await?;
    let d = app.draft_of(&e).await?;
    if let Some(t) = d.texts.iter().find(|t| t.from == s.form.get("use")) {
        e.values.insert("Logline".into(), Content::One(t.text.clone()));
    }
    editor(&app, &s.user, &d, Some(&e), None, e.request.as_deref().unwrap_or_default()).await
}

pub async fn preview(State(app): AppState, s: Submitted) -> Res<Response> {
    let mut e = sent(&app, &s).await?;
    let t = match app.target(&e).await {
        Ok(t) => t,
        Err(f) => return edit_again(&app, &s.user, &e, Some(&f.message)).await,
    };
    let fields = app.fields(&t.source).await?;
    e.fill_in(t.year, &fields);
    if let Err(f) = app.check(&e, &fields) {
        return edit_again(&app, &s.user, &e, Some(&f.message)).await;
    }
    Ok(preview_page(&app, &s.user, &t, &e, &fields, &app.also_in(&e, &t).await?, None).await)
}

async fn preview_page(app: &App, user: &User, t: &Tracker, e: &NewEntry, fields: &[Field], also: &[Tracker], duplicate: Option<&str>) -> Response {
    let one = |f: &str| text_in(&e.values, f);
    let television = one("Category") == "Television";
    let logo = png_link(app.entry_logo(&e.values, e.kind, e.tmdb_id).await);
    let poster = match (&e.cover, e.tmdb_id) {
        (None, Some(id)) => poster_link(app, app.poster(e.kind, id, e.season).await.as_deref()),
        _ => None,
    };
    let show = |c: &Content| match c {
        Content::One(v) => v.trim().to_string(),
        Content::Many(v) => v.join(", "),
        Content::Range { start, end } => match end {
            Some(end) => format!("{start} to {end}"),
            None => start.clone(),
        },
    };
    let body = html! {
        h1 { "Preview" }
        p .soft { "Going into " (t.name) @for o in also { ", and " (o.name) " because it runs into that year" } "." @if let Some(id) = e.tmdb_id { " " (on_tmdb(e.kind, id)) } }
        @for m in e.mismatches(t) { p .notice { (m) } }
        @if let Some(d) = duplicate { p .notice.bad role="alert" { (d) " You can still add it as a second row." } }
        div .preview {
            article .card {
                @if let Some(c) = &e.cover { img .cover src=(c.replace("/t/p/original/", "/t/p/w780/")) alt="Cover artwork" referrerpolicy="no-referrer"; }
                @else { (stand(poster, logo.clone())) }
                div .inside {
                    h2 {
                        @if let Some(l) = &logo { img .icon src=(l) alt=(one("Studio/Platform")); } @else if !television { span .icon { "🎬" } }
                        (one("Title"))
                    }
                    @if let Some(r) = e.values.get("Air Dates") { p { (show(r)) } }
                    p .soft { (one("Logline")) }
                    @if !e.videos.is_empty() {
                        p .soft { "Playing on the page:" }
                        div .playing { @for v in &e.videos { a href=(v) target="_blank" rel="noopener noreferrer" aria-label="Watch this video" { (thumbnail(v)) } } }
                    }
                }
            }
            dl .panel {
                @for f in fields {
                    @let v = e.values.get(&f.name).map(show).unwrap_or_default();
                    div .missing[v.is_empty()] {
                        dt { (f.label) }
                        dd { @if v.is_empty() { "Blank" } @else { (v) } @if e.new_options.contains(&f.name) { " (new option)" } }
                    }
                }
            }
        }
        form method="post" action="/save" {
            (entry_inputs(user, e.kind, e.tmdb_id, e.season, e.request.as_deref().unwrap_or_default()))
            input type="hidden" name="tracker" value=(e.tracker.as_deref().unwrap_or_default());
            input type="hidden" name="cover_url" value=(e.cover.as_deref().unwrap_or_default());
            @for v in &e.videos { input type="hidden" name="video" value=(v); }
            @for (k, v) in &e.values {
                @match v {
                    Content::One(v) => { input type="hidden" name={ "f:" (k) } value={ @if e.new_options.contains(k) { "+" } (v) }; }
                    Content::Many(v) => { @for x in v { input type="hidden" name={ "m:" (k) } value=(x); } }
                    Content::Range { start, end } => {
                        input type="hidden" name={ "s:" (k) } value=(start);
                        input type="hidden" name={ "e:" (k) } value=(end.as_deref().unwrap_or_default());
                    }
                }
            }
            @if duplicate.is_some() { input type="hidden" name="allow_duplicate" value="yes"; }
            div .actions {
                button .main { @if duplicate.is_some() { "Add a second row" } @else { "Add to " @if also.is_empty() { (t.name) } @else { "both years" } } }
                button formaction="/review" { "Keep editing" }
            }
        }
    };
    allow_image(page(user, "Preview", "", body).into_response(), e.cover.as_deref())
}

pub async fn save(State(app): AppState, s: Submitted) -> Res<Response> {
    let e = entry(&s.form)?;
    match app.add(&s.user, &e).await {
        // Redirecting means reloading the page can't send the form again.
        Ok(a) => Ok(Redirect::to(&format!("/add?added={}{}", a.page_id, if a.problem.is_some() { "&problem=1" } else { "" })).into_response()),
        Err(f) if f.status == 409 && f.message.contains("already in") => {
            let t = app.target(&e).await?;
            let fields = app.fields(&t.source).await?;
            Ok(preview_page(&app, &s.user, &t, &e, &fields, &app.also_in(&e, &t).await?, Some(&f.message)).await)
        }
        Err(f) => {
            f.log();
            edit_again(&app, &s.user, &e, Some(&f.message)).await
        }
    }
}

pub async fn undo(State(app): AppState, s: Submitted) -> Res<Redirect> {
    app.undo(&s.user, s.form.get("page_id")).await?;
    Ok(Redirect::to("/add"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(extra: &[(&str, &str)]) -> Fields {
        let base = [("kind", "tv"), ("id", "5"), ("season", "2")];
        Fields(base.iter().chain(extra).map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    #[test]
    fn forms_become_entries() {
        let e = entry(&form(&[
            ("f:Title", "X"),
            ("m:Genre", "Drama"),
            ("m:Genre", "Horror"),
            ("f:Season", "+S11"),
            ("s:Air Dates", "2026-01-01"),
            ("e:Air Dates", ""),
            ("cover", "/a.jpg"),
        ]))
        .unwrap();
        assert_eq!(e.values["Genre"], Content::Many(vec!["Drama".into(), "Horror".into()]));
        assert_eq!(e.values["Season"], Content::One("S11".into()));
        assert_eq!(e.new_options, ["Season"]);
        assert_eq!(e.values["Air Dates"], Content::Range { start: "2026-01-01".into(), end: None });
        assert_eq!(e.cover.as_deref(), Some("https://image.tmdb.org/t/p/original/a.jpg"));
        assert_eq!((e.tmdb_id, e.season), (Some(5), Some(2)));
        assert!(entry(&form(&[("cover", "/../../x")])).is_err());
    }

    #[test]
    fn the_index_lists_titles_by_month() {
        let row = |id: &str, category: &str, start: &str| Row {
            page_id: id.into(),
            url: String::new(),
            title: format!("Title {id}"),
            category: category.into(),
            season: String::new(),
            platform: String::new(),
            start: start.into(),
            end: String::new(),
            imdb: String::new(),
            created: String::new(),
        };
        let rows = [
            row("old", "Television", "2026-02-27"),
            row("a", "Television", "2026-03-02"),
            row("b", "DTS Movie", "2026-03-05"),
            row("c", "Television", "2026-03-09"),
            row("d", "Television", "2027-01-04"),
            row("e", "", ""),
        ];
        let now = index(&rows, "2026-03", "2026-03", false, false).into_string();
        for id in ["a", "b", "c", "d", "e"] {
            assert_eq!(now.matches(&format!("Title {id}<")).count(), 1, "{id}");
        }
        assert!(!now.contains("Title old") && now.contains("past=1"));
        let at = |s: &str| now.find(s).unwrap_or_else(|| panic!("{s} is missing"));
        assert!(at("Title a<") < at("Title c<") && at("Title c<") < at("January 2027") && at("January 2027") < at("No date yet"));
        assert!(at("No date yet") < at("Title b<"), "movies come after television");
        assert_eq!(now.matches(" open>").count(), 2, "the current month is open on both tabs");
        assert!(index(&rows, "2025-03", "2026-03", false, true).into_string().contains("Title old<"));
        let next = coming_up(&rows, "2026-03-05").into_string();
        assert!(next.contains("Title b<") && next.contains("Title d<") && !next.contains("Title a<") && !next.contains("Title e<"));
    }

    #[test]
    fn markup_is_escaped() {
        let Html(h) = message("<script>", "\"><img src=x onerror=alert(1)>");
        assert!(!h.contains("<script>") && !h.contains("<img"));
    }
}
