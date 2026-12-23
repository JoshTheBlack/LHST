//! Keeping Notion in step while people get used to the app holding the titles.
//!
//! Changes made here are sent to Notion within seconds, and changes made in Notion are picked up
//! every few minutes. When both sides changed the same field, the one made here stays. It lasts
//! until an administrator turns Notion off, which can't be undone.
//!
//! For every title the app remembers what each side looked like when they last agreed. Whatever
//! differs from that is a change, so nothing is missed if either side was unreachable for a while.

use crate::{
    App,
    activity::{Change, differences},
    auth::{User, now},
    board::{Block, pictures_in, player, sorted_out},
    db::{int, text},
    edit::{flat, same_video},
    error::{Fail, Res, Why},
    import::{cover_key, read_values},
    logos::Logo,
    model::{Field, Run},
    notion::{MISSING, plain},
    pictures::id_in,
    run::whole,
    store::{Column, Kept, Title, at},
    tmdb::{list, s},
    tracker::{CHUNK, Content, Tracker, cleared, property, video_block},
    vals,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use utoipa::ToSchema;

/// How often Notion is asked what changed there.
const LOOK_EVERY: Duration = Duration::from_secs(300);
/// Titles Notion refused are left alone this long, in seconds, so one bad value doesn't cause constant requests.
const REST: i64 = 600;
/// Who the activity log names for changes that arrive from Notion.
const NOTION: &str = "Notion";

/// The parts of a title that both places have.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Side {
    pub data: BTreeMap<String, Kept>,
    pub cover: String,
    pub videos: Vec<String>,
}

/// A title and its page in Notion.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Link {
    pub title: String,
    /// Empty when Notion refused to make a page.
    pub page: String,
    /// The Notion tracker the page is in.
    pub source: String,
    /// What the title had here when both sides last agreed.
    pub ours: Side,
    /// The same moment as Notion shows it, which can be written a little differently.
    pub theirs: Side,
    /// Whether the page is in Notion's trash.
    pub gone: bool,
    /// When Notion says the page last changed, as of the last time its text was read.
    pub edited: String,
    pub looked: i64,
    pub problem: String,
    pub tried: i64,
}

#[derive(Default)]
pub struct State {
    /// Fields each Notion tracker has.
    fields: HashMap<String, Vec<(String, String)>>,
    /// When Notion was last read in full.
    last: i64,
    problem: Option<String>,
}

/// Whether Notion is being kept in step, and what is still waiting.
#[derive(Serialize, ToSchema)]
pub struct Report {
    /// `on`, `off` once Notion has been turned off for good, or `never` when titles aren't kept in the app or were moved before the app could do this.
    pub state: &'static str,
    /// When Notion was last read in full.
    pub last: Option<String>,
    /// Why nothing is getting through, if that's so.
    pub problem: Option<String>,
    /// Titles with changes that Notion doesn't have yet.
    pub waiting: Vec<Behind>,
    /// Titles in years that were started in the app, which Notion doesn't have.
    pub only_here: usize,
}

#[derive(Serialize, ToSchema)]
pub struct Behind {
    pub page_id: String,
    pub title: String,
    /// What Notion said, if it refused.
    pub why: Option<String>,
}

fn written(k: Option<&Kept>) -> String {
    match k {
        None => String::new(),
        Some(Kept::Plain(c)) => flat(Some(c)),
        Some(Kept::Rich(r)) => r.iter().map(|r| r.text.as_str()).collect::<String>().trim().into(),
    }
}

fn same(a: Option<&Kept>, b: Option<&Kept>) -> bool {
    let style = |k: Option<&Kept>| match k {
        Some(Kept::Rich(r)) => Some(r.clone()),
        _ => None,
    };
    written(a) == written(b) && style(a) == style(b)
}

fn same_videos(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| same_video(x, y)))
}

/// What to do about one field, given both sides now and when they last agreed.
#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// Notion changed and this app didn't.
    Take,
    /// Both ended up with the same.
    Agree,
    /// Both changed, so what is here stays and gets sent.
    Keep,
}

fn step(here: Option<&Kept>, ours: Option<&Kept>, there: Option<&Kept>, theirs: Option<&Kept>) -> Step {
    if same(there, theirs) {
        Step::Nothing
    } else if same(here, there) {
        Step::Agree
    } else if same(here, ours) {
        Step::Take
    } else {
        Step::Keep
    }
}

fn put(data: &mut BTreeMap<String, Kept>, name: &str, v: Option<&Kept>) {
    match v {
        Some(v) => data.insert(name.into(), v.clone()),
        None => data.remove(name),
    };
}

/// Fields that exist on both sides as the same kind.
fn shared(columns: &[Column], there: &[(String, String)]) -> Vec<Field> {
    let both = |c: &&Column| there.iter().any(|(n, k)| *n == c.name && *k == c.kind);
    columns.iter().filter(both).map(|c| Field { name: c.name.clone(), label: c.label.clone(), kind: c.kind.clone(), options: vec![] }).collect()
}

/// Notion has no field for the time of day. It is part of the date there, and only on titles where somebody wrote one.
fn timed(l: &Link) -> bool {
    l.theirs.data.contains_key("Air Time")
}

fn changed_fields<'a>(t: &Title, l: &Link, fields: &'a [Field]) -> Vec<&'a Field> {
    let differs = |n: &str| !same(t.data.get(n), l.ours.data.get(n));
    fields.iter().filter(|f| differs(&f.name) || (f.name == "Air Dates" && timed(l) && differs("Air Time"))).collect()
}

/// Whether Notion still has to hear about something.
fn behind(t: &Title, l: Option<&Link>, fields: &[Field]) -> bool {
    match l {
        None => t.removed == 0,
        Some(l) if l.page.is_empty() => t.removed == 0,
        Some(l) if t.removed > 0 => !l.gone,
        Some(l) => l.gone || l.source != t.source || l.ours.cover != t.cover || !same_videos(&l.ours.videos, &t.videos) || !changed_fields(t, l, fields).is_empty(),
    }
}

/// Text with its bold, italics and links, in Notion's format.
fn styled(runs: &[Run]) -> Value {
    let piece = |r: &Run, text: String| {
        let link = r.link.as_ref().filter(|l| crate::tracker::web_link(l, false).is_ok()).map(|l| json!({"url": l}));
        json!({"type": "text", "text": {"content": text, "link": link}, "annotations": {"bold": r.bold, "italic": r.italic}})
    };
    runs.iter()
        .flat_map(|r| {
            let chars: Vec<char> = r.text.chars().collect();
            chars.chunks(CHUNK).map(|c| piece(r, c.iter().collect())).collect::<Vec<_>>()
        })
        .collect()
}

/// A title's value for a field, in Notion's format.
fn sent(t: &Title, f: &Field, with_time: bool) -> Res<Value> {
    match t.data.get(&f.name) {
        None => cleared(f),
        Some(Kept::Rich(r)) if f.kind == "rich_text" => Ok(json!({"rich_text": styled(r)})),
        Some(Kept::Rich(_)) => property(f, &Content::One(t.one(&f.name)), true)?.map_or_else(|| cleared(f), Ok),
        Some(Kept::Plain(c)) => {
            let mut v = property(f, c, true)?.map_or_else(|| cleared(f), Ok)?;
            let time = t.one("Air Time");
            if f.name == "Air Dates" && with_time && !time.is_empty() {
                // Notion wants a time on both ends or on neither.
                for end in ["start", "end"] {
                    if let Some(moment) = v["date"][end].as_str().and_then(|d| at(d, &time)) {
                        v["date"][end] = json!(moment);
                    }
                }
            }
            Ok(v)
        }
    }
}

/// Whether a failure is about one title. Anything else means Notion can't be reached, so the rest would fail too.
fn only_this(f: &Fail) -> bool {
    (f.why == Why::Ours && f.status.is_client_error()) || f.message == MISSING
}

fn parsed<T: DeserializeOwned + Default>(v: &str) -> T {
    serde_json::from_str(v).unwrap_or_default()
}

fn written_down<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

impl App {
    fn state<T>(&self, use_it: impl FnOnce(&mut State) -> T) -> T {
        use_it(&mut self.sync.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Whether Notion is being kept in step at the moment.
    pub async fn in_step(&self) -> Res<bool> {
        Ok(self.own() && self.setting("notion_sync").await?.as_deref() == Some("on"))
    }

    /// Whether an administrator has turned Notion off for good.
    pub async fn notion_is_off(&self) -> Res<bool> {
        Ok(self.setting("notion_sync").await?.as_deref() == Some("off"))
    }

    async fn links(&self) -> Res<HashMap<String, Link>> {
        let rows = self.db().rows("SELECT title, page, source, ours, theirs, gone, edited, looked, problem, tried FROM notion_pages", &[]).await?;
        let link = |r| Link {
            title: text(r, "title"),
            page: text(r, "page"),
            source: text(r, "source"),
            ours: parsed(&text(r, "ours")),
            theirs: parsed(&text(r, "theirs")),
            gone: int(r, "gone") == 1,
            edited: text(r, "edited"),
            looked: int(r, "looked"),
            problem: text(r, "problem"),
            tried: int(r, "tried"),
        };
        Ok(rows.iter().map(link).map(|l| (l.title.clone(), l)).collect())
    }

    async fn save_link(&self, l: &Link) -> Res<()> {
        let v = vals![&l.page, &l.source, written_down(&l.ours), written_down(&l.theirs), i64::from(l.gone), &l.edited, l.looked, &l.problem, l.tried, &l.title];
        let changed = self
            .db()
            .run("UPDATE notion_pages SET page = ?, source = ?, ours = ?, theirs = ?, gone = ?, edited = ?, looked = ?, problem = ?, tried = ? WHERE title = ?", v)
            .await?;
        // MySQL counts only rows that actually changed, so zero can also mean "already exactly like this".
        if changed == 0 && self.db().row("SELECT title FROM notion_pages WHERE title = ?", vals![&l.title]).await?.is_none() {
            self.db().run("INSERT INTO notion_pages (page, source, ours, theirs, gone, edited, looked, problem, tried, title) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", v).await?;
        }
        Ok(())
    }

    /// Starts afresh from a new copy.
    pub async fn replace_links(&self, links: &[Link]) -> Res<()> {
        let row =
            |l: &Link| vals![&l.page, &l.source, written_down(&l.ours), written_down(&l.theirs), i64::from(l.gone), &l.edited, l.looked, &l.problem, l.tried, &l.title].to_vec();
        self.db()
            .replace(
                "DELETE FROM notion_pages",
                "INSERT INTO notion_pages (page, source, ours, theirs, gone, edited, looked, problem, tried, title) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &links.iter().map(row).collect::<Vec<_>>(),
            )
            .await
    }

    async fn notion_trackers(&self) -> Res<Vec<Tracker>> {
        Ok(self.trackers().await?.into_iter().filter(|t| !t.source.starts_with("own:")).collect())
    }

    /// Sends what changed here, after picking up what changed in Notion if asked. `eager` also tries titles Notion refused a moment ago.
    pub async fn catch_up(&self, look: bool, eager: bool) -> Res<()> {
        // One at a time, or a title could be sent twice.
        let _only = self.syncing.lock().await;
        if !self.in_step().await? {
            return Ok(());
        }
        let result = self.round(look, eager).await;
        self.state(|s| {
            s.problem = result.as_ref().err().map(|f| f.message.clone());
            if look && result.is_ok() {
                s.last = now();
            }
        });
        result
    }

    async fn round(&self, look: bool, eager: bool) -> Res<()> {
        let columns = self.columns().await?;
        let trackers = self.notion_trackers().await?;
        for t in &trackers {
            if look || !self.state(|s| s.fields.contains_key(&t.source)) {
                let d = self.notion_get(&format!("data_sources/{}", t.source)).await?;
                let found = d["properties"].as_object().into_iter().flatten().filter_map(|(n, p)| Some((n.clone(), s(&p["type"])?))).collect();
                self.state(|s| s.fields.insert(t.source.clone(), found));
            }
        }
        let fields = |source: &str| shared(&columns, &self.state(|s| s.fields.get(source).cloned().unwrap_or_default()));
        let mut links = self.links().await?;
        if look {
            for t in &trackers {
                self.look_through(t, &trackers, &fields(&t.source), &mut links).await?;
            }
        }

        let mut all = self.all_titles().await?;
        all.extend(self.trash().await?);
        for t in all.iter().filter(|t| trackers.iter().any(|x| x.source == t.source) || links.get(&t.id).is_some_and(|l| !l.page.is_empty())) {
            let fields = fields(&t.source);
            let old = links.get(&t.id);
            if !behind(t, old, &fields) {
                continue;
            }
            if old.is_some_and(|l| !l.problem.is_empty() && ((!eager && l.tried > now() - REST) || (l.page.is_empty() && !look))) {
                continue;
            }
            let mut l = old.cloned().unwrap_or_else(|| Link { title: t.id.clone(), source: t.source.clone(), ..Default::default() });
            let done = self.send(t, &fields, &mut l).await;
            l.tried = now();
            l.problem = done.as_ref().err().map(|f| f.message.clone()).unwrap_or_default();
            // Saved after a failure too, because part of it may have arrived.
            self.save_link(&l).await?;
            if let Err(f) = done {
                f.log();
                if !only_this(&f) {
                    return Err(f);
                }
            }
        }
        Ok(())
    }

    // ---- To Notion ----

    async fn send(&self, t: &Title, fields: &[Field], l: &mut Link) -> Res<()> {
        if l.page.is_empty() {
            return self.send_new(t, fields, l).await;
        }
        let page = format!("pages/{}", l.page);
        if t.removed > 0 {
            self.notion_patch(&page, &json!({"in_trash": true})).await?;
            l.gone = true;
            return Ok(());
        }
        if t.source.starts_with("own:") {
            return Err(Fail::bad("It moved to a year that only exists in this app."));
        }
        if l.gone {
            self.notion_patch(&page, &json!({"in_trash": false})).await?;
            l.gone = false;
        }
        if l.source != t.source {
            // Values the other tracker has no field for are dropped rather than given a new field there.
            self.notion_post(&format!("{page}/move"), &json!({"parent": {"type": "data_source_id", "data_source_id": t.source}, "missing_properties": "omit"})).await?;
            l.source = t.source.clone();
        }

        let changed = changed_fields(t, l, fields);
        let mut body = json!({});
        if !changed.is_empty() {
            let mut props = serde_json::Map::new();
            for f in &changed {
                props.insert(f.name.clone(), sent(t, f, timed(l))?);
            }
            body["properties"] = Value::Object(props);
        }
        if changed.iter().any(|f| matches!(f.name.as_str(), "Studio/Platform" | "Category"))
            && let Some(icon) = self.platform_icon(&t.one("Category"), &t.one("Studio/Platform")).await
        {
            body["icon"] = icon;
        }
        let new_cover = l.ours.cover != t.cover;
        if new_cover {
            body["cover"] = self.cover_for_notion(&t.cover).await?;
        }
        if body.as_object().is_some_and(|b| !b.is_empty()) {
            let r = self.notion_patch(&page, &body).await?;
            let after = read_values(&r);
            let mut names: Vec<&str> = changed.iter().map(|f| f.name.as_str()).collect();
            if names.contains(&"Air Dates") && timed(l) {
                names.push("Air Time");
            }
            // Only what was sent. Anything else that differs is somebody's change in Notion, still to be picked up.
            for n in names {
                put(&mut l.ours.data, n, t.data.get(n));
                put(&mut l.theirs.data, n, after.get(n));
            }
            if new_cover {
                (l.ours.cover, l.theirs.cover) = (t.cover.clone(), cover_key(&r));
            }
        }

        if !same_videos(&l.ours.videos, &t.videos) {
            let has = |all: &[String], v: &str| all.iter().any(|x| same_video(x, v));
            let there = self.notion_videos(&l.page).await?;
            let add: Vec<_> = t.videos.iter().filter(|v| !has(&l.ours.videos, v) && !there.iter().any(|(_, u)| same_video(u, v))).map(|v| video_block(v)).collect();
            if !add.is_empty() {
                self.notion_patch(&format!("blocks/{}/children", l.page), &json!({"children": add})).await?;
            }
            for (id, _) in there.iter().filter(|(_, u)| has(&l.ours.videos, u) && !has(&t.videos, u)) {
                self.notion_patch(&format!("blocks/{id}"), &json!({"in_trash": true})).await?;
            }
            l.theirs.videos.retain(|v| has(&t.videos, v));
            let new: Vec<String> = t.videos.iter().filter(|v| player(v).is_some() && !has(&l.theirs.videos, v)).cloned().collect();
            l.theirs.videos.extend(new);
            l.ours.videos = t.videos.clone();
        }
        Ok(())
    }

    async fn send_new(&self, t: &Title, fields: &[Field], l: &mut Link) -> Res<()> {
        let mut props = serde_json::Map::new();
        for f in fields.iter().filter(|f| t.data.contains_key(&f.name)) {
            props.insert(f.name.clone(), sent(t, f, false)?);
        }
        let category = t.one("Category");
        let icon = match t.icon.as_str() {
            "" => match self.platform_icon(&category, &t.one("Studio/Platform")).await {
                Some(i) => i,
                None => self.icon_from(Logo::None, &category).await?,
            },
            i if i.contains('/') => self.picture_for_notion(i).await?,
            i => json!({"type": "emoji", "emoji": i}),
        };
        let children: Value = t.videos.iter().map(|v| video_block(v)).collect();
        let mut body = json!({"parent": {"type": "data_source_id", "data_source_id": t.source}, "properties": props, "icon": icon, "children": children});
        if !t.cover.is_empty() {
            body["cover"] = self.cover_for_notion(&t.cover).await?;
        }
        let r = self.notion_post("pages", &body).await?;
        l.page = s(&r["id"]).ok_or_else(|| Fail::service("Notion sent an answer the app could not read."))?;
        l.source = t.source.clone();
        l.ours = Side { data: t.data.clone(), cover: t.cover.clone(), videos: t.videos.clone() };
        l.theirs = Side { data: read_values(&r), cover: cover_key(&r), videos: t.videos.iter().filter(|v| player(v).is_some()).cloned().collect() };
        Ok(())
    }

    async fn cover_for_notion(&self, cover: &str) -> Res<Value> {
        if cover.is_empty() { Ok(Value::Null) } else { self.picture_for_notion(cover).await }
    }

    /// Notion can't fetch pictures from this app, which may be closed to it, so those are uploaded.
    async fn picture_for_notion(&self, link: &str) -> Res<Value> {
        let Some(id) = id_in(link) else { return Ok(json!({"type": "external", "external": {"url": link}})) };
        let (mime, bytes) = self.picture_bytes(id).await?;
        let name = format!("picture.{}", mime.trim_start_matches("image/").replace("jpeg", "jpg"));
        Ok(json!({"type": "file_upload", "file_upload": {"id": self.upload(&name, &mime, bytes).await?}}))
    }

    // ---- From Notion ----

    async fn look_through(&self, t: &Tracker, trackers: &[Tracker], fields: &[Field], links: &mut HashMap<String, Link>) -> Res<()> {
        let mut seen = HashSet::new();
        let mut cursor = None::<String>;
        loop {
            let mut body = json!({"page_size": 100});
            if let Some(c) = &cursor {
                body["start_cursor"] = json!(c);
            }
            let r = self.notion_post(&format!("data_sources/{}/query", t.source), &body).await?;
            for row in list(&r["results"]) {
                let Some(page) = s(&row["id"]) else { continue };
                let known = links.values().find(|l| l.page == page).cloned();
                seen.insert(page);
                let taken = match known {
                    Some(l) => self.take_changes(t, row, fields, l).await.map(Some),
                    None => self.take_new(t, row, links).await,
                };
                match taken {
                    Ok(Some(l)) => {
                        if links.get(&l.title) != Some(&l) {
                            self.save_link(&l).await?;
                            links.insert(l.title.clone(), l);
                        }
                    }
                    Ok(None) => {}
                    Err(f) if only_this(&f) => f.log(),
                    Err(f) => return Err(f),
                }
            }
            cursor = s(&r["next_cursor"]);
            if cursor.is_none() {
                break;
            }
        }

        // A page missing from the list is asked for by itself, since being new or moved looks the same as being removed.
        let missing: Vec<Link> = links.values().filter(|l| l.source == t.source && !l.page.is_empty() && !l.gone && !seen.contains(&l.page)).cloned().collect();
        for mut l in missing {
            let before = l.clone();
            match self.notion_get(&format!("pages/{}", l.page)).await {
                Ok(p) if p["in_trash"] == true => {
                    if let Some(x) = self.find_title(&l.title).await?.filter(|x| x.removed == 0) {
                        self.throw_away(&x.id, true).await?;
                        self.db().run("DELETE FROM entries WHERE page_id = ?", vals![&x.id]).await?;
                        self.record(NOTION, &format!("Removed “{}” from {} ({})", x.one("Title"), t.name, x.id)).await;
                    }
                    l.gone = true;
                }
                Ok(p) if !trackers.iter().any(|x| p["parent"]["data_source_id"] == x.source.as_str()) => {
                    (l.problem, l.tried) = ("Its page was moved out of the tracker in Notion.".into(), 0)
                }
                Ok(_) => {}
                Err(f) if only_this(&f) => (l.problem, l.tried) = (f.message, 0),
                Err(f) => return Err(f),
            }
            if l != before {
                self.save_link(&l).await?;
                links.insert(l.title.clone(), l);
            }
        }
        Ok(())
    }

    /// Notion's list can lag behind, so anything drastic is checked with the page itself.
    async fn really_there(&self, page: &str) -> Res<bool> {
        Ok(self.notion_get(&format!("pages/{page}")).await?["in_trash"] != true)
    }

    async fn take_changes(&self, t: &Tracker, row: &Value, fields: &[Field], mut l: Link) -> Res<Link> {
        let there = read_values(row);
        let cover = cover_key(row);
        let edited = s(&row["last_edited_time"]).unwrap_or_default();
        if l.tried == 0 {
            // It was missing, and here it is again.
            l.problem.clear();
        }
        if l.gone {
            if !self.really_there(&l.page).await? {
                return Ok(l);
            }
            if let Some(x) = self.find_title(&l.title).await?.filter(|x| x.removed > 0) {
                self.throw_away(&x.id, false).await?;
                self.record(NOTION, &format!("Restored “{}” from the trash", x.one("Title"))).await;
            }
            l.gone = false;
        }

        // Everything that takes a while comes first, so a change someone makes here meanwhile isn't overwritten.
        let new_cover = match cover != l.theirs.cover {
            true => Some(self.keep_cover(row).await?),
            false => None,
        };
        // Notion gives this time to the minute, so a page read within that minute may have changed since.
        let settled = edited == l.edited && edited.parse::<jiff::Timestamp>().is_ok_and(|e| l.looked >= e.as_second() + 60);
        let body = match settled {
            true => None,
            false => {
                let at = now();
                Some((self.read_body(&l.page).await?, at))
            }
        };

        let Some(mut x) = self.find_title(&l.title).await?.filter(|x| x.removed == 0) else { return Ok(l) };
        let before = x.clone();
        let (mut taken, mut kept) = (vec![], vec![]);
        let mut touched = false;
        if l.source != t.source {
            if x.source == l.source {
                x.source = t.source.clone();
                taken.push("year".to_string());
            }
            l.source = t.source.clone();
        }
        let names: BTreeSet<&str> = fields.iter().map(|f| f.name.as_str()).chain(["Air Time"]).collect();
        for n in names {
            let now_there = there.get(n);
            match step(x.data.get(n), l.ours.data.get(n), now_there, l.theirs.data.get(n)) {
                Step::Nothing => continue,
                Step::Take => {
                    x.take(n, now_there);
                    if n == "Studio/Platform" {
                        x.icon.clear();
                    }
                    put(&mut l.ours.data, n, now_there);
                    taken.push(n.into());
                }
                Step::Agree => put(&mut l.ours.data, n, x.data.get(n)),
                Step::Keep => kept.push(n),
            }
            put(&mut l.theirs.data, n, now_there);
        }
        if taken.iter().any(|n| n == "Air Dates") && !there.contains_key("Air Time") && !x.by_hand.iter().any(|f| f == "Air Time") {
            // A time the app looked up belongs to the old date. The next look finds the new one.
            x.data.remove("Air Time");
            x.checked = 0;
        }
        if let Some(c) = new_cover {
            if x.cover == l.ours.cover {
                if x.cover != c {
                    x.cover = c.clone();
                    taken.push("artwork".into());
                }
                l.ours.cover = c;
            } else {
                kept.push("artwork");
            }
            l.theirs.cover = cover;
        }
        if let Some((b, at)) = body {
            if !same_videos(&b.videos, &l.theirs.videos) {
                if same_videos(&x.videos, &l.ours.videos) {
                    if !same_videos(&x.videos, &b.videos) {
                        // Links Notion has no player for aren't among its videos, and stay.
                        let mut videos = b.videos.clone();
                        videos.extend(x.videos.iter().filter(|v| player(v).is_none()).cloned());
                        x.videos = videos;
                        taken.push("videos".into());
                    }
                    l.ours.videos = x.videos.clone();
                }
                l.theirs.videos = b.videos.clone();
            }
            // Text on the page can only be written in Notion, so there is nothing here to lose.
            let notes = b.notes(&x.videos);
            if notes != x.notes {
                x.notes = notes;
                touched = true;
            }
            (l.edited, l.looked) = (edited, at);
        }
        if !taken.is_empty() || touched {
            self.learn_options(&x.values()).await?;
            self.save_title(&x).await?;
        }
        if !taken.is_empty() {
            self.record_changes(NOTION, &format!("Edited “{}” in {}: {}", x.one("Title"), t.name, taken.join(", ")), &differences(&before, &x)).await;
        }
        if !kept.is_empty() {
            let changes: Vec<Change> = kept
                .iter()
                .map(|n| match *n {
                    "artwork" => Change::between("Artwork", x.cover.clone(), l.theirs.cover.clone(), "Notion"),
                    n => Change::between(n, whole(x.data.get(n)), whole(there.get(n)), "Notion"),
                })
                .collect();
            self.record_changes(NOTION, &format!("“{}” changed in both places, so the app's version stays: {}", x.one("Title"), kept.join(", ")), &changes).await;
        }
        Ok(l)
    }

    /// A page the app doesn't know: made in Notion, or by this app just before it lost the connection.
    async fn take_new(&self, t: &Tracker, row: &Value, links: &HashMap<String, Link>) -> Res<Option<Link>> {
        let page = s(&row["id"]).unwrap_or_default();
        let free = |x: &Title| links.get(&x.id).is_none_or(|l| l.page.is_empty());
        let (name, season) = (plain(&row["properties"]["Title"]), plain(&row["properties"]["Season"]));
        let mine = match self.find_title(&page).await?.filter(free) {
            Some(x) => Some(x),
            None => {
                if !self.really_there(&page).await? {
                    return Ok(None);
                }
                let alike = |x: &Title| free(x) && x.one("Title").eq_ignore_ascii_case(name.trim()) && x.one("Season") == season;
                self.own_titles(&t.source).await?.into_iter().find(alike)
            }
        };
        let body = self.read_body(&page).await?;
        let (data, cover) = (read_values(row), cover_key(row));
        let mut l = Link { page: page.clone(), source: t.source.clone(), edited: s(&row["last_edited_time"]).unwrap_or_default(), looked: now(), ..Default::default() };
        l.theirs = Side { data: data.clone(), cover, videos: body.videos.clone() };
        l.ours = l.theirs.clone();
        if let Some(x) = mine {
            // Nothing says which side is newer, so whatever differs goes by this app.
            (l.title, l.ours.cover) = (x.id, x.cover);
            return Ok(Some(l));
        }
        if name.trim().is_empty() {
            // Somebody is still typing.
            return Ok(None);
        }
        let columns = self.columns().await?;
        let mut x = Title::new(&t.source);
        x.id = page;
        x.data = data.into_iter().filter(|(n, _)| columns.iter().any(|c| c.name == *n)).collect();
        x.cover = self.keep_cover(row).await?;
        x.notes = body.notes(&[]);
        x.videos = body.videos;
        if x.data.contains_key("Air Time") {
            x.by_hand.push("Air Time".into());
        }
        (l.title, l.ours.data, l.ours.cover) = (x.id.clone(), x.data.clone(), x.cover.clone());
        self.learn_options(&x.values()).await?;
        self.save_title(&x).await?;
        self.record(NOTION, &format!("Added “{}” to {}", x.one("Title"), t.name)).await;
        Ok(Some(l))
    }

    // ---- For administrators ----

    pub async fn sync_report(&self) -> Res<Report> {
        let state = match (self.own(), self.setting("notion_sync").await?.as_deref()) {
            (_, Some("off")) => "off",
            (true, Some("on")) => "on",
            _ => "never",
        };
        let mut out = Report { state, last: None, problem: None, waiting: vec![], only_here: 0 };
        if state != "on" {
            return Ok(out);
        }
        let (last, problem) = self.state(|s| (s.last, s.problem.clone()));
        out.last = jiff::Timestamp::from_second(last).ok().filter(|_| last > 0).map(|t| t.to_string());
        out.problem = problem;
        let (columns, links) = (self.columns().await?, self.links().await?);
        let mut all = self.all_titles().await?;
        all.extend(self.trash().await?);
        for t in all {
            let l = links.get(&t.id);
            if t.source.starts_with("own:") && l.is_none_or(|l| l.page.is_empty()) {
                out.only_here += usize::from(t.removed == 0);
                continue;
            }
            let fields = shared(&columns, &self.state(|s| s.fields.get(&t.source).cloned().unwrap_or_default()));
            let why = l.map(|l| l.problem.clone()).filter(|p| !p.is_empty());
            if behind(&t, l, &fields) || (t.removed == 0 && why.is_some()) {
                out.waiting.push(Behind { title: t.one("Title"), page_id: t.id, why });
            }
        }
        out.waiting.sort_by(|a, b| (a.why.is_none(), &a.title).cmp(&(b.why.is_none(), &b.title)));
        Ok(out)
    }

    /// Begins keeping Notion in step on an installation that moved out of it before the app could do that.
    pub async fn start_sync(&self, by: &User) -> Res<()> {
        if !self.own() || self.setting("notion_sync").await?.is_some() {
            return Err(Fail::bad("This only works once, after titles have moved into the app."));
        }
        if self.setting("notion_token").await?.is_none() || self.notion_trackers().await?.is_empty() {
            return Err(Fail::bad("There's no Notion key, or no year that came from Notion."));
        }
        self.save_setting("notion_sync", "on").await?;
        self.record(&by.name, "Started keeping Notion in step").await;
        self.look_now.notify_one();
        Ok(())
    }

    /// Turns Notion off for good, after sending it whatever is still waiting.
    pub async fn stop_notion(&self, by: &User, anyway: bool) -> Res<()> {
        if !self.own() {
            return Err(Fail::bad("Titles are still in Notion. Copy them and switch first."));
        }
        if self.notion_is_off().await? {
            return Err(Fail::bad("Notion is already turned off."));
        }
        if self.in_step().await? && !anyway {
            if let Err(mut f) = self.catch_up(true, true).await {
                f.message = format!("Notion couldn't be brought up to date first. {} You can also choose to turn it off anyway.", f.message);
                return Err(f);
            }
            let left = self.sync_report().await?.waiting;
            if !left.is_empty() {
                let names: Vec<_> = left.iter().take(5).map(|b| format!("“{}”", b.title)).collect();
                return Err(Fail::new(409, format!("{} titles aren't up to date in Notion, such as {}. You can also choose to turn it off anyway.", left.len(), names.join(", "))));
            }
        }
        let _only = self.syncing.lock().await;
        self.save_setting("notion_sync", "off").await?;
        self.db().run("DELETE FROM notion_pages", &[]).await?;
        // A key nothing uses any more is only something to lose.
        self.db().run("DELETE FROM settings WHERE name = 'notion_token'", &[]).await?;
        self.state(|s| *s = State::default());
        self.record(&by.name, "Turned Notion off for good").await;
        Ok(())
    }

    /// Makes sure Notion has heard that titles were removed, because afterwards nothing remembers their pages.
    pub async fn before_deleting(&self, ids: Option<&[String]>) -> Res<()> {
        if !self.in_step().await? {
            return Ok(());
        }
        let heard = self.catch_up(false, true).await;
        if let Err(f) = &heard {
            f.log();
        }
        let links = self.links().await?;
        let waiting = |t: &Title| ids.is_none_or(|i| i.contains(&t.id)) && links.get(&t.id).is_some_and(|l| !l.page.is_empty() && !l.gone);
        if self.trash().await?.iter().any(waiting) {
            const LATER: &str = "Notion hasn't been told about this removal yet. Please try again in a few minutes.";
            return Err(match heard {
                Err(Fail { why: Why::Busy(wait), .. }) => Fail::busy(wait, LATER),
                _ => Fail::service(LATER),
            });
        }
        Ok(())
    }

    pub async fn forget_deleted(&self) -> Res<()> {
        self.db().run("DELETE FROM notion_pages WHERE title NOT IN (SELECT id FROM titles)", &[]).await?;
        Ok(())
    }
}

/// What is written on a page below its fields.
pub struct Body {
    pub videos: Vec<String>,
    pub blocks: Vec<Block>,
    /// How many things on it can't be kept.
    pub lost: usize,
}

impl Body {
    /// The text as it is saved. Videos this app sent as plain links are left out, since they're already with the videos.
    pub fn notes(&self, videos: &[String]) -> String {
        let rest: Vec<&Block> = self.blocks.iter().filter(|b| !matches!(b, Block::Link(u) if videos.contains(u))).collect();
        if rest.is_empty() { String::new() } else { written_down(&rest) }
    }
}

impl App {
    pub async fn read_body(&self, page: &str) -> Res<Body> {
        let (videos, mut blocks, lost) = sorted_out(self.blocks(page, 0, &mut 20).await?);
        for u in pictures_in(&mut blocks) {
            if let Ok(p) = self.keep_from_notion(u).await {
                *u = p;
            }
        }
        Ok(Body { videos, blocks, lost })
    }
}

/// Runs for as long as the app does.
pub async fn keep_in_step(app: Arc<App>) {
    let mut looked: Option<Instant> = None;
    loop {
        let now = tokio::select! {
            _ = app.look_now.notified() => true,
            // People often change a few things in a row, which then go out together.
            _ = app.changed.notified() => { tokio::time::sleep(Duration::from_secs(4)).await; false }
            _ = tokio::time::sleep(Duration::from_secs(60)) => false,
        };
        let look = now || looked.is_none_or(|l| l.elapsed() >= LOOK_EVERY);
        match app.in_step().await {
            Ok(true) => {}
            _ => continue,
        }
        if look {
            looked = Some(Instant::now());
        }
        if let Err(f) = app.catch_up(look, now).await {
            f.log();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(v: &str) -> Kept {
        Kept::Plain(Content::One(v.into()))
    }
    fn dates(start: &str) -> Kept {
        Kept::Plain(Content::Range { start: start.into(), end: None })
    }
    fn field(name: &str, kind: &str) -> Field {
        Field { name: name.into(), label: name.into(), kind: kind.into(), options: vec![] }
    }
    fn linked(t: &Title) -> Link {
        let side = Side { data: t.data.clone(), cover: t.cover.clone(), videos: t.videos.clone() };
        Link { title: t.id.clone(), page: "p".into(), source: t.source.clone(), ours: side.clone(), theirs: side, ..Default::default() }
    }

    #[test]
    fn the_app_wins_when_both_changed() {
        let (a, b, c) = (one("a"), one("b"), one("c"));
        assert_eq!(step(Some(&a), Some(&a), Some(&a), Some(&a)), Step::Nothing);
        assert_eq!(step(Some(&b), Some(&a), Some(&a), Some(&a)), Step::Nothing, "only changed here, so it is sent and not taken");
        assert_eq!(step(Some(&a), Some(&a), Some(&b), Some(&a)), Step::Take);
        assert_eq!(step(Some(&a), Some(&a), None, Some(&a)), Step::Take, "emptied in Notion");
        assert_eq!(step(Some(&c), Some(&a), Some(&b), Some(&a)), Step::Keep);
        assert_eq!(step(Some(&b), Some(&a), Some(&b), Some(&a)), Step::Agree);
    }

    #[test]
    fn notion_writing_a_value_differently_is_no_change() {
        // Both sides are compared with themselves, so a difference in form can't bounce back and forth.
        let (here, there) = (one("https://a.test"), one("https://a.test/"));
        assert_eq!(step(Some(&here), Some(&here), Some(&there), Some(&there)), Step::Nothing);
        let bold = Kept::Rich(vec![Run { text: "a".into(), bold: true, italic: false, link: None }]);
        assert!(!same(Some(&bold), Some(&one("a"))) && same(Some(&bold), Some(&bold)));
    }

    #[test]
    fn only_real_differences_are_sent() {
        let mut t = Title::new("s");
        t.data.insert("Title".into(), one("X"));
        t.data.insert("Air Dates".into(), dates("2027-01-20"));
        t.videos = vec!["https://youtu.be/a8RHqN93qfo".into()];
        let fields = [field("Title", "title"), field("Air Dates", "date")];
        let mut l = linked(&t);
        l.ours.videos = vec!["https://www.youtube.com/watch?v=a8RHqN93qfo".into()];
        assert!(!behind(&t, Some(&l), &fields));
        t.data.insert("Rating".into(), one("9"));
        t.data.insert("Air Time".into(), one("21:00"));
        assert!(!behind(&t, Some(&l), &fields), "Notion has neither a rating nor, for this title, a time");
        l.theirs.data.insert("Air Time".into(), one("20:00"));
        assert_eq!(changed_fields(&t, &l, &fields)[0].name, "Air Dates");
        assert_eq!(sent(&t, &fields[1], true).unwrap()["date"]["start"], "2027-01-20T21:00:00-05:00");
        assert_eq!(sent(&t, &fields[1], false).unwrap()["date"]["start"], "2027-01-20");
        t.removed = 1;
        assert!(behind(&t, Some(&l), &fields));
        l.gone = true;
        assert!(!behind(&t, Some(&l), &fields) && !behind(&t, None, &fields), "never sent, so nothing to remove");
        t.removed = 0;
        assert!(behind(&t, Some(&l), &fields) && behind(&t, None, &fields));
    }

    #[test]
    fn formatting_survives_the_trip() {
        let runs = vec![
            Run { text: "a".into(), bold: true, italic: false, link: Some("javascript:x".into()) },
            Run { text: "b".repeat(CHUNK + 1), bold: false, italic: true, link: None },
        ];
        let v = styled(&runs);
        assert_eq!((v.as_array().unwrap().len(), &v[0]["annotations"]["bold"], &v[0]["text"]["link"]), (3, &json!(true), &Value::Null));
        assert_eq!(v[2]["annotations"]["italic"], true);
    }

    #[test]
    fn fields_must_exist_on_both_sides() {
        let columns = [Column::new("Title", "title"), Column::new("Coverage", "select"), Column::new("Cast", "fact")];
        let there = [("Title".to_string(), "title".to_string()), ("Coverage".into(), "multi_select".into()), ("Cast".into(), "rich_text".into())];
        assert_eq!(shared(&columns, &there).iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Title"]);
    }
}
