//! Arranging the views, the title page and the fields, by dragging.
//!
//! The pages here are ordinary forms: what is on screen, in the order it is on screen, is what gets
//! sent. The script only moves, adds and removes rows, so everything is still checked here.

use crate::{
    App,
    auth::{Editor, Fields, Submitted, User},
    board, crypto,
    db::text,
    error::{Fail, Res},
    model::{Entry, Tag},
    pages::{csrf, page},
    store::{Column, FACTS, FROM_TMDB, Kept},
    tracker::Content,
    vals,
    view::{Filter, Shown, Sort, View, normal_width},
};
use axum::{
    extract::{Path, State},
    response::{Html, IntoResponse, Redirect, Response},
};
use maud::{Html as Markup, html};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use utoipa::ToSchema;

type AppState = State<Arc<App>>;

/// One thing on a title's page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Piece {
    /// A field's name, or one of `@artwork`, `@title`, `@videos`, `@episodes`, `@notes`, `@heading` and `@line`.
    pub what: String,
    /// `row` puts a field in the list of details. `section` gives it a heading and the full width.
    #[serde(default)]
    pub look: String,
    /// The words of a heading.
    #[serde(default)]
    pub text: String,
}

impl Piece {
    pub fn is_row(&self) -> bool {
        !self.what.starts_with('@') && self.look != "section"
    }
}

fn piece(what: &str) -> Piece {
    Piece { what: what.into(), look: if what.starts_with('@') { "" } else { "row" }.into(), text: String::new() }
}

/// Things that go on a page besides fields.
const PARTS: [(&str, &str); 7] = [
    ("@artwork", "Artwork"),
    ("@title", "Title"),
    ("@videos", "Trailers"),
    ("@episodes", "Episode list"),
    ("@notes", "Notes from Notion"),
    ("@heading", "Heading"),
    ("@line", "Dividing line"),
];

/// The page as it looked while it was read from Notion: every field that has a value, then the videos.
pub fn plain(e: &Entry) -> Vec<Piece> {
    let mut out = vec![piece("@artwork"), piece("@title")];
    out.extend(e.cells.iter().filter(|(n, _)| n != "Title").map(|(n, _)| piece(n)));
    // Keeps the pencil for the details on a page that has none yet.
    if out.len() == 2 {
        out.push(piece("Category"));
    }
    out.push(piece("@videos"));
    out
}

pub fn first_template() -> Vec<Piece> {
    let mut out: Vec<Piece> = ["@artwork", "@title"].map(piece).into();
    out.extend(
        [
            "Category",
            "Studio/Platform",
            "Season",
            "Status",
            "Air Dates",
            "Next Episode",
            "Week Day",
            "Initial Episode Release",
            "Total Episodes",
            "Runtime",
            "Age Rating",
            "Digital Release",
            "Quarter",
            "Year",
            "Genre",
            "Logline",
            "Podcast",
            "Coverage",
            "Created By",
            "Directed By",
            "Cast",
            "Film Collection",
            "IMDb",
            "Wikipedia",
            "Trailer",
        ]
        .map(piece),
    );
    out.extend(["Story Synopsis", "Production Notes"].map(|n| Piece { look: "section".into(), ..piece(n) }));
    out.extend(["@videos", "@notes", "@episodes"].map(piece));
    out
}

impl App {
    pub async fn template(&self) -> Res<Vec<Piece>> {
        let r = self.db().row("SELECT setup FROM title_views WHERE kind = 'page'", &[]).await?;
        let saved: Option<Vec<Piece>> = r.and_then(|r| serde_json::from_str(&text(&r, "setup")).ok());
        Ok(saved.filter(|p| !p.is_empty()).unwrap_or_else(first_template))
    }

    pub async fn save_template(&self, by: &User, pieces: &[Piece]) -> Res<()> {
        let columns = self.columns().await?;
        let mut seen = vec![];
        for p in pieces {
            let known = PARTS.iter().any(|(k, _)| *k == p.what) || columns.iter().any(|c| c.name == p.what && c.kind != "title");
            if !known || p.text.chars().count() > 100 || !matches!(p.look.as_str(), "" | "row" | "section") {
                return Err(Fail::bad(format!("“{}” can't go on the page.", p.what.chars().take(60).collect::<String>())));
            }
            if !matches!(p.what.as_str(), "@heading" | "@line") && seen.contains(&&p.what) {
                return Err(Fail::bad(format!("“{}” is on the page twice.", p.what)));
            }
            seen.push(&p.what);
        }
        if !seen.iter().any(|w| *w == "@title") {
            return Err(Fail::bad("The page needs its title."));
        }
        let setup = crate::db::json(pieces);
        self.db()
            .replace(
                "DELETE FROM title_views WHERE kind = 'page'",
                "INSERT INTO title_views (id, name, kind, place, setup) VALUES (?, '', 'page', 0, ?)",
                &[vals![crypto::id(), setup].to_vec()],
            )
            .await?;
        self.record(&by.name, "Changed the layout of the title page").await;
        Ok(())
    }

    /// Checks a view and tidies away anything that no longer means something.
    pub async fn check_view(&self, mut v: View) -> Res<View> {
        let columns = self.columns().await?;
        let find = |n: &str| columns.iter().find(|c| c.name == n);
        v.name = v.name.trim().chars().take(60).collect();
        if v.name.is_empty() {
            return Err(Fail::bad("Please give the view a name."));
        }
        if !matches!(v.kind.as_str(), "gallery" | "table" | "timeline") {
            return Err(Fail::bad("A view is a gallery, a table or a timeline."));
        }
        let mut seen: Vec<String> = vec![];
        v.fields.retain(|f| {
            find(&f.name).is_some() && !seen.contains(&f.name) && {
                seen.push(f.name.clone());
                true
            }
        });
        // Every title is reached through its name, so that can't be left out.
        if !seen.iter().any(|n| n == "Title") {
            v.fields.insert(0, Shown { name: "Title".into(), label: "Title".into(), width: 280, wrap: false });
        }
        for f in &mut v.fields {
            f.width = f.width.clamp(60, 600);
        }
        v.group_by = v.group_by.filter(|g| find(g).is_some_and(|c| matches!(c.kind.as_str(), "select" | "multi_select" | "fact")));
        v.filters.retain(|f| find(&f.field).is_some() && !f.is.is_empty());
        v.sorts.retain(|s| find(&s.field).is_some());
        v.date = v.date.filter(|d| find(d).is_some_and(|c| c.kind == "date")).or_else(|| Some("Air Dates".into()));
        Ok(v)
    }

    /// Adds a view, or replaces the one with the same ID.
    pub async fn keep_view(&self, by: &User, v: View) -> Res<View> {
        let _only = self.editing.lock().await;
        let mut v = self.check_view(v).await?;
        let mut all = self.own_views().await?;
        if v.id.is_empty() {
            v.id = crypto::id();
        }
        let what = match all.iter_mut().find(|o| o.id == v.id) {
            Some(o) => {
                *o = v.clone();
                "Changed"
            }
            None => {
                all.push(v.clone());
                "Added"
            }
        };
        self.save_views(&all).await?;
        self.record(&by.name, &format!("{what} the view “{}”", v.name)).await;
        Ok(v)
    }

    pub async fn drop_view(&self, by: &User, id: &str) -> Res<bool> {
        let _only = self.editing.lock().await;
        let mut all = self.own_views().await?;
        let Some(at) = all.iter().position(|v| v.id == id) else { return Ok(false) };
        if all.len() == 1 {
            return Err(Fail::bad("There has to be at least one view."));
        }
        let gone = all.remove(at);
        self.save_views(&all).await?;
        self.record(&by.name, &format!("Deleted the view “{}”", gone.name)).await;
        Ok(true)
    }

    /// Saves the whole list of fields. `renamed` says what each existing option was called, by field,
    /// so titles that use one follow along. An option that is gone is taken off every title.
    pub async fn change_fields(&self, by: &User, columns: Vec<Column>, renamed: &HashMap<String, HashMap<String, String>>) -> Res<()> {
        let _only = self.editing.lock().await;
        let before = self.columns().await?;
        let mut names: Vec<&str> = vec![];
        for c in &columns {
            let was = before.iter().find(|b| b.name == c.name);
            if c.label.trim().is_empty() || c.label.chars().count() > 60 || c.name.chars().count() > 60 || c.name.starts_with('@') || c.name.contains([':', '\n']) {
                return Err(Fail::bad("Every field needs a name of at most 60 characters, without a colon."));
            }
            if names.contains(&c.name.as_str()) {
                return Err(Fail::bad(format!("There's already a field called “{}”.", c.name)));
            }
            names.push(&c.name);
            // Text and options are stored differently, so an existing field keeps its type.
            if was.is_some_and(|w| w.kind != c.kind) || (was.is_none() && !KINDS.iter().any(|(k, _)| *k == c.kind)) {
                return Err(Fail::bad(format!("“{}” can't have that type.", c.label)));
            }
            let mut seen: Vec<&str> = vec![];
            for o in &c.options {
                if o.name.trim().is_empty() || o.name.chars().count() > 100 || o.name.contains(',') || seen.contains(&o.name.as_str()) || !COLORS.contains(&o.color.as_str()) {
                    return Err(Fail::bad(format!("“{}” has an option that is empty, repeated, too long or has a comma in it.", c.label)));
                }
                seen.push(&o.name);
            }
        }
        if let Some(gone) = before.iter().find(|b| built_in(&b.name) && !names.contains(&b.name.as_str())) {
            return Err(Fail::bad(format!("“{}” is needed by the app, so it can't be deleted. Take it off the views and the title page instead.", gone.label)));
        }

        // Titles first: if this stops half way, the old options are all still there to be used.
        let touched: Vec<&Column> = columns.iter().filter(|c| matches!(c.kind.as_str(), "select" | "multi_select")).collect();
        let now_called = |c: &Column, v: &str| -> Option<String> {
            let name = renamed.get(&c.name).and_then(|r| r.get(v)).cloned().unwrap_or_else(|| v.to_string());
            c.options.iter().any(|o| o.name == name).then_some(name)
        };
        let mut all = self.all_titles().await?;
        all.extend(self.trash().await?);
        for t in &mut all {
            let old = t.data.clone();
            t.data.retain(|k, _| names.contains(&k.as_str()));
            for c in &touched {
                let new = match t.data.get(&c.name) {
                    Some(Kept::Plain(Content::One(v))) => Content::One(now_called(c, v).unwrap_or_default()),
                    Some(Kept::Plain(Content::Many(v))) => Content::Many(v.iter().filter_map(|v| now_called(c, v)).collect()),
                    _ => continue,
                };
                t.set(&c.name, &new);
            }
            if t.data != old {
                self.save_title(t).await?;
            }
        }
        // Filters name options too.
        let mut views = self.own_views().await?;
        for f in views.iter_mut().flat_map(|v| &mut v.filters) {
            if let Some(c) = touched.iter().find(|c| c.name == f.field) {
                f.is = f.is.iter().filter_map(|v| if v.is_empty() { Some(String::new()) } else { now_called(c, v) }).collect();
            }
        }
        {
            // Adding a title doesn't wait for this, and may have needed a choice of its own in the meantime.
            let _only = self.choices.lock().await;
            let mut latest = columns.clone();
            for now in self.columns().await? {
                let (Some(was), Some(c)) = (before.iter().find(|b| b.name == now.name), latest.iter_mut().find(|c| c.name == now.name)) else { continue };
                let newer: Vec<Tag> = now.options.into_iter().filter(|o| !was.options.iter().chain(&c.options).any(|x| x.name == o.name)).collect();
                c.options.extend(newer);
            }
            self.save_columns(&latest).await?;
        }
        let mut kept = vec![];
        for v in views {
            kept.push(self.check_view(v).await?);
        }
        self.save_views(&kept).await?;
        let mut page = self.template().await?;
        let size = page.len();
        page.retain(|p| p.what.starts_with('@') || names.contains(&p.what.as_str()));
        if page.len() != size {
            self.save_template(by, &page).await?;
        }
        self.record(&by.name, "Changed the fields").await;
        Ok(())
    }
}

/// Fields the app itself reads or fills in.
pub fn built_in(name: &str) -> bool {
    FROM_TMDB.contains(&name) || FACTS.contains(&name)
}

pub const COLORS: [&str; 10] = ["default", "gray", "brown", "orange", "yellow", "green", "blue", "purple", "pink", "red"];

/// The kinds of field a person can add.
const KINDS: [(&str, &str); 7] = [
    ("rich_text", "Text"),
    ("select", "One choice from a list"),
    ("multi_select", "Several choices from a list"),
    ("date", "Date"),
    ("url", "Link"),
    ("number", "Number"),
    ("checkbox", "Yes or no"),
];

/// Where a field's value comes from, for choosing between them.
fn origin(c: &Column) -> &'static str {
    match () {
        _ if c.kind == "fact" => "TMDB, kept up to date",
        _ if c.name == "Air Time" => "TVmaze, editable",
        _ if FROM_TMDB.contains(&c.name.as_str()) => "TMDB, editable",
        _ => "Editors",
    }
}

// ---- Pieces every editor is built from ----

fn grip() -> Markup {
    html! { span .grip title="Drag to move" aria-hidden="true" { svg viewBox="0 0 12 20" width="12" height="20" { @for y in [4, 10, 16] { circle cx="3" cy=(y) r="1.5" {} circle cx="9" cy=(y) r="1.5" {} } } } }
}

/// Moving with the keyboard, and removing. Dragging alone would shut some people out.
fn handles(removable: bool) -> Markup {
    html! {
        span .handles {
            button .quiet type="button" data-up title="Move up" aria-label="Move up" { "↑" }
            button .quiet type="button" data-down title="Move down" aria-label="Move down" { "↓" }
            @if removable { button .quiet type="button" data-remove title="Take it off" aria-label="Take it off" { "✕" } }
        }
    }
}

/// The line between two rows, with the button for adding something there.
fn between() -> Markup {
    html! { button .between type="button" data-add aria-label="Add something here" title="Add something here" { span { "+" } } }
}

fn script_needed() -> Markup {
    html! { noscript { p .notice.bad { "Rearranging needs JavaScript, which is turned off in this browser." } } }
}

/// A name, where its value comes from, and the row it adds.
type Choice = (String, String, Markup);

/// The window for choosing what to add. Each choice holds the row it adds.
fn picker(groups: &[(&'static str, Vec<Choice>)]) -> Markup {
    html! {
        dialog #picker aria-label="Add something" {
            div .picker {
                input type="search" placeholder="Find a field" aria-label="Find a field" data-find;
                @for (name, list) in groups {
                    section { h3 { (name) } @for (label, from, row) in list { button type="button" data-pick=(label) { span { (label) } small { (from) } template { (row) } } } }
                }
                button .quiet type="button" data-close { "Cancel" }
            }
        }
    }
}

fn field_groups(columns: &[Column], row: impl Fn(&Column) -> Markup) -> Vec<(&'static str, Vec<Choice>)> {
    let some = |want: &dyn Fn(&Column) -> bool| columns.iter().filter(|c| want(c)).map(|c| (c.label.clone(), origin(c).to_string(), row(c))).collect::<Vec<_>>();
    vec![
        ("Filled in from TMDB", some(&|c| c.kind != "fact" && FROM_TMDB.contains(&c.name.as_str()))),
        ("More from TMDB", some(&|c| c.kind == "fact")),
        ("Filled in by editors", some(&|c| c.kind != "fact" && !FROM_TMDB.contains(&c.name.as_str()))),
    ]
}

fn tabs(here: &str) -> Markup {
    html! {
        div .views role="group" aria-label="What to arrange" {
            @for (to, name) in [("/admin/layout", "Views"), ("/admin/layout/page", "Title page"), ("/admin/layout/fields", "Fields")] { a href=(to) aria-current=[(to == here).then_some("page")] { (name) } }
        }
    }
}

// ---- Views ----

pub async fn views(State(app): AppState, Editor(user): Editor) -> Res<Html<String>> {
    app.only_here()?;
    let views = app.own_views().await?;
    Ok(page(
        &user,
        "Layout",
        "/admin/layout",
        html! {
            h1 { "Layout" }
            (tabs("/admin/layout"))
            (script_needed())
            p .soft { "The tabs on Browse, in this order. The first one opens by default. Changes apply to every year." }
            form method="post" {
                (csrf(&user))
                ol .drag.panel data-drag {
                    @for v in &views {
                        li .item {
                            (grip())
                            input type="hidden" name="view" value=(v.id);
                            span .what { strong { a href={ "/admin/layout/view/" (v.id) } { (v.name) } } small { (v.kind) " · " (v.fields.len()) " fields" @if let Some(g) = &v.group_by { " · grouped by " (g) } } }
                            a .button href={ "/admin/layout/view/" (v.id) } { "Edit" }
                            (handles(false))
                        }
                    }
                }
                div .actions { button .main name="do" value="order" { "Save this order" } }
            }
            form .inline.panel method="post" {
                (csrf(&user))
                label .field { span { "New view" } input name="name" required maxlength="60" placeholder="Name"; }
                label .field.short { span { "Shown as" } select name="kind" { option value="gallery" { "Gallery" } option value="table" { "Table" } option value="timeline" { "Timeline" } } }
                button name="do" value="add" { "Add view" }
            }
        },
    ))
}

pub async fn change_views(State(app): AppState, s: Submitted) -> Res<Redirect> {
    app.only_here()?;
    if s.form.get("do") == "add" {
        let v = app.keep_view(&s.user, View { id: String::new(), ..View::new(s.form.get("name"), s.form.get("kind"), &["Title", "Air Dates", "Season", "Logline"]) }).await?;
        return Ok(Redirect::to(&format!("/admin/layout/view/{}", v.id)));
    }
    let order: Vec<&str> = s.form.0.iter().filter(|(k, _)| k == "view").map(|(_, v)| v.as_str()).collect();
    app.order_views(&s.user, &order).await?;
    Ok(Redirect::to("/admin/layout"))
}

impl App {
    /// Puts the named views first, in this order. Any others follow, so one added in the meantime isn't lost.
    pub async fn order_views(&self, by: &User, order: &[&str]) -> Res<()> {
        let _only = self.editing.lock().await;
        let mut all = self.own_views().await?;
        all.sort_by_key(|v| order.iter().position(|o| *o == v.id).unwrap_or(order.len()));
        self.save_views(&all).await?;
        self.record(&by.name, "Reordered the views").await;
        Ok(())
    }
}

fn view_row(name: &str, label: &str, from: &str, f: Option<&Shown>) -> Markup {
    html! {
        li .item {
            (grip())
            input type="hidden" name="field" value=(name);
            span .what { strong { (label) } small { (from) } }
            label .mini.for-table { span { "Width" } input type="number" name="width" min="60" max="600" step="10" value=(f.map_or(normal_width(), |f| f.width)); }
            label .mini.for-table { span { "Long text" } select name="wrap" { option value="no" { "Cut short" } option value="yes" selected[f.is_some_and(|f| f.wrap)] { "In full" } } }
            @if name != "Title" { (handles(true)) } @else { (handles(false)) }
            (between())
        }
    }
}

fn filter_row(columns: &[Column], f: &Filter) -> Markup {
    let c = columns.iter().find(|c| c.name == f.field);
    html! {
        fieldset .item.filter {
            legend { (c.map_or(f.field.as_str(), |c| c.label.as_str())) }
            input type="hidden" name="filter" value=(f.field);
            select name="filter-not" aria-label="Keep or leave out" { option value="no" { "is any of" } option value="yes" selected[f.not] { "is none of" } }
            div .chips {
                @if let Some(c) = c { @for o in &c.options { label { input type="checkbox" name="filter-is" value=(o.name) checked[f.is.contains(&o.name)]; span { (o.name) } } } }
                label { input type="checkbox" name="filter-is" value="" checked[f.is.iter().any(String::is_empty)]; span { "Blank" } }
            }
            button .quiet type="button" data-remove { "Remove this filter" }
        }
    }
}

fn sort_row(columns: &[Column], s: &Sort) -> Markup {
    html! {
        div .item.sort {
            select name="sort" aria-label="Sort by" { @for c in columns { option value=(c.name) selected[c.name == s.field] { (c.label) } } }
            select name="sort-down" aria-label="Direction" { option value="no" { "First to last" } option value="yes" selected[s.descending] { "Last to first" } }
            button .quiet type="button" data-remove aria-label="Remove this" { "✕" }
        }
    }
}

pub async fn view(State(app): AppState, Editor(user): Editor, Path(id): Path<String>) -> Res<Response> {
    app.only_here()?;
    let v = app.own_views().await?.into_iter().find(|v| v.id == id).ok_or_else(|| Fail::new(404, "There is no such view."))?;
    let columns = app.columns().await?;
    let label = |n: &str| columns.iter().find(|c| c.name == n).map_or(n.to_string(), |c| c.label.clone());
    let from = |n: &str| columns.iter().find(|c| c.name == n).map_or("", origin);
    let choices: Vec<&Column> = columns.iter().filter(|c| matches!(c.kind.as_str(), "select" | "multi_select")).collect();
    let page = page(
        &user,
        &v.name,
        "/admin/layout",
        html! {
            p .crumb { a href="/admin/layout" { "← All views" } " · " a href={ "/?v=" (v.id) } { "See it on Browse" } }
            h1 { (v.name) }
            (script_needed())
            form .editor method="post" data-preview={ "/admin/layout/view/" (v.id) "/preview" } {
                (csrf(&user))
                div .controls {
                    section .panel {
                        div .pair {
                            label .field { span { "Name" } input name="name" value=(v.name) required maxlength="60"; }
                            label .field { span { "Shown as" } select name="kind" data-kind { @for (k, n) in [("gallery", "Gallery"), ("table", "Table"), ("timeline", "Timeline")] { option value=(k) selected[v.kind == k] { (n) } } } }
                        }
                        div .pair {
                            label .field { span { "Grouped by" } select name="group" {
                                option value="" { "Nothing" }
                                @for c in &choices { option value=(c.name) selected[v.group_by.as_ref() == Some(&c.name)] { (c.label) } }
                            } }
                            label .field { span { "Group order" } select name="reversed" { option value="no" { "As listed" } option value="yes" selected[v.groups_reversed] { "Reversed" } } }
                        }
                        div .pair {
                            label .field.not-table { span { "Artwork" } select name="cover" { option value="yes" { "Shown" } option value="no" selected[!v.cover] { "Hidden" } } }
                            label .field { span { "Details when pointing at a title" } select name="details" { option value="yes" { "Shown" } option value="no" selected[!v.opens_details()] { "Hidden" } } }
                        }
                    }
                    section .panel {
                        h2 { "Fields" }
                        p .soft { "Drag to rearrange, or use + to add one between two others. A title's blank fields don't take up space on cards." }
                        ol .drag data-drag data-adds {
                            @for f in &v.fields { (view_row(&f.name, &label(&f.name), from(&f.name), Some(f))) }
                        }
                    }
                    section .panel {
                        h2 { "Which titles" }
                        div data-into="filter" { @for f in &v.filters { (filter_row(&columns, f)) } }
                        div .inline {
                            select data-choice="filter" aria-label="Field to filter by" { @for c in &choices { option value=(c.name) { (c.label) } } }
                            button type="button" data-new="filter" { "Add a filter" }
                        }
                        @for c in &choices { template data-for="filter" data-name=(c.name) { (filter_row(&columns, &Filter { field: c.name.clone(), is: vec![], not: false })) } }
                    }
                    section .panel {
                        h2 { "Order" }
                        div data-into="sort" { @for s in &v.sorts { (sort_row(&columns, s)) } }
                        button type="button" data-new="sort" { "Add another" }
                        template data-for="sort" { (sort_row(&columns, &Sort { field: "Title".into(), descending: false })) }
                    }
                    div .actions { button .main name="do" value="save" { "Save" } a .button href={ "/?v=" (v.id) } { "Cancel" } }
                }
                section .sample { h2 { "Preview" } div #preview aria-live="polite" { p .soft { "Loading…" } } }
            }
            (picker(&field_groups(&columns, |c| view_row(&c.name, &c.label, origin(c), Some(&Shown { name: c.name.clone(), label: String::new(), width: normal_width(), wrap: false })))))
            form method="post" .danger { (csrf(&user)) details { summary { "Delete this view" } p .soft { "Only the view goes. Its titles stay." } button name="do" value="delete" { "Delete “" (v.name) "”" } } }
        },
    );
    crate::draw::with_all_artwork(&app, page).await
}

/// Reads a view back from the form. Names that belong together arrive one after another, in the order on screen.
fn read_view(f: &Fields, id: &str) -> View {
    let mut v = View::new(f.get("name"), f.get("kind"), &[]);
    v.id = id.into();
    v.sorts.clear();
    v.group_by = Some(f.get("group").to_string()).filter(|g| !g.is_empty());
    v.groups_reversed = f.get("reversed") == "yes";
    v.cover = f.get("cover") != "no";
    v.details = Some(f.get("details") != "no");
    for (k, x) in &f.0 {
        match k.as_str() {
            "field" => v.fields.push(Shown { name: x.clone(), label: x.clone(), width: normal_width(), wrap: false }),
            "width" => {
                if let (Some(last), Ok(w)) = (v.fields.last_mut(), x.parse()) {
                    last.width = w
                }
            }
            "wrap" => {
                if let Some(last) = v.fields.last_mut() {
                    last.wrap = x == "yes"
                }
            }
            "filter" => v.filters.push(Filter { field: x.clone(), is: vec![], not: false }),
            "filter-not" => {
                if let Some(last) = v.filters.last_mut() {
                    last.not = x == "yes"
                }
            }
            "filter-is" => {
                if let Some(last) = v.filters.last_mut() {
                    last.is.push(x.clone())
                }
            }
            "sort" => v.sorts.push(Sort { field: x.clone(), descending: false }),
            "sort-down" => {
                if let Some(last) = v.sorts.last_mut() {
                    last.descending = x == "yes"
                }
            }
            _ => {}
        }
    }
    v
}

pub async fn change_view(State(app): AppState, Path(id): Path<String>, s: Submitted) -> Res<Redirect> {
    app.only_here()?;
    if s.form.get("do") == "delete" {
        app.drop_view(&s.user, &id).await?;
        return Ok(Redirect::to("/admin/layout"));
    }
    if !app.own_views().await?.iter().any(|v| v.id == id) {
        return Err(Fail::new(404, "There is no such view."));
    }
    app.keep_view(&s.user, read_view(&s.form, &id)).await?;
    Ok(Redirect::to(&format!("/?v={id}")))
}

pub async fn preview_view(State(app): AppState, Path(id): Path<String>, s: Submitted) -> Res<Response> {
    app.only_here()?;
    let mut v = app.check_view(read_view(&s.form, &id)).await?;
    let columns = app.columns().await?;
    for f in &mut v.fields {
        f.label = columns.iter().find(|c| c.name == f.name).map_or(f.name.clone(), |c| c.label.clone());
    }
    board::sample_view(&app, &v).await
}

// ---- The title page ----

fn page_row(p: &Piece, label: &str, from: &str) -> Markup {
    let field = !p.what.starts_with('@');
    html! {
        li .item {
            (grip())
            input type="hidden" name="piece" value=(p.what);
            @if p.what == "@heading" { span .what { input name="text" value=(p.text) maxlength="100" placeholder="Heading" aria-label="Heading"; } }
            @else { span .what { strong { (label) } small { (from) } } }
            @if field { label .mini { span { "Shown as" } select name="look" { option value="row" { "A row" } option value="section" selected[p.look == "section"] { "Its own section" } } } }
            (handles(p.what != "@title"))
            (between())
        }
    }
}

pub async fn title_page(State(app): AppState, Editor(user): Editor) -> Res<Response> {
    app.only_here()?;
    let columns = app.columns().await?;
    let known = |w: &str| {
        PARTS.iter().find(|(k, _)| *k == w).map(|(_, n)| (n.to_string(), "Part of the page")).or_else(|| columns.iter().find(|c| c.name == w).map(|c| (c.label.clone(), origin(c))))
    };
    let mut groups = field_groups(&columns, |c| page_row(&Piece { look: if c.kind == "rich_text" { "section" } else { "row" }.into(), ..piece(&c.name) }, &c.label, origin(c)));
    for g in &mut groups {
        g.1.retain(|(l, ..)| l != "Title");
    }
    let parts = PARTS.iter().filter(|(k, _)| *k != "@title").map(|(k, n)| (n.to_string(), "Part of the page".to_string(), page_row(&piece(k), n, "Part of the page"))).collect();
    groups.insert(0, ("Parts of the page", parts));
    let page = page(
        &user,
        "Title page",
        "/admin/layout",
        html! {
            h1 { "Layout" }
            (tabs("/admin/layout/page"))
            (script_needed())
            p .soft { "Every title's page follows this. A field that is blank for a title is left out of its page." }
            form .editor method="post" data-preview="/admin/layout/page/preview" {
                (csrf(&user))
                div .controls {
                    ol .drag.panel data-drag data-adds { @for p in app.template().await? { @if let Some((l, f)) = known(&p.what) { (page_row(&p, &l, f)) } } }
                    div .actions { button .main name="do" value="save" { "Save" } button name="do" value="reset" { "Start over" } }
                }
                section .sample { h2 { "Preview" } div #preview aria-live="polite" { p .soft { "Loading…" } } }
            }
            (picker(&groups))
        },
    );
    crate::draw::with_all_artwork(&app, page).await
}

fn read_page(f: &Fields) -> Vec<Piece> {
    let mut out: Vec<Piece> = vec![];
    for (k, x) in &f.0 {
        match (k.as_str(), out.last_mut()) {
            ("piece", _) => out.push(piece(x)),
            ("look", Some(last)) => last.look = x.clone(),
            ("text", Some(last)) => last.text = x.trim().into(),
            _ => {}
        }
    }
    out
}

pub async fn change_page(State(app): AppState, s: Submitted) -> Res<Redirect> {
    app.only_here()?;
    let pieces = if s.form.get("do") == "reset" { first_template() } else { read_page(&s.form) };
    app.save_template(&s.user, &pieces).await?;
    Ok(Redirect::to("/admin/layout/page"))
}

pub async fn preview_page(State(app): AppState, s: Submitted) -> Res<Response> {
    app.only_here()?;
    board::sample_page(&app, &read_page(&s.form)).await
}

// ---- Fields ----

fn option_row(o: &Tag, was: &str) -> Markup {
    html! {
        li .item.option {
            (grip())
            input type="hidden" name="was" value=(was);
            input name="option" value=(o.name) maxlength="100" aria-label="Choice" placeholder="Name";
            select name="color" aria-label="Color" { @for c in COLORS { option value=(c) selected[*c == *o.color] { (c) } } }
            (handles(true))
        }
    }
}

pub async fn fields(State(app): AppState, Editor(user): Editor) -> Res<Html<String>> {
    app.only_here()?;
    let columns = app.columns().await?;
    Ok(page(
        &user,
        "Fields",
        "/admin/layout",
        html! {
            h1 { "Layout" }
            (tabs("/admin/layout/fields"))
            (script_needed())
            p .soft { "Everything a title can hold. Where each one shows up is set on Views and Title page." }
            div .panel.list.kinds {
                @for c in &columns {
                    details {
                        summary {
                            strong { (c.label) }
                            small { (origin(c)) @if !c.options.is_empty() { " · " (c.options.len()) " choices" } }
                            @if !c.public { span .tag { "Hidden from visitors" } }
                        }
                        form method="post" {
                            (csrf(&user))
                            input type="hidden" name="field" value=(c.name);
                            div .pair {
                                label .field { span { "Name" } input name="label" value=(c.label) required maxlength="60"; @if c.label != c.name { em .hint { "Called “" (c.name) "” in the API." } } }
                                label .field { span { "Who sees it" } select name="public" { option value="yes" { "Everyone" } option value="no" selected[!c.public] { "Only people who sign in" } } }
                            }
                            @if matches!(c.kind.as_str(), "select" | "multi_select") {
                                p .soft { "Choices, in the order they are listed and grouped. Renaming one renames it on every title. Taking one off removes it from every title that has it." }
                                @for o in &c.options { input type="hidden" name="had" value=(o.name); }
                                ol .drag.options data-drag { @for o in &c.options { (option_row(o, &o.name)) } }
                                button type="button" data-new="option" { "Add a choice" }
                                template data-for="option" { (option_row(&Tag { name: String::new(), color: "default".into() }, "")) }
                            }
                            div .actions {
                                button .main name="do" value="save" { "Save" }
                                @if !built_in(&c.name) { details .away { summary { "Delete this field" } button name="do" value="delete" formnovalidate { "Delete it, with what every title has in it" } } }
                            }
                        }
                    }
                }
            }
            form .inline.panel method="post" {
                (csrf(&user))
                label .field { span { "New field" } input name="label" required maxlength="60" placeholder="Name"; }
                label .field.short { span { "Holds" } select name="kind" { @for (k, n) in KINDS { option value=(k) { (n) } } } }
                button name="do" value="add" { "Add field" }
            }
        },
    ))
}

/// Changes a field to what its form says. Answers with the choices that got a new name.
fn read_field(f: &Fields, c: &mut Column) -> HashMap<String, String> {
    c.label = f.get("label").into();
    c.public = f.get("public") != "no";
    let mut renamed = HashMap::new();
    if !matches!(c.kind.as_str(), "select" | "multi_select") {
        return renamed;
    }
    let (mut options, mut was, mut had): (Vec<Tag>, &str, Vec<&str>) = (vec![], "", vec![]);
    for (k, x) in &f.0 {
        match (k.as_str(), options.last_mut()) {
            ("had", _) => had.push(x),
            ("was", _) => was = x,
            ("option", _) => {
                options.push(Tag { name: x.trim().into(), color: "default".into() });
                if !was.is_empty() {
                    renamed.insert(was.to_string(), x.trim().to_string());
                }
            }
            ("color", Some(o)) => o.color = x.clone(),
            _ => {}
        }
    }
    // A new choice left empty was probably added by mistake.
    options.retain(|o| !o.name.is_empty());
    // A choice the form never listed was added while it was open. Dropping it would take it off the title it was added for.
    let newer: Vec<Tag> = c.options.iter().filter(|o| !had.contains(&o.name.as_str()) && !options.iter().any(|n| n.name == o.name)).cloned().collect();
    options.extend(newer);
    c.options = options;
    renamed
}

pub async fn change_field(State(app): AppState, s: Submitted) -> Res<Redirect> {
    app.only_here()?;
    let f = &s.form;
    let mut columns = app.columns().await?;
    let mut renamed = HashMap::new();
    match f.get("do") {
        "add" => columns.push(Column::new(f.get("label"), f.get("kind"))),
        "delete" => columns.retain(|c| c.name != f.get("field")),
        _ => {
            let c = columns.iter_mut().find(|c| c.name == f.get("field")).ok_or_else(|| Fail::new(404, "There is no such field."))?;
            renamed.insert(c.name.clone(), read_field(f, c));
        }
    }
    app.change_fields(&s.user, columns, &renamed).await?;
    Ok(Redirect::to("/admin/layout/fields"))
}

/// Answers a preview that can't be drawn with the reason, in place of the preview.
pub async fn explained(r: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let wants = r.uri().path().ends_with("/preview");
    let out = next.run(r).await;
    if wants && out.status().is_client_error() {
        (out.status(), Html(html! { p .notice { "This can't be shown yet. Saving will say what's missing." } }.into_string())).into_response()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(list: &[(&str, &str)]) -> Fields {
        Fields(list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    #[test]
    fn a_view_is_read_in_the_order_on_screen() {
        let v = read_view(
            &form(&[
                ("name", "Mine"),
                ("kind", "table"),
                ("group", "Quarter"),
                ("field", "Title"),
                ("width", "300"),
                ("wrap", "no"),
                ("field", "Cast"),
                ("width", "150"),
                ("wrap", "yes"),
                ("filter", "Category"),
                ("filter-not", "yes"),
                ("filter-is", "Movie"),
                ("filter-is", ""),
                ("sort", "Title"),
                ("sort-down", "yes"),
            ]),
            "id",
        );
        assert_eq!(v.fields.iter().map(|f| (f.name.as_str(), f.width, f.wrap)).collect::<Vec<_>>(), [("Title", 300, false), ("Cast", 150, true)]);
        assert_eq!((v.filters[0].is.clone(), v.filters[0].not), (vec!["Movie".to_string(), String::new()], true));
        assert!(v.sorts[0].descending && v.sorts.len() == 1);
    }

    #[test]
    fn choices_added_while_the_form_was_open_stay() {
        let tag = |n: &str| Tag { name: n.into(), color: "default".into() };
        let mut c = Column { options: vec![tag("Old"), tag("Dropped"), tag("New since")], ..Column::new("Coverage", "select") };
        let sent = form(&[
            ("label", "Coverage"),
            ("had", "Old"),
            ("had", "Dropped"),
            ("was", "Old"),
            ("option", "Renamed"),
            ("color", "blue"),
            ("was", ""),
            ("option", " "),
            ("color", "red"),
        ]);
        assert_eq!(read_field(&sent, &mut c), HashMap::from([("Old".to_string(), "Renamed".to_string())]));
        assert_eq!(c.options, [Tag { name: "Renamed".into(), color: "blue".into() }, tag("New since")]);
    }

    #[test]
    fn a_page_is_read_in_the_order_on_screen() {
        let p = read_page(&form(&[("csrf", "x"), ("piece", "@title"), ("piece", "Cast"), ("look", "section"), ("piece", "@heading"), ("text", " More ")]));
        assert_eq!(p[1], Piece { what: "Cast".into(), look: "section".into(), text: String::new() });
        assert_eq!(p[2].text, "More");
        assert!(!p[1].is_row() && !p[0].is_row());
    }
}
