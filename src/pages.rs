//! The pages people use to add shows. All HTML is built here with maud, which escapes every value.
//! Nothing depends on JavaScript: each step is an ordinary form or link.

use crate::{
    App, ImageHost,
    auth::{Fields, Submitted, User},
    error::{Fail, Res},
    logos::Logo,
    notion::Field,
    tmdb::{self, Kind, is_image_path},
    tracker::{Content, Draft, NewEntry, Tracker, Values},
};
use axum::{
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use maud::{DOCTYPE, Html as Markup, html};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};

type AppState = State<Arc<App>>;

/// Backdrops shown before "More artwork" is opened.
const FIRST_IMAGES: usize = 12;

fn shell(title: &str, body: Markup) -> Html<String> {
    Html(
        html! {
            (DOCTYPE)
            html lang="en" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    meta name="color-scheme" content="dark";
                    title { (title) " · Lorehounds Show Tracker" }
                    link rel="stylesheet" href={ "/assets/app.css?v=" (env!("CARGO_PKG_VERSION")) };
                    link rel="icon" href="/assets/icon.png";
                }
                body { (body) }
            }
        }
        .into_string(),
    )
}

pub fn page(user: &User, title: &str, here: &str, body: Markup) -> Html<String> {
    let link = |to: &str, name: &str| html! { a href=(to) aria-current=[(here == to).then_some("page")] { (name) } };
    shell(
        title,
        html! {
            a .skip href="#main" { "Skip to content" }
            header .top {
                a .brand href="/" { img src="/assets/wordmark.png" alt="The Lorehounds Podcast" width="635" height="285"; }
                nav aria-label="Main" {
                    (link("/", "Add a show"))
                    @if user.admin {
                        (link("/admin/people", "People"))
                        (link("/admin/trackers", "Trackers"))
                        (link("/admin/logos", "Logos"))
                        (link("/admin/keys", "API keys"))
                        (link("/admin/settings", "Settings"))
                        (link("/admin/activity", "Activity"))
                    }
                }
                form .who method="post" action="/logout" {
                    (csrf(user))
                    span { (user.name) }
                    button .quiet { "Sign out" }
                }
            }
            main #main { (body) }
            footer {
                "This product uses the TMDB API but is not endorsed or certified by TMDB. Streaming logos come from JustWatch."
            }
        },
    )
}

pub fn csrf(user: &User) -> Markup {
    html! { input type="hidden" name="csrf" value=(user.csrf); }
}

pub fn message(title: &str, text: &str) -> Html<String> {
    shell(title, html! { main .lone { div .panel { h1 { (title) } p { (text) } p { a .button href="/" { "Back to the start" } } } } })
}

pub fn login(next: &str) -> Html<String> {
    let next: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
    shell(
        "Sign in",
        html! {
            main .lone {
                img .mark src="/assets/wordmark.png" alt="The Lorehounds Podcast" width="635" height="285";
                h1 { "Show tracker" }
                p .soft { "Find a show or movie and add it to the Notion tracker." }
                a .button.main href={ "/auth/start?next=" (next) } { "Sign in" }
            }
        },
    )
}

pub async fn asset(Path(file): Path<String>) -> Response {
    let (kind, bytes): (_, &'static [u8]) = match file.as_str() {
        "app.css" => ("text/css; charset=utf-8", include_bytes!("../assets/app.css")),
        "wordmark.png" => ("image/png", include_bytes!("../assets/wordmark.png")),
        "icon.png" => ("image/png", include_bytes!("../assets/icon.png")),
        _ => return Fail::new(404, "There's nothing at this address.").into_response(),
    };
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "public, max-age=86400")], bytes).into_response()
}

pub async fn logo(State(app): AppState, _u: User, Path(platform): Path<String>) -> Res<Response> {
    match app.logo(&platform).await? {
        Logo::Png { bytes, .. } => Ok(([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "private, max-age=300")], bytes).into_response()),
        _ => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

// ---- Search ----

#[derive(Deserialize)]
pub struct Find {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tracker: String,
}

fn poster(path: Option<&String>) -> Markup {
    html! {
        @if let Some(p) = path { img .poster src=(tmdb::image(p, "w154")) alt="" width="44" height="66" loading="lazy"; }
        @else { span .poster.blank {} }
    }
}

pub async fn home(State(app): AppState, user: User, Query(f): Query<Find>) -> Res<Html<String>> {
    if app.trackers().await?.is_empty() {
        return Ok(page(
            &user,
            "Welcome",
            "/",
            html! {
                h1 { "Connect your tracker" }
                div .panel {
                    @if user.admin {
                        p { "Two things are needed before shows can be added:" }
                        ol {
                            li { a href="/admin/settings" { "Add the Notion and TMDB keys" } " (skip this if they were set when the app was installed)" }
                            li { a href="/admin/trackers" { "Choose the Notion tracker" } }
                        }
                    } @else { p { "An administrator needs to connect the Notion tracker first." } }
                }
            },
        ));
    }
    let t = app.tracker(None).await?;
    let mut hits = app.search(&f.q).await?;
    app.mark_added(&mut hits).await?;
    let upcoming = if f.q.is_empty() { Some(upcoming(&app, &t).await) } else { None };
    Ok(page(
        &user,
        "Add a show",
        "/",
        html! {
            h1 { "Add a show or movie" }
            form .search method="get" action="/" role="search" {
                input type="search" name="q" value=(f.q) placeholder="Search by title" aria-label="Title" required maxlength="100" autofocus[f.q.is_empty()];
                button .main { "Search" }
            }
            @if let Some(list) = upcoming { (list) }
            @else if hits.is_empty() {
                p .empty { "Nothing on TMDB matches “" (f.q) "”. Check the spelling, or try the original title." }
            } @else {
                ul .list.panel {
                    @for h in &hits {
                        @let done = h.kind == Kind::Movie && !h.added.is_empty();
                        li .done[done] {
                            a href={ "/add/" (h.kind.path()) "/" (h.tmdb_id) } {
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
                        }
                    }
                }
            }
        },
    ))
}

async fn upcoming(app: &App, t: &Tracker) -> Markup {
    let today = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    let rows = match app.tracker_rows(&t.source).await {
        Ok(r) => r,
        Err(f) => {
            f.log();
            return html! { p .notice { (f.message) } };
        }
    };
    let total = rows.len();
    let mut next: Vec<_> = rows.into_iter().filter(|r| r.start >= today).collect();
    next.sort_by(|a, b| a.start.cmp(&b.start));
    html! {
        section {
            h2 { "Coming up" small { (total) " titles in " (t.name) } }
            @if next.is_empty() { p .empty { "Nothing in this tracker starts after today." } }
            @else {
                ul .list.panel {
                    @for r in next.iter().take(8) {
                        li { a href=(r.url) target="_blank" rel="noopener noreferrer" {
                            time .date datetime=(r.start) { (pretty(&r.start)) }
                            span .what { strong { (r.title) } small { (r.platform) @if !r.season.is_empty() { " · " (r.season) } } }
                            span .go { "Open in Notion ↗" }
                        } }
                    }
                }
            }
        }
    }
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

pub async fn choose(State(app): AppState, user: User, Path((kind, id)): Path<(String, u64)>, Query(f): Query<Find>) -> Res<Response> {
    if kind_of(&kind)? == Kind::Movie {
        let d = app.draft(Some(&f.tracker), Kind::Movie, id, None).await?;
        return Ok(editor(&user, &app.trackers().await?, &d, None, None));
    }
    let d = app.title(Kind::Tv, id).await?;
    let seasons = app.seasons(&d).await?;
    let title = d["name"].as_str().unwrap_or_default();
    Ok(page(
        &user,
        title,
        "",
        html! {
            p .crumb { a href="/" { "← Search" } }
            h1 { (title) }
            p .soft { "Which season are you adding?" }
            @if seasons.is_empty() { p .empty { "TMDB doesn't list any seasons for this show yet." } }
            ul .list.panel {
                @for x in seasons.iter().rev() {
                    li .done[x.in_tracker.is_some()] {
                        a href={ "/add/tv/" (id) "/" (x.number) } {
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
        },
    )
    .into_response())
}

pub async fn choose_season(State(app): AppState, user: User, Path((kind, id, season)): Path<(String, u64, u32)>, Query(f): Query<Find>) -> Res<Response> {
    let kind = kind_of(&kind)?;
    let d = app.draft(Some(&f.tracker), kind, id, Some(season)).await?;
    Ok(editor(&user, &app.trackers().await?, &d, None, None))
}

// ---- Review form ----

fn entry_inputs(user: &User, kind: Kind, id: u64, season: Option<u32>) -> Markup {
    html! {
        (csrf(user))
        input type="hidden" name="kind" value=(kind.path());
        input type="hidden" name="id" value=(id);
        @if let Some(n) = season { input type="hidden" name="season" value=(n); }
    }
}

/// Lets the page show one cover that is hosted somewhere other than TMDB.
fn allow_image(mut r: Response, cover: Option<&str>) -> Response {
    if let Some(u) = cover.and_then(|c| url::Url::parse(c).ok()).filter(|u| u.scheme() == "https") {
        r.extensions_mut().insert(ImageHost(u.origin().ascii_serialization()));
    }
    r
}

fn editor(user: &User, trackers: &[Tracker], d: &Draft, edited: Option<&NewEntry>, problem: Option<&str>) -> Response {
    let values = edited.map_or(&d.values, |e| &e.values);
    let cover = edited.map_or(d.cover.as_deref(), |e| e.cover.as_deref());
    let chosen = cover.and_then(|c| c.strip_prefix("https://image.tmdb.org/t/p/original")).unwrap_or_default();
    let outside = cover.filter(|_| !d.backdrops.iter().any(|b| b == chosen)).unwrap_or_default();
    // The chosen image is always in view, even when it comes from further down TMDB's list.
    let (mut first, mut rest): (Vec<&String>, Vec<&String>) = (d.backdrops.iter().take(FIRST_IMAGES).collect(), d.backdrops.iter().skip(FIRST_IMAGES).collect());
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
    let here = format!("/add/{}/{}{}", d.kind.path(), d.tmdb_id, d.season.map_or(String::new(), |n| format!("/{n}")));
    let asked = edited.and_then(|e| e.tracker.as_deref()).unwrap_or_default();
    let small = |f: &&Field| !matches!(f.kind.as_str(), "rich_text" | "multi_select") && f.kind != "url";
    let body = html! {
        p .crumb { a href="/" { "← Search" } }
        h1 { (d.heading) }
        p .soft { "Everything here can be changed, and nothing is sent until you've seen a preview." }
        @if let Some(y) = d.missing_year {
            div .notice {
                p { "This starts in " (y) ", and there's no " (y) " tracker yet." }
                @if user.admin { a .button href={ "/admin/trackers/new/" (y) "?next=" (here) } { "Set up the " (y) " tracker" } }
                @else { p { "An administrator can set it up under Trackers. Or choose another tracker below." } }
            }
        }
        @if let Some(p) = problem { p .notice.bad role="alert" { (p) } }
        @if let Some(r) = &d.existing {
            p .notice { "This looks like it's already in the tracker: " a href=(r.url) target="_blank" rel="noopener noreferrer" { (r.title) " " (r.season) } "." }
        }
        form method="post" action="/preview" {
            (entry_inputs(user, d.kind, d.tmdb_id, d.season))
            // Pressing Enter in a text box uses the first button, so that one must be the safe default.
            button .hidden tabindex="-1" aria-hidden="true" { "Preview" }
            section .panel {
                h2 { "Artwork" small { (d.backdrops.len()) " on TMDB" } }
                div .arts {
                    @for (i, b) in first.iter().enumerate() { (picture(b, i)) }
                    label .art.none { input type="radio" name="cover" value="" checked[chosen.is_empty()]; span { "No artwork, or use the link below" } }
                }
                @if !rest.is_empty() {
                    details {
                        summary { "More artwork (" (rest.len()) ")" }
                        div .arts { @for (i, b) in rest.iter().enumerate() { (picture(b, i + first.len())) } }
                    }
                }
                label .field { span { "Or link to another image" }
                    input type="url" name="cover_url" value=(outside) placeholder="https://" pattern="https://.*";
                    em .hint { "This replaces the choice above." }
                }
            }
            section .panel {
                h2 { "Details" }
                label .field { span { "Tracker" }
                    select name="tracker" {
                        option value="" selected[asked.is_empty()] {
                            "By start date" @if d.missing_year.is_none() && asked.is_empty() { " (" (d.tracker.name) ")" }
                        }
                        @for t in trackers { option value=(t.id) selected[t.id == asked] { (t.name) } }
                    }
                }
                div .grid { @for f in d.fields.iter().filter(small) { (input(f, values, &d.notes)) } }
            }
            section .panel {
                h2 { "Description and links" }
                @for f in d.fields.iter().filter(|f| !small(f)) {
                    (input(f, values, &d.notes))
                    @if f.name == "Logline" {
                        p .picks {
                            @if let Some(Content::One(v)) = values.get("Logline") { span { (v.chars().count()) " characters" } }
                            @if !d.tagline.is_empty() { button .quiet formaction="/review" name="use" value="tagline" { "Use the tagline: “" (d.tagline) "”" } }
                            @if !d.overview.is_empty() { button .quiet formaction="/review" name="use" value="overview" { "Use TMDB's overview (" (d.overview.chars().count()) " characters)" } }
                        }
                    }
                }
            }
            div .actions { button .main { "Preview" } a .button href="/" { "Cancel" } }
        }
    };
    allow_image(page(user, &d.heading, "", body).into_response(), Some(outside))
}

fn input(f: &Field, values: &Values, notes: &BTreeMap<String, String>) -> Markup {
    let name = format!("f:{}", f.name);
    let one = match values.get(&f.name) {
        Some(Content::One(v)) => v.as_str(),
        _ => "",
    };
    let note = html! { @if let Some(n) = notes.get(&f.name) { em { (n) } } };
    let required = f.kind == "title";
    match f.kind.as_str() {
        "select" => {
            let new = !one.is_empty() && !f.options.iter().any(|o| o == one);
            html! { label .field { span { (f.name) }
                select name=(name) {
                    option value="" { "–" }
                    @if new { option value={ "+" (one) } selected { (one) " (new)" } }
                    @for o in &f.options { option value=(o) selected[o == one] { (o) } }
                }
                @if new { em { "“" (one) "” isn't an option in Notion yet. Saving will create it." } }
                (note)
            } }
        }
        "multi_select" => {
            let many: &[String] = if let Some(Content::Many(v)) = values.get(&f.name) { v } else { &[] };
            html! { fieldset { legend { (f.name) }
                div .chips { @for o in &f.options { label { input type="checkbox" name={ "m:" (f.name) } value=(o) checked[many.contains(o)]; span { (o) } } } }
                (note)
            } }
        }
        "date" => {
            let (start, end) = match values.get(&f.name) {
                Some(Content::Range { start, end }) => (start.as_str(), end.as_deref().unwrap_or_default()),
                _ => ("", ""),
            };
            html! { fieldset .wide { legend { (f.name) }
                div .pair {
                    label .field { span { "First" } input type="date" name={ "s:" (f.name) } value=(start); }
                    label .field { span { "Last" } input type="date" name={ "e:" (f.name) } value=(end); }
                }
                (note)
            } }
        }
        "rich_text" => html! { label .field { span { (f.name) } textarea name=(name) rows="3" maxlength="10000" { (one) } (note) } },
        "url" => html! { label .field { span { (f.name) } input type="url" name=(name) value=(one) placeholder="https://"; (note) } },
        "checkbox" => html! { label .tick { input type="checkbox" name=(name) value="true" checked[one == "true"]; span { (f.name) } } },
        kind => html! { label .field.wide[required] { span { (f.name) }
            input type=(match kind { "email" => "email", "number" => "number", _ => "text" }) name=(name) value=(one) required[required] maxlength="300"; (note)
        } },
    }
}

/// Rebuilds the entry from the form. Values are only sorted here; checking happens before saving.
fn entry(f: &Fields) -> Res<NewEntry> {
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
    let typed = f.get("cover_url");
    let cover = match (typed, f.get("cover")) {
        ("", "") => None,
        ("", p) if is_image_path(p) => Some(tmdb::image(p, "original")),
        ("", _) => return Err(Fail::bad("That artwork could not be used.")),
        (u, _) => Some(u.into()),
    };
    Ok(NewEntry {
        tracker: Some(f.get("tracker").into()),
        kind: kind_of(f.get("kind"))?,
        tmdb_id: f.get("id").parse().map_err(|_| Fail::bad("The form was not understood."))?,
        season: f.get("season").parse().ok(),
        cover,
        values,
        new_options,
        allow_duplicate: f.get("allow_duplicate") == "yes",
    })
}

async fn edit_again(app: &App, user: &User, e: &NewEntry, problem: Option<&str>) -> Res<Response> {
    let d = app.draft(e.tracker.as_deref(), e.kind, e.tmdb_id, e.season).await?;
    Ok(editor(user, &app.trackers().await?, &d, Some(e), problem))
}

/// Back to the form with the person's edits intact, optionally swapping in a different logline.
pub async fn review(State(app): AppState, s: Submitted) -> Res<Response> {
    let mut e = entry(&s.form)?;
    let usage = s.form.get("use");
    if !usage.is_empty() {
        let d = app.title(e.kind, e.tmdb_id).await?;
        let text = if usage == "tagline" { &d["tagline"] } else { &d["overview"] };
        e.values.insert("Logline".into(), Content::One(text.as_str().unwrap_or_default().into()));
    }
    edit_again(&app, &s.user, &e, None).await
}

pub async fn preview(State(app): AppState, s: Submitted) -> Res<Response> {
    let e = entry(&s.form)?;
    let t = match app.target(&e).await {
        Ok(t) => t,
        Err(f) => return edit_again(&app, &s.user, &e, Some(&f.message)).await,
    };
    let fields = app.fields(&t.source).await?;
    if let Err(f) = app.check(&e, &fields) {
        return edit_again(&app, &s.user, &e, Some(&f.message)).await;
    }
    Ok(preview_page(&app, &s.user, &t, &e, &fields, None).await)
}

async fn preview_page(app: &App, user: &User, t: &Tracker, e: &NewEntry, fields: &[Field], duplicate: Option<&str>) -> Response {
    let one = |f: &str| match e.values.get(f) {
        Some(Content::One(v)) => v.as_str(),
        _ => "",
    };
    let television = one("Category") == "Television";
    let logo = match app.entry_logo(e).await {
        Logo::Png { bytes, .. } => Some(format!("data:image/png;base64,{}", STANDARD.encode(bytes))),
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
        p .soft { "Going into " (t.name) "." }
        @for m in e.mismatches(t) { p .notice { (m) } }
        @if let Some(d) = duplicate { p .notice.bad role="alert" { (d) " You can still add it as a second row." } }
        div .preview {
            article .card {
                @if let Some(c) = &e.cover { img .cover src=(c.replace("/t/p/original/", "/t/p/w780/")) alt="Cover artwork" referrerpolicy="no-referrer"; }
                @else { div .cover.blank { "No artwork" } }
                div .inside {
                    h2 {
                        @if let Some(l) = &logo { img .icon src=(l) alt=(one("Studio/Platform")); } @else if !television { span .icon { "🎬" } }
                        (one("Title"))
                    }
                    @if let Some(r) = e.values.get("Air Dates") { p { (show(r)) } }
                    p .soft { (one("Logline")) }
                }
            }
            dl .panel {
                @for f in fields {
                    @let v = e.values.get(&f.name).map(show).unwrap_or_default();
                    div .missing[v.is_empty()] {
                        dt { (f.name) }
                        dd { @if v.is_empty() { "Blank" } @else { (v) } @if e.new_options.contains(&f.name) { " (new option)" } }
                    }
                }
            }
        }
        form method="post" action="/save" {
            (entry_inputs(user, e.kind, e.tmdb_id, e.season))
            input type="hidden" name="tracker" value=(e.tracker.as_deref().unwrap_or_default());
            input type="hidden" name="cover_url" value=(e.cover.as_deref().unwrap_or_default());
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
                button .main { @if duplicate.is_some() { "Add a second row" } @else { "Add to " (t.name) } }
                button formaction="/review" { "Keep editing" }
            }
        }
    };
    allow_image(page(user, "Preview", "", body).into_response(), e.cover.as_deref())
}

pub async fn save(State(app): AppState, s: Submitted) -> Res<Response> {
    let e = entry(&s.form)?;
    match app.add(&s.user, &e).await {
        Ok(a) => Ok(page(
            &s.user,
            "Added",
            "",
            html! {
                h1 { "Added to the tracker" }
                div .panel {
                    p { strong { @if let Some(Content::One(v)) = e.values.get("Title") { (v) } } " is now in every view it belongs to." }
                    div .actions {
                        @if crate::tracker::web_link(&a.url, true).is_ok() { a .button.main href=(a.url) target="_blank" rel="noopener noreferrer" { "Open in Notion ↗" } }
                        a .button href="/" { "Add another" }
                        form method="post" action="/undo" { (csrf(&s.user)) input type="hidden" name="page_id" value=(a.page_id); button .quiet { "Undo" } }
                    }
                }
            },
        )
        .into_response()),
        Err(f) if f.status == 409 && f.message.contains("already in") => {
            let t = app.target(&e).await?;
            let fields = app.fields(&t.source).await?;
            Ok(preview_page(&app, &s.user, &t, &e, &fields, Some(&f.message)).await)
        }
        Err(f) => {
            f.log();
            edit_again(&app, &s.user, &e, Some(&f.message)).await
        }
    }
}

pub async fn undo(State(app): AppState, s: Submitted) -> Res<Redirect> {
    app.undo(&s.user, s.form.get("page_id")).await?;
    Ok(Redirect::to("/"))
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
        assert_eq!((e.tmdb_id, e.season), (5, Some(2)));
        assert!(entry(&form(&[("cover", "/../../x")])).is_err());
    }

    #[test]
    fn markup_is_escaped() {
        let Html(h) = message("<script>", "\"><img src=x onerror=alert(1)>");
        assert!(!h.contains("<script>") && !h.contains("<img"));
    }
}
