//! What is written on a title's page in Notion, below its fields.

use crate::{
    model::Run,
    notion::runs,
    tmdb::s,
    tracker::{web_link, youtube_key},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;

#[derive(Clone, Serialize, Deserialize)]
pub enum Block {
    Text { tag: Cow<'static, str>, runs: Vec<Run>, inner: Vec<Block> },
    Video { id: String, url: String },
    Image(String),
    Link(String),
    Columns(Vec<Block>),
    Plain(Vec<Block>),
    Rule,
    Unknown,
}

/// The address in any block that points at something, whether uploaded to Notion or elsewhere.
fn address(b: &Value) -> Option<String> {
    s(&b["external"]["url"]).or_else(|| s(&b["file"]["url"])).or_else(|| s(&b["url"])).filter(|u| web_link(u, true).is_ok())
}

pub fn block(b: &Value, inner: Vec<Block>) -> Option<Block> {
    let kind = b["type"].as_str()?;
    let v = &b[kind];
    let video = |url| Block::Video { id: s(&b["id"]).unwrap_or_default(), url };
    let tag = match kind {
        "paragraph" | "callout" | "toggle" => "p",
        "heading_1" | "heading_2" | "heading_3" | "heading_4" => "h3",
        "bulleted_list_item" | "to_do" => "li",
        "numbered_list_item" => "ol",
        "quote" => "blockquote",
        "divider" => return Some(Block::Rule),
        "column_list" => return Some(Block::Columns(inner)),
        "column" | "synced_block" => return Some(Block::Plain(inner)),
        "image" => return Some(address(v).map_or(Block::Unknown, Block::Image)),
        "video" => return Some(address(v).map_or(Block::Unknown, video)),
        "embed" if address(v).is_some_and(|u| player(&u).is_some()) => return address(v).map(video),
        "embed" | "bookmark" | "link_preview" | "file" | "pdf" | "audio" => return Some(address(v).map_or(Block::Unknown, Block::Link)),
        _ => return Some(Block::Unknown),
    };
    let runs = runs(&v["rich_text"]);
    // Notion pages often end in an empty paragraph.
    if runs.is_empty() && inner.is_empty() { None } else { Some(Block::Text { tag: tag.into(), runs, inner }) }
}

/// Splits what was written on a page into the videos that can be played, and everything else.
/// The number is how many things can't be kept.
pub fn sorted_out(blocks: Vec<Block>) -> (Vec<String>, Vec<Block>, usize) {
    let (mut found, mut rest, mut lost) = (vec![], vec![], 0);
    for b in blocks {
        let mut inside = |inner: Vec<Block>| {
            let (v, r, n) = sorted_out(inner);
            found.extend(v);
            lost += n;
            r
        };
        match b {
            // An uploaded video only has an address that stops working within the hour.
            Block::Video { url, .. } if player(&url).is_some() => found.push(url),
            Block::Video { .. } | Block::Unknown => lost += 1,
            Block::Text { tag, runs, inner } => {
                let inner = inside(inner);
                rest.push(Block::Text { tag, runs, inner });
            }
            Block::Columns(inner) => rest.push(Block::Columns(inside(inner))),
            Block::Plain(inner) => rest.push(Block::Plain(inside(inner))),
            other => rest.push(other),
        }
    }
    rest.retain(|b| !matches!(b, Block::Columns(i) | Block::Plain(i) if i.is_empty()));
    (found, rest, lost)
}

pub fn pictures_in(blocks: &mut [Block]) -> Vec<&mut String> {
    let mut out = vec![];
    for b in blocks {
        match b {
            Block::Image(u) => out.push(u),
            Block::Text { inner, .. } | Block::Columns(inner) | Block::Plain(inner) => out.extend(pictures_in(inner)),
            _ => {}
        }
    }
    out
}

/// Block ID and address of every video.
pub fn videos(blocks: &[Block]) -> Vec<(String, String)> {
    let mut out = vec![];
    for b in blocks {
        match b {
            Block::Video { id, url } => out.push((id.clone(), url.clone())),
            Block::Text { inner, .. } | Block::Columns(inner) | Block::Plain(inner) => out.extend(videos(inner)),
            _ => {}
        }
    }
    out
}

/// The address of a player, for the sites whose players may be shown here.
pub fn player(link: &str) -> Option<String> {
    if let Some(k) = youtube_key(link) {
        return Some(format!("https://www.youtube-nocookie.com/embed/{k}"));
    }
    let u = url::Url::parse(link).ok()?;
    let id = u.path_segments()?.find(|p| p.len() > 5 && p.bytes().all(|b| b.is_ascii_digit()))?;
    matches!(u.host_str()?, "vimeo.com" | "www.vimeo.com" | "player.vimeo.com").then(|| format!("https://player.vimeo.com/video/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn players() {
        assert_eq!(player("https://youtu.be/a8RHqN93qfo?si=x").as_deref(), Some("https://www.youtube-nocookie.com/embed/a8RHqN93qfo"));
        assert_eq!(player("https://vimeo.com/123456789").as_deref(), Some("https://player.vimeo.com/video/123456789"));
        assert_eq!(player("https://evil.test/123456789"), None);
    }
}
