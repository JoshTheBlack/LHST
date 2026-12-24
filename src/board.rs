//! Browsing: a tracker's views and each title's page.
//!
//! Titles come from the app's own storage, or from Notion until they are moved here. Notion
//! describes its own views and runs them, so nothing here repeats what those are set up to do.

use crate::{
    App, Outside,
    auth::{Submitted, User, Visitor},
    edit,
    error::{Fail, Res},
    layout::Piece,
    model::{Cell, Entry, Icon, Run, Tag},
    notion::{entry, runs},
    pages::{Ways, csrf, page_with},
    tmdb::{list, s},
    tracker::{Tracker, Values, mismatches, origin, web_link, youtube_key},
    vals,
};
use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
};
use jiff::civil::Date;
use maud::{Html as Markup, html};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::JoinSet;
use utoipa::ToSchema;

/// Younger than this is shown as it is. Older is still shown at once, and replaced behind the scenes.
const FRESH: Duration = Duration::from_secs(60);
/// Notion's links to uploaded pictures work for an hour, so rows must not be shown for nearly that long.
const USABLE: Duration = Duration::from_secs(25 * 60);
/// How old rows may get before a visitor's look has them read again. Visitors could be anyone, and Notion only allows so many requests.
const VISITOR_FRESH: Duration = Duration::from_secs(5 * 60);
/// Views change rarely and take one request each to read.
const LAYOUT_FRESH: Duration = Duration::from_secs(10 * 60);
/// Requests spent on one page's contents. Nearly every page needs one.
const PAGE_BUDGET: usize = 20;

// ---- Reading from Notion ----

/// The rows of one tracker, and the order each view puts them in.
pub struct Sheet {
    at: Instant,
    entries: Arc<Vec<Entry>>,
    orders: HashMap<String, Arc<Vec<String>>>,
    refreshing: bool,
}

impl Sheet {
    fn new(entries: Vec<Entry>) -> Self {
        Self { at: Instant::now(), entries: Arc::new(entries), orders: HashMap::new(), refreshing: false }
    }
}

/// What is written on each page, and when it was read.
pub type Pages = HashMap<String, (Instant, Vec<Block>)>;

pub struct Layout {
    at: Instant,
    /// Each field's options, in the order Notion lists them.
    options: HashMap<String, Vec<String>>,
    pub views: Vec<View>,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct View {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// `gallery`, `table` or `timeline`. Notion has a few more.
    #[serde(rename = "type", default)]
    pub kind: String,
    /// The field rows are grouped by.
    #[serde(default)]
    pub group_by: Option<String>,
    #[serde(default)]
    pub groups_reversed: bool,
    pub fields: Vec<Shown>,
    /// Which titles belong here. Every filter has to match. Always empty while titles are in Notion, which does its own filtering.
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default)]
    pub sorts: Vec<Sort>,
    /// The field that places rows on a timeline.
    #[serde(default)]
    pub date: Option<String>,
    /// Whether a gallery or timeline shows artwork.
    #[serde(default = "yes")]
    pub cover: bool,
    /// Whether pointing at a title opens its details. Left out, tables and timelines do and galleries don't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Shown {
    pub name: String,
    #[serde(default)]
    pub label: String,
    /// In pixels, for tables.
    #[serde(default = "normal_width")]
    pub width: u64,
    /// Whether a table shows long text in full.
    #[serde(default)]
    pub wrap: bool,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Filter {
    pub field: String,
    /// The values to look for. An empty text stands for a field with nothing in it.
    pub is: Vec<String>,
    /// Set to keep titles that have none of them.
    #[serde(default)]
    pub not: bool,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Sort {
    pub field: String,
    #[serde(default)]
    pub descending: bool,
}

pub fn yes() -> bool {
    true
}
pub fn normal_width() -> u64 {
    200
}

impl View {
    /// A view in date order, showing these fields.
    pub fn new(name: &str, kind: &str, fields: &[&str]) -> Self {
        let width = |n: &str| match n {
            "Title" => 280,
            "Air Dates" => 203,
            "Year" | "Quarter" | "Category" | "Season" | "Total Episodes" | "Week Day" | "Initial Episode Release" => 110,
            _ => normal_width(),
        };
        Self {
            id: crate::crypto::id(),
            name: name.into(),
            kind: kind.into(),
            group_by: None,
            groups_reversed: false,
            fields: fields.iter().map(|f| Shown { name: f.to_string(), label: f.to_string(), width: width(f), wrap: false }).collect(),
            filters: vec![],
            sorts: vec![Sort { field: "Air Dates".into(), descending: false }],
            date: Some("Air Dates".into()),
            cover: true,
            details: None,
        }
    }
    pub fn opens_details(&self) -> bool {
        self.details.unwrap_or(self.kind != "gallery" && self.kind != "board")
    }
    pub fn only(mut self, field: &str, is: &[&str]) -> Self {
        self.filters.push(Filter { field: field.into(), is: is.iter().map(|v| v.to_string()).collect(), not: false });
        self
    }
    pub fn by(mut self, field: Option<String>) -> Self {
        self.group_by = field;
        self
    }
}

/// Notion percent-encodes field IDs in one place and not in another.
pub fn decoded(id: &str) -> String {
    let (b, mut out, mut i) = (id.as_bytes(), vec![], 0);
    while i < b.len() {
        let code = (b[i] == b'%').then(|| id.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn view(v: &Value, names: &HashMap<String, String>) -> Option<View> {
    let (id, kind, c) = (s(&v["id"])?, s(&v["type"])?, &v["configuration"]);
    let named = |id: &Value| id.as_str().and_then(|i| names.get(&decoded(i))).cloned();
    let wrap_all = c["wrap_cells"] == true;
    let fields = list(&c["properties"])
        .iter()
        .filter(|p| p["visible"] == true)
        .filter_map(|p| Some((named(&p["property_id"])?, p)))
        .map(|(name, p)| Shown { label: name.clone(), name, width: p["width"].as_u64().unwrap_or(200).clamp(60, 600), wrap: p["wrap"].as_bool().unwrap_or(wrap_all) })
        .collect();
    let mut name = s(&v["name"]).unwrap_or_default();
    if name.trim().is_empty() {
        name = kind.get(..1).unwrap_or_default().to_uppercase() + kind.get(1..).unwrap_or_default();
    }
    Some(View {
        id,
        name,
        fields,
        group_by: named(&c["group_by"]["property_id"]),
        groups_reversed: c["group_by"]["sort"]["type"] == "descending",
        date: named(&c["date_property_id"]),
        cover: !c["cover"].is_null(),
        details: None,
        filters: vec![],
        sorts: vec![],
        kind,
    })
}

/// How many pages are built for visitors at the same time.
pub const VISITORS: u32 = 8;

#[derive(Serialize, ToSchema)]
pub struct Group {
    /// Empty when the view isn't grouped, or for rows without a value.
    pub name: String,
    pub entries: Vec<Entry>,
}

/// Rows in the view's order, split the way Notion groups them.
pub fn grouped(v: &View, options: &HashMap<String, Vec<String>>, entries: &[Entry], order: &[String]) -> Vec<Group> {
    let by_id: HashMap<&str, &Entry> = entries.iter().map(|e| (e.row.page_id.as_str(), e)).collect();
    let mut out: Vec<Group> = vec![];
    for e in order.iter().filter_map(|i| by_id.get(i.as_str())) {
        let names = match v.group_by.as_ref().and_then(|f| e.cell(f)) {
            // A row with several tags belongs to each of their groups.
            Some(Cell::Tags(t)) => t.iter().map(|t| t.name.clone()).collect(),
            Some(c) => vec![words(c)],
            None => vec![String::new()],
        };
        for name in names {
            match out.iter_mut().find(|g| g.name == name) {
                Some(g) => g.entries.push((*e).clone()),
                None => out.push(Group { name, entries: vec![(*e).clone()] }),
            }
        }
    }
    if let Some(all) = v.group_by.as_ref().and_then(|f| options.get(f)) {
        out.sort_by_key(|g| {
            let place = all.iter().position(|o| *o == g.name).unwrap_or(all.len());
            (g.name.is_empty(), if v.groups_reversed { all.len() - place } else { place })
        });
    }
    out
}

impl App {
    /// Every row of a tracker, from memory if it was read within the last minute.
    pub async fn entries(&self, source: &str) -> Res<Arc<Vec<Entry>>> {
        self.entries_within(source, FRESH).await
    }

    async fn entries_within(&self, source: &str, fresh: Duration) -> Res<Arc<Vec<Entry>>> {
        if self.own() {
            return Ok(Arc::new(self.own_entries(source).await?));
        }
        if let Some(have) = self.rows.lock().await.get(source).filter(|h| h.at.elapsed() < fresh) {
            return Ok(have.entries.clone());
        }
        let sheet = Sheet::new(self.query_rows(source).await?);
        let entries = sheet.entries.clone();
        self.rows.lock().await.insert(source.into(), sheet);
        Ok(entries)
    }

    /// Runs a view in Notion and returns the page IDs in its order.
    async fn view_order(&self, view: &str) -> Res<Vec<String>> {
        let first = self.notion_post(&format!("views/{view}/queries"), &json!({"page_size": 100})).await?;
        let query = s(&first["id"]).unwrap_or_default();
        let (mut out, mut page) = (vec![], first);
        loop {
            out.extend(list(&page["results"]).iter().filter_map(|r| s(&r["id"])));
            let Some(next) = s(&page["next_cursor"]) else { return Ok(out) };
            page = self.notion_get(&format!("views/{view}/queries/{query}?page_size=100&start_cursor={next}")).await?;
        }
    }

    async fn load(&self, source: &str, view: &str) -> Res<(Arc<Vec<Entry>>, Arc<Vec<String>>)> {
        let (rows, order) = tokio::join!(self.query_rows(source), self.view_order(view));
        let (mut sheet, order) = (Sheet::new(rows?), Arc::new(order?));
        sheet.orders.insert(view.into(), order.clone());
        let entries = sheet.entries.clone();
        self.rows.lock().await.insert(source.into(), sheet);
        Ok((entries, order))
    }

    /// Reads a view again without making anyone wait for it.
    fn renew(self: &Arc<Self>, source: &str, view: &str) {
        let (app, source, view) = (self.clone(), source.to_string(), view.to_string());
        tokio::spawn(async move {
            if let Err(f) = app.load(&source, &view).await {
                f.log();
                if let Some(h) = app.rows.lock().await.get_mut(&source) {
                    h.refreshing = false;
                }
            }
        });
    }

    /// A view's rows and order, and how old they are.
    async fn sheet(self: &Arc<Self>, source: &str, view: &str, fresh: Duration) -> Res<(Arc<Vec<Entry>>, Arc<Vec<String>>, Duration)> {
        let have = self.rows.lock().await.get_mut(source).map(|h| {
            let (age, order) = (h.at.elapsed(), h.orders.get(view).cloned());
            if order.is_some() && age >= fresh && age < USABLE && !h.refreshing {
                h.refreshing = true;
                self.renew(source, view);
            }
            (h.entries.clone(), order, age)
        });
        match have {
            Some((entries, Some(order), age)) if age < USABLE => Ok((entries, order, age)),
            Some((entries, None, age)) if age < fresh => {
                let order = Arc::new(self.view_order(view).await?);
                // The rows may have been read again meanwhile, and an order only fits the rows it was made with.
                if let Some(h) = self.rows.lock().await.get_mut(source).filter(|h| Arc::ptr_eq(&h.entries, &entries)) {
                    h.orders.insert(view.into(), order.clone());
                }
                Ok((entries, order, age))
            }
            _ => self.load(source, view).await.map(|(e, o)| (e, o, Duration::ZERO)),
        }
    }

    pub async fn layout(self: &Arc<Self>, source: &str) -> Res<Arc<Layout>> {
        if self.own() {
            let columns = self.columns().await?;
            let mut views = self.own_views().await?;
            for f in views.iter_mut().flat_map(|v| &mut v.fields) {
                f.label = columns.iter().find(|c| c.name == f.name).map_or(f.name.clone(), |c| c.label.clone());
            }
            let options = columns.into_iter().map(|c| (c.name, c.options.into_iter().map(|o| o.name).collect())).collect();
            return Ok(Arc::new(Layout { at: Instant::now(), options, views }));
        }
        if let Some(l) = self.layouts.lock().await.get(source).filter(|l| l.at.elapsed() < LAYOUT_FRESH) {
            return Ok(l.clone());
        }
        let d = self.notion_get(&format!("data_sources/{source}")).await?;
        let database = s(&d["parent"]["database_id"]).ok_or_else(|| Fail::service("Notion sent an answer the app could not read."))?;
        let (mut names, mut options) = (HashMap::new(), HashMap::new());
        for (name, p) in d["properties"].as_object().into_iter().flatten() {
            names.insert(decoded(p["id"].as_str().unwrap_or_default()), name.clone());
            let kind = p["type"].as_str().unwrap_or_default();
            options.insert(name.clone(), list(&p[kind]["options"]).iter().filter_map(|o| s(&o["name"])).collect());
        }
        let found = self.notion_get(&format!("views?database_id={database}&page_size=100")).await?;
        let ids: Vec<String> = list(&found["results"]).iter().filter_map(|v| s(&v["id"])).collect();
        let mut views = vec![];
        // A few at a time, to stay within Notion's request limit.
        for some in ids.chunks(4) {
            let mut batch = JoinSet::new();
            for id in some {
                let (app, path) = (self.clone(), format!("views/{id}"));
                batch.spawn(async move { app.notion_get(&path).await });
            }
            while let Some(done) = batch.join_next().await {
                views.push(done.map_err(|e| Fail::new(500, "Reading the views was interrupted. Please try again.").detail(e))??);
            }
        }
        // Answers arrive in any order, and the tabs must match Notion's.
        views.sort_by_key(|v| ids.iter().position(|i| v["id"] == **i));
        let same = |v: &&Value| v["data_source_id"].as_str().is_some_and(|d| d == source);
        let views = views.iter().filter(same).filter_map(|v| view(v, &names)).collect();
        let l = Arc::new(Layout { at: Instant::now(), options, views });
        self.layouts.lock().await.insert(source.into(), l.clone());
        Ok(l)
    }

    /// One view with its rows, and how old they are. Without a view ID, the first one.
    pub async fn board(self: &Arc<Self>, source: &str, wanted: Option<&str>, visitor: bool) -> Res<(View, Vec<Group>, Duration)> {
        let l = self.layout(source).await?;
        let v = match wanted {
            Some(w) => l.views.iter().find(|v| v.id == w),
            None => l.views.first(),
        };
        let v = v.ok_or_else(|| Fail::new(404, "There is no such view."))?;
        if self.own() {
            return Ok((v.clone(), crate::store::arranged(v, &l.options, &self.own_entries(source).await?), Duration::ZERO));
        }
        let (entries, order, age) = self.sheet(source, &v.id, if visitor { VISITOR_FRESH } else { FRESH }).await?;
        Ok((v.clone(), grouped(v, &l.options, &entries, &order), age))
    }

    /// One title as it is now, and the tracker it's on.
    pub async fn title_page(&self, page_id: &str) -> Res<(Entry, Tracker)> {
        let missing = || Fail::new(404, "That title isn't on a connected tracker. It may have been removed.");
        // The ID becomes part of a Notion address, so nothing but an ID may pass.
        if !(32..=36).contains(&page_id.len()) || !page_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(missing());
        }
        if self.own() {
            let e = self.own_title(page_id).await?;
            let on = self.trackers().await?.into_iter().find(|t| t.source == e.source).ok_or_else(missing)?;
            return Ok((e.entry(&self.columns().await?, &self.title_link(&e.id)), on));
        }
        let p = self.notion_get(&format!("pages/{page_id}")).await?;
        // The Notion connection may see other pages too, and those are not for showing or removing here.
        let on = self.trackers().await?.into_iter().find(|t| p["parent"]["data_source_id"] == t.source.as_str()).filter(|_| p["in_trash"] != true);
        Ok((entry(&p), on.ok_or_else(missing)?))
    }

    /// Waits for a turn to build a page for someone who isn't signed in. A few at a time, so that no number of visitors
    /// can fill the app's memory. While titles are in Notion it is one at a time, and mostly answered from memory, so
    /// that they can't use up the requests that editors need either.
    async fn visitors_turn(&self) -> Res<tokio::sync::SemaphorePermit<'_>> {
        let turn = self.visiting.acquire_many(if self.own() { 1 } else { VISITORS });
        match tokio::time::timeout(Duration::from_secs(15), turn).await {
            Ok(Ok(turn)) => Ok(turn),
            _ => Err(Fail::busy(15, "The tracker is busy. Please try again in a moment.")),
        }
    }

    /// One title for a visitor while titles are in Notion, from the rows already in memory. An address that
    /// isn't on a tracker costs nothing.
    async fn title_for_visitor(&self, page_id: &str) -> Res<(Entry, Tracker)> {
        for t in self.trackers().await? {
            let rows = self.entries_within(&t.source, VISITOR_FRESH).await?;
            if let Some(e) = rows.iter().find(|e| e.row.page_id == page_id) {
                return Ok((e.clone(), t));
            }
        }
        Err(Fail::new(404, "That title isn't on a connected tracker. It may have been removed."))
    }

    async fn blocks_for_visitor(&self, page_id: &str) -> Res<Vec<Block>> {
        let mut pages = self.pages.lock().await;
        pages.retain(|_, (at, _)| at.elapsed() < LAYOUT_FRESH);
        if let Some((_, b)) = pages.get(page_id) {
            return Ok(b.clone());
        }
        let b = self.blocks(page_id, 0, &mut PAGE_BUDGET.clone()).await?;
        // Enough for a year's worth of titles in a small server's memory.
        if pages.len() < 300 {
            pages.insert(page_id.into(), (Instant::now(), b.clone()));
        }
        Ok(b)
    }

    /// Moves any title to the trash, where it can be restored.
    pub async fn remove_title(&self, user: &User, page_id: &str) -> Res<Tracker> {
        let (e, t) = self.title_page(page_id).await?;
        match self.own() {
            true => self.throw_away(&e.row.page_id, true).await?,
            false => self.notion_patch(&format!("pages/{}", e.row.page_id), &json!({"in_trash": true})).await.map(|_| ())?,
        }
        self.db().run("DELETE FROM entries WHERE page_id = ?", vals![&e.row.page_id]).await?;
        self.rows.lock().await.remove(&t.source);
        // The ID is what finds the page again if it has to be restored.
        self.record(&user.name, &format!("Removed “{}” from {} ({})", e.row.title, t.name, e.row.page_id)).await;
        Ok(t)
    }

    /// What is written on a page, below its fields.
    pub async fn blocks(&self, id: &str, depth: usize, budget: &mut usize) -> Res<Vec<Block>> {
        let mut out = vec![];
        let mut next = String::new();
        loop {
            // Long or deeply nested pages stop here rather than hold everyone else's requests up.
            let Some(left) = budget.checked_sub(1) else {
                out.push(Block::Unknown);
                return Ok(out);
            };
            *budget = left;
            let r = self.notion_get(&format!("blocks/{id}/children?page_size=100{next}")).await?;
            for b in list(&r["results"]) {
                let inner = match (b["has_children"] == true && depth < 4, s(&b["id"])) {
                    (true, Some(id)) => Box::pin(self.blocks(&id, depth + 1, budget)).await?,
                    _ => vec![],
                };
                out.extend(block(b, inner));
            }
            match s(&r["next_cursor"]) {
                Some(c) => next = format!("&start_cursor={c}"),
                None => return Ok(out),
            }
        }
    }

    /// Block ID and address of every video on a page.
    pub async fn page_videos(&self, page_id: &str) -> Res<Vec<(String, String)>> {
        if self.own() {
            // The app's own videos have no ID besides their address.
            return Ok(self.own_title(page_id).await?.videos.into_iter().map(|u| (u.clone(), u)).collect());
        }
        self.notion_videos(page_id).await
    }

    pub async fn notion_videos(&self, page_id: &str) -> Res<Vec<(String, String)>> {
        Ok(videos(&self.blocks(page_id, 0, &mut PAGE_BUDGET.clone()).await?))
    }

    /// Names of the logos this app holds, so rows without an icon can borrow one.
    async fn logo_names(&self) -> Res<HashSet<String>> {
        Ok(self.db().rows("SELECT platform FROM logos", &[]).await?.iter().map(|r| crate::db::text(r, "platform")).collect())
    }
}

// ---- What's on a page ----

#[derive(Clone, Serialize, Deserialize)]
pub enum Block {
    Text { tag: Cow<'static, str>, runs: Vec<Run>, inner: Vec<Block> },
    Video { id: String, url: String },
    Image(String),
    Link(String),
    Columns(Vec<Block>),
    Plain(Vec<Block>),
    Rule,
    Unknown,
}

/// The address in any block that points at something, whether uploaded to Notion or elsewhere.
fn address(b: &Value) -> Option<String> {
    s(&b["external"]["url"]).or_else(|| s(&b["file"]["url"])).or_else(|| s(&b["url"])).filter(|u| web_link(u, true).is_ok())
}

fn block(b: &Value, inner: Vec<Block>) -> Option<Block> {
    let kind = b["type"].as_str()?;
    let v = &b[kind];
    let video = |url| Block::Video { id: s(&b["id"]).unwrap_or_default(), url };
    let tag = match kind {
        "paragraph" | "callout" | "toggle" => "p",
        "heading_1" | "heading_2" | "heading_3" | "heading_4" => "h3",
        "bulleted_list_item" | "to_do" => "li",
        "numbered_list_item" => "ol",
        "quote" => "blockquote",
        "divider" => return Some(Block::Rule),
        "column_list" => return Some(Block::Columns(inner)),
        "column" | "synced_block" => return Some(Block::Plain(inner)),
        "image" => return Some(address(v).map_or(Block::Unknown, Block::Image)),
        "video" => return Some(address(v).map_or(Block::Unknown, video)),
        "embed" if address(v).is_some_and(|u| player(&u).is_some()) => return address(v).map(video),
        "embed" | "bookmark" | "link_preview" | "file" | "pdf" | "audio" => return Some(address(v).map_or(Block::Unknown, Block::Link)),
        _ => return Some(Block::Unknown),
    };
    let runs = runs(&v["rich_text"]);
    // Notion pages often end in an empty paragraph.
    if runs.is_empty() && inner.is_empty() { None } else { Some(Block::Text { tag: tag.into(), runs, inner }) }
}

/// Splits what was written on a page into the videos that can be played, and everything else.
/// The number is how many things can't be kept.
pub fn sorted_out(blocks: Vec<Block>) -> (Vec<String>, Vec<Block>, usize) {
    let (mut found, mut rest, mut lost) = (vec![], vec![], 0);
    for b in blocks {
        let mut inside = |inner: Vec<Block>| {
            let (v, r, n) = sorted_out(inner);
            found.extend(v);
            lost += n;
            r
        };
        match b {
            // An uploaded video only has an address that stops working within the hour.
            Block::Video { url, .. } if player(&url).is_some() => found.push(url),
            Block::Video { .. } | Block::Unknown => lost += 1,
            Block::Text { tag, runs, inner } => {
                let inner = inside(inner);
                rest.push(Block::Text { tag, runs, inner });
            }
            Block::Columns(inner) => rest.push(Block::Columns(inside(inner))),
            Block::Plain(inner) => rest.push(Block::Plain(inside(inner))),
            other => rest.push(other),
        }
    }
    rest.retain(|b| !matches!(b, Block::Columns(i) | Block::Plain(i) if i.is_empty()));
    (found, rest, lost)
}

pub fn pictures_in(blocks: &mut [Block]) -> Vec<&mut String> {
    let mut out = vec![];
    for b in blocks {
        match b {
            Block::Image(u) => out.push(u),
            Block::Text { inner, .. } | Block::Columns(inner) | Block::Plain(inner) => out.extend(pictures_in(inner)),
            _ => {}
        }
    }
    out
}

/// Block ID and address of every video.
fn videos(blocks: &[Block]) -> Vec<(String, String)> {
    let mut out = vec![];
    for b in blocks {
        match b {
            Block::Video { id, url } => out.push((id.clone(), url.clone())),
            Block::Text { inner, .. } | Block::Columns(inner) | Block::Plain(inner) => out.extend(videos(inner)),
            _ => {}
        }
    }
    out
}

/// The address of a player, for the sites whose players may be shown here.
pub fn player(link: &str) -> Option<String> {
    if let Some(k) = youtube_key(link) {
        return Some(format!("https://www.youtube-nocookie.com/embed/{k}"));
    }
    let u = url::Url::parse(link).ok()?;
    let id = u.path_segments()?.find(|p| p.len() > 5 && p.bytes().all(|b| b.is_ascii_digit()))?;
    matches!(u.host_str()?, "vimeo.com" | "www.vimeo.com" | "player.vimeo.com").then(|| format!("https://player.vimeo.com/video/{id}"))
}

// ---- Drawing it ----

/// Collects where a page's pictures come from, because the browser is told to refuse all others.
#[derive(Default)]
pub struct Hosts(BTreeSet<String>);

impl Hosts {
    /// The picture's address if it can be shown, noting its host.
    fn allow(&mut self, link: &str) -> Option<String> {
        if crate::pictures::id_in(link).is_some() {
            return Some(link.into());
        }
        self.0.insert(origin(link)?);
        // TMDB offers smaller copies, which are plenty here.
        Some(link.replace("https://image.tmdb.org/t/p/original/", "https://image.tmdb.org/t/p/w780/"))
    }

    pub fn attach(self, page: Html<String>, players: bool) -> Response {
        let mut r = page.into_response();
        r.extensions_mut().insert(Outside { images: self.0.into_iter().collect::<Vec<_>>().join(" "), players });
        r
    }
}

/// Lets a page hold any title's artwork, for the editors whose previews arrive after the page does.
pub async fn with_all_artwork(app: &App, page: Html<String>) -> Res<Response> {
    let mut hosts = Hosts::default();
    app.all_titles().await?.iter().for_each(|t| {
        hosts.allow(&t.cover);
        hosts.allow(&t.icon);
    });
    Ok(hosts.attach(page, false))
}

/// US Eastern time, which the Lorehounds plan by. Its rule is written out because the app's image has no time zone files.
pub fn eastern() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").expect("a valid rule")
}

/// Today's date in US Eastern time.
pub fn today() -> Date {
    eastern().to_datetime(jiff::Timestamp::now()).date()
}

fn day(v: &str) -> Option<Date> {
    v.get(..10)?.parse().ok()
}

fn long(v: &str) -> String {
    let date = day(v).map_or(v.into(), |d| d.strftime("%b %-d, %Y").to_string());
    match v.get(11..16) {
        Some(time) => format!("{date}, {} ET", crate::store::clock(time)),
        None => date,
    }
}

/// A date the browser rewrites the way its owner is used to. One with a time also moves to their time zone;
/// one without never does, or a premiere would seem to be a day early in half the world.
pub fn dated(v: &str) -> Markup {
    html! { time datetime=(v) data-local[day(v).is_some()] { (long(v)) } }
}

/// A field as plain text.
pub fn words(c: &Cell) -> String {
    match c {
        Cell::Text(r) => r.iter().map(|r| r.text.as_str()).collect(),
        Cell::Tags(t) => t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", "),
        Cell::Dates { start, end: Some(e) } => format!("{} → {}", long(start), long(e)),
        Cell::Dates { start, end: None } => long(start),
        Cell::Link(v) | Cell::Plain(v) => v.clone(),
    }
}

fn pill(t: &Tag) -> Markup {
    // Notion's colors are a short fixed list, but the name goes into a class, so only letters may pass.
    let color: String = t.color.chars().filter(char::is_ascii_lowercase).collect();
    html! { span .pill.{ "c-" (color) } { (t.name) } }
}

fn rich(runs: &[Run], links: bool) -> Markup {
    html! {
        @for r in runs {
            @let text = html! { @if r.bold { strong { (r.text) } } @else if r.italic { em { (r.text) } } @else { (r.text) } };
            @if let Some(l) = r.link.as_deref().filter(|l| links && web_link(l, false).is_ok()) { a href=(l) target="_blank" rel="noopener noreferrer" { (text) } }
            @else { (text) }
        }
    }
}

/// `links` is off inside cards, which are links themselves.
fn cell(c: &Cell, links: bool) -> Markup {
    html! {
        @match c {
            Cell::Text(r) => { (rich(r, links)) }
            Cell::Dates { start, end } => { (dated(start)) @if let Some(e) = end { " → " (dated(e)) } }
            Cell::Tags(t) => { @for t in t { (pill(t)) " " } }
            Cell::Link(u) if links && web_link(u, false).is_ok() => {
                a href=(u) target="_blank" rel="noopener noreferrer" { (u.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").trim_end_matches('/')) }
            }
            other => { (words(other)) }
        }
    }
}

/// The address of a row's icon: its own, or this app's logo for the platform when it has none.
fn icon_link(e: &Entry, have: &HashSet<String>, hosts: &mut Hosts) -> Option<String> {
    match &e.icon {
        Some(Icon::Image(u)) => hosts.allow(u),
        Some(Icon::Emoji(_)) => None,
        None => {
            let slot = App::slot_of(&e.row.category, &e.row.platform);
            have.contains(&slot).then(|| crate::pages::logo_link(&slot))
        }
    }
}

fn icon(e: &Entry, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
    let link = icon_link(e, have, hosts);
    html! {
        @if let Some(l) = link { img .icon src=(l) alt="" width="22" height="22" loading="lazy" referrerpolicy="no-referrer"; }
        @else if let Some(Icon::Emoji(x)) = &e.icon { span .icon aria-hidden="true" { (x) } }
    }
}

/// What stands in for missing artwork: TMDB's poster over a blurred copy of itself, or else the platform's
/// logo. It is only ever drawn, so the title still counts as having none.
fn stand_in(e: &Entry, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
    let poster = e.poster.as_deref().and_then(|p| hosts.allow(p));
    let logo = if poster.is_none() { icon_link(e, have, hosts) } else { None };
    html! {
        span .cover.stand {
            @if let Some(p) = poster {
                img .back src=(p) alt="" loading="lazy" referrerpolicy="no-referrer";
                img .front src=(p) alt="" loading="lazy" referrerpolicy="no-referrer";
            } @else if let Some(l) = logo {
                img .logo src=(l) alt="" loading="lazy" referrerpolicy="no-referrer";
                img .mark src="/assets/wordmark.png" alt="" loading="lazy";
            } @else { img .mark.alone src="/assets/wordmark.png" alt="" loading="lazy"; }
        }
    }
}

fn title_link(e: &Entry, v: &View) -> String {
    format!("/title/{}?v={}", e.row.page_id, v.id)
}

/// Where the script finds what to show when someone points at a title.
fn details_link(e: &Entry, v: &View) -> Option<String> {
    v.opens_details().then(|| format!("/title/{}/details", e.row.page_id))
}

/// What the filter on Browse looks through: the title, its season and its tags, such as the platform.
/// Longer text is left out, because a title would then stay for a reason nobody can see.
fn findable(e: &Entry) -> String {
    let tags = e.cells.iter().filter(|(_, c)| matches!(c, Cell::Tags(_))).map(|(_, c)| words(c));
    std::iter::once(e.row.title.clone()).chain(tags).collect::<Vec<_>>().join(" ")
}

/// When a title starts, for finding what airs next: its date, and the moment if a time is known.
fn starts(e: &Entry) -> Option<(Date, Option<jiff::Timestamp>)> {
    let date = day(&e.row.start)?;
    let time = match e.cell("Air Dates") {
        Some(Cell::Dates { start, .. }) if start.len() > 10 => start.parse().ok(),
        _ => None,
    };
    Some((date, time))
}

/// The next title to start among these. Titles still filed under TBD don't count, because their date isn't settled.
fn next_up<'a>(entries: impl Iterator<Item = &'a Entry>, now: jiff::Timestamp) -> Option<&'a Entry> {
    let today = eastern().to_datetime(now).date();
    entries
        .filter(|e| !matches!(e.cell("Quarter"), Some(Cell::Tags(t)) if t.iter().any(|t| t.name == "TBD")))
        .filter_map(|e| Some((starts(e)?, e)))
        // Without a time, a title counts as coming up for the whole of its first day.
        .filter(|((date, time), _)| time.map_or(*date >= today, |t| t > now))
        .min_by_key(|((date, time), e)| (*date, *time, e.row.title.clone()))
        .map(|(_, e)| e)
}

fn gallery(v: &View, g: &Group, have: &HashSet<String>, hosts: &mut Hosts, next: &str) -> Markup {
    let now = today().to_string();
    html! {
        div .cards {
            @for e in &g.entries {
                @let cover = e.cover.as_deref().filter(|_| v.cover).and_then(|c| hosts.allow(c));
                a .card.later[e.row.start.as_str() > now.as_str()].next[e.row.page_id == next] id=[(e.row.page_id == next).then_some("next")] href=(title_link(e, v)) data-words=(findable(e)) data-details=[details_link(e, v)] {
                    @if e.row.page_id == next { span .flag { "Next up" } }
                    @if let Some(c) = cover { img .cover src=(c) alt="" width="320" height="180" loading="lazy" referrerpolicy="no-referrer"; }
                    @else if v.cover { (stand_in(e, have, hosts)) }
                    span .inside {
                        @for f in &v.fields {
                            @if f.name == "Title" { strong { (icon(e, have, hosts)) span { (e.row.title) } } }
                            @else if let Some(c) = e.cell(&f.name) { span .line { (cell(c, false)) } }
                        }
                    }
                }
            }
        }
    }
}

/// The month of a year a title starts in, or 0 for one without a date. Nothing if it started in another year.
fn month_in(e: &Entry, year: i64) -> Option<i8> {
    match day(&e.row.start) {
        Some(d) => (d.year() as i64 == year).then(|| d.month()),
        None => Some(0),
    }
}

/// Whether a table runs from one month to the next, so that links to the months make sense.
fn by_month(v: &View) -> bool {
    v.kind == "table" && v.group_by.is_none() && v.sorts.iter().find(|s| !crate::run::FILED.contains(&s.field.as_str())).is_some_and(|s| s.field == "Air Dates")
}

fn table(v: &View, g: &Group, have: &HashSet<String>, hosts: &mut Hosts, next: &str, months: Option<i64>) -> Markup {
    let mut met = HashSet::new();
    html! {
        table width=(v.fields.iter().map(|f| f.width).sum::<u64>()) {
            // Widths are attributes because the page's security policy refuses inline styles.
            colgroup { @for f in &v.fields { col width=(f.width); } }
            thead { tr { @for f in &v.fields { th scope="col" .first[f.name == "Title"] { (f.label) } } } }
            tbody {
                @for e in &g.entries {
                    @let month = months.and_then(|y| month_in(e, y));
                    @let first = month.filter(|m| met.insert(*m));
                    tr data-month=[month] .next[e.row.page_id == next] id=[(e.row.page_id == next).then_some("next")] data-words=(findable(e)) {
                        @for f in &v.fields {
                            @if f.name == "Title" {
                                th .first scope="row" id=[first.map(|m| format!("month-{m}"))] { a href=(title_link(e, v)) data-details=[details_link(e, v)] { (icon(e, have, hosts)) span { (e.row.title) } } }
                            } @else { td { div .wrap[f.wrap] { @if let Some(c) = e.cell(&f.name) { (cell(c, true)) } } } }
                        }
                    }
                }
            }
        }
    }
}

/// The button that fills the screen with a list or a timeline. It comes last inside it, so that it can be pinned
/// to the bottom. The script shows it where a full screen is allowed.
fn corner() -> Markup {
    html! {
        div .corner {
            button type="button" hidden title="Full screen (or double-click the background)" aria-label="Full screen" {
                svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true" { path .out d="M14 4h6v6M20 4l-7 7M10 20H4v-6M4 20l7-7" {} path .in d="M20 10h-6V4M14 10l7-7M4 14h6v6M10 14l-7 7" {} }
            }
        }
    }
}

/// Pixels per day, about the same as Notion's quarter zoom.
const DAY: i64 = 5;
const LANE: i64 = 38;
/// How far a picture on a bar pushes the words along.
const THUMB: i64 = 54;

/// The words on a bar, in the view's order, and whether each is the title. Long text is cut, or one logline would run on for months.
fn label<'a>(e: &'a Entry, v: &'a View) -> impl Iterator<Item = (bool, String)> + 'a {
    v.fields.iter().filter_map(|f| {
        let title = f.name == "Title";
        let text = if title { e.row.title.clone() } else { words(e.cell(&f.name)?) };
        let short = if text.chars().count() > 60 { text.chars().take(59).collect::<String>().trim_end().to_string() + "…" } else { text };
        Some((title, short))
    })
}

fn months(n: i32) -> jiff::Span {
    jiff::Span::new().months(n)
}

/// Drawn as SVG because each bar needs its own position, and the security policy refuses inline styles.
/// Also returns the months it covers.
fn timeline(v: &View, g: &Group, have: &HashSet<String>, hosts: &mut Hosts, next: &str) -> (Markup, Vec<Date>) {
    let span = |e: &Entry| {
        let Some(Cell::Dates { start, end }) = v.date.as_ref().and_then(|f| e.cell(f)) else { return None };
        let start = day(start)?;
        Some((start, end.as_deref().and_then(day).filter(|e| *e >= start).unwrap_or(start)))
    };
    let (mut dated, mut undated) = (vec![], vec![]);
    for e in &g.entries {
        match span(e) {
            Some(when) => dated.push((e, when)),
            None => undated.push(e),
        }
    }
    let first = dated.iter().map(|(_, (a, _))| a.first_of_month()).min().unwrap_or_else(today);
    // One mistyped year would otherwise stretch the drawing beyond what a browser can handle.
    let limit = first.saturating_add(months(48));
    undated.extend(dated.extract_if(.., |(_, (_, b))| *b > limit).map(|(e, _)| e));
    // Words run on past short bars, so there has to be room for them after the last one. Letters are about 7 pixels wide.
    let words_end = |e: &Entry, start: Date| {
        let pixels = THUMB + 34 + label(e, v).map(|(_, t)| t.chars().count() as i64 * 7 + 10).sum::<i64>();
        start.saturating_add(jiff::Span::new().days(pixels / DAY + 1))
    };
    let last = dated.iter().map(|(e, (a, b))| b.saturating_add(months(1)).max(words_end(e, *a))).max().unwrap_or(first);
    let shown: Vec<Date> = (0..60).map(|n| first.saturating_add(months(n))).take_while(|m| *m <= last).collect();
    let days = |d: Date| first.until(d).map_or(0, |s| s.get_days() as i64);
    let width = shown.iter().map(|m| m.days_in_month() as i64).sum::<i64>() * DAY;
    let height = dated.len() as i64 * LANE + 8;
    let now = days(today()) * DAY;
    // Where the timeline opens: a few rows above the first title that hasn't finished.
    let open = dated.iter().position(|(_, (_, b))| *b >= today()).unwrap_or(dated.len().saturating_sub(1)) as i64;
    let picture = html! {
        @if !dated.is_empty() {
            div .timeline tabindex="0" role="region" aria-label="Timeline" {
                // Browsers only open at an HTML element, and without inline styles its place has to be built up from spacers.
                @if (0..=width).contains(&now) {
                    div .spacers aria-hidden="true" {
                        @for _ in 0..(open - 3).max(0) { i {} }
                        div { @for m in shown.iter().take_while(|m| m.saturating_add(months(1)) <= today()) { span .{ "m" (m.days_in_month()) } {} } b #now {} }
                    }
                }
                div .months { @for m in &shown { span .{ "m" (m.days_in_month()) } data-from=(m) { span { (m.strftime("%B %Y")) } } } }
                svg width=(width) height=(height) {
                    @for m in &shown { line .grid x1=(days(*m) * DAY) x2=(days(*m) * DAY) y1="0" y2=(height) {} }
                    @if (0..=width).contains(&now) {
                        line .now x1=(now) x2=(now) y1="0" y2=(height) {}
                    }
                    @for (i, (e, (a, b))) in dated.iter().enumerate() {
                        @let (x, y) = (days(*a) * DAY, i as i64 * LANE + 4);
                        @let picture = icon_link(e, have, hosts);
                        // The bar is only 32 pixels high, so the smallest copy TMDB has will do.
                        @let art = e.cover.as_deref().filter(|_| v.cover).and_then(|c| hosts.allow(c)).map(|c| c.replace("/t/p/w780/", "/t/p/w300/"));
                        @let from = x + if art.is_some() { THUMB } else { 0 };
                        a .next[e.row.page_id == next] href=(title_link(e, v)) data-words=(findable(e)) data-details=[details_link(e, v)] {
                            // The browser's own tooltip would cover the details.
                            @if !v.opens_details() { title { (e.row.title) ": " (long(&a.to_string())) " → " (long(&b.to_string())) } }
                            rect .bar x=(x) y=(y) width=((days(*b) - days(*a) + 1) * DAY) height=(LANE - 6) rx="5" {}
                            @if let Some(p) = &art { image href=(p) x=(x + 4) y=(y + 3) width="46" height="26" preserveAspectRatio="xMidYMid slice" {} }
                            @if let Some(p) = &picture { image href=(p) x=(from + 7) y=(y + 6) width="20" height="20" {} }
                            text x=(from + if picture.is_some() { 34 } else { 8 }) y=(y + 21) {
                                @for (i, (title, words)) in label(e, v).enumerate() { tspan .name[title] dx=[(i > 0).then_some("10")] { (words) } }
                            }
                        }
                    }
                }
                (corner())
            }
        }
        @if !undated.is_empty() {
            div .part {
                h2 .split { "Not on the timeline" }
                ul .list.panel { @for e in undated { li data-words=(findable(e)) { a href=(title_link(e, v)) data-details=[details_link(e, v)] { span .what { strong { (e.row.title) } } span .soft { @if e.row.start.is_empty() { "No date" } @else { (long(&e.row.start)) } } } } } }
            }
        }
    };
    (picture, if dated.is_empty() { vec![] } else { shown })
}

fn check() -> Markup {
    html! { svg .check viewBox="0 0 24 24" width="24" height="24" aria-hidden="true" { circle cx="12" cy="12" r="10" {} path d="M7 12.5l3.4 3.4L17 9" {} } }
}

fn ago(age: Duration) -> String {
    match age.as_secs() / 60 {
        0 => "just now".into(),
        1 => "a minute ago".into(),
        n => format!("{n} minutes ago"),
    }
}

// ---- Pages ----

#[derive(Deserialize)]
pub struct Which {
    /// Tracker ID.
    #[serde(default)]
    t: String,
    /// View ID.
    #[serde(default)]
    v: String,
    /// Set to read everything from Notion again.
    #[serde(default)]
    fresh: String,
    /// Set after a title was removed.
    #[serde(default)]
    removed: String,
    /// The part of a title being edited: `art`, `videos` or `fields`.
    #[serde(default)]
    edit: String,
    /// The part that was just saved.
    #[serde(default)]
    saved: String,
}

fn back_to(t: &Tracker, view: &str) -> String {
    let q: String = url::form_urlencoded::Serializer::new(String::new()).append_pair("t", &t.id).append_pair("v", view).finish();
    format!("/?{q}")
}

/// Takes hidden fields out of a view: their columns, and the groups named after their values.
fn without_hidden(v: &mut View, groups: &mut Vec<Group>, columns: &[crate::store::Column]) {
    let hidden = |n: &str| columns.iter().any(|c| c.name == n && !c.public);
    v.fields.retain(|f| f.name == "Title" || !hidden(&f.name));
    let by_date = |all: &mut Vec<Entry>| {
        all.sort_by(|a, b| (a.row.start.is_empty(), &a.row.start, &a.row.title, &a.row.page_id).cmp(&(b.row.start.is_empty(), &b.row.start, &b.row.title, &b.row.page_id)));
    };
    if v.sorts.iter().any(|s| hidden(&s.field)) {
        // The order would show which titles have the same value.
        groups.iter_mut().for_each(|g| by_date(&mut g.entries));
    }
    if v.group_by.as_deref().is_some_and(hidden) {
        v.group_by = None;
        // Put in date order, so that the order doesn't give the groups away either.
        let mut all: Vec<Entry> = std::mem::take(groups).into_iter().flat_map(|g| g.entries).collect();
        by_date(&mut all);
        all.dedup_by(|a, b| a.row.page_id == b.row.page_id);
        if !all.is_empty() {
            groups.push(Group { name: String::new(), entries: all });
        }
    }
}

/// Takes out what only people who are signed in may see.
async fn for_visitor(app: &App, user: Option<&User>, entries: impl Iterator<Item = &mut Entry>) -> Res<()> {
    if user.is_none() {
        let hidden: Vec<String> = app.columns().await?.into_iter().filter(|c| !c.public).map(|c| c.name).collect();
        for e in entries {
            e.cells.retain(|(n, _)| !hidden.contains(n));
        }
    }
    Ok(())
}

impl App {
    /// The year to open on. That is this year for as long as something in the view is still to come or running
    /// and will be over by New Year. Shows that run on into the next year are listed there too, so once only
    /// those are left the next year opens.
    async fn opening_year(&self, trackers: &[Tracker], v: Option<&View>, fresh: Duration) -> Option<Tracker> {
        let today = today();
        let this_year = today.year() as i64;
        let mut later = None;
        for t in trackers.iter().rev().filter(|t| t.year >= this_year) {
            // A year that can't be read shouldn't stop the page from opening on another.
            let Ok(rows) = self.entries_within(&t.source, fresh).await else { continue };
            let shown: Vec<&Entry> = rows.iter().filter(|e| in_view(self.own(), v, e)).collect();
            if shown.iter().any(|e| left_in(e, t.year, today)) {
                return Some(t.clone());
            }
            if t.year > this_year && !shown.is_empty() {
                later = later.or(Some(t.clone()));
            }
        }
        later.or(trackers.iter().find(|t| t.year == this_year).or(trackers.iter().find(|t| t.main)).cloned())
    }
}

/// Whether a view has a title. Notion does its own filtering, so there its name has to say which kind it's for.
fn in_view(own: bool, v: Option<&View>, e: &Entry) -> bool {
    match v {
        Some(v) if own => crate::store::passes(v, e),
        v => e.row.category.contains("Movie") == v.is_some_and(|v| v.name.contains("Movie")),
    }
}

/// Whether a title still has something to come in this year, and nothing after it.
fn left_in(e: &Entry, year: i64, today: Date) -> bool {
    // Titles still filed under TBD don't count, because their date isn't settled.
    let settled = !matches!(e.cell("Quarter"), Some(Cell::Tags(t)) if t.iter().any(|t| t.name == "TBD"));
    let Some(start) = day(&e.row.start).filter(|_| settled) else { return false };
    let end = day(&e.row.end).unwrap_or(start);
    // A movie's dates are only its opening week, so it stays with the year it comes out in.
    let runs_on = end.year() as i64 > year && !e.row.category.contains("Movie");
    end >= today && !runs_on
}

pub async fn show(State(app): State<Arc<App>>, Visitor(user): Visitor, Query(q): Query<Which>) -> Res<Response> {
    let user = user.as_ref();
    let turn = if user.is_none() { Some(app.visitors_turn().await?) } else { None };
    let trackers = app.trackers().await?;
    // Views are shared by every year once titles are kept here, so the first tracker's stand for all.
    let mut own = if app.own() { app.own_views().await? } else { vec![] };
    let asked = own.iter().position(|v| v.id == q.v).unwrap_or(0);
    let named = (!own.is_empty()).then(|| own.swap_remove(asked));
    let chosen = match trackers.iter().find(|t| t.id == q.t) {
        Some(t) => Some(t.clone()),
        None => app.opening_year(&trackers, named.as_ref(), if user.is_none() { VISITOR_FRESH } else { FRESH }).await,
    };
    let Some(t) = chosen.or(trackers.first().cloned()) else {
        let body =
            html! { h1 { "Browse" } p .empty { "There's nothing here yet." @if user.is_some_and(|u| u.editor) { " " a href="/admin/trackers" { "Add the first year" } "." } } };
        return Ok(shown_to(user, "Browse", "/", &Ways::default(), body).into_response());
    };
    if !q.fresh.is_empty() && user.is_some() {
        // Not within seconds of the last time, so holding down reload can't use up Notion's request limit.
        let mut rows = app.rows.lock().await;
        if rows.get(&t.source).is_some_and(|s| s.at.elapsed() > Duration::from_secs(5)) {
            rows.remove(&t.source);
            app.layouts.lock().await.remove(&t.source);
        }
    }
    let views = app.layout(&t.source).await?;
    // A view that is gone shouldn't leave a bookmark broken, so an unknown one opens the first.
    let wanted = views.views.iter().find(|v| v.id == q.v).map(|v| v.id.as_str());
    if views.views.is_empty() {
        return Ok(shown_to(user, "Browse", "/", &Ways::default(), html! { h1 { (t.name) } p .empty { "This tracker has no views yet." } }).into_response());
    }
    let (mut v, mut groups, age) = app.board(&t.source, wanted, user.is_none()).await?;
    drop(turn);
    if !app.own() {
        // Each look would cost requests to Notion.
        v.details = Some(false);
    }
    if user.is_none() {
        without_hidden(&mut v, &mut groups, &app.columns().await?);
    }
    for_visitor(&app, user, groups.iter_mut().flat_map(|g| &mut g.entries)).await?;
    let have = app.logo_names().await?;
    let mut hosts = Hosts::default();
    let sheets = drawn(&v, &groups, &have, &mut hosts, Some(t.year));
    // Views carry over from year to year only when they are the app's own.
    let year = |o: &Tracker| if app.own() { back_to(o, &v.id) } else { format!("/?t={}", o.id) };
    let years = || {
        html! {
            @if trackers.len() > 1 {
                div .years role="group" aria-label="Years" { @for o in &trackers { a href=(year(o)) aria-current=[(o.id == t.id).then_some("true")] { (o.year) } } }
            }
        }
    };
    let body = html! {
        div .browse {
            div .heading {
                h1 { (t.name) }
                @if user.is_some() { (years()) }
                @if !app.own() && user.is_some() { span .soft.read { "Read from Notion " (ago(age)) " · " a href={ (back_to(&t, &v.id)) "&fresh=1" } { "Refresh" } } }
                @else if user.is_some_and(|u| u.editor) { a .button href={ "/admin/layout/view/" (v.id) } { "Edit this view" } }
            }
            @if !q.removed.is_empty() && user.is_some() {
                p .notice.removed role="status" { (check()) @if app.own() { "Moved to the " a href="/admin/trash" { "trash" } ", where you can restore it." } @else { "Removed. If that was a mistake, restore it from the trash in Notion." } }
            }
            div .views role="group" aria-label="Views" {
                @for o in &views.views {
                    a href=(back_to(&t, &o.id)) aria-current=[(o.id == v.id).then_some("page")] { (o.name) }
                }
            }
            // Filtering happens in the browser, so the box only appears once the script is there to do it.
            div .find hidden {
                div .field {
                    input type="search" placeholder="Filter titles" aria-label="Filter titles" autocomplete="off" spellcheck="false" maxlength="100";
                    output {}
                }
                button type="button" title="Filter titles" aria-label="Filter titles" { svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true" { path d="M4 5h16l-6.2 7.4V19l-3.6-2v-4.6z" {} } }
            }
            p .empty.none hidden { "Nothing in this view matches. It may be in another view or year, and the filter stays on when you switch." }
            div #titles { (sheets) }
        }
    };
    let ways = Ways {
        years: trackers.iter().map(|o| (year(o), o.year.to_string(), o.id == t.id)).collect(),
        views: views.views.iter().map(|o| (back_to(&t, &o.id), o.name.clone(), o.id == v.id)).collect(),
        on_page: true,
    };
    Ok(hosts.attach(shown_to(user, &v.name, "/", &ways, body), false))
}

/// Whether a group is a quarter that is already over. Earlier years stay open, because whoever opens one came to look back.
fn is_over(v: &View, group: &str, year: i64, today: Date) -> bool {
    let quarter = |n: &str| n.strip_prefix('Q').and_then(|n| n.parse::<i8>().ok());
    v.group_by.as_deref() == Some("Quarter") && year == today.year() as i64 && quarter(group).is_some_and(|q| q < (today.month() + 2) / 3)
}

/// A view's titles, ready to go on a page. Given the year, quarters that are over start folded up.
fn drawn(v: &View, groups: &[Group], have: &HashSet<String>, hosts: &mut Hosts, year: Option<i64>) -> Markup {
    let cards = matches!(v.kind.as_str(), "gallery" | "board");
    let next = next_up(groups.iter().flat_map(|g| &g.entries), jiff::Timestamp::now()).map(|e| e.row.page_id.clone()).unwrap_or_default();
    let label = v.fields.iter().find(|f| Some(&f.name) == v.group_by.as_ref()).map(|f| f.label.as_str());
    // A title in several groups is only marked in the first, because an ID can only be used once.
    let mut left = next.as_str();
    let name = |g: &Group| if g.name.is_empty() { format!("No {}", label.or(v.group_by.as_deref()).unwrap_or_default()) } else { g.name.clone() };
    if v.opens_details() {
        // The details arrive later, but only what the page allows now can be shown then.
        groups.iter().flat_map(|g| &g.entries).filter_map(|e| e.cover.as_deref()).for_each(|c| drop(hosts.allow(c)));
    }
    html! {
        @if year.is_some() && v.group_by.is_some() && v.kind != "timeline" && groups.len() > 1 {
            nav .jump .long[groups.iter().any(|g| name(g).chars().count() > 6)] aria-label="Jump to" {
                a href="#top" { "↑ Top" }
                @for (i, g) in groups.iter().enumerate() { @let n = name(g); a href={ "#group-" (i) } title=(n) { (n) } }
            }
        }
        @if let Some(y) = year.filter(|_| by_month(v)) {
            @let there: HashSet<i8> = groups.iter().flat_map(|g| &g.entries).filter_map(|e| month_in(e, y)).collect();
            nav .jump aria-label="Jump to a month" {
                a href="#top" { "↑ Top" }
                @for (m, n) in (1..).zip(["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]) {
                    @if there.contains(&m) { a href={ "#month-" (m) } data-month=(m) { (n) } } @else { span .off title="Nothing starts then" { (n) } }
                }
                @if there.contains(&0) { a href="#month-0" data-month="0" title="No date yet" { "TBD" } }
            }
        }
        @if !cards && !matches!(v.kind.as_str(), "table" | "list" | "timeline") {
            p .notice { "This is a " (v.kind) " view in Notion, which can't be drawn here, so its titles are shown as a table." }
        }
        @if groups.is_empty() { p .empty { "Nothing in this view yet." } }
        @else if v.kind == "timeline" {
            @let drawn: Vec<(Markup, Vec<Date>)> = groups.iter().map(|g| timeline(v, g, have, hosts, &next)).collect();
            @if let Some(y) = year {
                // Only what the drawing reaches can be gone to.
                @let reached = |d: Date| drawn.iter().any(|(_, months)| months.contains(&d.first_of_month()));
                nav .jump aria-label="Jump to a quarter" {
                    @if reached(today()) { a href="#now" data-go="now" { "Today" } } @else { span .off title="Not on this timeline" { "Today" } }
                    @for q in 1..=4 {
                        @let starts = Date::new(y as i16, q * 3 - 2, 1).unwrap_or_else(|_| today());
                        @if reached(starts) { a href="#titles" data-go=(starts) { "Q" (q) } } @else { span .off title="Nothing starts this late" { "Q" (q) } }
                    }
                }
            }
            @for (g, (picture, _)) in groups.iter().zip(&drawn) { div .part { @if v.group_by.is_some() { h2 .split { (g.name) } } (picture) } }
        } @else {
            div .sheet[!cards] {
                @for (i, g) in groups.iter().enumerate() {
                    @let mark = if g.entries.iter().any(|e| e.row.page_id == left) { std::mem::take(&mut left) } else { "" };
                    @let inside = if cards { gallery(v, g, have, hosts, mark) } else { table(v, g, have, hosts, mark, year.filter(|_| by_month(v))) };
                    @if v.group_by.is_some() {
                        // Whatever is up next is always in sight, even if someone filed it under an earlier quarter.
                        details .group id={ "group-" (i) } open[!mark.is_empty() || !year.is_some_and(|y| is_over(v, &g.name, y, today()))] {
                            summary { span { (name(g)) } " " small { (g.entries.len()) } }
                            (inside)
                        }
                    } @else { (inside) }
                }
                @if !cards { (corner()) }
            }
        }
    }
}

/// How a view would look before it is saved, using the titles of the year Browse opens on.
pub async fn sample_view(app: &App, v: &View) -> Res<Response> {
    let trackers = app.trackers().await?;
    let Some(t) = app.opening_year(&trackers, Some(v), FRESH).await else { return Ok(html! { p .empty { "Add a title first to see a preview." } }.into_string().into_response()) };
    let options = app.columns().await?.into_iter().map(|c| (c.name, c.options.into_iter().map(|o| o.name).collect())).collect();
    let mut groups = crate::store::arranged(v, &options, &app.own_entries(&t.source).await?);
    let total: usize = groups.iter().map(|g| g.entries.len()).sum();
    if v.kind != "timeline" {
        // Enough to judge the layout by. The whole year would be slow to redraw on every change.
        groups.truncate(3);
        groups.iter_mut().for_each(|g| g.entries.truncate(6));
    }
    let mut hosts = Hosts::default();
    let body = html! { p .soft { (total) " titles in " (t.year) @if v.kind != "timeline" { ". Showing the first few." } } div .browse { (drawn(v, &groups, &app.logo_names().await?, &mut hosts, None)) } };
    Ok(Html(body.into_string()).into_response())
}

fn shown_to(user: Option<&User>, title: &str, here: &str, ways: &Ways, body: Markup) -> Html<String> {
    match user {
        Some(u) => page_with(u, title, here, ways, body),
        None => crate::pages::public_page(title, ways, body),
    }
}

/// `pencil` is the link for changing the videos, for people who may.
fn written(blocks: &[Block], hosts: &mut Hosts, pencil: Option<&str>) -> Markup {
    let count = |n: &mut usize, b: &Block| {
        *n = if matches!(b, Block::Text { tag, .. } if tag == "ol") { *n + 1 } else { 0 };
        Some(*n)
    };
    html! { @for (b, n) in blocks.iter().zip(blocks.iter().scan(0, count)) { (one(b, n, hosts, pencil)) } }
}

/// `number` is a numbered list item's place in its list.
fn one(b: &Block, number: usize, hosts: &mut Hosts, pencil: Option<&str>) -> Markup {
    html! {
        @match b {
            Block::Text { tag, runs, inner } => {
                @let (text, below) = (rich(runs, true), written(inner, hosts, pencil));
                @match tag.as_ref() {
                    "h3" => { h3 { (text) } (below) }
                    "li" => { ul { li { (text) (below) } } }
                    "ol" => { ol start=(number) { li { (text) (below) } } }
                    "blockquote" => { blockquote { (text) (below) } }
                    _ => { p { (text) } (below) }
                }
            }
            Block::Video { url, .. } => {
                div .frame {
                    @if let Some(p) = player(url) {
                        // YouTube won't play without knowing which site is asking, so this one frame may say.
                        iframe .player src=(p) title="Video" loading="lazy" referrerpolicy="strict-origin-when-cross-origin" allow="fullscreen; encrypted-media; picture-in-picture"
                            sandbox="allow-scripts allow-same-origin allow-popups allow-presentation" {}
                    } @else { p { a .button href=(url) target="_blank" rel="noopener noreferrer" { "Watch the video ↗" } } }
                    @if let Some(l) = pencil { (edit_link(l, "Change the trailers")) }
                }
            }
            Block::Image(u) => { @if let Some(u) = hosts.allow(u) { img .written src=(u) alt="" loading="lazy" referrerpolicy="no-referrer"; } }
            Block::Link(u) => { p { a href=(u) target="_blank" rel="noopener noreferrer" { (u.split('?').next().unwrap_or(u)) " ↗" } } }
            Block::Columns(inner) => { div .columns { (written(inner, hosts, pencil)) } }
            Block::Plain(inner) => { div { (written(inner, hosts, pencil)) } }
            Block::Rule => { hr; }
            Block::Unknown => { p .soft { "Something here could only be seen in Notion." } }
        }
    }
}

fn edit_link(to: &str, label: &str) -> Markup {
    html! { a .edit href=(to) aria-label=(label) title=(label) { svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true" { path d="M4 20l1-4L16.5 4.5a2 2 0 0 1 3 3L8 19zM14.5 6.5l3 3" {} } } }
}

/// A title's address, remembering the view it was opened from.
pub fn title_address(page_id: &str, view: &str) -> String {
    let q: String = url::form_urlencoded::Serializer::new(String::new()).append_pair("v", view).finish();
    format!("/title/{page_id}?{q}")
}

/// How a title is being shown.
pub struct Mode<'a> {
    /// The view it was opened from.
    pub view: &'a str,
    /// The part being edited, if any.
    pub edit: &'a str,
    pub saved: &'a str,
    pub problem: Option<&'a str>,
    /// What the edit boxes hold, when that isn't what's in Notion.
    pub boxes: Option<&'a Values>,
}

pub async fn title(State(app): State<Arc<App>>, Visitor(user): Visitor, Path(id): Path<String>, Query(q): Query<Which>) -> Res<Response> {
    if app.own()
        && let Some(now) = app.moved_to(&id).await?
    {
        return Ok(Redirect::to(&title_address(&now, &q.v)).into_response());
    }
    let _turn = if user.is_none() { Some(app.visitors_turn().await?) } else { None };
    let found = if user.is_none() && !app.own() { app.title_for_visitor(&id).await? } else { app.title_page(&id).await? };
    let editor = user.as_ref().is_some_and(|u| u.editor);
    title_view(&app, user.as_ref(), found, Mode { view: &q.v, edit: if editor { &q.edit } else { "" }, saved: &q.saved, problem: None, boxes: None }).await
}

pub async fn title_view(app: &App, user: Option<&User>, (mut e, t): (Entry, Tracker), m: Mode<'_>) -> Res<Response> {
    let kept = if app.own() { Some(app.own_title(&e.row.page_id).await?) } else { None };
    let blocks: Vec<Block> = match &kept {
        Some(k) => crate::db::parsed(&k.notes),
        None if user.is_none() => app.blocks_for_visitor(&e.row.page_id).await?,
        None => app.blocks(&e.row.page_id, 0, &mut PAGE_BUDGET.clone()).await?,
    };
    let also = match &kept {
        Some(k) => app.also_listed(k).await?,
        None => vec![],
    };
    for_visitor(app, user, std::iter::once(&mut e)).await?;
    let editor = user.filter(|u| u.editor);
    let have = app.logo_names().await?;
    let mut hosts = Hosts::default();
    let cover = e.cover.as_deref().and_then(|c| hosts.allow(c));
    let there = match &kept {
        Some(k) => k.videos.iter().map(|u| (u.clone(), u.clone())).collect(),
        None => videos(&blocks),
    };
    let here = title_address(&e.row.page_id, m.view);
    let to = |part: &str| format!("{here}&edit={part}#{part}");
    let back = |part: &str| format!("{here}#{part}");
    let suggested = if matches!(m.edit, "art" | "videos") {
        hosts.0.insert("https://i.ytimg.com".into());
        // Without TMDB, a link can still be pasted.
        app.suggestions(&e).await.unwrap_or_else(|f| {
            f.log();
            edit::Suggestions::default()
        })
    } else {
        edit::Suggestions::default()
    };
    let fields = if m.edit == "fields" || m.saved == "fields" { app.fields(&t.source).await? } else { vec![] };
    let now = kept.as_ref().map_or_else(|| edit::current(&e, &fields), |k| k.values());
    let state = |part: &str| {
        html! {
            @if m.edit == part { @if let Some(p) = m.problem { p .notice.bad role="alert" { (p) } } }
            @if m.saved == part && m.edit.is_empty() { p .notice.removed role="status" { (check()) "Saved." } }
        }
    };
    let columns = if app.own() { app.columns().await? } else { vec![] };
    let label = |name: &str| columns.iter().find(|c| c.name == name).map_or(name.to_string(), |c| c.label.clone());
    // Notion's fields can't be laid out here, so all of them are listed the way they always were.
    let pieces = if app.own() { app.template().await? } else { crate::layout::plain(&e) };
    let mut form_shown = false;
    let mut parts: Vec<Markup> = vec![];
    for run in pieces.chunk_by(|a, b| a.is_row() && b.is_row()) {
        let piece = &run[0];
        parts.push(match piece.what.as_str() {
            "@artwork" => html! {
                section .part #art {
                    (state("art"))
                    @if let ("art", Some(u)) = (m.edit, editor) { (edit::art_form(u, &e, &suggested, cover.as_deref(), m.view, &back("art"))) }
                    @else if let Some(c) = &cover {
                        div .frame { img .banner src=(c) alt="" referrerpolicy="no-referrer"; @if editor.is_some() { (edit_link(&to("art"), "Change the artwork")) } }
                    } @else if editor.is_some() { p { a .button href=(to("art")) { "Add artwork" } } }
                }
            },
            "@title" => heading(app, &e, !also.is_empty(), (user.is_some(), editor), &have, &mut hosts, m.view),
            "@videos" => {
                let pencil = to("videos");
                let pencil = editor.map(|_| pencil.as_str());
                html! {
                    section .part #videos {
                        (state("videos"))
                        @if let ("videos", Some(u)) = (m.edit, editor) { (edit::video_form(u, &e, &suggested, &there, m.view, &back("videos"))) }
                        @else {
                            @if app.own() { @for (id, url) in &there { (one(&Block::Video { id: id.clone(), url: url.clone() }, 0, &mut hosts, pencil)) } }
                            @else { (written(&blocks, &mut hosts, pencil)) }
                            @if there.is_empty() { @if let Some(p) = pencil { p { a .button href=(p) { "Add a trailer" } } } }
                        }
                    }
                }
            }
            "@notes" => html! { @if app.own() && !blocks.is_empty() { section { (written(&blocks, &mut hosts, None)) } } },
            "@episodes" => html! { @if let Some(k) = kept.as_ref().filter(|k| !k.episodes.is_empty()) { (episodes(&k.episodes)) } },
            "@heading" => html! { h2 .split { (piece.text) } },
            "@line" => html! { hr; },
            // While the fields are being edited, one form stands in for all of them.
            _ if m.edit == "fields" && editor.is_some() => {
                if std::mem::replace(&mut form_shown, true) { continue }
                html! { section .part #fields { (state("fields")) @if let Some(u) = editor { (edit::fields_form(u, &e, &fields, &now, m.boxes.unwrap_or(&now), m.view, &back("fields"))) } } }
            }
            _ if piece.is_row() => {
                let first = !std::mem::replace(&mut form_shown, true);
                let rows: Vec<_> = run.iter().filter_map(|p| Some((label(&p.what), e.cell(&p.what)?))).collect();
                html! {
                    section .part id=[first.then_some("fields")] {
                        @if first { (state("fields")) @if m.saved == "fields" { @for w in mismatches(&now, &t) { p .notice { (w) } } } }
                        @if !rows.is_empty() || (first && editor.is_some()) {
                            div .frame.always {
                                dl .panel { @for (name, c) in &rows { div { dt { (name) } dd { (cell(c, true)) } } } }
                                @if editor.is_some() { (edit_link(&to("fields"), "Edit the details")) }
                            }
                        }
                    }
                }
            }
            name => html! {
                @if let Some(c) = e.cell(name) {
                    section .told { h2 { (label(name)) } div .frame { div .prose { (cell(c, true)) } @if editor.is_some() { (edit_link(&to("fields"), "Edit the details")) } } }
                }
            },
        });
    }
    let waiting = kept.as_ref().map_or(0, |k| k.updates.len());
    let body = html! {
        div .above {
        p .crumb { a href=(back_to(&t, m.view)) { "← " (t.name) } }
        @if editor.is_some() && !also.is_empty() {
            p .soft.also { "Also in " @for (i, (year, id)) in also.iter().enumerate() { @if i > 0 { " and " } a href=(title_address(id, m.view)) { (year) } } ". It's one title, so changes here apply there too, apart from Quarter and Year." }
        }
        @if let Some(u) = editor.filter(|_| app.own()) {
            div .inline.checked {
                @if waiting > 0 { a .button.main href={ "/updates?title=" (e.row.page_id) } { "Review " (waiting) @if waiting == 1 { " update" } @else { " updates" } " from TMDB" } }
                form method="post" action={ "/title/" (e.row.page_id) "/refresh" } { (csrf(u)) input type="hidden" name="v" value=(m.view); button { "Check TMDB now" } }
                @if m.saved == "checked" { span .soft role="status" { "Checked. Everything here agrees with TMDB." } }
            }
        }
        }
        @if m.edit.is_empty() { @if let Some(p) = m.problem { p .notice.bad role="alert" { (p) } } }
        article { @for p in &parts { (p) } }
    };
    // Views in Notion belong to one year and cost requests to read, so only the years are offered then.
    let (years, views) = (app.trackers().await?, if app.own() { app.own_views().await? } else { vec![] });
    let ways = Ways {
        years: years.iter().map(|o| (if app.own() { back_to(o, m.view) } else { format!("/?t={}", o.id) }, o.year.to_string(), o.id == t.id)).collect(),
        views: views.iter().map(|o| (back_to(&t, &o.id), o.name.clone(), o.id == m.view)).collect(),
        on_page: false,
    };
    Ok(hosts.attach(shown_to(user, &e.row.title, "/", &ways, body), !there.is_empty()))
}

/// A short look at a title, for the window that opens when someone points at it. It lists what the title page does, in the same order, apart from how the title is filed.
pub async fn details(State(app): State<Arc<App>>, Visitor(user): Visitor, Path(id): Path<String>) -> Res<Html<String>> {
    if !app.own() {
        return Err(Fail::new(404, "There's nothing at this address."));
    }
    let _turn = if user.is_none() { Some(app.visitors_turn().await?) } else { None };
    let (mut e, _) = app.title_page(&id).await?;
    for_visitor(&app, user.as_ref(), std::iter::once(&mut e)).await?;
    let (have, columns, page) = (app.logo_names().await?, app.columns().await?, app.template().await?);
    let mut hosts = Hosts::default();
    let label = |name: &str| columns.iter().find(|c| c.name == name).map_or(name.to_string(), |c| c.label.clone());
    let rows = page
        .iter()
        .filter(|p| p.is_row() && !matches!(p.what.as_str(), "Logline" | "Quarter" | "Year"))
        .filter_map(|p| Some((&p.what, e.cell(&p.what)?)))
        .filter(|(_, c)| !matches!(c, Cell::Link(_)));
    let body = html! {
        @if let Some(c) = e.cover.as_deref().and_then(|c| hosts.allow(c)) { img .cover src=(c) alt="" width="320" height="180" referrerpolicy="no-referrer"; }
        @else { (stand_in(&e, &have, &mut hosts)) }
        div .inside {
            strong { (icon(&e, &have, &mut hosts)) span { (e.row.title) } }
            @if let Some(c) = e.cell("Logline") { p { (words(c)) } }
            // More than this wouldn't fit beside the title on most screens.
            dl { @for (name, c) in rows.take(8) { div { dt { (label(name)) } dd { (cell(c, false)) } } } }
        }
    };
    Ok(Html(body.into_string()))
}

/// The title itself, with what can be done to it.
fn heading(app: &App, e: &Entry, several: bool, (signed_in, editor): (bool, Option<&User>), have: &HashSet<String>, hosts: &mut Hosts, view: &str) -> Markup {
    html! {
        div .heading {
            h1 { (icon(e, have, hosts)) (e.row.title) }
            @if signed_in && !app.own() && web_link(&e.row.url, true).is_ok() { a .button href=(e.row.url) target="_blank" rel="noopener noreferrer" { "Open in Notion ↗" } }
            @if let Some(u) = editor {
                form .remove method="post" action={ "/title/" (e.row.page_id) } {
                    (csrf(u))
                    input type="hidden" name="v" value=(view);
                    // Ticking this hidden box is what slides the question open, so no script is needed.
                    input .hidden #sure type="checkbox" autocomplete="off" aria-label="Remove this title";
                    label .button.ask for="sure" { "Remove" }
                    span .sure {
                        span { @if several { "Move to the trash, in every year?" } @else if app.own() { "Move to the trash?" } @else { "Move to Notion’s trash?" } }
                        button .yes aria-label={ "Yes, remove " (e.row.title) } title="Yes, remove it" { (check()) }
                        label .button.quiet for="sure" { "Keep" }
                    }
                }
            }
        }
    }
}

fn episodes(list: &[crate::store::Episode]) -> Markup {
    let today = today().to_string();
    html! {
        section .told {
            h2 { "Episodes" small { (list.len()) } }
            ol .list.panel.episodes {
                @for x in list {
                    li .row .aired[x.date.as_ref().is_some_and(|d| *d < today)] {
                        span .date { (x.number) }
                        span .what { strong { @if x.name.is_empty() { "Episode " (x.number) } @else { (x.name) } } small { @if let Some(d) = &x.date { (dated(d)) } @else { "No date yet" } @if let Some(m) = x.minutes { " · " (m) " min" } } }
                        @if x.kind == "finale" { span .tag { "Finale" } } @else if x.kind == "mid_season" { span .tag { "Mid-season finale" } }
                    }
                }
            }
        }
    }
}

/// How a title's page would look before its layout is saved.
pub async fn sample_page(app: &App, pieces: &[Piece]) -> Res<Response> {
    let trackers = app.trackers().await?;
    let mut all = app.all_titles().await?;
    all.retain(|x| trackers.iter().any(|t| t.source == x.source));
    // The fullest title shows the most of the layout.
    let Some(k) = all.into_iter().max_by_key(|x| x.data.len() + x.facts.len() + x.episodes.len().min(1)) else {
        return Ok(Html(html! { p .empty { "Add a title first to see a preview." } }.into_string()).into_response());
    };
    let columns = app.columns().await?;
    let e = k.entry(&columns, "");
    let have = app.logo_names().await?;
    let mut hosts = Hosts::default();
    let cover = e.cover.as_deref().and_then(|c| hosts.allow(c));
    let label = |name: &str| columns.iter().find(|c| c.name == name).map_or(name.to_string(), |c| c.label.clone());
    let body = html! {
        article {
            @for run in pieces.chunk_by(|a, b| a.is_row() && b.is_row()) {
                @match run[0].what.as_str() {
                    "@artwork" => { @if let Some(c) = &cover { img .banner src=(c) alt="" referrerpolicy="no-referrer"; } @else { div .banner.blank { "Artwork" } } }
                    "@title" => { div .heading { h1 { (icon(&e, &have, &mut hosts)) (e.row.title) } } }
                    // Players are heavy, and the page being edited isn't allowed to hold any.
                    "@videos" => { div .banner.blank { "Videos" } }
                    "@notes" => { p .soft { "Notes brought over from Notion, on the titles that have any." } }
                    "@episodes" => { @if k.episodes.is_empty() { p .soft { "Episode list, for shows TMDB has one for." } } @else { (episodes(&k.episodes)) } }
                    "@heading" => { h2 .split { (run[0].text) } }
                    "@line" => { hr; }
                    _ if run[0].is_row() => { dl .panel { @for p in run { div .missing[e.cell(&p.what).is_none()] { dt { (label(&p.what)) } dd { @if let Some(c) = e.cell(&p.what) { (cell(c, true)) } @else { "Blank for this title" } } } } } }
                    name => { section .told { h2 { (label(name)) } div .prose { @if let Some(c) = e.cell(name) { (cell(c, true)) } @else { p .soft { "Blank for this title" } } } } }
                }
            }
        }
    };
    Ok(Html(body.into_string()).into_response())
}

pub async fn remove(State(app): State<Arc<App>>, Path(id): Path<String>, s: Submitted) -> Res<Redirect> {
    let t = app.remove_title(&s.user, &id).await?;
    Ok(Redirect::to(&format!("{}&removed=1", back_to(&t, s.form.get("v")))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_ids_are_matched_to_names() {
        assert_eq!(decoded("%3A%5C%5EF"), ":\\^F");
        assert_eq!((decoded("title"), decoded("100%"), decoded("%zzé")), ("title".into(), "100%".into(), "%zzé".into()));
    }

    fn sample(id: &str, title: &str, quarter: Option<&str>, tags: &[&str]) -> Entry {
        let tags: Vec<_> = tags.iter().map(|t| json!({"name": t, "color": "red"})).collect();
        entry(&json!({"id": id, "properties": {
            "Title": {"type": "title", "title": [{"plain_text": title, "annotations": {"bold": true}}]},
            "Air Dates": {"type": "date", "date": {"start": "2026-01-08", "end": "2026-03-05"}},
            "Quarter": {"type": "select", "select": quarter.map(|q| json!({"name": q, "color": "red\" onload=\"x"}))},
            "Genre": {"type": "multi_select", "multi_select": tags},
        }}))
    }

    #[test]
    fn quarters_that_are_over_fold_up() {
        let mut v = View::new("x", "gallery", &[]);
        v.group_by = Some("Quarter".into());
        let day = "2026-12-22".parse().unwrap();
        assert_eq!(["Q1", "Q3", "Q4", "TBD", ""].map(|q| is_over(&v, q, 2026, day)), [true, true, false, false, false]);
        assert!(!is_over(&v, "Q1", 2027, day) && !is_over(&v, "Q1", 2025, day));
        v.group_by = Some("Studio/Platform".into());
        assert!(!is_over(&v, "Q1", 2026, day));
    }

    #[test]
    fn this_year_stays_open_until_only_shows_that_run_on_are_left() {
        let left = |start: &str, end: &str, category: &str| {
            let mut e = sample("a", "A", Some("Q4"), &[]);
            (e.row.start, e.row.end, e.row.category) = (start.into(), end.into(), category.into());
            left_in(&e, 2026, "2026-12-23".parse().unwrap())
        };
        assert!(left("2026-11-01", "2026-12-23", "Television"), "the last day counts");
        assert!(!left("2026-11-01", "2026-12-22", "Television"));
        assert!(!left("2026-12-25", "2027-02-07", "Television"), "it runs on");
        assert!(left("2026-12-25", "2027-01-01", "Movie"), "a movie belongs to the year it comes out");
        assert!(!left("", "", "Television"));
    }

    #[test]
    fn the_next_title_is_found() {
        let at = |v: &str| v.parse::<jiff::Timestamp>().unwrap();
        let rows = [sample("tbd", "TBD", Some("TBD"), &[]), sample("old", "Old", Some("Q1"), &[]), sample("new", "New", Some("Q1"), &[])];
        let mut rows = rows.to_vec();
        rows[1].row.start = "2026-01-05".into();
        rows[2].cells = vec![("Air Dates".into(), Cell::Dates { start: "2026-01-08T21:00:00-05:00".into(), end: None })];
        let next = |now: &str| next_up(rows.iter(), at(now)).map(|e| e.row.page_id.as_str());
        assert_eq!(next("2026-01-05T12:00:00Z"), Some("old"), "all of its first day counts");
        assert_eq!(next("2026-01-09T01:59:00Z"), Some("new"), "nine in the evening in New York hasn't come yet");
        assert_eq!(next("2026-01-09T02:01:00Z"), None);
    }

    #[test]
    fn views_keep_notions_order_and_groups() {
        let names = HashMap::from([("q".to_string(), "Quarter".to_string()), ("g".to_string(), "Genre".to_string())]);
        let raw = json!({"id": "v", "type": "gallery", "name": "", "configuration": {
            "properties": [{"property_id": "q", "visible": true}, {"property_id": "gone", "visible": true}, {"property_id": "g", "visible": false}],
            "group_by": {"property_id": "q", "sort": {"type": "manual"}}, "cover": {"type": "page_cover"}}});
        let mut v = view(&raw, &names).unwrap();
        assert_eq!((v.name.as_str(), v.fields.len(), v.cover), ("Gallery", 1, true));
        let options = HashMap::from([("Quarter".to_string(), vec!["Q1".to_string(), "Q2".to_string()])]);
        let rows = [sample("a", "A", Some("Q2"), &["X", "Y"]), sample("b", "B", None, &["Y"]), sample("c", "C", Some("Q1"), &[])];
        let order: Vec<String> = ["b", "a", "deleted", "c"].map(String::from).into();
        let names =
            |v: &View| grouped(v, &options, &rows, &order).into_iter().map(|g| (g.name, g.entries.iter().map(|e| e.row.title.clone()).collect::<String>())).collect::<Vec<_>>();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(names(&v), [pair("Q1", "C"), pair("Q2", "A"), pair("", "B")]);
        v.groups_reversed = true;
        assert_eq!(names(&v), [pair("Q2", "A"), pair("Q1", "C"), pair("", "B")]);
        v.group_by = Some("Genre".into());
        assert_eq!(names(&v), [pair("Y", "BA"), pair("X", "A"), pair("", "C")], "a row appears under each of its tags");
        v.group_by = None;
        assert_eq!(names(&v), [pair("", "BAC")]);
    }

    #[test]
    fn every_view_keeps_the_order_of_its_fields() {
        let (g, none) = (Group { name: String::new(), entries: vec![sample("a", "The Name", Some("Q1"), &["Drama"])] }, HashSet::new());
        for kind in ["gallery", "table", "timeline"] {
            for order in [["Title", "Genre", "Air Dates"], ["Genre", "Air Dates", "Title"], ["Air Dates", "Title", "Genre"]] {
                let v = View::new("x", kind, &order);
                let mut hosts = Hosts::default();
                let made = match kind {
                    "gallery" => gallery(&v, &g, &none, &mut hosts, ""),
                    "table" => table(&v, &g, &none, &mut hosts, "", None),
                    _ => timeline(&v, &g, &none, &mut hosts, "").0,
                };
                let made = made.into_string();
                let at = |f: &str| {
                    made.rfind(match f {
                        "Title" => "The Name",
                        "Genre" => "Drama",
                        _ => "Jan 8, 2026",
                    })
                    .unwrap_or_else(|| panic!("{f} is missing from the {kind}"))
                };
                assert!(order.map(at).is_sorted(), "{kind} {order:?}");
            }
        }
    }

    #[test]
    fn notion_text_cannot_become_markup() {
        let evil = "<script>alert(1)</script>";
        let names = HashMap::from([("t", "Title"), ("q", "Quarter"), ("d", "Air Dates")].map(|(a, b)| (a.to_string(), b.to_string())));
        let raw = json!({"id": "v", "type": "table", "configuration": {"date_property_id": "d", "properties": [{"property_id": "t", "visible": true}, {"property_id": "q", "visible": true}]}});
        let v = view(&raw, &names).unwrap();
        let (g, none, mut hosts) = (Group { name: String::new(), entries: vec![sample("a", evil, Some(evil), &[evil])] }, HashSet::new(), Hosts::default());
        for made in [table(&v, &g, &none, &mut hosts, "", None), gallery(&v, &g, &none, &mut hosts, ""), timeline(&v, &g, &none, &mut hosts, "").0] {
            let made = made.into_string();
            assert!(made.contains("&lt;script&gt;") && !made.contains("<script") && !made.contains("onload=\""), "{made}");
        }
        let link = [Run { text: "x".into(), bold: false, italic: false, link: Some("javascript:alert(1)".into()) }];
        assert_eq!(rich(&link, true).into_string(), "x");
        assert!(!cell(&Cell::Link("javascript:alert(1)".into()), true).into_string().contains("href"));
        assert_eq!(hosts.allow("http://plain.test/a.png"), None);
    }

    #[test]
    fn hidden_fields_do_not_show_in_the_order() {
        let mut rows = ["b", "a", "c"].map(|id| sample(id, id, None, &[])).to_vec();
        rows[2].row.start = "2026-01-01".into();
        let order = |groups: &[Group]| groups.iter().flat_map(|g| &g.entries).map(|e| e.row.title.clone()).collect::<String>();
        let hidden = crate::store::Column { public: false, ..crate::store::Column::new("Coverage", "select") };
        for (field, want) in [("Coverage", "cab"), ("Genre", "bac")] {
            let mut v = View::new("x", "table", &["Title"]);
            v.sorts = vec![Sort { field: field.into(), descending: false }];
            let mut groups = vec![Group { name: String::new(), entries: rows.clone() }];
            without_hidden(&mut v, &mut groups, std::slice::from_ref(&hidden));
            assert_eq!(order(&groups), want, "sorted by {field}");
        }
    }

    #[test]
    fn players() {
        assert_eq!(player("https://youtu.be/a8RHqN93qfo?si=x").as_deref(), Some("https://www.youtube-nocookie.com/embed/a8RHqN93qfo"));
        assert_eq!(player("https://vimeo.com/123456789").as_deref(), Some("https://player.vimeo.com/video/123456789"));
        assert_eq!(player("https://evil.test/123456789"), None);
    }
}
