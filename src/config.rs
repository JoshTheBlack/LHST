//! Settings from the environment. Any setting can instead be read from a file by adding `_FILE`
//! to its name, which is how Docker and Kubernetes hand over secrets without exposing them in
//! the output of `docker inspect`.

use crate::{
    invite::{self, Provider},
    pictures::Bucket,
};
use url::Url;

pub struct Config {
    pub app_url: Url,
    pub app_key: String,
    pub port: u16,
    pub data_dir: String,
    pub database_url: Option<String>,
    pub admin_emails: Vec<String>,
    pub oidc: Oidc,
    pub notion_token: Option<String>,
    pub tmdb_key: Option<String>,
    pub invites: Option<invite::Settings>,
    pub bucket: Option<Bucket>,
    /// Lets outgoing webhooks reach the network around the server. Set only here, because editors make webhooks and mustn't be able to look around in there.
    pub private_webhooks: bool,
}

pub struct Oidc {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    /// Accept an email address the provider has not marked as verified.
    pub trust_email: bool,
}

fn var(name: &str) -> Result<Option<String>, String> {
    let value = match std::env::var(format!("{name}_FILE")) {
        Ok(path) if !path.is_empty() => Some(std::fs::read_to_string(&path).map_err(|e| format!("{name}_FILE: {e}"))?),
        _ => std::env::var(name).ok(),
    };
    Ok(value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty()))
}

fn required(name: &str) -> Result<String, String> {
    var(name)?.ok_or_else(|| format!("{name} is not set"))
}

/// Set only here and never in the app, so that someone who takes over an administrator's session
/// can't point the key at a server of their own.
fn invites(https: bool) -> Result<Option<invite::Settings>, String> {
    let Some(name) = var("INVITE_PROVIDER")? else { return Ok(None) };
    let provider = Provider::parse(&name).ok_or("INVITE_PROVIDER must be authentik or pocket-id")?;
    let url = Url::parse(&required("INVITE_URL")?).map_err(|e| format!("INVITE_URL: {e}"))?;
    if url.host_str().is_none() || !(url.scheme() == "https" || (url.scheme() == "http" && !https)) {
        return Err("INVITE_URL must start with https://".into());
    }
    let plain = |name: &str, v: String| match v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        true => Ok(v),
        false => Err(format!("{name} may only contain letters, digits, - and _")),
    };
    let (mut flow, mut flow_id, mut groups) = (String::new(), String::new(), vec![]);
    if provider == Provider::Authentik {
        flow = plain("INVITE_FLOW", required("INVITE_FLOW")?)?;
        flow_id = plain("INVITE_FLOW_ID", required("INVITE_FLOW_ID")?)?;
    } else {
        // Pocket ID silently ignores groups it doesn't know, so an empty list is the one mistake caught here.
        for g in required("INVITE_GROUP_IDS")?.split(',').map(str::trim).filter(|g| !g.is_empty()) {
            groups.push(plain("INVITE_GROUP_IDS", g.into())?);
        }
    }
    let days = var("INVITE_DAYS")?.map_or(Ok(3), |d| d.parse().map_err(|_| "INVITE_DAYS is not a number"))?;
    if !(1..=30).contains(&days) {
        return Err("INVITE_DAYS must be from 1 to 30".into());
    }
    Ok(Some(invite::Settings { provider, url, token: required("INVITE_TOKEN")?, days, flow, flow_id, groups }))
}

fn bucket() -> Result<Option<Bucket>, String> {
    let Some(endpoint) = var("S3_ENDPOINT")? else { return Ok(None) };
    let b = Bucket {
        endpoint,
        bucket: required("S3_BUCKET")?,
        // R2 calls its only region "auto". Garage uses whatever its configuration says, which is "garage" unless changed.
        region: var("S3_REGION")?.unwrap_or_else(|| "auto".into()),
        key: required("S3_ACCESS_KEY")?,
        secret: required("S3_SECRET_KEY")?,
    };
    b.check().map_err(|f| format!("S3_ENDPOINT and the other S3 settings: {}", f.message))?;
    Ok(Some(b))
}

impl Config {
    pub fn load() -> Result<Self, String> {
        let app_url = Url::parse(&required("APP_URL")?).map_err(|e| format!("APP_URL: {e}"))?;
        if !matches!(app_url.scheme(), "http" | "https") || app_url.host_str().is_none() {
            return Err("APP_URL must be a full web address".into());
        }
        let app_key = required("APP_KEY")?;
        if app_key.len() < 32 {
            return Err("APP_KEY must be at least 32 characters; try `openssl rand -base64 32`".into());
        }
        // The development build has no provider to talk to, so these may be blank there.
        let login = |name| {
            if cfg!(feature = "dev-login") { Ok(var(name)?.unwrap_or_default()) } else { required(name) }
        };
        let oidc = Oidc {
            issuer: login("OIDC_ISSUER")?,
            client_id: login("OIDC_CLIENT_ID")?,
            client_secret: var("OIDC_CLIENT_SECRET")?,
            trust_email: var("OIDC_TRUST_EMAIL")?.as_deref() == Some("true"),
        };
        // Cleartext to the provider would expose the client secret and let anyone on the path forge logins.
        if app_url.scheme() == "https" && !oidc.issuer.starts_with("https://") && !cfg!(feature = "dev-login") {
            return Err("OIDC_ISSUER must use https".into());
        }
        Ok(Self {
            port: var("PORT")?.map_or(Ok(8080), |p| p.parse().map_err(|_| "PORT is not a number"))?,
            data_dir: var("DATA_DIR")?.unwrap_or_else(|| "/data".into()),
            database_url: var("DATABASE_URL")?,
            admin_emails: var("ADMIN_EMAILS")?.unwrap_or_default().split(',').map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()).collect(),
            notion_token: var("NOTION_TOKEN")?,
            tmdb_key: var("TMDB_API_KEY")?,
            bucket: bucket()?,
            private_webhooks: var("PRIVATE_WEBHOOKS")?.as_deref() == Some("true"),
            invites: invites(app_url.scheme() == "https")?,
            app_url,
            app_key,
            oidc,
        })
    }

    pub fn https(&self) -> bool {
        self.app_url.scheme() == "https"
    }

    pub fn link(&self, path: &str) -> String {
        format!("{}{path}", self.app_url.origin().ascii_serialization())
    }
}
