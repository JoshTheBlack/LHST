//! Titles that visitors and other apps have asked for, waiting for an editor to add or dismiss them.
//!
//! A request never changes a tracker. Everything in one was written by a stranger, so it is cut to a
//! sensible length and only ever shown as text.

use crate::{
    App,
    auth::{Editor, Submitted, User, now},
    crypto,
    dates::dated,
    db::{int, json, parsed, text},
    error::{Fail, Res, Why},
    model::Row,
    outgoing::Event,
    pages::{on_tmdb, page, poster},
    store::Title,
    tmdb::{self, Hit, Item, Kind, is_image_path, s, season_number},
    tracker::{Content, NewEntry, text_in, web_link},
    vals,
};
use axum::{
    extract::State,
    response::{Html, Redirect},
};
use maud::{Html as Markup, html};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::time::{sleep, timeout};
use utoipa::ToSchema;

/// The most requests that can wait at once.
const ROOM: usize = 500;
/// The most people and webhooks named on one line.
const NAMES: usize = 20;
/// How long a sender or a page may be kept waiting for the trackers to be read. They can be in Notion.
const PATIENCE: Duration = Duration::from_secs(3);

/// How many requests are waiting, for the navigation.
pub static WAITING: AtomicUsize = AtomicUsize::new(0);

/// What a sender may post to a webhook. Other fields are ignored.
#[derive(Deserialize, ToSchema)]
#[allow(dead_code)]
pub struct Incoming {
    /// What happened. Left out, `watching`, `new` and `request` ask for the title. `test` only checks that the address works. Anything else is ignored.
    event: Option<String>,
    /// Needed unless there is a `tmdb_id`.
    title: Option<String>,
    /// `show`, `tv` or `series`, or `movie` or `film`. Only a season's request can do without.
    r#type: Option<String>,
    /// As a number or as text.
    tmdb_id: Option<u64>,
    /// Leave out for films. For a show without one, the editor chooses.
    season: Option<u32>,
    year: Option<i64>,
    /// When the season starts or the film is out, as `2026-01-31`.
    starts: Option<String>,
    network: Option<String>,
    overview: Option<String>,
    /// Only used if it is one of TMDB's. The app otherwise finds its own.
    poster: Option<String>,
    /// Who is asking, as the other app calls them.
    person: Option<String>,
    /// The title's page in the other app. Must be https.
    link: Option<String>,
}

/// What became of something a sender posted.
#[derive(Debug, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Queued,
    /// Someone asked before. If this was another person, their name was added.
    AlreadyWaiting,
    AlreadyOnTracker,
    /// There was nothing to do.
    Ignored,
}

/// A title someone asked for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Wish {
    /// Can be empty for a moment, until TMDB has been asked about the number.
    pub title: String,
    pub kind: Kind,
    pub tmdb_id: Option<u64>,
    /// Nothing for a movie, or when the sender didn't say.
    pub season: Option<u32>,
    pub year: Option<i64>,
    pub starts: Option<String>,
    pub network: Option<String>,
    pub overview: Option<String>,
    /// TMDB image path, for example `/abc.jpg`.
    pub poster: Option<String>,
    /// The title's page in the app it came from.
    pub link: Option<String>,
    /// Who asked for it.
    pub people: Vec<String>,
    /// The names of the webhooks it came through, or the page it was suggested on.
    pub through: Vec<String>,
}

pub struct Asked {
    pub id: String,
    pub created: i64,
    /// Zero while it waits.
    pub dismissed: i64,
    /// Whether TMDB has been asked about it.
    looked: bool,
    pub wish: Wish,
}

/// What tells one title and season from another.
struct Key {
    kind: Kind,
    id: Option<u64>,
    name: String,
    season: Option<u32>,
    year: Option<i64>,
}

impl Key {
    fn new(kind: Kind, id: Option<u64>, title: &str, season: Option<u32>, year: Option<i64>) -> Self {
        // Apps differ in punctuation, such as straight and curly apostrophes.
        let name: String = title.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        let name = if name.is_empty() { title.trim().to_lowercase() } else { name };
        Self { kind, id, name, season: season.filter(|_| kind == Kind::Tv), year }
    }

    /// A title as a tracker lists it. Shows without a season label have one season.
    fn listed(item: &str, title: &str, category: &str, season: &str, start: &str) -> Self {
        let item = Item::read(item);
        let kind = item.map_or(if category.contains("Movie") { Kind::Movie } else { Kind::Tv }, |i| i.kind);
        let season = item.and_then(|i| i.season).unwrap_or_else(|| season_number(season));
        Self::new(kind, item.map(|i| i.id), title, Some(season), start.get(..4).and_then(|y| y.parse().ok()))
    }

    fn same_title(&self, o: &Key) -> bool {
        // Films share names more than shows do. A show's year can be its first or this season's, so it says nothing.
        let years = self.kind == Kind::Tv || self.year.zip(o.year).is_none_or(|(a, b)| a.abs_diff(b) <= 1);
        self.kind == o.kind
            && match (self.id, o.id) {
                (Some(a), Some(b)) => a == b,
                _ => !self.name.is_empty() && self.name == o.name && years,
            }
    }

    fn same(&self, o: &Key) -> bool {
        self.season == o.season && self.same_title(o)
    }
}

/// A value as one line of plain text, or nothing.
pub fn line(v: &Value, most: usize) -> Option<String> {
    let v = match v {
        Value::String(v) => v.clone(),
        // Some titles are numbers.
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let v = v.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    let v: String = v.chars().take(most).collect();
    (!v.is_empty()).then_some(v)
}

fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// Reads what a sender posted. Nothing if it isn't a request at all.
pub fn read(body: &[u8]) -> Res<Option<Wish>> {
    let v: Map<String, Value> = serde_json::from_slice(body).map_err(|_| Fail::bad("Send one JSON object."))?;
    let get = |name: &str| v.get(name).unwrap_or(&Value::Null);
    // Looked at first, because a test or other news can have anything in the rest.
    match get("event") {
        Value::Null => {}
        Value::String(e) if matches!(e.trim().to_lowercase().as_str(), "" | "watching" | "new" | "request") => {}
        _ => return Ok(None),
    }
    let season = number(get("season")).and_then(|n| u32::try_from(n).ok()).filter(|n| (1..=200).contains(n));
    let kind = match line(get("type"), 20).unwrap_or_default().to_lowercase().as_str() {
        "show" | "tv" | "series" => Kind::Tv,
        "movie" | "film" => Kind::Movie,
        "" if season.is_some() => Kind::Tv,
        _ => return Err(Fail::bad("“type” must be show or movie.")),
    };
    let tmdb_id = number(get("tmdb_id")).filter(|n| (1..=u64::from(u32::MAX)).contains(n));
    let title = line(get("title"), 190).unwrap_or_default();
    if title.is_empty() && tmdb_id.is_none() {
        return Err(Fail::bad("Send a “title” or a “tmdb_id”."));
    }
    let on_tmdb = |p: &str| p.strip_prefix("https://image.tmdb.org/t/p/")?.split_once('/').map(|(_, file)| format!("/{file}")).filter(|p| is_image_path(p));
    Ok(Some(Wish {
        title,
        kind,
        tmdb_id,
        season: season.filter(|_| kind == Kind::Tv),
        year: number(get("year")).and_then(|y| i64::try_from(y).ok()).filter(|y| (1870..=2200).contains(y)),
        starts: tmdb::day(get("starts")).map(|d| d.to_string()),
        network: line(get("network"), 80),
        overview: line(get("overview"), 1000),
        poster: get("poster").as_str().and_then(on_tmdb),
        link: s(get("link")).filter(|l| l.len() <= 500 && web_link(l, true).is_ok()),
        people: line(get("person"), 60).into_iter().collect(),
        through: vec![],
    }))
}

impl Wish {
    /// One that TMDB will say the rest about.
    pub fn of(kind: Kind, id: u64, season: Option<u32>, person: Option<String>) -> Self {
        let people = person.into_iter().collect();
        Self { title: String::new(), kind, tmdb_id: Some(id), season, year: None, starts: None, network: None, overview: None, poster: None, link: None, people, through: vec![] }
    }

    fn key(&self) -> Key {
        Key::new(self.kind, self.tmdb_id, &self.title, self.season, self.year)
    }

    /// Takes over what another request for the same title adds to this one.
    fn join(&mut self, o: Wish) {
        for (mine, theirs) in [(&mut self.people, o.people), (&mut self.through, o.through)] {
            for t in theirs {
                if mine.len() < NAMES && !mine.iter().any(|m| m.to_lowercase() == t.to_lowercase()) {
                    mine.push(t);
                }
            }
        }
        if self.title.is_empty() {
            self.title = o.title;
        }
        self.tmdb_id = self.tmdb_id.or(o.tmdb_id);
        self.year = self.year.or(o.year);
        for (mine, theirs) in
            [(&mut self.starts, o.starts), (&mut self.network, o.network), (&mut self.overview, o.overview), (&mut self.poster, o.poster), (&mut self.link, o.link)]
        {
            if mine.is_none() {
                *mine = theirs;
            }
        }
    }

    fn name(&self) -> String {
        match self.tmdb_id {
            Some(id) if self.title.is_empty() => format!("Number {id} on TMDB"),
            _ => self.title.clone(),
        }
    }

    /// Its name and season, the way the activity list has them.
    pub fn told(&self) -> String {
        format!("“{}”{}", self.name(), self.season.map_or(String::new(), |n| format!(", season {n}")))
    }
}

impl Asked {
    /// Where an editor adds it. Carrying the ID along is how it is known to be done when the title's name on TMDB is another.
    pub fn add_link(&self) -> String {
        let w = &self.wish;
        match (w.tmdb_id, w.season) {
            (Some(id), Some(n)) => format!("/add/{}/{id}/{n}?request={}", w.kind.path(), self.id),
            (Some(id), None) => format!("/add/{}/{id}?request={}", w.kind.path(), self.id),
            (None, _) => format!("/add?{}", url::form_urlencoded::Serializer::new(String::new()).append_pair("q", &w.title).append_pair("request", &self.id).finish()),
        }
    }
}

/// A moment the browser shows in its owner's time zone.
pub fn moment(t: i64) -> Markup {
    let at = jiff::Timestamp::from_second(t).map(|t| t.to_string()).unwrap_or_default();
    dated(&at)
}

impl App {
    async fn all_requests(&self) -> Res<Vec<Asked>> {
        let rows = self.db().rows("SELECT id, created, dismissed, looked, data FROM requests ORDER BY created DESC, id", &[]).await?;
        let read = |r| {
            let wish = serde_json::from_str(&text(r, "data")).ok()?;
            Some(Asked { id: text(r, "id"), created: int(r, "created"), dismissed: int(r, "dismissed"), looked: int(r, "looked") != 0, wish })
        };
        let all: Vec<Asked> = rows.iter().filter_map(read).collect();
        WAITING.store(all.iter().filter(|r| r.dismissed == 0).count(), Relaxed);
        Ok(all)
    }

    /// Those waiting and those that were dismissed, each newest first.
    pub async fn requests(&self) -> Res<(Vec<Asked>, Vec<Asked>)> {
        // Trackers that can't be read now are read again later, and the queue is of use meanwhile.
        if let Ok(Err(f)) = timeout(PATIENCE, self.drop_listed()).await {
            f.log();
        }
        let (waiting, mut dismissed) = self.sorted_requests().await?;
        dismissed.sort_by_key(|r| std::cmp::Reverse(r.dismissed));
        Ok((waiting, dismissed))
    }

    async fn sorted_requests(&self) -> Res<(Vec<Asked>, Vec<Asked>)> {
        Ok(self.all_requests().await?.into_iter().partition(|r| r.dismissed == 0))
    }

    /// Notes which of these are on a tracker, by name too, as titles that came from Notion may not have TMDB's number.
    pub async fn mark_listed(&self, hits: &mut [Hit]) -> Res<()> {
        if !self.own() {
            // Reading Notion for every visitor's search would use up the requests that editors need.
            return self.mark_added(hits).await;
        }
        let listed = self.listed().await?;
        for h in hits {
            let key = Key::new(h.kind, Some(h.tmdb_id), &h.title, None, h.year.parse().ok());
            let mut seasons: Vec<u32> = listed.iter().filter(|t| key.same_title(t)).map(|t| t.season.unwrap_or(0)).collect();
            seasons.sort();
            seasons.dedup();
            h.added = seasons.into_iter().map(|n| if n == 0 { "Movie".into() } else { format!("S{n:02}") }).collect();
        }
        Ok(())
    }

    /// How many of those waiting came this way.
    pub async fn waiting_through(&self, way: &str) -> Res<usize> {
        Ok(self.sorted_requests().await?.0.iter().filter(|r| r.wish.through.iter().any(|t| t == way)).count())
    }

    pub async fn request(&self, id: &str) -> Res<Option<Wish>> {
        let row = self.db().row("SELECT data FROM requests WHERE id = ?", vals![id]).await?;
        Ok(row.and_then(|r| serde_json::from_str(&text(&r, "data")).ok()))
    }

    async fn save_wish(&self, id: &str, wish: &Wish, looked: bool) -> Res<()> {
        self.db().run("UPDATE requests SET data = ?, looked = ? WHERE id = ?", vals![json(wish), i64::from(looked), id]).await?;
        Ok(())
    }

    /// Every title on the trackers.
    async fn listed(&self) -> Res<Vec<Key>> {
        if self.own() {
            // Only what is compared, because this is read each time something arrives.
            let rows = self.db().rows("SELECT item, data FROM titles WHERE removed = 0", &[]).await?;
            let key = |r| {
                let t = Title { item: text(r, "item"), data: parsed(&text(r, "data")), ..Default::default() };
                Key::listed(&t.item, &t.one("Title"), &t.one("Category"), &t.one("Season"), &t.start().map_or(String::new(), |d| d.to_string()))
            };
            return Ok(rows.iter().map(key).collect());
        }
        // Notion's rows don't have TMDB's number, but the app remembers it for those it added.
        let rows = self.db().rows("SELECT page_id, item FROM entries WHERE page_id <> ''", &[]).await?;
        let items: HashMap<String, String> = rows.iter().map(|r| (text(r, "page_id"), text(r, "item"))).collect();
        let mut out = vec![];
        for t in self.trackers().await? {
            let key = |r: &Row| Key::listed(items.get(&r.page_id).map_or("", |i| i), &r.title, &r.category, &r.season, &r.start);
            out.extend(self.tracker_rows(&t.source).await?.iter().map(key));
        }
        Ok(out)
    }

    /// Puts a title in the queue, unless it's there already, on a tracker or was dismissed before.
    pub async fn ask(&self, webhook: &str, mut wish: Wish) -> Res<Outcome> {
        let key = wish.key();
        // Without an answer in time it is queued, and taken off again later if it turns out to be listed.
        match timeout(PATIENCE, self.listed()).await {
            Ok(Ok(all)) if all.iter().any(|t| key.same(t)) => return Ok(Outcome::AlreadyOnTracker),
            Ok(Err(f)) => f.log(),
            _ => {}
        }
        wish.through.push(webhook.into());
        // The same thing can arrive twice at once.
        let _only = self.asking.lock().await;
        let (waiting, dismissed) = self.sorted_requests().await?;
        if let Some(r) = waiting.iter().find(|r| key.same(&r.wish.key())) {
            let mut all = r.wish.clone();
            all.join(wish);
            if all != r.wish {
                // A number that was missing until now is something TMDB can be asked about.
                self.save_wish(&r.id, &all, r.looked && all.tmdb_id == r.wish.tmdb_id).await?;
                self.asked.notify_one();
            }
            return Ok(Outcome::AlreadyWaiting);
        }
        if dismissed.iter().any(|r| key.same(&r.wish.key())) {
            return Ok(Outcome::Ignored);
        }
        if waiting.len() >= ROOM {
            return Err(Fail::busy(3600, "Too many requests are waiting for an editor. Try again later."));
        }
        let id = crypto::id();
        self.db().run("INSERT INTO requests (id, created, dismissed, looked, data) VALUES (?, ?, 0, 0, ?)", vals![&id, now(), json(&wish)]).await?;
        WAITING.fetch_add(1, Relaxed);
        self.asked.notify_one();
        self.tell(Event::Request, &id).await;
        Ok(Outcome::Queued)
    }

    /// Takes a request off the queue, or puts one back. False if it wasn't there.
    pub async fn dismiss_request(&self, by: &User, id: &str, yes: bool) -> Res<bool> {
        let _only = self.asking.lock().await;
        let Some(wish) = self.request(id).await? else { return Ok(false) };
        let changed = match yes {
            true => self.db().run("UPDATE requests SET dismissed = ? WHERE id = ? AND dismissed = 0", vals![now(), id]).await?,
            false => self.db().run("UPDATE requests SET dismissed = 0 WHERE id = ? AND dismissed > 0", vals![id]).await?,
        } > 0;
        if changed {
            let what = if yes { format!("Dismissed the request for {}", wish.told()) } else { format!("Put the request for {} back", wish.told()) };
            self.record(&by.name, &what).await;
            self.all_requests().await?;
        }
        Ok(changed)
    }

    /// Takes what was just added off the queue. The title is saved by now, so trouble here is only logged, and
    /// `drop_listed` gets another chance at it.
    pub async fn answered(&self, by: &User, e: &NewEntry) {
        let one = |f: &str| text_in(&e.values, f);
        let season = e.season.or_else(|| Some(season_number(one("Season"))));
        let start = match e.values.get("Air Dates") {
            Some(Content::Range { start, .. }) => start.get(..4).and_then(|y| y.parse().ok()),
            _ => None,
        };
        let key = Key::new(e.kind, e.tmdb_id, one("Title"), season, start);
        let done = |r: &Asked| {
            let k = r.wish.key();
            // Any season will do for whoever didn't say which.
            e.request.as_deref() == Some(&r.id) || key.same(&k) || (k.season.is_none() && key.same_title(&k))
        };
        let tidy = async {
            for r in self.sorted_requests().await?.0.iter().filter(|r| done(r)) {
                let from = if r.wish.people.is_empty() { String::new() } else { format!(" from {}", r.wish.people.join(", ")) };
                self.finish(&r.id, &by.name, format!("Answered the request{from} for {} by adding it", r.wish.told())).await?;
            }
            Ok(())
        };
        let _ = tidy.await.map_err(|f: Fail| f.log());
    }

    async fn finish(&self, id: &str, who: &str, what: String) -> Res<()> {
        // Someone else may have been quicker.
        if self.db().run("DELETE FROM requests WHERE id = ? AND dismissed = 0", vals![id]).await? > 0 {
            WAITING.try_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1))).ok();
            self.record(who, &what).await;
        }
        Ok(())
    }

    /// Takes titles off the queue that reached a tracker some other way.
    async fn drop_listed(&self) -> Res<()> {
        let (waiting, _) = self.sorted_requests().await?;
        if waiting.is_empty() {
            return Ok(());
        }
        let listed = self.listed().await?;
        for r in waiting {
            let key = r.wish.key();
            if listed.iter().any(|t| key.same(t)) {
                self.finish(&r.id, "The app", format!("Closed the request for {}, because it's on a tracker now", r.wish.told())).await?;
            }
        }
        Ok(())
    }

    /// Asks TMDB for what senders left out.
    async fn look_up(&self) -> Res<()> {
        for r in self.all_requests().await? {
            let (Some(id), false, 0) = (r.wish.tmdb_id, r.looked, r.dismissed) else { continue };
            let found = match self.title(r.wish.kind, id).await {
                Err(f) if f.status == 404 => None,
                d => {
                    let d = d?;
                    let season = match r.wish.season {
                        // Not every season is listed there yet.
                        Some(n) => self.season(id, n).await.or_else(|f| if f.status == 404 { Ok(Value::Null) } else { Err(f) })?,
                        None => Value::Null,
                    };
                    Some((d, season))
                }
            };
            let _only = self.asking.lock().await;
            let Some(mut wish) = self.request(&r.id).await?.filter(|w| w.tmdb_id == Some(id)) else { continue };
            match found {
                Some((d, season)) => wish.fill_in(&d, &season),
                // Searching by name is of more use than a number that leads nowhere.
                None if !wish.title.is_empty() => wish.tmdb_id = None,
                None => {}
            }
            self.save_wish(&r.id, &wish, true).await?;
            drop(_only);
            sleep(Duration::from_millis(300)).await;
        }
        Ok(())
    }
}

impl Wish {
    pub fn fill_in(&mut self, d: &Value, season: &Value) {
        let (name, date) = if self.kind == Kind::Tv { ("name", "first_air_date") } else { ("title", "release_date") };
        // What the number stands for is what gets added, whatever the sender called it.
        if let Some(t) = line(&d[name], 190) {
            self.title = t;
        }
        let path = |v: &Value| s(&v["poster_path"]).filter(|p| is_image_path(p));
        self.poster = path(season).or_else(|| path(d)).or(self.poster.take());
        // A show's first date is no use for a season that has none yet.
        let starts = if self.kind == Kind::Tv && self.season != Some(1) { &season["air_date"] } else { &d[date] };
        let facts = [
            (&mut self.starts, tmdb::day(&season["air_date"]).or_else(|| tmdb::day(starts)).map(|d| d.to_string())),
            (&mut self.network, line(&d["networks"][0]["name"], 80)),
            (&mut self.overview, line(&season["overview"], 1000).or_else(|| line(&d["overview"], 1000))),
        ];
        for (mine, theirs) in facts {
            if mine.is_none() {
                *mine = theirs;
            }
        }
        self.year = self.year.or_else(|| tmdb::day(&d[date]).map(|d| i64::from(d.year())));
    }
}

/// Runs for as long as the app does.
pub async fn keep_up(app: Arc<App>) {
    loop {
        for done in [app.drop_listed().await, app.look_up().await] {
            // Without a TMDB key the queue works too, just with less to show.
            if let Err(f) = done
                && f.why != Why::NotSetUp
            {
                f.log();
            }
        }
        tokio::select! { _ = app.asked.notified() => {}, _ = sleep(Duration::from_secs(300)) => {} }
    }
}

// ---- Page ----

pub async fn show(State(app): State<Arc<App>>, Editor(user): Editor) -> Res<Html<String>> {
    let (waiting, dismissed) = app.requests().await?;
    let about = |r: &Asked| {
        let w = &r.wish;
        html! {
            (poster(w.poster.as_ref()))
            span .what {
                strong { (w.name()) }
                small {
                    @match (w.kind, w.season) {
                        (Kind::Movie, _) => { "Movie" }
                        (_, Some(n)) => { "Season " (n) }
                        _ => { "Season not given" }
                    }
                    @if let Some(n) = &w.network { " · " (n) }
                    @if let Some(d) = &w.starts { " · " (dated(d)) } @else if let Some(y) = w.year { " · " (y) }
                    @if let Some(id) = w.tmdb_id { " · " (on_tmdb(w.kind, id)) }
                }
                small {
                    @if !w.people.is_empty() { "Asked for by " (w.people.join(", ")) " " } @else { "Asked for " }
                    "through " (w.through.join(", ")) " · " (moment(r.created))
                    @if let Some(l) = &w.link { " · " a href=(l) target="_blank" rel="noopener noreferrer" { "Its page there\u{a0}↗" } }
                }
            }
        }
    };
    Ok(page(
        &user,
        "Requests",
        "/requests",
        html! {
            h1 { "Requests" }
            p .soft { "Titles that visitors suggested and other apps asked for. Nothing is on the tracker until you add it, and a title leaves this list once it's saved." }
            @if waiting.is_empty() {
                p .empty { "Nothing is waiting." @if user.admin { " Another app can send titles here through a " a href="/admin/webhooks" { "webhook" } "." } }
            } @else {
                ul .list.panel {
                    @for r in &waiting {
                        li .row {
                            (about(r))
                            a .button href=(r.add_link()) { "Add to tracker" }
                            (crate::admin::row_button(&user, "/requests", "dismiss", &r.id, "Dismiss"))
                        }
                    }
                }
            }
            @if !dismissed.is_empty() {
                details {
                    summary { "Dismissed (" (dismissed.len()) ")" }
                    p .soft { "These don't come back when they're asked for again." }
                    ul .list.panel { @for r in &dismissed { li .row { (about(r)) (crate::admin::row_button(&user, "/requests", "restore", &r.id, "Put back")) } } }
                }
            }
        },
    ))
}

pub async fn change(State(app): State<Arc<App>>, s: Submitted) -> Res<Redirect> {
    let dismiss = match s.form.get("do") {
        "dismiss" => true,
        "restore" => false,
        _ => return Err(Fail::bad("The form was not understood.")),
    };
    // Pressed twice, or by two people, it is done either way.
    app.dismiss_request(&s.user, s.form.get("id"), dismiss).await?;
    Ok(Redirect::to("/requests"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sent(v: Value) -> Wish {
        read(v.to_string().as_bytes()).unwrap().unwrap()
    }

    #[test]
    fn requests_are_read() {
        let w = sent(json!({"event": "watching", "text": "x", "title": " Silo ", "type": "show", "tmdb_id": "125988", "season": 2, "year": 2023, "starts": "2024-11-15",
            "network": "Apple TV+", "person": "Josh", "poster": "https://wsrv.nl/?url=x", "link": "https://calendar.example.com/title/1", "simkl_id": null, "at": 1, "allowed_mentions": {"parse": []}}));
        assert_eq!((w.title.as_str(), w.kind, w.tmdb_id, w.season, w.starts.as_deref()), ("Silo", Kind::Tv, Some(125988), Some(2), Some("2024-11-15")));
        assert_eq!((w.poster, w.link.is_some(), w.people), (None, true, vec!["Josh".to_string()]));
        let w = sent(json!({"title": "Dune", "type": "film", "season": 3, "poster": "https://image.tmdb.org/t/p/w500/a.jpg"}));
        assert_eq!((w.kind, w.season, w.poster.as_deref()), (Kind::Movie, None, Some("/a.jpg")));
        assert_eq!(sent(json!({"title": 1883, "season": "1"})).title, "1883");
    }

    #[test]
    fn other_news_is_ignored() {
        for v in [json!({"event": "test"}), json!({"event": "unwatched", "title": "X", "type": "show"}), json!({"event": 5}), json!({"event": "Finished"})] {
            assert_eq!(read(v.to_string().as_bytes()).unwrap(), None, "{v}");
        }
        for v in ["", "[]", "\"x\"", "{", "{}", r#"{"title":"X"}"#, r#"{"title":"X","type":"person"}"#, r#"{"title":" ","type":"show"}"#, r#"{"tmdb_id":0,"type":"show"}"#] {
            assert_eq!(read(v.as_bytes()).unwrap_err().status, 400, "{v}");
        }
    }

    #[test]
    fn what_strangers_write_is_cut_down() {
        let w = sent(
            json!({"title": format!("a\u{0}b\n\tc{}", "é".repeat(500)), "type": "tv", "season": 0, "year": -5, "starts": "soonésoonés", "link": "javascript:alert(1)", "poster": "https://image.tmdb.org/t/p/w500/../x.jpg", "person": ["x"]}),
        );
        assert!(w.title.starts_with("a b cé") && w.title.chars().count() == 190);
        assert_eq!((w.season, w.year, w.starts, w.link, w.poster, w.people.len()), (None, None, None, None, None, 0));
        assert_eq!(sent(json!({"title": "x", "type": "tv", "link": "http://a.test"})).link, None);
    }

    #[test]
    fn titles_are_told_apart() {
        let key = |v: Value| sent(v).key();
        let silo = key(json!({"title": "Silo", "type": "tv", "tmdb_id": 5, "season": 2}));
        assert!(silo.same(&key(json!({"title": "Other name", "type": "tv", "tmdb_id": 5, "season": 2}))));
        assert!(silo.same(&key(json!({"title": "SILO", "type": "tv", "season": 2}))), "by name when one has no number");
        assert!(!silo.same(&key(json!({"title": "Silo", "type": "tv", "tmdb_id": 6, "season": 2}))));
        assert!(!silo.same(&key(json!({"title": "Silo", "type": "tv", "tmdb_id": 5, "season": 1}))));
        assert!(!silo.same(&key(json!({"title": "Silo", "type": "movie", "tmdb_id": 5}))));
        assert!(!key(json!({"tmdb_id": 1, "type": "movie"})).same(&key(json!({"title": "X", "type": "movie"}))), "no name to go by");
        let dune = |y: u32| key(json!({"title": "Dune", "type": "movie", "year": y}));
        assert!(dune(2021).same(&dune(2022)) && !dune(2021).same(&dune(1984)));
        assert!(silo.same(&Key::listed("tv:5:2", "Silo", "Television", "S02", "2024-11-15")));
        assert!(silo.same(&Key::listed("hand:x1", "Silo", "Television", "S02", "")));
        assert!(!silo.same(&Key::listed("", "Silo", "Television", "", "")));
        assert!(dune(2021).same(&Key::listed("", "Dune", "DTS Movie", "", "2021-10-22")));
    }

    #[test]
    fn people_are_added_once() {
        let mut w = sent(json!({"title": "X", "type": "tv", "season": 1, "person": "Josh"}));
        w.join(sent(json!({"title": "X", "type": "tv", "season": 1, "person": "josh"})));
        w.join(sent(json!({"title": "X", "type": "tv", "season": 1, "person": "Anna", "tmdb_id": 7})));
        assert_eq!((w.people, w.tmdb_id), (vec!["Josh".to_string(), "Anna".into()], Some(7)));
    }

    #[test]
    fn tmdb_fills_the_gaps() {
        let mut w = sent(json!({"title": "Wrong", "type": "tv", "season": 2, "tmdb_id": 7, "network": "Mine"}));
        w.fill_in(
            &json!({"name": "Right", "first_air_date": "2020-01-01", "poster_path": "/show.jpg", "networks": [{"name": "HBO"}], "overview": "o"}),
            &json!({"air_date": null, "poster_path": "/s2.jpg"}),
        );
        assert_eq!((w.title.as_str(), w.network.as_deref(), w.poster.as_deref(), w.starts, w.overview.as_deref()), ("Right", Some("Mine"), Some("/s2.jpg"), None, Some("o")));
    }
}
