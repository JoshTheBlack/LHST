//! JSON API for scripts and agents. The OpenAPI description is generated from these functions, so
//! it cannot drift from what the server does. Administration is deliberately left out: a leaked
//! key must not be able to add people or change secrets.

use crate::{
    App,
    auth::KeyUser,
    error::Fail,
    notion::Row,
    tmdb::{Hit, Kind, Season},
    tracker::{Added, Draft, NewEntry, Tracker},
};
use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::{
    IntoParams, Modify, OpenApi, ToSchema,
    openapi::security::{Http, HttpAuthScheme, SecurityScheme},
};
use utoipa_axum::{router::OpenApiRouter, routes};

#[derive(Serialize, ToSchema)]
pub struct Problem {
    error: String,
}

pub struct ApiFail(Fail);

impl From<Fail> for ApiFail {
    fn from(f: Fail) -> Self {
        Self(f)
    }
}
impl From<JsonRejection> for ApiFail {
    fn from(r: JsonRejection) -> Self {
        Self(Fail::new(r.status().as_u16(), r.body_text()))
    }
}
impl From<QueryRejection> for ApiFail {
    fn from(r: QueryRejection) -> Self {
        Self(Fail::new(r.status().as_u16(), r.body_text()))
    }
}
impl IntoResponse for ApiFail {
    fn into_response(self) -> Response {
        self.0.log();
        (self.0.status, Json(Problem { error: self.0.message })).into_response()
    }
}

type Reply<T> = Result<Json<T>, ApiFail>;
type AppState = State<Arc<App>>;
type Q<T> = Result<Query<T>, QueryRejection>;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Lorehounds Show Tracker",
        description = "Search TMDB, get suggested tracker values, and add shows and movies to the Notion tracker. Send an API key as `Authorization: Bearer <key>`."
    ),
    security(("key" = [])),
    modifiers(&KeyScheme)
)]
struct Doc;

struct KeyScheme;
impl Modify for KeyScheme {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        api.components.get_or_insert_with(Default::default).add_security_scheme("key", SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)));
    }
}

pub fn router() -> (axum::Router<Arc<App>>, utoipa::openapi::OpenApi) {
    OpenApiRouter::with_openapi(Doc::openapi())
        .routes(routes!(me))
        .routes(routes!(trackers))
        .routes(routes!(search))
        .routes(routes!(seasons))
        .routes(routes!(draft))
        .routes(routes!(rows, add))
        .routes(routes!(undo))
        .split_for_parts()
}

#[derive(Serialize, ToSchema)]
pub struct Me {
    name: String,
    admin: bool,
    version: &'static str,
    /// Storage engine in use.
    database: &'static str,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchQuery {
    q: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TrackerQuery {
    /// Tracker ID. Leave out to use the main tracker.
    tracker: Option<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DraftQuery {
    kind: Kind,
    tmdb_id: u64,
    /// Required for shows.
    season: Option<u32>,
    /// Tracker ID. Leave out to choose by start date.
    tracker: Option<String>,
}

/// Who this key belongs to, and what it is talking to.
#[utoipa::path(get, path = "/api/v1/me", responses((status = 200, body = Me), (status = 401, body = Problem)))]
async fn me(State(app): AppState, KeyUser(u): KeyUser) -> Reply<Me> {
    Ok(Json(Me { name: u.name, admin: u.admin, version: env!("CARGO_PKG_VERSION"), database: app.db().engine }))
}

/// Connected Notion trackers.
#[utoipa::path(get, path = "/api/v1/trackers", responses((status = 200, body = Vec<Tracker>), (status = 401, body = Problem)))]
async fn trackers(State(app): AppState, _u: KeyUser) -> Reply<Vec<Tracker>> {
    Ok(Json(app.trackers().await?))
}

/// Search TMDB for shows and movies.
#[utoipa::path(get, path = "/api/v1/search", params(SearchQuery), responses((status = 200, body = Vec<Hit>), (status = 401, body = Problem)))]
async fn search(State(app): AppState, _u: KeyUser, q: Q<SearchQuery>) -> Reply<Vec<Hit>> {
    let Query(q) = q?;
    let mut hits = app.search(&q.q).await?;
    app.mark_added(&mut hits).await?;
    Ok(Json(hits))
}

/// Seasons of a show, and whether each is already in the tracker.
#[utoipa::path(
    get, path = "/api/v1/shows/{tmdb_id}/seasons",
    params(("tmdb_id" = u64, Path)),
    responses((status = 200, body = Vec<Season>), (status = 404, body = Problem))
)]
async fn seasons(State(app): AppState, _u: KeyUser, Path(tmdb_id): Path<u64>) -> Reply<Vec<Season>> {
    let d = app.title(Kind::Tv, tmdb_id).await?;
    Ok(Json(app.seasons(&d).await?))
}

/// Suggested values for a title, plus the tracker's fields and their allowed options. Nothing is saved.
#[utoipa::path(get, path = "/api/v1/draft", params(DraftQuery), responses((status = 200, body = Draft), (status = 404, body = Problem)))]
async fn draft(State(app): AppState, _u: KeyUser, q: Q<DraftQuery>) -> Reply<Draft> {
    let Query(q) = q?;
    Ok(Json(app.draft(q.tracker.as_deref(), q.kind, q.tmdb_id, q.season).await?))
}

/// Rows now in the tracker.
#[utoipa::path(get, path = "/api/v1/entries", params(TrackerQuery), responses((status = 200, body = Vec<Row>), (status = 401, body = Problem)))]
async fn rows(State(app): AppState, _u: KeyUser, q: Q<TrackerQuery>) -> Reply<Vec<Row>> {
    let Query(q) = q?;
    let t = app.tracker(q.tracker.as_deref()).await?;
    Ok(Json(app.tracker_rows(&t.source).await?))
}

/// Add a row to the tracker. Start from the values `/api/v1/draft` returns.
#[utoipa::path(
    post, path = "/api/v1/entries", request_body = NewEntry,
    responses((status = 200, body = Added), (status = 400, body = Problem), (status = 409, description = "Already in the tracker", body = Problem))
)]
async fn add(State(app): AppState, KeyUser(u): KeyUser, body: Result<Json<NewEntry>, JsonRejection>) -> Reply<Added> {
    let Json(e) = body?;
    Ok(Json(app.add(&u, &e).await?))
}

/// Move a row that this app added to Notion's trash.
#[utoipa::path(delete, path = "/api/v1/entries/{page_id}", params(("page_id" = String, Path)), responses((status = 204), (status = 404, body = Problem)))]
async fn undo(State(app): AppState, KeyUser(u): KeyUser, Path(page_id): Path<String>) -> Result<StatusCode, ApiFail> {
    app.undo(&u, &page_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
