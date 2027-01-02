//! Outgoing webhooks: telling other apps, Discord above all, what happens here.
//!
//! What happened goes in a queue in the database, so neither a restart nor an outage loses it. The message is only
//! put together when it is sent. A title that was undone or changed again by then is left out or shown as it is.

use crate::{
    App,
    auth::{Fields, User, now},
    board::for_visitor,
    brand,
    crypto::{hash, id as new_id},
    dates::{day, eastern, long, today},
    db::{int, json, parsed, text},
    error::{Fail, Res, Why},
    logos::{self, Logo},
    model::{Cell, Entry, Icon, Tag},
    pages::csrf,
    paint,
    pictures::{id_in, leads_inside, mime_of},
    refresh::MATCH,
    requests::moment,
    store::{Title, clock, first_views, passes},
    tmdb::{Item, Kind, image, season_number},
    tracker::{Content, Tracker, web_link},
    vals,
    view::words,
};
use jiff::civil::{Date, Time};
use maud::{Html as Markup, html};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::time::sleep;
use url::Url;
use utoipa::ToSchema;

/// How long to wait before telling anyone, in seconds. Long enough to undo a mistake, and for TMDB to be asked for what is missing.
const WAIT: i64 = 30;
/// How long an app that can't be reached is tried.
const PATIENCE: i64 = 86400;
/// The most messages one webhook may have waiting.
const ROOM: usize = 500;
/// The largest picture sent along. Discord refuses more than 10 MB.
const LARGEST: usize = 8 << 20;
/// The most cards that follow a week's list.
const CARDS: usize = 15;
/// The most previews Discord adds to one message. A longer week gets pictures, so that no title goes without its card.
const PREVIEWS: usize = 5;
/// Discord's mark for a message that makes no sound.
const QUIET: u32 = 1 << 12;

/// Something other apps can be told about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// A title was added to a tracker.
    Added,
    /// Once a week, with the titles that start in the seven days from then on.
    ThisWeek,
    /// TMDB has an update for a title, which waits for an editor.
    UpdatePending,
    /// An editor accepted an update from TMDB.
    Updated,
    /// Someone changed a title themselves.
    Edited,
    /// Another app asked for a title, which waits for an editor.
    Request,
}

struct Kinds {
    event: Event,
    name: &'static str,
    label: &'static str,
    message: &'static str,
}

const EVENTS: [Kinds; 6] = [
    Kinds { event: Event::Added, name: "added", label: "A title is added to the tracker", message: "New on {tracker}" },
    Kinds { event: Event::ThisWeek, name: "this_week", label: "Once a week: what starts in the next seven days", message: "Starting this week" },
    Kinds { event: Event::Updated, name: "updated", label: "An update from TMDB is accepted", message: "Updated on {tracker}" },
    Kinds { event: Event::Edited, name: "edited", label: "Someone edits a title", message: "Edited on {tracker}" },
    Kinds { event: Event::UpdatePending, name: "update_pending", label: "An update is waiting for an editor", message: "An update is waiting for {title}" },
    Kinds { event: Event::Request, name: "request", label: "A request is waiting for an editor", message: "{person} asked for {title}" },
];

impl Event {
    fn about(self) -> &'static Kinds {
        EVENTS.iter().find(|k| k.event == self).unwrap_or(&EVENTS[0])
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Day {
    #[default]
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

const DAYS: [(Day, &str); 7] = [
    (Day::Monday, "Monday"),
    (Day::Tuesday, "Tuesday"),
    (Day::Wednesday, "Wednesday"),
    (Day::Thursday, "Thursday"),
    (Day::Friday, "Friday"),
    (Day::Saturday, "Saturday"),
    (Day::Sunday, "Sunday"),
];

/// When the weekly message goes out, in US Eastern time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Weekly {
    pub day: Day,
    /// Hours and minutes, as in `09:00`.
    #[schema(example = "09:00")]
    pub time: String,
}

impl Default for Weekly {
    fn default() -> Self {
        Self { day: Day::Monday, time: "09:00".into() }
    }
}

impl Weekly {
    fn at(&self) -> Option<Time> {
        self.time.parse().ok()
    }

    /// The first time after this moment. Worked out from the date, so that it stays at the same hour when the clocks change.
    fn next(&self, after: i64) -> Option<i64> {
        let zone = eastern();
        let first = zone.to_datetime(jiff::Timestamp::from_second(after).ok()?).date();
        (0..8).find_map(|n| {
            let date = first.saturating_add(jiff::Span::new().days(n));
            let right = DAYS[date.weekday().to_monday_zero_offset() as usize].0 == self.day;
            let then = zone.to_timestamp(date.to_datetime(self.at()?)).ok()?.as_second();
            (right && then > after).then_some(then)
        })
    }
}

/// How a title is shown in Discord.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Look {
    /// As a picture of its card on the tracker.
    #[default]
    Card,
    /// In Discord's own layout, as text that can be selected and searched.
    Discord,
    /// As a link only, for which Discord shows a preview with the card. A week is then a single message. Discord has to be
    /// able to open the tracker, so while Browse is closed to visitors, pictures are sent instead.
    Link,
}

impl Look {
    fn name(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::Discord => "discord",
            Self::Link => "link",
        }
    }

    fn named(name: &str) -> Self {
        [Self::Discord, Self::Link].into_iter().find(|l| l.name() == name).unwrap_or_default()
    }
}

/// Which titles a webhook is about, so that shows and movies can go to different channels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Only {
    #[default]
    All,
    Shows,
    Movies,
}

/// Each with its name, and what it is called on the page.
const ONLY: [(Only, &str, &str); 3] = [(Only::All, "all", "Shows and movies"), (Only::Shows, "shows", "Only shows"), (Only::Movies, "movies", "Only movies")];

impl Only {
    fn name(self) -> &'static str {
        ONLY.iter().find(|o| o.0 == self).map_or("all", |o| o.1)
    }

    fn named(name: &str) -> Self {
        ONLY.iter().find(|o| o.1 == name).map(|o| o.0).unwrap_or_default()
    }

    fn has(self, movie: bool) -> bool {
        match self {
            Self::All => true,
            Self::Shows => !movie,
            Self::Movies => movie,
        }
    }
}

fn is_movie(category: &str) -> bool {
    category.contains("Movie")
}

/// An app that gets told. Its address is a secret, so only where it leads is ever shown.
#[derive(Clone, Serialize, ToSchema)]
pub struct Outgoing {
    pub id: String,
    pub name: String,
    pub made_by: String,
    /// The server it sends to.
    pub host: String,
    /// Whether it gets Discord messages. Any other address gets plain JSON.
    pub discord: bool,
    pub events: Vec<Event>,
    /// Texts to use instead of the usual ones.
    pub messages: BTreeMap<Event, String>,
    /// Which titles it gets messages about.
    pub titles: Only,
    pub look: Look,
    /// When the weekly message goes out, for webhooks that send it.
    pub weekly: Weekly,
    pub paused: bool,
    /// When the next weekly message goes out, or 0.
    #[serde(skip)]
    pub due: i64,
    /// Why the last message didn't arrive, if it didn't.
    pub problem: Option<String>,
    #[serde(skip)]
    pub created: i64,
    #[serde(skip)]
    pub used: i64,
}

/// What to change about one. Whatever is left out stays as it is.
#[derive(Default, Deserialize, ToSchema)]
pub struct Settings {
    pub name: Option<String>,
    /// Where to send to. A Discord webhook's address gets Discord messages, and any other gets JSON. Can't be read back.
    pub address: Option<String>,
    /// What to tell it about.
    pub events: Option<Vec<Event>>,
    /// Texts to use instead of the usual ones, by event. They can contain {title}, {season}, {tracker}, {person}, {app} and {link}.
    pub messages: Option<BTreeMap<Event, String>>,
    /// Which titles to tell it about. The rest are left out of every message.
    pub titles: Option<Only>,
    /// How titles are shown, which matters to Discord only.
    pub look: Option<Look>,
    /// When `this_week` goes out.
    pub weekly: Option<Weekly>,
    pub paused: Option<bool>,
}

/// A picture for a message.
pub enum Picture {
    None,
    /// On the open web, where Discord can get it.
    Link(String),
    File(Vec<u8>),
}

/// What goes out: plain JSON, or a form with pictures for Discord.
enum Body {
    Json(Value),
    Form(Form),
}

/// Everything a message can have in it, in the order of the card on Browse.
pub struct Card {
    movie: bool,
    pub title: String,
    season: String,
    tmdb_id: Option<u64>,
    tracker: String,
    person: String,
    /// Where the title is on this site.
    link: String,
    starts: String,
    ends: String,
    network: String,
    pub overview: String,
    pub lines: Vec<(String, Cell)>,
    /// How many of those come before the title.
    pub title_at: usize,
    /// A field, what it is now and what TMDB says.
    updates: Vec<(String, String, String)>,
    /// A picture's address on this site or the web.
    pub cover: Option<String>,
    /// Path of TMDB's poster.
    pub poster: Option<String>,
    pub icon: Option<Icon>,
}

enum Trouble {
    /// Seconds to wait.
    Busy(i64),
    /// The address no longer works.
    Gone(String),
    /// This message isn't accepted, and never will be.
    Refused(String),
    Down(String),
}

impl Trouble {
    fn text(&self) -> String {
        match self {
            Self::Busy(_) => "It gets too many messages at the moment.".into(),
            Self::Gone(m) | Self::Refused(m) | Self::Down(m) => m.clone(),
        }
    }
}

/// Discord webhooks are told apart by the way their address is built, which also works for services that stand in front of Discord.
fn is_discord(u: &Url) -> bool {
    let parts: Vec<&str> = u.path().split('/').filter(|p| !p.is_empty()).collect();
    parts
        .iter()
        .position(|p| *p == "webhooks")
        .is_some_and(|i| i > 0 && parts[0] == "api" && parts.get(i + 1).is_some_and(|n| n.len() > 3 && n.bytes().all(|b| b.is_ascii_digit())) && parts.len() == i + 3)
}

/// Puts values in a message's text. What a value contains is never looked at again.
fn filled(template: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        out += before;
        match after.split_once('}').and_then(|(name, then)| Some((value(name)?, then))) {
            Some((v, then)) => {
                out += &v;
                rest = then;
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out + rest
}

/// Text that Discord shows as it is, without formatting, links or mentions. Some of it comes from strangers.
fn plain(v: &str) -> String {
    v.chars().fold(String::new(), |mut out, c| {
        if c == '@' {
            // Mentions don't care about a backslash.
            out.push_str("@\u{200b}");
        } else {
            if c.is_ascii_punctuation() && !matches!(c, ',' | '.' | '\'' | '"' | '!' | '?' | '&' | '%' | '/' | ';') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    })
}

fn cut(v: &str, most: usize) -> String {
    if v.chars().count() <= most { v.into() } else { v.chars().take(most - 1).chain(['…']).collect() }
}

/// Who a message may alert: only those its author wrote in its text themselves.
fn mentions(template: &str) -> Value {
    let ids = |start: &str| -> Vec<&str> {
        let all = template.split(start).skip(1).filter_map(|p| p.split_once('>')).map(|(n, _)| n.trim_start_matches('!'));
        all.filter(|n| !n.is_empty() && n.len() < 25 && n.bytes().all(|b| b.is_ascii_digit())).take(20).collect()
    };
    let everyone = template.contains("@everyone") || template.contains("@here");
    json!({"parse": if everyone { vec!["everyone"] } else { vec![] }, "roles": ids("<@&"), "users": ids("<@")})
}

/// A message for Discord. Each file has its name and what to read out to those who can't see it.
fn form(mut body: Value, files: Vec<(String, String, Vec<u8>)>) -> Form {
    body["attachments"] = files.iter().enumerate().map(|(i, (name, about, _))| json!({"id": i, "filename": name, "description": cut(about, 1000)})).collect();
    let start = Form::new().text("payload_json", body.to_string());
    files.into_iter().enumerate().fold(start, |f, (i, (name, _, bytes))| f.part(format!("files[{i}]"), Part::bytes(bytes).file_name(name)))
}

/// A row's key in the queue, which is the same for the same thing.
fn row_key(hook: &str, event: Event, about: &str) -> String {
    hash(&format!("{hook}\0{}\0{about}", event.about().name))
}

fn color(hex: &str) -> u32 {
    u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0)
}

fn said(name: &str, v: Option<&Content>) -> String {
    match v {
        Some(Content::One(v)) if name == "Air Time" => clock(v),
        Some(Content::One(v)) => v.clone(),
        Some(Content::Many(v)) => v.join(", "),
        Some(Content::Range { start, end }) => match end {
            Some(e) => format!("{} → {}", long(start), long(e)),
            None => long(start),
        },
        None => String::new(),
    }
}

impl Card {
    /// A value for a placeholder.
    fn value(&self, name: &str) -> Option<String> {
        Some(match name {
            "title" => self.title.clone(),
            "season" => self.season.clone(),
            "tracker" if self.tracker.is_empty() => brand::current().look.name.clone(),
            "tracker" => self.tracker.clone(),
            "person" if self.person.is_empty() => "Someone".into(),
            "person" => self.person.clone(),
            "app" => brand::current().look.name.clone(),
            "link" => self.link.clone(),
            _ => return None,
        })
    }

    /// Where its network's logo is kept.
    pub fn slot(&self) -> String {
        App::slot_of(if self.movie { "Movie" } else { "Television" }, &self.network)
    }

    /// Whether it is still to come, which gives the card another color.
    pub fn later(&self) -> bool {
        day(&self.starts).is_some_and(|d| d > today())
    }

    pub fn can_be_drawn(&self) -> bool {
        paint::can_write(&self.title, &self.lines)
    }

    /// The title, leading to its page. Unless a preview of the page is wanted, the link is in brackets, which keeps Discord
    /// from adding one. Discord remembers previews by address, so the card's version is part of it.
    fn linked(&self, preview: Option<&str>) -> String {
        let name = if self.title.is_empty() { "Unnamed".into() } else { plain(&cut(&self.title, 200)) };
        match preview {
            Some(version) => format!("[**{name}**]({}?card={version})", self.link),
            None => format!("[**{name}**](<{}>)", self.link),
        }
    }

    /// What goes under the message's text when the card itself is a picture or a preview.
    fn below(&self, app: &App, preview: Option<&str>) -> String {
        let blank = |v: &str| if v.is_empty() { "Blank".to_string() } else { plain(&cut(v, 90)) };
        let changes = self
            .updates
            .iter()
            .take(6)
            .map(|(n, now, new)| format!("\n- {}: {}", plain(n), if n == MATCH { plain(&cut(new, 180)) } else { format!("{} → **{}**", blank(now), blank(new)) }));
        let decide = if self.updates.is_empty() { String::new() } else { format!("\n[Decide under Updates](<{}>)", app.cfg.link("/updates")) };
        let read = self.read_up().map_or(String::new(), |l| format!("\n[Read about it on TMDB](<{l}>)"));
        self.linked(preview) + &changes.collect::<String>() + &decide + &read
    }

    /// Where to read about a title that someone asked for. One on a tracker, which is the only kind to name it, has a page here that says enough.
    fn read_up(&self) -> Option<String> {
        let kind = if self.movie { Kind::Movie } else { Kind::Tv };
        self.tmdb_id.filter(|_| self.tracker.is_empty()).map(|id| kind.page(id))
    }

    /// The card in words, for those who can't see it.
    pub fn spoken(&self) -> String {
        std::iter::once(self.title.clone()).chain(self.lines.iter().map(|(_, c)| words(c))).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
    }

    /// The card as a Discord embed. An embed always has its picture at the bottom.
    fn embed(&self, app: &App) -> Value {
        let look = &brand::current().look;
        let line = |(name, c): &(String, Cell)| {
            let v = match c {
                Cell::Tags(t) => t.iter().map(|t| format!("`{}`", t.name.replace('`', "'"))).collect::<Vec<_>>().join(" "),
                c => plain(&cut(&words(c), 1000)),
            };
            if name == "Logline" { format!("\n{v}") } else { v }
        };
        let mut lines: Vec<String> = self.lines.iter().map(line).filter(|l| !l.trim().is_empty()).collect();
        if !self.updates.is_empty() {
            lines.push(format!("\n[Decide under Updates]({})", app.cfg.link("/updates")));
        }
        if let Some(l) = self.read_up() {
            lines.push(format!("\n[Read about it on TMDB]({l})"));
        }
        let blank = |v: &str| if v.is_empty() { "Blank".to_string() } else { plain(&cut(v, 300)) };
        let updates = self
            .updates
            .iter()
            .take(10)
            .map(|(name, now, new)| json!({"name": cut(&plain(name), 250), "value": if name == MATCH { new.clone() } else { format!("{} → **{}**", blank(now), blank(new)) }}));
        let title = if self.title.is_empty() { "Unnamed".into() } else { plain(&self.title) };
        json!({
            "title": cut(&title, 250), "url": self.link, "description": cut(lines.join("\n").trim(), 3000), "color": color(&look.accent),
            "fields": updates.collect::<Vec<_>>(), "footer": {"text": cut(if self.tracker.is_empty() { &look.name } else { &self.tracker }, 200)},
        })
    }

    /// What apps other than Discord get.
    fn plain_json(&self, app: &App, event: &str, message: &str) -> Value {
        let some = |v: &str| (!v.is_empty()).then(|| v.to_string());
        let on_web = |v: &String| if v.starts_with('/') { app.cfg.link(v) } else { v.clone() };
        json!({
            "event": event, "text": message, "content": message, "title": self.title, "type": if self.movie { "movie" } else { "show" },
            "season": (!self.movie && !self.season.is_empty()).then(|| season_number(&self.season)), "tmdb_id": self.tmdb_id,
            "starts": some(&self.starts), "ends": some(&self.ends), "network": some(&self.network), "overview": some(&self.overview),
            "tracker": some(&self.tracker), "person": some(&self.person), "link": self.link,
            "image": self.cover.as_ref().map(on_web), "poster": self.poster.as_ref().map(|p| image(p, "w500")),
            "fields": self.lines.iter().map(|(n, c)| (n.clone(), words(c).into())).collect::<serde_json::Map<_, _>>(),
            "updates": self.updates.iter().map(|(f, now, new)| json!({"field": f, "now": some(now), "new": new})).collect::<Vec<_>>(),
            "at": now(),
        })
    }
}

impl Outgoing {
    /// The text for an event.
    fn template(&self, event: Event) -> &str {
        self.messages.get(&event).map_or(event.about().message, |m| m)
    }
}

impl App {
    pub async fn outgoing(&self) -> Res<Vec<Outgoing>> {
        let rows = self
            .db()
            .rows("SELECT id, name, url, events, messages, paused, made_by, created, used, problem, weekly, due, look, titles FROM outgoing ORDER BY created DESC, id", &[])
            .await?;
        let read = |r| {
            // Missing if APP_KEY was changed, and then it can only be entered again.
            let u = self.vault.open("outgoing", &text(r, "url")).and_then(|u| Url::parse(&u).ok());
            Outgoing {
                id: text(r, "id"),
                name: text(r, "name"),
                made_by: text(r, "made_by"),
                host: u.as_ref().and_then(|u| u.host_str()).unwrap_or_default().into(),
                discord: u.as_ref().is_some_and(is_discord),
                events: parsed(&text(r, "events")),
                messages: parsed(&text(r, "messages")),
                titles: Only::named(&text(r, "titles")),
                look: Look::named(&text(r, "look")),
                weekly: parsed(&text(r, "weekly")),
                due: text(r, "due").parse().unwrap_or(0),
                paused: int(r, "paused") != 0,
                problem: Some(text(r, "problem")).filter(|p| !p.is_empty()),
                created: int(r, "created"),
                used: int(r, "used"),
            }
        };
        Ok(rows.iter().map(read).collect())
    }

    async fn one_outgoing(&self, id: &str) -> Res<Outgoing> {
        self.outgoing().await?.into_iter().find(|o| o.id == id).ok_or_else(|| Fail::new(404, "That webhook is no longer there."))
    }

    fn check_address(&self, address: &str) -> Res<()> {
        web_link(address, !self.cfg.private_webhooks)?;
        if !self.cfg.private_webhooks && leads_inside(address) {
            return Err(Fail::bad("A webhook's address must lead to the open internet."));
        }
        let u = Url::parse(address).map_err(|_| Fail::bad("That isn't a web address."))?;
        if u.host_str().is_some_and(|h| h == "discord.com" || h.ends_with(".discord.com") || h == "discordapp.com" || h == "discord.gg") && !is_discord(&u) {
            return Err(Fail::bad("That's not a Discord webhook. In Discord, open the channel's settings, then Integrations → Webhooks, and use Copy Webhook URL."));
        }
        Ok(())
    }

    /// Makes one, or changes the one with this ID. Returns its ID.
    pub async fn set_outgoing(&self, by: &User, id: Option<&str>, s: Settings) -> Res<String> {
        let old = match id {
            Some(id) => Some(self.one_outgoing(id).await?),
            None => None,
        };
        let name = match (&s.name, &old) {
            (Some(n), _) => n.trim().chars().take(80).collect(),
            (None, Some(o)) => o.name.clone(),
            _ => String::new(),
        };
        if name.is_empty() {
            return Err(Fail::bad("Give the webhook a name."));
        }
        let mut events = s.events.or(old.as_ref().map(|o| o.events.clone())).unwrap_or_default();
        events.sort();
        events.dedup();
        if events.is_empty() {
            return Err(Fail::bad("Choose at least one thing to send."));
        }
        let mut messages = s.messages.or(old.as_ref().map(|o| o.messages.clone())).unwrap_or_default();
        messages.values_mut().for_each(|m| *m = m.trim().chars().take(500).collect());
        messages.retain(|e, m| !m.is_empty() && m != e.about().message);
        let address = s.address.as_deref().map(str::trim).filter(|a| !a.is_empty());
        if let Some(a) = address {
            self.check_address(a)?;
        }
        let titles = s.titles.or(old.as_ref().map(|o| o.titles)).unwrap_or_default();
        let look = s.look.or(old.as_ref().map(|o| o.look)).unwrap_or_default();
        let mut weekly = s.weekly.or(old.as_ref().map(|o| o.weekly.clone())).unwrap_or_default();
        let due = weekly.at().and_then(|_| weekly.next(now())).ok_or_else(|| Fail::bad("Enter the time as hours and minutes, such as 09:00."))?;
        weekly.time = weekly.at().map_or(weekly.time, |t| t.strftime("%H:%M").to_string());
        let due = if events.contains(&Event::ThisWeek) { due } else { 0 };
        let paused = s.paused.unwrap_or(old.as_ref().is_some_and(|o| o.paused));
        let db = self.db();
        let Some(old) = old else {
            let sealed = self.vault.seal("outgoing", address.ok_or_else(|| Fail::bad("Enter the address to send to."))?);
            let id = new_id();
            db.run(
                "INSERT INTO outgoing (id, name, url, events, messages, paused, made_by, created, weekly, due, look, titles, used, problem) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, '')",
                vals![&id, &name, sealed, json(&events), json(&messages), i64::from(paused), by.name.chars().take(190).collect::<String>(), now(), json(&weekly), due.to_string(), look.name(), titles.name()],
            )
            .await?;
            self.told.notify_one();
            self.record(&by.name, &format!("Created the outgoing webhook “{name}”")).await;
            return Ok(id);
        };
        db.run(
            "UPDATE outgoing SET name = ?, events = ?, messages = ?, paused = ?, weekly = ?, due = ?, look = ?, titles = ? WHERE id = ?",
            vals![&name, json(&events), json(&messages), i64::from(paused), json(&weekly), due.to_string(), look.name(), titles.name(), &old.id],
        )
        .await?;
        self.told.notify_one();
        if let Some(a) = address {
            db.run("UPDATE outgoing SET url = ?, problem = '' WHERE id = ?", vals![self.vault.seal("outgoing", a), &old.id]).await?;
        }
        if paused != old.paused {
            // What waited while it was paused is old news.
            db.run("DELETE FROM outbox WHERE hook = ?", vals![&old.id]).await?;
            db.run("UPDATE outgoing SET problem = '' WHERE id = ?", vals![&old.id]).await?;
            self.record(&by.name, &format!("{} the outgoing webhook “{name}”", if paused { "Paused" } else { "Resumed" })).await;
        }
        if address.is_some() || name != old.name || events != old.events || messages != old.messages || weekly != old.weekly || look != old.look || titles != old.titles {
            self.record(&by.name, &format!("Changed the outgoing webhook “{name}”")).await;
        }
        Ok(old.id)
    }

    pub async fn remove_outgoing(&self, by: &User, id: &str) -> Res<()> {
        let o = self.one_outgoing(id).await?;
        self.db().run("DELETE FROM outgoing WHERE id = ?", vals![id]).await?;
        self.db().run("DELETE FROM outbox WHERE hook = ?", vals![id]).await?;
        self.record(&by.name, &format!("Removed the outgoing webhook “{}”", o.name)).await;
        Ok(())
    }

    /// Has every webhook that wants to know told about something. `about` is a title's ID, or a request's. What happened has been
    /// saved by now, so trouble here is only logged.
    pub async fn tell(&self, event: Event, about: &str) {
        if let Err(f) = self.queue(event, about).await {
            f.log();
        }
    }

    async fn queue(&self, event: Event, about: &str) -> Res<()> {
        let db = self.db();
        for r in db.rows("SELECT id, events FROM outgoing WHERE paused = 0", &[]).await? {
            if !parsed::<Vec<Event>>(&text(&r, "events")).contains(&event) {
                continue;
            }
            let hook = text(&r, "id");
            // The same thing twice in a short time is one message, which then shows how it turned out.
            let key = |e: Event| row_key(&hook, e, about);
            let waiting = db.rows("SELECT id FROM outbox WHERE hook = ?", vals![&hook]).await?;
            let waits = |e: Event| waiting.iter().any(|w| text(w, "id") == key(e));
            if waiting.len() >= ROOM || (matches!(event, Event::Updated | Event::Edited) && waits(Event::Added)) {
                continue;
            }
            let time = now();
            if waits(event) {
                db.run("UPDATE outbox SET created = ? WHERE id = ?", vals![time, key(event)]).await?;
            } else {
                db.claim(
                    "INSERT INTO outbox (id, hook, event, about, due, tries, created) VALUES (?, ?, ?, ?, ?, 0, ?)",
                    vals![key(event), &hook, event.about().name, about, time + WAIT, time],
                )
                .await?;
            }
        }
        self.told.notify_one();
        Ok(())
    }

    /// The titles that start in the seven days from this date on, earliest first. Those filed under TBD don't count, because their date isn't settled.
    async fn starting(&self, from: Date, only: Only) -> Res<Vec<String>> {
        let end = from.saturating_add(jiff::Span::new().days(7));
        let mut found = BTreeMap::new();
        for t in self.trackers().await? {
            for e in self.entries(&t.source).await?.iter() {
                let settled = !matches!(e.cell("Quarter"), Some(Cell::Tags(t)) if t.iter().any(|t| t.name == "TBD"));
                if settled && only.has(is_movie(&e.row.category)) && day(&e.row.start).is_some_and(|d| d >= from && d < end) {
                    // In Notion, a title that runs into another year is listed in both.
                    found.entry((e.row.start.clone(), e.row.title.clone(), e.row.season.clone())).or_insert(e.row.page_id.clone());
                }
            }
        }
        Ok(found.into_values().collect())
    }

    /// Queues a card for each title on a week's list. Only Discord gets those, as the list has everything for other apps.
    async fn queue_cards(&self, hook: &Outgoing, titles: &[String], time: i64) -> Res<()> {
        // With previews, the list has them already.
        if self.week_has_previews(hook, titles.len()).await? {
            return Ok(());
        }
        for (i, id) in titles.iter().take(CARDS).enumerate().filter(|_| hook.discord) {
            let key = row_key(&hook.id, Event::ThisWeek, id);
            let args = vals![key, &hook.id, Event::ThisWeek.about().name, id, time, time + 1 + i as i64];
            self.db().claim("INSERT INTO outbox (id, hook, event, about, due, tries, created) VALUES (?, ?, ?, ?, ?, 0, ?)", args).await?;
        }
        Ok(())
    }

    /// Queues the weekly messages whose time has come. Returns when the next one is.
    async fn queue_weekly(&self, hooks: &[Outgoing]) -> Res<Option<i64>> {
        let (mut next, time) = (None::<i64>, now());
        for o in hooks.iter().filter(|o| !o.paused && o.events.contains(&Event::ThisWeek)) {
            let mut due = o.due;
            if due <= time {
                let date = jiff::Timestamp::from_second(due).map(|t| eastern().to_datetime(t).date());
                // After a long outage it would be about a week that is partly over.
                if let Some(from) = date.ok().filter(|_| time - due < PATIENCE) {
                    let titles = self.starting(from, o.titles).await?;
                    if !titles.is_empty() {
                        let about = from.to_string();
                        let args = vals![row_key(&o.id, Event::ThisWeek, &about), &o.id, Event::ThisWeek.about().name, &about, time, time];
                        self.db().claim("INSERT INTO outbox (id, hook, event, about, due, tries, created) VALUES (?, ?, ?, ?, ?, 0, ?)", args).await?;
                        self.queue_cards(o, &titles, time).await?;
                    }
                }
                due = o.weekly.next(time).unwrap_or(time + PATIENCE);
                // Only now, so that a restart in between leaves it to be done again. Nothing is queued twice. If someone changed the time meanwhile, theirs counts.
                self.db().run("UPDATE outgoing SET due = ? WHERE id = ? AND due = ?", vals![due.to_string(), &o.id, o.due.to_string()]).await?;
            }
            next = Some(next.map_or(due, |n| n.min(due)));
        }
        Ok(next)
    }

    /// The message about a week.
    async fn week(self: &Arc<Self>, o: &Outgoing, from: Date) -> Res<Option<Body>> {
        let mut cards = vec![];
        let titles = self.starting(from, o.titles).await?;
        for id in &titles {
            cards.extend(self.card(Event::ThisWeek, id).await?);
        }
        if cards.is_empty() {
            return Ok(None);
        }
        let template = o.template(Event::ThisWeek);
        let about = |n: &str| match n {
            "title" => Some(cards.iter().map(|c| c.title.as_str()).collect::<Vec<_>>().join(", ")),
            "app" | "tracker" => Some(brand::current().look.name.clone()),
            "link" => Some(self.cfg.link("/")),
            "season" | "person" => Some(String::new()),
            _ => None,
        };
        if !o.discord {
            let text = filled(template, about);
            let titles: Vec<Value> = cards.iter().map(|c| c.plain_json(self, "this_week", &text)).collect();
            return Ok(Some(Body::Json(
                json!({"event": "this_week", "text": text, "content": text, "from": from.to_string(), "titles": titles, "link": self.cfg.link("/"), "at": now()}),
            )));
        }
        let mut content = cut(&filled(template, |n| about(n).map(|v| if n == "link" { v } else { plain(&v) })), 900);
        let previews = self.week_has_previews(o, titles.len()).await?;
        for (i, c) in cards.iter().enumerate() {
            let version = if previews { Some(self.card_version(c).await?) } else { None };
            let date = day(&c.starts).map(|d| d.strftime("%a, %b %-d").to_string()).unwrap_or_default();
            let rest = [&c.season, &c.network].into_iter().filter(|v| !v.is_empty()).map(|v| format!(" · {}", plain(v))).collect::<String>();
            let line = format!("\n- {date} · {}{rest}", c.linked(version.as_deref()));
            // Discord takes 2000 characters.
            if content.chars().count() + line.chars().count() > 1950 {
                content += &format!("\n- and {} more", cards.len() - i);
                break;
            }
            content += &line;
        }
        Ok(Some(Body::Form(form(json!({"content": content, "allowed_mentions": mentions(template)}), vec![]))))
    }

    /// What to send for something in the queue, or nothing if there is no longer anything to tell.
    async fn message(self: &Arc<Self>, o: &Outgoing, event: Event, about: &str) -> Res<Option<Body>> {
        if event == Event::ThisWeek
            && let Ok(from) = about.parse()
        {
            return self.week(o, from).await;
        }
        let Some(card) = self.card(event, about).await? else { return Ok(None) };
        if !o.titles.has(card.movie) {
            return Ok(None);
        }
        // The cards of a week come under its list, which has the text and made the sound.
        let (template, quiet) = if event == Event::ThisWeek { ("", true) } else { (o.template(event), false) };
        Ok(Some(self.body(o, event.about().name, template, &card, quiet).await?))
    }

    /// How a webhook shows titles right now. Discord can only preview pages that visitors can open.
    async fn look_for(&self, o: &Outgoing) -> Res<Look> {
        let closed = o.look == Look::Link && self.setting("browse_public").await?.as_deref() == Some("no");
        Ok(if closed { Look::Card } else { o.look })
    }

    async fn week_has_previews(&self, o: &Outgoing, titles: usize) -> Res<bool> {
        Ok(titles <= PREVIEWS && self.look_for(o).await? == Look::Link)
    }

    async fn body(&self, o: &Outgoing, event: &str, template: &str, card: &Card, quiet: bool) -> Res<Body> {
        // A request has no page yet that Discord could open. The quiet ones are a week's cards, which are only sent when its list has no previews.
        let look = match self.look_for(o).await? {
            Look::Link if quiet || event == Event::Request.about().name => Look::Card,
            look => look,
        };
        Ok(if o.discord { Body::Form(self.discord(look, template, card, quiet).await) } else { Body::Json(card.plain_json(self, event, &filled(template, |n| card.value(n)))) })
    }

    /// Sends this week's message now, and says what is wrong if it doesn't arrive.
    pub async fn send_week(self: &Arc<Self>, id: &str) -> Res<()> {
        let o = self.one_outgoing(id).await?;
        let Some(body) = self.week(&o, today()).await? else {
            let what = match o.titles {
                Only::All => "Nothing starts",
                Only::Shows => "No shows start",
                Only::Movies => "No movies start",
            };
            return Err(Fail::bad(format!("{what} in the next seven days, so there's nothing to send.")));
        };
        self.deliver_now(&o, body).await?;
        self.queue_cards(&o, &self.starting(today(), o.titles).await?, now()).await?;
        self.told.notify_one();
        Ok(())
    }

    /// Sends what is due. Returns how many seconds to wait for the next.
    async fn send_due(self: &Arc<Self>) -> Res<u64> {
        let db = self.db();
        let hooks = self.outgoing().await?;
        let weekly = self.queue_weekly(&hooks).await?;
        let mut held = HashSet::new();
        for r in db.rows("SELECT id, hook, event, about, tries, created FROM outbox WHERE due <= ? ORDER BY due, created, id", vals![now()]).await? {
            let (id, hook, tries, created) = (text(&r, "id"), text(&r, "hook"), int(&r, "tries"), int(&r, "created"));
            let event = EVENTS.iter().find(|k| k.name == text(&r, "event")).map(|k| k.event);
            let (Some(o), Some(event)) = (hooks.iter().find(|o| o.id == hook && !o.paused), event) else {
                db.run("DELETE FROM outbox WHERE id = ?", vals![&id]).await?;
                continue;
            };
            if held.contains(&hook) {
                continue;
            }
            let sent = match self.message(o, event, &text(&r, "about")).await {
                Ok(None) => Ok(false),
                Ok(Some(body)) => self.deliver(o, body).await.map(|_| true),
                Err(f) => {
                    let why = f.message.clone();
                    let busy = f.why;
                    f.log();
                    Err(if let Why::Busy(wait) = busy { Trouble::Busy(wait as i64) } else { Trouble::Down(why) })
                }
            };
            let done = |problem: String| async {
                // Unless the same thing happened again while this was on its way.
                self.db().run("DELETE FROM outbox WHERE id = ? AND created = ?", vals![&id, created]).await?;
                self.db().run("UPDATE outgoing SET problem = ? WHERE id = ?", vals![problem, &hook]).await
            };
            match sent {
                Ok(false) => {
                    db.run("DELETE FROM outbox WHERE id = ?", vals![&id]).await?;
                    continue;
                }
                Ok(true) => {
                    done(String::new()).await?;
                    db.run("UPDATE outgoing SET used = ? WHERE id = ?", vals![now(), &hook]).await?;
                }
                Err(Trouble::Busy(wait)) => {
                    db.run("UPDATE outbox SET due = ? WHERE hook = ? AND due < ?", vals![now() + wait, &hook, now() + wait]).await?;
                    held.insert(hook);
                }
                Err(Trouble::Gone(why)) => {
                    db.run("DELETE FROM outbox WHERE hook = ?", vals![&hook]).await?;
                    db.run("UPDATE outgoing SET paused = 1, problem = ? WHERE id = ?", vals![&why, &hook]).await?;
                    self.record("The app", &format!("Paused the outgoing webhook “{}”: {why}", o.name)).await;
                    held.insert(hook);
                }
                Err(Trouble::Refused(why)) => {
                    done(why).await?;
                }
                Err(Trouble::Down(why)) if now() - created > PATIENCE => {
                    done(why).await?;
                }
                Err(Trouble::Down(why)) => {
                    let wait = [60, 300, 1800][tries.clamp(0, 2) as usize];
                    db.run("UPDATE outbox SET tries = tries + 1 WHERE id = ?", vals![&id]).await?;
                    db.run("UPDATE outbox SET due = ? WHERE hook = ? AND due < ?", vals![now() + wait, &hook, now() + wait]).await?;
                    db.run("UPDATE outgoing SET problem = ? WHERE id = ?", vals![&why, &hook]).await?;
                    held.insert(hook);
                }
            }
            // Discord takes about two a second.
            sleep(Duration::from_millis(500)).await;
        }
        let next = db.row("SELECT due FROM outbox ORDER BY due LIMIT 1", &[]).await?;
        let next = [next.map(|r| int(&r, "due")), weekly].into_iter().flatten().min();
        Ok(next.map_or(3600, |due| (due - now()).clamp(1, 3600) as u64))
    }

    /// What a message is about, or nothing if there is no longer anything to tell.
    async fn card(self: &Arc<Self>, event: Event, about: &str) -> Res<Option<Card>> {
        if event == Event::Request {
            return self.request_card(about).await;
        }
        let (mut e, t) = match self.title_page(about).await {
            Err(f) if f.status == 404 => return Ok(None),
            found => found?,
        };
        // Nobody signs in to read a message, so it holds no more than a visitor sees.
        for_visitor(self, None, std::iter::once(&mut e)).await?;
        let own = if self.own() { self.find_title(about).await? } else { None };
        let mut updates = vec![];
        if event == Event::UpdatePending {
            let Some(o) = own.as_ref().filter(|o| !o.updates.is_empty()) else { return Ok(None) };
            let (now, hidden) = (o.values(), self.columns().await?.into_iter().filter(|c| !c.public).map(|c| c.name).collect::<Vec<_>>());
            updates = o.updates.iter().filter(|(n, _)| !hidden.contains(n)).map(|(n, v)| (n.clone(), said(n, now.get(n)), said(n, Some(v)))).collect();
        }
        Ok(Some(Card { updates, ..self.card_of(&e, &t, own.as_ref()).await? }))
    }

    /// A title's card, with what visitors may see of it.
    pub async fn card_of(self: &Arc<Self>, e: &Entry, t: &Tracker, own: Option<&Title>) -> Res<Card> {
        // The same fields in the same order as on the card, which anyone can rearrange under Layout.
        let layout = self.layout(&t.source).await?;
        let gallery = || layout.views.iter().filter(|v| v.kind == "gallery");
        let usual = first_views();
        let view = gallery().find(|v| passes(v, e)).or_else(|| gallery().next()).unwrap_or(&usual[0]);
        let shown = |name: &str, label: &str| Some((if label.is_empty() { name } else { label }.to_string(), e.cell(name)?.clone()));
        let title_at = view.fields.iter().take_while(|f| f.name != "Title").filter(|f| e.cell(&f.name).is_some()).count();
        let lines = view.fields.iter().filter(|f| f.name != "Title").filter_map(|f| shown(&f.name, &f.label)).collect();
        Ok(Card {
            movie: is_movie(&e.row.category),
            title: e.row.title.clone(),
            season: e.row.season.clone(),
            tmdb_id: own.and_then(|o| Item::read(&o.item)).map(|i| i.id),
            tracker: t.name.clone(),
            person: String::new(),
            link: self.cfg.link(&format!("/title/{}", e.row.page_id)),
            starts: e.row.start.get(..10).unwrap_or_default().into(),
            ends: e.row.end.get(..10).unwrap_or_default().into(),
            network: e.row.platform.clone(),
            overview: e.cell("Logline").map(words).unwrap_or_default(),
            lines,
            // A view can leave the title out, but a message can't.
            title_at: if view.fields.iter().any(|f| f.name == "Title") { title_at } else { 0 },
            updates: vec![],
            cover: e.cover.clone(),
            poster: own.map(|o| o.poster.clone()).filter(|p| !p.is_empty()),
            icon: e.icon.clone(),
        })
    }

    async fn request_card(&self, id: &str) -> Res<Option<Card>> {
        if self.db().row("SELECT id FROM requests WHERE id = ? AND dismissed = 0", vals![id]).await?.is_none() {
            return Ok(None);
        }
        let Some(w) = self.request(id).await? else { return Ok(None) };
        let line = |name: &str, v: String| (!v.is_empty()).then(|| (name.to_string(), Cell::Plain(v)));
        let season = w.season.map(|n| format!("S{n:02}")).unwrap_or_default();
        let kind = if w.kind == Kind::Movie { "Movie" } else { "Television" };
        let starts = w.starts.clone().unwrap_or_default();
        let tags = |names: [&str; 2]| Cell::Tags(names.iter().filter(|n| !n.is_empty()).map(|n| Tag { name: n.to_string(), color: String::new() }).collect());
        let lines = [
            line("Air Dates", if starts.is_empty() { String::new() } else { long(&starts) }),
            Some(("Category".to_string(), tags([&season, kind]))),
            line("Studio/Platform", w.network.clone().unwrap_or_default()),
            line("Asked for", format!("Asked for{} through {}", if w.people.is_empty() { String::new() } else { format!(" by {}", w.people.join(", ")) }, w.through.join(", "))),
            line("Logline", w.overview.clone().unwrap_or_default()),
        ];
        Ok(Some(Card {
            movie: w.kind == Kind::Movie,
            title: w.title.clone(),
            season,
            tmdb_id: w.tmdb_id,
            tracker: String::new(),
            person: w.people.join(", "),
            // It has no page of its own before it's added.
            link: self.cfg.link("/requests"),
            starts,
            ends: String::new(),
            network: w.network.unwrap_or_default(),
            overview: w.overview.unwrap_or_default(),
            lines: lines.into_iter().flatten().collect(),
            title_at: 0,
            updates: vec![],
            cover: None,
            poster: w.poster,
            icon: None,
        }))
    }

    async fn deliver(&self, o: &Outgoing, body: Body) -> Result<(), Trouble> {
        let sealed = self.db().row("SELECT url FROM outgoing WHERE id = ?", vals![&o.id]).await.map_err(|f| Trouble::Down(f.message))?;
        let address =
            sealed.and_then(|r| self.vault.open("outgoing", &text(&r, "url"))).ok_or_else(|| Trouble::Gone("Its address can't be read any more. Enter it again.".into()))?;
        // Checked again, because what is allowed is up to the server's settings.
        self.check_address(&address).map_err(|f| Trouble::Gone(f.message))?;
        let http = if self.cfg.private_webhooks { &self.storage_http } else { &self.outside_http };
        let request = http.post(&address).timeout(Duration::from_secs(20));
        let request = match body {
            Body::Form(f) => request.multipart(f),
            Body::Json(v) => request.json(&v),
        };
        let r = request.send().await.map_err(|e| {
            tracing::warn!(detail = crate::error::cause(e), "an outgoing webhook could not be reached");
            Trouble::Down("It couldn't be reached. The app keeps trying for a day.".into())
        })?;
        let status = r.status().as_u16();
        match status {
            200..=299 => Ok(()),
            429 => Err(Trouble::Busy(crate::error::wait(r.headers()) as i64 + 1)),
            401 | 403 | 404 | 410 => Err(Trouble::Gone(format!("{} says this address doesn't work any more ({status}).", o.host))),
            500..=599 | 408 => Err(Trouble::Down(format!("{} had a problem ({status}). The app keeps trying for a day.", o.host))),
            _ => Err(Trouble::Refused(format!("{} didn't accept the last message ({status}).", o.host))),
        }
    }

    /// The message with its pictures. Those only this app has are sent along, because Discord may not be able to reach it.
    async fn discord(&self, look: Look, template: &str, card: &Card, quiet: bool) -> Form {
        // Links are left as they are, so that they work.
        let content = cut(&filled(template, |n| card.value(n).map(|v| if n == "link" { v } else { plain(&v) })), 900);
        let mut body = json!({"allowed_mentions": mentions(template), "flags": if quiet { QUIET } else { 0 }});
        if look == Look::Link
            && let Ok(version) = self.card_version(card).await.map_err(|f| f.log())
        {
            body["content"] = format!("{content}\n{}", card.below(self, Some(&version))).trim().into();
            return form(body, vec![]);
        }
        let logo = self.logo_of(card).await;
        if look != Look::Discord
            && let Some((png, _)) = self.painted(card, &logo).await
        {
            // The name isn't shown anywhere but in downloads.
            body["content"] = format!("{content}\n{}", card.below(self, None)).trim().into();
            return form(body, vec![("card.png".into(), card.spoken(), png)]);
        }
        let mut embed = card.embed(self);
        let art = self.art_of(card, &logo).await;
        let mut files = vec![];
        let mut place = |p: Picture, name: &str| match p {
            Picture::None => None,
            Picture::Link(l) => Some(l),
            Picture::File(bytes) => {
                let name = format!("{name}.{}", mime_of(&bytes)?.trim_start_matches("image/").replace("jpeg", "jpg"));
                files.push((name.clone(), String::new(), bytes));
                Some(format!("attachment://{name}"))
            }
        };
        if let Some(u) = place(art, "artwork") {
            embed["image"] = json!({"url": u});
        }
        if !card.network.is_empty() {
            embed["author"] = json!({"name": cut(&card.network, 200)});
            if let Some(u) = place(logo, "logo") {
                embed["author"]["icon_url"] = u.into();
            }
        }
        body["content"] = content.into();
        body["embeds"] = json!([embed]);
        form(body, files)
    }

    /// The card as it looks on the tracker, unless it can't be drawn, and whether its artwork could be had.
    pub async fn painted(&self, card: &Card, logo: &Picture) -> Option<(Vec<u8>, bool)> {
        let icon = self.bytes_of(logo).await;
        let cover = match &card.cover {
            Some(c) => self.bytes_of(&self.picture(c).await).await,
            None => None,
        };
        let poster = match &card.poster {
            Some(p) if cover.is_none() => self.tmdb_image(p).await.map_err(|f| f.log()).ok(),
            _ => None,
        };
        let whole = cover.is_some() || poster.is_some() || (card.cover.is_none() && card.poster.is_none());
        let art = match (cover, poster, &icon) {
            (Some(b), ..) => paint::Art::Picture(b),
            (_, Some(p), _) => paint::Art::Poster(p),
            (_, _, Some(l)) => paint::Art::Logo(l.clone()),
            _ => paint::Art::None,
        };
        let png = paint::card(&paint::Card { title: &card.title, title_at: card.title_at, icon: icon.as_deref(), art, lines: &card.lines, later: card.later() })?;
        Some((png, whole))
    }

    async fn bytes_of(&self, p: &Picture) -> Option<Vec<u8>> {
        match p {
            Picture::None => None,
            Picture::File(b) => Some(b.clone()),
            Picture::Link(l) => self.fetch_picture(l).await.map_err(|f| f.log()).ok(),
        }
    }

    /// A picture as something to send. One that can't be had is left out, because the message matters more.
    async fn picture(&self, link: &str) -> Picture {
        if link.starts_with("https://image.tmdb.org/") {
            return Picture::Link(link.replace("/t/p/original/", "/t/p/w780/"));
        }
        let bytes = match id_in(link) {
            Some(id) => self.picture_bytes(id).await.map(|p| p.1),
            // Links to pictures in Notion stop working after an hour, so what's there now is sent along.
            None => self.fetch_picture(link).await.map(logos::lighter),
        };
        match bytes {
            Ok(b) if b.len() <= LARGEST => Picture::File(b),
            Ok(_) => Picture::None,
            Err(f) => {
                f.log();
                Picture::None
            }
        }
    }

    pub async fn logo_of(&self, card: &Card) -> Picture {
        match &card.icon {
            Some(Icon::Image(u)) => self.picture(u).await,
            Some(Icon::Emoji(_)) => Picture::None,
            None => match self.logo(&card.slot()).await {
                Ok(Logo::Png { bytes, .. }) => Picture::File(bytes),
                Ok(Logo::Emoji { url, .. }) => self.picture(&url).await,
                _ => Picture::None,
            },
        }
    }

    /// The artwork, or a drawing of what the card shows without any.
    async fn art_of(&self, card: &Card, logo: &Picture) -> Picture {
        if let Some(c) = &card.cover {
            return self.picture(c).await;
        }
        let back = color(&brand::current().look.background).to_be_bytes();
        let back = [back[1], back[2], back[3]];
        let poster = match &card.poster {
            Some(p) => self.tmdb_image(p).await.map_err(|f| f.log()).ok(),
            None => None,
        };
        let drawn = match (&poster, logo) {
            (Some(p), _) => logos::stand_in(p, true, back, (780, 439)),
            (None, Picture::File(l)) => logos::stand_in(l, false, back, (780, 439)),
            _ => return Picture::None,
        };
        drawn.map_or_else(
            |f| {
                f.log();
                Picture::None
            },
            Picture::File,
        )
    }

    /// Sends a message now, with the newest title on it, and says what is wrong if it doesn't arrive.
    pub async fn try_outgoing(self: &Arc<Self>, id: &str) -> Res<()> {
        let o = self.one_outgoing(id).await?;
        let mut newest: Option<(String, String)> = None;
        for t in self.trackers().await? {
            for e in self.entries(&t.source).await?.iter() {
                if o.titles.has(is_movie(&e.row.category)) && newest.as_ref().is_none_or(|(at, _)| e.row.created > *at) {
                    newest = Some((e.row.created.clone(), e.row.page_id.clone()));
                }
            }
        }
        let Some((_, page)) = newest else { return Err(Fail::bad("There's no title on the tracker yet that this webhook would tell about.")) };
        let card = self.card(Event::Added, &page).await?.ok_or_else(|| Fail::new(404, "That title was just removed. Please try again."))?;
        let body = self.body(&o, "test", "This is a test from {app}.", &card, false).await?;
        self.deliver_now(&o, body).await
    }

    async fn deliver_now(&self, o: &Outgoing, body: Body) -> Res<()> {
        match self.deliver(o, body).await {
            Ok(()) => {
                self.db().run("UPDATE outgoing SET used = ?, problem = '' WHERE id = ?", vals![now(), &o.id]).await?;
                Ok(())
            }
            Err(Trouble::Busy(wait)) => Err(Fail::busy(wait.max(1) as u64, "It gets too many messages at the moment. Please try again shortly.")),
            Err(t) => Err(Fail::service(format!("The message didn't arrive. {}", t.text()))),
        }
    }
}

/// Runs for as long as the app does.
pub async fn keep_up(app: Arc<App>) {
    loop {
        let wait = app.send_due().await.unwrap_or_else(|f| {
            f.log();
            60
        });
        tokio::select! { _ = app.told.notified() => {}, _ = sleep(Duration::from_secs(wait)) => {} }
    }
}

// ---- Page ----

/// The part of the webhooks page about sending.
pub async fn section(app: &App, user: &User) -> Res<Markup> {
    let all = app.outgoing().await?;
    let form = |o: Option<&Outgoing>| {
        html! {
            form method="post" {
                (csrf(user))
                @if let Some(o) = o { input type="hidden" name="id" value=(o.id); }
                label .field { span { "Name" } input name="name" required maxlength="80" value=[o.map(|o| &o.name)]; }
                label .field { span { "Address" }
                    input type="url" name="address" autocomplete="off" required[o.is_none()] maxlength="2000" placeholder=(if o.is_some() { "Leave empty to keep the present one" } else { "https://discord.com/api/webhooks/…" });
                    @if o.is_none() { em .hint { "In Discord: the channel's settings → Integrations → Webhooks → Copy Webhook URL. Any other address gets JSON." } }
                }
                fieldset .which { legend { "Titles" }
                    @for (k, name, label) in ONLY { label .tick { input type="radio" name="titles" value=(name) checked[o.map(|o| o.titles).unwrap_or_default() == k]; span { (label) } } }
                    em .hint { "To send shows and movies to different channels, make a webhook for each." }
                }
                fieldset .events { legend { "Send a message when" }
                    @for k in &EVENTS {
                        div {
                            label .tick { input type="checkbox" name="event" value=(k.name) checked[o.is_some_and(|o| o.events.contains(&k.event))]; span { (k.label) } }
                            input name={ "message:" (k.name) } maxlength="500" placeholder=(k.message) value=[o.and_then(|o| o.messages.get(&k.event))] aria-label={ "Text: " (k.label) };
                        }
                    }
                    @let w = o.map(|o| o.weekly.clone()).unwrap_or_default();
                    div .weekly {
                        span { "The weekly message goes out on" }
                        select name="day" aria-label="Day" { @for (d, name) in DAYS { option value=(name.to_lowercase()) selected[d == w.day] { (name) } } }
                        span { "at" }
                        input type="time" name="time" value=(w.time) aria-label="Time";
                        span { "ET" }
                    }
                    em .hint { "The text goes above the card. It can contain {title}, {season}, {tracker}, {person}, {app} and {link}." }
                }
                fieldset { legend { "Show titles in Discord as" }
                    @let look = o.map(|o| o.look).unwrap_or_default();
                    label .tick { input type="radio" name="look" value="card" checked[look == Look::Card]; span { "A picture of the tracker's card" } }
                    label .tick { input type="radio" name="look" value="discord" checked[look == Look::Discord]; span { "Discord's own layout, as text" } }
                    label .tick { input type="radio" name="look" value="link" checked[look == Look::Link]; span { "Links that Discord previews with the card" } }
                    em .hint { "With links, a week is one message with a preview of each title. Pictures are sent instead when more than " (PREVIEWS) " titles start, because Discord doesn't preview more, and while Browse is closed to visitors, because Discord can't open the tracker then." }
                }
                button .main name="do" value=(if o.is_some() { "out-change" } else { "out-add" }) { (if o.is_some() { "Save" } else { "Create webhook" }) }
            }
        }
    };
    let button = |o: &Outgoing, action: &str, label: &str| crate::admin::row_button(user, "/admin/webhooks", action, &o.id, label);
    Ok(html! {
        section #outgoing {
            h2 { "Outgoing" }
            p .soft { "Tells a Discord channel or another app what happens here. Each message has the title's card and a link to its page. Messages go out after half a minute, so something undone right away isn't announced." }
            @if !all.is_empty() {
                ul .list.panel {
                    @for o in &all {
                        li .outgoing {
                            div .row {
                                span .what {
                                    strong { (o.name) }
                                    small { (if o.discord { "Discord" } else { "JSON" }) " · " (o.host) " · made by " (o.made_by) " on " (moment(o.created)) }
                                    small { @if o.used == 0 { "never used" } @else { "last sent " (moment(o.used)) } }
                                    @if o.due > 0 && !o.paused { small { "next weekly message " (moment(o.due)) } }
                                    @if let Some(p) = &o.problem { em { (p) } }
                                }
                                @if o.paused { span .tag { "Paused" } (button(o, "out-resume", "Resume")) } @else { @if o.due > 0 { (button(o, "out-week", "Send this week's now")) } (button(o, "out-test", "Send a test")) (button(o, "out-pause", "Pause")) }
                                (button(o, "out-remove", "Remove"))
                            }
                            details { summary { @if o.titles != Only::All { (ONLY.iter().find(|k| k.0 == o.titles).map_or("", |k| k.2)) " · " } (o.events.iter().map(|e| e.about().label).collect::<Vec<_>>().join(" · ")) } (form(Some(o))) }
                        }
                    }
                }
            }
            details .panel open[all.is_empty()] { summary { "New outgoing webhook" } (form(None)) }
        }
    })
}

/// Does what a button in that part asks. Returns what to say about it.
pub async fn change(app: &Arc<App>, user: &User, f: &Fields) -> Res<&'static str> {
    let id = f.get("id");
    let sent = || {
        let events = EVENTS.iter().filter(|k| f.0.iter().any(|(n, v)| n == "event" && v == k.name)).map(|k| k.event).collect();
        let messages = EVENTS.iter().map(|k| (k.event, f.get(&format!("message:{}", k.name)).to_string())).collect();
        let weekly = DAYS.iter().find(|(_, n)| n.eq_ignore_ascii_case(f.get("day"))).map(|(day, _)| Weekly { day: *day, time: f.get("time").into() });
        let look = Some(Look::named(f.get("look")));
        let titles = Some(Only::named(f.get("titles")));
        Settings { name: Some(f.get("name").into()), address: Some(f.get("address").into()), events: Some(events), messages: Some(messages), titles, look, weekly, paused: None }
    };
    let pause = |paused| Settings { paused: Some(paused), ..Default::default() };
    match f.get("do") {
        "out-add" => app.set_outgoing(user, None, sent()).await.map(|_| "Created. Send a test to see whether it works."),
        "out-change" => app.set_outgoing(user, Some(id), sent()).await.map(|_| "Saved."),
        "out-pause" => app.set_outgoing(user, Some(id), pause(true)).await.map(|_| "Paused."),
        "out-resume" => app.set_outgoing(user, Some(id), pause(false)).await.map(|_| "Resumed."),
        "out-remove" => app.remove_outgoing(user, id).await.map(|_| "Removed."),
        "out-week" => app.send_week(id).await.map(|_| "This week's titles were sent."),
        "out-test" => app.try_outgoing(id).await.map(|_| "The test was sent."),
        _ => Err(Fail::bad("The form was not understood.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_messages_keep_their_hour() {
        let at = |t: &str| t.parse::<jiff::Timestamp>().unwrap().as_second();
        let w = |day, time: &str| Weekly { day, time: time.into() };
        let monday = w(Day::Monday, "09:00");
        // 2027-01-04 is a Monday, and New York is five hours behind until the clocks change on March 14.
        assert_eq!(monday.next(at("2027-01-01T12:00:00Z")), Some(at("2027-01-04T14:00:00Z")));
        assert_eq!(monday.next(at("2027-01-04T13:59:59Z")), Some(at("2027-01-04T14:00:00Z")));
        assert_eq!(monday.next(at("2027-01-04T14:00:00Z")), Some(at("2027-01-11T14:00:00Z")));
        assert_eq!(monday.next(at("2027-03-08T14:00:00Z")), Some(at("2027-03-15T13:00:00Z")));
        // Late on Sunday it is already Monday in Europe.
        assert_eq!(w(Day::Sunday, "23:30").next(at("2027-01-04T01:00:00Z")), Some(at("2027-01-04T04:30:00Z")));
        assert_eq!(w(Day::Friday, "nine").next(0), None);
    }

    #[test]
    fn discord_is_known_by_its_address() {
        let is = |u: &str| is_discord(&Url::parse(u).unwrap());
        assert!(is("https://discord.com/api/webhooks/123456789/abc-DEF") && is("https://canary.discord.com/api/v10/webhooks/123456789/abc?thread_id=5"));
        for no in [
            "https://discord.com/channels/1/2",
            "https://example.com/hooks/x",
            "https://discord.com/api/webhooks/123456789",
            "https://example.com/webhooks/123456/x",
            "https://example.com/",
        ] {
            assert!(!is(no), "{no}");
        }
    }

    #[test]
    fn values_are_only_values() {
        let v = |n: &str| (n == "title").then(|| "{link} {title}".to_string());
        assert_eq!(filled("New: {title}!", v), "New: {link} {title}!");
        assert_eq!(filled("{nothing} {title", v), "{nothing} {title");
        assert_eq!(filled("{ {title}", v), "{ {link} {title}");
    }

    #[test]
    fn strangers_cant_format_or_alert() {
        assert_eq!(plain("**A** [x](http://y)"), "\\*\\*A\\*\\* \\[x\\]\\(http\\://y\\)");
        assert_eq!(plain("@everyone <@1>"), "@\u{200b}everyone \\<@\u{200b}1\\>");
        assert_eq!(plain("It's 9.5, OK?"), "It's 9.5, OK?");
    }

    #[test]
    fn only_the_author_alerts_people() {
        assert_eq!(mentions("New: {title}"), json!({"parse": [], "roles": [], "users": []}));
        assert_eq!(mentions("<@&123> and <@45> @here"), json!({"parse": ["everyone"], "roles": ["123"], "users": ["45"]}));
        assert_eq!(mentions("<@&x> <@>"), json!({"parse": [], "roles": [], "users": []}));
    }

    #[test]
    fn long_text_is_cut() {
        assert_eq!((cut("abc", 3), cut("abcd", 3)), ("abc".into(), "ab…".to_string()));
        assert_eq!((color("#0a0B0c"), color("x")), (0x0a0b0c, 0));
    }
}
