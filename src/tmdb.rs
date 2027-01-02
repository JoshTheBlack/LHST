//! The few TMDB calls the app needs.

use crate::{
    App,
    error::{Fail, Res},
};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Tv,
    Movie,
}

impl Kind {
    pub fn path(self) -> &'static str {
        match self {
            Kind::Tv => "tv",
            Kind::Movie => "movie",
        }
    }

    /// Where people can read about it. Always the whole show, because a new season is often not listed there yet.
    pub fn page(self, id: u64) -> String {
        format!("https://www.themoviedb.org/{}/{id}", self.path())
    }
}

/// A title or season on TMDB. It is saved as `tv:1399:2` or `movie:603`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Item {
    pub kind: Kind,
    pub id: u64,
    pub season: Option<u32>,
}

impl Item {
    /// The one a title is about, going by its season label.
    pub fn labelled(kind: Kind, id: u64, label: &str) -> Self {
        Self { kind, id, season: (kind == Kind::Tv).then(|| season_number(label)) }
    }

    /// Nothing for a title that was added without TMDB, which is saved in a form of its own.
    pub fn read(saved: &str) -> Option<Self> {
        let mut parts = saved.split(':');
        let kind = match parts.next()? {
            "tv" => Kind::Tv,
            "movie" => Kind::Movie,
            _ => return None,
        };
        Some(Self { kind, id: parts.next()?.parse().ok()?, season: parts.next().and_then(|n| n.parse().ok()) })
    }
}

impl std::fmt::Display for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.kind.path(), self.id)?;
        self.season.map_or(Ok(()), |n| write!(f, ":{n}"))
    }
}

/// The number in a label such as `S02`. Limited series and shows without a label have one season.
pub fn season_number(label: &str) -> u32 {
    label.trim_start_matches('S').parse().unwrap_or(1)
}

#[derive(Serialize, ToSchema)]
pub struct Hit {
    pub kind: Kind,
    pub tmdb_id: u64,
    pub title: String,
    pub year: String,
    /// TMDB image path, for example `/abc.jpg`.
    pub poster: Option<String>,
    pub overview: String,
    /// What this app has already added: a season label such as `S02`, or `Movie`.
    pub added: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Season {
    pub number: u32,
    pub name: String,
    pub air_date: Option<String>,
    pub episodes: u64,
    pub poster: Option<String>,
    /// Link to the Notion row when this season is already in the tracker.
    pub in_tracker: Option<String>,
}

pub fn s(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(Into::into)
}

pub fn day(v: &Value) -> Option<Date> {
    v.as_str()?.get(..10)?.parse().ok()
}

pub fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], |a| a)
}

pub fn image(path: &str, size: &str) -> String {
    format!("https://image.tmdb.org/t/p/{size}{path}")
}

/// The poster that is sure to be for this title. The show's own may be last season's, so a later season only gets one of its own.
pub fn poster(d: &Value, of_season: &Value, season: Option<u32>) -> Option<String> {
    let first = season.is_none_or(|n| n == 1);
    s(&of_season["poster_path"]).or_else(|| s(&d["poster_path"]).filter(|_| first)).filter(|p| is_image_path(p))
}

/// Guards every place an image path enters a URL or page.
pub fn is_image_path(p: &str) -> bool {
    p.len() < 80
        && p.strip_prefix('/').and_then(|p| p.split_once('.')).is_some_and(|(name, ext)| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && matches!(ext, "jpg" | "png" | "svg" | "webp")
        })
}

impl App {
    pub async fn tmdb(&self, path: &str, query: &[(&str, &str)]) -> Res<Value> {
        let key = self.setting("tmdb_key").await?.ok_or_else(|| Fail::not_set_up("The TMDB key has not been set up yet. An administrator can add it under Settings."))?;
        let r = self
            .http
            .get(format!("https://api.themoviedb.org/3/{path}"))
            .bearer_auth(key)
            .query(query)
            .send()
            .await
            .map_err(|e| Fail::service("TMDB is not responding. Please try again shortly.").detail(crate::error::cause(e)))?;
        match r.status().as_u16() {
            200 => r.json().await.map_err(|e| Fail::service("TMDB sent an answer the app could not read.").detail(crate::error::cause(e))),
            401 => Err(Fail::service("TMDB rejected the key. An administrator needs to update it under Settings.")),
            404 => Err(Fail::new(404, "TMDB has no such title or season.")),
            429 => Err(Fail::busy(crate::error::wait(r.headers()), "TMDB is busy. Please try again in a moment.")),
            n => Err(Fail::service("TMDB had a problem. Please try again shortly.").detail(n)),
        }
    }

    pub async fn search(&self, q: &str) -> Res<Vec<Hit>> {
        let q: String = q.trim().chars().take(100).collect();
        if q.is_empty() {
            return Ok(vec![]);
        }
        let r = self.tmdb("search/multi", &[("query", &q), ("include_adult", "false")]).await?;
        Ok(list(&r["results"])
            .iter()
            .filter_map(|v| {
                let (kind, title, date) = match v["media_type"].as_str()? {
                    "tv" => (Kind::Tv, &v["name"], &v["first_air_date"]),
                    "movie" => (Kind::Movie, &v["title"], &v["release_date"]),
                    _ => return None,
                };
                Some(Hit {
                    kind,
                    tmdb_id: v["id"].as_u64()?,
                    title: s(title)?,
                    year: date.as_str().and_then(|d| d.get(..4)).unwrap_or("No date").into(),
                    poster: s(&v["poster_path"]).filter(|p| is_image_path(p)),
                    overview: s(&v["overview"]).unwrap_or_default(),
                    added: vec![],
                })
            })
            .collect())
    }

    pub async fn title(&self, kind: Kind, id: u64) -> Res<Value> {
        let more = if kind == Kind::Tv { "external_ids,videos" } else { "external_ids,videos,release_dates" };
        self.tmdb(&format!("{}/{id}", kind.path()), &[("append_to_response", more)]).await
    }

    pub async fn season(&self, id: u64, season: u32) -> Res<Value> {
        self.tmdb(&format!("tv/{id}/season/{season}"), &[("append_to_response", "videos")]).await
    }

    /// Only for drawing a page, so a failure just means there's none.
    pub async fn poster(&self, kind: Kind, id: u64, season: Option<u32>) -> Option<String> {
        let of_season = async {
            match season {
                Some(n) if kind == Kind::Tv => self.season(id, n).await.unwrap_or_default(),
                _ => Value::Null,
            }
        };
        let (d, of_season) = tokio::join!(self.title(kind, id), of_season);
        poster(&d.unwrap_or_default(), &of_season, season)
    }

    /// Wide images, best-rated first as TMDB orders them.
    pub async fn backdrops(&self, kind: Kind, id: u64) -> Res<Vec<String>> {
        let r = self.tmdb(&format!("{}/{id}/images", kind.path()), &[("include_image_language", "en,null")]).await?;
        Ok(list(&r["backdrops"]).iter().filter_map(|b| s(&b["file_path"])).filter(|p| is_image_path(p)).collect())
    }

    pub async fn wikipedia(&self, wikidata: &str) -> Option<String> {
        if !wikidata.strip_prefix('Q').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        let url = format!("https://www.wikidata.org/w/api.php?action=wbgetentities&ids={wikidata}&props=sitelinks/urls&sitefilter=enwiki&format=json");
        let v: Value = self.http.get(url).send().await.ok()?.json().await.ok()?;
        s(&v["entities"][wikidata]["sitelinks"]["enwiki"]["url"])
    }

    pub async fn tmdb_image(&self, path: &str) -> Res<Vec<u8>> {
        if !is_image_path(path) {
            return Err(Fail::bad("That is not a TMDB image."));
        }
        // TMDB serves every SVG logo as a PNG too, so the app never has to handle SVG.
        let path = path.replace(".svg", ".png");
        self.download(&self.http, &image(&path, "w500"), "TMDB", "TMDB did not return the image.").await
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, Kind};

    #[test]
    fn items_come_back_the_same() {
        for (saved, item) in [
            ("tv:1399:2", Item { kind: Kind::Tv, id: 1399, season: Some(2) }),
            ("tv:1399", Item { kind: Kind::Tv, id: 1399, season: None }),
            ("movie:603", Item { kind: Kind::Movie, id: 603, season: None }),
        ] {
            assert_eq!((Item::read(saved), item.to_string().as_str()), (Some(item), saved));
        }
        for other in ["", "tv", "tv:x", "hand:x12ab", "person:5"] {
            assert_eq!(Item::read(other), None, "{other}");
        }
        assert_eq!(Item::labelled(Kind::Tv, 1, "S11").to_string(), "tv:1:11");
        assert_eq!(Item::labelled(Kind::Tv, 1, "Limited").to_string(), "tv:1:1");
        assert_eq!(Item::labelled(Kind::Movie, 1, "").to_string(), "movie:1");
    }

    #[test]
    fn a_later_season_never_gets_the_shows_poster() {
        let (show, own, none) = (serde_json::json!({"poster_path": "/show.jpg"}), serde_json::json!({"poster_path": "/own.jpg"}), serde_json::Value::Null);
        assert_eq!(super::poster(&show, &own, Some(2)).as_deref(), Some("/own.jpg"));
        assert_eq!(super::poster(&show, &none, Some(2)), None);
        assert_eq!(super::poster(&show, &none, Some(1)).as_deref(), Some("/show.jpg"));
        assert_eq!(super::poster(&show, &none, None).as_deref(), Some("/show.jpg"));
    }

    #[test]
    fn image_paths() {
        assert!(super::is_image_path("/2I1OFQJ0L9T0dpU6FobKFWV2PxX.jpg"));
        for bad in ["", "/", "/../x.jpg", "//evil.test/x.jpg", "/a.jpg?x", "/a\".jpg", "/a.html", "a.jpg"] {
            assert!(!super::is_image_path(bad), "{bad}");
        }
    }
}
