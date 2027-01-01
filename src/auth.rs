//! Sign-in with any OpenID Connect provider, sessions, revocation and API keys.
//!
//! Getting in always needs two things: the provider vouches for the person, and the person is on
//! this app's own list. Both are checked again after sign-in, so either side can end access.

use crate::{
    App,
    crypto::{self, hash, same, token},
    db::{int, text},
    error::{Fail, Res},
    pages, vals,
};
use axum::{
    Form,
    body::Bytes,
    extract::{FromRequest, FromRequestParts, Multipart, Query, Request, State, multipart::MultipartError},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, jwk::JwkSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::any::AnyRow;
use std::{sync::Arc, time::Duration};

/// How often a signed-in session is confirmed with the provider.
const RECHECK: i64 = 5 * 60;
/// How long a session survives while the provider cannot be reached at all.
const OUTAGE_GRACE: i64 = 20 * 60;
const SESSION_LIFE: i64 = 12 * 3600;
const LOGIN_LIFE: i64 = 10 * 60;
/// The most a sign-out notice may hold. Anyone can send one, and a real one is a single token.
pub const NOTICE_SIZE: usize = 64 << 10;
/// API keys do not pass through the provider, so they stop working once their owner has gone
/// this long without a confirmed sign-in.
pub const KEY_OWNER_LIMIT: i64 = 30 * 86400;

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

#[derive(Clone)]
pub struct User {
    pub id: String,
    pub email: String,
    pub name: String,
    pub admin: bool,
    /// May change things. False for any role this app doesn't know, so a new kind of account starts out unable to.
    pub editor: bool,
    /// Empty for API keys, which browsers never send on their own and so need no CSRF token.
    pub csrf: String,
}

#[derive(Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    userinfo_endpoint: Option<String>,
    end_session_endpoint: Option<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

#[derive(Clone)]
pub struct Provider {
    meta: Discovery,
    keys: JwkSet,
    keys_at: i64,
}

#[derive(Serialize, Deserialize)]
struct PendingLogin {
    state: String,
    nonce: String,
    verifier: String,
    next: String,
    expires: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct Tokens {
    access: String,
    refresh: Option<String>,
    id: String,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

enum Check {
    Valid(Option<Tokens>),
    Ended,
    /// Holds new tokens if the provider gave any before it went quiet. The old ones no longer work then.
    Unreachable(Option<Tokens>),
}

fn login_failed(detail: impl ToString) -> Fail {
    Fail::new(400, "Sign-in could not be completed. Please try again.").detail(detail)
}

const NO_PROVIDER: &str = "The sign-in service is not responding. Please try again shortly.";

fn provider_down(e: reqwest::Error) -> Fail {
    Fail::from_call("The sign-in service", NO_PROVIDER, e)
}

fn provider_wrong(detail: impl ToString) -> Fail {
    Fail::service(NO_PROVIDER).detail(detail)
}

/// Subjects are only unique within one provider, so the issuer is part of the identity.
fn identity(issuer: &str, subject: &str) -> String {
    hash(&format!("{issuer}\0{subject}"))
}

impl App {
    async fn provider(&self) -> Res<Provider> {
        let mut slot = self.provider.lock().await;
        if let Some(p) = &*slot {
            return Ok(p.clone());
        }
        let issuer = &self.cfg.oidc.issuer;
        let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
        let meta: Discovery = self.get_provider_json(&url).await?;
        if meta.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
            return Err(provider_wrong("the discovery document names a different issuer"));
        }
        if self.cfg.https() {
            let all = [Some(&meta.authorization_endpoint), Some(&meta.token_endpoint), Some(&meta.jwks_uri), meta.userinfo_endpoint.as_ref(), meta.end_session_endpoint.as_ref()];
            if all.into_iter().flatten().any(|u| !u.starts_with("https://")) {
                return Err(provider_wrong("the discovery document lists an address without https"));
            }
        }
        let keys = self.get_provider_json(&meta.jwks_uri).await?;
        let p = Provider { meta, keys, keys_at: now() };
        *slot = Some(p.clone());
        Ok(p)
    }

    async fn get_provider_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Res<T> {
        self.http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(provider_down)?.json().await.map_err(provider_down)
    }

    /// Checks the signature, issuer, audience and (when present) expiry of a provider token.
    async fn verify(&self, jwt: &str, need_expiry: bool) -> Res<Value> {
        let head = jsonwebtoken::decode_header(jwt).map_err(login_failed)?;
        // Only public-key signatures. Accepting HMAC would let the client secret forge logins.
        if matches!(head.alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512) {
            return Err(login_failed("token uses a shared-secret signature"));
        }
        let mut p = self.provider().await?;
        let find = |p: &Provider| match &head.kid {
            Some(kid) => p.keys.find(kid).cloned(),
            None if p.keys.keys.len() == 1 => p.keys.keys.first().cloned(),
            None => None,
        };
        let mut key = find(&p);
        // Providers rotate keys. The time limit stops forged key IDs from causing a fetch each time.
        if key.is_none() && now() - p.keys_at > 60 {
            p.keys = self.get_provider_json(&p.meta.jwks_uri).await?;
            p.keys_at = now();
            *self.provider.lock().await = Some(p.clone());
            key = find(&p);
        }
        let key = key.ok_or_else(|| login_failed("token signed by an unknown key"))?;
        let mut rules = Validation::new(head.alg);
        rules.set_audience(&[&self.cfg.oidc.client_id]);
        rules.set_issuer(&[&p.meta.issuer]);
        rules.set_required_spec_claims(if need_expiry { &["exp", "iss", "aud", "sub"][..] } else { &["iss", "aud"][..] });
        rules.leeway = 60;
        let key = DecodingKey::from_jwk(&key).map_err(login_failed)?;
        Ok(jsonwebtoken::decode::<Value>(jwt, &key, &rules).map_err(login_failed)?.claims)
    }

    /// `Ok(None)` means the provider answered and refused.
    async fn ask_for_tokens(&self, meta: &Discovery, form: &[(&str, &str)]) -> Result<Option<TokenReply>, Fail> {
        let o = &self.cfg.oidc;
        let mut form = form.to_vec();
        let mut req = self.http.post(&meta.token_endpoint);
        let methods = &meta.token_endpoint_auth_methods_supported;
        match &o.client_secret {
            // Basic is the specification's default when the provider does not list its methods.
            Some(s) if methods.is_empty() || methods.iter().any(|m| m == "client_secret_basic") => {
                let enc = |v: &str| url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>();
                req = req.basic_auth(enc(&o.client_id), Some(enc(s)));
            }
            Some(s) => form.extend([("client_id", o.client_id.as_str()), ("client_secret", s.as_str())]),
            None => form.push(("client_id", &o.client_id)),
        }
        let r = req.form(&form).send().await.map_err(provider_down)?;
        // Being told to slow down says nothing about the person, so it mustn't sign them out.
        if r.status().is_client_error() && r.status() != StatusCode::TOO_MANY_REQUESTS {
            tracing::info!(status = r.status().as_u16(), "the provider refused a token request");
            return Ok(None);
        }
        r.error_for_status().map_err(provider_down)?.json().await.map(Some).map_err(provider_down)
    }

    async fn confirm(&self, ident: &str, t: &Tokens) -> Check {
        let Ok(p) = self.provider().await else { return Check::Unreachable(None) };
        let mut access = t.access.clone();
        let mut renewed = None;
        for attempt in 0..2 {
            if let Some(url) = &p.meta.userinfo_endpoint {
                match self.http.get(url).bearer_auth(&access).send().await {
                    Ok(r) if r.status().is_success() => {
                        let Ok(v) = r.json::<Value>().await else { return Check::Unreachable(renewed) };
                        let sub = v["sub"].as_str().unwrap_or_default();
                        return if same(&identity(&p.meta.issuer, sub), ident) { Check::Valid(renewed) } else { Check::Ended };
                    }
                    Ok(r) if r.status().is_client_error() && r.status() != StatusCode::TOO_MANY_REQUESTS => {}
                    _ => return Check::Unreachable(renewed),
                }
            } else if attempt == 1 {
                return Check::Valid(renewed);
            }
            // The access token may simply have expired. A refresh proves the person is still allowed.
            let (0, Some(refresh)) = (attempt, &t.refresh) else { return Check::Ended };
            match self.ask_for_tokens(&p.meta, &[("grant_type", "refresh_token"), ("refresh_token", refresh)]).await {
                Ok(Some(r)) => {
                    access = r.access_token.clone();
                    renewed = Some(Tokens { access: r.access_token, refresh: r.refresh_token.or_else(|| t.refresh.clone()), id: r.id_token.unwrap_or_else(|| t.id.clone()) });
                }
                Ok(None) => return Check::Ended,
                Err(_) => return Check::Unreachable(None),
            }
        }
        Check::Ended
    }

    /// A session that still counts, with the person it belongs to.
    async fn session(&self, id: &str) -> Res<Option<AnyRow>> {
        self.db().row(
            "SELECT s.ident, s.csrf, s.tokens, s.checked, s.expires, u.id, u.email, u.name, u.role FROM sessions s JOIN users u ON u.id = s.user_id AND u.ident = s.ident WHERE s.id = ? AND s.expires > ?",
            vals![id, now()],
        ).await
    }

    /// Asks the provider whether a session may go on, and ends it if not.
    async fn recheck(&self, id: &str) -> Res<()> {
        // Refresh tokens often work only once, so two requests must not renew at the same time.
        let _one_at_a_time = self.rechecking.lock().await;
        let Some(row) = self.session(id).await?.filter(due) else { return Ok(()) };
        let db = self.db();
        let keep = async |t: Option<Tokens>| -> Res<()> {
            if let Some(t) = t {
                let sealed = self.vault.seal("session", &serde_json::to_string(&t).unwrap_or_default());
                db.run("UPDATE sessions SET tokens = ? WHERE id = ?", vals![sealed, id]).await?;
            }
            Ok(())
        };
        let tokens = self.vault.open("session", &text(&row, "tokens")).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        match self.confirm(&text(&row, "ident"), &tokens).await {
            Check::Valid(renewed) => {
                keep(renewed).await?;
                db.run("UPDATE sessions SET checked = ? WHERE id = ?", vals![now(), id]).await?;
                db.run("UPDATE users SET confirmed = ? WHERE id = ?", vals![now(), text(&row, "id")]).await?;
            }
            Check::Unreachable(renewed) if now() - int(&row, "checked") < OUTAGE_GRACE => keep(renewed).await?,
            _ => drop(db.run("DELETE FROM sessions WHERE id = ?", vals![id]).await?),
        }
        Ok(())
    }

    async fn session_user(self: &Arc<Self>, headers: &HeaderMap) -> Res<Option<User>> {
        let Some(cookie) = cookie(headers, self.session_cookie()) else { return Ok(None) };
        let id = hash(&cookie);
        let Some(mut row) = self.session(&id).await? else { return Ok(None) };
        if due(&row) {
            // On its own, because someone who moves on to another page takes their request with them. New tokens
            // that had just arrived would then be lost, and the old ones no longer work.
            let (app, session) = (self.clone(), id.clone());
            tokio::spawn(async move { app.recheck(&session).await }).await.map_err(|e| Fail::new(500, "Checking your sign-in was interrupted. Please try again.").detail(e))??;
            match self.session(&id).await? {
                Some(fresh) => row = fresh,
                None => return Ok(None),
            }
        }
        let role = text(&row, "role");
        Ok(Some(User { id: text(&row, "id"), email: text(&row, "email"), name: text(&row, "name"), admin: role == "admin", editor: can_edit(&role), csrf: text(&row, "csrf") }))
    }

    async fn key_user(&self, headers: &HeaderMap) -> Res<Option<User>> {
        let Some(key) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) else {
            return Ok(None);
        };
        let row = self
            .db()
            .row(
                "SELECT k.id AS kid, k.access, u.id, u.email, u.name, u.role FROM api_keys k JOIN users u ON u.id = k.user_id WHERE k.hash = ? AND k.expires > ? AND u.confirmed > ?",
                vals![hash(key), now(), now() - KEY_OWNER_LIMIT],
            )
            .await?;
        let Some(row) = row else { return Ok(None) };
        self.db().run("UPDATE api_keys SET used = ? WHERE id = ?", vals![now(), text(&row, "kid")]).await?;
        // Both must hold, so a full key is cut down at once if its owner stops being an administrator.
        let admin = text(&row, "role") == "admin" && text(&row, "access") == "full";
        Ok(Some(User { id: text(&row, "id"), email: text(&row, "email"), name: text(&row, "name"), admin, editor: can_edit(&text(&row, "role")), csrf: String::new() }))
    }

    /// The `__Host-` prefix makes browsers refuse the cookie unless it is secure and bound to this exact host.
    fn session_cookie(&self) -> &'static str {
        if self.cfg.https() { "__Host-session" } else { "session" }
    }
    fn login_cookie(&self) -> &'static str {
        if self.cfg.https() { "__Host-login" } else { "login" }
    }
    fn set_cookie(&self, name: &str, value: &str, age: i64) -> (header::HeaderName, String) {
        let secure = if self.cfg.https() { "; Secure" } else { "" };
        (header::SET_COOKIE, format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{secure}"))
    }

    /// Origin of the provider's sign-out page, which the content security policy must allow.
    pub fn provider_origin(&self) -> Option<String> {
        url::Url::parse(&self.cfg.oidc.issuer).ok().map(|u| u.origin().ascii_serialization())
    }

    async fn start_session(&self, user_id: &str, ident: &str, sid: &str, tokens: &Tokens) -> Res<(header::HeaderName, String)> {
        let cookie = token();
        let sealed = self.vault.seal("session", &serde_json::to_string(tokens).unwrap_or_default());
        self.db().run("DELETE FROM sessions WHERE expires < ?", vals![now()]).await?;
        self.db()
            .run(
                "INSERT INTO sessions (id, user_id, ident, sid, csrf, tokens, checked, expires) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                vals![hash(&cookie), user_id, ident, sid, token(), sealed, now(), now() + SESSION_LIFE],
            )
            .await?;
        Ok(self.set_cookie(self.session_cookie(), &cookie, SESSION_LIFE))
    }
}

/// Whether it's time to ask the provider about a session again.
fn due(session: &AnyRow) -> bool {
    now() - int(session, "checked") > RECHECK && !cfg!(feature = "dev-login")
}

fn can_edit(role: &str) -> bool {
    matches!(role, "admin" | "editor")
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.to_string())
}

/// Only paths on this site, so a crafted link cannot bounce someone elsewhere after sign-in.
pub fn safe_next(next: &str) -> &str {
    let ok = next.starts_with('/') && !next.starts_with("//") && !next.contains(['\\', '\r', '\n', '\t']);
    if ok { next } else { "/" }
}

// ---- Who is making the request ----

impl FromRequestParts<Arc<App>> for User {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Response> {
        match app.session_user(&parts.headers).await {
            Ok(Some(u)) => app.allow(&u.id).map(|_| u).map_err(IntoResponse::into_response),
            Ok(None) => {
                // A lost form cannot be replayed after sign-in, so only page loads come back to where they were.
                let next = if parts.method == "GET" { parts.uri.path_and_query().map_or("/", |p| p.as_str()) } else { "/" };
                let q: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
                Err(Redirect::to(&format!("/login?next={q}")).into_response())
            }
            Err(e) => Err(e.into_response()),
        }
    }
}

/// Whoever is looking at Browse, signed in or not. While Browse is closed to the public, only people signed in.
pub struct Visitor(pub Option<User>);

impl FromRequestParts<Arc<App>> for Visitor {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Response> {
        let signed_in = app.session_user(&parts.headers).await.map_err(IntoResponse::into_response)?.is_some();
        let open = app.setting("browse_public").await.map_err(IntoResponse::into_response)?.as_deref() != Some("no");
        if open && !signed_in { Ok(Visitor(None)) } else { User::from_request_parts(parts, app).await.map(|u| Visitor(Some(u))) }
    }
}

pub struct Admin(pub User);

impl FromRequestParts<Arc<App>> for Admin {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Response> {
        let u = User::from_request_parts(parts, app).await?;
        if u.admin { Ok(Admin(u)) } else { Err(Fail::new(403, "Only administrators can open this page.").into_response()) }
    }
}

/// Someone signed in who may change things.
pub struct Editor(pub User);

impl FromRequestParts<Arc<App>> for Editor {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Response> {
        let u = User::from_request_parts(parts, app).await?;
        if u.editor { Ok(Editor(u)) } else { Err(Fail::new(403, "Only editors and administrators can open this page.").into_response()) }
    }
}

/// Someone calling the JSON API with a key. Cookies are ignored there on purpose: a browser sends
/// cookies on its own, which would let other sites make requests in the person's name.
pub struct KeyUser(pub User);

impl FromRequestParts<Arc<App>> for KeyUser {
    type Rejection = crate::api::ApiFail;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Self::Rejection> {
        let u = app.key_user(&parts.headers).await?.ok_or_else(|| Fail::new(401, "A valid API key is required."))?;
        app.allow(&u.id)?;
        if parts.method != "GET" && !u.editor {
            return Err(only_editors().into());
        }
        Ok(KeyUser(u))
    }
}

/// A key made with full access, whose owner is an administrator.
pub struct FullKey(pub User);

impl FromRequestParts<Arc<App>> for FullKey {
    type Rejection = crate::api::ApiFail;
    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Self::Rejection> {
        let KeyUser(u) = KeyUser::from_request_parts(parts, app).await?;
        if u.admin { Ok(FullKey(u)) } else { Err(Fail::new(403, "This needs an API key with full access, owned by an administrator.").into()) }
    }
}

/// Fields of a submitted form. Building one proves the request came from this site's own page,
/// so a handler cannot receive form data without that check having passed.
pub struct Fields(pub Vec<(String, String)>);

impl Fields {
    pub fn get(&self, name: &str) -> &str {
        self.0.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v.trim())
    }
}

pub fn check_csrf(app: &App, headers: &HeaderMap, user: &User, sent: &str) -> Res<()> {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let expected = app.cfg.app_url.origin().ascii_serialization();
    if origin.is_some_and(|o| o != expected) {
        // Another site gets this far too, so nothing is done. The hint is for someone who opened the app at a second address of its own.
        return Err(Fail::new(403, format!("Changes only work when the app is open at {expected}. Open it there and try again.")));
    }
    if user.csrf.is_empty() || !same(&user.csrf, sent) {
        return Err(Fail::new(403, "This page has expired. Go back, reload it and try again."));
    }
    Ok(())
}

pub fn only_editors() -> Fail {
    Fail::new(403, "Only editors and administrators can change things.")
}

/// A form from this site's own page, whoever sent it.
pub struct Posted {
    pub user: User,
    pub form: Fields,
    /// The picture sent along, or nothing.
    pub file: Bytes,
}

/// Reads a form with a picture in it, which browsers send in another way.
async fn with_file(req: Request, app: &Arc<App>) -> Result<(Vec<(String, String)>, Bytes), Response> {
    let broken = |e: MultipartError| Fail::bad("The upload was too large or incomplete. The limit is 3 MB.").detail(e).into_response();
    let mut form = Multipart::from_request(req, app).await.map_err(IntoResponse::into_response)?;
    let (mut list, mut file) = (vec![], Bytes::new());
    while let Some(part) = form.next_field().await.map_err(broken)? {
        let name = part.name().unwrap_or_default().to_string();
        let bytes = part.bytes().await.map_err(broken)?;
        if name == "file" {
            file = bytes;
        } else {
            list.push((name, String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    Ok((list, file))
}

impl FromRequest<Arc<App>> for Posted {
    type Rejection = Response;
    async fn from_request(req: Request, app: &Arc<App>) -> Result<Self, Response> {
        let (mut parts, body) = req.into_parts();
        let user = User::from_request_parts(&mut parts, app).await?;
        let headers = parts.headers.clone();
        let req = Request::from_parts(parts, body);
        let (list, file) = if headers.get(header::CONTENT_TYPE).is_some_and(|t| t.as_bytes().starts_with(b"multipart/form-data")) {
            with_file(req, app).await?
        } else {
            let Form(list) = Form::from_request(req, app).await.map_err(IntoResponse::into_response)?;
            (list, Bytes::new())
        };
        let form = Fields(list);
        check_csrf(app, &headers, &user, form.get("csrf")).map_err(IntoResponse::into_response)?;
        Ok(Posted { user, form, file })
    }
}

/// A form that changes something, so it must come from someone allowed to.
pub struct Submitted {
    pub user: User,
    pub form: Fields,
    pub file: Bytes,
}

impl FromRequest<Arc<App>> for Submitted {
    type Rejection = Response;
    async fn from_request(req: Request, app: &Arc<App>) -> Result<Self, Response> {
        let Posted { user, form, file } = Posted::from_request(req, app).await?;
        if user.editor { Ok(Submitted { user, form, file }) } else { Err(only_editors().into_response()) }
    }
}

impl Submitted {
    pub fn admin(self) -> Res<Self> {
        if self.user.admin { Ok(self) } else { Err(Fail::new(403, "Only administrators can do this.")) }
    }
}

// ---- Routes ----

#[derive(Deserialize)]
pub struct Next {
    #[serde(default)]
    next: String,
}

pub async fn login_page(State(app): State<Arc<App>>, Query(q): Query<Next>, headers: HeaderMap) -> Res<Response> {
    if app.session_user(&headers).await?.is_some() {
        return Ok(Redirect::to(safe_next(&q.next)).into_response());
    }
    Ok(pages::login(safe_next(&q.next)).into_response())
}

pub async fn start(State(app): State<Arc<App>>, Query(q): Query<Next>) -> Res<Response> {
    let next = safe_next(&q.next).to_string();
    #[cfg(feature = "dev-login")]
    {
        let row = app.db().row("SELECT id, ident FROM users WHERE role = 'admin'", &[]).await?.ok_or_else(|| Fail::bad("Set ADMIN_EMAILS first."))?;
        app.db().run("UPDATE users SET confirmed = ? WHERE id = ?", vals![now(), text(&row, "id")]).await?;
        let cookie = app.start_session(&text(&row, "id"), &text(&row, "ident"), "", &Tokens::default()).await?;
        return Ok(([cookie], Redirect::to(&next)).into_response());
    }
    #[allow(unreachable_code)]
    let p = app.provider().await?;
    let login = PendingLogin { state: token(), nonce: token(), verifier: token(), next, expires: now() + LOGIN_LIFE };
    let mut scope = "openid email profile".to_string();
    // Without this, some providers give tokens that cannot be renewed, which would interrupt long edits.
    if p.meta.scopes_supported.iter().any(|s| s == "offline_access") {
        scope.push_str(" offline_access");
    }
    let mut url = url::Url::parse(&p.meta.authorization_endpoint).map_err(login_failed)?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &app.cfg.oidc.client_id),
        ("redirect_uri", &app.cfg.link("/auth/callback")),
        ("scope", &scope),
        ("state", &login.state),
        ("nonce", &login.nonce),
        ("code_challenge", &crypto::pkce_challenge(&login.verifier)),
        ("code_challenge_method", "S256"),
    ]);
    // Kept in a sealed cookie, so abandoned sign-ins leave nothing behind on the server.
    let sealed = app.vault.seal("login", &serde_json::to_string(&login).unwrap_or_default());
    Ok(([app.set_cookie(app.login_cookie(), &sealed, LOGIN_LIFE)], Redirect::to(url.as_str())).into_response())
}

#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn callback(State(app): State<Arc<App>>, Query(q): Query<Callback>, headers: HeaderMap) -> Res<Response> {
    let login: PendingLogin = cookie(&headers, app.login_cookie())
        .and_then(|c| app.vault.open("login", &c))
        .and_then(|c| serde_json::from_str(&c).ok())
        .filter(|l: &PendingLogin| l.expires > now())
        .ok_or_else(|| login_failed("no sign-in in progress"))?;
    if !same(&login.state, q.state.as_deref().unwrap_or_default()) {
        return Err(login_failed("state does not match"));
    }
    if let Some(e) = q.error {
        return Err(login_failed(format!("provider answered {e:?}")));
    }
    let p = app.provider().await?;
    let reply = app
        .ask_for_tokens(
            &p.meta,
            &[
                ("grant_type", "authorization_code"),
                ("code", q.code.as_deref().unwrap_or_default()),
                ("redirect_uri", &app.cfg.link("/auth/callback")),
                ("code_verifier", &login.verifier),
            ],
        )
        .await?
        .ok_or_else(|| login_failed("code refused"))?;
    let id_token = reply.id_token.ok_or_else(|| login_failed("no ID token"))?;
    let mut claims = app.verify(&id_token, true).await?;
    if !same(claims["nonce"].as_str().unwrap_or_default(), &login.nonce) {
        return Err(login_failed("nonce does not match"));
    }
    let sub = claims["sub"].as_str().unwrap_or_default().to_string();
    let sid = claims["sid"].as_str().map(hash).unwrap_or_default();
    let ident = identity(&p.meta.issuer, &sub);

    // Some providers put the email only in userinfo, which counts only if it is about the same person.
    if claims["email"].is_null()
        && let Some(url) = &p.meta.userinfo_endpoint
    {
        let info: Value =
            app.http.get(url).bearer_auth(&reply.access_token).send().await.and_then(|r| r.error_for_status()).map_err(provider_down)?.json().await.map_err(provider_down)?;
        if info["sub"].as_str() == Some(&sub) {
            claims = info;
        }
    }
    let email = claims["email"].as_str().unwrap_or_default().to_lowercase();
    let verified = claims["email_verified"] == true || claims["email_verified"] == "true" || app.cfg.oidc.trust_email;

    let db = app.db();
    let mut found = db.row("SELECT id FROM users WHERE ident = ?", vals![&ident]).await?;
    if found.is_none() && !email.is_empty() {
        // First sign-in: the email picks the invitation. From then on only the provider's permanent
        // ID counts, so someone who later takes over the address does not inherit the account.
        let invited = db.row("SELECT id, email FROM users WHERE email = ? AND ident = ?", vals![&email, format!("new:{email}")]).await?;
        // MySQL takes “josé@…” and “jose@…” for the same text, and those are two people.
        if let Some(row) = invited.filter(|r| text(r, "email") == email) {
            if !verified {
                return Err(
                    Fail::new(403, "Your sign-in provider has not verified your email address. Verify it there, or ask an administrator.").detail("email_verified is not true")
                );
            }
            db.run("UPDATE users SET ident = ? WHERE id = ?", vals![&ident, text(&row, "id")]).await?;
            found = Some(row);
        }
    }
    let Some(row) = found else {
        return Err(Fail::new(403, "You're signed in, but you haven't been added to this app. Ask an administrator to add your email address.").detail("person is not on the list"));
    };
    let user_id = text(&row, "id");
    let name: String = claims["name"].as_str().or(claims["preferred_username"].as_str()).unwrap_or(&email).chars().take(100).collect();
    db.run("UPDATE users SET name = ?, confirmed = ? WHERE id = ?", vals![&name, now(), &user_id]).await?;
    let tokens = Tokens { access: reply.access_token, refresh: reply.refresh_token, id: id_token };
    let session = app.start_session(&user_id, &ident, &sid, &tokens).await?;
    app.record(&name, "Signed in").await;
    let mut r = Redirect::to(safe_next(&login.next)).into_response();
    for (k, v) in [session, app.set_cookie(app.login_cookie(), "", 0)] {
        r.headers_mut().append(k, v.parse().map_err(login_failed)?);
    }
    Ok(r)
}

pub async fn logout(State(app): State<Arc<App>>, headers: HeaderMap, _s: Posted) -> Res<Response> {
    let mut to = "/login".to_string();
    if let Some(c) = cookie(&headers, app.session_cookie()) {
        let id = hash(&c);
        let row = app.db().row("SELECT tokens FROM sessions WHERE id = ?", vals![&id]).await?;
        app.db().run("DELETE FROM sessions WHERE id = ?", vals![&id]).await?;
        let tokens: Option<Tokens> = row.and_then(|r| app.vault.open("session", &text(&r, "tokens"))).and_then(|t| serde_json::from_str(&t).ok());
        if let (Some(t), Ok(p)) = (tokens.filter(|t| !t.id.is_empty()), app.provider().await)
            && let Some(mut url) = p.meta.end_session_endpoint.as_deref().and_then(|u| url::Url::parse(u).ok())
        {
            url.query_pairs_mut().extend_pairs([("id_token_hint", t.id.as_str()), ("post_logout_redirect_uri", &app.cfg.link("/login"))]);
            to = url.into();
        }
    }
    Ok(([app.set_cookie(app.session_cookie(), "", 0)], Redirect::to(&to)).into_response())
}

#[derive(Deserialize)]
pub struct LogoutNotice {
    logout_token: String,
}

/// The provider calls this directly when a person's access ends. The signed token is the proof,
/// so no cookie or CSRF token is involved.
pub async fn backchannel_logout(State(app): State<Arc<App>>, Form(f): Form<LogoutNotice>) -> Response {
    let outcome = async {
        let c = app.verify(&f.logout_token, false).await?;
        let recent = c["iat"].as_f64().is_some_and(|t| (now() as f64 - t).abs() < 600.0);
        let is_logout = c["events"]["http://schemas.openid.net/event/backchannel-logout"].is_object();
        // The nonce rule stops an ordinary ID token from being passed off as a logout notice.
        if !recent || !is_logout || !c["nonce"].is_null() {
            return Err(login_failed("not a valid logout notice"));
        }
        let issuer = c["iss"].as_str().unwrap_or_default();
        let ended = match (c["sid"].as_str(), c["sub"].as_str()) {
            (Some(sid), Some(sub)) => app.db().run("DELETE FROM sessions WHERE sid = ? AND ident = ?", vals![hash(sid), identity(issuer, sub)]).await?,
            (Some(sid), None) => app.db().run("DELETE FROM sessions WHERE sid = ?", vals![hash(sid)]).await?,
            (None, Some(sub)) => app.db().run("DELETE FROM sessions WHERE ident = ?", vals![identity(issuer, sub)]).await?,
            _ => return Err(login_failed("logout notice names nobody")),
        };
        tracing::info!(ended, "the provider ended sessions");
        Ok(())
    };
    let no_store = [(header::CACHE_CONTROL, "no-store")];
    match outcome.await {
        Ok(()) => (StatusCode::OK, no_store, Bytes::new()).into_response(),
        Err(e) => {
            e.log();
            (StatusCode::BAD_REQUEST, no_store, Bytes::from_static(b"{\"error\":\"invalid_request\"}")).into_response()
        }
    }
}

// ---- Per-person request limit ----

impl App {
    /// Protects the shared Notion and TMDB allowances from a runaway script or a stolen session.
    pub fn allow(&self, who: &str) -> Res<()> {
        self.allow_up_to(who, 240)
    }

    /// The same with another limit for a minute.
    pub fn allow_up_to(&self, who: &str, most: u32) -> Res<()> {
        let mut map = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let minute = now() / 60;
        map.retain(|_, (m, _)| *m == minute);
        let n = &mut map.entry(who.to_string()).or_insert((minute, 0)).1;
        *n += 1;
        if *n > most { Err(Fail::busy(60 - now().rem_euclid(60) as u64, "Too many requests. Wait a minute and try again.")) } else { Ok(()) }
    }
}

pub fn client(https_only: bool) -> reqwest::Client {
    client_settings(https_only).build().expect("the HTTP client settings are valid")
}

/// What every request the app makes has in common.
pub fn client_settings(https_only: bool) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent("showtracker/0.1")
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(8))
        // Following redirects could carry credentials to an address nobody configured.
        .redirect(reqwest::redirect::Policy::none())
        .https_only(https_only)
        .pool_idle_timeout(Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_stays_on_this_site() {
        for bad in ["https://evil.test", "//evil.test", "/\\evil.test", "/\t/evil.test", "", "javascript:alert(1)"] {
            assert_eq!(safe_next(bad), "/", "{bad}");
        }
        assert_eq!(safe_next("/add/tv/1?x=2"), "/add/tv/1?x=2");
    }
}
