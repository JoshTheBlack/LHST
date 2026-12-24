//! What a view is, and how it sorts titles into groups.

use crate::{
    dates::long,
    model::{Cell, Entry},
    tmdb::{list, s},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use utoipa::ToSchema;

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct View {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// `gallery`, `table` or `timeline`. Notion has a few more.
    #[serde(rename = "type", default)]
    pub kind: String,
    /// The field rows are grouped by.
    #[serde(default)]
    pub group_by: Option<String>,
    #[serde(default)]
    pub groups_reversed: bool,
    pub fields: Vec<Shown>,
    /// Which titles belong here. Every filter has to match. Always empty while titles are in Notion, which does its own filtering.
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default)]
    pub sorts: Vec<Sort>,
    /// The field that places rows on a timeline.
    #[serde(default)]
    pub date: Option<String>,
    /// Whether a gallery or timeline shows artwork.
    #[serde(default = "yes")]
    pub cover: bool,
    /// Whether pointing at a title opens its details. Left out, tables and timelines do and galleries don't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Shown {
    pub name: String,
    #[serde(default)]
    pub label: String,
    /// In pixels, for tables.
    #[serde(default = "normal_width")]
    pub width: u64,
    /// Whether a table shows long text in full.
    #[serde(default)]
    pub wrap: bool,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Filter {
    pub field: String,
    /// The values to look for. An empty text stands for a field with nothing in it.
    pub is: Vec<String>,
    /// Set to keep titles that have none of them.
    #[serde(default)]
    pub not: bool,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Sort {
    pub field: String,
    #[serde(default)]
    pub descending: bool,
}

pub fn yes() -> bool {
    true
}
pub fn normal_width() -> u64 {
    200
}

impl View {
    /// A view in date order, showing these fields.
    pub fn new(name: &str, kind: &str, fields: &[&str]) -> Self {
        let width = |n: &str| match n {
            "Title" => 280,
            "Air Dates" => 203,
            "Year" | "Quarter" | "Category" | "Season" | "Total Episodes" | "Week Day" | "Initial Episode Release" => 110,
            _ => normal_width(),
        };
        Self {
            id: crate::crypto::id(),
            name: name.into(),
            kind: kind.into(),
            group_by: None,
            groups_reversed: false,
            fields: fields.iter().map(|f| Shown { name: f.to_string(), label: f.to_string(), width: width(f), wrap: false }).collect(),
            filters: vec![],
            sorts: vec![Sort { field: "Air Dates".into(), descending: false }],
            date: Some("Air Dates".into()),
            cover: true,
            details: None,
        }
    }
    pub fn opens_details(&self) -> bool {
        self.details.unwrap_or(self.kind != "gallery" && self.kind != "board")
    }
    pub fn only(mut self, field: &str, is: &[&str]) -> Self {
        self.filters.push(Filter { field: field.into(), is: is.iter().map(|v| v.to_string()).collect(), not: false });
        self
    }
    pub fn by(mut self, field: Option<String>) -> Self {
        self.group_by = field;
        self
    }
}

/// Notion percent-encodes field IDs in one place and not in another.
pub fn decoded(id: &str) -> String {
    let (b, mut out, mut i) = (id.as_bytes(), vec![], 0);
    while i < b.len() {
        let code = (b[i] == b'%').then(|| id.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn view(v: &Value, names: &HashMap<String, String>) -> Option<View> {
    let (id, kind, c) = (s(&v["id"])?, s(&v["type"])?, &v["configuration"]);
    let named = |id: &Value| id.as_str().and_then(|i| names.get(&decoded(i))).cloned();
    let wrap_all = c["wrap_cells"] == true;
    let fields = list(&c["properties"])
        .iter()
        .filter(|p| p["visible"] == true)
        .filter_map(|p| Some((named(&p["property_id"])?, p)))
        .map(|(name, p)| Shown { label: name.clone(), name, width: p["width"].as_u64().unwrap_or(200).clamp(60, 600), wrap: p["wrap"].as_bool().unwrap_or(wrap_all) })
        .collect();
    let mut name = s(&v["name"]).unwrap_or_default();
    if name.trim().is_empty() {
        name = kind.get(..1).unwrap_or_default().to_uppercase() + kind.get(1..).unwrap_or_default();
    }
    Some(View {
        id,
        name,
        fields,
        group_by: named(&c["group_by"]["property_id"]),
        groups_reversed: c["group_by"]["sort"]["type"] == "descending",
        date: named(&c["date_property_id"]),
        cover: !c["cover"].is_null(),
        details: None,
        filters: vec![],
        sorts: vec![],
        kind,
    })
}

#[derive(Serialize, ToSchema)]
pub struct Group {
    /// Empty when the view isn't grouped, or for rows without a value.
    pub name: String,
    pub entries: Vec<Entry>,
}

/// Rows in the view's order, split the way Notion groups them.
pub fn grouped(v: &View, options: &HashMap<String, Vec<String>>, entries: &[Entry], order: &[String]) -> Vec<Group> {
    let by_id: HashMap<&str, &Entry> = entries.iter().map(|e| (e.row.page_id.as_str(), e)).collect();
    let mut out: Vec<Group> = vec![];
    for e in order.iter().filter_map(|i| by_id.get(i.as_str())) {
        let names = match v.group_by.as_ref().and_then(|f| e.cell(f)) {
            // A row with several tags belongs to each of their groups.
            Some(Cell::Tags(t)) => t.iter().map(|t| t.name.clone()).collect(),
            Some(c) => vec![words(c)],
            None => vec![String::new()],
        };
        for name in names {
            match out.iter_mut().find(|g| g.name == name) {
                Some(g) => g.entries.push((*e).clone()),
                None => out.push(Group { name, entries: vec![(*e).clone()] }),
            }
        }
    }
    if let Some(all) = v.group_by.as_ref().and_then(|f| options.get(f)) {
        out.sort_by_key(|g| {
            let place = all.iter().position(|o| *o == g.name).unwrap_or(all.len());
            (g.name.is_empty(), if v.groups_reversed { all.len() - place } else { place })
        });
    }
    out
}

/// A field as plain text.
pub fn words(c: &Cell) -> String {
    match c {
        Cell::Text(r) => r.iter().map(|r| r.text.as_str()).collect(),
        Cell::Tags(t) => t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", "),
        Cell::Dates { start, end: Some(e) } => format!("{} → {}", long(start), long(e)),
        Cell::Dates { start, end: None } => long(start),
        Cell::Link(v) | Cell::Plain(v) => v.clone(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::notion::entry;
    use serde_json::json;

    pub fn sample(id: &str, title: &str, quarter: Option<&str>, tags: &[&str]) -> Entry {
        let tags: Vec<_> = tags.iter().map(|t| json!({"name": t, "color": "red"})).collect();
        entry(&json!({"id": id, "properties": {
            "Title": {"type": "title", "title": [{"plain_text": title, "annotations": {"bold": true}}]},
            "Air Dates": {"type": "date", "date": {"start": "2026-01-08", "end": "2026-03-05"}},
            "Quarter": {"type": "select", "select": quarter.map(|q| json!({"name": q, "color": "red\" onload=\"x"}))},
            "Genre": {"type": "multi_select", "multi_select": tags},
        }}))
    }

    #[test]
    fn field_ids_are_matched_to_names() {
        assert_eq!(decoded("%3A%5C%5EF"), ":\\^F");
        assert_eq!((decoded("title"), decoded("100%"), decoded("%zzé")), ("title".into(), "100%".into(), "%zzé".into()));
    }

    #[test]
    fn views_keep_notions_order_and_groups() {
        let names = HashMap::from([("q".to_string(), "Quarter".to_string()), ("g".to_string(), "Genre".to_string())]);
        let raw = json!({"id": "v", "type": "gallery", "name": "", "configuration": {
            "properties": [{"property_id": "q", "visible": true}, {"property_id": "gone", "visible": true}, {"property_id": "g", "visible": false}],
            "group_by": {"property_id": "q", "sort": {"type": "manual"}}, "cover": {"type": "page_cover"}}});
        let mut v = view(&raw, &names).unwrap();
        assert_eq!((v.name.as_str(), v.fields.len(), v.cover), ("Gallery", 1, true));
        let options = HashMap::from([("Quarter".to_string(), vec!["Q1".to_string(), "Q2".to_string()])]);
        let rows = [sample("a", "A", Some("Q2"), &["X", "Y"]), sample("b", "B", None, &["Y"]), sample("c", "C", Some("Q1"), &[])];
        let order: Vec<String> = ["b", "a", "deleted", "c"].map(String::from).into();
        let names =
            |v: &View| grouped(v, &options, &rows, &order).into_iter().map(|g| (g.name, g.entries.iter().map(|e| e.row.title.clone()).collect::<String>())).collect::<Vec<_>>();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(names(&v), [pair("Q1", "C"), pair("Q2", "A"), pair("", "B")]);
        v.groups_reversed = true;
        assert_eq!(names(&v), [pair("Q2", "A"), pair("Q1", "C"), pair("", "B")]);
        v.group_by = Some("Genre".into());
        assert_eq!(names(&v), [pair("Y", "BA"), pair("X", "A"), pair("", "C")], "a row appears under each of its tags");
        v.group_by = None;
        assert_eq!(names(&v), [pair("", "BAC")]);
    }
}
