//! What a title on a tracker is made of, wherever it is stored.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Serialize, ToSchema)]
pub struct Field {
    /// What the API and saved values call it. Never changes.
    pub name: String,
    /// What people see.
    pub label: String,
    /// Its type, such as `select` or `rich_text`.
    #[serde(rename = "type")]
    pub kind: String,
    pub options: Vec<String>,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct Row {
    pub page_id: String,
    pub url: String,
    pub title: String,
    pub category: String,
    pub season: String,
    pub platform: String,
    pub start: String,
    pub end: String,
    pub imdb: String,
    pub created: String,
}

impl Row {
    pub fn is(&self, title: &str, season: &str, imdb: &str) -> bool {
        let same_title = self.title.trim().eq_ignore_ascii_case(title.trim());
        let same_imdb = !imdb.is_empty() && self.imdb.contains(&format!("/{imdb}"));
        (same_title || same_imdb) && (season.is_empty() || self.season == season)
    }
}

/// Part of a text that shares one style.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Run {
    pub text: String,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Tag {
    pub name: String,
    pub color: String,
}

/// A field's value, in the form it is shown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Cell {
    Text(Vec<Run>),
    Tags(Vec<Tag>),
    Dates { start: String, end: Option<String> },
    Link(String),
    Plain(String),
}

#[derive(Clone, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Icon {
    Emoji(String),
    /// Address of a picture. Ones uploaded to Notion stop working after an hour.
    Image(String),
}

/// A row with everything shown for it.
#[derive(Clone, Serialize, ToSchema)]
pub struct Entry {
    #[serde(flatten)]
    pub row: Row,
    pub icon: Option<Icon>,
    /// Address of the cover picture. Ones uploaded to Notion stop working after an hour.
    pub cover: Option<String>,
    /// Address of TMDB's poster, for showing a title that has no cover.
    pub poster: Option<String>,
    /// Every field that has a value, as pairs of name and value.
    pub cells: Vec<(String, Cell)>,
}

impl Entry {
    pub fn cell(&self, name: &str) -> Option<&Cell> {
        self.cells.iter().find(|(n, _)| n == name).map(|(_, c)| c)
    }
}

pub fn rank(name: &str) -> usize {
    ORDER.iter().position(|o| *o == name).unwrap_or(ORDER.len())
}

/// A sensible order for people, since Notion lists fields alphabetically.
const ORDER: &[&str] = &[
    "Title",
    "Category",
    "Studio/Platform",
    "Season",
    "Air Dates",
    "Week Day",
    "Initial Episode Release",
    "Total Episodes",
    "Quarter",
    "Year",
    "Genre",
    "Logline",
    "Podcast",
    "Coverage",
    "Trailer",
    "IMDb",
    "Wikipedia",
    "Story Synopsis",
    "Production Notes",
];
