mod activity;
mod admin;
mod api;
mod auth;
mod blocks;
mod board;
mod brand;
mod config;
mod crypto;
mod dates;
mod db;
mod draw;
mod edit;
mod error;
mod hooks;
mod import;
mod invite;
mod layout;
mod logos;
mod model;
mod notion;
mod outgoing;
mod pages;
mod paint;
mod pictures;
mod preview;
mod refresh;
mod requests;
mod run;
mod store;
mod suggest;
mod sync;
mod tmdb;
mod tracker;
mod view;
mod year;

use auth::now;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use config::Config;
use crypto::Vault;
use db::{Db, text};
use error::{Fail, Res};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex as SyncMutex, RwLock, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify, Semaphore};

/// Attached to a response whose page shows things from other sites, which the browser otherwise refuses.
#[derive(Clone, Default)]
pub struct Outside {
    /// Origins that pictures may come from, besides TMDB.
    pub images: String,
    /// Whether the page may hold YouTube and Vimeo players.
    pub players: bool,
}

/// Name, ID and image address of a custom emoji in the Notion workspace.
type Emoji = (String, String, String);

pub struct App {
    pub cfg: Config,
    pub vault: Vault,
    pub http: reqwest::Client,
    db: RwLock<Db>,
    provider: Mutex<Option<auth::Provider>>,
    rechecking: Mutex<()>,
    inviting: Mutex<()>,
    rows: Mutex<HashMap<String, board::Sheet>>,
    layouts: Mutex<HashMap<String, Arc<board::Layout>>>,
    /// What is written on title pages in Notion, for visitors.
    pages: Mutex<board::Pages>,
    /// Turns for building pages for visitors.
    visiting: Semaphore,
    /// Memory for pictures on their way to browsers.
    showing: Arc<Semaphore>,
    /// Held from reading titles or views until they are saved, so that of two changes at the same moment neither undoes the other.
    editing: Mutex<()>,
    /// The same for dropdown choices, which are also added while a title is being saved.
    choices: Mutex<()>,
    /// The same for the queue of requests.
    asking: Mutex<()>,
    /// Rung when a request comes in, so that what it left out is looked up.
    asked: Notify,
    /// Rung when there is something for outgoing webhooks to send.
    told: Notify,
    /// Cards drawn for other apps.
    cards: Mutex<preview::Kept>,
    emoji: Mutex<Option<(Instant, Vec<Emoji>)>>,
    usage: SyncMutex<HashMap<String, (i64, u32)>>,
    /// Reaches picture storage, which may be on the same private network and so not use https.
    pub storage_http: reqwest::Client,
    /// For addresses that people entered, such as those of pictures and webhooks, and so reaches nothing but the open internet.
    pub outside_http: reqwest::Client,
    /// Whether titles live in this app rather than in Notion.
    own: AtomicBool,
    import: SyncMutex<import::Progress>,
    /// What the app knows about keeping Notion in step.
    sync: SyncMutex<sync::State>,
    syncing: Mutex<()>,
    /// Rung whenever a title is saved here.
    changed: Notify,
    /// Rung when someone wants Notion read now.
    look_now: Notify,
}

impl App {
    /// A cheap handle. Taking a copy lets an administrator switch databases while requests run.
    pub fn db(&self) -> Db {
        self.db.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn use_db(&self, db: Db) {
        *self.db.write().unwrap_or_else(|e| e.into_inner()) = db;
    }

    /// The value set in the environment, if any. It wins over one saved in the app, so a deployment can pin it.
    pub fn pinned(&self, name: &str) -> Option<String> {
        match name {
            "notion_token" => self.cfg.notion_token.clone(),
            "tmdb_key" => self.cfg.tmdb_key.clone(),
            _ => None,
        }
    }

    pub async fn setting(&self, name: &'static str) -> Res<Option<String>> {
        if let Some(v) = self.pinned(name) {
            return Ok(Some(v));
        }
        let r = self.db().row("SELECT value FROM settings WHERE name = ?", vals![name]).await?;
        Ok(r.and_then(|r| self.vault.open(name, &text(&r, "value"))))
    }

    pub async fn save_setting(&self, name: &'static str, value: &str) -> Res<()> {
        self.db().put("UPDATE settings SET value = ? WHERE name = ?", "INSERT INTO settings (value, name) VALUES (?, ?)", vals![self.vault.seal(name, value), name]).await
    }

    /// The log is a convenience, so failing to write it never fails the action itself.
    pub async fn record(&self, who: &str, what: &str) {
        self.record_changes(who, what, &[]).await;
    }

    /// Also keeps the values, so it can be seen later what was there before.
    pub async fn record_changes(&self, who: &str, what: &str, changes: &[activity::Change]) {
        let db = self.db();
        let (id, when) = (crypto::id(), now());
        let _ = db.run("DELETE FROM activity WHERE happened < ?", vals![when - 180 * 86400]).await;
        let _ = db.run("DELETE FROM activity_changes WHERE happened < ?", vals![when - 180 * 86400]).await;
        let saved = async {
            if !changes.is_empty() {
                let data = db::json(changes);
                db.run("INSERT INTO activity_changes (id, happened, data) VALUES (?, ?, ?)", vals![&id, when, data]).await?;
            }
            db.run("INSERT INTO activity (id, happened, who, what) VALUES (?, ?, ?, ?)", vals![&id, when, who, what]).await
        };
        if let Err(e) = saved.await {
            e.log();
        }
    }
}

async fn headers(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let mut r = next.run(req).await;
    let Outside { images, players } = r.extensions().get::<Outside>().cloned().unwrap_or_default();
    let players = if players { "frame-src https://www.youtube-nocookie.com https://player.vimeo.com; " } else { "" };
    let h = r.headers_mut();
    // Only the app's own two script files can run. Script written into a page never does, even if markup were somehow injected.
    // form-action includes the provider because signing out ends on its page.
    let provider = app.provider_origin().unwrap_or_default();
    let csp = format!(
        "default-src 'none'; script-src 'self'; connect-src 'self'; style-src 'self'; img-src 'self' data: https://image.tmdb.org {images}; {players}form-action 'self' {provider}; base-uri 'none'; frame-ancestors 'none'"
    );
    // A page without a policy would be open to everything, so if this one can't be sent, nothing is allowed.
    h.insert(header::CONTENT_SECURITY_POLICY, csp.parse().unwrap_or(HeaderValue::from_static("default-src 'none'")));
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "same-origin"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    if app.cfg.https() {
        h.insert(header::STRICT_TRANSPORT_SECURITY, HeaderValue::from_static("max-age=31536000"));
    }
    h.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    r
}

/// Lets a change run to its end even if whoever asked for it closes the page meanwhile, so that nothing is left half done.
async fn finished(req: Request, next: Next) -> Response {
    if req.method().is_safe() {
        return next.run(req).await;
    }
    tokio::spawn(next.run(req)).await.unwrap_or_else(|e| Fail::new(500, "The change was interrupted. Check whether it was saved before trying again.").detail(e).into_response())
}

fn router(app: Arc<App>) -> Router {
    let (api, doc) = api::router();
    // Written out once, because anyone may ask for it as often as they like.
    let doc = Bytes::from(serde_json::to_vec(&doc).unwrap_or_default());
    Router::new()
        .route("/", get(board::show))
        .route("/add", get(pages::home))
        .route("/add/by-hand", get(pages::by_hand))
        .route("/add/{kind}/{id}", get(pages::choose))
        .route("/add/{kind}/{id}/other", get(pages::other_season))
        .route("/add/{kind}/{id}/{season}", get(pages::choose_season))
        .route("/review", post(pages::review))
        .route("/preview", post(pages::preview))
        .route("/save", post(pages::save))
        .route("/undo", post(pages::undo))
        .route("/logo/{platform}", get(pages::logo))
        .route("/tracker", get(board::show))
        .route("/picture/{id}", get(pictures::show))
        .route("/card/{id}/{file}", get(preview::show))
        .route("/updates", get(refresh::updates).post(refresh::decide))
        .route("/requests", get(requests::show).post(requests::change))
        .route("/suggest", get(suggest::search).post(suggest::send))
        .route("/suggest/{kind}/{id}", get(suggest::choose))
        .route("/title/{id}", get(board::title).post(board::remove))
        .route("/title/{id}/details", get(board::details))
        .route("/title/{id}/edit", post(edit::save))
        .route("/title/{id}/refresh", post(refresh::check))
        .route("/admin/titles", get(import::show).post(import::change))
        .route("/admin/trash", get(admin::trash).post(admin::change_trash))
        .route("/admin/layout", get(layout::views).post(layout::change_views))
        .route("/admin/layout/page", get(layout::title_page).post(layout::change_page))
        .route("/admin/layout/page/preview", post(layout::preview_page))
        .route("/admin/layout/fields", get(layout::fields).post(layout::change_field))
        .route("/admin/layout/view/{id}", get(layout::view).post(layout::change_view))
        .route("/admin/layout/view/{id}/preview", post(layout::preview_view))
        .route("/admin/people", get(admin::people).post(admin::change_people))
        .route("/admin/trackers", get(admin::trackers).post(admin::change_trackers))
        .route("/admin/trackers/new/{year}", get(year::page).post(year::change))
        .route("/admin/logos", get(admin::logos).post(admin::change_logo))
        .route("/admin/logos/fetch", post(admin::fetch_logos))
        .route("/admin/keys", get(admin::keys).post(admin::change_keys))
        .route("/admin/webhooks", get(hooks::show).post(hooks::change))
        .route("/admin/settings", get(admin::settings).post(admin::change_settings))
        .route("/admin/branding", get(brand::show).post(brand::change))
        .route("/admin/branding/theme.css", get(brand::preview))
        .route("/admin/activity", get(activity::activity))
        .route("/login", get(auth::login_page))
        .route("/logout", post(auth::logout))
        .route("/auth/start", get(auth::start))
        .route("/auth/callback", get(auth::callback))
        .route("/auth/backchannel-logout", post(auth::backchannel_logout).layer(DefaultBodyLimit::max(auth::NOTICE_SIZE)))
        .route("/assets/{file}", get(pages::asset))
        .route("/health", get(|| async { "ok" }))
        .route("/api/openapi.json", get(move || async move { ([(header::CONTENT_TYPE, "application/json")], doc) }))
        .merge(api)
        .fallback(|| async { Fail::new(404, "There's nothing at this address.") })
        .layer(middleware::from_fn(finished))
        .layer(middleware::from_fn(layout::explained))
        .layer(DefaultBodyLimit::max(3 << 20))
        .layer(middleware::from_fn_with_state(app.clone(), headers))
        .with_state(app)
}

/// The image has no shell or curl, so the binary checks itself for Docker's health check.
async fn health() -> bool {
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let r = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/health")).timeout(Duration::from_secs(3)).send().await;
    r.is_ok_and(|r| r.status().is_success())
}

async fn open_database(cfg: &Config, vault: &Vault) -> Result<Db, String> {
    let say = |e: Fail| format!("{} ({})", e.message, e.detail);
    if let Some(url) = &cfg.database_url {
        return Db::connect(url).await.map_err(say);
    }
    let chosen = match std::fs::read_to_string(admin::pointer(&cfg.data_dir)) {
        Ok(sealed) => Some(vault.open("database", sealed.trim()).ok_or("The saved database address can't be decrypted. Was APP_KEY changed?")?),
        Err(_) => None,
    };
    Db::connect(&chosen.unwrap_or_else(|| format!("sqlite://{}/app.db?mode=rwc", cfg.data_dir))).await.map_err(say)
}

async fn run() -> Result<(), String> {
    let cfg = Config::load()?;
    let vault = Vault::new(&cfg.app_key);
    let db = open_database(&cfg, &vault).await?;
    for email in &cfg.admin_emails {
        // Only fills in missing people, so a role changed in the app is not undone by a restart.
        if db.row("SELECT id FROM users WHERE email = ?", vals![email]).await.map_err(|e| e.detail)?.is_none() {
            admin::add_person(&db, email, true).await.map_err(|e| e.detail)?;
        }
    }
    let https = cfg.https();
    let port = cfg.port;
    let app = Arc::new(App {
        http: auth::client(https),
        cfg,
        vault,
        db: RwLock::new(db),
        provider: Default::default(),
        rechecking: Default::default(),
        inviting: Default::default(),
        rows: Default::default(),
        layouts: Default::default(),
        pages: Default::default(),
        visiting: Semaphore::new(board::VISITORS as usize),
        showing: Arc::new(Semaphore::new(pictures::ROOM as usize)),
        editing: Default::default(),
        choices: Default::default(),
        asking: Default::default(),
        asked: Default::default(),
        told: Default::default(),
        cards: Default::default(),
        emoji: Default::default(),
        usage: Default::default(),
        storage_http: auth::client(false),
        outside_http: pictures::outside_client(https),
        own: Default::default(),
        import: Default::default(),
        sync: Default::default(),
        syncing: Default::default(),
        changed: Default::default(),
        look_now: Default::default(),
    });
    let say = |e: Fail| format!("{} ({})", e.message, e.detail);
    app.find_titles().await.map_err(say)?;
    app.load_brand().await.map_err(say)?;
    app.load_suggesting().await.map_err(say)?;
    app.load_week_start().await.map_err(say)?;
    app.gather_logos().await.unwrap_or_else(|f| f.log());
    tokio::spawn(refresh::keep_up(app.clone()));
    tokio::spawn(sync::keep_in_step(app.clone()));
    tokio::spawn(requests::keep_up(app.clone()));
    tokio::spawn(outgoing::keep_up(app.clone()));
    if cfg!(feature = "dev-login") {
        tracing::warn!("DEVELOPMENT BUILD: anyone who can reach this app is signed in as an administrator");
    }
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| format!("port {port}: {e}"))?;
    tracing::info!(port, engine = app.db().engine, "ready");
    axum::serve(listener, router(app).into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signals are available");
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        })
        .await
        .map_err(|e| e.to_string())
}

// One thread is plenty for a handful of people, and keeps memory low.
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("health") {
        return if health().await { 0 } else { 1 }.into();
    }
    sqlx::any::install_default_drivers();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into()))
        .with_target(false)
        .with_ansi(false)
        .init();
    match run().await {
        Ok(()) => 0.into(),
        Err(e) => {
            tracing::error!("could not start: {e}");
            1.into()
        }
    }
}
