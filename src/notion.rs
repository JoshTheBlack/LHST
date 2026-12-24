//! Reading the tracker's fields and rows, and adding rows.

use crate::{
    App,
    error::{Fail, Res},
    model::{Cell, Entry, Field, Icon, Row, Run, Tag, rank},
    tmdb::{list, s},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use utoipa::ToSchema;

/// Notion changes behaviour between versions, so requests name the one this code was tested with.
const VERSION: &str = "2026-03-11";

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
        poster: None,
        cells,
    }
}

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

/// Fields a database must have for titles to be added to it.
pub const NEEDED: [&str; 5] = ["Title", "Category", "Air Dates", "Quarter", "Studio/Platform"];

/// Said when one page is missing, as opposed to Notion being out of reach.
pub const MISSING: &str = "Notion can't find that page, or the app's connection hasn't been given access to it.";

/// A tracker the Notion key can reach that isn't connected yet.
#[derive(Clone, Serialize, ToSchema)]
pub struct Available {
    /// Give this as the `link` to connect it.
    pub id: String,
    pub name: String,
    /// The year in its name, if there is one.
    pub year: Option<i64>,
}

fn year_in(name: &str) -> Option<i64> {
    name.split(|c: char| !c.is_ascii_digit()).filter(|n| n.len() == 4).filter_map(|n| n.parse().ok()).find(|y| (2000..=2100).contains(y))
}

/// What to say about an address with no ID in it.
fn no_id(link: &str) -> &'static str {
    if link.contains(".notion.site") {
        "That's the tracker's public web address, which doesn't say which database it is. Choose the tracker from the list on the Trackers page instead. If it isn't there, open it in Notion and add the app's connection under ••• → Connections."
    } else {
        "That doesn't look like a Notion link. Open the tracker in Notion and copy its address."
    }
}

/// A list in Notion, which hands out at most a hundred things at a time.
pub struct Parts {
    path: String,
    body: Value,
    more: bool,
}

impl Parts {
    fn new(path: String, mut body: Value) -> Self {
        body["page_size"] = json!(100);
        Self { path, body, more: true }
    }

    /// Nothing once all of it has been read.
    pub async fn next(&mut self, app: &App) -> Res<Option<Vec<Value>>> {
        if !self.more {
            return Ok(None);
        }
        let mut r = app.notion_post(&self.path, &self.body).await?;
        match s(&r["next_cursor"]) {
            Some(c) => self.body["start_cursor"] = json!(c),
            None => self.more = false,
        }
        Ok(Some(match r["results"].take() {
            Value::Array(part) => part,
            _ => vec![],
        }))
    }
}

impl App {
    async fn notion_send(&self, build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder) -> Res<Value> {
        let token = self.setting("notion_token").await?.ok_or_else(|| Fail::not_set_up("The Notion key has not been set up yet. An administrator can add it under Settings."))?;
        for attempt in 0.. {
            let r = build(&self.http).bearer_auth(&token).header("Notion-Version", VERSION).send().await.map_err(|e| {
                Fail::no_answer("Notion did not answer. It may still have saved the change, so check the tracker before trying again.").detail(crate::error::cause(e))
            })?;
            let status = r.status().as_u16();
            if status == 429 && attempt < 5 {
                let wait = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(1u64);
                tokio::time::sleep(Duration::from_secs(wait.clamp(1, 20))).await;
                continue;
            }
            let pause = crate::error::wait(r.headers());
            let body: Value = r.json().await.unwrap_or_default();
            let why = body["message"].as_str().unwrap_or_default().to_string();
            return match status {
                200..=299 => Ok(body),
                401 => Err(Fail::service("Notion rejected the key. An administrator needs to update it under Settings.")),
                403 | 404 => Err(Fail::service(MISSING).detail(why)),
                400 => Err(Fail::new(400, format!("Notion did not accept that: {why}"))),
                429 | 529 => Err(Fail::busy(pause, "Notion is busy. Please try again in a minute.")),
                _ => Err(Fail::service("Notion had a problem. Please try again shortly.").detail(format!("{status} {why}"))),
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
        let id = id_from_link(link).ok_or_else(|| Fail::bad(no_id(link)))?;
        let d = self.notion_get(&format!("databases/{id}")).await?;
        let source = list(&d["data_sources"]).first().and_then(|x| s(&x["id"])).ok_or_else(|| Fail::bad("That page is not a Notion database."))?;
        let name = list(&d["title"]).iter().filter_map(|t| t["plain_text"].as_str()).collect();
        Ok((name, source))
    }

    /// Every page in a Notion tracker, a part at a time.
    pub fn rows_of(source: &str) -> Parts {
        Parts::new(format!("data_sources/{source}/query"), json!({}))
    }

    /// Trackers shared with the Notion key that aren't connected yet, newest year first.
    pub async fn available(&self) -> Res<Vec<Available>> {
        let known: Vec<String> = self.trackers().await?.into_iter().map(|t| t.source).collect();
        let mut out = vec![];
        let mut parts = Parts::new("search".into(), json!({"filter": {"property": "object", "value": "data_source"}}));
        while let Some(part) = parts.next(self).await? {
            for d in &part {
                let (Some(source), Some(id)) = (s(&d["id"]), s(&d["parent"]["database_id"])) else { continue };
                if known.contains(&source) || d["in_trash"] == true || NEEDED.iter().any(|n| d["properties"][*n].is_null()) {
                    continue;
                }
                let name: String = list(&d["title"]).iter().filter_map(|t| t["plain_text"].as_str()).collect();
                out.push(Available { year: year_in(&name), id, name });
            }
        }
        out.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    pub async fn fields(&self, source: &str) -> Res<Vec<Field>> {
        if self.own() {
            return self.own_fields().await;
        }
        let d = self.notion_get(&format!("data_sources/{source}")).await?;
        let mut out: Vec<Field> = d["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, p)| {
                let kind = s(&p["type"])?;
                let options = list(&p[&kind]["options"]).iter().filter_map(|o| s(&o["name"])).collect();
                EDITABLE.contains(&kind.as_str()).then(|| Field { label: name.clone(), name: name.clone(), kind, options })
            })
            .collect();
        out.sort_by_key(|f| (rank(&f.name), f.name.clone()));
        Ok(out)
    }

    pub async fn tracker_rows(&self, source: &str) -> Res<Vec<Row>> {
        Ok(self.entries(source).await?.iter().map(|e| e.row.clone()).collect())
    }

    pub async fn query_rows(&self, source: &str) -> Res<Vec<Entry>> {
        let (mut out, mut parts) = (vec![], Self::rows_of(source));
        while let Some(part) = parts.next(self).await? {
            out.extend(part.iter().map(entry));
        }
        Ok(out)
    }

    pub async fn upload(&self, name: &str, mime: &str, bytes: Vec<u8>) -> Res<String> {
        let up = self.notion_post("file_uploads", &json!({"filename": name, "content_type": mime})).await?;
        let id = s(&up["id"]).ok_or_else(|| Fail::service("Notion did not accept the picture."))?;
        self.notion_send(|c| {
            let part = reqwest::multipart::Part::bytes(bytes.clone()).file_name(name.to_string()).mime_str(mime).expect("a valid media type");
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
    use super::{id_from_link, no_id, year_in};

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
        assert_eq!(id_from_link("https://team.notion.site/2026showtracker"), None);
        assert!(no_id("https://team.notion.site/2026showtracker").contains("public web address"));
        assert!(no_id("https://example.com").contains("doesn't look like"));
        assert_eq!(id_from_link("ééééééééééééééééééééééééééééééééééé"), None);
    }

    #[test]
    fn years() {
        assert_eq!(year_in("2027 TV Shows & Movies"), Some(2027));
        assert_eq!(year_in("Shows (2026)"), Some(2026));
        assert_eq!(year_in("Room 1408, 20261"), None);
    }
}
