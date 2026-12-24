//! Keeping titles in step with TMDB.
//!
//! What only TMDB knows, such as the cast, is simply kept up to date. Fields people can edit are never
//! changed behind their backs: a difference waits until an editor accepts or dismisses it.

use crate::{
    App,
    activity::{Change, differences},
    auth::{Editor, Submitted, User, now},
    board::{Mode, dated, title_address, title_view, today},
    db::{int, text},
    edit::flat,
    error::{Fail, Res},
    model::{Cell, Run},
    pages::{allow_image, csrf, page, thumbnail},
    run::{FILED, whole},
    store::{Episode, Kept, Title, clock},
    tmdb::{Kind, is_image_path, list, s},
    tracker::{Content, Tracker, Values, web_link, youtube_key},
    vals,
};
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
};
use jiff::civil::Date;
use maud::{Html as Markup, html};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::task::JoinSet;
use utoipa::ToSchema;

const DAY: i64 = 86400;

/// Listed among a title's updates when TMDB seems to have got a title that was added without it. Not a field.
pub const MATCH: &str = "TMDB match";

/// The title and season an address on TMDB stands for, as `tv:1399:2` or `movie:603`.
fn item_at(link: &str, season: &str) -> Option<String> {
    let (kind, id) = link.strip_prefix("https://www.themoviedb.org/")?.split_once('/')?;
    let id: u64 = id.parse().ok()?;
    match kind {
        // Limited series and shows without a label have one season.
        "tv" => Some(format!("tv:{id}:{}", season.trim_start_matches('S').parse().unwrap_or(1))),
        "movie" => Some(format!("movie:{id}")),
        _ => None,
    }
}

/// Whether a name on TMDB can be this title, going by the year. Undated titles are left to a person.
fn plausible(t: &Title, kind: Kind, year: &str) -> bool {
    let (Some(starts), Ok(year)) = (t.start().map(|d| i64::from(d.year())), year.parse::<i64>()) else { return true };
    let later_season = kind == Kind::Tv && t.one("Season").trim_start_matches('S').parse().is_ok_and(|n: u32| n > 1);
    // TMDB has the year a show first aired, which for a later season can be long ago.
    if later_season { year <= starts } else { (year - starts).abs() <= 1 }
}

/// How many titles have updates waiting, for the navigation. Kept here so that pages don't have to read every title.
pub static WAITING: AtomicUsize = AtomicUsize::new(0);

/// Why a title is being compared with TMDB.
#[derive(Clone, Copy, PartialEq)]
pub enum Why {
    /// It was just added, so every difference is the choice of whoever added it.
    Added,
    /// The daily look. Only news counts: what TMDB has changed, and gaps it can now fill.
    Daily,
    /// Someone asked, so every difference is offered.
    Asked,
}

fn blank(v: &str) -> bool {
    matches!(v, "" | "TBD" | "--")
}

/// Fields worth offering on the first look at a title that was here before the app kept track of
/// TMDB. The rest differ from TMDB mostly because someone wrote them their own way.
const FACTUAL: [&str; 4] = ["Air Dates", "Total Episodes", "Initial Episode Release", "Week Day"];

/// Whether two runs start and end within a day of each other. TMDB often lists a US release under the day before.
fn nearly(a: Option<&Content>, b: Option<&Content>) -> bool {
    let (Some(Content::Range { start: a, end: x }), Some(Content::Range { start: b, end: y })) = (a, b) else { return false };
    let close = |a: &str, b: &str| match (a.parse::<Date>(), b.parse::<Date>()) {
        (Ok(a), Ok(b)) => a.until(b).is_ok_and(|s| s.get_days().abs() <= 1),
        _ => false,
    };
    close(a, b) && close(x.as_ref().unwrap_or(a), y.as_ref().unwrap_or(b))
}

/// The TMDB values to offer for a title, given what it has now.
fn offers(t: &Title, fresh: &Values, why: Why) -> Values {
    let now = t.values();
    let mut out = Values::new();
    for (name, value) in fresh {
        let (new, have) = (flat(Some(value)), flat(now.get(name)));
        // TMDB going quiet about something is no reason to clear it.
        if blank(&new) || new == have || why == Why::Added {
            continue;
        }
        let news = match (&t.seen, why) {
            (_, Why::Asked) => true,
            _ if blank(&have) => true,
            // Still waiting from an earlier look.
            _ if t.updates.get(name).is_some_and(|u| flat(Some(u)) == new) => true,
            (Some(seen), _) => flat(seen.get(name)) != new,
            // Whoever filed a finished title knew when it aired here. TMDB is often a day out.
            (None, _) => FACTUAL.contains(&name.as_str()) && t.end().is_none_or(|e| e >= today()),
        };
        let dismissed = why != Why::Asked && t.ignored.get(name).is_some_and(|i| flat(Some(i)) == new);
        if news && !dismissed {
            out.insert(name.clone(), value.clone());
        }
    }
    if t.seen.is_none() && why == Why::Daily && nearly(now.get("Air Dates"), fresh.get("Air Dates")) {
        for f in ["Air Dates", "Week Day"] {
            if !blank(&flat(now.get(f))) {
                out.remove(f);
            }
        }
    }
    // Different words for the same schedule. The dates say it better, and these follow from them.
    if !out.contains_key("Air Dates") && t.start().is_some() && why != Why::Asked {
        for f in ["Quarter", "Year", "Week Day"] {
            if !blank(&flat(now.get(f))) {
                out.remove(f);
            }
        }
    }
    out
}

fn words(v: String) -> Cell {
    Cell::Text(vec![Run { text: v, bold: false, italic: false, link: None }])
}

fn people(list_of: &Value, take: usize) -> String {
    list(list_of).iter().filter_map(|p| s(&p["name"])).take(take).collect::<Vec<_>>().join(", ")
}

/// What TMDB says about a title that nobody edits.
fn facts(kind: Kind, d: &Value, season: &Value) -> BTreeMap<String, Cell> {
    let mut out = BTreeMap::new();
    let mut put = |name: &str, v: String| {
        if !v.is_empty() {
            out.insert(name.to_string(), words(v));
        }
    };
    let status = s(&d["status"]).unwrap_or_default();
    put("Status", if status == "Returning Series" { "Returning".into() } else { status });
    let minutes = |m: u64| if m >= 60 { format!("{}h {:02}m", m / 60, m % 60) } else { format!("{m} min") };
    if kind == Kind::Tv {
        let mut each: Vec<u64> = list(&season["episodes"]).iter().filter_map(|e| e["runtime"].as_u64()).filter(|m| *m > 0).collect();
        each.sort_unstable();
        put("Runtime", each.get(each.len() / 2).map_or(String::new(), |m| format!("{} an episode", minutes(*m))));
        put("Created By", people(&d["created_by"], 6));
        put("Age Rating", list(&d["content_ratings"]["results"]).iter().find(|r| r["iso_3166_1"] == "US").and_then(|r| s(&r["rating"])).unwrap_or_default());
    } else {
        put("Runtime", d["runtime"].as_u64().filter(|m| *m > 0).map_or(String::new(), minutes));
        let directors: Vec<String> = list(&d["credits"]["crew"]).iter().filter(|c| c["job"] == "Director").filter_map(|c| s(&c["name"])).collect();
        put("Directed By", directors.join(", "));
        put("Film Collection", s(&d["belongs_to_collection"]["name"]).unwrap_or_default());
        let us = list(&d["release_dates"]["results"]).iter().find(|r| r["iso_3166_1"] == "US").map(|r| list(&r["release_dates"])).unwrap_or_default();
        put("Age Rating", us.iter().find_map(|r| s(&r["certification"])).unwrap_or_default());
    }
    // A season's own cast is closer to the truth than the whole show's.
    let cast = [&season["credits"]["cast"], &d["credits"]["cast"]].into_iter().map(|c| people(c, 8)).find(|c| !c.is_empty()).unwrap_or_default();
    put("Cast", cast);
    let code = s(&d["original_language"]).unwrap_or_default();
    let spoken = list(&d["spoken_languages"]).iter().find(|l| l["iso_639_1"] == code.as_str()).and_then(|l| s(&l["english_name"]));
    put("Original Language", spoken.unwrap_or_default());

    if kind == Kind::Movie {
        // Type 4 is a digital release: buying, renting or streaming.
        let us = list(&d["release_dates"]["results"]).iter().find(|r| r["iso_3166_1"] == "US").map(|r| list(&r["release_dates"])).unwrap_or_default();
        if let Some(day) = us.iter().filter(|r| r["type"] == 4).filter_map(|r| crate::tmdb::day(&r["release_date"])).min() {
            out.insert("Digital Release".into(), Cell::Dates { start: day.to_string(), end: None });
        }
    } else {
        let next = &d["next_episode_to_air"];
        // TMDB gives the show's next episode, which may be from another season than this row's.
        if let (Some(day), true) = (s(&next["air_date"]), next["season_number"] == season["season_number"] && !next.is_null()) {
            out.insert("Next Episode".into(), Cell::Dates { start: day, end: None });
        }
    }
    if let Some(link) = s(&d["homepage"]).filter(|l| crate::tracker::web_link(l, false).is_ok()) {
        out.insert("Official Site".into(), Cell::Link(link));
    }
    out
}

fn episodes(season: &Value) -> Vec<Episode> {
    list(&season["episodes"])
        .iter()
        .take(200)
        .map(|e| Episode {
            number: e["episode_number"].as_u64().unwrap_or_default() as u32,
            name: s(&e["name"]).unwrap_or_default(),
            date: s(&e["air_date"]),
            minutes: e["runtime"].as_u64().filter(|m| *m > 0),
            kind: s(&e["episode_type"]).unwrap_or_default(),
        })
        .collect()
}

/// One title's waiting updates.
#[derive(Serialize, ToSchema)]
pub struct Waiting {
    pub page_id: String,
    pub title: String,
    pub season: String,
    /// The same show's rows in other years. What is decided for one goes for all.
    pub also: Vec<String>,
    pub changes: Vec<Offer>,
}

#[derive(Serialize, ToSchema)]
pub struct Offer {
    pub field: String,
    #[schema(value_type = Option<Content>)]
    pub now: Option<Content>,
    pub new: Content,
    /// Whether a person set the present value, going against TMDB.
    pub by_hand: bool,
    /// For trailers, the present one on YouTube.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now_video: Option<Clip>,
    /// For trailers, the new one on YouTube.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_video: Option<Clip>,
}

/// What YouTube says about a video.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct Clip {
    pub title: String,
    pub channel: String,
    /// Set when it is private, was removed or can't be shown on other sites.
    pub gone: bool,
}

impl Waiting {
    pub fn is_for(&self, page_id: &str) -> bool {
        self.page_id == page_id || self.also.iter().any(|a| a == page_id)
    }
}

impl Title {
    fn waiting(&self) -> Waiting {
        let now = self.values();
        let changes = self
            .updates
            .iter()
            .map(|(f, v)| Offer { field: f.clone(), now: now.get(f).cloned(), new: v.clone(), by_hand: self.by_hand.contains(f), now_video: None, new_video: None })
            .collect();
        Waiting { page_id: self.id.clone(), title: self.one("Title"), season: self.one("Season"), also: vec![], changes }
    }
}

impl Title {
    /// Takes over what people changed while this title was being compared with TMDB. `live` is how it is now. False if
    /// it was connected to something else on TMDB meanwhile, because then what was found is about the wrong title.
    fn join(&mut self, live: Title) -> bool {
        let known = |i: &str| !i.is_empty() && !crate::tracker::by_hand(i);
        if known(&live.item) && live.item != self.item {
            return false;
        }
        let time = self.one("Air Time");
        // Turned down since. When someone asks, those turned down before are offered again on purpose.
        self.updates.retain(|n, v| live.ignored.get(n) != Some(v) || self.ignored.get(n) == Some(v));
        if live.seen.is_none() {
            // The first look works out which values were people's own. Any they decided on themselves still count.
            let more: Vec<String> = live.by_hand.into_iter().filter(|h| !self.by_hand.contains(h)).collect();
            self.by_hand.extend(more);
        } else {
            self.by_hand = live.by_hand;
        }
        (self.data, self.cover, self.icon, self.videos) = (live.data, live.cover, live.icon, live.videos);
        (self.source, self.removed, self.run, self.ignored, self.notes) = (live.source, live.removed, live.run, live.ignored, live.notes);
        if self.one("Air Time").is_empty() && !time.is_empty() {
            self.set("Air Time", &Content::One(time));
        }
        let have = self.values();
        self.updates.retain(|n, v| flat(have.get(n)) != flat(Some(v)));
        true
    }
}

impl App {
    /// Which TMDB title and season this is, looking it up the first time.
    async fn identify(&self, t: &mut Title) -> Res<Option<(Kind, u64, Option<u32>)>> {
        if t.item.is_empty() || crate::tracker::by_hand(&t.item) {
            let e = t.entry(&self.columns().await?, "");
            let Some((kind, id)) = self.on_tmdb(&e).await? else { return Ok(None) };
            t.item = match kind {
                // Limited series and shows without a label have one season.
                Kind::Tv => format!("tv:{id}:{}", e.row.season.trim_start_matches('S').parse().unwrap_or(1)),
                Kind::Movie => format!("movie:{id}"),
            };
        }
        let mut p = t.item.split(':');
        let kind = if p.next() == Some("tv") { Kind::Tv } else { Kind::Movie };
        let Some(Ok(id)) = p.next().map(str::parse) else { return Ok(None) };
        Ok(Some((kind, id, p.next().and_then(|n| n.parse().ok()))))
    }

    /// Compares one title with TMDB and saves the outcome. Returns how many changes are waiting.
    pub async fn look(&self, t: &mut Title, why: Why) -> Res<usize> {
        let trackers = self.trackers().await?;
        let home = trackers.iter().find(|x| x.source == t.source).cloned().ok_or_else(|| Fail::new(404, "This title's year is gone."))?;
        let Some((kind, id, season)) = self.identify(t).await? else {
            // Whoever added it by hand had just searched.
            if why != Why::Added {
                match self.namesake(t, why).await? {
                    Some(link) => t.updates.insert(MATCH.into(), Content::One(link)),
                    None => t.updates.remove(MATCH),
                };
            }
            t.checked = now();
            self.keep_looked_at(t).await?;
            return if !t.updates.is_empty() {
                Ok(t.updates.len())
            } else if why == Why::Asked {
                Err(Fail::new(404, "TMDB doesn't seem to have this title. Check its IMDb link."))
            } else {
                Ok(0)
            };
        };
        let more = if kind == Kind::Tv { "content_ratings,credits" } else { "credits,release_dates" };
        let d = self.tmdb(&format!("{}/{id}", kind.path()), &[("append_to_response", more)]).await?;
        let of_season = match season {
            // A season TMDB hasn't listed yet isn't an error, just nothing to learn.
            Some(n) => self.tmdb(&format!("tv/{id}/season/{n}"), &[("append_to_response", "credits")]).await.unwrap_or_default(),
            None => Value::Null,
        };
        t.facts = facts(kind, &d, &of_season);
        t.episodes = episodes(&of_season);
        // The show's own poster may be last season's, so a later season only gets one of its own.
        let first = season.is_none_or(|n| n == 1);
        t.poster = s(&of_season["poster_path"]).or_else(|| s(&d["poster_path"]).filter(|_| first)).filter(|p| is_image_path(p)).unwrap_or_default();
        let fresh = match (kind, of_season.is_null()) {
            (Kind::Tv, true) => Values::new(),
            _ => self.draft(Some(&home.id), kind, id, season).await?.values,
        };
        t.updates = offers(t, &fresh, why);
        if !t.run.is_empty() {
            // Each year's row is filed its own way, by its dates.
            t.updates.retain(|n, _| !FILED.contains(&n.as_str()));
        }
        if t.seen.is_none() && !fresh.is_empty() {
            let have = t.values();
            t.by_hand = fresh.iter().filter(|(n, v)| !blank(&flat(have.get(*n))) && flat(have.get(*n)) != flat(Some(v))).map(|(n, _)| n.clone()).collect();
        }
        if !fresh.is_empty() {
            t.seen = Some(fresh);
        }
        if t.one("Air Time").is_empty()
            && !t.by_hand.iter().any(|f| f == "Air Time")
            && let (Some(n), Some(time)) = (season, self.air_time(&t.one("IMDb"), season, t.start()).await)
        {
            tracing::info!(season = n, "found an air time");
            t.set("Air Time", &Content::One(time));
        }
        t.checked = now();
        self.keep_looked_at(t).await?;
        Ok(t.updates.len())
    }

    /// A title on TMDB with the same name as one that isn't connected to it, as its address there.
    async fn namesake(&self, t: &Title, why: Why) -> Res<Option<String>> {
        let name = t.one("Title");
        let kind = if t.one("Category").contains("Movie") { Kind::Movie } else { Kind::Tv };
        // Every one that was turned down is remembered, so the next one gets its turn.
        let no = flat(t.ignored.get(MATCH));
        let hits = self.search(name.trim()).await?;
        Ok(hits
            .iter()
            .filter(|h| h.kind == kind && h.title.trim().eq_ignore_ascii_case(name.trim()) && plausible(t, kind, &h.year))
            .map(|h| format!("https://www.themoviedb.org/{}/{}", kind.path(), h.tmdb_id))
            .find(|link| why == Why::Asked || !no.split(' ').any(|n| n == link)))
    }

    /// Saves what a look found, without undoing anything a person changed while it was running.
    async fn keep_looked_at(&self, t: &mut Title) -> Res<()> {
        let _only = self.editing.lock().await;
        // Deleted for good in the meantime, and saving it would bring it back.
        let Some(live) = self.find_title(&t.id).await? else { return Ok(()) };
        if t.join(live) { self.save_title(t).await } else { Ok(()) }
    }

    /// When a season's first episode starts, in Eastern time. TMDB only has dates, so this asks TVmaze,
    /// which needs no key and is sent nothing but the show's IMDb number.
    async fn air_time(&self, imdb: &str, season: Option<u32>, starts: Option<Date>) -> Option<String> {
        let id: String = imdb.split("/title/tt").nth(1)?.chars().take_while(char::is_ascii_digit).collect();
        if id.is_empty() {
            return None;
        }
        let found = self.http.get(format!("https://api.tvmaze.com/lookup/shows?imdb=tt{id}")).send().await.ok()?;
        // The answer is a redirect to the show. The app follows none, so only the number is taken from it.
        let show: u64 = found.headers().get("location")?.to_str().ok()?.rsplit('/').next()?.parse().ok()?;
        let e: Value = self.http.get(format!("https://api.tvmaze.com/shows/{show}/episodebynumber?season={}&number=1", season?)).send().await.ok()?.json().await.ok()?;
        eastern_time(&e, starts?)
    }

    /// Accepts some of a title's waiting updates and dismisses others. Any in neither list keep waiting.
    pub async fn settle(&self, by: &User, id: &str, accept: &[String], dismiss: &[String]) -> Res<()> {
        let only = self.editing.lock().await;
        let mut t = self.own_title(id).await?;
        if let Some(gone) = accept.iter().find(|f| !t.updates.contains_key(*f)) {
            return Err(Fail::new(409, format!("There is no update waiting for “{gone}”. Someone may have dealt with it already.")));
        }
        let before = t.clone();
        let (mut turned_down, mut matched) = (vec![], None);
        let mut done = Values::new();
        for f in accept {
            if let Some(v) = t.updates.remove(f) {
                if f == MATCH {
                    matched = Some(Change::made(MATCH, String::new(), flat(Some(&v))));
                    if let Some(item) = item_at(&flat(Some(&v)), &t.one("Season")) {
                        (t.item, t.checked) = (item, 0);
                    }
                    t.ignored.remove(f);
                    continue;
                }
                t.set(f, &v);
                t.ignored.remove(f);
                t.by_hand.retain(|h| h != f);
                done.insert(f.clone(), v);
            }
        }
        for f in dismiss {
            if let Some(mut v) = t.updates.remove(f) {
                turned_down.push(Change::between(f, whole(t.data.get(f)), whole(Some(&Kept::Plain(v.clone()))), "TMDB"));
                if let (MATCH, Some(before)) = (f.as_str(), t.ignored.get(f)) {
                    v = Content::One(format!("{} {}", flat(Some(before)), flat(Some(&v))));
                }
                t.ignored.insert(f.clone(), v);
            }
        }
        // The trailer that plays on the page is the one in the field.
        if let Some(Content::One(link)) = done.get("Trailer")
            && !t.videos.contains(link)
        {
            t.videos.insert(0, link.clone());
            t.videos.truncate(crate::tracker::MAX_VIDEOS);
        }
        self.learn_options(&done).await?;
        if done.contains_key("Air Dates") {
            self.rehome(by, &mut t, accept).await?;
        }
        let have = t.values();
        t.updates.retain(|n, v| flat(have.get(n)) != flat(Some(v)));
        self.save_title(&t).await?;
        let mut changes = differences(&before, &t);
        changes.extend(matched);
        if done.contains_key("Air Dates") {
            self.spread(by, id).await?;
        }
        drop(only);
        if accept.iter().any(|f| f == MATCH) {
            // What TMDB has to say is offered right away. If it can't be reached now, the next round asks again.
            let mut t = self.own_title(id).await?;
            let _ = self.look(&mut t, Why::Daily).await.map_err(|f| f.log());
        }
        self.waiting().await?;
        if !accept.is_empty() {
            self.record_changes(&by.name, &format!("Accepted TMDB's {} for “{}”", accept.join(", "), t.one("Title")), &changes).await;
        }
        if !turned_down.is_empty() {
            self.record_changes(&by.name, &format!("Dismissed TMDB's {} for “{}”", dismiss.join(", "), t.one("Title")), &turned_down).await;
        }
        Ok(())
    }

    /// After a title's dates change: refiles it by quarter, and under another year if it no longer starts in this one.
    pub async fn rehome(&self, by: &User, t: &mut Title, keep: &[String]) -> Res<()> {
        let all = self.trackers().await?;
        let Some(mut home) = all.iter().find(|x| x.source == t.source).map(|x| x.year) else { return Ok(()) };
        if let Some(begins) = t.start().map(|d| d.year() as i64) {
            // A show that starts late in the year before belongs with this one, as the Lorehounds file them.
            let fits = begins == home || begins + 1 == home;
            // A show listed in several years gains and loses rows instead, once it has been saved.
            if !fits && t.run.is_empty() {
                let to = match all.into_iter().find(|x| x.year == begins) {
                    None if self.makes_year(begins).await? => Some(self.add_year(by, begins).await?),
                    known => known,
                };
                if let Some(to) = to {
                    t.source = to.source;
                    home = to.year;
                }
            }
        }
        // A time the app looked up belongs to the old date. The next look finds the new one.
        if !keep.iter().chain(&t.by_hand).any(|f| f == "Air Time") {
            t.data.remove("Air Time");
            t.checked = 0;
        }
        t.follow_dates(home, keep);
        self.learn_options(&t.values()).await
    }

    pub async fn waiting(&self) -> Res<Vec<Waiting>> {
        let years = self.trackers().await?;
        let mut all = self.all_titles().await?;
        all.retain(|t| !t.updates.is_empty());
        all.sort_by_key(|t| years.iter().find(|y| y.source == t.source).map(|y| y.year));
        let mut out: Vec<(String, Waiting)> = vec![];
        let mut runs: HashMap<String, usize> = HashMap::new();
        for t in &all {
            if let Some(i) = runs.get(&t.run) {
                out[*i].1.also.push(t.id.clone());
                continue;
            }
            if !t.run.is_empty() {
                runs.insert(t.run.clone(), out.len());
            }
            out.push((t.start().map_or("9".into(), |d| d.to_string()), t.waiting()));
        }
        WAITING.store(out.len(), Relaxed);
        out.sort_by(|a, b| (&a.0, &a.1.title).cmp(&(&b.0, &b.1.title)));
        Ok(out.into_iter().map(|(_, w)| w).collect())
    }

    /// The waiting updates, with the titles of the trailers in them.
    pub async fn waiting_with_clips(&self) -> Res<Vec<Waiting>> {
        let mut all = self.waiting().await?;
        let key = |v: Option<&Content>| match v {
            Some(Content::One(link)) => youtube_key(link),
            _ => None,
        };
        fn trailers(all: &mut [Waiting]) -> impl Iterator<Item = &mut Offer> {
            all.iter_mut().flat_map(|w| &mut w.changes).filter(|o| o.field == "Trailer")
        }
        let keys: BTreeSet<String> = trailers(&mut all).flat_map(|o| [key(o.now.as_ref()), key(Some(&o.new))]).flatten().collect();
        let clips = self.clips(keys).await?;
        for o in trailers(&mut all) {
            let find = |k: Option<String>| k.and_then(|k| clips.get(&k).cloned());
            (o.now_video, o.new_video) = (find(key(o.now.as_ref())), find(key(Some(&o.new))));
        }
        Ok(all)
    }

    /// Titles of YouTube videos, asking YouTube only about those it hasn't been asked about lately. Any it
    /// doesn't answer for are left out, because a name is never worth failing a page over.
    pub async fn clips(&self, keys: BTreeSet<String>) -> Res<BTreeMap<String, Clip>> {
        // Video IDs that differ only in case are different videos, which not every database can tell apart.
        let id = |key: &str| crate::crypto::hash(key);
        let known = self.db().rows("SELECT id, name, channel, gone, asked FROM video_names", &[]).await?;
        let known: BTreeMap<String, (Clip, i64)> =
            known.iter().map(|r| (text(r, "id"), (Clip { title: text(r, "name"), channel: text(r, "channel"), gone: int(r, "gone") == 1 }, int(r, "asked")))).collect();
        let mut out = BTreeMap::new();
        let mut ask: Vec<String> = vec![];
        for k in keys {
            match known.get(&id(&k)) {
                // Videos come and go, so an old answer is checked again.
                Some((clip, asked)) if now() - asked < if clip.gone { DAY } else { 30 * DAY } => {
                    out.insert(k, clip.clone());
                }
                _ => ask.push(k),
            }
        }
        for some in ask.chunks(12) {
            let mut batch = JoinSet::new();
            for k in some {
                let (http, k) = (self.http.clone(), k.clone());
                batch.spawn(async move {
                    let link = format!("https://www.youtube.com/watch?v={k}");
                    let r = http.get("https://www.youtube.com/oembed").query(&[("format", "json"), ("url", &link)]).timeout(Duration::from_secs(4)).send().await.ok()?;
                    let gone = matches!(r.status().as_u16(), 400 | 401 | 403 | 404);
                    if !gone && !r.status().is_success() {
                        return None;
                    }
                    let v: Value = if gone { Value::Null } else { r.json().await.ok()? };
                    let part = |n: &str| s(&v[n]).unwrap_or_default().chars().take(200).collect::<String>();
                    Some((k, Clip { title: part("title"), channel: part("author_name"), gone }))
                });
            }
            let answers: Vec<_> = batch.join_all().await.into_iter().flatten().collect();
            let silent = answers.is_empty();
            for (k, c) in answers {
                self.db()
                    .put(
                        "UPDATE video_names SET name = ?, channel = ?, gone = ?, asked = ? WHERE id = ?",
                        "INSERT INTO video_names (name, channel, gone, asked, id) VALUES (?, ?, ?, ?, ?)",
                        vals![&c.title, &c.channel, i64::from(c.gone), now(), id(&k)],
                    )
                    .await?;
                out.insert(k, c);
            }
            // YouTube can't be reached, so there is no point in waiting for the rest as well.
            if silent {
                break;
            }
        }
        Ok(out)
    }

    /// Looks at every title that is due, a few at a time.
    async fn look_around(&self) -> Res<()> {
        let day = today();
        let mut due: Vec<Title> = self.all_titles().await?;
        // Finished titles rarely change, so they're only looked at once, for the facts and episodes.
        let bare = |t: &Title| t.cover.is_empty() && t.poster.is_empty();
        let unmatched = |t: &Title| t.item.is_empty() || crate::tracker::by_hand(&t.item);
        due.retain(|t| {
            t.checked == 0
                || if unmatched(t) {
                    t.checked < now() - 7 * DAY
                } else {
                    t.checked < now() - DAY && (bare(t) || t.end().is_none_or(|e| e.saturating_add(jiff::Span::new().days(30)) >= day))
                }
        });
        due.sort_by_key(|t| (t.checked, t.start().is_none(), t.start()));
        // One look does for every year a show is listed in.
        let mut runs = HashSet::new();
        due.retain(|t| t.run.is_empty() || runs.insert(t.run.clone()));
        for mut t in due.into_iter().take(8) {
            if let Err(f) = self.look(&mut t, Why::Daily).await {
                f.log();
                // Tried again tomorrow, so one bad title can't hold up the rest.
                if f.status == 404 {
                    t.checked = now();
                    self.keep_looked_at(&mut t).await?;
                } else {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        Ok(())
    }
}

/// The start of a TVmaze episode as Eastern time, if TVmaze really has one. A show often airs on different
/// days in different countries, so a time for any other day than the tracker's would be for another audience.
fn eastern_time(e: &Value, starts: Date) -> Option<String> {
    // Without a time of its own, TVmaze's moment is just noon.
    s(&e["airtime"])?;
    let at: jiff::Timestamp = e["airstamp"].as_str()?.parse().ok()?;
    let here = crate::board::eastern().to_datetime(at);
    (here.date() == starts).then(|| here.strftime("%H:%M").to_string())
}

/// Runs for as long as the app does.
pub async fn keep_up(app: Arc<App>) {
    let mut tidied = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        if !app.own() {
            continue;
        }
        if let Err(f) = app.join_pairs().await {
            f.log();
        }
        if let Err(f) = app.look_around().await {
            f.log();
        }
        // Also asks about new trailers, so the page seldom has to wait for the answers.
        let _ = app.waiting_with_clips().await;
        if now() - tidied > DAY {
            tidied = now();
            if let Err(f) = app.tidy_pictures().await {
                f.log();
            }
        }
    }
}

// ---- Pages ----

fn value(name: &str, v: Option<&Content>) -> Markup {
    html! {
        @match v {
            None => { span .soft { "Blank" } }
            Some(Content::One(v)) if v.is_empty() => { span .soft { "Blank" } }
            Some(Content::One(v)) if name == MATCH => { a href=(v) target="_blank" rel="noopener noreferrer" { "Its page on TMDB ↗" } small { "Same name. Open it and check that it's the same title, because accepting connects the two." } }
            Some(Content::One(v)) if name == "Air Time" => { (clock(v)) " ET" }
            Some(Content::One(v)) => { (v) }
            Some(Content::Many(v)) => { (v.join(", ")) }
            Some(Content::Range { start, end }) => { (dated(start)) @if let Some(e) = end { " → " (dated(e)) } }
        }
    }
}

#[derive(Deserialize)]
pub struct Which {
    #[serde(default)]
    title: String,
}

fn trailer(v: Option<&Content>, clip: Option<&Clip>) -> Markup {
    let Some(Content::One(link)) = v.filter(|v| !flat(Some(v)).is_empty()) else { return value("Trailer", None) };
    if web_link(link, false).is_err() {
        return value("Trailer", v);
    }
    watch(link, clip)
}

/// A video as its picture, its title on YouTube and a link to watch it.
pub fn watch(link: &str, clip: Option<&Clip>) -> Markup {
    html! {
        a .clip href=(link) target="_blank" rel="noopener noreferrer" title="Watch it in a new tab" {
            (thumbnail(link))
            span {
                @match clip {
                    Some(c) if c.gone => { em { "Private, removed or can't be embedded" } small { (link) } }
                    Some(c) => { strong { (c.title) } small { (c.channel) } }
                    None => { (link) }
                }
            }
        }
    }
}

/// Both values side by side, laid out like the activity list. The styles bring out whichever the tick box picks.
fn choice(now: Markup, new: Markup) -> Markup {
    html! { span .compare { span .now { small { "Now" } (now) } span .new { small { "From TMDB" } (new) } } }
}

pub async fn updates(State(app): State<Arc<App>>, Editor(user): Editor, Query(q): Query<Which>) -> Res<Response> {
    let mut all = app.waiting_with_clips().await?;
    let total = all.len();
    if !q.title.is_empty() {
        all.retain(|w| w.is_for(&q.title));
    }
    let page = page(
        &user,
        "Updates",
        "/updates",
        html! {
            h1 { "Updates from TMDB" }
            p .soft { "TMDB is checked every day. Tick what should change, then apply. Anything left unticked is dismissed, and isn't offered again unless TMDB changes it." }
            @if !q.title.is_empty() && total > all.len() { p { a href="/updates" { "Show all " (total) } } }
            @if all.is_empty() { p .empty { "Nothing is waiting. Every title agrees with TMDB, or differs on purpose." } }
            @for w in &all {
                form .panel.update method="post" {
                    (csrf(&user))
                    input type="hidden" name="id" value=(w.page_id);
                    input type="hidden" name="back" value=(q.title);
                    h2 { a href={ "/title/" (w.page_id) } { (w.title) } small { (w.season) } }
                    div .changes {
                        @for o in &w.changes {
                            @let bad = o.new_video.as_ref().is_some_and(|c| c.gone);
                            label .trailer[o.field == "Trailer"] {
                                input type="checkbox" name="accept" value=(o.field) checked[!o.by_hand && !bad];
                                input type="hidden" name="offered" value=(o.field);
                                span .name { (o.field) @if o.by_hand { small { "Set by an editor" } } }
                                @if o.field == "Trailer" {
                                    (choice(trailer(o.now.as_ref(), o.now_video.as_ref()), trailer(Some(&o.new), o.new_video.as_ref())))
                                } @else {
                                    (choice(value(&o.field, o.now.as_ref()), value(&o.field, Some(&o.new))))
                                }
                            }
                        }
                    }
                    div .actions { button .main name="do" value="apply" { "Apply" } button name="do" value="dismiss" { "Dismiss all" } }
                }
            }
        },
    );
    Ok(allow_image(page.into_response(), None))
}

pub async fn decide(State(app): State<Arc<App>>, s: Submitted) -> Res<Redirect> {
    let all = |name: &str| -> Vec<String> { s.form.0.iter().filter(|(k, _)| k == name).map(|(_, v)| v.clone()).collect() };
    let accept = if s.form.get("do") == "apply" { all("accept") } else { vec![] };
    // Only what was on the page can be dismissed, so an update that arrived since still gets seen.
    let dismiss: Vec<String> = all("offered").into_iter().filter(|f| !accept.contains(f)).collect();
    app.settle(&s.user, s.form.get("id"), &accept, &dismiss).await?;
    Ok(Redirect::to(&match s.form.get("back") {
        "" => "/updates".to_string(),
        // Goes back to the year they came from, which for a show in several isn't always the one in the list.
        back if app.own_title(back).await.is_ok() => format!("/title/{back}?saved=fields#fields"),
        _ => format!("/title/{}?saved=fields#fields", s.form.get("id")),
    }))
}

/// Checks one title because someone asked.
pub async fn check(State(app): State<Arc<App>>, Path(id): Path<String>, s: Submitted) -> Res<Response> {
    if !app.own() {
        return Err(Fail::bad("Titles can be checked against TMDB once they are kept in this app. An administrator can change that under Settings."));
    }
    let mut t = app.own_title(&id).await?;
    match app.look(&mut t, Why::Asked).await {
        Ok(0) => Ok(Redirect::to(&format!("{}&saved=checked", title_address(&id, s.form.get("v")))).into_response()),
        Ok(_) => Ok(Redirect::to(&format!("/updates?title={id}")).into_response()),
        Err(f) => {
            f.log();
            let found: (_, Tracker) = app.title_page(&id).await?;
            title_view(&app, Some(&s.user), found, Mode { view: s.form.get("v"), edit: "", saved: "", problem: Some(&f.message), boxes: None }).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_must_be_possible() {
        assert_eq!(item_at("https://www.themoviedb.org/tv/7", "S02").as_deref(), Some("tv:7:2"));
        assert_eq!(item_at("https://www.themoviedb.org/movie/7", "").as_deref(), Some("movie:7"));
        assert_eq!(item_at("https://evil.test/tv/7", "S02"), None);
        let mut t = Title::new("s");
        assert!(plausible(&t, Kind::Movie, "1950"), "without a date anything goes");
        t.set("Air Dates", &Content::Range { start: "2027-02-01".into(), end: None });
        assert!(plausible(&t, Kind::Movie, "2026") && !plausible(&t, Kind::Movie, "1950") && plausible(&t, Kind::Movie, ""));
        t.set("Season", &Content::One("S04".into()));
        assert!(plausible(&t, Kind::Tv, "2019") && !plausible(&t, Kind::Tv, "2028"));
    }
    use serde_json::json;

    fn one(v: &str) -> Content {
        Content::One(v.into())
    }
    fn set(v: &[(&str, &str)]) -> Values {
        v.iter().map(|(k, v)| (k.to_string(), one(v))).collect()
    }
    fn title(v: &[(&str, &str)]) -> Title {
        let mut t = Title::new("s");
        v.iter().for_each(|(k, v)| t.set(k, &one(v)));
        t
    }
    fn names(v: Values) -> Vec<String> {
        v.into_keys().collect()
    }

    #[test]
    fn only_news_is_offered() {
        let mut t = title(&[("Logline", "Ours"), ("Total Episodes", "8eps"), ("Season", "S01"), ("Trailer", "")]);
        let tmdb = set(&[("Logline", "Theirs"), ("Total Episodes", "10eps"), ("Season", "S01"), ("Trailer", "https://a.test"), ("Genre", "")]);
        assert_eq!(names(offers(&t, &tmdb, Why::Daily)), ["Total Episodes", "Trailer"], "the first look leaves people's wording alone");
        assert_eq!(names(offers(&t, &tmdb, Why::Asked)), ["Logline", "Total Episodes", "Trailer"]);
        assert!(offers(&t, &tmdb, Why::Added).is_empty());
        let run = |a: &str, b: &str| Content::Range { start: a.into(), end: Some(b.into()) };
        let mut wed = title(&[("Week Day", "Wed")]);
        wed.set("Air Dates", &run("2099-12-02", "2100-02-03"));
        let mut tue = set(&[("Week Day", "Tue")]);
        tue.insert("Air Dates".into(), run("2099-12-01", "2100-02-02"));
        assert!(offers(&wed, &tue, Why::Daily).is_empty(), "a day out is how TMDB lists US releases");
        tue.insert("Air Dates".into(), run("2099-12-08", "2100-02-09"));
        assert_eq!(names(offers(&wed, &tue, Why::Daily)), ["Air Dates", "Week Day"]);
        let mut old = title(&[("Total Episodes", "8eps")]);
        old.set("Air Dates", &Content::Range { start: "2020-01-01".into(), end: None });
        assert_eq!(names(offers(&old, &set(&[("Total Episodes", "10eps"), ("Trailer", "https://a.test")]), Why::Daily)), ["Trailer"], "only gaps are filled once it has aired");

        t.seen = Some(tmdb.clone());
        t.updates = set(&[("Total Episodes", "10eps")]);
        assert_eq!(names(offers(&t, &tmdb, Why::Daily)), ["Total Episodes", "Trailer"], "an unanswered update keeps waiting");
        t.updates.clear();
        t.ignored = set(&[("Trailer", "https://a.test")]);
        assert!(offers(&t, &tmdb, Why::Daily).is_empty(), "dismissed, and TMDB hasn't changed it");
        let later = set(&[("Logline", "Reworded"), ("Trailer", "https://b.test"), ("Total Episodes", "TBD")]);
        assert_eq!(names(offers(&t, &later, Why::Daily)), ["Logline", "Trailer"], "TMDB changed these, and never clears a value");
    }

    #[test]
    fn changes_made_during_a_look_stay() {
        let base = title(&[("Logline", "Old"), ("Genre", "Drama")]);
        let offered = set(&[("Logline", "Theirs"), ("Genre", "Comedy"), ("Trailer", "https://a.test")]);
        let mut looked = Title { item: "tv:1:1".into(), updates: offered.clone(), seen: Some(offered.clone()), ..base.clone() };
        let mut live = Title { seen: Some(Values::new()), by_hand: vec!["Logline".into()], ignored: set(&[("Trailer", "https://a.test")]), ..base.clone() };
        live.set("Genre", &one("Comedy"));
        assert!(looked.join(live));
        assert_eq!((looked.one("Genre"), &looked.by_hand[..]), ("Comedy".into(), &["Logline".to_string()][..]));
        assert_eq!(names(looked.updates.clone()), ["Logline"], "one was turned down and one is there by now");
        assert!(looked.ignored.contains_key("Trailer"));

        let mut first = Title { by_hand: vec!["Logline".into()], ..base.clone() };
        assert!(first.join(Title { by_hand: vec!["Air Time".into()], ..base.clone() }));
        assert_eq!(first.by_hand, ["Logline", "Air Time"], "a time that came with the title is still somebody's choice");
        let mut other = Title { item: "tv:1:1".into(), ..base.clone() };
        assert!(!other.join(Title { item: "tv:2:1".into(), ..base }), "connected to another show meanwhile");
    }

    #[test]
    fn facts_are_read() {
        let d = json!({"status": "Returning Series", "created_by": [{"name": "A"}, {"name": "B"}], "homepage": "javascript:alert(1)", "original_language": "en",
            "spoken_languages": [{"iso_639_1": "en", "english_name": "English"}], "content_ratings": {"results": [{"iso_3166_1": "US", "rating": "TV-MA"}]},
            "next_episode_to_air": {"air_date": "2027-01-20", "season_number": 2}});
        let season = json!({"season_number": 2, "episodes": [{"episode_number": 1, "runtime": 61, "episode_type": "finale"}], "credits": {"cast": [{"name": "C"}]}});
        let f = facts(Kind::Tv, &d, &season);
        let text = |n: &str| crate::board::words(&f[n]);
        assert_eq!(
            (text("Status"), text("Created By"), text("Cast"), text("Runtime"), text("Age Rating")),
            ("Returning".into(), "A, B".into(), "C".into(), "1h 01m an episode".into(), "TV-MA".into())
        );
        assert!(f.contains_key("Next Episode") && !f.contains_key("Official Site"), "links that aren't web addresses are dropped");
        assert!(!facts(Kind::Tv, &d, &json!({"season_number": 1})).contains_key("Next Episode"), "that episode is from another season");
        assert_eq!(episodes(&season)[0].kind, "finale");
    }

    #[test]
    fn times_are_eastern() {
        let day = |d: &str| d.parse::<Date>().unwrap();
        assert_eq!(eastern_time(&json!({"airtime": "21:00", "airstamp": "2027-01-21T02:00:00+00:00"}), day("2027-01-20")).as_deref(), Some("21:00"));
        assert_eq!(eastern_time(&json!({"airtime": "06:00", "airstamp": "2026-01-01T06:00:00+00:00"}), day("2026-01-11")), None, "the British date, not ours");
        assert_eq!(eastern_time(&json!({"airtime": "20:00", "airstamp": "2027-07-01T19:00:00+00:00"}), day("2027-07-01")).as_deref(), Some("15:00"), "British evening");
        assert_eq!(eastern_time(&json!({"airtime": "", "airstamp": "2027-01-21T12:00:00+00:00"}), day("2027-01-21")), None);
    }
}
