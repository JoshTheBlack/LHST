//! Artwork and logos the app keeps itself: in any S3-compatible storage when one is set up, else in the database.
//!
//! Browsers always get pictures from this app and never from the storage, so a bucket can stay private.

use crate::{
    App,
    auth::now,
    crypto::{hash, hash_bytes, hmac},
    db::text,
    error::{Fail, Res},
    tracker::web_link,
    vals,
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::header,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::sync::OwnedSemaphorePermit;
use url::{Host, Url};

/// The largest file kept, which is far more than artwork needs once it has been made smaller.
const LARGEST: usize = 12 << 20;

/// How much memory, in KB, pictures on their way to browsers may take up together. Anyone can ask for pictures, as
/// many at once as they like, and the app is given little memory.
pub const ROOM: u32 = 24 << 10;

/// Reads an answer up to a size, or gives nothing if it is larger. The length it announces can be missing or wrong, so what arrives is counted.
async fn read_within(mut r: reqwest::Response, most: usize) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut out = vec![];
    while let Some(part) = r.chunk().await? {
        if out.len() + part.len() > most {
            return Ok(None);
        }
        out.extend_from_slice(&part);
    }
    Ok(Some(out))
}

/// Whether an address is on the open internet, as opposed to this server, the network around it or a cloud's internal services.
fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => {
            let [x, y, z, _] = a.octets();
            let set_aside = matches!((x, y, z), (0, ..) | (100, 64..=127, _) | (192, 0, 0) | (198, 18..=19, _) | (224.., ..));
            !(set_aside || a.is_private() || a.is_loopback() || a.is_link_local() || a.is_documentation())
        }
        IpAddr::V6(a) => {
            // Only this range is given out. The exceptions in it lead to IPv4 addresses, or are for documentation.
            let s = a.segments();
            s[0] & 0xe000 == 0x2000 && !matches!((s[0], s[1]), (0x2001, 0 | 0xdb8) | (0x2002, _))
        }
    }
}

/// Whether an address written as numbers isn't on the open internet. A name is checked when it is looked up, but those never are.
pub fn leads_inside(url: &str) -> bool {
    match Url::parse(url).ok().as_ref().and_then(Url::host) {
        Some(Host::Ipv4(a)) => !public(a.into()),
        Some(Host::Ipv6(a)) => !public(a.into()),
        Some(Host::Domain(_)) => false,
        None => true,
    }
}

/// Looks up names, leaving out every address that isn't on the open internet.
struct Outside;

impl reqwest::dns::Resolve for Outside {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|a| public(a.ip())).collect();
            if found.is_empty() { Err("not on the open internet".into()) } else { Ok(Box::new(found.into_iter()) as reqwest::dns::Addrs) }
        })
    }
}

pub fn outside_client(https_only: bool) -> reqwest::Client {
    crate::auth::client_settings(https_only).dns_resolver(Arc::new(Outside)).build().expect("the HTTP client settings are valid")
}

#[derive(Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Bucket {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub key: String,
    pub secret: String,
}

fn down(e: impl ToString) -> Fail {
    Fail::service("The picture storage is not responding. Please try again shortly.").detail(e)
}

/// Percent-encodes one part of a path the way request signing expects.
fn encoded(part: &str) -> String {
    part.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

impl Bucket {
    pub fn check(&self) -> Res<()> {
        let u = Url::parse(&self.endpoint).ok().filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some() && u.username().is_empty() && u.query().is_none());
        if u.is_none() {
            return Err(Fail::bad("The storage address must look like https://storage.example.com."));
        }
        if [&self.bucket, &self.region, &self.key, &self.secret].iter().any(|v| v.is_empty() || v.len() > 300) || self.bucket.contains('/') {
            return Err(Fail::bad("Please fill in every storage field."));
        }
        Ok(())
    }

    /// Signs and sends one request, using AWS Signature Version 4 with the bucket in the path. Garage, MinIO, R2 and AWS all accept that.
    async fn send(&self, http: &reqwest::Client, method: reqwest::Method, name: &str, body: Vec<u8>, mime: Option<&str>) -> Res<reqwest::Response> {
        let base = Url::parse(&self.endpoint).map_err(down)?;
        let path = format!("{}/{}/{}", base.path().trim_end_matches('/'), encoded(&self.bucket), name.split('/').map(encoded).collect::<Vec<_>>().join("/"));
        let host = match base.port() {
            Some(p) => format!("{}:{p}", base.host_str().unwrap_or_default()),
            None => base.host_str().unwrap_or_default().to_string(),
        };
        let stamp = jiff::tz::TimeZone::UTC.to_datetime(jiff::Timestamp::now()).strftime("%Y%m%dT%H%M%SZ").to_string();
        let digest = hash_bytes(&body);
        let auth = self.authorization(method.as_str(), &path, &host, &stamp, &digest);
        let mut r = http
            .request(method, format!("{}{path}", base.origin().ascii_serialization()))
            .header("x-amz-date", stamp)
            .header("x-amz-content-sha256", digest)
            .header(header::AUTHORIZATION, auth)
            .body(body);
        if let Some(m) = mime {
            r = r.header(header::CONTENT_TYPE, m);
        }
        r.send().await.map_err(|e| down(crate::error::cause(e)))
    }

    fn authorization(&self, method: &str, path: &str, host: &str, stamp: &str, digest: &str) -> String {
        let signed = "host;x-amz-content-sha256;x-amz-date";
        let request = format!("{method}\n{path}\n\nhost:{host}\nx-amz-content-sha256:{digest}\nx-amz-date:{stamp}\n\n{signed}\n{digest}");
        let date = &stamp[..8];
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let text = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hash(&request));
        let key = [date, &self.region, "s3", "aws4_request"].iter().fold(format!("AWS4{}", self.secret).into_bytes(), |k, part| hmac(&k, part));
        let signature: String = hmac(&key, &text).iter().map(|b| format!("{b:02x}")).collect();
        format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}", self.key)
    }

    async fn put(&self, http: &reqwest::Client, id: &str, mime: &str, bytes: Vec<u8>) -> Res<()> {
        let r = self.send(http, reqwest::Method::PUT, &object(id), bytes, Some(mime)).await?;
        if r.status().is_success() { Ok(()) } else { Err(refused(&r)) }
    }

    async fn get(&self, http: &reqwest::Client, id: &str) -> Res<Vec<u8>> {
        let r = self.send(http, reqwest::Method::GET, &object(id), vec![], None).await?;
        if !r.status().is_success() {
            return Err(refused(&r));
        }
        read_within(r, LARGEST).await.map_err(|e| down(crate::error::cause(e)))?.ok_or_else(|| down("the file is larger than any the app keeps"))
    }

    async fn delete(&self, http: &reqwest::Client, id: &str) -> Res<()> {
        let r = self.send(http, reqwest::Method::DELETE, &object(id), vec![], None).await?;
        if r.status().is_success() || r.status() == 404 { Ok(()) } else { Err(refused(&r)) }
    }

    /// Writes, reads and removes a small file, so mistakes show up before anything depends on it.
    pub async fn try_out(&self, http: &reqwest::Client) -> Res<()> {
        self.check()?;
        let (id, what) = (crate::crypto::id(), b"Show Tracker storage check".to_vec());
        self.put(http, &id, "text/plain", what.clone()).await?;
        let back = self.get(http, &id).await?;
        self.delete(http, &id).await?;
        if back == what { Ok(()) } else { Err(down("the storage returned something else")) }
    }
}

fn object(id: &str) -> String {
    format!("pictures/{id}")
}

fn refused(r: &reqwest::Response) -> Fail {
    let status = r.status().as_u16();
    match status {
        // Storage says “slow down” with a 503.
        429 | 503 => Fail::busy(crate::error::wait(r.headers()), "The picture storage is busy. Please try again in a minute."),
        403 | 401 => Fail::service("The picture storage refused the key. Check the access key ID (not the key's name), its secret, the region and that it may use the bucket."),
        404 => Fail::service("The picture storage has no such bucket or file."),
        _ => Fail::service("The picture storage had a problem. Please try again shortly."),
    }
    .detail(format!("status {status}"))
}

/// The kind of picture, going by how the file starts rather than by what anyone calls it. SVG isn't here because it can carry scripts.
pub fn mime_of(b: &[u8]) -> Option<&'static str> {
    match b {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f' | b's', ..] => Some("image/avif"),
        _ => None,
    }
}

impl App {
    /// Downloads a picture from an address someone else chose.
    pub async fn fetch_picture(&self, url: &str) -> Res<Vec<u8>> {
        if leads_inside(url) {
            return Err(Fail::bad("A picture's address doesn't lead to a website."));
        }
        self.download(&self.outside_http, url, "The site a picture is on", "A picture could not be downloaded.").await
    }

    pub async fn download(&self, http: &reqwest::Client, url: &str, who: &str, failed: &str) -> Res<Vec<u8>> {
        let bad = |e: reqwest::Error| Fail::from_call(who, failed, e);
        let r = http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(bad)?;
        read_within(r, LARGEST).await.map_err(bad)?.ok_or_else(|| Fail::bad("A picture is larger than 12 MB."))
    }

    pub async fn bucket(&self) -> Res<Option<Bucket>> {
        if let Some(b) = &self.cfg.bucket {
            return Ok(Some(b.clone()));
        }
        Ok(self.setting("s3").await?.and_then(|v| serde_json::from_str(&v).ok()))
    }

    /// Keeps a picture and returns its address on this site. The same picture is only kept once.
    pub async fn save_picture(&self, bytes: Vec<u8>) -> Res<String> {
        let mime = mime_of(&bytes)
            .filter(|_| bytes.len() <= LARGEST)
            .ok_or_else(|| Fail::bad("That isn't a picture the app can keep. Use a PNG, JPEG, WebP, AVIF or GIF file up to 12 MB."))?;
        let id = hash_bytes(&bytes)[..40].to_string();
        let db = self.db();
        if db.row("SELECT id FROM pictures WHERE id = ?", vals![&id]).await?.is_some() {
            // Counts as new again, so the clean-up can't take it before whatever needs it is saved.
            db.run("UPDATE pictures SET created = ? WHERE id = ?", vals![now(), &id]).await?;
            return Ok(address(&id));
        }
        let size = bytes.len() as i64;
        let (place, data) = match self.bucket().await? {
            Some(b) => {
                b.put(&self.storage_http, &id, mime, bytes).await?;
                ("s3", String::new())
            }
            None => ("database", B64.encode(&bytes)),
        };
        db.claim("INSERT INTO pictures (id, mime, place, data, size, created) VALUES (?, ?, ?, ?, ?, ?)", vals![&id, mime, place, data, size, now()]).await?;
        Ok(address(&id))
    }

    /// Keeps artwork someone uploaded and returns its address on this site.
    pub async fn keep_artwork(&self, bytes: &[u8]) -> Res<String> {
        self.save_picture(crate::logos::artwork(bytes)?).await
    }

    /// Checks artwork that is about to be used: a link to the web, or a picture this app keeps.
    pub async fn check_cover(&self, cover: &str) -> Res<()> {
        let Some(id) = id_in(cover) else { return web_link(cover, true) };
        if self.db().row("SELECT id FROM pictures WHERE id = ?", vals![id]).await?.is_none() {
            return Err(Fail::bad("The uploaded artwork is no longer here. Please upload it again."));
        }
        // Counts as new again, so the clean-up can't take it before the title is saved.
        self.db().run("UPDATE pictures SET created = ? WHERE id = ?", vals![now(), id]).await?;
        Ok(())
    }

    pub async fn picture_bytes(&self, id: &str) -> Res<(String, Vec<u8>)> {
        let missing = || Fail::new(404, "That picture is no longer here.");
        let r = self.db().row("SELECT mime, place, data FROM pictures WHERE id = ?", vals![id]).await?.ok_or_else(missing)?;
        let bytes = if text(&r, "place") == "s3" {
            let b = self.bucket().await?.ok_or_else(|| Fail::not_set_up("This picture is in storage that is no longer set up."))?;
            b.get(&self.storage_http, id).await?
        } else {
            B64.decode(text(&r, "data")).map_err(|_| missing())?
        };
        Ok((text(&r, "mime"), bytes))
    }

    /// Moves pictures kept in the database to S3 storage, or back. Each is written before the old copy goes.
    pub async fn move_pictures(&self, to_s3: bool) -> Res<usize> {
        let b = self.bucket().await?.ok_or_else(|| Fail::bad("Set up S3 storage first."))?;
        let from = if to_s3 { "database" } else { "s3" };
        let mut moved = 0;
        // One at a time by ID, so a large collection is never all in memory.
        for r in self.db().rows("SELECT id FROM pictures WHERE place = ?", vals![from]).await? {
            let id = text(&r, "id");
            let (mime, bytes) = self.picture_bytes(&id).await?;
            if to_s3 {
                b.put(&self.storage_http, &id, &mime, bytes).await?;
                self.db().run("UPDATE pictures SET place = 's3', data = '' WHERE id = ?", vals![&id]).await?;
            } else {
                self.db().run("UPDATE pictures SET place = 'database', data = ? WHERE id = ?", vals![B64.encode(&bytes), &id]).await?;
                b.delete(&self.storage_http, &id).await?;
            }
            moved += 1;
        }
        Ok(moved)
    }

    /// Removes pictures nothing uses any more. New ones are left for a day, in case they are about to be used.
    pub async fn tidy_pictures(&self) -> Res<()> {
        let old = self.db().rows("SELECT id, place FROM pictures WHERE created < ?", vals![now() - 86400]).await?;
        if old.is_empty() {
            return Ok(());
        }
        let mut used = String::new();
        for r in self.db().rows("SELECT cover, icon, notes FROM titles", &[]).await? {
            for c in ["cover", "icon", "notes"] {
                used += &text(&r, c);
                used.push('\n');
            }
        }
        for r in self.db().rows("SELECT png FROM logos WHERE png LIKE ?", vals![format!("{KEPT}%")]).await? {
            used += &text(&r, "png");
            used.push('\n');
        }
        for r in old {
            let id = text(&r, "id");
            if !used.contains(&id) {
                if text(&r, "place") == "s3"
                    && let Some(b) = self.bucket().await?
                {
                    b.delete(&self.storage_http, &id).await?;
                }
                self.db().run("DELETE FROM pictures WHERE id = ?", vals![&id]).await?;
            }
        }
        Ok(())
    }
}

/// How the logos table refers to a picture kept here.
pub const KEPT: &str = "picture:";

pub fn address(id: &str) -> String {
    format!("/picture/{id}")
}

/// The ID in a picture's address, if it is one of this app's.
pub fn id_in(address: &str) -> Option<&str> {
    address.strip_prefix("/picture/").filter(|i| i.len() == 40 && i.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub async fn show(State(app): State<Arc<App>>, Path(id): Path<String>) -> Res<Response> {
    if id_in(&address(&id)).is_none() {
        return Err(Fail::new(404, "There's nothing at this address."));
    }
    let size = app.db().row("SELECT size FROM pictures WHERE id = ?", vals![&id]).await?.map_or(0, |r| crate::db::int(&r, "size"));
    let kb = (size / 1024 + 1).clamp(1, ROOM.into()) as u32;
    // Reading one from the database takes about three times its size for a moment, since it is kept as text there.
    let turn = tokio::time::timeout(Duration::from_secs(15), app.showing.clone().acquire_many_owned((kb * 3).min(ROOM))).await;
    let Ok(Ok(mut room)) = turn else { return Err(Fail::busy(15, "Too many pictures are being loaded. Please try again in a moment.")) };
    let (mime, bytes) = app.picture_bytes(&id).await?;
    let bytes = Bytes::from_owner(Sending { _room: room.split(kb as usize), bytes });
    // The address is made from the picture itself, so what is behind it never changes.
    Ok(([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "public, max-age=31536000, immutable".into())], bytes).into_response())
}

/// A picture on its way to a browser, which takes up its room until the last of it has gone out.
struct Sending {
    bytes: Vec<u8>,
    _room: Option<OwnedSemaphorePermit>,
}

impl AsRef<[u8]> for Sending {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_signed_as_amazon_documents() {
        // The worked "GET Object" example from Amazon's Signature Version 4 guide, without its Range header.
        let b = Bucket {
            endpoint: "https://examplebucket.s3.amazonaws.com".into(),
            bucket: "b".into(),
            region: "us-east-1".into(),
            key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        };
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(hash_bytes(b""), empty);
        let a = b.authorization("GET", "/test.txt", "examplebucket.s3.amazonaws.com", "20130524T000000Z", empty);
        assert!(
            a.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=")
        );
        assert_eq!(a.rsplit('=').next().unwrap().len(), 64);
        assert_eq!(encoded("a b/é"), "a%20b%2F%C3%A9");
    }

    #[test]
    fn pictures_only_come_from_the_open_internet() {
        for yes in ["1.1.1.1", "192.0.77.2", "2606:4700::1111"] {
            assert!(public(yes.parse().unwrap()), "{yes}");
        }
        for no in [
            "127.0.0.1",
            "10.1.2.3",
            "172.18.0.2",
            "192.168.1.1",
            "169.254.169.254",
            "100.100.100.200",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
        ] {
            assert!(!public(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn only_pictures_are_kept() {
        assert_eq!(mime_of(b"\x89PNG\r\n"), Some("image/png"));
        assert_eq!(mime_of(b"RIFF1234WEBPVP8 "), Some("image/webp"));
        for bad in [&b"<svg xmlns=''/>"[..], b"<html>", b"", b"RIFF1234WAVE"] {
            assert_eq!(mime_of(bad), None);
        }
        assert_eq!(id_in(&format!("/picture/{}", "a".repeat(40))), Some("a".repeat(40).as_str()));
        assert_eq!(id_in("/picture/../../etc"), None);
    }
}
