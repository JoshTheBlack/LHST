//! The activity list as a page. Each entry is kept as one sentence, which is fine for the API but hard to
//! scan, so here it is taken apart into what happened, the fields it was about and any values that were replaced.

use crate::{
    App,
    admin::row_button,
    auth::Admin,
    board::{dated, eastern},
    error::Res,
    pages::{allow_image, page},
    refresh::{Clip, watch},
    run::{Happened, removal, whole},
    store::{Title, at},
    tracker::{web_link, youtube_key},
};
use axum::{
    extract::State,
    response::{IntoResponse, Response},
};
use maud::{Html as Markup, html};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use utoipa::ToSchema;

/// What an action did to one field.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Change {
    pub field: String,
    /// The value that was replaced. Empty if there was none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The value the field had from then on.
    pub after: String,
    /// Another value there was to choose from, which wasn't used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused: Option<String>,
    /// Where the unused value came from: a year, TMDB or Notion.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
}

impl Change {
    pub fn made(field: &str, before: String, after: String) -> Self {
        Self { field: field.into(), before: Some(before), after, ..Default::default() }
    }

    /// Two values of which one was kept.
    pub fn between(field: &str, kept: String, unused: String, from: &str) -> Self {
        Self { field: field.into(), after: kept, unused: Some(unused), from: from.into(), ..Default::default() }
    }
}

/// Everything people can see that differs between a title as it was and as it is, including what changed along
/// with the field someone edited, such as the quarter after a new date.
pub fn differences(old: &Title, new: &Title) -> Vec<Change> {
    let names: BTreeSet<&String> = old.data.keys().chain(new.data.keys()).collect();
    let fields = names.into_iter().map(|n| Change::made(n, whole(old.data.get(n)), whole(new.data.get(n))));
    // The trailer is one of the videos, and doesn't need to be mentioned twice.
    let trailers = [old.one("Trailer"), new.one("Trailer")];
    let rest = |t: &Title| t.videos.iter().filter(|v| !trailers.contains(v)).cloned().collect::<Vec<_>>();
    let videos = (rest(old) != rest(new)).then(|| Change::made("Videos", old.videos.join("\n"), new.videos.join("\n")));
    fields.chain([Change::made("Artwork", old.cover.clone(), new.cover.clone())]).chain(videos).filter(|c| c.before.as_deref() != Some(c.after.as_str())).collect()
}

#[derive(Debug, Default, PartialEq)]
struct Told {
    at: i64,
    who: String,
    text: String,
    fields: Vec<String>,
    changes: Vec<Change>,
    restores: Option<String>,
}

/// Splits "Name, Name" as fields are listed at the end of an entry.
fn named(list: &str) -> Vec<String> {
    list.split(", ").filter(|f| !f.is_empty()).map(Into::into).collect()
}

/// The title and values in an entry about a field that differed between two years. Values used to be written into the sentence.
fn differed(what: &str) -> Option<(&str, Change)> {
    let (title, rest) = what.strip_prefix('“')?.split_once("”: ")?;
    let (field, rest) = rest.split_once(" differed. Kept “")?;
    let (kept, rest) = rest.split_once("” and replaced “")?;
    let (gone, from) = rest.rsplit_once("” from ")?;
    Some((title, Change::between(field, kept.into(), gone.into(), from)))
}

impl Told {
    fn of(h: Happened) -> Self {
        let what = h.what.as_str();
        let (text, fields) = if let Some((list, title)) = what.strip_prefix("Accepted TMDB's ").and_then(|w| w.split_once(" for “")) {
            (format!("Accepted TMDB's changes to “{title}"), named(list))
        } else if let Some((list, title)) = what.strip_prefix("Dismissed TMDB's ").and_then(|w| w.split_once(" for “")) {
            (format!("Dismissed TMDB's changes to “{title}"), named(list))
        } else if let Some((start, list)) = what.rsplit_once(": ").filter(|(s, _)| s.contains('”') && (s.starts_with("Edited “") || s.ends_with("so the app's version stays")))
        {
            (start.into(), named(list))
        } else if let Some(id) = removal(what) {
            // The ID is only there for the Restore button.
            (what.trim_end_matches(')').trim_end_matches(id).trim_end_matches(" (").into(), vec![])
        } else {
            (what.into(), vec![])
        };
        // The changes say more than the names alone, and include what changed along with them.
        let fields = if h.changes.is_empty() { fields } else { vec![] };
        Self { at: h.at, who: h.who, text, fields, changes: h.changes, restores: h.restores }
    }
}

/// Puts everything about joining one show into a single entry. It used to be written as one for each field that differed.
fn told(all: Vec<Happened>) -> Vec<Told> {
    let mut out: Vec<Told> = vec![];
    for h in all {
        let near = |t: &Told, title: &str| t.who == h.who && (t.at - h.at).abs() < 60 && t.text.starts_with(&format!("Joined “{title}”"));
        if let Some((title, v)) = differed(&h.what) {
            match out.iter_mut().find(|t| near(t, title)) {
                Some(t) => t.changes.push(v),
                None => out.push(Told { at: h.at, who: h.who.clone(), text: format!("Joined “{title}”"), changes: vec![v], ..Default::default() }),
            }
        } else if let Some(title) = h.what.strip_prefix("Joined “").and_then(|w| w.split_once('”')).map(|(t, _)| t)
            && let Some(t) = out.iter_mut().find(|t| near(t, title))
        {
            t.text.clone_from(&h.what);
        } else {
            out.push(Told::of(h));
        }
    }
    out.iter_mut().for_each(|t| t.changes.sort_by(|a, b| a.field.cmp(&b.field)));
    out
}

/// The sentence with the names in it standing out.
fn sentence(text: &str) -> Markup {
    html! {
        @for (i, part) in text.split('“').enumerate() {
            @match part.split_once('”') {
                Some((name, rest)) if i > 0 => { strong { (name) } (rest) }
                _ => { (part) }
            }
        }
    }
}

fn is_picture(field: &str, v: &str) -> bool {
    matches!(field, "Artwork" | "Icon") && (v.starts_with("/picture/") || v.starts_with("https://image.tmdb.org/t/p/"))
}

/// The addresses in a value that is nothing but addresses. Lists of them used to be kept with commas.
fn links(v: &str) -> Vec<&str> {
    let all: Vec<&str> = v.split(['\n', ' ']).map(|l| l.trim_end_matches(',')).filter(|l| !l.is_empty()).collect();
    if all.iter().all(|l| web_link(l, false).is_ok()) { all } else { vec![] }
}

type Clips = BTreeMap<String, Clip>;

fn value(field: &str, v: &str, clips: &Clips) -> Markup {
    let links = links(v);
    let dates: Vec<&str> = v.split(" to ").collect();
    html! {
        @if v.is_empty() { p .soft { "Empty" } }
        // One that is no longer used has been deleted, and then the words show.
        @else if is_picture(field, v) { img src=(v.replace("/t/p/original/", "/t/p/w300/")) alt="This picture is no longer kept." loading="lazy" referrerpolicy="no-referrer"; }
        @else if dates.iter().all(|d| d.parse::<jiff::civil::Date>().is_ok()) { p { @for (i, d) in dates.iter().enumerate() { @if i > 0 { " → " } (dated(d)) } } }
        @else if !links.is_empty() {
            @for l in links {
                @if let Some(k) = youtube_key(l) { (watch(l, clips.get(&k))) }
                @else { p { a href=(l) target="_blank" rel="noopener noreferrer" { (l) } } }
            }
        }
        @else { p { (v) } }
    }
}

fn compared(c: &Change, clips: &Clips) -> Markup {
    html! {
        h3 { (c.field) }
        div .compare {
            @if let Some(old) = &c.unused {
                div { small { "Kept" } (value(&c.field, &c.after, clips)) }
                // Joining two years replaced a value that one of them had. The others were only ever offers.
                div .gone { small { @if c.from.starts_with(|x: char| x.is_ascii_digit()) { "Replaced, from " } @else { "Not used, from " } (c.from) } (value(&c.field, old, clips)) }
            } @else {
                div .gone { small { "Before" } (value(&c.field, c.before.as_deref().unwrap_or_default(), clips)) }
                div { small { "After" } (value(&c.field, &c.after, clips)) }
            }
        }
    }
}

impl Change {
    fn values(&self) -> impl Iterator<Item = &String> {
        [Some(&self.after), self.before.as_ref(), self.unused.as_ref()].into_iter().flatten()
    }
}

/// Whether the values are short enough to show without asking.
fn brief(all: &[Change]) -> bool {
    all.len() <= 4 && all.iter().all(|c| c.values().all(|v| v.len() < 90 && !is_picture(&c.field, v)))
}

pub async fn activity(State(app): State<Arc<App>>, a: Admin) -> Res<Response> {
    let rows = told(app.activity().await?);
    let keys = rows.iter().flat_map(|r| &r.changes).flat_map(Change::values).flat_map(|v| links(v)).filter_map(youtube_key).collect();
    let clips = app.clips(keys).await?;
    let moment = |t: i64| {
        let here = eastern().to_datetime(jiff::Timestamp::from_second(t).ok()?);
        at(&here.date().to_string(), &here.strftime("%H:%M").to_string())
    };
    let page = page(
        &a.0,
        "Activity",
        "/admin/activity",
        html! {
            h1 { "Activity" }
            p .soft { "The latest 200 actions. Older entries are removed after 180 days." }
            ul .list.panel {
                @for r in &rows {
                    li .row {
                        div .happened {
                            p { (sentence(&r.text)) }
                            @if !r.fields.is_empty() || !r.changes.is_empty() {
                                p .about { @for f in r.fields.iter().chain(r.changes.iter().map(|c| &c.field)) { span .tag { (f) } " " } }
                            }
                            @if !r.changes.is_empty() {
                                details open[brief(&r.changes)] {
                                    summary { @if r.changes.iter().any(|c| c.unused.is_some()) { "Compare the versions" } @else { "Before and after" } }
                                    @for c in &r.changes { (compared(c, &clips)) }
                                }
                            }
                            small { (r.who) " · " (dated(&moment(r.at).unwrap_or_default())) }
                        }
                        @if let Some(id) = &r.restores { (row_button(&a.0, "/admin/trash", "restore", id, "Restore")) }
                    }
                }
            }
        },
    );
    Ok(allow_image(page.into_response(), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(at: i64, who: &str, what: &str) -> Happened {
        Happened { at, who: who.into(), what: what.into(), restores: None, changes: vec![] }
    }

    #[test]
    fn entries_are_taken_apart() {
        let one = |what: &str| told(vec![entry(1, "Ed", what)]).remove(0);
        let parts = |what: &str| (one(what).text, one(what).fields.join("|"));
        assert_eq!(parts("Edited “Star Wars: Visions” in 2026: Shows: Trailer, videos"), ("Edited “Star Wars: Visions” in 2026: Shows".into(), "Trailer|videos".into()));
        assert_eq!(parts("Accepted TMDB's Air Dates, Title for “X”"), ("Accepted TMDB's changes to “X”".into(), "Air Dates|Title".into()));
        assert_eq!(parts("Removed “X (2026)” from Shows (ab-12)"), ("Removed “X (2026)” from Shows".into(), String::new()));
        assert_eq!(parts("Added “Star Wars: Visions” to Shows"), ("Added “Star Wars: Visions” to Shows".into(), String::new()));
        assert_eq!(parts("Signed in"), ("Signed in".into(), String::new()));
    }

    #[test]
    fn a_new_trailer_is_mentioned_once() {
        let title = |trailer: &str, videos: &[&str]| {
            let mut t = Title { videos: videos.iter().map(|v| v.to_string()).collect(), ..Default::default() };
            t.set("Trailer", &crate::tracker::Content::One(trailer.into()));
            t
        };
        let names = |a: &Title, b: &Title| differences(a, b).into_iter().map(|c| c.field).collect::<Vec<_>>();
        let old = title("https://youtu.be/a", &["https://youtu.be/a"]);
        assert_eq!(names(&old, &title("https://youtu.be/b", &["https://youtu.be/b", "https://youtu.be/a"])), ["Trailer"]);
        assert_eq!(names(&old, &title("https://youtu.be/a", &["https://youtu.be/a", "https://youtu.be/c"])), ["Videos"]);
        assert_eq!(links("https://youtu.be/a, https://youtu.be/b\nhttps://youtu.be/c").len(), 3);
        assert!(links("See https://youtu.be/a").is_empty());
    }

    #[test]
    fn joining_a_show_is_one_entry() {
        // Entries of the same second come in any order.
        let all = told(vec![
            entry(9, "The app", "“X”: Logline differed. Kept “She said “no”.” and replaced “Old” from 2026"),
            entry(9, "The app", "“Y”: Genre differed. Kept “A” and replaced “B” from 2026"),
            entry(9, "The app", "Joined “X” in 2026 and 2027, so changing it in one changes it in both"),
            entry(8, "The app", "“X”: Genre differed. Kept “A” and replaced “B” from 2026"),
            entry(-99, "The app", "“X”: Genre differed. Kept “A” and replaced “B” from 2026"),
        ]);
        assert_eq!(all.iter().map(|t| t.changes.len()).collect::<Vec<_>>(), [2, 1, 1]);
        assert!(all[0].text.starts_with("Joined “X” in 2026 and 2027"));
        assert_eq!((all[0].changes[0].field.as_str(), all[0].changes[1].after.as_str()), ("Genre", "She said “no”."));
    }
}
