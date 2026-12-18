//! Settings from the environment. Any setting can instead be read from a file by adding `_FILE`
//! to its name, which is how Docker and Kubernetes hand over secrets without exposing them in
//! the output of `docker inspect`.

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
