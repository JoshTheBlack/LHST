//! Reading the tracker's fields and rows, and adding rows.

use crate::{
    App,
    error::{Fail, Res},
    tmdb::{list, s},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use utoipa::ToSchema;

/// Notion changes behaviour between versions, so requests name the one this code was tested with.
const VERSION: &str = "2026-03-11";

#[derive(Clone, Serialize, ToSchema)]
pub struct Field {
    pub name: String,
    /// Notion's type name, such as `select` or `rich_text`.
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
#[derive(Clone, Serialize, ToSchema)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub link: Option<String>,
}

#[derive(Clone, Serialize, ToSchema)]
pub struct Tag {
    pub name: String,
    pub color: String,
}

/// A field's value, in the form it is shown.
#[derive(Clone, Serialize, ToSchema)]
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

/// A row with everything Notion shows for it.
#[derive(Clone, Serialize, ToSchema)]
pub struct Entry {
    #[serde(flatten)]
    pub row: Row,
    pub icon: Option<Icon>,
    /// Address of the cover picture. Ones uploaded to Notion stop working after an hour.
    pub cover: Option<String>,
    /// Every field that has a value, as pairs of name and value.
    pub cells: Vec<(String, Cell)>,
}

impl Entry {
    pub fn cell(&self, name: &str) -> Option<&Cell> {
        self.cells.iter().find(|(n, _)| n == name).map(|(_, c)| c)
    }
}

pub fn runs(v: &Value) -> Vec<Run> {
    let run = |t: &Value| {
        let look = &t["annotations"];
        Some(Run { text: s(&t["plain_text"])?, bold: look["bold"] == true, italic: look["italic"] == true, link: s(&t["href"]) })
    };
    list(v).iter().filter_map(run).collect()
}

/// The value of any kind of field, or nothing when it's empty.
fn cell(p: &Value) -> Option<Cell> {
    let kind = p["type"].as_str()?;
    let v = &p[kind];
    let tag = |t: &Value| Some(Tag { name: s(&t["name"])?, color: s(&t["color"]).unwrap_or_default() });
    match kind {
        "title" | "rich_text" => Some(runs(v)).filter(|r| !r.is_empty()).map(Cell::Text),
        "select" | "status" => Some(Cell::Tags(vec![tag(v)?])),
        "multi_select" => Some(list(v).iter().filter_map(tag).collect::<Vec<_>>()).filter(|t| !t.is_empty()).map(Cell::Tags),
        "date" => Some(Cell::Dates { start: s(&v["start"])?, end: s(&v["end"]) }),
        "url" => s(v).map(Cell::Link),
        "checkbox" => (*v == true).then(|| Cell::Plain("Yes".into())),
        // A formula holds a value of another kind.
        "formula" => cell(v),
        "people" => Some(list(v).iter().filter_map(|x| s(&x["name"])).collect::<Vec<_>>().join(", ")).filter(|t| !t.is_empty()).map(Cell::Plain),
        _ => s(v).or_else(|| v.is_number().then(|| v.to_string())).map(Cell::Plain),
    }
}

pub fn entry(r: &Value) -> Entry {
    let picture = |v: &Value| s(&v["file"]["url"]).or_else(|| s(&v["external"]["url"]));
    let icon = &r["icon"];
    let mut cells: Vec<_> = r["properties"].as_object().into_iter().flatten().filter_map(|(n, p)| Some((n.clone(), cell(p)?))).collect();
    cells.sort_by_key(|(n, _)| rank(n));
    Entry {
        row: row(r),
        icon: s(&icon["emoji"]).map(Icon::Emoji).or_else(|| picture(icon).or_else(|| s(&icon["custom_emoji"]["url"])).map(Icon::Image)),
        cover: picture(&r["cover"]),
        cells,
    }
}

fn rank(name: &str) -> usize {
    ORDER.iter().position(|o| *o == name).unwrap_or(ORDER.len())
}

/// Notion shows fields in alphabetical order over the API, so this restores a sensible order for people.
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
const EDITABLE: &[&str] = &["title", "rich_text", "select", "multi_select", "date", "url", "email", "number", "checkbox"];

pub fn plain(p: &Value) -> String {
    let Some(kind) = p["type"].as_str() else { return String::new() };
    match kind {
        "title" | "rich_text" => list(&p[kind]).iter().filter_map(|t| t["plain_text"].as_str()).collect(),
        "select" => s(&p[kind]["name"]).unwrap_or_default(),
        _ => s(&p[kind]).unwrap_or_default(),
    }
}

/// Accepts a Notion link or a bare ID. The last 32 hex digits of the path are the ID.
pub fn id_from_link(link: &str) -> Option<String> {
    let path = link.trim().split(['?', '#']).next()?;
    let last = path.trim_end_matches('/').rsplit('/').next()?;
    let hex: String = last.chars().filter(|c| *c != '-').collect();
    let id = hex.get(hex.len().checked_sub(32)?..)?;
    id.bytes().all(|b| b.is_ascii_hexdigit()).then(|| id.to_lowercase())
}

impl App {
    async fn notion_send(&self, build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder) -> Res<Value> {
        let token = self.setting("notion_token").await?.ok_or_else(|| Fail::new(503, "The Notion key has not been set up yet. An administrator can add it under Settings."))?;
        for attempt in 0.. {
            let r = build(&self.http)
                .bearer_auth(&token)
                .header("Notion-Version", VERSION)
                .send()
                .await
                .map_err(|e| Fail::new(504, "Notion did not answer. It may still have saved the change, so check the tracker before trying again.").detail(e))?;
            let status = r.status().as_u16();
            if status == 429 && attempt < 2 {
                let wait = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(1u64);
                tokio::time::sleep(Duration::from_secs(wait.min(10))).await;
                continue;
            }
            let body: Value = r.json().await.unwrap_or_default();
            let why = body["message"].as_str().unwrap_or_default().to_string();
            return match status {
                200..=299 => Ok(body),
                401 => Err(Fail::new(502, "Notion rejected the key. An administrator needs to update it under Settings.")),
                403 | 404 => Err(Fail::new(502, "Notion can't find that page, or the app's connection hasn't been given access to it.").detail(why)),
                400 => Err(Fail::new(400, format!("Notion did not accept that: {why}"))),
                429 => Err(Fail::new(503, "Notion is busy. Please try again in a minute.")),
                _ => Err(Fail::new(502, "Notion had a problem. Please try again shortly.").detail(format!("{status} {why}"))),
            };
        }
        unreachable!("the loop returns on its last attempt")
    }

    pub async fn notion_get(&self, path: &str) -> Res<Value> {
        self.notion_send(|c| c.get(format!("https://api.notion.com/v1/{path}"))).await
    }
    pub async fn notion_post(&self, path: &str, body: &Value) -> Res<Value> {
        self.notion_send(|c| c.post(format!("https://api.notion.com/v1/{path}")).json(body)).await
    }
    pub async fn notion_patch(&self, path: &str, body: &Value) -> Res<Value> {
        self.notion_send(|c| c.patch(format!("https://api.notion.com/v1/{path}")).json(body)).await
    }

    /// Name and data source of the database behind a link.
    pub async fn find_database(&self, link: &str) -> Res<(String, String)> {
        let id = id_from_link(link).ok_or_else(|| Fail::bad("That doesn't look like a Notion link. Open the tracker in Notion and copy its address."))?;
        let d = self.notion_get(&format!("databases/{id}")).await?;
        let source = list(&d["data_sources"]).first().and_then(|x| s(&x["id"])).ok_or_else(|| Fail::bad("That page is not a Notion database."))?;
        let name = list(&d["title"]).iter().filter_map(|t| t["plain_text"].as_str()).collect();
        Ok((name, source))
    }

    pub async fn fields(&self, source: &str) -> Res<Vec<Field>> {
        let d = self.notion_get(&format!("data_sources/{source}")).await?;
        let mut out: Vec<Field> = d["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, p)| {
                let kind = s(&p["type"])?;
                let options = list(&p[&kind]["options"]).iter().filter_map(|o| s(&o["name"])).collect();
                EDITABLE.contains(&kind.as_str()).then(|| Field { name: name.clone(), kind, options })
            })
            .collect();
        out.sort_by_key(|f| (rank(&f.name), f.name.clone()));
        Ok(out)
    }

    pub async fn tracker_rows(&self, source: &str) -> Res<Vec<Row>> {
        Ok(self.entries(source).await?.iter().map(|e| e.row.clone()).collect())
    }

    pub async fn query_rows(&self, source: &str) -> Res<Vec<Entry>> {
        let (mut out, mut cursor) = (vec![], None::<String>);
        loop {
            let mut body = json!({"page_size": 100});
            if let Some(c) = &cursor {
                body["start_cursor"] = json!(c);
            }
            let r = self.notion_post(&format!("data_sources/{source}/query"), &body).await?;
            out.extend(list(&r["results"]).iter().map(entry));
            cursor = s(&r["next_cursor"]);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn upload_png(&self, name: &str, png: Vec<u8>) -> Res<String> {
        let up = self.notion_post("file_uploads", &json!({"filename": name, "content_type": "image/png"})).await?;
        let id = s(&up["id"]).ok_or_else(|| Fail::new(502, "Notion did not accept the logo."))?;
        self.notion_send(|c| {
            let part = reqwest::multipart::Part::bytes(png.clone()).file_name(name.to_string()).mime_str("image/png").expect("a valid media type");
            c.post(format!("https://api.notion.com/v1/file_uploads/{id}/send")).multipart(reqwest::multipart::Form::new().part("file", part))
        })
        .await?;
        Ok(id)
    }
}

pub fn row(r: &Value) -> Row {
    let p = &r["properties"];
    Row {
        page_id: s(&r["id"]).unwrap_or_default(),
        url: s(&r["url"]).unwrap_or_default(),
        title: plain(&p["Title"]),
        category: plain(&p["Category"]),
        season: plain(&p["Season"]),
        platform: plain(&p["Studio/Platform"]),
        start: s(&p["Air Dates"]["date"]["start"]).unwrap_or_default(),
        end: s(&p["Air Dates"]["date"]["end"]).unwrap_or_default(),
        imdb: plain(&p["IMDb"]),
        created: s(&r["created_time"]).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::id_from_link;

    #[test]
    fn links() {
        let id = "b0ed3db0dbce832babb501fa49c65621";
        for l in [
            id,
            "https://app.notion.com/p/b0ed3db0dbce832babb501fa49c65621?v=1",
            "https://notion.so/team/My-Tracker-b0ed3db0dbce832babb501fa49c65621",
            "b0ed3db0-dbce-832b-abb5-01fa49c65621",
        ] {
            assert_eq!(id_from_link(l).as_deref(), Some(id), "{l}");
        }
        assert_eq!(id_from_link("https://notion.so/2026showtracker"), None);
        assert_eq!(id_from_link("ééééééééééééééééééééééééééééééééééé"), None);
    }
}
