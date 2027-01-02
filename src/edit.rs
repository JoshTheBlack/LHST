//! Changing a title that is already on a tracker: its fields, artwork and videos.

use crate::{
    App,
    activity::{self, differences},
    auth::{Fields, Submitted, User},
    board::{self, Mode},
    error::{Fail, Res},
    logos::{self, Logo},
    model::{Cell, Entry, Field},
    outgoing::Event,
    pages::{art_picker, chosen_cover, csrf, input, thumbnail, values, video_list},
    run::whole,
    store::Kept,
    tmdb::{Item, Kind, list, s},
    tracker::{Content, MAX_VIDEOS, OTHER, Tracker, Values, Video, cleared, property, video_block, videos, web_link, youtube_key},
    vals,
    view::words,
};
use axum::{
    extract::{Path, State},
    response::{IntoResponse, Redirect, Response},
};
use maud::{Html as Markup, html};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use utoipa::ToSchema;

/// Artwork and videos TMDB has for a title that is already on a tracker.
#[derive(Default, Serialize, ToSchema)]
pub struct Suggestions {
    /// The TMDB title these belong to, or nothing when none was found.
    pub title: Option<String>,
    /// TMDB image paths.
    pub backdrops: Vec<String>,
    pub videos: Vec<Video>,
}

#[derive(Default)]
pub struct Change {
    /// New values for the fields to change. An empty one clears its field.
    pub values: Values,
    pub new_options: Vec<String>,
    /// An https image address, the address of a picture kept here, or an empty text to have no artwork.
    pub cover: Option<String>,
    pub add_videos: Vec<String>,
    /// IDs of the video blocks to take off the page.
    pub remove_videos: Vec<String>,
}

/// A value in a form that can be compared. Browsers change line endings and leave out empty choices.
pub fn flat(v: Option<&Content>) -> String {
    match v {
        None => String::new(),
        Some(Content::One(v)) if v == "false" => String::new(),
        Some(Content::One(v)) => v.trim().replace("\r\n", "\n"),
        Some(Content::Many(v)) => {
            let mut v = v.clone();
            v.sort();
            v.join("\n")
        }
        Some(Content::Range { start, end }) => format!("{start} {}", end.as_deref().unwrap_or_default()).trim().into(),
    }
}

/// A title's fields as the edit form and the API know them.
pub fn current(e: &Entry, fields: &[Field]) -> Values {
    let day = |v: &str| v.get(..10).unwrap_or(v).to_string();
    let value = |f: &Field| {
        Some(match e.cell(&f.name)? {
            Cell::Tags(t) if f.kind == "multi_select" => Content::Many(t.iter().map(|t| t.name.clone()).collect()),
            Cell::Dates { start, end } => Content::Range { start: day(start), end: end.as_deref().map(day) },
            _ if f.kind == "checkbox" => Content::One("true".into()),
            c => Content::One(words(c)),
        })
    };
    fields.iter().filter_map(|f| Some((f.name.clone(), value(f)?))).collect()
}

pub fn same_video(a: &str, b: &str) -> bool {
    a == b || youtube_key(a).is_some_and(|k| youtube_key(b) == Some(k))
}

impl App {
    /// The TMDB title a row is about: remembered from when it was added, else by IMDb link, else by name.
    pub async fn on_tmdb(&self, e: &Entry) -> Res<Option<(Kind, u64)>> {
        let mut by_hand = false;
        if self.own()
            && let Some(t) = self.find_title(&e.row.page_id).await?.filter(|t| !t.item.is_empty())
        {
            by_hand = crate::tracker::by_hand(&t.item);
            if let Some(i) = Item::read(&t.item) {
                return Ok(Some((i.kind, i.id)));
            }
        }
        let kept = self.db().row("SELECT item FROM entries WHERE page_id = ?", vals![&e.row.page_id]).await?.map(|r| crate::db::text(&r, "item")).unwrap_or_default();
        if let Some(i) = Item::read(&kept) {
            return Ok(Some((i.kind, i.id)));
        }
        let kind = if e.row.category.contains("Movie") { Kind::Movie } else { Kind::Tv };
        let imdb: String = e.row.imdb.split("/title/tt").nth(1).unwrap_or_default().chars().take_while(char::is_ascii_digit).collect();
        if !imdb.is_empty() {
            let found = self.tmdb(&format!("find/tt{imdb}"), &[("external_source", "imdb_id")]).await?;
            let hit = |k: Kind| list(&found[if k == Kind::Tv { "tv_results" } else { "movie_results" }]).first().and_then(|r| r["id"].as_u64()).map(|id| (k, id));
            if let Some(h) = hit(kind).or_else(|| hit(if kind == Kind::Tv { Kind::Movie } else { Kind::Tv })) {
                return Ok(Some(h));
            }
        }
        if by_hand || crate::tracker::by_hand(&kept) {
            // Someone looked and it wasn't there, so a namesake would be the wrong one. An IMDb link is sure.
            return Ok(None);
        }
        let hits = self.search(&e.row.title).await?;
        let exact = hits.iter().find(|h| h.kind == kind && h.title.eq_ignore_ascii_case(e.row.title.trim()));
        Ok(exact.or(hits.iter().find(|h| h.kind == kind)).map(|h| (h.kind, h.tmdb_id)))
    }

    pub async fn suggestions(&self, e: &Entry) -> Res<Suggestions> {
        let Some((kind, id)) = self.on_tmdb(e).await? else { return Ok(Suggestions::default()) };
        let season = Item::labelled(kind, id, &e.row.season).season;
        let of_season = async {
            match season {
                // TMDB may not have the season yet, and the show's own videos are still worth offering.
                Some(n) => self.season(id, n).await.unwrap_or_default(),
                None => Value::Null,
            }
        };
        let (d, backdrops, of_season) = tokio::join!(self.title(kind, id), self.backdrops(kind, id), of_season);
        let d = d?;
        Ok(Suggestions { title: s(&d["name"]).or_else(|| s(&d["title"])), backdrops: backdrops?, videos: videos(season, &of_season["videos"], &d["videos"]) })
    }

    /// The icon for a platform, or nothing when the title should keep the one it has.
    pub async fn platform_icon(&self, category: &str, platform: &str) -> Option<Value> {
        let logo = self.platform_logo(category, platform).await?;
        self.icon_from(logo, category).await.map_err(|f| f.log()).ok()
    }

    /// A platform's logo, drawn and kept if there wasn't one.
    async fn platform_logo(&self, category: &str, platform: &str) -> Option<Logo> {
        if platform.is_empty() || platform == OTHER {
            return None;
        }
        let kind = if category.contains("Movie") { Kind::Movie } else { Kind::Tv };
        let find = async {
            let slot = logos::slot(kind, platform);
            match self.logo(&slot).await? {
                Logo::None => self.draw_logo(&slot, self.maker_by_name(kind, platform).await?.as_deref(), true).await,
                logo => Ok(logo),
            }
        };
        // A missing logo is never worth losing someone's edits over.
        find.await.map_err(|f: Fail| f.log()).ok()
    }

    /// Writes only what differs from the title as it is now, which keeps formatting in fields nobody touched.
    pub async fn change_title(&self, user: &User, e: &Entry, t: &Tracker, fields: &[Field], c: Change) -> Res<()> {
        let now = match self.own() {
            true => self.own_title(&e.row.page_id).await?.values(),
            false => current(e, fields),
        };
        let mut new_values = Values::new();
        let (mut props, mut changed) = (serde_json::Map::new(), vec![]);
        let mut put = |name: &str, value: &Content| -> Res<()> {
            let f = fields.iter().find(|f| f.name == name).ok_or_else(|| Fail::bad(format!("The tracker has no field called “{name}”.")))?;
            if flat(now.get(name)) != flat(Some(value)) {
                props.insert(name.into(), property(f, value, c.new_options.iter().any(|n| n == name))?.map_or_else(|| cleared(f), Ok)?);
                changed.push(name.to_string());
                new_values.insert(name.into(), value.clone());
            }
            Ok(())
        };
        c.values.iter().try_for_each(|(n, v)| put(n, v))?;

        c.add_videos.iter().try_for_each(|v| web_link(v, true))?;
        let touches_videos = !c.add_videos.is_empty() || !c.remove_videos.is_empty();
        let (mut added, mut gone) = (vec![], vec![]);
        if touches_videos {
            let there = self.page_videos(&e.row.page_id).await?;
            // Checked against the page, so nothing but a video on this page can be taken off it.
            gone = there.iter().filter(|(id, _)| c.remove_videos.contains(id)).cloned().collect();
            let mut stay: Vec<&str> = there.iter().filter(|(id, _)| !c.remove_videos.contains(id)).map(|(_, u)| u.as_str()).collect();
            for v in &c.add_videos {
                if !stay.iter().any(|s| same_video(s, v)) {
                    stay.push(v);
                    added.push(v.clone());
                }
            }
            if !added.is_empty() && stay.len() > MAX_VIDEOS {
                return Err(Fail::bad(format!("A title can have at most {MAX_VIDEOS} videos. Untick one first.")));
            }
            // The Trailer field follows the page, but one that is still there was somebody's choice.
            let trailer = flat(now.get("Trailer"));
            let has_field = fields.iter().any(|f| f.name == "Trailer");
            if has_field && !stay.iter().any(|s| same_video(s, &trailer)) {
                // A video uploaded to Notion has no lasting address to link to.
                let first = stay.iter().find(|u| youtube_key(u).is_some() || c.add_videos.iter().any(|a| a == *u)).copied().unwrap_or_default();
                put("Trailer", &Content::One(first.into()))?;
            }
            if !added.is_empty() || !gone.is_empty() {
                changed.push("videos".into());
            }
        }
        let cover = c.cover.filter(|c| *c != e.cover.as_deref().unwrap_or_default());
        if let Some(cover) = &cover {
            if !cover.is_empty() {
                self.check_cover(cover).await?;
            }
            changed.push("artwork".into());
        }
        if changed.is_empty() {
            return Ok(());
        }
        if self.own() {
            let only = self.editing.lock().await;
            // Read again, now that nobody else can change it, so that only the fields named here are replaced.
            let mut k = self.own_title(&e.row.page_id).await?;
            let before = k.clone();
            for (name, v) in &new_values {
                k.set(name, v);
                k.settled_by_hand(name);
            }
            k.videos.retain(|v| !gone.iter().any(|(_, g)| g == v));
            added.retain(|a| !k.videos.iter().any(|v| same_video(v, a)));
            k.videos.extend(added);
            if let Some(c) = cover {
                k.cover = c;
            }
            self.learn_options(&new_values).await?;
            if new_values.contains_key("Air Dates") {
                self.rehome(user, &mut k, &new_values.keys().cloned().collect::<Vec<_>>()).await?;
            }
            let platform_changed = new_values.contains_key("Studio/Platform");
            if platform_changed {
                k.icon.clear();
            }
            self.save_title(&k).await?;
            self.record_changes(&user.name, &format!("Edited “{}” in {}: {}", e.row.title, t.name, changed.join(", ")), &differences(&before, &k)).await;
            if ["Air Dates", "Category"].iter().any(|f| new_values.contains_key(*f)) {
                self.spread(user, &k.id).await?;
            }
            drop(only);
            self.tell(Event::Edited, &k.id).await;
            if platform_changed {
                // Makes sure the new platform has a logo to show. That can take a while, so nobody else has to wait for it.
                let _ = self.platform_logo(&k.one("Category"), &k.one("Studio/Platform")).await;
            }
            return Ok(());
        }
        let mut body = json!({});
        if let Some(c) = &cover {
            body["cover"] = self.cover_for_notion(c).await?;
        }
        if ["Studio/Platform", "Category"].iter().any(|f| props.contains_key(*f)) {
            let after = |f: &str| flat(c.values.get(f).or(now.get(f)));
            if let Some(icon) = self.platform_icon(&after("Category"), &after("Studio/Platform")).await {
                body["icon"] = icon;
            }
        }
        if !props.is_empty() {
            body["properties"] = Value::Object(props);
        }

        // Everything was checked above, so from here on only Notion itself can refuse.
        let made = async {
            if !added.is_empty() {
                let blocks: Vec<_> = added.iter().map(|v| video_block(v)).collect();
                self.notion_patch(&format!("blocks/{}/children", e.row.page_id), &json!({"children": blocks})).await?;
            }
            for (id, _) in &gone {
                self.notion_patch(&format!("blocks/{id}"), &json!({"in_trash": true})).await?;
            }
            if body.as_object().is_some_and(|b| !b.is_empty()) {
                self.notion_patch(&format!("pages/{}", e.row.page_id), &body).await?;
            }
            Ok(())
        };
        let made = made.await;
        self.rows.lock().await.remove(&t.source);
        self.pages.lock().await.remove(&e.row.page_id);
        if made.is_ok() {
            let value = |v: Option<&Content>| whole(v.cloned().map(Kept::Plain).as_ref());
            let mut changes: Vec<activity::Change> = new_values.iter().map(|(n, v)| activity::Change::made(n, value(now.get(n)), value(Some(v)))).collect();
            if let Some(c) = cover {
                changes.push(activity::Change::made("Artwork", e.cover.clone().unwrap_or_default(), c));
            }
            self.record_changes(&user.name, &format!("Edited “{}” in {}: {}", e.row.title, t.name, changed.join(", ")), &changes).await;
            self.tell(Event::Edited, &e.row.page_id).await;
        }
        made
    }

    /// Makes the page show exactly these videos, whichever it has now.
    pub async fn exact_videos(&self, e: &Entry, wanted: Vec<String>, c: &mut Change) -> Res<()> {
        let there = self.page_videos(&e.row.page_id).await?;
        c.remove_videos = there.iter().filter(|(_, u)| !wanted.iter().any(|w| same_video(w, u))).map(|(id, _)| id.clone()).collect();
        c.add_videos = wanted;
        Ok(())
    }
}

// ---- Forms, shown in place of the part being edited ----

/// The start of every form here: where it goes and which part it changes.
fn opening(user: &User, part: &str, view: &str) -> Markup {
    html! {
        (csrf(user))
        input type="hidden" name="part" value=(part);
        input type="hidden" name="v" value=(view);
    }
}

fn closing(back: &str) -> Markup {
    html! { div .actions { button .main { "Save" } a .button href=(back) { "Cancel" } } }
}

fn source(s: &Suggestions, what: &str) -> Markup {
    html! {
        p .soft {
            @match &s.title {
                Some(t) => { "From TMDB’s page for “" (t) "”." }
                None => { "TMDB doesn’t seem to have this title, so there’s no " (what) " to choose from. You can still use a link." }
            }
        }
    }
}

/// `shown` is the present artwork's address if the page may show it.
pub fn art_form(user: &User, e: &Entry, s: &Suggestions, shown: Option<&str>, without: &Markup, view: &str, back: &str) -> Markup {
    html! {
        form .panel method="post" enctype="multipart/form-data" action={ "/title/" (e.row.page_id) "/edit" } {
            (opening(user, "art", view))
            h2 { "Artwork" small { (s.backdrops.len()) " on TMDB" } }
            (source(s, "artwork"))
            (art_picker(&s.backdrops, e.cover.as_deref(), shown, without))
            (closing(back))
        }
    }
}

pub fn video_form(user: &User, e: &Entry, s: &Suggestions, there: &[(String, String)], view: &str, back: &str) -> Markup {
    let kind = if e.row.category.contains("Movie") { Kind::Movie } else { Kind::Tv };
    let known = |u: &str| s.videos.iter().find(|v| same_video(&v.url, u));
    let others: Vec<Video> = s.videos.iter().filter(|v| !there.iter().any(|(_, u)| same_video(u, &v.url))).cloned().collect();
    html! {
        form .panel method="post" action={ "/title/" (e.row.page_id) "/edit" } {
            (opening(user, "videos", view))
            h2 { "Trailers" small { (s.videos.len()) " on TMDB" } }
            p .soft { "Ticked videos play on this page, up to " (MAX_VIDEOS) ". New ones go after those already there. If the Trailer field’s video is taken off, the first one left replaces it." }
            @if !there.is_empty() {
                ul .list.videos {
                    @for (id, u) in there {
                        li {
                            label {
                                input type="checkbox" name="keep" value=(id) checked;
                                (thumbnail(u))
                                span .what { strong { (known(u).map_or("Video", |v| &v.name)) } small { "On the page now" } }
                            }
                            // Lets the app tell an unticked video from one added in the meantime.
                            input type="hidden" name="had" value=(id);
                            a .go href=(u) target="_blank" rel="noopener noreferrer" { "Watch ↗" }
                        }
                    }
                }
            }
            (source(s, "trailers"))
            (video_list(&others, kind, &[]))
            label .field { span { "Or link to another video" } input type="url" name="video" placeholder="https://" pattern="https://.*" maxlength="500"; }
            (closing(back))
        }
    }
}

/// `was` is the title as the person first saw it, and `now` is what the boxes hold.
pub fn fields_form(user: &User, e: &Entry, fields: &[Field], was: &Values, now: &Values, (years, listed): (&[i64], &[i64]), (view, back): (&str, &str)) -> Markup {
    // What was ticked before, if the form comes back with a problem.
    let ticked = |y: &i64| match now.get(YEARS) {
        Some(Content::Many(v)) => v.contains(&y.to_string()),
        _ => listed.contains(y),
    };
    let styled = |f: &&Field| matches!(e.cell(&f.name), Some(Cell::Text(r)) if f.kind == "rich_text" && r.iter().any(|r| r.bold || r.italic || r.link.is_some()));
    let notes: BTreeMap<String, String> =
        fields.iter().filter(styled).map(|f| (f.name.clone(), "This has bold, italics or links. Changing it here turns it into plain text.".into())).collect();
    let small = |f: &&Field| !matches!(f.kind.as_str(), "rich_text" | "multi_select" | "url");
    html! {
        form .panel method="post" action={ "/title/" (e.row.page_id) "/edit" } {
            (opening(user, "fields", view))
            input type="hidden" name="was" value=(serde_json::to_string(was).unwrap_or_default());
            div .grid { @for f in fields.iter().filter(small) { (input(f, now, &notes)) } }
            @for f in fields.iter().filter(|f| !small(f)) { (input(f, now, &notes)) }
            @if years.len() > 1 {
                fieldset .listed { legend { "Listed in" }
                    input type="hidden" name="was_listed" value=(listed.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
                    div .inline { @for y in years { label .tick { input type="checkbox" name="listed" value=(y) checked[ticked(y)]; span { (y) } } } }
                    em .hint { "Usually follows the air dates. A choice made here lasts until they change." }
                }
            }
            (closing(back))
        }
    }
}

// ---- Saving ----

/// Where the form keeps the ticked years among the fields. No field can have this name.
const YEARS: &str = "@years";

/// What the person changed, going by the title as they first saw it. Fields someone else has
/// changed since then come back separately when both changed the same one.
fn mine(posted: Values, was: &Values, now: &Values, fields: &[Field]) -> (Values, Vec<String>) {
    let mut out = Values::new();
    let mut clashes = vec![];
    for f in fields {
        // Browsers leave out boxes that aren't ticked, so a missing field is an emptied one.
        let v = posted.get(&f.name).cloned().unwrap_or_else(|| if f.kind == "multi_select" { Content::Many(vec![]) } else { Content::One(String::new()) });
        let (new, old, live) = (flat(Some(&v)), flat(was.get(&f.name)), flat(now.get(&f.name)));
        if new != old {
            if live != old && live != new {
                clashes.push(f.name.clone());
            }
            out.insert(f.name.clone(), v);
        }
    }
    (out, clashes)
}

pub async fn save(State(app): State<Arc<App>>, Path(id): Path<String>, s: Submitted) -> Res<Response> {
    let (e, t) = app.title_page(&id).await?;
    let fields = app.fields(&t.source).await?;
    let now = if app.own() { app.own_title(&id).await?.values() } else { current(&e, &fields) };
    let part = match s.form.get("part") {
        "art" => "art",
        "videos" => "videos",
        "fields" => "fields",
        _ => return Err(Fail::bad("The form was not understood.")),
    };
    let mut c = Change::default();
    let mut clash = None;
    let mut boxes = now.clone();
    let years: Vec<String> = s.form.0.iter().filter(|(k, _)| k == "listed").map(|(_, v)| v.clone()).collect();
    let years = Some(years).filter(|y| part == "fields" && app.own() && s.form.0.iter().any(|(k, _)| k == "was_listed") && y.join(",") != s.form.get("was_listed"));
    let wanted: Option<Vec<i64>> = years.as_ref().map(|y| y.iter().filter_map(|y| y.parse().ok()).collect());
    let made = match part {
        "art" => chosen_cover(&app, &s).await.map(|cover| c.cover = cover),
        "videos" => {
            let all = |name: &str| -> Vec<String> { s.form.0.iter().filter(|(k, v)| k == name && !v.trim().is_empty()).map(|(_, v)| v.trim().to_string()).collect() };
            let keep = all("keep");
            c.remove_videos = all("had").into_iter().filter(|h| !keep.contains(h)).collect();
            c.add_videos = all("video");
            Ok(())
        }
        _ => read_fields(&s.form).map(|(posted, new_options, was)| {
            let (values, clashes) = mine(posted, &was, &now, &fields);
            boxes.extend(values.clone());
            (c.values, c.new_options) = (values, new_options);
            if !clashes.is_empty() {
                clash =
                    Some(format!("Someone changed {} while you were editing. Your version is below. Save again to replace theirs, or cancel to see it.", clashes.join(" and ")));
            }
        }),
    };
    if let Some(y) = years {
        boxes.insert(YEARS.into(), Content::Many(y));
    }
    let saved = async |c: Change| {
        if wanted.as_ref().is_some_and(Vec::is_empty) {
            return Err(Fail::bad("Choose at least one year to list it in."));
        }
        app.change_title(&s.user, &e, &t, &fields, c).await?;
        match wanted {
            // New dates may have moved it already.
            Some(w) => app.list_in(&s.user, &app.moved_to(&id).await?.unwrap_or(id.clone()), &w).await,
            None => Ok(id.clone()),
        }
    };
    let problem = match (made, clash) {
        (Err(f), _) => f.message,
        (_, Some(m)) => m,
        _ => match saved(c).await {
            Ok(now) => return Ok(Redirect::to(&format!("{}&saved={part}#{part}", board::title_address(&now, s.form.get("v")))).into_response()),
            Err(f) => {
                f.log();
                f.message
            }
        },
    };
    board::title_view(&app, Some(&s.user), (e, t), Mode { view: s.form.get("v"), edit: part, saved: "", problem: Some(&problem), boxes: Some(&boxes) }).await
}

fn read_fields(f: &Fields) -> Res<(Values, Vec<String>, Values)> {
    let (posted, new_options) = values(f)?;
    let was = serde_json::from_str(f.get("was")).map_err(|_| Fail::bad("The form was not understood."))?;
    Ok((posted, new_options, was))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(name: &str, kind: &str) -> Field {
        Field { name: name.into(), label: name.into(), kind: kind.into(), options: vec![] }
    }
    fn one(v: &str) -> Content {
        Content::One(v.into())
    }
    fn set(v: &[(&str, Content)]) -> Values {
        v.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[test]
    fn only_real_changes_count() {
        let fields = [field("Title", "title"), field("Notes", "rich_text"), field("Genre", "multi_select"), field("Air Dates", "date"), field("Seen", "checkbox")];
        let was = set(&[
            ("Title", one("X")),
            ("Notes", one("a\nb")),
            ("Genre", Content::Many(vec!["B".into(), "A".into()])),
            ("Air Dates", Content::Range { start: "2026-01-01".into(), end: None }),
            ("Seen", one("true")),
        ]);
        let posted = set(&[
            ("Title", one("X ")),
            ("Notes", one("a\r\nb")),
            ("Genre", Content::Many(vec!["A".into(), "B".into()])),
            ("Air Dates", Content::Range { start: "2026-01-01".into(), end: Some(String::new()) }),
            ("Seen", one("true")),
        ]);
        assert_eq!(mine(posted.clone(), &was, &was, &fields), (Values::new(), vec![]));
        let mut emptied = posted;
        emptied.remove("Genre");
        emptied.remove("Seen");
        assert_eq!(mine(emptied, &was, &was, &fields).0.keys().collect::<Vec<_>>(), ["Genre", "Seen"]);
    }

    #[test]
    fn other_peoples_changes_are_kept() {
        let fields = [field("A", "rich_text"), field("B", "rich_text"), field("C", "rich_text")];
        let was = set(&[("A", one("1")), ("B", one("1")), ("C", one("1"))]);
        let live = set(&[("A", one("theirs")), ("B", one("theirs")), ("C", one("both"))]);
        let (changes, clashes) = mine(set(&[("A", one("1")), ("B", one("mine")), ("C", one("both"))]), &was, &live, &fields);
        assert!(!changes.contains_key("A"), "untouched here, so theirs stays");
        assert_eq!(clashes, ["B"]);
    }

    #[test]
    fn one_video_can_have_several_addresses() {
        assert!(same_video("https://youtu.be/a8RHqN93qfo?si=x", "https://www.youtube.com/watch?v=a8RHqN93qfo"));
        assert!(!same_video("https://youtu.be/a8RHqN93qfo", "https://youtu.be/b8RHqN93qfo"));
        assert!(!same_video("https://a.test/1", "https://a.test/2"));
    }
}
