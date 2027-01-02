//! Browsing: a tracker's views and each title's page.
//!
//! Titles come from the app's own storage, or from Notion until they are moved here. Notion
//! describes its own views and runs them, so nothing here repeats what those are set up to do.

use crate::{
    App,
    auth::{Submitted, User, Visitor},
    blocks::{Block, block, videos},
    dates::{dated, day, today},
    draw::{Hosts, ago, cell, check, drawn, edit_link, icon, one_block, stand_in, written},
    edit,
    error::{Fail, Res},
    layout::Piece,
    model::{Cell, Entry},
    notion::entry,
    pages::{Ways, csrf, on_tmdb, page_with},
    tmdb::{Item, list, s},
    tracker::{Tracker, Values, mismatches, web_link},
    vals,
    view::{Group, View, decoded, grouped, view, words},
};
use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
};
use jiff::civil::Date;
use maud::{Html as Markup, html};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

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

/// How many pages are built for visitors at the same time.
pub const VISITORS: u32 = 8;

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
    pub async fn visitors_turn(&self) -> Res<tokio::sync::SemaphorePermit<'_>> {
        let turn = self.visiting.acquire_many(if self.own() { 1 } else { VISITORS });
        match tokio::time::timeout(Duration::from_secs(15), turn).await {
            Ok(Ok(turn)) => Ok(turn),
            _ => Err(Fail::busy(15, "The tracker is busy. Please try again in a moment.")),
        }
    }

    /// One title for a visitor while titles are in Notion, from the rows already in memory. An address that
    /// isn't on a tracker costs nothing.
    pub async fn title_for_visitor(&self, page_id: &str) -> Res<(Entry, Tracker)> {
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

    /// Takes a title off this row's year and leaves it in its others.
    pub async fn remove_from_year(&self, user: &User, page_id: &str) -> Res<Tracker> {
        self.only_here()?;
        let (e, t) = self.title_page(page_id).await?;
        let others: Vec<i64> = self.also_listed(&self.own_title(&e.row.page_id).await?).await?.into_iter().map(|a| a.0).collect();
        if others.is_empty() {
            return Err(Fail::bad("It isn't listed in any other year."));
        }
        self.list_in(user, &e.row.page_id, &others).await?;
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
pub async fn for_visitor(app: &App, user: Option<&User>, entries: impl Iterator<Item = &mut Entry>) -> Res<()> {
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

pub async fn title_view(app: &Arc<App>, user: Option<&User>, (mut e, t): (Entry, Tracker), m: Mode<'_>) -> Res<Response> {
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
        hosts.also("https://i.ytimg.com");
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
    // A page without a preview is better than none.
    let card = app.public_card(&e, &t, kept.as_ref()).await.map_err(|f| f.log()).ok();
    let share = app.shared(&e, card.as_ref().map(|(_, version)| version.as_str()));
    let item = kept.as_ref().and_then(|k| Item::read(&k.item));
    let (all_years, listed) = if kept.is_some() && m.edit == "fields" {
        let sorted = |mut y: Vec<i64>| {
            y.sort_unstable();
            y
        };
        (sorted(app.trackers().await?.iter().map(|t| t.year).collect()), sorted(also.iter().map(|a| a.0).chain([t.year]).collect()))
    } else {
        Default::default()
    };
    let mut form_shown = false;
    let mut parts: Vec<Markup> = vec![];
    for run in pieces.chunk_by(|a, b| a.is_row() && b.is_row()) {
        let piece = &run[0];
        parts.push(match piece.what.as_str() {
            "@artwork" => html! {
                section .part #art {
                    (state("art"))
                    @if let ("art", Some(u)) = (m.edit, editor) { (edit::art_form(u, &e, &suggested, cover.as_deref(), &stand_in(&e, &have, &mut hosts), m.view, &back("art"))) }
                    @else if let Some(c) = &cover {
                        div .frame { img .banner src=(c) alt="" referrerpolicy="no-referrer"; @if editor.is_some() { (edit_link(&to("art"), "Change the artwork")) } }
                    } @else if editor.is_some() { p { a .button href=(to("art")) { "Add artwork" } } }
                }
            },
            "@title" => heading(app, &e, (!also.is_empty()).then_some(t.year), (user.is_some(), editor), &have, &mut hosts, m.view, (&share, item)),
            "@videos" => {
                let pencil = to("videos");
                let pencil = editor.map(|_| pencil.as_str());
                html! {
                    section .part #videos {
                        (state("videos"))
                        @if let ("videos", Some(u)) = (m.edit, editor) { (edit::video_form(u, &e, &suggested, &there, m.view, &back("videos"))) }
                        @else {
                            @if app.own() { @for (id, url) in &there { (one_block(&Block::Video { id: id.clone(), url: url.clone() }, 0, &mut hosts, pencil)) } }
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
                html! { section .part #fields { (state("fields")) @if let Some(u) = editor { (edit::fields_form(u, &e, &fields, &now, m.boxes.unwrap_or(&now), (&all_years, &listed), (m.view, &back("fields")))) } } }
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
    let page = match user {
        Some(u) => page_with(u, &e.row.title, "/", &ways, body),
        None => {
            let head = card.map_or(html! {}, |(c, version)| app.preview(&e, &c, &version));
            crate::pages::public_page_with(&e.row.title, &ways, head, body)
        }
    };
    Ok(hosts.attach(page, !there.is_empty()))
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
#[allow(clippy::too_many_arguments)]
fn heading(
    app: &App,
    e: &Entry,
    several: Option<i64>,
    (signed_in, editor): (bool, Option<&User>),
    have: &HashSet<String>,
    hosts: &mut Hosts,
    view: &str,
    (share, item): (&str, Option<Item>),
) -> Markup {
    html! {
        div .heading {
            h1 { (icon(e, have, hosts)) (e.row.title) }
            div .outward {
                @if let Some(i) = item { (on_tmdb(i.kind, i.id)) }
                @if signed_in && !app.own() && web_link(&e.row.url, true).is_ok() { a .button href=(e.row.url) target="_blank" rel="noopener noreferrer" { "Open in Notion ↗" } }
                span #share hidden { (share) }
                span #address hidden { (app.title_link(&e.row.page_id)) }
                button type="button" data-copy="share" title="Copy the title as a link, for Discord" hidden { "Discord Link" }
                button type="button" data-copy="address" title="Copy the address of this page" hidden { "Share" }
            }
            @if let Some(u) = editor {
                form .remove .multi[several.is_some()] method="post" action={ "/title/" (e.row.page_id) } {
                    (csrf(u))
                    input type="hidden" name="v" value=(view);
                    // Ticking this hidden box is what slides the question open, so no script is needed.
                    input .hidden #sure type="checkbox" autocomplete="off" aria-label="Remove this title";
                    label .button.ask for="sure" { "Remove" }
                    span .sure {
                        @if let Some(year) = several {
                            span { "Remove from" }
                            button name="only" value=(year) { (year) " only" }
                            button name="only" value="" { "Every year" }
                        } @else {
                        span { @if app.own() { "Move to the trash?" } @else { "Move to Notion’s trash?" } }
                        button .yes aria-label={ "Yes, remove " (e.row.title) } title="Yes, remove it" { (check()) }
                        }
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
    let t = if s.form.get("only").is_empty() { app.remove_title(&s.user, &id).await? } else { app.remove_from_year(&s.user, &id).await? };
    Ok(Redirect::to(&format!("{}&removed=1", back_to(&t, s.form.get("v")))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Sort, tests::sample};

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
}
