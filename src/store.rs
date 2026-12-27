//! Titles, fields and views kept in the app's own database.
//!
//! The rest of the app asks for entries and views without knowing where they live. While
//! `App::own` is off, the same questions are answered from Notion by `board.rs` and `notion.rs`.

use crate::{
    App,
    auth::{User, now},
    crypto,
    db::{Val, int, json, parsed, text},
    edit::flat,
    error::{Fail, Res},
    logos,
    model::{Cell, Entry, Field, Icon, Row, Run, Tag, rank},
    tmdb::Kind,
    tracker::{Content, Tracker, Values, quarter_year, week_day},
    vals,
    view::{Group, View},
};
use serde::{Deserialize, Serialize};
use sqlx::any::AnyRow;
use std::{
    collections::{BTreeMap, HashMap},
    sync::atomic::Ordering,
};
use utoipa::ToSchema;

/// A value as it is saved. Formatted text imported from Notion keeps its bold, italics and links.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Kept {
    Rich(Vec<Run>),
    Plain(Content),
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Column {
    /// What the API and saved values call it. Never changes.
    pub name: String,
    /// What people see.
    pub label: String,
    /// `title`, `rich_text`, `select`, `multi_select`, `date`, `time`, `url`, `number`, `checkbox`, or `fact` for what only TMDB fills in.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub options: Vec<Tag>,
    /// Whether people who aren't signed in see it.
    #[serde(default = "crate::view::yes")]
    pub public: bool,
}

impl Column {
    pub fn new(name: &str, kind: &str) -> Self {
        Self { name: name.into(), label: name.into(), kind: kind.into(), options: vec![], public: true }
    }
}

/// Everything saved about one title.
#[derive(Clone, Default)]
pub struct Title {
    pub id: String,
    pub source: String,
    /// The TMDB title it is, as `tv:1399:2` or `movie:603`. Empty when unknown.
    pub item: String,
    pub data: BTreeMap<String, Kept>,
    /// What TMDB says that nobody edits, such as the cast.
    pub facts: BTreeMap<String, Cell>,
    pub episodes: Vec<Episode>,
    pub cover: String,
    /// Path of TMDB's poster, when it's sure to be for this season. Only drawn in place of missing artwork.
    pub poster: String,
    /// An emoji or a picture's address. Empty for the platform's logo.
    pub icon: String,
    pub videos: Vec<String>,
    /// Anything else that was written on its Notion page.
    pub notes: String,
    /// Fields a person has set to something other than TMDB's value.
    pub by_hand: Vec<String>,
    /// TMDB's values when they were last looked at. Nothing before the first look.
    pub seen: Option<Values>,
    pub updates: Values,
    /// TMDB values someone decided against, which aren't offered again until TMDB changes them.
    pub ignored: Values,
    pub created: i64,
    pub checked: i64,
    pub removed: i64,
    /// Shared by the rows of a show that is listed in several years. Empty for any other title.
    pub run: String,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Episode {
    pub number: u32,
    pub name: String,
    pub date: Option<String>,
    pub minutes: Option<u64>,
    /// `finale`, `mid_season` or `standard`, as TMDB marks them.
    pub kind: String,
}

/// Keeps every query a literal, so no value can ever be formatted into one.
macro_rules! titles {
    ($rest:literal) => {
        concat!(
            "SELECT id, source, item, data, facts, episodes, cover, icon, videos, notes, by_hand, seen, updates, ignored, created, checked, removed, poster, run FROM titles ",
            $rest
        )
    };
}

const NEW_TITLE: &str = "INSERT INTO titles (source, item, data, facts, episodes, cover, icon, videos, notes, by_hand, seen, updates, ignored, created, checked, removed, poster, run, id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

/// A title as it is saved, in the order of the statement above.
fn kept(t: &Title) -> Vec<Val> {
    vals![
        &t.source,
        &t.item,
        json(&t.data),
        json(&t.facts),
        json(&t.episodes),
        &t.cover,
        &t.icon,
        json(&t.videos),
        &t.notes,
        json(&t.by_hand),
        json(&t.seen),
        json(&t.updates),
        json(&t.ignored),
        t.created,
        t.checked,
        t.removed,
        &t.poster,
        &t.run,
        &t.id
    ]
    .to_vec()
}

fn title(r: &AnyRow) -> Title {
    Title {
        id: text(r, "id"),
        source: text(r, "source"),
        item: text(r, "item"),
        data: parsed(&text(r, "data")),
        facts: parsed(&text(r, "facts")),
        episodes: parsed(&text(r, "episodes")),
        cover: text(r, "cover"),
        icon: text(r, "icon"),
        videos: parsed(&text(r, "videos")),
        notes: text(r, "notes"),
        by_hand: parsed(&text(r, "by_hand")),
        seen: parsed(&text(r, "seen")),
        updates: parsed(&text(r, "updates")),
        ignored: parsed(&text(r, "ignored")),
        created: int(r, "created"),
        checked: int(r, "checked"),
        removed: int(r, "removed"),
        poster: text(r, "poster"),
        run: text(r, "run"),
    }
}

impl Title {
    pub fn new(source: &str) -> Self {
        // As long as a Notion ID, so both kinds fit the same addresses.
        Self { id: crypto::hash(&crypto::token())[..32].into(), source: source.into(), created: now(), ..Default::default() }
    }

    /// The values as the edit form and the API know them.
    pub fn values(&self) -> Values {
        self.data
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    Kept::Plain(c) => c.clone(),
                    Kept::Rich(r) => Content::One(r.iter().map(|r| r.text.as_str()).collect()),
                };
                (k.clone(), v)
            })
            .collect()
    }

    pub fn one(&self, name: &str) -> String {
        flat(self.values().get(name))
    }

    pub fn set(&mut self, name: &str, value: &Content) {
        if flat(Some(value)).is_empty() {
            self.data.remove(name);
        } else {
            self.data.insert(name.into(), Kept::Plain(value.clone()));
        }
    }

    /// Sets a value that a person chose somewhere else, formatting and all.
    pub fn take(&mut self, name: &str, value: Option<&Kept>) {
        match value {
            Some(v) => self.data.insert(name.into(), v.clone()),
            None => self.data.remove(name),
        };
        self.settled_by_hand(name);
    }

    /// Remembers that a person decided on a field's value, so TMDB's is offered but never ticked by default.
    pub fn settled_by_hand(&mut self, name: &str) {
        let have = self.values();
        self.by_hand.retain(|h| h != name);
        if self.seen.as_ref().map(|s| flat(s.get(name))).unwrap_or_default() != flat(have.get(name)) {
            self.by_hand.push(name.into());
        }
        self.updates.retain(|n, v| flat(have.get(n)) != flat(Some(v)));
    }

    pub fn start(&self) -> Option<jiff::civil::Date> {
        match self.data.get("Air Dates") {
            Some(Kept::Plain(Content::Range { start, .. })) => start.parse().ok(),
            _ => None,
        }
    }

    pub fn end(&self) -> Option<jiff::civil::Date> {
        match self.data.get("Air Dates") {
            Some(Kept::Plain(Content::Range { end: Some(e), .. })) => e.parse().ok(),
            _ => self.start(),
        }
    }

    /// Fills in what follows from the start date, leaving alone anything in `keep` or set by a person.
    /// "Binge" is a choice about the schedule and not a weekday, so it stays too.
    pub fn follow_dates(&mut self, tracker_year: i64, keep: &[String]) -> Vec<&'static str> {
        let Some(start) = self.start() else { return vec![] };
        let (quarter, year) = quarter_year(start, tracker_year);
        let mut changed = vec![];
        for (name, want) in [("Quarter", quarter), ("Year", year), ("Week Day", week_day(start).to_string())] {
            let have = self.one(name);
            let skip = keep.iter().chain(&self.by_hand).any(|k| k == name)
                || have == want
                || (name == "Week Day" && (self.one("Category") != "Television" || !matches!(have.as_str(), "" | "TBD" | "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun")));
            if !skip {
                self.set(name, &Content::One(want));
                changed.push(name);
            }
        }
        changed
    }

    pub fn entry(&self, columns: &[Column], address: &str) -> Entry {
        let time = self.one("Air Time");
        let mut cells: Vec<(String, Cell)> = vec![];
        for c in columns {
            let cell = if c.kind == "fact" { self.facts.get(&c.name).cloned() } else { self.data.get(&c.name).and_then(|v| shown(c, v, &time)) };
            cells.extend(cell.map(|x| (c.name.clone(), x)));
        }
        let (start, end) = match self.data.get("Air Dates") {
            Some(Kept::Plain(Content::Range { start, end })) => (start.clone(), end.clone().unwrap_or_default()),
            _ => Default::default(),
        };
        Entry {
            row: Row {
                page_id: self.id.clone(),
                url: address.into(),
                title: self.one("Title"),
                category: self.one("Category"),
                season: self.one("Season"),
                platform: self.one("Studio/Platform"),
                start,
                end,
                imdb: self.one("IMDb"),
                created: jiff::Timestamp::from_second(self.created).map(|t| t.to_string()).unwrap_or_default(),
            },
            icon: match self.icon.as_str() {
                "" => None,
                i if i.starts_with("/picture/") || i.starts_with("https://") => Some(Icon::Image(i.into())),
                i => Some(Icon::Emoji(i.into())),
            },
            cover: (!self.cover.is_empty()).then(|| self.cover.clone()),
            poster: Some(&self.poster).filter(|p| crate::tmdb::is_image_path(p)).map(|p| crate::tmdb::image(p, "w342")),
            cells,
        }
    }
}

/// A date and Eastern time together, with the right offset for that day of the year.
pub fn at(date: &str, time: &str) -> Option<String> {
    let when = format!("{date}T{time}:00").parse::<jiff::civil::DateTime>().ok()?;
    let zone = crate::dates::eastern();
    let seconds = zone.to_offset(zone.to_timestamp(when).ok()?).seconds();
    Some(format!("{when}{}{:02}:{:02}", if seconds < 0 { '-' } else { '+' }, seconds.abs() / 3600, seconds.abs() / 60 % 60))
}

/// A saved value in the form it is shown.
fn shown(c: &Column, v: &Kept, time: &str) -> Option<Cell> {
    let tag = |n: &String| c.options.iter().find(|o| o.name == *n).cloned().unwrap_or_else(|| Tag { name: n.clone(), color: "default".into() });
    Some(match (c.kind.as_str(), v) {
        (_, Kept::Rich(r)) => Cell::Text(r.clone()),
        ("date", Kept::Plain(Content::Range { start, end })) => {
            let start = if c.name == "Air Dates" && !time.is_empty() { at(start, time).unwrap_or_else(|| start.clone()) } else { start.clone() };
            Cell::Dates { start, end: end.clone() }
        }
        ("multi_select", Kept::Plain(Content::Many(m))) => Cell::Tags(m.iter().map(tag).collect()),
        ("select", Kept::Plain(Content::One(o))) => Cell::Tags(vec![tag(o)]),
        ("url", Kept::Plain(Content::One(o))) => Cell::Link(o.clone()),
        ("time", Kept::Plain(Content::One(o))) => Cell::Plain(format!("{} ET", clock(o))),
        ("checkbox", _) => Cell::Plain("Yes".into()),
        ("number", Kept::Plain(Content::One(o))) => Cell::Plain(o.clone()),
        (_, Kept::Plain(Content::One(o))) => Cell::Text(vec![Run { text: o.clone(), bold: false, italic: false, link: None }]),
        _ => return None,
    })
}

/// `21:00` the way Americans write it.
pub fn clock(v: &str) -> String {
    v.parse::<jiff::civil::Time>().map_or(v.into(), |t| t.strftime("%-I:%M %p").to_string())
}

// ---- What a new installation starts with ----

fn options(list: &[(&str, &str)]) -> Vec<Tag> {
    list.iter().map(|(n, c)| Tag { name: n.to_string(), color: c.to_string() }).collect()
}

fn all(color: &str, names: &str) -> Vec<Tag> {
    names.split('|').map(|n| Tag { name: n.into(), color: color.into() }).collect()
}

/// What TMDB knows about a title that nobody types in. They can be placed on any view or page.
pub const FACTS: [&str; 11] =
    ["Status", "Runtime", "Age Rating", "Next Episode", "Created By", "Directed By", "Cast", "Digital Release", "Film Collection", "Original Language", "Official Site"];

/// Fields TMDB can suggest a value for.
pub const FROM_TMDB: [&str; 16] = [
    "Title",
    "Category",
    "Studio/Platform",
    "Season",
    "Air Dates",
    "Air Time",
    "Week Day",
    "Initial Episode Release",
    "Total Episodes",
    "Quarter",
    "Year",
    "Genre",
    "Logline",
    "Trailer",
    "IMDb",
    "Wikipedia",
];

/// The fields a tracker starts with when it isn't copied from Notion.
pub fn first_columns() -> Vec<Column> {
    let with = |n: &str, k: &str, o: Vec<Tag>| Column { options: o, ..Column::new(n, k) };
    let mut out = vec![
        with("Title", "title", vec![]),
        with("Category", "select", options(&[("Television", "green"), ("Movie", "blue"), ("DTS Movie", "pink")])),
        with(
            "Studio/Platform",
            "select",
            all(
                "blue",
                "20th Century Studios|A24|ABC|Amazon|AMC+|AppleTV|BBC|Bravo|Crunchyroll|Disney+|Walt Disney Studios|Disney (MCU)|Disney (Star Wars)|Focus Features|FX|HBO Max|Hulu|Lionsgate|MGM|Netflix|Other|Paramount|PBS|Peacock|Disney (Pixar)|Showtime|Sony Pictures|Starz|Syfy|TNT|Toho Studios|Universal Pictures|Warner (DCU)|Warner Bros. Animation|Warner Brothers Studios",
            ),
        ),
        with(
            "Season",
            "select",
            options(&[
                ("S01", "red"),
                ("S02", "purple"),
                ("S03", "blue"),
                ("S04", "yellow"),
                ("S05", "brown"),
                ("S06", "default"),
                ("S07", "pink"),
                ("S08", "gray"),
                ("LtdSeries", "blue"),
                ("N/A", "green"),
            ]),
        ),
        with("Air Dates", "date", vec![]),
        with("Air Time", "time", vec![]),
        with(
            "Week Day",
            "select",
            options(&[
                ("--", "default"),
                ("Binge", "red"),
                ("Sun", "brown"),
                ("Mon", "orange"),
                ("Tue", "yellow"),
                ("Wed", "green"),
                ("Thu", "blue"),
                ("Fri", "purple"),
                ("Sat", "pink"),
                ("TBD", "gray"),
            ]),
        ),
        with("Initial Episode Release", "select", options(&[("1ep", "brown"), ("2ep", "orange"), ("3ep", "yellow"), ("4ep", "pink"), ("TBD", "default"), ("Binge", "red")])),
        with("Total Episodes", "select", {
            let mut o: Vec<Tag> = (1..=24).map(|n| Tag { name: if n == 1 { "1ep".into() } else { format!("{n}eps") }, color: "default".into() }).collect();
            o.extend(options(&[("N/A", "green"), ("TBD", "red")]));
            o
        }),
        with("Quarter", "select", options(&[("Q1", "yellow"), ("Q2", "brown"), ("Q3", "green"), ("Q4", "orange"), ("TBD", "blue")])),
        with("Year", "select", options(&[("TBD", "brown")])),
        with(
            "Genre",
            "multi_select",
            all(
                "default",
                "Action|Action/Adventure|Adventure|Animated|Biography|Comedy|Crime|Documentary|Drama|Drama/War|Family|Fantasy|History|Horror|Kids|Musical|Mystery|Reality|Romance|Sci-Fi|Supernatural|Thriller|Western",
            ),
        ),
        with("Logline", "rich_text", vec![]),
        with("Podcast", "multi_select", vec![]),
        with("Coverage", "select", options(&[("Full", "green"), ("Check-in", "gray"), ("Oneshot", "orange"), ("TBD", "yellow")])),
        with("Trailer", "url", vec![]),
        with("IMDb", "url", vec![]),
        with("Wikipedia", "url", vec![]),
        with("Story Synopsis", "rich_text", vec![]),
        with("Production Notes", "rich_text", vec![]),
    ];
    out.extend(FACTS.map(|f| Column::new(f, "fact")));
    out
}

pub fn first_views() -> Vec<View> {
    let view = |name: &str, kind: &str, fields: &[&str]| View::new(name, kind, fields);
    let card = ["Title", "Air Dates", "Season", "Week Day", "Total Episodes", "Category", "Logline"];
    let list = ["Year", "Quarter", "Title", "Logline", "Air Dates", "Category", "Genre", "Story Synopsis", "Production Notes", "IMDb", "Wikipedia", "Trailer"];
    let every = [
        "Year",
        "Title",
        "Logline",
        "Category",
        "Season",
        "Studio/Platform",
        "Quarter",
        "Air Dates",
        "Total Episodes",
        "Week Day",
        "Initial Episode Release",
        "Genre",
        "Story Synopsis",
        "Production Notes",
        "IMDb",
        "Wikipedia",
        "Trailer",
        "Podcast",
        "Coverage",
    ];
    let quarters = Some("Quarter".to_string());
    vec![
        view("TV Gallery", "gallery", &card).only("Category", &["Television"]).by(quarters.clone()),
        view("Movie Gallery", "gallery", &card).only("Category", &["Movie", "DTS Movie"]).by(quarters.clone()),
        view("Timeline", "timeline", &["Title", "Total Episodes", "Week Day", "Air Dates"]),
        view("TV List", "table", &list).only("Category", &["Television"]),
        view("Movie List", "table", &list).only("Category", &["Movie", "DTS Movie"]),
        view("Chronological", "table", &every).by(quarters),
        view("By Platform", "table", &every).by(Some("Studio/Platform".into())),
    ]
}

// ---- Views ----

/// Whether a title belongs in a view.
pub fn passes(v: &View, e: &Entry) -> bool {
    v.filters.iter().all(|f| {
        let has: Vec<String> = match e.cell(&f.field) {
            Some(Cell::Tags(t)) => t.iter().map(|t| t.name.clone()).collect(),
            Some(c) => vec![crate::view::words(c)],
            None => vec![String::new()],
        };
        // "Anything" is written as a filter with no choices, which keeps every title.
        f.is.is_empty() || has.iter().any(|h| f.is.contains(h)) != f.not
    })
}

/// Something to sort by: options in the order they are listed, and everything else as text. Empty values go last.
fn place(e: &Entry, field: &str, options: &HashMap<String, Vec<String>>) -> (bool, usize, String) {
    match e.cell(field) {
        None => (true, 0, String::new()),
        Some(Cell::Tags(t)) => {
            let first = t.first().map(|t| t.name.as_str()).unwrap_or_default();
            (false, options.get(field).and_then(|o| o.iter().position(|o| o == first)).unwrap_or(usize::MAX), first.to_lowercase())
        }
        Some(Cell::Dates { start, .. }) => (false, 0, start.clone()),
        Some(c) => (false, 0, crate::view::words(c).to_lowercase()),
    }
}

pub fn arranged(v: &View, options: &HashMap<String, Vec<String>>, entries: &[Entry]) -> Vec<Group> {
    let mut rows: Vec<&Entry> = entries.iter().filter(|e| passes(v, e)).collect();
    rows.sort_by(|a, b| {
        for s in &v.sorts {
            let (x, y) = (place(a, &s.field, options), place(b, &s.field, options));
            let order = if s.descending && !x.0 && !y.0 { y.cmp(&x) } else { x.cmp(&y) };
            if order.is_ne() {
                return order;
            }
        }
        (a.row.title.to_lowercase(), &a.row.season).cmp(&(b.row.title.to_lowercase(), &b.row.season))
    });
    let order: Vec<String> = rows.iter().map(|e| e.row.page_id.clone()).collect();
    crate::view::grouped(v, options, entries, &order)
}

/// Where titles live when nobody ever chose. A year started in this app only exists here, so one of those settles it: without that, a new installation would look for its titles in Notion after its first restart.
fn starts_here(notion_key: bool, sources: &[&str]) -> bool {
    sources.iter().any(|s| s.starts_with("own:")) || (!notion_key && sources.is_empty())
}

impl App {
    /// Whether titles live in this app rather than in Notion.
    pub fn own(&self) -> bool {
        self.own.load(Ordering::Relaxed)
    }

    /// Refuses what the app can't do while titles are in Notion.
    pub fn only_here(&self) -> Res<()> {
        if self.own() {
            return Ok(());
        }
        Err(Fail::bad(
            "This works once titles are kept in this app. At the moment they're in Notion, so its own views and fields are used. An administrator can change that under Settings → Keep titles in this app, and Notion will stay in step.",
        ))
    }

    pub async fn use_own(&self, yes: bool) -> Res<()> {
        self.save_setting("titles_in", if yes { "app" } else { "notion" }).await?;
        self.own.store(yes, Ordering::Relaxed);
        self.rows.lock().await.clear();
        self.layouts.lock().await.clear();
        Ok(())
    }

    /// Works out at start-up where titles live. An installation that never had anything to do with Notion starts with the app's own storage.
    pub async fn find_titles(&self) -> Res<()> {
        let own = match self.setting("titles_in").await? {
            Some(v) => v == "app",
            None => starts_here(self.setting("notion_token").await?.is_some(), &self.trackers().await?.iter().map(|t| t.source.as_str()).collect::<Vec<_>>()),
        };
        self.own.store(own, Ordering::Relaxed);
        if own { self.fill_in().await } else { Ok(()) }
    }

    /// Adds fields and views when there are none, and any facts this version knows that the last one didn't.
    pub async fn fill_in(&self) -> Res<()> {
        let mut have = self.columns().await?;
        if have.is_empty() {
            self.save_columns(&first_columns()).await?;
        } else {
            let missing: Vec<Column> = first_columns().into_iter().filter(|c| (c.kind == "fact" || c.name == "Air Time") && !have.iter().any(|h| h.name == c.name)).collect();
            if !missing.is_empty() {
                have.extend(missing);
                self.save_columns(&have).await?;
            }
        }
        if self.own_views().await?.is_empty() {
            self.save_views(&first_views()).await?;
        }
        Ok(())
    }

    // ---- Fields ----

    pub async fn columns(&self) -> Res<Vec<Column>> {
        let rows = self.db().rows("SELECT name, label, kind, options, shown FROM title_fields ORDER BY place", &[]).await?;
        Ok(rows
            .iter()
            .map(|r| Column { name: text(r, "name"), label: text(r, "label"), kind: text(r, "kind"), options: parsed(&text(r, "options")), public: int(r, "shown") == 1 })
            .collect())
    }

    /// Replaces the whole list, in this order.
    pub async fn save_columns(&self, columns: &[Column]) -> Res<()> {
        let mut all = vec![];
        for (i, c) in columns.iter().enumerate() {
            all.push(vals![&c.name, &c.label, &c.kind, json(&c.options), i64::from(c.public), i as i64].to_vec());
        }
        self.db().replace("DELETE FROM title_fields", "INSERT INTO title_fields (name, label, kind, options, shown, place) VALUES (?, ?, ?, ?, ?, ?)", &all).await
    }

    /// The fields a person can fill in.
    pub async fn own_fields(&self) -> Res<Vec<Field>> {
        let list = self.columns().await?.into_iter().filter(|c| c.kind != "fact");
        let mut out: Vec<Field> = list.map(|c| Field { name: c.name, label: c.label, kind: c.kind, options: c.options.into_iter().map(|o| o.name).collect() }).collect();
        out.sort_by_key(|f| rank(&f.name));
        Ok(out)
    }

    /// Adds dropdown choices that a value uses and the field doesn't have yet.
    pub async fn learn_options(&self, values: &Values) -> Res<()> {
        let _only = self.choices.lock().await;
        let mut columns = self.columns().await?;
        let mut grew = false;
        for c in columns.iter_mut().filter(|c| matches!(c.kind.as_str(), "select" | "multi_select")) {
            let used: Vec<&String> = match values.get(&c.name) {
                Some(Content::One(v)) => vec![v],
                Some(Content::Many(v)) => v.iter().collect(),
                _ => continue,
            };
            for v in used.into_iter().filter(|v| !v.trim().is_empty()) {
                if !c.options.iter().any(|o| o.name == *v) {
                    let color = if c.name == "Studio/Platform" { "blue" } else { "default" };
                    c.options.push(Tag { name: v.clone(), color: color.into() });
                    grew = true;
                }
            }
        }
        if grew { self.save_columns(&columns).await } else { Ok(()) }
    }

    // ---- Titles ----

    pub async fn own_titles(&self, source: &str) -> Res<Vec<Title>> {
        Ok(self.db().rows(titles!("WHERE source = ? AND removed = 0"), vals![source]).await?.iter().map(title).collect())
    }

    pub async fn all_titles(&self) -> Res<Vec<Title>> {
        Ok(self.db().rows(titles!("WHERE removed = 0"), &[]).await?.iter().map(title).collect())
    }

    pub async fn trash(&self) -> Res<Vec<Title>> {
        Ok(self.db().rows(titles!("WHERE removed > 0 ORDER BY removed DESC"), &[]).await?.iter().map(title).collect())
    }

    pub async fn find_title(&self, id: &str) -> Res<Option<Title>> {
        Ok(self.db().row(titles!("WHERE id = ?"), vals![id]).await?.as_ref().map(title))
    }

    pub async fn own_title(&self, id: &str) -> Res<Title> {
        self.find_title(id).await?.filter(|t| t.removed == 0).ok_or_else(|| Fail::new(404, "That title isn't on the tracker. It may have been removed."))
    }

    /// The other titles of a run.
    pub async fn of_run(&self, run: &str, but: &str) -> Res<Vec<Title>> {
        Ok(self.db().rows(titles!("WHERE run = ? AND id <> ?"), vals![run, but]).await?.iter().map(title).collect())
    }

    /// Saves a title, and brings its rows in other years in line with it.
    pub async fn save_title(&self, t: &Title) -> Res<()> {
        self.write_title(t).await?;
        if !t.run.is_empty() && t.removed == 0 {
            self.pass_on(t).await?;
        }
        self.changed.notify_one();
        Ok(())
    }

    /// Saves this one row. Everything else should use `save_title`, or the rows of a run drift apart.
    pub async fn write_title(&self, t: &Title) -> Res<()> {
        self.db().put("UPDATE titles SET source = ?, item = ?, data = ?, facts = ?, episodes = ?, cover = ?, icon = ?, videos = ?, notes = ?, by_hand = ?, seen = ?, updates = ?, ignored = ?, created = ?, checked = ?, removed = ?, poster = ?, run = ? WHERE id = ?", NEW_TITLE, &kept(t)).await
    }

    /// Puts these titles in place of every other, or changes nothing if that fails.
    pub async fn replace_titles(&self, all: &[Title]) -> Res<()> {
        self.db().replace("DELETE FROM titles", NEW_TITLE, &all.iter().map(kept).collect::<Vec<_>>()).await
    }

    pub fn title_link(&self, id: &str) -> String {
        self.cfg.link(&format!("/title/{id}"))
    }

    pub async fn own_entries(&self, source: &str) -> Res<Vec<Entry>> {
        let columns = self.columns().await?;
        Ok(self.own_titles(source).await?.iter().map(|t| t.entry(&columns, &self.title_link(&t.id))).collect())
    }

    /// Deletes one title in the trash for good, with its rows in other years, or everything in it.
    pub async fn empty_trash(&self, by: &User, id: Option<&str>) -> Res<u64> {
        let ids: Option<Vec<String>> = match id {
            Some(id) => match self.find_title(id).await?.filter(|t| t.removed > 0) {
                Some(t) => Some(self.thrown_together(t).await?.into_iter().map(|t| t.id).collect()),
                None => return Ok(0),
            },
            None => None,
        };
        self.before_deleting(ids.as_deref()).await?;
        let gone = match ids {
            Some(ids) => {
                let mut gone = 0;
                for id in &ids {
                    gone += self.db().run("DELETE FROM titles WHERE removed > 0 AND id = ?", vals![id]).await?;
                }
                gone
            }
            None => self.db().run("DELETE FROM titles WHERE removed > 0", &[]).await?,
        };
        if gone > 0 {
            self.forget_deleted().await?;
            self.record(&by.name, &format!("Deleted {gone} from the trash for good")).await;
        }
        Ok(gone)
    }

    // ---- Views ----

    pub async fn own_views(&self) -> Res<Vec<View>> {
        let rows = self.db().rows("SELECT id, name, kind, setup FROM title_views WHERE kind <> 'page' ORDER BY place", &[]).await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let mut v: View = serde_json::from_str(&text(r, "setup")).ok()?;
                (v.id, v.name, v.kind) = (text(r, "id"), text(r, "name"), text(r, "kind"));
                Some(v)
            })
            .collect())
    }

    /// Replaces every view, in this order.
    pub async fn save_views(&self, views: &[View]) -> Res<()> {
        let mut all = vec![];
        for (i, v) in views.iter().enumerate() {
            let id = if v.id.is_empty() { crypto::id() } else { v.id.clone() };
            all.push(vals![id, &v.name, &v.kind, i as i64, json(v)].to_vec());
        }
        self.db().replace("DELETE FROM title_views WHERE kind <> 'page'", "INSERT INTO title_views (id, name, kind, place, setup) VALUES (?, ?, ?, ?, ?)", &all).await
    }

    // ---- Years ----

    /// Adds a year, with the shows from other years that run into it.
    pub async fn add_year(&self, by: &User, year: i64) -> Res<Tracker> {
        let t = self.make_year(by, year).await?;
        // The year is there either way, and a show that couldn't be added to it still can be by hand.
        let _ = self.fill_year(by, &t).await.map_err(|f| f.log());
        Ok(t)
    }

    /// What a new year's tracker is called.
    pub fn name_for(have: &[Tracker], year: i64) -> String {
        have.first().map_or(format!("{year} TV Shows & Movies"), |t| crate::year::renamed(&t.name, t, year))
    }

    pub async fn make_year(&self, by: &User, year: i64) -> Res<Tracker> {
        if !(2000..=2100).contains(&year) {
            return Err(Fail::bad("Please enter a year from 2000 to 2100."));
        }
        let have = self.trackers().await?;
        if have.iter().any(|t| t.year == year) {
            return Err(Fail::bad(format!("There's already a {year} tracker.")));
        }
        let id = crypto::id();
        let name = Self::name_for(&have, year);
        self.db()
            .run("INSERT INTO trackers (id, name, data_source, year, main) VALUES (?, ?, ?, ?, ?)", vals![&id, &name, format!("own:{id}"), year, i64::from(have.is_empty())])
            .await?;
        self.learn_options(&Values::from([("Year".to_string(), Content::One(year.to_string()))])).await?;
        self.record(&by.name, &format!("Added {name}")).await;
        self.tracker(Some(&id)).await
    }

    /// A platform's logo as an address any page can use, or nothing when the app holds none.
    pub fn slot_of(category: &str, platform: &str) -> String {
        logos::slot(if category.contains("Movie") { Kind::Movie } else { Kind::Tv }, platform)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(v: &str) -> Content {
        Content::One(v.into())
    }
    pub fn sample(title: &str, category: &str, quarter: &str, start: &str) -> Title {
        let mut t = Title::new("s");
        for (k, v) in [("Title", title), ("Category", category), ("Quarter", quarter)] {
            t.set(k, &one(v));
        }
        if !start.is_empty() {
            t.set("Air Dates", &Content::Range { start: start.into(), end: None });
        }
        t
    }

    #[test]
    fn a_new_installation_keeps_its_titles_here_after_a_restart() {
        assert!(starts_here(false, &[]));
        assert!(starts_here(false, &["own:1"]));
        assert!(starts_here(true, &["own:1", "0f5c"]));
        assert!(!starts_here(true, &[]));
        assert!(!starts_here(false, &["0f5c"]));
    }

    #[test]
    fn saved_values_come_back_the_same() {
        let mut t = sample("A", "Movie", "Q1", "2027-01-20");
        t.set("Genre", &Content::Many(vec!["Drama".into()]));
        let bold = Kept::Rich(vec![Run { text: "x".into(), bold: true, italic: false, link: None }]);
        t.data.insert("Logline".into(), bold.clone());
        let back: BTreeMap<String, Kept> = serde_json::from_str(&json(&t.data)).unwrap();
        assert_eq!(back, t.data);
        assert_eq!(back["Logline"], bold);
        t.set("Genre", &Content::Many(vec![]));
        assert!(!t.data.contains_key("Genre"), "an empty value clears its field");
    }

    #[test]
    fn dates_move_a_title_out_of_tbd() {
        let mut t = sample("Ahsoka", "Television", "TBD", "2027-01-20");
        assert_eq!(t.follow_dates(2027, &[]), ["Quarter", "Year", "Week Day"]);
        assert_eq!((t.one("Quarter"), t.one("Year"), t.one("Week Day")), ("Q1".into(), "2027".into(), "Wed".into()));
        t.set("Quarter", &one("TBD"));
        t.set("Week Day", &one("Binge"));
        t.by_hand = vec!["Quarter".into()];
        assert!(t.follow_dates(2027, &[]).is_empty(), "what a person chose stays");
    }

    #[test]
    fn views_filter_sort_and_group() {
        let columns = first_columns();
        let list = [
            sample("Late", "Television", "Q1", "2027-03-01"),
            sample("Film", "DTS Movie", "Q1", "2027-01-01"),
            sample("Early", "Television", "Q1", "2027-01-20"),
            sample("Someday", "Television", "TBD", ""),
        ];
        let entries: Vec<Entry> = list.iter().map(|t| t.entry(&columns, "")).collect();
        let options: HashMap<String, Vec<String>> = columns.iter().map(|c| (c.name.clone(), c.options.iter().map(|o| o.name.clone()).collect())).collect();
        let names = |v: &View| arranged(v, &options, &entries).into_iter().map(|g| (g.name, g.entries.iter().map(|e| e.row.title.clone()).collect::<Vec<_>>())).collect::<Vec<_>>();
        let views = first_views();
        assert_eq!(names(&views[0]), [("Q1".to_string(), vec!["Early".to_string(), "Late".into()]), ("TBD".into(), vec!["Someday".into()])]);
        assert_eq!(names(&views[1])[0].1, ["Film"]);
        let mut all = views[2].clone();
        all.sorts[0].descending = true;
        assert_eq!(names(&all)[0].1, ["Late", "Early", "Film", "Someday"], "undated titles stay last either way");
    }

    #[test]
    fn times_carry_the_right_offset() {
        assert_eq!(at("2027-01-20", "21:00").as_deref(), Some("2027-01-20T21:00:00-05:00"));
        assert_eq!(at("2027-07-20", "21:00").as_deref(), Some("2027-07-20T21:00:00-04:00"));
        assert_eq!(at("2027-07-20", "late"), None);
        assert_eq!(clock("21:05"), "9:05 PM");
    }
}
