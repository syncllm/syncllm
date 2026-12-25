//! The HTTP service: REST routes, MCP, health, metrics and the index worker.

use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, MatchedPath, Path, Query, Request, State, rejection::BytesRejection,
    },
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower_http::{catch_panic::CatchPanicLayer, timeout::TimeoutLayer};
use uuid::Uuid;

use crate::{
    auth::{self, Access, Operation},
    config::{self, Profile},
    error::{ApiError, ApiResult},
    mcp::{Backend, Memory},
    memory,
    ops::{self, App},
    skills::{self, Skill},
};

const BODY_LIMIT: usize = 1024 * 1024;
/// 10 MiB of files, as base64, plus JSON overhead.
const SKILL_BODY_LIMIT: usize = 15 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IN_FLIGHT: usize = 64;

#[derive(Default)]
struct Series {
    count: u64,
    seconds: f64,
}

/// Request counts and total time by route and status. Routes are patterns, so
/// the number of series is bounded and no user data appears.
#[derive(Default)]
struct Metrics(Mutex<BTreeMap<(String, u16), Series>>);

impl Metrics {
    fn record(&self, route: &str, status: u16, elapsed: Duration) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let series = map.entry((route.to_string(), status)).or_default();
        series.count += 1;
        series.seconds += elapsed.as_secs_f64();
    }

    fn render(&self) -> String {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = String::from("# TYPE syncllm_request_seconds summary\n");
        for ((route, status), s) in map.iter() {
            let labels = format!("{{route=\"{route}\",status=\"{status}\"}}");
            let _ = writeln!(out, "syncllm_request_seconds_count{labels} {}", s.count);
            let _ = writeln!(out, "syncllm_request_seconds_sum{labels} {}", s.seconds);
        }
        out
    }
}

#[derive(Clone)]
struct Limits {
    metrics: Arc<Metrics>,
    in_flight: Arc<Semaphore>,
}

pub fn router(app: App, allowed_hosts: Vec<String>, shutdown: CancellationToken) -> Router {
    let limits = Limits {
        metrics: Arc::default(),
        in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
    };
    let mcp_app = app.clone();
    let mcp: StreamableHttpService<Memory, LocalSessionManager> = StreamableHttpService::new(
        move || {
            Ok(Memory {
                backend: Backend::Service(mcp_app.clone()),
                project: None,
            })
        },
        Default::default(),
        // Stateless: every request carries its token, so there is no session
        // to steal or to lose on a restart. No browser client is supported.
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_allowed_hosts(allowed_hosts)
            .enforce_origin_validation()
            .with_max_request_body_bytes(BODY_LIMIT)
            .with_cancellation_token(shutdown),
    );

    let protected = Router::new()
        .route("/v1/whoami", get(whoami))
        .route("/v1/memory/{operation}", post(memory_operation))
        .route("/v1/config", get(read_config).put(publish_config))
        .route("/v1/config/history", get(config_history))
        .route("/v1/config/resolved", get(resolved_config))
        .route("/v1/skills/{digest}", get(read_skill))
        .route("/metrics", get(metrics))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .merge(
            Router::new()
                .route("/v1/skills", get(list_skills).post(upload_skill))
                .layer(DefaultBodyLimit::max(SKILL_BODY_LIMIT)),
        )
        .route_service("/mcp", mcp)
        // Runs before the body is read, so unknown clients cannot upload.
        .route_layer(middleware::from_fn_with_state(app.clone(), authenticate));

    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .merge(protected)
        .fallback(|| async { ApiError::not_found("no such route") })
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            REQUEST_TIMEOUT,
        ))
        .layer(CatchPanicLayer::new())
        .layer(middleware::from_fn_with_state(limits.clone(), observe))
        .layer(Extension(limits.metrics))
        .with_state(app)
}

async fn authenticate(
    State(app): State<App>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim());
    let result = match token {
        Some(token) => auth::authenticate(&app.pool, token).await,
        None => Err(ApiError::unauthenticated()),
    };
    match result {
        Ok(access) => {
            request.extensions_mut().insert(access);
            Ok(next.run(request).await)
        }
        Err(err) if err.code == "unauthenticated" => {
            Ok(([(header::WWW_AUTHENTICATE, "Bearer")], err).into_response())
        }
        Err(err) => Err(err),
    }
}

/// Sheds load, then logs and counts the request. It logs no content and no
/// query string.
async fn observe(State(limits): State<Limits>, request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().clone();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched".to_string(), |p| p.as_str().to_string());
    // The operation names are a fixed set, so they are safe labels.
    let route = match route.strip_suffix("{operation}") {
        Some(base) => ops::OPERATIONS
            .iter()
            .find(|op| request.uri().path().strip_prefix(base) == Some(**op))
            .map_or(route.clone(), |op| format!("{base}{op}")),
        None => route,
    };
    let request_id = Uuid::now_v7();
    let probe = matches!(route.as_str(), "/healthz" | "/readyz");
    let permit = limits.in_flight.clone().try_acquire_owned();
    let mut response = if probe || permit.is_ok() {
        next.run(request).await
    } else {
        ApiError::unavailable("the service is busy").into_response()
    };
    let status = response.status().as_u16();
    if let Ok(value) = request_id.to_string().parse() {
        response.headers_mut().insert("x-request-id", value);
    }
    limits.metrics.record(&route, status, started.elapsed());
    if !probe {
        let ms = started.elapsed().as_millis() as u64;
        tracing::info!(%request_id, %method, route, status, ms, "request");
    }
    response
}

async fn ready(State(app): State<App>) -> ApiResult<Json<Value>> {
    let pending = pending_migrations(&app.pool).await?;
    if pending > 0 {
        return Err(ApiError::unavailable(format!(
            "{pending} database migrations are pending"
        )));
    }
    Ok(Json(json!({
        "status": "ready",
        "semantic": app.embedder.get().is_some(),
    })))
}

pub async fn pending_migrations(pool: &PgPool) -> ApiResult<usize> {
    let exists: bool = sqlx::query_scalar("select to_regclass('_sqlx_migrations') is not null")
        .fetch_one(pool)
        .await?;
    let applied: i64 = if exists {
        sqlx::query_scalar("select count(*) from _sqlx_migrations where success")
            .fetch_one(pool)
            .await?
    } else {
        0
    };
    Ok(crate::MIGRATOR
        .iter()
        .count()
        .saturating_sub(applied as usize))
}

async fn metrics(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Extension(metrics): Extension<Arc<Metrics>>,
) -> ApiResult<String> {
    access.require(Operation::Metrics)?;
    let mut out = metrics.render();
    if let Some(embedder) = app.embedder.get() {
        let unindexed = memory::count_all_unindexed(&app.pool, embedder.model()).await?;
        let _ = writeln!(out, "# TYPE syncllm_unindexed_records gauge");
        let _ = writeln!(out, "syncllm_unindexed_records {unindexed}");
    }
    let semantic = u8::from(app.embedder.get().is_some());
    let _ = writeln!(out, "# TYPE syncllm_semantic_ready gauge");
    let _ = writeln!(out, "syncllm_semantic_ready {semantic}");
    Ok(out)
}

async fn whoami(
    State(app): State<App>,
    Extension(access): Extension<Access>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "token": access.token_name,
        "projects": access.visible_projects(&app.pool).await?,
        "version": env!("CARGO_PKG_VERSION"),
    })))
}

type RawBody = Result<Bytes, BytesRejection>;

/// Axum's own rejections are plain text; this keeps errors structured.
fn body<T: serde::de::DeserializeOwned>(bytes: RawBody) -> ApiResult<T> {
    let bytes = bytes.map_err(|e| ApiError::invalid(e.body_text()))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| ApiError::invalid(e.to_string()))?;
    ops::reject_nul(&value)?;
    serde_json::from_value(value).map_err(|e| ApiError::invalid(e.to_string()))
}

async fn memory_operation(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Path(operation): Path<String>,
    bytes: RawBody,
) -> ApiResult<Json<Value>> {
    Ok(Json(app.call(&access, &operation, body(bytes)?).await?))
}

#[derive(Deserialize)]
struct ConfigQuery {
    /// Absent for the personal profile.
    project: Option<String>,
    version: Option<i32>,
}

async fn config_scope(
    app: &App,
    access: &Access,
    project: Option<&str>,
    create: bool,
) -> ApiResult<Option<Uuid>> {
    match project {
        Some(name) => Ok(Some(access.project(&app.pool, name, create).await?)),
        None => access.require_personal().map(|()| None),
    }
}

async fn read_config(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Query(q): Query<ConfigQuery>,
) -> ApiResult<Json<config::Revision>> {
    access.require(Operation::ConfigRead)?;
    let scope = config_scope(&app, &access, q.project.as_deref(), false).await?;
    Ok(Json(config::read(&app.pool, scope, q.version).await?))
}

async fn config_history(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Query(q): Query<ConfigQuery>,
) -> ApiResult<Json<Vec<config::HistoryEntry>>> {
    access.require(Operation::ConfigRead)?;
    let scope = config_scope(&app, &access, q.project.as_deref(), false).await?;
    Ok(Json(config::history(&app.pool, scope).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    project: Option<String>,
    parent: i32,
    profile: Profile,
}

async fn publish_config(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    bytes: RawBody,
) -> ApiResult<Json<Value>> {
    access.require(Operation::ConfigWrite)?;
    let p: Publish = body(bytes)?;
    p.profile.validate()?;
    // Without this check, a token could bind an unknown digest to read it.
    for (id, binding) in &p.profile.skills {
        if !access.can_read_skill(&app.pool, &binding.digest).await? {
            return Err(ApiError::invalid(format!(
                "skills.{id}: no uploaded version of this skill has digest {:?}",
                binding.digest
            )));
        }
    }
    let scope = config_scope(&app, &access, p.project.as_deref(), true).await?;
    let version =
        config::publish(&app.pool, scope, p.parent, &p.profile, &access.token_name).await?;
    Ok(Json(json!({ "version": version })))
}

#[derive(Deserialize)]
struct ResolvedQuery {
    project: String,
}

async fn resolved_config(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Query(q): Query<ResolvedQuery>,
) -> ApiResult<Json<config::Resolved>> {
    access.require(Operation::ConfigRead)?;
    let id = access.project(&app.pool, &q.project, false).await?;
    let project = config::read(&app.pool, Some(id), None).await?;
    let personal = match access.require_personal() {
        Ok(()) => Some(config::read(&app.pool, None, None).await?),
        Err(_) => None,
    };
    Ok(Json(config::resolve(
        &q.project,
        personal.as_ref(),
        &project,
    )))
}

async fn list_skills(
    State(app): State<App>,
    Extension(access): Extension<Access>,
) -> ApiResult<Json<Vec<skills::SkillInfo>>> {
    access.require(Operation::ConfigRead)?;
    access.require_personal()?;
    Ok(Json(skills::list(&app.pool, None).await?))
}

async fn upload_skill(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    bytes: RawBody,
) -> ApiResult<Json<skills::SkillInfo>> {
    access.require(Operation::ConfigWrite)?;
    access.require_personal()?;
    let skill: Skill = body(bytes)?;
    Ok(Json(skills::store(&app.pool, &skill).await?))
}

async fn read_skill(
    State(app): State<App>,
    Extension(access): Extension<Access>,
    Path(digest): Path<String>,
) -> ApiResult<Json<Skill>> {
    access.require(Operation::ConfigRead)?;
    if digest.contains('\0') || !access.can_read_skill(&app.pool, &digest).await? {
        return Err(ApiError::not_found("no such skill version"));
    }
    Ok(Json(skills::load(&app.pool, &digest).await?))
}

/// Embeds new records until shutdown. A write wakes it; the interval covers
/// records that another process wrote, and retries after a failure.
pub async fn index_worker(app: App, shutdown: CancellationToken) {
    let Some(embedder) = app.embedder.get().cloned() else {
        return;
    };
    const IDLE: Duration = Duration::from_secs(30);
    loop {
        match memory::index_pending(&app.pool, &embedder, 16).await {
            Ok(0) => {}
            Ok(records) => {
                tracing::info!(records, "indexed");
                if shutdown.is_cancelled() {
                    return;
                }
                continue;
            }
            Err(err) => {
                // Ignore writes here, or a broken model would retry in a loop.
                tracing::error!(error = %err, "indexing failed");
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(IDLE) => continue,
                }
            }
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = app.written.notified() => {}
            () = tokio::time::sleep(IDLE) => {}
        }
    }
}
