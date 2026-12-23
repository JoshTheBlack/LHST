//! The activity list as a page. Each entry is kept as one sentence, which is fine for the API but hard to
//! scan, so here it is taken apart into what happened, the fields it was about and any values that were replaced.

use crate::{
    App,
    admin::row_button,
    auth::Admin,
    board::{dated, eastern},
    error::Res,
    pages::page,
    run::{Happened, removal},
    store::at,
};
use axum::{extract::State, response::Html};
use maud::{Html as Markup, html};
use std::sync::Arc;

/// Two values one field had, of which one was kept.
#[derive(Debug, PartialEq)]
struct Versions {
    field: String,
    kept: String,
    gone: String,
    /// The year the replaced one came from.
    from: String,
}

#[derive(Debug, Default, PartialEq)]
struct Told {
    at: i64,
    who: String,
    text: String,
    fields: Vec<String>,
    versions: Vec<Versions>,
    restores: Option<String>,
}

/// Splits "Name, Name" as fields are listed at the end of an entry.
fn named(list: &str) -> Vec<String> {
    list.split(", ").filter(|f| !f.is_empty()).map(Into::into).collect()
}

/// The title and values in an entry about a field that differed between two years.
fn differed(what: &str) -> Option<(&str, Versions)> {
    let (title, rest) = what.strip_prefix('“')?.split_once("”: ")?;
    let (field, rest) = rest.split_once(" differed. Kept “")?;
    let (kept, rest) = rest.split_once("” and replaced “")?;
    let (gone, from) = rest.rsplit_once("” from ")?;
    Some((title, Versions { field: field.into(), kept: kept.into(), gone: gone.into(), from: from.into() }))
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
        Self { at: h.at, who: h.who, text, fields, versions: vec![], restores: h.restores }
    }
}

/// Puts everything about joining one show into a single entry. It is written as one for each field that differed.
fn told(all: Vec<Happened>) -> Vec<Told> {
    let mut out: Vec<Told> = vec![];
    for h in all {
        let near = |t: &Told, title: &str| t.who == h.who && (t.at - h.at).abs() < 60 && t.text.starts_with(&format!("Joined “{title}”"));
        if let Some((title, v)) = differed(&h.what) {
            match out.iter_mut().find(|t| near(t, title)) {
                Some(t) => t.versions.push(v),
                None => out.push(Told { at: h.at, who: h.who.clone(), text: format!("Joined “{title}”"), versions: vec![v], ..Default::default() }),
            }
        } else if let Some(title) = h.what.strip_prefix("Joined “").and_then(|w| w.split_once('”')).map(|(t, _)| t)
            && let Some(t) = out.iter_mut().find(|t| near(t, title))
        {
            t.text.clone_from(&h.what);
        } else {
            out.push(Told::of(h));
        }
    }
    out.iter_mut().for_each(|t| t.versions.sort_by(|a, b| a.field.cmp(&b.field)));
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

fn value(field: &str, v: &str) -> Markup {
    let picture = matches!(field, "Artwork" | "Icon") && (v.starts_with("/picture/") || v.starts_with("https://image.tmdb.org/t/p/"));
    html! {
        // One that is no longer used has been deleted, and then the words show.
        @if picture { img src=(v.replace("/t/p/original/", "/t/p/w300/")) alt="This picture is no longer kept." loading="lazy" referrerpolicy="no-referrer"; }
        @else { p { (v) } }
    }
}

pub async fn activity(State(app): State<Arc<App>>, a: Admin) -> Res<Html<String>> {
    let rows = told(app.activity().await?);
    let moment = |t: i64| {
        let here = eastern().to_datetime(jiff::Timestamp::from_second(t).ok()?);
        at(&here.date().to_string(), &here.strftime("%H:%M").to_string())
    };
    Ok(page(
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
                            @if !r.fields.is_empty() || !r.versions.is_empty() {
                                p .about { @for f in r.fields.iter().chain(r.versions.iter().map(|v| &v.field)) { span .tag { (f) } " " } }
                            }
                            @if !r.versions.is_empty() {
                                details {
                                    summary { @if r.versions.len() == 1 { "This differed between the years. Compare" } @else { "These differed between the years. Compare" } }
                                    @for v in &r.versions {
                                        h3 { (v.field) }
                                        div .pair {
                                            div { small { "Kept" } (value(&v.field, &v.kept)) }
                                            div .gone { small { "Replaced" @if !v.from.is_empty() { ", from " (v.from) } } (value(&v.field, &v.gone)) }
                                        }
                                    }
                                }
                            }
                            small { (r.who) " · " (dated(&moment(r.at).unwrap_or_default())) }
                        }
                        @if let Some(id) = &r.restores { (row_button(&a.0, "/admin/trash", "restore", id, "Restore")) }
                    }
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(at: i64, who: &str, what: &str) -> Happened {
        Happened { at, who: who.into(), what: what.into(), restores: None }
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
    fn joining_a_show_is_one_entry() {
        // Entries of the same second come in any order.
        let all = told(vec![
            entry(9, "The app", "“X”: Logline differed. Kept “She said “no”.” and replaced “Old” from 2026"),
            entry(9, "The app", "“Y”: Genre differed. Kept “A” and replaced “B” from 2026"),
            entry(9, "The app", "Joined “X” in 2026 and 2027, so changing it in one changes it in both"),
            entry(8, "The app", "“X”: Genre differed. Kept “A” and replaced “B” from 2026"),
            entry(-99, "The app", "“X”: Genre differed. Kept “A” and replaced “B” from 2026"),
        ]);
        assert_eq!(all.iter().map(|t| t.versions.len()).collect::<Vec<_>>(), [2, 1, 1]);
        assert!(all[0].text.starts_with("Joined “X” in 2026 and 2027"));
        assert_eq!((all[0].versions[0].field.as_str(), all[0].versions[1].kept.as_str()), ("Genre", "She said “no”."));
    }
}
