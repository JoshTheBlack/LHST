//! Copying everything out of Notion, once.
//!
//! Nothing in Notion is changed, and the app keeps reading from Notion until an administrator says
//! to switch. Until then the copy can be made again as often as anyone likes.

use crate::{
    App,
    auth::{Admin, Submitted, User},
    board::{self, Filter, Sort, View, decoded},
    db::text,
    error::{Fail, Res},
    logos::{self, Logo},
    model::{Tag, rank},
    notion::runs,
    pages::{csrf, page},
    store::{Column, Kept, Title},
    tmdb::{list, s},
    tracker::{Content, OTHER},
};
use axum::{
    extract::State,
    response::{IntoResponse, Redirect, Response},
};
use maud::html;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// How a copy is going.
#[derive(Clone, Default, serde::Serialize, utoipa::ToSchema)]
pub struct Progress {
    pub running: bool,
    pub finished: bool,
    pub step: String,
    pub done: usize,
    pub total: usize,
    pub problem: Option<String>,
    /// Things worth knowing afterwards.
    pub notes: Vec<String>,
}

/// Field types in Notion that this app has too.
const KINDS: [&str; 8] = ["title", "rich_text", "select", "multi_select", "date", "url", "number", "checkbox"];

/// Emojis that only said "show" or "movie". The platform's logo says more.
const GENERIC: [&str; 7] = ["🎬", "📺", "🎥", "🎞", "🎞️", "🍿", "📽️"];

fn column(name: &str, p: &Value) -> Option<Column> {
    let kind = s(&p["type"]).filter(|k| KINDS.contains(&k.as_str()))?;
    let options = list(&p[&kind]["options"]).iter().filter_map(|o| Some(Tag { name: s(&o["name"])?, color: s(&o["color"]).unwrap_or_else(|| "default".into()) })).collect();
    Some(Column { options, ..Column::new(name, &kind) })
}

/// Adds another year's fields and choices to those already found.
fn merge(all: &mut Vec<Column>, more: Vec<Column>) {
    for c in more {
        match all.iter_mut().find(|a| a.name == c.name) {
            Some(a) => {
                let new: Vec<Tag> = c.options.into_iter().filter(|o| !a.options.iter().any(|x| x.name == o.name)).collect();
                a.options.extend(new);
            }
            None => all.push(c),
        }
    }
}

/// A value in this app's form. The second part is a time of day, if the date had one.
fn value(p: &Value) -> Option<(Kept, Option<String>)> {
    let kind = p["type"].as_str()?;
    let v = &p[kind];
    let one = |t: String| Some((Kept::Plain(Content::One(t)), None)).filter(|(k, _)| *k != Kept::Plain(Content::One(String::new())));
    match kind {
        "title" | "rich_text" => {
            let r = runs(v);
            let words: String = r.iter().map(|r| r.text.as_str()).collect();
            let styled = kind == "rich_text" && r.iter().any(|r| r.bold || r.italic || r.link.is_some());
            if styled { Some((Kept::Rich(r), None)) } else { one(words.trim().into()) }
        }
        "select" => one(s(&v["name"])?),
        "multi_select" => {
            let all: Vec<String> = list(v).iter().filter_map(|t| s(&t["name"])).collect();
            (!all.is_empty()).then_some((Kept::Plain(Content::Many(all)), None))
        }
        "date" => {
            let (start, end) = (s(&v["start"])?, s(&v["end"]));
            let day = |d: &str| d.get(..10).unwrap_or(d).to_string();
            Some((Kept::Plain(Content::Range { start: day(&start), end: end.as_deref().map(day) }), start.get(11..16).map(Into::into)))
        }
        "url" => one(s(v)?),
        "number" => one(v.as_f64()?.to_string()),
        "checkbox" => (*v == true).then(|| (Kept::Plain(Content::One("true".into())), None)),
        _ => None,
    }
}

/// One condition from Notion, if this app has the same kind.
fn condition(field: &str, c: &Value) -> Option<Filter> {
    let (rule, v) = c.as_object()?.iter().find(|(k, _)| k.as_str() != "property" && k.as_str() != "type")?.1.as_object()?.iter().next()?;
    let is = match v {
        Value::Array(a) => a.iter().filter_map(s).collect(),
        Value::String(v) => vec![v.clone()],
        // "Is empty" carries `true` instead of a value.
        _ => vec![String::new()],
    };
    let not = match rule.as_str() {
        "equals" | "contains" | "is_empty" => false,
        "does_not_equal" | "does_not_contain" | "is_not_empty" => true,
        _ => return None,
    };
    Some(Filter { field: field.into(), is, not })
}

/// Everything a view keeps out or puts in order. False if some of it has no counterpart here.
fn rules(raw: &Value, names: &HashMap<String, String>, v: &mut View) -> bool {
    let named = |id: &str| names.get(&decoded(id)).or_else(|| names.get(id)).cloned();
    let mut whole = true;
    for (id, c) in raw["quick_filters"].as_object().into_iter().flatten() {
        // A filter someone opened but never filled in is empty, and hides nothing.
        if c.as_object().is_none_or(|c| c.is_empty()) {
            continue;
        }
        match named(id).and_then(|n| condition(&n, c)) {
            Some(f) => v.filters.push(f),
            None => whole = false,
        }
    }
    let f = &raw["filter"];
    if !f.is_null() {
        let every = if f["and"].is_array() { list(&f["and"]).to_vec() } else { vec![f.clone()] };
        for c in every {
            match c["property"].as_str().and_then(named).and_then(|n| condition(&n, &c)) {
                Some(f) => v.filters.push(f),
                None => whole = false,
            }
        }
    }
    v.sorts = list(&raw["sorts"]).iter().filter_map(|x| Some(Sort { field: named(x["property"].as_str()?)?, descending: x["direction"] == "descending" })).collect();
    whole
}

impl App {
    fn step(&self, change: impl FnOnce(&mut Progress)) {
        change(&mut self.import.lock().unwrap_or_else(|e| e.into_inner()));
    }

    pub fn import_progress(&self) -> Progress {
        self.import.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Starts a copy in the background. It takes a minute or two, longer than a page should.
    pub async fn start_import(self: &Arc<Self>, by: &User) -> Res<()> {
        if self.own() {
            return Err(Fail::bad(
                "Titles are already kept in this app. Copying again would undo every change made since, so switch back to Notion first if that's what you want.",
            ));
        }
        if self.trackers().await?.is_empty() {
            return Err(Fail::bad("Connect the Notion trackers first, so there's something to copy."));
        }
        {
            let mut p = self.import.lock().unwrap_or_else(|e| e.into_inner());
            if p.running {
                return Err(Fail::new(409, "A copy is already being made."));
            }
            *p = Progress { running: true, step: "Reading fields and views".into(), ..Default::default() };
        }
        self.record(&by.name, "Started copying everything from Notion").await;
        let app = self.clone();
        tokio::spawn(async move {
            let result = app.bring_over().await;
            app.step(|p| {
                p.running = false;
                match result {
                    Ok(()) => p.finished = true,
                    Err(f) => {
                        p.problem = Some(f.message.clone());
                        f.log();
                    }
                }
            });
        });
        Ok(())
    }

    async fn fetch_picture(&self, url: &str) -> Res<Vec<u8>> {
        let bad = |e: reqwest::Error| Fail::new(502, "A picture could not be downloaded.").detail(crate::error::cause(e));
        let r = self.http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(bad)?;
        if r.content_length().is_some_and(|n| n > 12 << 20) {
            return Err(Fail::bad("A picture is larger than 12 MB."));
        }
        Ok(r.bytes().await.map_err(bad)?.to_vec())
    }

    async fn bring_over(self: &Arc<Self>) -> Res<()> {
        let mut trackers = self.trackers().await?;
        // The main tracker's views and field order win.
        trackers.sort_by_key(|t| (!t.main, -t.year));
        let (mut columns, mut views, mut raw_rows) = (vec![], Vec::<View>::new(), vec![]);
        for t in &trackers {
            let d = self.notion_get(&format!("data_sources/{}", t.source)).await?;
            let mut names = HashMap::new();
            let mut found = vec![];
            for (name, p) in d["properties"].as_object().into_iter().flatten() {
                names.insert(decoded(p["id"].as_str().unwrap_or_default()), name.clone());
                match column(name, p) {
                    Some(c) => found.push(c),
                    None => self.step(|x| {
                        let note = format!("“{name}” in {} was left out, because it's a kind of field this app doesn't keep.", t.name);
                        x.notes.push(note);
                    }),
                }
            }
            found.sort_by_key(|c| (rank(&c.name), c.name.clone()));
            merge(&mut columns, found);

            let database = s(&d["parent"]["database_id"]).unwrap_or_default();
            for v in list(&self.notion_get(&format!("views?database_id={database}&page_size=100")).await?["results"]) {
                let raw = self.notion_get(&format!("views/{}", v["id"].as_str().unwrap_or_default())).await?;
                if raw["data_source_id"].as_str().is_some_and(|x| x != t.source) {
                    continue;
                }
                let Some(mut v) = board::view(&raw, &names) else { continue };
                // The same views exist on every year, and here one set serves them all.
                if views.iter().any(|o| o.name == v.name) {
                    continue;
                }
                if !rules(&raw, &names, &mut v) {
                    let note = format!("The view “{}” has a filter this app doesn't have, so check what it shows.", v.name);
                    self.step(|p| p.notes.push(note));
                }
                if !matches!(v.kind.as_str(), "gallery" | "table" | "timeline") {
                    let note = format!("The view “{}” was a {}, and is a table here.", v.name, v.kind);
                    self.step(|p| p.notes.push(note));
                    v.kind = if v.kind == "board" { "gallery" } else { "table" }.into();
                }
                views.push(v);
            }

            let mut cursor = None::<String>;
            loop {
                let mut body = json!({"page_size": 100});
                if let Some(c) = &cursor {
                    body["start_cursor"] = json!(c);
                }
                let r = self.notion_post(&format!("data_sources/{}/query", t.source), &body).await?;
                raw_rows.extend(list(&r["results"]).iter().map(|r| (t.clone(), r.clone())));
                cursor = s(&r["next_cursor"]);
                if cursor.is_none() {
                    break;
                }
            }
        }

        self.step(|p| (p.step, p.total) = ("Copying titles and artwork".into(), raw_rows.len()));
        let items: HashMap<String, String> =
            self.db().rows("SELECT page_id, item FROM entries WHERE page_id <> ''", &[]).await?.iter().map(|r| (text(r, "page_id"), text(r, "item"))).collect();
        let mut titles = vec![];
        // The pictures titles use as icons, by platform, for platforms with no logo of their own.
        let mut icons: BTreeMap<String, HashMap<String, (usize, String)>> = BTreeMap::new();
        let (mut moved, mut lost) = (vec![], 0);
        for (t, r) in &raw_rows {
            let mut x = Title::new(&t.source);
            x.id = s(&r["id"]).unwrap_or(x.id);
            x.item = items.get(&x.id).cloned().unwrap_or_default();
            x.created = r["created_time"].as_str().and_then(|c| c.parse::<jiff::Timestamp>().ok()).map_or(x.created, |c| c.as_second());
            for (name, p) in r["properties"].as_object().into_iter().flatten() {
                let Some((v, time)) = value(p).filter(|_| columns.iter().any(|c: &Column| c.name == *name)) else { continue };
                x.data.insert(name.clone(), v);
                if let Some(time) = time.filter(|_| name == "Air Dates") {
                    x.set("Air Time", &Content::One(time));
                    x.by_hand.push("Air Time".into());
                }
            }
            let title = x.one("Title");

            if let Some(u) = s(&r["cover"]["external"]["url"]).filter(|u| u.starts_with("https://")) {
                // TMDB is meant to be linked to. Artwork on other sites can vanish, and tells them who is looking.
                x.cover = match u.starts_with("https://image.tmdb.org/") {
                    true => u,
                    false => self.keep_from_notion(&u).await.unwrap_or(u),
                };
            } else if let Some(u) = s(&r["cover"]["file"]["url"]) {
                match self.keep_from_notion(&u).await {
                    Ok(p) => x.cover = p,
                    Err(f) => {
                        f.log();
                        self.step(|p| p.notes.push(format!("The artwork of “{title}” couldn't be copied: {}", f.message)));
                    }
                }
            }

            let icon = &r["icon"];
            let picture = s(&icon["file"]["url"]).or_else(|| s(&icon["external"]["url"])).or_else(|| s(&icon["custom_emoji"]["url"]));
            let platform = x.one("Studio/Platform");
            match (s(&icon["emoji"]), picture) {
                (Some(e), _) if !GENERIC.contains(&e.as_str()) => x.icon = e,
                (_, Some(u)) if platform.is_empty() || platform == OTHER => x.icon = self.keep_from_notion(&u).await.unwrap_or_default(),
                (_, Some(u)) => {
                    let file = u.split('?').next().and_then(|p| p.rsplit('/').next()).unwrap_or_default().to_string();
                    icons.entry(App::slot_of(&x.one("Category"), &platform)).or_default().entry(file).or_insert((0, u)).0 += 1;
                }
                _ => {}
            }

            let (videos, mut notes, left) = board::sorted_out(self.blocks(&x.id, 0, &mut 20).await?);
            lost += left;
            x.videos = videos;
            for u in board::pictures_in(&mut notes) {
                if let Ok(p) = self.keep_from_notion(u).await {
                    *u = p;
                }
            }
            if !notes.is_empty() {
                x.notes = serde_json::to_string(&notes).unwrap_or_default();
            }

            // Titles filed under TBD that do have a date.
            if x.start().is_some() && matches!(x.one("Quarter").as_str(), "" | "TBD") {
                let keep: Vec<String> = ["Year", "Week Day"].iter().filter(|f| !matches!(x.one(f).as_str(), "" | "TBD")).map(|f| f.to_string()).collect();
                x.follow_dates(t.year, &keep);
                moved.push(format!("{title} to {}", x.one("Quarter")));
            }
            titles.push(x);
            self.step(|p| p.done += 1);
        }

        self.step(|p| p.step = "Copying logos".into());
        self.bring_logos(&columns, icons).await?;

        self.step(|p| p.step = "Saving".into());
        self.save_columns(&columns).await?;
        self.save_views(&views).await?;
        self.db().run("DELETE FROM titles", &[]).await?;
        for t in &titles {
            self.save_title(t).await?;
        }
        self.fill_in().await?;
        let count = titles.len();
        self.step(|p| {
            if !moved.is_empty() {
                p.notes.insert(0, format!("These had a date but were still under TBD, so they moved: {}.", moved.join(", ")));
            }
            if lost > 0 {
                p.notes.push(format!("{lost} things written on title pages couldn't be read from Notion, such as uploaded videos or embeds."));
            }
            p.step = format!("Copied {count} titles, {} fields and {} views", columns.len(), views.len());
        });
        Ok(())
    }

    async fn keep_from_notion(&self, url: &str) -> Res<String> {
        let bytes = self.fetch_picture(url).await?;
        self.save_picture(logos::lighter(bytes)).await
    }

    /// Keeps the Lorehounds' own logos: their emojis first, then whatever picture a platform's titles use most.
    async fn bring_logos(&self, columns: &[Column], mut icons: BTreeMap<String, HashMap<String, (usize, String)>>) -> Res<()> {
        for p in columns.iter().filter(|c| c.name == "Studio/Platform").flat_map(|c| &c.options) {
            for category in ["Television", "Movie"] {
                icons.entry(App::slot_of(category, &p.name)).or_default();
            }
        }
        for (slot, used) in icons {
            if slot == OTHER {
                continue;
            }
            let from = match self.logo(&slot).await? {
                Logo::Png { custom: true, .. } => continue,
                Logo::Emoji { url, .. } => Some(url),
                // Studios keep the logo TMDB has, which is what movies are meant to show.
                Logo::Png { .. } if slot.starts_with("movie:") => continue,
                _ => used.into_values().max_by_key(|(n, _)| *n).map(|(_, u)| u),
            };
            if let Some(u) = from {
                let kept = async { self.save_logo(&slot, "custom", &logos::custom(&self.fetch_picture(&u).await?)?).await };
                if let Err(f) = kept.await {
                    f.log();
                    self.step(|p| p.notes.push(format!("The {slot} logo couldn't be copied. You can upload one under Logos.")));
                }
            }
        }
        Ok(())
    }

    /// Starts using the copy, or goes back to Notion.
    pub async fn switch(&self, by: &User, own: bool) -> Res<()> {
        if own && self.db().row("SELECT id FROM titles WHERE removed = 0", &[]).await?.is_none() {
            return Err(Fail::bad("Copy everything from Notion first."));
        }
        if !own && self.setting("notion_token").await?.is_none() {
            return Err(Fail::bad("There is no Notion key any more, so there is nothing to go back to."));
        }
        if !own && self.trackers().await?.iter().any(|t| t.source.starts_with("own:")) {
            return Err(Fail::bad("At least one year was started in this app and doesn't exist in Notion. Remove that year first to go back."));
        }
        if own {
            self.fill_in().await?;
        }
        self.use_own(own).await?;
        self.record(&by.name, if own { "Switched to the app's own storage" } else { "Switched back to Notion" }).await;
        Ok(())
    }
}

pub async fn show(State(app): State<Arc<App>>, a: Admin) -> Res<Response> {
    let p = app.import_progress();
    let kept = app.db().rows("SELECT id FROM titles WHERE removed = 0", &[]).await?.len();
    let connected = app.setting("notion_token").await?.is_some();
    let place = if app.bucket().await?.is_some() { "your S3 storage" } else { "the database, because no S3 storage is set up" };
    let body = html! {
        h1 { "Where titles live" }
        @if p.running {
            div .panel role="status" {
                h2 { "Copying from Notion" }
                p { (p.step) @if p.total > 0 { ": " (p.done) " of " (p.total) } "…" }
                progress max=(p.total.max(1)) value=(p.done) {}
                p .soft { "This page updates itself. You can leave it, and the copying goes on." }
            }
        } @else {
            @if let Some(m) = &p.problem { p .notice.bad role="alert" { "The copy stopped: " (m) " Nothing has been switched, and you can start again." } }
            @if p.finished {
                div .notice role="status" {
                    p { strong { (p.step) "." } }
                    @if !p.notes.is_empty() { ul { @for n in &p.notes { li { (n) } } } }
                }
            }
            @if app.own() {
                div .panel {
                    h2 { "Titles are kept in this app" small { (kept) } }
                    p { "Notion isn't read or changed." }
                    @if connected {
                        details { summary { "Go back to Notion" }
                            p { "The app would read and change Notion again. Changes made here since the copy are kept, but don't show while Notion is in use, and are never sent to Notion." }
                            form method="post" { (csrf(&a.0)) button name="do" value="notion" { "Use Notion again" } }
                        }
                        p .soft { "When you're sure you won't, remove the Notion key under " a href="/admin/settings" { "Settings" } "." }
                    }
                }
            } @else {
                div .panel {
                    h2 { "1. Copy everything from Notion" }
                    p { "This copies every title, field, view, picture and logo. It only reads from Notion, and people can go on using the app meanwhile. It takes a minute or two." }
                    p .soft { "Pictures will go in " (place) "." }
                    form method="post" { (csrf(&a.0)) button .main[kept == 0] name="do" value="copy" { @if kept == 0 { "Copy from Notion" } @else { "Copy again" } } }
                    @if kept > 0 { p .soft { "Copying again replaces the present copy of " (kept) " titles." } }
                }
                div .panel {
                    h2 { "2. Switch" }
                    @if kept == 0 { p .soft { "Once there's a copy, you can start using it here." } }
                    @else {
                        p { "The app stops using Notion, and Browse opens to everyone without signing in. Changes made in Notion after the copy aren't picked up, so copy again first if there were any." }
                        form method="post" { (csrf(&a.0)) button .main name="do" value="own" { "Use the copy" } }
                    }
                }
            }
        }
    };
    let mut r = page(&a.0, "Where titles live", "/admin/settings", body).into_response();
    if p.running {
        r.headers_mut().insert("refresh", axum::http::HeaderValue::from_static("2"));
    }
    Ok(r)
}

pub async fn change(State(app): State<Arc<App>>, s: Submitted) -> Res<Redirect> {
    let s = s.admin()?;
    match s.form.get("do") {
        "copy" => app.start_import(&s.user).await?,
        "own" => app.switch(&s.user, true).await?,
        "notion" => app.switch(&s.user, false).await?,
        _ => return Err(Fail::bad("The form was not understood.")),
    }
    Ok(Redirect::to("/admin/titles"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notion_values_are_understood() {
        let one = |v: &str| Some((Kept::Plain(Content::One(v.into())), None));
        assert_eq!(value(&json!({"type": "select", "select": {"name": "Q1"}})), one("Q1"));
        assert_eq!(value(&json!({"type": "rich_text", "rich_text": [{"plain_text": "a "}, {"plain_text": "b"}]})), one("a b"));
        assert!(matches!(value(&json!({"type": "rich_text", "rich_text": [{"plain_text": "a", "annotations": {"bold": true}}]})), Some((Kept::Rich(_), None))));
        assert_eq!(value(&json!({"type": "rich_text", "rich_text": []})), None);
        let (v, time) = value(&json!({"type": "date", "date": {"start": "2027-01-20T21:00:00.000-05:00", "end": null}})).unwrap();
        assert_eq!((v, time.as_deref()), (Kept::Plain(Content::Range { start: "2027-01-20".into(), end: None }), Some("21:00")));
        assert!(column("Email", &json!({"type": "email"})).is_none(), "the email field stays behind");
    }

    #[test]
    fn notion_filters_and_sorting_carry_over() {
        let names = HashMap::from([("GIe_".to_string(), "Category".to_string()), ("L[:U".into(), "Air Dates".into())]);
        let mut v = View::new("x", "gallery", &[]);
        let raw = json!({"quick_filters": {"GIe_": {"select": {"equals": ["Movie", "DTS Movie"]}}, "f<{R": {}}, "filter": null, "sorts": [{"property": "L[:U", "direction": "descending"}]});
        assert!(rules(&raw, &names, &mut v));
        assert_eq!((v.filters.len(), v.filters[0].field.as_str(), v.filters[0].is.len()), (1, "Category", 2));
        assert_eq!((v.sorts[0].field.as_str(), v.sorts[0].descending), ("Air Dates", true));
        let odd = json!({"filter": {"or": [{"property": "GIe_", "select": {"equals": "Movie"}}]}});
        assert!(!rules(&odd, &names, &mut v), "says so when a filter can't be carried over");
    }
}
