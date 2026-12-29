//! Turns TMDB data into suggested tracker values, checks what a person submits, and adds the row.

use crate::{
    App,
    auth::{User, now},
    crypto,
    db::{int, text},
    error::{Fail, Res},
    logos::{self, Logo},
    model::{Field, Row},
    outgoing::Event,
    refresh::Why,
    store::Title,
    tmdb::{self, Kind, day, is_image_path, list, s},
    vals,
};
use jiff::{ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use utoipa::ToSchema;

/// Notion rejects any single piece of text longer than this.
pub const CHUNK: usize = 2000;
pub const MAX_VIDEOS: usize = 4;
const MAX_TEXT: usize = 10_000;

#[derive(Clone, Serialize, ToSchema)]
pub struct Tracker {
    pub id: String,
    pub name: String,
    pub year: i64,
    pub main: bool,
    #[serde(skip)]
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum Content {
    Range { start: String, end: Option<String> },
    Many(Vec<String>),
    One(String),
}

pub type Values = BTreeMap<String, Content>;

/// A field's text, trimmed. Blank when it has none, or holds a list or dates.
pub fn text_in<'a>(values: &'a Values, field: &str) -> &'a str {
    match values.get(field) {
        Some(Content::One(v)) => v.trim(),
        _ => "",
    }
}

#[derive(Serialize, ToSchema)]
pub struct Draft {
    pub kind: Kind,
    /// Nothing for a title that isn't on TMDB.
    pub tmdb_id: Option<u64>,
    pub season: Option<u32>,
    pub heading: String,
    /// Suggested values, keyed by the tracker's field names.
    pub values: Values,
    /// Reasons to look twice at a field, keyed by field name.
    pub notes: BTreeMap<String, String>,
    pub cover: Option<String>,
    /// Path of TMDB's poster, when it's sure to be for this season. The app draws it in place of missing artwork.
    pub poster: Option<String>,
    /// TMDB image paths to choose a cover from.
    pub backdrops: Vec<String>,
    /// Trailers and teasers to choose from, the likeliest first.
    pub videos: Vec<Video>,
    /// Descriptions to choose from. The season's own comes before the show's.
    pub texts: Vec<Text>,
    pub fields: Vec<Field>,
    /// A matching row already in the tracker.
    pub existing: Option<Row>,
    /// The tracker this would go to, chosen by start date unless one was asked for.
    pub tracker: Tracker,
    /// Set when the title starts in a year that has no tracker yet, and somebody has to set one up first. `tracker` is then only a stand-in.
    pub missing_year: Option<i64>,
    /// Years that have no tracker yet and get one when this is added.
    pub makes_years: Vec<i64>,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct Video {
    pub url: String,
    pub name: String,
    /// `Trailer` or `Teaser`.
    #[serde(rename = "type")]
    pub kind: String,
    pub published: String,
    /// The season it belongs to, when TMDB or its name says so.
    pub season: Option<u32>,
}

#[derive(Serialize, ToSchema)]
pub struct Text {
    /// `season`, `title` or `tagline`.
    pub from: &'static str,
    pub label: String,
    pub text: String,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct NewEntry {
    /// Tracker ID. Leave out to choose by start date.
    #[serde(default)]
    pub tracker: Option<String>,
    pub kind: Kind,
    /// Leave out for a title that isn't on TMDB.
    #[serde(default)]
    pub tmdb_id: Option<u64>,
    #[serde(default)]
    pub season: Option<u32>,
    /// An https image address.
    #[serde(default)]
    pub cover: Option<String>,
    /// Links to videos shown on the row's page, at most four. Left empty, the Trailer field's video is shown.
    #[serde(default)]
    pub videos: Vec<String>,
    /// Keyed by the tracker's field names. Dates are `{"start": "2026-01-31", "end": "2026-02-28"}`.
    pub values: Values,
    /// Fields allowed to gain a dropdown option the tracker does not have yet.
    #[serde(default)]
    pub new_options: Vec<String>,
    /// Add the row even though the tracker seems to have it already.
    #[serde(default)]
    pub allow_duplicate: bool,
    /// ID of the request this answers. A request for the same title and season is found without it, so it's only needed
    /// for one that has another name or no season.
    #[serde(default)]
    pub request: Option<String>,
}

impl NewEntry {
    fn start(&self) -> Option<Date> {
        match self.values.get("Air Dates") {
            Some(Content::Range { start, .. }) => start.parse().ok(),
            _ => None,
        }
    }

    pub fn mismatches(&self, t: &Tracker) -> Vec<String> {
        mismatches(&self.values, t)
    }

    /// Works out what follows from the start date, where it was left blank. TBD is a choice and stays.
    pub fn fill_in(&mut self, tracker_year: i64, fields: &[Field]) {
        let one = |f: &str| text_in(&self.values, f);
        let start = self.start();
        let (quarter, year) = start.map_or(("TBD".into(), tracker_year.to_string()), |s| quarter_year(s, tracker_year));
        let day = if one("Category") == "Television" { start.map_or("TBD", week_day) } else { "" };
        let blank: Vec<(&str, String)> = [("Quarter", quarter), ("Year", year), ("Week Day", day.into())]
            .into_iter()
            .filter(|(f, v)| !v.is_empty() && one(f).is_empty() && fields.iter().any(|x| x.name == *f))
            .collect();
        for (f, v) in blank {
            self.values.insert(f.into(), Content::One(v));
            self.new_options.push(f.into());
        }
    }

    /// What tells this title from others: its TMDB number, or its name and season when it has none.
    fn item(&self) -> String {
        let one = |f: &str| text_in(&self.values, f).to_lowercase();
        match self.tmdb_id {
            Some(id) => tmdb::Item { kind: self.kind, id, season: self.season }.to_string(),
            None => format!("{BY_HAND}{}", crypto::hash(&format!("{}\0{}\0{}", self.kind.path(), one("Title"), one("Season")))),
        }
    }
}

const BY_HAND: &str = "hand:x";

/// Whether an item was added without TMDB.
pub fn by_hand(item: &str) -> bool {
    item.starts_with(BY_HAND)
}

/// Calculated fields that no longer agree with the start date, usually because only the date was edited.
pub fn mismatches(values: &Values, t: &Tracker) -> Vec<String> {
    let Some(Content::Range { start, .. }) = values.get("Air Dates") else { return vec![] };
    let Ok(start) = start.parse::<Date>() else { return vec![] };
    let (quarter, year) = quarter_year(start, t.year);
    let day = week_day(start);
    [("Quarter", quarter.as_str()), ("Year", year.as_str()), ("Week Day", day)]
        .into_iter()
        .filter_map(|(f, want)| match values.get(f) {
            // Binge and TBD are choices about the schedule, not weekdays that could be wrong.
            Some(Content::One(v)) if v != want && !v.is_empty() && !(f == "Week Day" && !DAYS.contains(&v.as_str())) => {
                Some(format!("{f} says {v}, but the start date suggests {want}."))
            }
            _ => None,
        })
        .collect()
}

#[derive(Serialize, ToSchema)]
pub struct Added {
    pub page_id: String,
    pub url: String,
    /// The same show in the other years it runs through.
    pub also: Vec<AlsoAdded>,
    /// Why it couldn't be put in one of them, if so. The rest was saved.
    pub problem: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct AlsoAdded {
    pub year: i64,
    pub page_id: String,
    pub url: String,
}

/// A row someone has just added, for showing it back to them.
pub struct JustAdded {
    pub row: Row,
    /// The trackers it went to, by year when there are several.
    pub to: String,
    pub can_undo: bool,
}

const FOLLOWS: &str = "Left blank, the quarter, year and weekday are worked out from the first date.";

/// The tracker's catch-all platform. Its logo differs from title to title, so it is never kept.
pub const OTHER: &str = "Other";

const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

pub fn week_day(d: Date) -> &'static str {
    DAYS[d.weekday().to_monday_zero_offset() as usize]
}

fn plus(d: Date, days: usize) -> Date {
    // Stops at the calendar's end instead of failing, since TMDB's dates are outside our control.
    d.saturating_add((days as i64).min(4000).days())
}

struct Schedule {
    start: Date,
    end: Date,
    week_day: String,
    initial: String,
    note: Option<&'static str>,
}

/// `dates` holds one entry per episode, in order, with `None` for episodes TMDB has no date for.
fn schedule(dates: &[Option<Date>]) -> Option<Schedule> {
    let start = (*dates.first()?)?;
    let first = dates.iter().filter(|d| **d == Some(start)).count();
    if first == dates.len() && first > 1 {
        // The tracker shows a full-season drop as one week.
        return Some(Schedule { start, end: plus(start, 7), week_day: "Binge".into(), initial: "Binge".into(), note: None });
    }
    let last = dates.last().copied().flatten();
    Some(Schedule {
        start,
        end: last.unwrap_or(plus(start, 7 * (dates.len() - first))),
        week_day: week_day(start).into(),
        initial: format!("{first}ep"),
        note: last.is_none().then_some("TMDB doesn't have every episode date yet. The end date assumes one episode a week."),
    })
}

/// Shows that began the year before are filed under Q1 of the tracker's year.
pub fn quarter_year(start: Date, tracker_year: i64) -> (String, String) {
    let y = start.year() as i64;
    if y < tracker_year { ("Q1".into(), format!("{y}-{tracker_year}")) } else { (format!("Q{}", (start.month() + 2) / 3), y.to_string()) }
}

fn episodes(n: u64) -> String {
    match n {
        0 => "TBD".into(),
        1 => "1ep".into(),
        n => format!("{n}eps"),
    }
}

fn names(v: &Value) -> Vec<&str> {
    list(v).iter().filter_map(|n| n["name"].as_str()).collect()
}

/// How TMDB's company names begin, and the tracker's name for each. Sub-brands come before the studios that own them.
const STUDIOS: &[(&str, &str)] = &[
    ("Marvel Studios", "Disney (MCU)"),
    ("Lucasfilm", "Disney (Star Wars)"),
    ("Pixar", "Disney (Pixar)"),
    ("DC Studios", "Warner (DCU)"),
    ("Walt Disney", "Walt Disney Studios"),
    ("20th Century", "20th Century Studios"),
    ("A24", "A24"),
    ("Focus Features", "Focus Features"),
    ("Lionsgate", "Lionsgate"),
    ("Amazon MGM", "MGM"),
    ("Metro-Goldwyn-Mayer", "MGM"),
    ("Paramount", "Paramount"),
    ("Columbia Pictures", "Sony Pictures"),
    ("Sony Pictures", "Sony Pictures"),
    ("TOHO", "Toho Studios"),
    ("Warner Bros. Pictures Animation", "Warner Bros. Animation"),
    ("Warner Bros.", "Warner Brothers Studios"),
    ("New Line", "Warner Brothers Studios"),
    ("Universal", "Universal Pictures"),
];

pub fn is_studio(platform: &str) -> bool {
    STUDIOS.iter().any(|(_, p)| *p == platform)
}

/// TMDB's records for the television options that have no logo of their own in the app. Going by
/// number matters: TMDB has several companies called TNT, and the first is Russian.
const NETWORKS: &[(&str, u32)] = &[
    ("ABC", 2),
    ("Amazon", 1024),
    ("AMC+", 4661),
    ("AppleTV", 2552),
    ("Crunchyroll", 1112),
    ("Disney+", 2739),
    ("FX", 88),
    ("HBO Max", 3186),
    ("Hulu", 453),
    ("Netflix", 213),
    ("Paramount", 4330),
    ("Starz", 318),
    ("BBC", 4),
    ("Bravo", 74),
    ("Max", 3186),
    ("MGM", 6219),
    ("PBS", 14),
    ("Peacock", 3353),
    ("Showtime", 67),
    ("Syfy", 77),
    ("TNT", 41),
];

/// Whether a TMDB company or network is the one an option is named after, ignoring endings such as "Pictures".
fn same_maker(name: &str, option: &str) -> bool {
    let core = |v: &str| {
        let v = v.trim().to_lowercase();
        let short = ["films", "pictures", "studios", "entertainment", "productions"].iter().find_map(|e| v.strip_suffix(e)).map(|v| v.trim_end().to_string());
        short.filter(|s| !s.is_empty()).unwrap_or(v)
    };
    core(name) == core(option)
}

/// An option someone added to the tracker that the tables here don't know about.
fn added_option<'a>(kind: Kind, d: &Value, options: &'a [String]) -> Option<&'a str> {
    let makers = names(&d[if kind == Kind::Tv { "networks" } else { "production_companies" }]);
    makers.iter().find_map(|m| options.iter().find(|o| *o != OTHER && same_maker(m, o))).map(String::as_str)
}

fn platform(kind: Kind, d: &Value) -> &'static str {
    let makers = names(&d["production_companies"]);
    let made_by = |part: &str| makers.iter().any(|m| m.starts_with(part));
    if kind == Kind::Movie {
        return STUDIOS.iter().find(|(m, _)| made_by(m)).map_or("Other", |(_, p)| p);
    }
    for n in names(&d["networks"]) {
        return match n {
            "Netflix" => "Netflix",
            "Prime Video" | "Amazon" => "Amazon",
            "Apple TV" | "Apple TV+" => "AppleTV",
            "Disney+" if made_by("Marvel") => "Disney (MCU)",
            "Disney+" if made_by("Lucasfilm") => "Disney (Star Wars)",
            "Disney+" => "Disney+",
            "HBO" | "HBO Max" | "Max" => "HBO Max",
            // TMDB credits Hulu, where FX shows stream, but the tracker files them under FX.
            "Hulu" if made_by("FX") => "FX",
            "FX" | "FXX" => "FX",
            "Hulu" => "Hulu",
            "Peacock" => "Peacock",
            "Paramount+" | "Paramount+ with Showtime" => "Paramount",
            "AMC" | "AMC+" => "AMC+",
            "STARZ" | "Starz" => "Starz",
            "MGM+" => "MGM",
            "ABC" => "ABC",
            "Bravo" => "Bravo",
            "Crunchyroll" => "Crunchyroll",
            "PBS" => "PBS",
            "Showtime" => "Showtime",
            "Syfy" | "SYFY" => "Syfy",
            "TNT" => "TNT",
            n if n.starts_with("BBC") => "BBC",
            _ => continue,
        };
    }
    "Other"
}

fn genre(tmdb: &str) -> &str {
    match tmdb {
        "Action & Adventure" => "Action/Adventure",
        "Sci-Fi & Fantasy" | "Science Fiction" => "Sci-Fi",
        "Animation" => "Animated",
        "Music" => "Musical",
        "War & Politics" | "War" => "Drama/War",
        other => other,
    }
}

/// The season a video's name mentions, such as "Season 3 Official Trailer" or "S03 Teaser".
fn named_season(name: &str) -> Option<u32> {
    let name = name.to_lowercase();
    let words: Vec<_> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let after = words.windows(2).find(|w| matches!(w[0], "season" | "series")).and_then(|w| w[1].parse().ok());
    after.or_else(|| words.iter().find_map(|w| w.strip_prefix('s')?.parse().ok()))
}

/// Trailers and teasers to choose from. Within each group the oldest comes first: compared with
/// what the Lorehounds picked for 2026, the first trailer beat later ones, which are often
/// "final" trailers and TV spots.
pub fn videos(season: Option<u32>, of_season: &Value, of_title: &Value) -> Vec<Video> {
    let mut found: Vec<(_, Video)> = vec![];
    for (v, own) in list(&of_season["results"]).iter().map(|v| (v, true)).chain(list(&of_title["results"]).iter().map(|v| (v, false))) {
        let Some(key) = v["key"].as_str().filter(|k| is_video_key(k)) else { continue };
        let kind = v["type"].as_str().unwrap_or_default();
        let url = format!("https://youtu.be/{key}");
        if v["site"] != "YouTube" || !matches!(kind, "Trailer" | "Teaser") || found.iter().any(|(_, f)| f.url == url) {
            continue;
        }
        let name = s(&v["name"]).unwrap_or_default();
        let belongs = if own { season } else { season.and(named_season(&name)) };
        let scope = match belongs {
            Some(n) if Some(n) == season => 0,
            Some(_) => 2,
            None => 1,
        };
        // TMDB files "Official Teaser Trailer" as a trailer, and also versions few people want embedded.
        let lower = name.to_lowercase();
        let teaser = kind == "Teaser" || lower.contains("teaser");
        let special = ["sign language", "audio desc", "tickets", "tv spot", "now playing", "final trailer"].iter().any(|w| lower.contains(w));
        let published: String = v["published_at"].as_str().and_then(|d| d.get(..10)).unwrap_or_default().into();
        // From the second season on, a show-wide trailer is probably for an earlier one, so even a
        // teaser for the right season beats it. For a first season they are the same thing.
        let group = if season.is_some_and(|n| n > 1) { (scope, teaser as u8) } else { (if scope == 2 { 9 } else { teaser as u8 }, scope) };
        found.push(((group, special, v["official"] != true, published.clone()), Video { url, name, kind: kind.into(), published, season: belongs }));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, v)| v).take(40).collect()
}

fn is_video_key(k: &str) -> bool {
    (6..=20).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The video's ID, for any of the ways a YouTube link is written.
pub fn youtube_key(link: &str) -> Option<String> {
    let u = url::Url::parse(link).ok()?;
    let key = match u.host_str()?.trim_start_matches("www.").trim_start_matches("m.") {
        "youtu.be" => u.path_segments()?.next()?.to_string(),
        "youtube.com" | "youtube-nocookie.com" => match u.query_pairs().find(|(k, _)| k == "v") {
            Some((_, v)) => v.into_owned(),
            None => u.path_segments()?.nth(1)?.to_string(),
        },
        _ => return None,
    };
    is_video_key(&key).then_some(key)
}

/// The Notion block that plays a video on the page. Notion only has a player for some sites.
pub fn video_block(link: &str) -> Value {
    let host = url::Url::parse(link).ok().and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_string()));
    if youtube_key(link).is_some() || host.as_deref() == Some("vimeo.com") {
        json!({"type": "video", "video": {"type": "external", "external": {"url": link}}})
    } else {
        json!({"type": "embed", "embed": {"url": link}})
    }
}

/// Text from TMDB, the season's own first. TMDB has no taglines for seasons, only for whole shows.
fn texts(kind: Kind, season: Option<u32>, of_season: &Value, d: &Value) -> Vec<Text> {
    let whole = if kind == Kind::Tv { "Whole show" } else { "Overview" };
    [
        ("season", season.map_or(String::new(), |n| format!("Season {n}")), &of_season["overview"]),
        ("title", whole.into(), &d["overview"]),
        ("tagline", if kind == Kind::Tv { "Show's tagline" } else { "Tagline" }.into(), &d["tagline"]),
    ]
    .into_iter()
    .filter_map(|(from, label, v)| Some(Text { from, label, text: v.as_str().map(str::trim).filter(|t| !t.is_empty())?.into() }))
    .collect()
}

/// TMDB path of the logo for a platform: the movie's studio, or the show's network.
fn maker_logo(kind: Kind, d: &Value, platform: &str) -> Option<String> {
    let path = |n: &Value| s(&n["logo_path"]).filter(|p| is_image_path(p));
    if kind == Kind::Tv {
        let named = |n: &&Value| platform == OTHER || n["name"].as_str().is_some_and(|n| same_maker(n, platform));
        return list(&d["networks"]).iter().filter(named).find_map(path);
    }
    let studios = list(&d["production_companies"]);
    // In the table's order, so a Marvel film gets Marvel's logo and not a co-producer's.
    let ours = STUDIOS.iter().filter(|(_, p)| *p == platform).find_map(|(m, _)| studios.iter().filter(|n| n["name"].as_str().is_some_and(|n| n.starts_with(m))).find_map(path));
    let ours = ours.or_else(|| studios.iter().filter(|n| n["name"].as_str().is_some_and(|n| same_maker(n, platform))).find_map(path));
    // A studio the tracker has no name for can still show its own logo.
    ours.or_else(|| studios.iter().find_map(path).filter(|_| platform == OTHER))
}

impl App {
    pub async fn trackers(&self) -> Res<Vec<Tracker>> {
        let rows = self.db().rows("SELECT id, name, data_source, year, main FROM trackers ORDER BY year DESC, name", &[]).await?;
        Ok(rows.iter().map(|r| Tracker { id: text(r, "id"), name: text(r, "name"), source: text(r, "data_source"), year: int(r, "year"), main: int(r, "main") == 1 }).collect())
    }

    pub async fn tracker(&self, id: Option<&str>) -> Res<Tracker> {
        let all = self.trackers().await?;
        let found = match id.filter(|i| !i.is_empty()) {
            Some(i) => all.iter().find(|t| t.id == i),
            None => all.iter().find(|t| t.main).or(all.first()),
        };
        found.cloned().ok_or_else(|| Fail::new(404, "There is no year yet. Add one under Trackers."))
    }

    /// The tracker for a title: the one asked for, else the one for the year it starts. The second
    /// value is that year when it has no tracker yet. Undated titles go to the main tracker.
    pub async fn tracker_for(&self, asked: Option<&str>, start: Option<Date>) -> Res<(Tracker, Option<i64>)> {
        let main = self.tracker(asked).await?;
        let Some(year) = start.map(|d| d.year() as i64).filter(|_| asked.is_none_or(str::is_empty)) else {
            return Ok((main, None));
        };
        if main.year == year {
            return Ok((main, None));
        }
        Ok(match self.tracker_in(year).await? {
            Some(t) => (t, None),
            None => (main, Some(year)),
        })
    }

    /// A year's tracker. When there is none and it would be made on demand, this is what it will be like, with no ID yet.
    async fn tracker_in(&self, year: i64) -> Res<Option<Tracker>> {
        let all = self.trackers().await?;
        if let Some(t) = all.iter().find(|t| t.year == year) {
            return Ok(Some(t.clone()));
        }
        let made = self.makes_year(year).await?;
        Ok(made.then(|| Tracker { id: String::new(), name: Self::name_for(&all, year), year, main: false, source: String::new() }))
    }

    /// The tracker itself, made now if it only existed as a plan.
    async fn settled(&self, user: &User, t: Tracker) -> Res<Tracker> {
        if !t.id.is_empty() {
            return Ok(t);
        }
        // Someone else may have needed the same year a moment ago.
        match self.trackers().await?.into_iter().find(|x| x.year == t.year) {
            Some(t) => Ok(t),
            None => self.make_year(user, t.year).await,
        }
    }

    /// Rows of the newest trackers together, for spotting titles that are already in one of them.
    async fn recent_rows(&self) -> Res<Vec<Row>> {
        let mut out = vec![];
        for t in self.trackers().await?.iter().take(3) {
            out.extend(self.tracker_rows(&t.source).await?);
        }
        Ok(out)
    }

    pub async fn mark_added(&self, hits: &mut [tmdb::Hit]) -> Res<()> {
        let rows = self.db().rows("SELECT DISTINCT item FROM entries WHERE page_id <> '' ORDER BY item", &[]).await?;
        for item in rows.iter().filter_map(|r| tmdb::Item::read(&text(r, "item"))) {
            for h in hits.iter_mut().filter(|h| (h.kind, h.tmdb_id) == (item.kind, item.id)) {
                h.added.push(item.season.map_or("Movie".into(), |n| format!("S{n:02}")));
            }
        }
        Ok(())
    }

    pub async fn seasons(&self, d: &Value) -> Res<Vec<tmdb::Season>> {
        let rows = self.recent_rows().await?;
        let imdb = s(&d["external_ids"]["imdb_id"]).unwrap_or_default();
        let title = s(&d["name"]).unwrap_or_default();
        Ok(list(&d["seasons"])
            .iter()
            .filter_map(|v| {
                let number = v["season_number"].as_u64()? as u32;
                // Season 0 is TMDB's bucket for specials.
                (number > 0).then(|| tmdb::Season {
                    number,
                    name: s(&v["name"]).unwrap_or_else(|| format!("Season {number}")),
                    air_date: s(&v["air_date"]),
                    episodes: v["episode_count"].as_u64().unwrap_or(0),
                    poster: s(&v["poster_path"]).filter(|p| is_image_path(p)),
                    in_tracker: rows.iter().find(|r| r.is(&title, &season_label(d, number), &imdb)).map(|r| r.url.clone()),
                })
            })
            .collect())
    }

    pub async fn draft(&self, asked: Option<&str>, kind: Kind, id: u64, season: Option<u32>) -> Res<Draft> {
        let season = match (kind, season) {
            (Kind::Tv, None) => return Err(Fail::bad("Choose a season.")),
            (Kind::Movie, _) => None,
            (_, n) => n,
        };
        let (d, backdrops) = tokio::try_join!(self.title(kind, id), self.backdrops(kind, id))?;
        let mut values = Values::new();
        let mut notes = BTreeMap::<String, String>::new();
        let mut note = |f: &str, n: &str| {
            notes.insert(f.into(), n.into());
        };
        let mut set = |f: &str, v: String| {
            if !v.is_empty() {
                values.insert(f.into(), Content::One(v));
            }
        };
        let title = s(&d[if kind == Kind::Tv { "name" } else { "title" }]).unwrap_or_default();
        set("Title", title.clone());
        let mut of_season = Value::Null;
        let mut unlisted = false;
        let (mut label, mut heading) = (String::new(), title.clone());
        let range;
        if let Some(n) = season {
            let sd = match self.season(id, n).await {
                // A season is often announced long before TMDB lists it. The show is there, so the rest can be filled in by hand.
                Err(f) if f.status == 404 => {
                    note(
                        "Season",
                        "TMDB doesn't list this season yet, so what's here is about the show as a whole. The season's own details are offered as updates once TMDB has them.",
                    );
                    unlisted = true;
                    json!({})
                }
                found => found?,
            };
            let eps = list(&sd["episodes"]);
            let dates: Vec<_> = eps.iter().map(|e| day(&e["air_date"])).collect();
            label = season_label(&d, n);
            heading = format!("{title}, season {n}");
            set("Category", "Television".into());
            set("Season", label.clone());
            set("Total Episodes", episodes(eps.len() as u64));
            let plan = schedule(&dates).or_else(|| {
                let start = day(&sd["air_date"])?;
                Some(Schedule { start, end: start, week_day: "TBD".into(), initial: "TBD".into(), note: Some("TMDB only has a start date for this season so far.") })
            });
            set("Week Day", plan.as_ref().map_or(if unlisted { "" } else { "TBD" }.into(), |p| p.week_day.clone()));
            set("Initial Episode Release", plan.as_ref().map_or("TBD".into(), |p| p.initial.clone()));
            note("Air Dates", plan.as_ref().and_then(|p| p.note).unwrap_or("TMDB dates can be a day off from US air dates."));
            if eps.len() == 1 && plan.as_ref().is_some_and(|p| p.start > crate::dates::today()) {
                note("Total Episodes", "TMDB lists only one episode so far. If there will be more, choose TBD and check the end date.");
            }
            range = plan.map(|p| (p.start, p.end));
            of_season = sd;
        } else {
            set("Category", "Movie".into());
            // Type 3 is a full cinema release; premieres and limited runs come earlier.
            let us = list(&d["release_dates"]["results"]).iter().find(|r| r["iso_3166_1"] == "US");
            let cinema = us.and_then(|r| list(&r["release_dates"]).iter().filter(|x| x["type"] == 3).filter_map(|x| day(&x["release_date"])).min());
            if cinema.is_none() {
                note("Category", "TMDB lists no US cinema release. If this goes straight to streaming, consider DTS Movie.");
            }
            range = cinema.or_else(|| day(&d["release_date"])).map(|start| (start, plus(start, 7)));
        }
        let (t, missing_year) = self.tracker_for(asked, range.map(|r| r.0)).await?;
        let fields = self.fields(&t.source).await?;
        // Until the right tracker exists, work out values as if it did.
        let t_year = missing_year.unwrap_or(t.year);
        let (quarter, year) = range.map_or(("TBD".into(), t_year.to_string()), |(start, _)| quarter_year(start, t_year));
        if unlisted {
            // The dates are still to be typed in, and these are worked out from them.
            note("Quarter", FOLLOWS);
        } else {
            set("Quarter", quarter);
            set("Year", year);
        }
        let mut makes_years: Vec<i64> = t.id.is_empty().then_some(t.year).into_iter().collect();
        if let Some((start, end)) = range {
            let begins = start.year() as i64;
            if begins > t_year || begins < t_year - 1 {
                note("Year", &format!("This is outside {t_year}, the year of the tracker you're adding to."));
            } else if begins == t_year && end.year() > start.year() {
                let next = end.year() as i64;
                match self.tracker_in(next).await? {
                    _ if kind == Kind::Movie => {}
                    Some(x) => {
                        makes_years.extend(x.id.is_empty().then_some(next));
                        note("Year", &format!("This runs into {next}, so it's added to that year's tracker as well."))
                    }
                    None => note("Year", &format!("This runs into {next}. There's no {next} tracker yet, so it's only added to {t_year}.")),
                }
            }
        } else {
            note("Air Dates", "TMDB has no dates yet.");
        }
        let mut platform = platform(kind, &d);
        if platform == OTHER {
            let options = fields.iter().find(|f| f.name == "Studio/Platform").map_or(&[][..], |f| &f.options);
            platform = added_option(kind, &d, options).unwrap_or(OTHER);
        }
        set("Studio/Platform", platform.into());
        if platform == OTHER {
            note("Studio/Platform", "Not recognised. Please choose one.");
        }
        let imdb = s(&d["external_ids"]["imdb_id"]).filter(|i| i.starts_with("tt")).unwrap_or_default();
        if !imdb.is_empty() {
            set("IMDb", format!("https://www.imdb.com/title/{imdb}/"));
        }
        if let Some(q) = s(&d["external_ids"]["wikidata_id"]) {
            set("Wikipedia", self.wikipedia(&q).await.unwrap_or_default());
        }
        let texts = texts(kind, season, &of_season, &d);
        set("Logline", texts.first().filter(|t| t.from != "tagline").map(|t| t.text.clone()).unwrap_or_default());
        let videos = videos(season, &of_season["videos"], &d["videos"]);
        // A video named after another season is offered, but never chosen for anyone.
        if let Some(v) = videos.first().filter(|v| v.season.is_none() || v.season == season) {
            set("Trailer", v.url.clone());
            if v.season.is_none() && season.is_some_and(|n| n > 1) {
                note("Trailer", "TMDB has no trailer for this season, so the one chosen may be for an earlier season.");
            }
        }
        if let Some((start, end)) = range {
            values.insert("Air Dates".into(), Content::Range { start: start.to_string(), end: Some(end.to_string()) });
        }
        let known = |g: &&str| fields.iter().any(|f| f.name == "Genre" && f.options.iter().any(|o| o == g));
        values.insert("Genre".into(), Content::Many(names(&d["genres"]).into_iter().map(genre).filter(known).map(Into::into).collect()));
        values.retain(|k, _| fields.iter().any(|f| f.name == *k));
        let existing = self.tracker_rows(&t.source).await?.into_iter().find(|r| r.is(&title, &label, &imdb));
        let cover = s(&d["backdrop_path"]).filter(|p| is_image_path(p)).or(backdrops.first().cloned()).map(|p| tmdb::image(&p, "original"));
        let poster = tmdb::poster(&d, &of_season, season);
        Ok(Draft { kind, tmdb_id: Some(id), season, heading, values, notes, cover, poster, backdrops, videos, texts, fields, existing, tracker: t, missing_year, makes_years })
    }

    /// A form for something TMDB doesn't have, with nothing in it but what was asked for.
    pub async fn draft_by_hand(&self, asked: Option<&str>, kind: Kind, title: &str, season: Option<u32>) -> Res<Draft> {
        let title = title.trim();
        let t = self.tracker(asked).await?;
        let fields = self.fields(&t.source).await?;
        let season = season.filter(|n| *n > 0 && kind == Kind::Tv);
        let label = season.map(|n| format!("S{n:02}")).unwrap_or_default();
        let mut values = Values::new();
        let category = if kind == Kind::Tv { "Television" } else { "Movie" };
        for (f, v) in [("Title", title), ("Category", category), ("Season", &label)] {
            if !v.is_empty() && fields.iter().any(|x| x.name == f) {
                values.insert(f.into(), Content::One(v.into()));
            }
        }
        let notes = BTreeMap::from([
            ("Quarter".to_string(), FOLLOWS.to_string()),
            ("IMDb".to_string(), "Worth adding if it has a page there. Once TMDB has the title too, this connects the two without anyone having to confirm it.".to_string()),
        ]);
        let existing = if title.is_empty() { None } else { self.tracker_rows(&t.source).await?.into_iter().find(|r| r.is(title, &label, "")) };
        let heading = match (title.is_empty(), season) {
            (true, _) => "Add a title by hand".into(),
            (_, Some(n)) => format!("{title}, season {n}"),
            _ => title.to_string(),
        };
        Ok(Draft {
            kind,
            tmdb_id: None,
            season,
            heading,
            values,
            notes,
            cover: None,
            poster: None,
            backdrops: vec![],
            videos: vec![],
            texts: vec![],
            fields,
            existing,
            tracker: t,
            missing_year: None,
            makes_years: vec![],
        })
    }

    /// The form an entry was filled in on.
    pub async fn draft_of(&self, e: &NewEntry) -> Res<Draft> {
        match (e.tmdb_id, e.values.get("Title")) {
            (Some(id), _) => self.draft(e.tracker.as_deref(), e.kind, id, e.season).await,
            (None, Some(Content::One(title))) => self.draft_by_hand(e.tracker.as_deref(), e.kind, title, e.season).await,
            _ => self.draft_by_hand(e.tracker.as_deref(), e.kind, "", e.season).await,
        }
    }

    /// Checks every value against the tracker's own fields and converts it to Notion's format.
    pub fn check(&self, e: &NewEntry, fields: &[Field]) -> Res<Value> {
        let mut props = serde_json::Map::new();
        for (name, value) in &e.values {
            let f = fields.iter().find(|f| f.name == *name).ok_or_else(|| Fail::bad(format!("The tracker has no field called “{name}”.")))?;
            if let Some(v) = property(f, value, e.new_options.contains(name))? {
                props.insert(name.clone(), v);
            }
        }
        let title_field = fields.iter().find(|f| f.kind == "title").map_or("Title", |f| &f.name);
        if !props.contains_key(title_field) {
            return Err(Fail::bad("Please enter a title."));
        }
        if e.videos.len() > MAX_VIDEOS {
            return Err(Fail::bad(format!("Choose at most {MAX_VIDEOS} videos.")));
        }
        e.videos.iter().try_for_each(|v| web_link(v, true))?;
        Ok(Value::Object(props))
    }

    /// Where an entry will be saved, going by the start date the person settled on rather than TMDB's.
    pub async fn target(&self, e: &NewEntry) -> Res<Tracker> {
        match self.tracker_for(e.tracker.as_deref(), e.start()).await? {
            (t, None) => Ok(t),
            (_, Some(year)) => Err(Fail::bad(format!("There's no {year} tracker yet. Set it up under Trackers, or choose another tracker."))),
        }
    }

    /// The other trackers a show belongs in, because it airs in their years too. A movie's dates are only its opening week.
    pub async fn also_in(&self, e: &NewEntry, t: &Tracker) -> Res<Vec<Tracker>> {
        let Some(Content::Range { start, end: Some(end) }) = e.values.get("Air Dates") else { return Ok(vec![]) };
        let show = text_in(&e.values, "Category") == "Television";
        let (Ok(start), Ok(end), true) = (start.parse::<Date>(), end.parse::<Date>(), show) else { return Ok(vec![]) };
        let years = start.year() as i64..=end.year() as i64;
        let mut all = self.trackers().await?;
        all.retain(|x| x.id != t.id && x.year != t.year && years.contains(&x.year));
        all.reverse();
        // A mistyped year shouldn't have the app count through centuries.
        for year in years.take(4).filter(|y| *y != t.year) {
            all.extend(self.tracker_in(year).await?.filter(|x| x.id.is_empty()));
        }
        Ok(all)
    }

    /// Adds a title, and a show that runs into another year to that year's tracker as well. Each gets a row
    /// of its own, filed the way the Lorehounds do: in the later year under Q1 of “2026-2027”.
    pub async fn add(&self, user: &User, e: &NewEntry) -> Res<Added> {
        let t = self.target(e).await?;
        let others = self.also_in(e, &t).await?;
        // A title that can't be saved shouldn't leave an empty year behind.
        let fields = self.fields(&t.source).await?;
        let mut filled = e.clone();
        filled.fill_in(t.year, &fields);
        let e = &filled;
        self.check(e, &fields)?;
        if let Some(c) = &e.cover {
            self.check_cover(c).await?;
        }
        let mut new_years: Vec<i64> = t.id.is_empty().then_some(t.year).into_iter().collect();
        let t = self.settled(user, t).await?;
        // Rows added together share this moment, which is how undoing one finds the others.
        let when = now();
        let mut made = self.add_to(user, e, &t, when).await?;
        let start = e.start();
        let mut there_already = false;
        for other in others {
            new_years.extend(other.id.is_empty().then_some(other.year));
            let other = match self.settled(user, other).await {
                Ok(o) => o,
                Err(f) => {
                    f.log();
                    made.problem = Some(f.message);
                    continue;
                }
            };
            let mut e = e.clone();
            (e.tracker, e.allow_duplicate) = (Some(other.id.clone()), false);
            if let Some(start) = start {
                let (quarter, year) = quarter_year(start, other.year);
                e.values.extend([("Quarter".to_string(), Content::One(quarter)), ("Year".to_string(), Content::One(year))]);
                e.new_options.push("Year".into());
            }
            match self.add_to(user, &e, &other, when).await {
                Ok(a) => made.also.push(AlsoAdded { year: other.year, page_id: a.page_id, url: a.url }),
                // Someone already put it there by hand.
                Err(f) if f.status == 409 && f.message.contains("already in") => there_already = true,
                Err(f) => {
                    f.log();
                    made.problem = Some(format!("It couldn't be added to {}: {}", other.name, f.message));
                }
            }
        }
        if self.own() {
            let tidy = async {
                if !made.also.is_empty() {
                    let ids: Vec<&str> = std::iter::once(made.page_id.as_str()).chain(made.also.iter().map(|a| a.page_id.as_str())).collect();
                    self.join(&ids).await?;
                }
                if there_already {
                    self.join_pairs().await?;
                }
                let _only = self.editing.lock().await;
                for t in self.trackers().await?.iter().filter(|t| new_years.contains(&t.year)) {
                    self.fill_year(user, t).await?;
                }
                Ok(())
            };
            // The title itself is saved, and this is tried again on its own.
            let _ = tidy.await.map_err(|f: Fail| f.log());
        }
        self.answered(user, e).await;
        self.tell(Event::Added, &made.page_id).await;
        Ok(made)
    }

    async fn add_to(&self, user: &User, e: &NewEntry, t: &Tracker, when: i64) -> Res<Added> {
        let props = self.check(e, &self.fields(&t.source).await?)?;
        let one = |f: &str| text_in(&e.values, f);
        let (title, season) = (one("Title").to_string(), one("Season").to_string());
        let imdb = one("IMDb").split("/title/").nth(1).and_then(|r| r.split('/').next()).unwrap_or_default().to_string();

        let item = e.item();
        let find = || async {
            self.rows.lock().await.remove(&t.source);
            Ok::<_, Fail>(self.tracker_rows(&t.source).await?.into_iter().find(|r| r.is(&title, &season, &imdb)))
        };
        if !e.allow_duplicate
            && let Some(r) = find().await?
        {
            return Err(Fail::new(409, format!("“{}” is already in {}.", r.title, t.name)));
        }
        if self.own() {
            self.learn_options(&e.values).await?;
        }
        // Reserving the item first means a double click, or two people adding the same show at
        // once, produces one row. A deliberate duplicate gets a key of its own.
        let key = crypto::hash(&format!("{}\0{item}\0{}", t.source, if e.allow_duplicate { crypto::id() } else { String::new() }));
        let db = self.db();
        // A reservation left by a crash stops counting after two minutes, longer than any add takes.
        // A finished one whose row was deleted in Notion must not block adding the show again.
        db.run("DELETE FROM entries WHERE id = ? AND (created < ? OR page_id <> '')", vals![&key, now() - 120]).await?;
        let claimed =
            db.claim("INSERT INTO entries (id, data_source, item, page_id, user_id, created) VALUES (?, ?, ?, '', ?, ?)", vals![&key, &t.source, &item, &user.id, when]).await?;
        if !claimed {
            return Err(Fail::new(409, "This is being added right now. Give it a moment, then check the tracker."));
        }
        let made = async {
            if self.own() {
                let mut x = Title::new(&t.source);
                x.item = item.clone();
                e.values.iter().for_each(|(k, v)| x.set(k, v));
                x.cover = e.cover.clone().unwrap_or_default();
                x.videos = if e.videos.is_empty() { vec![one("Trailer").into()] } else { e.videos.clone() };
                x.videos.retain(|v| !v.is_empty());
                self.save_title(&x).await?;
                // Draws and keeps the platform's logo if this is its first title.
                self.entry_logo(&e.values, e.kind, e.tmdb_id).await;
                // The cast, episodes and so on. Missing them now isn't worth losing the title over, and they are looked for again.
                if let Err(f) = self.look(&mut x, Why::Added).await {
                    f.log();
                }
                return Ok(Added { url: self.title_link(&x.id), page_id: x.id, also: vec![], problem: None });
            }
            let icon = self.icon(e, one("Category")).await?;
            let mut body = json!({"parent": {"type": "data_source_id", "data_source_id": t.source}, "properties": props, "icon": icon});
            if let Some(c) = &e.cover {
                body["cover"] = self.cover_for_notion(c).await?;
            }
            // The Trailer field is only a link, so the page gets a player as well.
            let trailer = one("Trailer");
            let shown: Vec<&str> = if e.videos.is_empty() { vec![&trailer] } else { e.videos.iter().map(String::as_str).collect() };
            body["children"] = shown.into_iter().filter(|v| !v.is_empty()).map(video_block).collect();
            match self.notion_post("pages", &body).await {
                // After a timeout the row may exist, so look before reporting a failure.
                Err(f) if f.why == crate::error::Why::NoAnswer => find().await?.map(|r| Added { page_id: r.page_id, url: r.url, also: vec![], problem: None }).ok_or(f),
                Err(f) => Err(f),
                Ok(p) => Ok(Added { page_id: s(&p["id"]).unwrap_or_default(), url: s(&p["url"]).unwrap_or_default(), also: vec![], problem: None }),
            }
        };
        match made.await {
            Ok(a) => {
                db.run("UPDATE entries SET page_id = ? WHERE id = ?", vals![&a.page_id, &key]).await?;
                self.rows.lock().await.remove(&t.source);
                self.record(&user.name, &format!("Added “{title}” {season} to {}", t.name)).await;
                Ok(a)
            }
            Err(f) => {
                db.run("DELETE FROM entries WHERE id = ?", vals![&key]).await?;
                Err(f)
            }
        }
    }

    /// The logo an entry will get. A missing one is never worth losing the entry over.
    pub async fn entry_logo(&self, values: &Values, on_tmdb: Kind, id: Option<u64>) -> Logo {
        let one = |f: &str| text_in(values, f);
        // The form's category decides, because a person may file a TMDB movie as television or the reverse.
        let (platform, kind) = (one("Studio/Platform"), if one("Category") == "Television" { Kind::Tv } else { Kind::Movie });
        let find = async {
            let slot = logos::slot(kind, platform);
            let found = self.logo(&slot).await?;
            if platform.is_empty() || !matches!(found, Logo::None) {
                return Ok(found);
            }
            let d = match id {
                Some(id) if kind == on_tmdb => self.title(kind, id).await?,
                _ => Value::Null,
            };
            let mut maker = maker_logo(kind, &d, platform);
            if maker.is_none() {
                maker = self.maker_by_name(kind, platform).await?;
            }
            let mut keep = platform != OTHER;
            if maker.is_none() && kind == Kind::Tv {
                // The show's own network is better than nothing, but must not be kept under another name.
                maker = maker_logo(kind, &d, OTHER);
                keep = false;
            }
            self.draw_logo(&slot, maker.as_deref(), keep).await
        };
        find.await.unwrap_or_else(|f: Fail| {
            f.log();
            Logo::None
        })
    }

    /// Finds a platform's logo without going by a title, for titles where TMDB credits only a co-producer.
    pub async fn maker_by_name(&self, kind: Kind, platform: &str) -> Res<Option<String>> {
        if kind == Kind::Tv {
            let Some((_, id)) = NETWORKS.iter().find(|(p, _)| *p == platform) else { return Ok(None) };
            return Ok(s(&self.tmdb(&format!("network/{id}"), &[]).await?["logo_path"]).filter(|p| is_image_path(p)));
        }
        let known = STUDIOS.iter().find(|(_, p)| *p == platform).map(|(n, _)| *n);
        if platform.is_empty() || platform == OTHER {
            return Ok(None);
        }
        let found = self.tmdb("search/company", &[("query", known.unwrap_or(platform))]).await?;
        let ours = |c: &&Value| {
            let name = c["name"].as_str().unwrap_or_default();
            // Unrelated companies abroad often share a name, so a studio the app doesn't know must be American.
            known.map_or_else(|| same_maker(name, platform) && c["origin_country"] == "US", |k| name.starts_with(k))
        };
        let mut named: Vec<_> = list(&found["results"]).iter().filter(ours).collect();
        // The shortest name is the studio itself, ahead of its regional and television arms.
        named.sort_by_key(|c| c["name"].as_str().map_or(0, str::len));
        Ok(named.into_iter().find_map(|c| s(&c["logo_path"])).filter(|p| is_image_path(p)))
    }

    async fn icon(&self, e: &NewEntry, category: &str) -> Res<Value> {
        self.icon_from(self.entry_logo(&e.values, e.kind, e.tmdb_id).await, category).await
    }

    /// The icon in Notion's format. Pictures are uploaded to Notion first.
    pub async fn icon_from(&self, logo: Logo, category: &str) -> Res<Value> {
        Ok(match logo {
            Logo::Emoji { id, .. } => json!({"type": "custom_emoji", "custom_emoji": {"id": id}}),
            Logo::Png { bytes, .. } => json!({"type": "file_upload", "file_upload": {"id": self.upload("logo.png", "image/png", bytes).await?}}),
            Logo::None => json!({"type": "emoji", "emoji": if category == "Television" { "📺" } else { "🎬" }}),
        })
    }

    /// The rows that were added in one go with this one, itself included, as their key, page and source.
    async fn added_together(&self, page_id: &str) -> Res<Vec<(String, String, String)>> {
        let sql = "SELECT b.id, b.page_id, b.data_source FROM entries a JOIN entries b ON b.item = a.item AND b.user_id = a.user_id AND b.created = a.created WHERE a.page_id = ? AND b.page_id <> ''";
        Ok(self.db().rows(sql, vals![page_id]).await?.iter().map(|r| (text(r, "id"), text(r, "page_id"), text(r, "data_source"))).collect())
    }

    /// Finds a row added with this app. Anything else, including one already undone, is nothing.
    pub async fn just_added(&self, user: &User, page_id: &str) -> Res<Option<JustAdded>> {
        if page_id.is_empty() {
            return Ok(None);
        }
        let Some(e) = self.db().row("SELECT data_source, user_id FROM entries WHERE page_id = ?", vals![page_id]).await? else { return Ok(None) };
        let together = self.added_together(page_id).await?;
        let mut trackers = self.trackers().await?;
        trackers.retain(|t| together.iter().any(|(_, _, source)| *source == t.source));
        trackers.sort_by_key(|t| t.year);
        let to = match &trackers[..] {
            [] => String::new(),
            [t] => t.name.clone(),
            all => format!("the {} trackers", all.iter().map(|t| t.year.to_string()).collect::<Vec<_>>().join(" and ")),
        };
        if self.own() {
            let Some(x) = self.find_title(page_id).await?.filter(|x| x.removed == 0) else { return Ok(None) };
            let row = x.entry(&self.columns().await?, &self.title_link(page_id)).row;
            return Ok(Some(JustAdded { row, to, can_undo: user.admin || text(&e, "user_id") == user.id }));
        }
        let source = text(&e, "data_source");
        let listed = self.tracker_rows(&source).await.unwrap_or_default().into_iter().find(|r| r.page_id == page_id);
        let row = match listed {
            Some(r) => r,
            // Notion can take a moment to list a new row, but its own page is there at once.
            None => match self.notion_get(&format!("pages/{page_id}")).await {
                Ok(p) if p["in_trash"] != true => crate::notion::row(&p),
                Ok(_) => return Ok(None),
                Err(f) => {
                    f.log();
                    return Ok(None);
                }
            },
        };
        Ok(Some(JustAdded { row, to, can_undo: user.admin || text(&e, "user_id") == user.id }))
    }

    /// Moves a row to the trash, with those added in one go with it. Limited to rows this app added, so it can never remove anyone's earlier work.
    pub async fn undo(&self, user: &User, page_id: &str) -> Res<()> {
        let row = self.db().row("SELECT id, data_source, user_id FROM entries WHERE page_id = ?", vals![page_id]).await?;
        let row = row.filter(|r| !page_id.is_empty() && (user.admin || text(r, "user_id") == user.id));
        row.ok_or_else(|| Fail::new(404, "You can only undo rows you added with this app."))?;
        let when = now();
        for (key, page, source) in self.added_together(page_id).await? {
            match self.own() {
                // Only the rows added just now. A row for another year may have been there before.
                true => self.mark_removed(&page, when).await?,
                false => self.notion_patch(&format!("pages/{page}"), &json!({"in_trash": true})).await.map(|_| ())?,
            }
            self.db().run("DELETE FROM entries WHERE id = ?", vals![key]).await?;
            self.rows.lock().await.remove(&source);
            self.record(&user.name, &format!("Moved a row to the trash ({page})")).await;
        }
        Ok(())
    }
}

fn season_label(d: &Value, n: u32) -> String {
    if d["type"] == "Miniseries" && n == 1 { "LtdSeries".into() } else { format!("S{n:02}") }
}

/// Whether a web address names an ordinary host. By the letter of the standard a name may hold a semicolon or a
/// comma, but no real one does, and in the page's security policy those would start a rule of their own.
fn ordinary_host(u: &url::Url) -> bool {
    u.host_str().is_some_and(|h| h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_:[]".contains(&b)))
}

/// Where a picture's address leads, in the form a page's security policy lists it, or nothing if it may not be shown.
pub fn origin(link: &str) -> Option<String> {
    url::Url::parse(link).ok().filter(|u| u.scheme() == "https" && ordinary_host(u)).map(|u| u.origin().ascii_serialization())
}

pub fn web_link(v: &str, https_only: bool) -> Res<()> {
    let ok = url::Url::parse(v).is_ok_and(|u| (u.scheme() == "https" || (u.scheme() == "http" && !https_only)) && ordinary_host(&u) && u.username().is_empty());
    if ok && v.len() <= 2000 { Ok(()) } else { Err(Fail::bad(format!("“{}” is not a valid web address.", v.chars().take(80).collect::<String>()))) }
}

/// What empties a field in Notion.
pub fn cleared(f: &Field) -> Res<Value> {
    let kind = f.kind.as_str();
    Ok(match kind {
        "title" => return Err(Fail::bad("Please enter a title.")),
        "rich_text" | "multi_select" => json!({kind: []}),
        "checkbox" => json!({"checkbox": false}),
        _ => json!({kind: null}),
    })
}

/// A value checked against its field and converted to Notion's format, or nothing when it's empty.
pub fn property(f: &Field, value: &Content, new_options: bool) -> Res<Option<Value>> {
    let wrong = || Fail::bad(format!("“{}” has a value of the wrong kind.", f.name));
    let option = |v: &str| {
        let allowed = f.options.iter().any(|o| o == v) || (new_options && v.chars().count() <= 100 && !v.contains(','));
        if allowed { Ok(json!({"name": v})) } else { Err(Fail::bad(format!("“{}” has no option called “{}”.", f.name, v.chars().take(80).collect::<String>()))) }
    };
    Ok(Some(match (f.kind.as_str(), value) {
        (_, Content::One(v)) if v.trim().is_empty() => return Ok(None),
        ("date", Content::Range { start, end }) => {
            let end = end.as_deref().filter(|e| !e.is_empty());
            if start.is_empty() {
                return if end.is_some() { Err(Fail::bad(format!("“{}” needs a start date.", f.name))) } else { Ok(None) };
            }
            let parse = |v: &str| v.parse::<Date>().map_err(|_| Fail::bad(format!("“{}” has an invalid date.", f.name)));
            let (start, end) = (parse(start)?, end.map(parse).transpose()?);
            if end.is_some_and(|e| e < start) {
                return Err(Fail::bad(format!("“{}” ends before it starts.", f.name)));
            }
            json!({"date": {"start": start.to_string(), "end": end.map(|e| e.to_string())}})
        }
        (kind @ ("title" | "rich_text"), Content::One(v)) => {
            let chars: Vec<char> = v.trim().replace("\r\n", "\n").chars().collect();
            let limit = if kind == "title" { 300 } else { MAX_TEXT };
            if chars.len() > limit {
                return Err(Fail::bad(format!("“{}” is too long. The limit is {limit} characters.", f.name)));
            }
            let parts: Vec<_> = chars.chunks(CHUNK).map(|c| json!({"type": "text", "text": {"content": c.iter().collect::<String>()}})).collect();
            json!({kind: parts})
        }
        ("time", Content::One(v)) => {
            let ok = v.trim().len() == 5 && v.trim().parse::<jiff::civil::Time>().is_ok();
            if ok { json!({"time": v.trim()}) } else { return Err(Fail::bad(format!("“{}” should be a time such as 21:00.", f.label))) }
        }
        ("select", Content::One(v)) => json!({"select": option(v.trim())?}),
        ("multi_select", Content::Many(v)) => json!({"multi_select": v.iter().filter(|v| !v.is_empty()).map(|v| option(v)).collect::<Res<Vec<_>>>()?}),
        ("url", Content::One(v)) => {
            web_link(v.trim(), false)?;
            json!({"url": v.trim()})
        }
        ("email", Content::One(v)) if v.len() < 200 && v.contains('@') => json!({"email": v.trim()}),
        ("number", Content::One(v)) => json!({"number": v.trim().parse::<f64>().ok().filter(|n| n.is_finite()).ok_or_else(wrong)?}),
        ("checkbox", Content::One(v)) => json!({"checkbox": v == "true"}),
        _ => return Err(wrong()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(v: &str) -> Date {
        v.parse().unwrap()
    }
    fn field(kind: &str, options: &[&str]) -> Field {
        Field { name: "F".into(), label: "F".into(), kind: kind.into(), options: options.iter().map(|o| o.to_string()).collect() }
    }

    #[test]
    fn weekly_show_ends_on_its_last_episode() {
        let dates: Vec<_> = (0..15).map(|w| Some(plus(d("2026-01-08"), 7 * w))).collect();
        let s = schedule(&dates).unwrap();
        assert_eq!((s.start, s.end), (d("2026-01-08"), d("2026-04-16")));
        assert_eq!((s.week_day.as_str(), s.initial.as_str()), ("Thu", "1ep"));
    }

    #[test]
    fn full_drop_is_a_binge_week() {
        let s = schedule(&[Some(d("2026-06-25")); 8]).unwrap();
        assert_eq!((s.end, s.week_day.as_str(), s.initial.as_str()), (d("2026-07-02"), "Binge", "Binge"));
    }

    #[test]
    fn missing_dates_fall_back_to_weekly() {
        let s = schedule(&[Some(d("2026-03-01")), Some(d("2026-03-01")), None, None]).unwrap();
        assert_eq!((s.end, s.initial.as_str()), (d("2026-03-15"), "2ep"));
        assert!(s.note.is_some());
        assert!(schedule(&[None, None]).is_none());
        assert!(schedule(&[]).is_none());
    }

    #[test]
    fn quarters() {
        assert_eq!(quarter_year(d("2025-12-17"), 2026), ("Q1".into(), "2025-2026".into()));
        assert_eq!(quarter_year(d("2026-12-31"), 2026), ("Q4".into(), "2026".into()));
        assert_eq!(quarter_year(d("2026-04-01"), 2026), ("Q2".into(), "2026".into()));
    }

    #[test]
    fn edited_dates_are_compared_with_the_rest() {
        let t = Tracker { id: String::new(), name: String::new(), year: 2027, main: true, source: String::new() };
        let mut e = NewEntry {
            tracker: None,
            kind: Kind::Tv,
            tmdb_id: Some(1),
            season: Some(1),
            cover: None,
            videos: vec![],
            values: Values::new(),
            new_options: vec![],
            allow_duplicate: false,
            request: None,
        };
        e.values.insert("Air Dates".into(), Content::Range { start: "2027-04-02".into(), end: None });
        for (k, v) in [("Quarter", "Q1"), ("Year", "2027"), ("Week Day", "Binge")] {
            e.values.insert(k.into(), Content::One(v.into()));
        }
        assert_eq!(e.mismatches(&t), ["Quarter says Q1, but the start date suggests Q2."]);
    }

    #[test]
    fn fx_shows_on_hulu_are_fx() {
        let v = json!({"networks": [{"name": "Hulu"}], "production_companies": [{"name": "FX Productions"}]});
        assert_eq!(platform(Kind::Tv, &v), "FX");
        assert_eq!(platform(Kind::Tv, &json!({"networks": [{"name": "Hulu"}]})), "Hulu");
    }

    #[test]
    fn movies_use_their_own_studio() {
        let v = json!({"production_companies": [{"name": "Some Partner", "logo_path": "/partner.png"}, {"name": "Marvel Studios", "logo_path": "/marvel.png"}]});
        assert_eq!(maker_logo(Kind::Movie, &v, "Disney (MCU)").as_deref(), Some("/marvel.png"));
        assert_eq!(maker_logo(Kind::Movie, &v, "A24"), None, "never another studio's logo under this name");
        assert_eq!(maker_logo(Kind::Movie, &v, "Other").as_deref(), Some("/partner.png"));
    }

    #[test]
    fn options_people_add_are_recognised() {
        let options = ["Other".to_string(), "Max".into(), "Neon".into()];
        let film = |name: &str| json!({"production_companies": [{"name": name, "logo_path": "/n.png"}]});
        assert_eq!(added_option(Kind::Movie, &film("NEON"), &options), Some("Neon"));
        assert_eq!(added_option(Kind::Movie, &film("Maxwell Films"), &options), None);
        assert_eq!(maker_logo(Kind::Movie, &film("NEON"), "Neon").as_deref(), Some("/n.png"));
        let show = json!({"networks": [{"name": "ITV1", "logo_path": "/itv.png"}]});
        assert_eq!(maker_logo(Kind::Tv, &show, "BBC"), None, "never another network's logo under this name");
        assert_eq!(maker_logo(Kind::Tv, &show, "Other").as_deref(), Some("/itv.png"));
    }

    #[test]
    fn videos_for_the_right_season_come_first() {
        let v = |key: &str, kind: &str, name: &str, day: &str| json!({"site": "YouTube", "type": kind, "key": key, "name": name, "official": true, "published_at": day});
        let season =
            json!({"results": [v("teaser3", "Teaser", "Teaser", "2026-01-01"), v("final3", "Trailer", "Final", "2026-03-01"), v("first3", "Trailer", "Trailer", "2026-02-01")]});
        let show = json!({"results": [
            v("season1", "Trailer", "Season 1 Trailer", "2022-01-01"), v("general", "Trailer", "Official Trailer", "2022-01-02"), v("named3", "Trailer", "S03 | Trailer", "2026-02-02"),
            v("first3", "Trailer", "Trailer", "2026-02-01"), v("clip123", "Clip", "Clip", "2026-01-01"), v("\"><script>", "Trailer", "x", "2026-01-01")
        ]});
        let order = |n, a: &Value, b: &Value| videos(n, a, b).iter().map(|v| v.url.rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(order(Some(3), &season, &show), ["first3", "named3", "final3", "teaser3", "general", "season1"]);
        let film = json!({"results": [v("teaser0", "Trailer", "Official Teaser Trailer", "2025-12-01"), v("signed0", "Trailer", "American Sign Language Trailer", "2026-01-01"), v("main000", "Trailer", "Official Trailer", "2026-03-01")]});
        assert_eq!(order(None, &Value::Null, &film), ["main000", "signed0", "teaser0"]);
        let first = json!({"results": [v("teaser1", "Teaser", "Teaser", "2026-01-01")]});
        assert_eq!(order(Some(1), &first, &json!({"results": [v("general", "Trailer", "Trailer", "2026-02-01")]})), ["general", "teaser1"]);
        assert_eq!(order(None, &Value::Null, &json!({"results": [v("sequel", "Trailer", "Season 9 joke", "2026-02-01")]})), ["sequel"]);
        assert_eq!((named_season("The Show Season 12: Trailer"), named_season("S02 Teaser"), named_season("Stars")), (Some(12), Some(2), None));
    }

    #[test]
    fn season_text_comes_first() {
        let d = json!({"overview": "Show", "tagline": "Line"});
        let from = |v: Vec<Text>| v.iter().map(|t| t.from).collect::<Vec<_>>();
        assert_eq!(from(texts(Kind::Tv, Some(1), &json!({"overview": "Season"}), &d)), ["season", "title", "tagline"]);
        assert_eq!(from(texts(Kind::Tv, Some(2), &json!({"overview": " "}), &d)), ["title", "tagline"]);
        assert_eq!(from(texts(Kind::Movie, None, &Value::Null, &json!({}))), [""; 0]);
    }

    #[test]
    fn video_links() {
        for l in ["https://youtu.be/a8RHqN93qfo?si=x", "https://www.youtube.com/watch?pp=1&v=a8RHqN93qfo", "https://m.youtube.com/embed/a8RHqN93qfo"] {
            assert_eq!(youtube_key(l).as_deref(), Some("a8RHqN93qfo"), "{l}");
            assert_eq!(video_block(l)["type"], "video");
        }
        assert_eq!(youtube_key("https://evil.test/watch?v=a8RHqN93qfo"), None);
        assert_eq!(youtube_key("https://youtu.be/\"onload"), None);
        assert_eq!(video_block("https://example.com/v")["embed"]["url"], "https://example.com/v");
    }

    #[test]
    fn values_are_checked() {
        let one = |v: &str| Content::One(v.into());
        assert!(property(&field("select", &["S01"]), &one("S11"), false).is_err());
        assert!(property(&field("select", &["S01"]), &one("S11"), true).is_ok());
        assert!(property(&field("url", &[]), &one("javascript:alert(1)"), false).is_err());
        assert!(property(&field("url", &[]), &one("https://example.com"), false).is_ok());
        let range = |a: &str, b: &str| Content::Range { start: a.into(), end: Some(b.into()) };
        assert!(property(&field("date", &[]), &range("2026-02-02", "2026-01-01"), false).is_err());
        assert!(property(&field("date", &[]), &range("2026-02-30", ""), false).is_err());
        assert!(property(&field("date", &[]), &range("", ""), false).unwrap().is_none());
        assert!(property(&field("select", &[]), &Content::Many(vec![]), false).is_err());
        assert!(property(&field("rich_text", &[]), &one("  "), false).unwrap().is_none());
        let long = property(&field("rich_text", &[]), &one(&"é".repeat(4500)), false).unwrap().unwrap();
        assert_eq!(long["rich_text"].as_array().unwrap().len(), 3);
        assert!(web_link("https://user@evil.test/a.jpg", true).is_err());
        assert!(web_link("http://a.test/a.jpg", true).is_err());
        for bad in ["https://a;script-src-elem/x.jpg", "https://a,b/x.jpg", "https://a'b/x.jpg", "https://*/x.jpg"] {
            assert!(web_link(bad, true).is_err() && origin(bad).is_none(), "{bad}");
        }
        assert_eq!(origin("https://pics.example.com:8443/x.jpg?y").as_deref(), Some("https://pics.example.com:8443"));
    }
}
