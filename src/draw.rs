//! Draws titles as cards, tables and timelines. Everything goes through maud, which escapes every value.

use crate::{
    App, Outside,
    blocks::{Block, player},
    brand,
    dates::{dated, day, eastern, long, today, week_start},
    error::Res,
    model::{Cell, Entry, Icon, Run, Tag},
    tracker::{origin, web_link},
    view::{Group, View, words},
};
use axum::response::{Html, IntoResponse, Response};
use jiff::civil::{Date, Weekday};
use maud::{Html as Markup, html};
use std::{
    collections::{BTreeSet, HashSet},
    time::Duration,
};

/// Collects where a page's pictures come from, because the browser is told to refuse all others.
#[derive(Default)]
pub struct Hosts(BTreeSet<String>);

impl Hosts {
    /// The picture's address if it can be shown, noting its host.
    pub fn allow(&mut self, link: &str) -> Option<String> {
        if crate::pictures::id_in(link).is_some() {
            return Some(link.into());
        }
        self.0.insert(origin(link)?);
        // TMDB offers smaller copies, which are plenty here.
        Some(link.replace("https://image.tmdb.org/t/p/original/", "https://image.tmdb.org/t/p/w780/"))
    }

    /// Allows pictures from a site whose address isn't in the title's own data.
    pub fn also(&mut self, origin: &str) {
        self.0.insert(origin.into());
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
pub fn cell(c: &Cell, links: bool) -> Markup {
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

pub fn icon(e: &Entry, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
    let link = icon_link(e, have, hosts);
    html! {
        @if let Some(l) = link { img .icon src=(l) alt="" width="22" height="22" loading="lazy" referrerpolicy="no-referrer"; }
        @else if let Some(Icon::Emoji(x)) = &e.icon { span .icon aria-hidden="true" { (x) } }
    }
}

/// What a title without artwork is shown with.
pub fn stand_in(e: &Entry, have: &HashSet<String>, hosts: &mut Hosts) -> Markup {
    let poster = e.poster.as_deref().and_then(|p| hosts.allow(p));
    let logo = if poster.is_none() { icon_link(e, have, hosts) } else { None };
    stand(poster, logo)
}

/// Stands in for missing artwork: TMDB's poster over a blurred copy of itself, or else the platform's
/// logo. It is only ever drawn, so the title still counts as having none.
pub fn stand(poster: Option<String>, logo: Option<String>) -> Markup {
    html! {
        span .cover.stand {
            @if let Some(p) = poster {
                img .back src=(p) alt="" loading="lazy" referrerpolicy="no-referrer";
                img .front src=(p) alt="" loading="lazy" referrerpolicy="no-referrer";
            } @else if let Some(l) = logo {
                img .logo src=(l) alt="" loading="lazy" referrerpolicy="no-referrer";
                @if let Some(mark) = brand::current().mark("") { (mark) }
            } @else { span .alone { (brand::current().mark("").unwrap_or_else(|| html! { img .logo src=(brand::current().icon_link()) alt=""; })) } }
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
pub fn label<'a>(e: &'a Entry, v: &'a View) -> impl Iterator<Item = (bool, String)> + 'a {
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

/// The starts of weeks, in days after the first of a month. One that starts with a month is left out, because the month's line is enough.
fn weeks(first: Date, days: i64, start: Weekday) -> impl Iterator<Item = i64> {
    first.series(jiff::Span::new().days(1)).zip(0..days).filter(move |(d, _)| d.weekday() == start && d.day() > 1).map(|(_, n)| n)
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
                    @for x in weeks(first, width / DAY, week_start()).map(|n| n * DAY) { line .week x1=(x) x2=(x) y1="0" y2=(height) {} }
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

pub fn check() -> Markup {
    html! { svg .check viewBox="0 0 24 24" width="24" height="24" aria-hidden="true" { circle cx="12" cy="12" r="10" {} path d="M7 12.5l3.4 3.4L17 9" {} } }
}

pub fn ago(age: Duration) -> String {
    match age.as_secs() / 60 {
        0 => "just now".into(),
        1 => "a minute ago".into(),
        n => format!("{n} minutes ago"),
    }
}

/// Whether a group is a quarter that is already over. Earlier years stay open, because whoever opens one came to look back.
fn is_over(v: &View, group: &str, year: i64, today: Date) -> bool {
    let quarter = |n: &str| n.strip_prefix('Q').and_then(|n| n.parse::<i8>().ok());
    v.group_by.as_deref() == Some("Quarter") && year == today.year() as i64 && quarter(group).is_some_and(|q| q < (today.month() + 2) / 3)
}

/// A view's titles, ready to go on a page. Given the year, quarters that are over start folded up.
pub fn drawn(v: &View, groups: &[Group], have: &HashSet<String>, hosts: &mut Hosts, year: Option<i64>) -> Markup {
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

/// `pencil` is the link for changing the videos, for people who may.
pub fn written(blocks: &[Block], hosts: &mut Hosts, pencil: Option<&str>) -> Markup {
    let count = |n: &mut usize, b: &Block| {
        *n = if matches!(b, Block::Text { tag, .. } if tag == "ol") { *n + 1 } else { 0 };
        Some(*n)
    };
    html! { @for (b, n) in blocks.iter().zip(blocks.iter().scan(0, count)) { (one_block(b, n, hosts, pencil)) } }
}

/// `number` is a numbered list item's place in its list.
pub fn one_block(b: &Block, number: usize, hosts: &mut Hosts, pencil: Option<&str>) -> Markup {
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

pub fn edit_link(to: &str, label: &str) -> Markup {
    html! { a .edit href=(to) aria-label=(label) title=(label) { svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true" { path d="M4 20l1-4L16.5 4.5a2 2 0 0 1 3 3L8 19zM14.5 6.5l3 3" {} } } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weeks_start_on_the_chosen_day() {
        let of = |start| weeks("2027-01-01".parse().unwrap(), 45, start).collect::<Vec<_>>();
        assert_eq!(of(Weekday::Sunday), [2, 9, 16, 23, 30, 37, 44]);
        assert_eq!(of(Weekday::Monday), [3, 10, 17, 24, 38], "February starts on a Monday");
    }
    use crate::view::{tests::sample, view};
    use serde_json::json;
    use std::collections::HashMap;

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
}
