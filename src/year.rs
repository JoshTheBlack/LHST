//! Setting up a new year's tracker.
//!
//! Notion's API cannot recreate the gallery grouping or card colors, so a person duplicates last
//! year's tracker in Notion, which copies every view exactly. The app then finds the copy, renames
//! it, clears out last year's rows and connects it.

use crate::{
    App,
    admin::connect,
    auth::{Submitted, User},
    error::{Fail, Res},
    model::Row,
    pages::{csrf, page as layout},
    tmdb::{list, s},
    tracker::Tracker,
};
use axum::{
    extract::{Path, Query, State},
    response::{Html, Redirect},
};
use jiff::Timestamp;
use maud::html;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// How far apart a copied row's creation time can be from the copy's own.
const COPY_WINDOW: i64 = 15 * 60;

#[derive(Deserialize)]
pub struct Next {
    #[serde(default)]
    next: String,
}

pub struct Copy {
    pub source: String,
    database: String,
    pub name: String,
    /// Rows that came across from the old tracker.
    pub old: Vec<Row>,
    /// Rows that are in the copy for any other reason. These are never touched.
    pub kept: usize,
}

fn time(v: &str) -> Option<Timestamp> {
    v.parse().ok()
}

/// Only rows made in the act of copying, which also still exist in the original, count as copied.
/// Either test alone could match something a person added by hand.
fn is_copied(r: &Row, copy_made: Timestamp, originals: &[Row]) -> bool {
    let at_copy_time = time(&r.created).is_some_and(|t| (t.as_second() - copy_made.as_second()).abs() <= COPY_WINDOW);
    at_copy_time && !r.page_id.is_empty() && originals.iter().any(|o| o.title == r.title && o.season == r.season && o.start == r.start && o.page_id != r.page_id)
}

impl App {
    /// The tracker that a new year's copy should be made from.
    pub async fn previous(&self, year: i64) -> Res<Tracker> {
        if !(2000..=2100).contains(&year) {
            return Err(Fail::new(404, "There's nothing at this address."));
        }
        let all = self.trackers().await?;
        if all.iter().any(|t| t.year == year) {
            return Err(Fail::bad(format!("The {year} tracker is already set up.")));
        }
        all.into_iter().filter(|t| t.year < year).max_by_key(|t| t.year).ok_or_else(|| Fail::bad("Connect an existing tracker first, so there's one to copy."))
    }

    /// Databases made after the old tracker, with the same fields, that aren't connected yet.
    pub async fn find_copies(&self, from: &Tracker) -> Res<Vec<Copy>> {
        let original = self.notion_get(&format!("data_sources/{}", from.source)).await?;
        let made = s(&original["created_time"]).and_then(|t| time(&t)).ok_or_else(|| Fail::new(502, "Notion sent an answer the app could not read."))?;
        let mut names: Vec<String> = self.fields(&from.source).await?.into_iter().map(|f| f.name).collect();
        names.sort();
        let known: Vec<String> = self.trackers().await?.into_iter().map(|t| t.source).collect();
        let originals = self.tracker_rows(&from.source).await?;
        let found = self
            .notion_post(
                "search",
                &json!({"filter": {"property": "object", "value": "data_source"}, "sort": {"timestamp": "last_edited_time", "direction": "descending"}, "page_size": 50}),
            )
            .await?;
        let mut out = vec![];
        for d in list(&found["results"]) {
            let (Some(source), Some(database), Some(born)) = (s(&d["id"]), s(&d["parent"]["database_id"]), s(&d["created_time"]).and_then(|t| time(&t))) else { continue };
            if known.contains(&source) || born <= made || d["in_trash"] == true {
                continue;
            }
            let mut fields: Vec<String> = self.fields(&source).await?.into_iter().map(|f| f.name).collect();
            fields.sort();
            if fields != names {
                continue;
            }
            let name = list(&d["title"]).iter().filter_map(|t| t["plain_text"].as_str()).collect();
            self.rows.lock().await.remove(&source);
            let (old, kept): (Vec<_>, Vec<_>) = self.tracker_rows(&source).await?.into_iter().partition(|r| is_copied(r, born, &originals));
            out.push(Copy { source, database, name, old, kept: kept.len() });
        }
        Ok(out)
    }
}

pub async fn page(State(app): State<Arc<App>>, user: User, Path(year): Path<i64>, Query(q): Query<Next>) -> Res<Html<String>> {
    if app.own() {
        return Ok(layout(
            &user,
            &format!("{year} tracker"),
            "/admin/trackers",
            html! {
                h1 { "Set up the " (year) " tracker" }
                form .panel method="post" {
                    (csrf(&user))
                    input type="hidden" name="next" value=(q.next);
                    p { "This adds " (year) " with the same views, fields and page layout as every other year. Nothing needs copying." }
                    @if app.in_step().await? { p .soft { "It will only exist in this app. Titles in it aren't sent to Notion." } }
                    button .main { "Add " (year) }
                }
            },
        ));
    }
    show(&app, &user, year, &q.next, None).await
}

async fn show(app: &App, user: &User, year: i64, next: &str, problem: Option<&str>) -> Res<Html<String>> {
    let from = app.previous(year).await?;
    let copies = app.find_copies(&from).await?;
    let original = app.notion_get(&format!("data_sources/{}", from.source)).await?;
    let link = s(&original["url"]).filter(|u| crate::tracker::web_link(u, true).is_ok());
    Ok(layout(
        user,
        &format!("{year} tracker"),
        "/admin/trackers",
        html! {
            h1 { "Set up the " (year) " tracker" }
            @if let Some(p) = problem { p .notice.bad role="alert" { (p) } }
            @for c in &copies {
                form .panel method="post" {
                    (csrf(user))
                    input type="hidden" name="source" value=(c.source);
                    input type="hidden" name="next" value=(next);
                    h2 { "Found “" (c.name) "”" }
                    p { "This will:" }
                    ul {
                        li { "Rename it to “" (renamed(&c.name, &from, year)) "”" }
                        @if !c.old.is_empty() { li { "Move the " (c.old.len()) " rows copied from " (from.name) " to Notion's trash. The originals aren't touched." } }
                        @if c.kept > 0 { li { "Leave " (c.kept) @if c.kept == 1 { " other row alone" } @else { " other rows alone" } } }
                        li { "Use it for everything starting in " (year) }
                    }
                    p .soft { "Clearing a full year of rows can take a minute. Keep this page open." }
                    div .actions { button .main { "Set up " (year) } }
                }
            }
            div .panel {
                h2 { @if copies.is_empty() { "First, copy last year's tracker" } @else { "Not the right one?" } }
                ol {
                    li { "Open " @if let Some(u) = &link { a href=(u) target="_blank" rel="noopener noreferrer" { (from.name) " ↗" } } @else { (from.name) } " in Notion." }
                    li { "Open the ••• menu at the top right and choose " strong { "Duplicate" } ". This keeps every view exactly as it is." }
                    li { "In the copy, open ••• again, then " strong { "Connections" } ", and add the connection this app uses." }
                    li { "Come back here and check again." }
                }
                p { a .button href="" { "Check again" } }
                p .soft { "Notion won't let apps copy views like the grouped galleries, which is why this step is by hand. Two other things only you can do in Notion: share the new page to the web, and update any card colors that use a fixed date." }
            }
        },
    ))
}

pub fn renamed(name: &str, from: &Tracker, year: i64) -> String {
    // Notion adds "(1)" to the name of a copy.
    let base = name.trim();
    let base = base.strip_suffix(')').and_then(|b| b.rsplit_once(" (")).filter(|(_, n)| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())).map_or(base, |(b, _)| b);
    let (old, new) = (from.year.to_string(), year.to_string());
    if base.contains(&old) {
        base.replace(&old, &new)
    } else if base.contains(&new) {
        base.into()
    } else {
        format!("{new} {base}")
    }
}

pub async fn change(State(app): State<Arc<App>>, Path(year): Path<i64>, s: Submitted) -> Result<Redirect, axum::response::Response> {
    use axum::response::IntoResponse;
    let next = s.form.get("next").to_string();
    if app.own() {
        app.add_year(&s.user, year).await.map_err(IntoResponse::into_response)?;
        return Ok(Redirect::to(if next.is_empty() { "/admin/trackers" } else { crate::auth::safe_next(&next) }));
    }
    match set_up(&app, &s.user, year, s.form.get("source")).await {
        Ok(()) => Ok(Redirect::to(if next.is_empty() { "/admin/trackers" } else { crate::auth::safe_next(&next) })),
        Err(f) => {
            f.log();
            Err(match show(&app, &s.user, year, &next, Some(&f.message)).await {
                Ok(p) => p.into_response(),
                Err(e) => e.into_response(),
            })
        }
    }
}

pub async fn set_up(app: &Arc<App>, user: &User, year: i64, source: &str) -> Res<()> {
    let from = app.previous(year).await?;
    // Worked out afresh rather than trusted from the form, so only a genuine copy can ever be cleared.
    let copy = app.find_copies(&from).await?.into_iter().find(|c| c.source == source).ok_or_else(|| Fail::bad("That copy is no longer there. Check again."))?;
    let name = renamed(&copy.name, &from, year);
    let count = copy.old.len();
    let mut rows = copy.old.into_iter();
    loop {
        // A few at a time: quick enough to wait for, and within Notion's request limit.
        let mut batch = tokio::task::JoinSet::new();
        for r in rows.by_ref().take(3) {
            let app = app.clone();
            batch.spawn(async move { app.notion_patch(&format!("pages/{}", r.page_id), &json!({"in_trash": true})).await });
        }
        if batch.is_empty() {
            break;
        }
        while let Some(done) = batch.join_next().await {
            // Stopping early is safe: checking again picks up whatever is left.
            done.map_err(|e| Fail::new(500, "Clearing the copied rows was interrupted. Try again to finish.").detail(e))??;
        }
    }
    let title = json!([{"type": "text", "text": {"content": name}}]);
    app.notion_patch(&format!("databases/{}", copy.database), &json!({"title": title})).await?;
    app.rows.lock().await.remove(source);
    connect(app, user, &name, source, year).await?;
    app.record(&user.name, &format!("Set up {name}, clearing {count} copied rows")).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(page: &str, title: &str, created: &str) -> Row {
        let mut r = crate::notion::row(&json!({}));
        (r.page_id, r.title, r.created) = (page.into(), title.into(), created.into());
        r
    }

    #[test]
    fn only_copied_rows_are_cleared() {
        let made = time("2026-12-18T14:39:00.000Z").unwrap();
        let originals = [row("a", "The Pitt", "2025-01-01T00:00:00.000Z")];
        assert!(is_copied(&row("b", "The Pitt", "2026-12-18T14:40:00.000Z"), made, &originals));
        assert!(!is_copied(&row("b", "The Pitt", "2026-12-18T18:40:00.000Z"), made, &originals), "added later by hand");
        assert!(!is_copied(&row("b", "New Show", "2026-12-18T14:40:00.000Z"), made, &originals), "not in the original");
        assert!(!is_copied(&row("a", "The Pitt", "2026-12-18T14:40:00.000Z"), made, &originals), "is the original");
        assert!(!is_copied(&row("b", "The Pitt", ""), made, &originals), "unknown age");
    }

    #[test]
    fn names_move_to_the_new_year() {
        let t = Tracker { id: String::new(), name: String::new(), year: 2026, main: true, source: String::new() };
        assert_eq!(renamed("2026 TV Shows & Movies (1)", &t, 2027), "2027 TV Shows & Movies");
        assert_eq!(renamed("2027 TV Shows & Movies", &t, 2027), "2027 TV Shows & Movies");
        assert_eq!(renamed("Showtracker", &t, 2027), "2027 Showtracker");
    }
}
