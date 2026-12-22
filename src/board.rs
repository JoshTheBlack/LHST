//! The tracker as Notion shows it, read from Notion and kept only in memory.
//!
//! Notion describes its own views and runs them, so nothing here repeats their filters, sorting or
//! grouping. A view someone adds or changes in Notion appears here without any change to this app.

use crate::{
    App, Outside,
    auth::{Submitted, User},
    edit,
    error::{Fail, Res},
    logos,
    notion::{Cell, Entry, Icon, Run, Tag, entry, runs},
    pages::{csrf, page as layout},
    tmdb::{Kind, list, s},
    tracker::{Tracker, Values, mismatches, web_link, youtube_key},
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

pub struct Layout {
    at: Instant,
    /// Each field's options, in the order Notion lists them.
    options: HashMap<String, Vec<String>>,
    pub views: Vec<View>,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct View {
    pub id: String,
    pub name: String,
    /// Notion's name for the layout, such as `gallery`, `table` or `timeline`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The field rows are grouped by.
    pub group_by: Option<String>,
    pub fields: Vec<Shown>,
    #[serde(skip)]
    groups_reversed: bool,
    /// The field that places rows on a timeline.
    #[serde(skip)]
    date: Option<String>,
    #[serde(skip)]
    cover: bool,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct Shown {
    pub name: String,
    #[serde(skip)]
    width: u64,
    #[serde(skip)]
    wrap: bool,
}

/// Notion percent-encodes field IDs in one place and not in another.
fn decoded(id: &str) -> String {
    let (b, mut out, mut i) = (id.as_bytes(), vec![], 0);
    while i < b.len() {
        let code = (b[i] == b'%').then(|| id.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn view(v: &Value, names: &HashMap<String, String>) -> Option<View> {
    let (id, kind, c) = (s(&v["id"])?, s(&v["type"])?, &v["configuration"]);
    let named = |id: &Value| id.as_str().and_then(|i| names.get(&decoded(i))).cloned();
    let wrap_all = c["wrap_cells"] == true;
    let fields = list(&c["properties"])
        .iter()
        .filter(|p| p["visible"] == true)
        .filter_map(|p| Some(Shown { name: named(&p["property_id"])?, width: p["width"].as_u64().unwrap_or(200).clamp(60, 600), wrap: p["wrap"].as_bool().unwrap_or(wrap_all) }))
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
        kind,
    })
}

#[derive(Serialize, ToSchema)]
pub struct Group {
    /// Empty when the view isn't grouped, or for rows without a value.
    pub name: String,
    pub entries: Vec<Entry>,
}

/// Rows in the view's order, split the way Notion groups them.
fn grouped(v: &View, options: &HashMap<String, Vec<String>>, entries: &[Entry], order: &[String]) -> Vec<Group> {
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
        if let Some(have) = self.rows.lock().await.get(source).filter(|h| h.at.elapsed() < FRESH) {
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
    async fn sheet(self: &Arc<Self>, source: &str, view: &str) -> Res<(Arc<Vec<Entry>>, Arc<Vec<String>>, Duration)> {
        let have = self.rows.lock().await.get_mut(source).map(|h| {
            let (age, order) = (h.at.elapsed(), h.orders.get(view).cloned());
            if order.is_some() && age >= FRESH && age < USABLE && !h.refreshing {
                h.refreshing = true;
                self.renew(source, view);
            }
            (h.entries.clone(), order, age)
        });
        match have {
            Some((entries, Some(order), age)) if age < USABLE => Ok((entries, order, age)),
            Some((entries, None, age)) if age < FRESH => {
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
        if let Some(l) = self.layouts.lock().await.get(source).filter(|l| l.at.elapsed() < LAYOUT_FRESH) {
            return Ok(l.clone());
        }
        let d = self.notion_get(&format!("data_sources/{source}")).await?;
        let database = s(&d["parent"]["database_id"]).ok_or_else(|| Fail::new(502, "Notion sent an answer the app could not read."))?;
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
    pub async fn board(self: &Arc<Self>, source: &str, wanted: Option<&str>) -> Res<(View, Vec<Group>, Duration)> {
        let l = self.layout(source).await?;
        let v = match wanted {
            Some(w) => l.views.iter().find(|v| v.id == w),
            None => l.views.first(),
        };
        let v = v.ok_or_else(|| Fail::new(404, "That view is no longer in Notion."))?;
        let (entries, order, age) = self.sheet(source, &v.id).await?;
        Ok((v.clone(), grouped(v, &l.options, &entries, &order), age))
    }

    /// One title straight from Notion, and the tracker it's on.
    pub async fn title_page(&self, page_id: &str) -> Res<(Entry, Tracker)> {
        let missing = || Fail::new(404, "That title isn't on a connected tracker. It may have been removed.");
        // The ID becomes part of a Notion address, so nothing but an ID may pass.
        if !(32..=36).contains(&page_id.len()) || !page_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(missing());
        }
        let p = self.notion_get(&format!("pages/{page_id}")).await?;
        // The Notion connection may see other pages too, and those are not for showing or removing here.
        let on = self.trackers().await?.into_iter().find(|t| p["parent"]["data_source_id"] == t.source.as_str()).filter(|_| p["in_trash"] != true);
        Ok((entry(&p), on.ok_or_else(missing)?))
    }

    /// Moves any title on a connected tracker to Notion's trash, where it can be restored.
    pub async fn remove_title(&self, user: &User, page_id: &str) -> Res<Tracker> {
        let (e, t) = self.title_page(page_id).await?;
        self.notion_patch(&format!("pages/{}", e.row.page_id), &json!({"in_trash": true})).await?;
        self.db().run("DELETE FROM entries WHERE page_id = ?", vals![&e.row.page_id]).await?;
        self.rows.lock().await.remove(&t.source);
        // The ID is what finds the page again if it has to be restored.
        self.record(&user.name, &format!("Removed “{}” from {} ({})", e.row.title, t.name, e.row.page_id)).await;
        Ok(t)
    }

    /// What is written on a page, below its fields.
    async fn blocks(&self, id: &str, depth: usize, budget: &mut usize) -> Res<Vec<Block>> {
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
        Ok(videos(&self.blocks(page_id, 0, &mut PAGE_BUDGET.clone()).await?))
    }

    /// Names of the logos this app holds, so rows without an icon can borrow one.
    async fn logo_names(&self) -> Res<HashSet<String>> {
        Ok(self.db().rows("SELECT platform FROM logos", &[]).await?.iter().map(|r| crate::db::text(r, "platform")).collect())
    }
}

// ---- What's on a page ----

enum Block {
    Text { tag: &'static str, runs: Vec<Run>, inner: Vec<Block> },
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
    if runs.is_empty() && inner.is_empty() { None } else { Some(Block::Text { tag, runs, inner }) }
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
fn player(link: &str) -> Option<String> {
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
struct Hosts(BTreeSet<String>);

impl Hosts {
    /// The picture's address if it can be shown, noting its host.
    fn allow(&mut self, link: &str) -> Option<String> {
        let u = url::Url::parse(link).ok().filter(|u| u.scheme() == "https")?;
        self.0.insert(u.origin().ascii_serialization());
        // TMDB offers smaller copies, which are plenty here.
        Some(link.replace("https://image.tmdb.org/t/p/original/", "https://image.tmdb.org/t/p/w780/"))
    }

    fn attach(self, page: Html<String>, players: bool) -> Response {
        let mut r = page.into_response();
        r.extensions_mut().insert(Outside { images: self.0.into_iter().collect::<Vec<_>>().join(" "), players });
        r
    }
}

pub fn today() -> Date {
    jiff::tz::TimeZone::UTC.to_datetime(jiff::Timestamp::now()).date()
}

fn day(v: &str) -> Option<Date> {
    v.get(..10)?.parse().ok()
}

fn long(v: &str) -> String {
    day(v).map_or(v.into(), |d| d.strftime("%b %-d, %Y").to_string())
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
            let slot = logos::slot(if e.row.category.contains("Movie") { Kind::Movie } else { Kind::Tv }, &e.row.platform);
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

fn title_link(e: &Entry, v: &View) -> String {
    format!("/title/{}?v={}", e.row.page_id, v.id)
}

fn gallery(v: &View, g: &Group, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
    let now = today().to_string();
    html! {
        div .cards {
            @for e in &g.entries {
                @let cover = e.cover.as_deref().filter(|_| v.cover).and_then(|c| hosts.allow(c));
                a .card.later[e.row.start.as_str() > now.as_str()] href=(title_link(e, v)) {
                    @if let Some(c) = cover { img .cover src=(c) alt="" width="320" height="180" loading="lazy" referrerpolicy="no-referrer"; }
                    @else if v.cover { span .cover.blank {} }
                    span .inside {
                        strong { (icon(e, have, hosts)) span { (e.row.title) } }
                        @for f in v.fields.iter().filter(|f| f.name != "Title") {
                            @if let Some(c) = e.cell(&f.name) { span .line { (cell(c, false)) } }
                        }
                    }
                }
            }
        }
    }
}

fn table(v: &View, g: &Group, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
    html! {
        table width=(v.fields.iter().map(|f| f.width).sum::<u64>()) {
            // Widths are attributes because the page's security policy refuses inline styles.
            colgroup { @for f in &v.fields { col width=(f.width); } }
            thead { tr { @for f in &v.fields { th scope="col" .first[f.name == "Title"] { (f.name) } } } }
            tbody {
                @for e in &g.entries {
                    tr {
                        @for f in &v.fields {
                            @if f.name == "Title" {
                                th .first scope="row" { a href=(title_link(e, v)) { (icon(e, have, hosts)) span { (e.row.title) } } }
                            } @else { td { div .wrap[f.wrap] { @if let Some(c) = e.cell(&f.name) { (cell(c, true)) } } } }
                        }
                    }
                }
            }
        }
    }
}

/// Pixels per day, about the same as Notion's quarter zoom.
const DAY: i64 = 5;
const LANE: i64 = 38;

fn months(n: i32) -> jiff::Span {
    jiff::Span::new().months(n)
}

/// Drawn as SVG because each bar needs its own position, and the security policy refuses inline styles.
fn timeline(v: &View, g: &Group, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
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
    // Room after the last bar for its label.
    let last = dated.iter().map(|(_, (_, b))| *b).max().unwrap_or(first).saturating_add(months(2));
    let shown: Vec<Date> = (0..60).map(|n| first.saturating_add(months(n))).take_while(|m| *m <= last).collect();
    let days = |d: Date| first.until(d).map_or(0, |s| s.get_days() as i64);
    let width = shown.iter().map(|m| m.days_in_month() as i64).sum::<i64>() * DAY;
    let height = dated.len() as i64 * LANE + 8;
    let now = days(today()) * DAY;
    // Where the timeline opens: a few rows above the first title that hasn't finished.
    let open = dated.iter().position(|(_, (_, b))| *b >= today()).unwrap_or(dated.len().saturating_sub(1)) as i64;
    html! {
        @if !dated.is_empty() {
            @if (0..=width).contains(&now) { p .earlier { a href="#now" { "Jump to today" } } }
            div .timeline tabindex="0" role="region" aria-label="Timeline" {
                // Browsers only open at an HTML element, and without inline styles its place has to be built up from spacers.
                @if (0..=width).contains(&now) {
                    div .spacers aria-hidden="true" {
                        @for _ in 0..(open - 3).max(0) { i {} }
                        div { @for m in shown.iter().take_while(|m| m.saturating_add(months(1)) <= today()) { span .{ "m" (m.days_in_month()) } {} } b #now {} }
                    }
                }
                div .months { @for m in &shown { span .{ "m" (m.days_in_month()) } { span { (m.strftime("%B %Y")) } } } }
                svg width=(width) height=(height) {
                    @for m in &shown { line .grid x1=(days(*m) * DAY) x2=(days(*m) * DAY) y1="0" y2=(height) {} }
                    @if (0..=width).contains(&now) {
                        line .now x1=(now) x2=(now) y1="0" y2=(height) {}
                    }
                    @for (i, (e, (a, b))) in dated.iter().enumerate() {
                        @let (x, y) = (days(*a) * DAY, i as i64 * LANE + 4);
                        @let picture = icon_link(e, have, hosts);
                        a href=(title_link(e, v)) {
                            title { (e.row.title) ": " (long(&a.to_string())) " → " (long(&b.to_string())) }
                            rect .bar x=(x) y=(y) width=((days(*b) - days(*a) + 1) * DAY) height=(LANE - 6) rx="5" {}
                            @if let Some(p) = &picture { image href=(p) x=(x + 7) y=(y + 6) width="20" height="20" {} }
                            text x=(x + if picture.is_some() { 34 } else { 8 }) y=(y + 21) {
                                tspan .name { (e.row.title) }
                                @for f in v.fields.iter().filter(|f| f.name != "Title" && Some(&f.name) != v.date.as_ref()) {
                                    @if let Some(c) = e.cell(&f.name) { tspan dx="10" { (words(c)) } }
                                }
                            }
                        }
                    }
                }
            }
        }
        @if !undated.is_empty() {
            h2 .split { "Not on the timeline" }
            ul .list.panel { @for e in undated { li { a href=(title_link(e, v)) { span .what { strong { (e.row.title) } } span .soft { @if e.row.start.is_empty() { "No date" } @else { (long(&e.row.start)) } } } } } }
        }
    }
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
    format!("/tracker?{q}")
}

pub async fn show(State(app): State<Arc<App>>, user: User, Query(q): Query<Which>) -> Res<Response> {
    let trackers = app.trackers().await?;
    let year = today().year() as i64;
    let chosen = trackers.iter().find(|t| t.id == q.t).or(trackers.iter().find(|t| t.year == year)).or(trackers.iter().find(|t| t.main));
    let Some(t) = chosen.or(trackers.first()) else {
        return Ok(layout(&user, "Browse", "/tracker", html! { h1 { "Browse" } p .empty { "Connect a tracker first, under Trackers." } }).into_response());
    };
    if !q.fresh.is_empty() {
        // Not within seconds of the last time, so holding down reload can't use up Notion's request limit.
        let mut rows = app.rows.lock().await;
        if rows.get(&t.source).is_some_and(|s| s.at.elapsed() > Duration::from_secs(5)) {
            rows.remove(&t.source);
            app.layouts.lock().await.remove(&t.source);
        }
    }
    let views = app.layout(&t.source).await?;
    // A view deleted in Notion shouldn't leave a bookmark broken, so an unknown one opens the first.
    let wanted = views.views.iter().find(|v| v.id == q.v).map(|v| v.id.as_str());
    let (v, groups, age) = app.board(&t.source, wanted).await?;
    let have = app.logo_names().await?;
    let mut hosts = Hosts::default();
    let cards = matches!(v.kind.as_str(), "gallery" | "board");
    let body = html! {
        div .browse {
            div .heading {
                h1 { (t.name) }
                @if trackers.len() > 1 {
                    div .years role="group" aria-label="Trackers" {
                        @for o in &trackers { a href={ "/tracker?t=" (o.id) } aria-current=[(o.id == t.id).then_some("true")] { (o.year) } }
                    }
                }
                span .soft.read { "Read from Notion " (ago(age)) " · " a href={ (back_to(t, &v.id)) "&fresh=1" } { "Refresh" } }
            }
            @if !q.removed.is_empty() { p .notice.removed role="status" { (check()) "Removed. If that was a mistake, restore it from the trash in Notion." } }
            div .views role="group" aria-label="Views" {
                @for o in &views.views {
                    a href=(back_to(t, &o.id)) aria-current=[(o.id == v.id).then_some("page")] { (o.name) }
                }
            }
            @if !cards && !matches!(v.kind.as_str(), "table" | "list" | "timeline") {
                p .notice { "This is a " (v.kind) " view in Notion, which can't be drawn here, so its titles are shown as a table." }
            }
            @if groups.is_empty() { p .empty { "Nothing in this view yet." } }
            @else if v.kind == "timeline" {
                @for g in &groups { @if v.group_by.is_some() { h2 .split { (g.name) } } (timeline(&v, g, &have, &mut hosts)) }
            } @else {
                div .sheet[!cards] {
                    @for g in &groups {
                        @let inside = if cards { gallery(&v, g, &have, &mut hosts) } else { table(&v, g, &have, &mut hosts) };
                        @if let Some(by) = &v.group_by {
                            details .group open {
                                summary { span { @if g.name.is_empty() { "No " (by) } @else { (g.name) } } " " small { (g.entries.len()) } }
                                (inside)
                            }
                        } @else { (inside) }
                    }
                }
            }
        }
    };
    Ok(hosts.attach(layout(&user, &v.name, "/tracker", body), false))
}

/// `pencil` is the link for changing the videos, for people who may.
fn written(blocks: &[Block], hosts: &mut Hosts, pencil: Option<&str>) -> Markup {
    let count = |n: &mut usize, b: &Block| {
        *n = if matches!(b, Block::Text { tag: "ol", .. }) { *n + 1 } else { 0 };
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
                @match *tag {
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
            Block::Unknown => { p .soft { "Something here can only be seen in Notion." } }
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

pub async fn title(State(app): State<Arc<App>>, user: User, Path(id): Path<String>, Query(q): Query<Which>) -> Res<Response> {
    let found = app.title_page(&id).await?;
    title_view(&app, &user, found, Mode { view: &q.v, edit: if user.editor { &q.edit } else { "" }, saved: &q.saved, problem: None, boxes: None }).await
}

pub async fn title_view(app: &App, user: &User, (e, t): (Entry, Tracker), m: Mode<'_>) -> Res<Response> {
    let blocks = app.blocks(&e.row.page_id, 0, &mut PAGE_BUDGET.clone()).await?;
    let have = app.logo_names().await?;
    let mut hosts = Hosts::default();
    let cover = e.cover.as_deref().and_then(|c| hosts.allow(c));
    let there = videos(&blocks);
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
    let now = edit::current(&e, &fields);
    let state = |part: &str| {
        html! {
            @if m.edit == part { @if let Some(p) = m.problem { p .notice.bad role="alert" { (p) } } }
            @if m.saved == part && m.edit.is_empty() { p .notice.removed role="status" { (check()) "Saved to Notion." } }
        }
    };
    let pencil = to("videos");
    let body = html! {
        p .crumb { a href=(back_to(&t, m.view)) { "← " (t.name) } }
        article {
            section .part #art {
                (state("art"))
                @if m.edit == "art" { (edit::art_form(user, &e, &suggested, cover.as_deref(), m.view, &back("art"))) }
                @else if let Some(c) = &cover {
                    div .frame { img .banner src=(c) alt="" referrerpolicy="no-referrer"; @if user.editor { (edit_link(&to("art"), "Change the artwork")) } }
                } @else if user.editor { p { a .button href=(to("art")) { "Add artwork" } } }
            }
            div .heading {
                h1 { (icon(&e, &have, &mut hosts)) (e.row.title) }
                @if web_link(&e.row.url, true).is_ok() { a .button href=(e.row.url) target="_blank" rel="noopener noreferrer" { "Open in Notion ↗" } }
                @if user.editor {
                    form .remove method="post" action={ "/title/" (e.row.page_id) } {
                        (csrf(user))
                        input type="hidden" name="v" value=(m.view);
                        // Ticking this hidden box is what slides the question open, so no script is needed.
                        input .hidden #sure type="checkbox" autocomplete="off" aria-label="Remove this title";
                        label .button.ask for="sure" { "Remove" }
                        span .sure {
                            span { "Move to Notion’s trash?" }
                            button .yes aria-label={ "Yes, remove " (e.row.title) } title="Yes, remove it" { (check()) }
                            label .button.quiet for="sure" { "Keep" }
                        }
                    }
                }
            }
            section .part #fields {
                (state("fields"))
                @if m.edit == "fields" { (edit::fields_form(user, &e, &fields, &now, m.boxes.unwrap_or(&now), m.view, &back("fields"))) }
                @else {
                    @if m.saved == "fields" { @for w in mismatches(&now, &t) { p .notice { (w) } } }
                    div .frame.always {
                        dl .panel { @for (name, c) in e.cells.iter().filter(|(n, _)| n != "Title") { div { dt { (name) } dd { (cell(c, true)) } } } }
                        @if user.editor { (edit_link(&to("fields"), "Edit the details")) }
                    }
                }
            }
            section .part #videos {
                (state("videos"))
                @if m.edit == "videos" { (edit::video_form(user, &e, &suggested, &there, m.view, &back("videos"))) }
                @else {
                    (written(&blocks, &mut hosts, user.editor.then_some(pencil.as_str())))
                    @if there.is_empty() && user.editor { p { a .button href=(pencil) { "Add a trailer" } } }
                }
            }
        }
    };
    Ok(hosts.attach(layout(user, &e.row.title, "/tracker", body), !there.is_empty()))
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
    fn notion_text_cannot_become_markup() {
        let evil = "<script>alert(1)</script>";
        let names = HashMap::from([("t", "Title"), ("q", "Quarter"), ("d", "Air Dates")].map(|(a, b)| (a.to_string(), b.to_string())));
        let raw = json!({"id": "v", "type": "table", "configuration": {"date_property_id": "d", "properties": [{"property_id": "t", "visible": true}, {"property_id": "q", "visible": true}]}});
        let v = view(&raw, &names).unwrap();
        let (g, none, mut hosts) = (Group { name: String::new(), entries: vec![sample("a", evil, Some(evil), &[evil])] }, HashSet::new(), Hosts::default());
        for made in [table(&v, &g, &none, &mut hosts), gallery(&v, &g, &none, &mut hosts), timeline(&v, &g, &none, &mut hosts)] {
            let made = made.into_string();
            assert!(made.contains("&lt;script&gt;") && !made.contains("<script") && !made.contains("onload=\""), "{made}");
        }
        let link = [Run { text: "x".into(), bold: false, italic: false, link: Some("javascript:alert(1)".into()) }];
        assert_eq!(rich(&link, true).into_string(), "x");
        assert!(!cell(&Cell::Link("javascript:alert(1)".into()), true).into_string().contains("href"));
        assert_eq!(hosts.allow("http://plain.test/a.png"), None);
    }

    #[test]
    fn players() {
        assert_eq!(player("https://youtu.be/a8RHqN93qfo?si=x").as_deref(), Some("https://www.youtube-nocookie.com/embed/a8RHqN93qfo"));
        assert_eq!(player("https://vimeo.com/123456789").as_deref(), Some("https://player.vimeo.com/video/123456789"));
        assert_eq!(player("https://evil.test/123456789"), None);
    }
}
