//! Localhost-only HTTP API and embedded web UI.
//!
//! Security model:
//! - bind to 127.0.0.1 (see `main.rs`), no CORS headers;
//! - every request must carry an allowed `Host` (127.0.0.1 / localhost / [::1]);
//! - requests with an `Origin` header must come from the local UI origin;
//! - every `/api/*` request must present the per-install token, either as the
//!   `X-LR-Token` header or the HttpOnly `lr_token` cookie set when the UI is
//!   loaded from `/`. Static UI files are readable with an allowed Host only.

use crate::state::Shared;
use axum::body::Body;
use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use leanrecall_core::config::Config;
use leanrecall_core::search::{self, SearchMode, SearchOptions, SearchRequest, VectorConfig};
use leanrecall_core::{db, token, util};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const INDEX_HTML: &str = include_str!("../../ui/index.html");
const APP_JS: &str = include_str!("../../ui/app.js");
const STYLE_CSS: &str = include_str!("../../ui/style.css");
const FAVICON_SVG: &str = include_str!("../../ui/favicon.svg");

const COOKIE_NAME: &str = "lr_token";

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/", get(index_html))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style_css))
        .route("/favicon.svg", get(favicon_svg))
        .route("/favicon.ico", get(favicon_ico))
        .route("/api/status", get(api_status))
        .route("/api/pause", post(api_pause))
        .route("/api/resume", post(api_resume))
        .route("/api/search", get(api_search))
        .route("/api/timeline", get(api_timeline))
        .route("/api/days", get(api_days))
        .route("/api/apps", get(api_apps))
        .route("/api/frame/:id", get(api_frame))
        .route("/api/frame/:id/image", get(api_frame_image))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(shared.clone(), auth_middleware))
        .with_state(shared)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct AppError {
    status: StatusCode,
    message: String,
}

impl AppError {
    fn bad(message: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, message: message.into() }
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self { status: StatusCode::NOT_FOUND, message: message.into() }
    }
    fn internal(message: impl Into<String>) -> Self {
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, message: message.into() }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn plain_error(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

// ---------------------------------------------------------------------------
// Host / token middleware
// ---------------------------------------------------------------------------

fn host_allowed(host: &str, port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    let port_suffix = format!(":{port}");
    ["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|name| h == *name || h == format!("{name}{port_suffix}"))
}

fn origin_allowed(origin: &str, port: u16) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    match o.strip_prefix("http://") {
        Some(rest) => host_allowed(rest, port),
        None => false,
    }
}

fn cookie_value<'a>(cookies: &'a str, name: &str) -> Option<&'a str> {
    for part in cookies.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

async fn auth_middleware(
    State(shared): State<Arc<Shared>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let port = shared.cfg.server.port;
    let headers = req.headers();

    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host_allowed(host, port) {
        return plain_error(StatusCode::FORBIDDEN, "invalid Host header");
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if !origin_allowed(origin, port) {
            return plain_error(StatusCode::FORBIDDEN, "invalid Origin");
        }
    }

    let path = req.uri().path().to_string();
    let public = matches!(
        path.as_str(),
        "/" | "/app.js" | "/style.css" | "/favicon.svg" | "/favicon.ico"
    );
    if public {
        return next.run(req).await;
    }

    let header_ok = headers
        .get("x-lr-token")
        .and_then(|v| v.to_str().ok())
        .map(|t| token::token_eq(t.trim(), &shared.token))
        .unwrap_or(false);
    let cookie_ok = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|c| cookie_value(c, COOKIE_NAME))
        .map(|t| token::token_eq(t, &shared.token))
        .unwrap_or(false);
    if !(header_ok || cookie_ok) {
        return plain_error(
            StatusCode::UNAUTHORIZED,
            "missing or invalid API token; open the UI from http://127.0.0.1/ or send X-LR-Token",
        );
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------
// Static UI
// ---------------------------------------------------------------------------

fn static_response(body: &'static str, content_type: &'static str) -> Response {
    let mut resp = Response::new(Body::from(body));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    resp
}

async fn index_html(State(shared): State<Arc<Shared>>) -> Response {
    let mut resp = static_response(INDEX_HTML, "text/html; charset=utf-8");
    let cookie = format!(
        "{COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000",
        shared.token
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, value);
    }
    resp
}

async fn app_js() -> Response {
    static_response(APP_JS, "application/javascript; charset=utf-8")
}

async fn style_css() -> Response {
    static_response(STYLE_CSS, "text/css; charset=utf-8")
}

async fn favicon_svg() -> Response {
    let mut resp = static_response(FAVICON_SVG, "image/svg+xml; charset=utf-8");
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=86400"));
    resp
}

async fn favicon_ico() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

async fn not_found() -> AppError {
    AppError::not_found("not found")
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn db_footprint(db_path: &Path) -> u64 {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    file_len(db_path) + file_len(&PathBuf::from(wal))
}

async fn build_status(shared: &Arc<Shared>) -> Result<Value, AppError> {
    let shared = shared.clone();
    tokio::task::spawn_blocking(move || build_status_blocking(&shared))
        .await
        .map_err(|e| AppError::internal(format!("status task failed: {e}")))?
}

fn build_status_blocking(shared: &Arc<Shared>) -> Result<Value, AppError> {
    let cfg = &shared.cfg;
    let now = util::now_ms();
    let capture = shared
        .capture
        .lock()
        .map_err(|_| AppError::internal("capture state lock poisoned"))?
        .clone();
    let workers = shared
        .workers
        .lock()
        .map_err(|_| AppError::internal("worker state lock poisoned"))?
        .clone();
    let load_gate = shared
        .load_gate
        .lock()
        .map_err(|_| AppError::internal("load gate state lock poisoned"))?
        .clone();
    let storage_cached = shared
        .storage
        .lock()
        .map_err(|_| AppError::internal("storage state lock poisoned"))?
        .clone();

    let (frames, caption_pending, captions, embed_pending, embeddings) = {
        let conn = shared
            .db
            .lock()
            .map_err(|_| AppError::internal("database lock poisoned"))?;
        let q = |res: anyhow::Result<i64>| {
            res.map_err(|e| AppError::internal(format!("status query: {e:#}")))
        };
        (
            q(db::count_frames(&conn))?,
            q(db::caption_pending_count(&conn))?,
            q(db::caption_count(&conn))?,
            q(db::embed_pending_count(&conn))?,
            q(db::embedding_count(&conn))?,
        )
    };

    let db_bytes = db_footprint(&shared.paths.db_path);
    let idle_ms = leanrecall_core::platform::idle_ms();
    let locked = leanrecall_core::platform::session_locked();
    let on_ac = leanrecall_core::platform::on_ac_power();

    Ok(json!({
        "version": leanrecall_core::VERSION,
        "paused": shared.is_paused(),
        "uptime_s": ((now - shared.started_ms).max(0)) / 1000,
        "capture_interval_ms": cfg.capture.interval_ms,
        "idle_pause_ms": cfg.capture.idle_pause_ms,
        "data_dir": shared.paths.data_dir.display().to_string(),
        "idle_ms": idle_ms,
        "locked": locked,
        "on_ac": on_ac,
        "capture": capture,
        "frames": frames,
        "caption": {
            "enabled": cfg.caption.enabled,
            "auto_spawn": cfg.caption.auto_spawn,
            "model_name": cfg.caption.model_name,
            "queue_pending": caption_pending,
            "captions": captions,
            "max_per_hour": cfg.caption.max_per_hour,
        },
        "enrich": {
            "enabled": cfg.enrich.enabled,
            "auto_spawn": cfg.enrich.auto_spawn,
            "model_name": cfg.enrich.model_name,
            "queue_pending": embed_pending,
            "embeddings": embeddings,
            "endpoint_configured": !cfg.enrich.endpoint.trim().is_empty(),
        },
        "workers": workers,
        "load_gate": load_gate,
        "storage": {
            "images_bytes": storage_cached.images_bytes,
            "images_files": storage_cached.images_files,
            "db_bytes": db_bytes,
            "frames": frames,
            "max_gb": cfg.storage.max_gb,
            "keep_images_days": cfg.storage.keep_images_days,
            "max_image_edge": cfg.storage.max_image_edge,
            "keep_text_days": cfg.storage.keep_text_days,
        },
        "privacy": {
            "deny_apps": cfg.capture.denylist_apps,
            "deny_title_patterns": cfg.capture.denylist_title_contains.len(),
            "all_monitors": cfg.capture.all_monitors,
        },
    }))
}

async fn api_status(State(shared): State<Arc<Shared>>) -> Result<Json<Value>, AppError> {
    Ok(Json(build_status(&shared).await?))
}

async fn api_pause(State(shared): State<Arc<Shared>>) -> Result<Json<Value>, AppError> {
    shared.set_paused(true);
    shared.set_capture_state("paused");
    tracing::info!("capture paused via API");
    Ok(Json(build_status(&shared).await?))
}

async fn api_resume(State(shared): State<Arc<Shared>>) -> Result<Json<Value>, AppError> {
    shared.set_paused(false);
    tracing::info!("capture resumed via API");
    Ok(Json(build_status(&shared).await?))
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct SearchParams {
    q: Option<String>,
    mode: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<String>,
    limit: Option<usize>,
    day: Option<String>,
}

fn vector_config(cfg: &Config) -> Option<VectorConfig> {
    if !cfg.enrich.enabled || cfg.enrich.endpoint.trim().is_empty() {
        return None;
    }
    // Query-time embedding must not hang search for the worker's full timeout.
    let query_timeout_s = cfg.enrich.timeout_s.clamp(1, 5);
    Some(VectorConfig::from_enrich(&cfg.enrich, query_timeout_s))
}

async fn api_search(
    State(shared): State<Arc<Shared>>,
    Query(p): Query<SearchParams>,
) -> Result<Json<Value>, AppError> {
    let mode = match p.mode.as_deref() {
        None => SearchMode::All,
        Some(m) if m.trim().is_empty() => SearchMode::All,
        Some(m) => SearchMode::parse(m)
            .ok_or_else(|| AppError::bad("invalid mode (expected all, text or visual)"))?,
    };
    let mut from = p.from;
    let mut to = p.to;
    if let Some(day) = p.day.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        let (f, t) = util::day_range_ms(day)
            .ok_or_else(|| AppError::bad("invalid day (expected YYYY-MM-DD)"))?;
        from = Some(f);
        to = Some(t);
    }
    let req = SearchRequest {
        q: p.q.unwrap_or_default().trim().to_string(),
        mode,
        from,
        to,
        app: p
            .app
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty()),
        limit: p.limit.unwrap_or(50).clamp(1, 200),
    };
    let opts = SearchOptions {
        caption_model: shared.cfg.caption.model_name.clone(),
        vector: vector_config(&shared.cfg),
    };

    let shared = shared.clone();
    let value = tokio::task::spawn_blocking(move || -> Result<Value, AppError> {
        let conn = shared
            .db
            .lock()
            .map_err(|_| AppError::internal("database lock poisoned"))?;
        let resp = search::run_search(&conn, &req, &opts)
            .map_err(|e| AppError::internal(format!("search failed: {e}")))?;
        serde_json::to_value(resp).map_err(|e| AppError::internal(e.to_string()))
    })
    .await
    .map_err(|e| AppError::internal(format!("search task failed: {e}")))??;
    Ok(Json(value))
}

// ---------------------------------------------------------------------------
// Timeline / days / apps
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct TimelineParams {
    day: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
    app: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn api_timeline(
    State(shared): State<Arc<Shared>>,
    Query(p): Query<TimelineParams>,
) -> Result<Json<Value>, AppError> {
    let now = util::now_ms();
    let explicit_day = p
        .day
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(str::to_string);
    let (from, to, day_label): (i64, i64, Option<String>) = if let Some(day) = &explicit_day {
        let (f, t) = util::day_range_ms(day)
            .ok_or_else(|| AppError::bad("invalid day (expected YYYY-MM-DD)"))?;
        (f, t, Some(day.clone()))
    } else if p.from.is_some() || p.to.is_some() {
        (
            p.from.unwrap_or(0),
            p.to.unwrap_or(i64::MAX),
            None,
        )
    } else {
        let today = util::local_day_key(now);
        let (f, t) = util::day_range_ms(&today)
            .ok_or_else(|| AppError::internal("could not resolve today's date range"))?;
        (f, t, Some(today))
    };
    if to <= from {
        return Err(AppError::bad("'to' must be greater than 'from'"));
    }
    let limit = p.limit.unwrap_or(500).clamp(1, 2000);
    let offset = p.offset.unwrap_or(0).min(10_000_000);
    let app = p
        .app
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty());
    let caption_model = shared.cfg.caption.model_name.clone();

    let shared = shared.clone();
    let value = tokio::task::spawn_blocking(move || -> Result<Value, AppError> {
        let conn = shared
            .db
            .lock()
            .map_err(|_| AppError::internal("database lock poisoned"))?;
        let internal = |e: rusqlite::Error| AppError::internal(format!("timeline query: {e}"));

        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM frames f
                 WHERE f.ts >= ?1 AND f.ts < ?2
                   AND (?3 IS NULL OR f.app = ?3 COLLATE NOCASE)",
                params![from, to, app],
                |r| r.get(0),
            )
            .map_err(internal)?;

        let mut stmt = conn
            .prepare(
                "SELECT f.id, f.ts, f.monitor, f.app, f.title,
                        (f.path IS NOT NULL) AS has_image, f.text_len, f.tiles_changed,
                        EXISTS(SELECT 1 FROM captions c
                               WHERE c.frame_id = f.id AND c.model = ?1) AS has_caption
                 FROM frames f
                 WHERE f.ts >= ?2 AND f.ts < ?3
                   AND (?4 IS NULL OR f.app = ?4 COLLATE NOCASE)
                 ORDER BY f.ts ASC, f.id ASC
                 LIMIT ?5 OFFSET ?6",
            )
            .map_err(internal)?;
        let rows = stmt
            .query_map(
                params![caption_model, from, to, app, limit as i64, offset as i64],
                |r| {
                    Ok(json!({
                        "id": r.get::<_, i64>(0)?,
                        "ts": r.get::<_, i64>(1)?,
                        "monitor": r.get::<_, i64>(2)?,
                        "app": r.get::<_, String>(3)?,
                        "title": r.get::<_, String>(4)?,
                        "has_image": r.get::<_, i64>(5)? != 0,
                        "text_len": r.get::<_, i64>(6)?,
                        "tiles_changed": r.get::<_, i64>(7)?,
                        "has_caption": r.get::<_, i64>(8)? != 0,
                    }))
                },
            )
            .map_err(internal)?;
        let mut frames = Vec::new();
        for row in rows {
            frames.push(row.map_err(internal)?);
        }

        Ok(json!({
            "day": day_label,
            "from": from,
            "to": to,
            "total": total,
            "limit": limit,
            "offset": offset,
            "frames": frames,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("timeline task failed: {e}")))??;
    Ok(Json(value))
}

async fn api_days(State(shared): State<Arc<Shared>>) -> Result<Json<Value>, AppError> {
    let value = tokio::task::spawn_blocking(move || -> Result<Value, AppError> {
        let conn = shared
            .db
            .lock()
            .map_err(|_| AppError::internal("database lock poisoned"))?;
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(strftime('%Y-%m-%d', ts / 1000, 'unixepoch', 'localtime'), '') AS d,
                        COUNT(*) AS frames,
                        SUM(CASE WHEN path IS NOT NULL THEN 1 ELSE 0 END) AS images
                 FROM frames
                 WHERE d != ''
                 GROUP BY d
                 ORDER BY d DESC
                 LIMIT 366",
            )
            .map_err(|e| AppError::internal(format!("days query: {e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "day": r.get::<_, String>(0)?,
                    "frames": r.get::<_, i64>(1)?,
                    "images": r.get::<_, i64>(2)?,
                }))
            })
            .map_err(|e| AppError::internal(format!("days query: {e}")))?;
        let mut days = Vec::new();
        for row in rows {
            days.push(row.map_err(|e| AppError::internal(format!("days query: {e}")))?);
        }
        Ok(json!({ "days": days }))
    })
    .await
    .map_err(|e| AppError::internal(format!("days task failed: {e}")))??;
    Ok(Json(value))
}

async fn api_apps(State(shared): State<Arc<Shared>>) -> Result<Json<Value>, AppError> {
    let value = tokio::task::spawn_blocking(move || -> Result<Value, AppError> {
        let conn = shared
            .db
            .lock()
            .map_err(|_| AppError::internal("database lock poisoned"))?;
        let mut stmt = conn
            .prepare(
                "SELECT app, COUNT(*) AS frames FROM frames
                 WHERE app != '' GROUP BY app ORDER BY frames DESC, app ASC LIMIT 100",
            )
            .map_err(|e| AppError::internal(format!("apps query: {e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(json!({
                    "app": r.get::<_, String>(0)?,
                    "frames": r.get::<_, i64>(1)?,
                }))
            })
            .map_err(|e| AppError::internal(format!("apps query: {e}")))?;
        let mut apps = Vec::new();
        for row in rows {
            apps.push(row.map_err(|e| AppError::internal(format!("apps query: {e}")))?);
        }
        Ok(json!({ "apps": apps }))
    })
    .await
    .map_err(|e| AppError::internal(format!("apps task failed: {e}")))??;
    Ok(Json(value))
}

// ---------------------------------------------------------------------------
// Frame detail / image
// ---------------------------------------------------------------------------

async fn api_frame(
    State(shared): State<Arc<Shared>>,
    AxPath(id): AxPath<i64>,
) -> Result<Json<Value>, AppError> {
    let value = tokio::task::spawn_blocking(move || -> Result<Value, AppError> {
        let conn = shared
            .db
            .lock()
            .map_err(|_| AppError::internal("database lock poisoned"))?;
        let internal = |e: rusqlite::Error| AppError::internal(format!("frame query: {e}"));

        let row = conn
            .query_row(
                "SELECT id, ts, monitor, path, app, title, text_len, tiles_changed
                 FROM frames WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(internal)?;
        let Some((id, ts, monitor, path, app, title, text_len, tiles_changed)) = row else {
            return Err(AppError::not_found("frame not found"));
        };

        let text: Option<String> = conn
            .query_row("SELECT text FROM frame_fts WHERE rowid = ?1", params![id], |r| r.get(0))
            .optional()
            .map_err(internal)?;

        let mut stmt = conn
            .prepare("SELECT model, caption, ts FROM captions WHERE frame_id = ?1 ORDER BY ts DESC, model ASC")
            .map_err(internal)?;
        let caption_rows = stmt
            .query_map(params![id], |r| {
                Ok(json!({
                    "model": r.get::<_, String>(0)?,
                    "caption": r.get::<_, String>(1)?,
                    "ts": r.get::<_, i64>(2)?,
                }))
            })
            .map_err(internal)?;
        let mut captions = Vec::new();
        for row in caption_rows {
            captions.push(row.map_err(internal)?);
        }

        Ok(json!({
            "id": id,
            "ts": ts,
            "monitor": monitor,
            "app": app,
            "title": title,
            "has_image": path.is_some(),
            "text_len": text_len,
            "tiles_changed": tiles_changed,
            "text_indexed": text.is_some(),
            "text": text.unwrap_or_default(),
            "captions": captions,
            "active_caption_model": shared.cfg.caption.model_name,
        }))
    })
    .await
    .map_err(|e| AppError::internal(format!("frame task failed: {e}")))??;
    Ok(Json(value))
}

async fn api_frame_image(
    State(shared): State<Arc<Shared>>,
    AxPath(id): AxPath<i64>,
) -> Result<Response, AppError> {
    tokio::task::spawn_blocking(move || -> Result<Response, AppError> {
        let rel = {
            let conn = shared
                .db
                .lock()
                .map_err(|_| AppError::internal("database lock poisoned"))?;
            let row: Option<Option<String>> = conn
                .query_row("SELECT path FROM frames WHERE id = ?1", params![id], |r| r.get(0))
                .optional()
                .map_err(|e| AppError::internal(format!("image lookup: {e}")))?;
            match row {
                Some(rel) => rel,
                None => return Err(AppError::not_found("frame not found")),
            }
        };
        let Some(rel) = rel else {
            return Err(AppError::not_found(
                "screenshot is no longer available (removed by retention)",
            ));
        };
        let Some(abs) = util::safe_image_path(&shared.paths.images_dir, &rel) else {
            return Err(AppError::not_found("invalid image path"));
        };
        let bytes = match std::fs::read(&abs) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(AppError::not_found("screenshot file is missing"));
            }
            Err(e) => return Err(AppError::internal(format!("reading screenshot: {e}"))),
        };
        let mut resp = Response::new(Body::from(bytes));
        let h = resp.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/webp"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=86400"));
        h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        Ok(resp)
    })
    .await
    .map_err(|e| AppError::internal(format!("image task failed: {e}")))?
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Shared;
    use axum::body::to_bytes;
    use axum::http::Request;
    use leanrecall_core::config::{AppPaths, Config, LoadedConfig};
    use leanrecall_core::db::{self, FrameRecord};
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn test_shared() -> (Arc<Shared>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.validate();
        let loaded = LoadedConfig {
            cfg: cfg.clone(),
            config_path: None,
            base_dir: tmp.path().to_path_buf(),
        };
        let paths = AppPaths::new(&loaded, Some(tmp.path()));
        paths.ensure_dirs().unwrap();
        let conn = db::open_memory_db().unwrap();
        let shared = Shared::new(loaded, cfg, paths, TOKEN.to_string(), conn);
        (shared, tmp)
    }

    fn seed_frame(shared: &Arc<Shared>, id_text: &str, app: &str, title: &str, ts: i64, caption: Option<&str>) -> i64 {
        let mut conn = shared.db.lock().unwrap();
        let rel = format!("2026/12/18/{ts}_0.webp");
        let abs = shared.paths.images_dir.join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, b"RIFFfake-webp-data").unwrap();
        let rec = FrameRecord {
            ts,
            monitor: 0,
            path: Some(&rel),
            app,
            title,
            text_hash: db::text_hash(id_text),
            text: id_text,
            text_len: id_text.chars().count(),
            tiles_changed: 7,
            index_text: true,
            caption_priority: caption.map(|_| 2),
        };
        let id = db::insert_frame(&mut conn, &rec).unwrap();
        if let Some(cap) = caption {
            db::save_caption(&mut conn, id, "vlm", cap, ts + 10).unwrap();
        }
        id
    }

    fn req(method: &str, uri: &str, token: Option<&str>, body: Body) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:8083");
        if let Some(t) = token {
            b = b.header("x-lr-token", t);
        }
        b.body(body).unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn static_ui_sets_cookie_and_requires_allowed_host() {
        let (shared, _tmp) = test_shared();
        let app = router(shared.clone());

        let resp = app
            .clone()
            .oneshot(req("GET", "/", None, Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        let cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.starts_with(&format!("lr_token={TOKEN};")));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Strict"));
        let html = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&html).contains("LeanRecall"));

        // Static JS/CSS are served, API without token is not.
        let resp = app.clone().oneshot(req("GET", "/app.js", None, Body::empty())).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app.clone().oneshot(req("GET", "/api/status", None, Body::empty())).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // DNS-rebinding / foreign Host is rejected even with the token.
        let bad_host = Request::builder()
            .uri("/api/status")
            .header("host", "evil.example:8083")
            .header("x-lr-token", TOKEN)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(bad_host).await.unwrap().status(), StatusCode::FORBIDDEN);

        // Foreign Origin (CSRF from another site) is rejected.
        let bad_origin = Request::builder()
            .uri("/api/pause")
            .method("POST")
            .header("host", "127.0.0.1:8083")
            .header("origin", "http://evil.example")
            .header("x-lr-token", TOKEN)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(bad_origin).await.unwrap().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn api_accepts_header_or_cookie_token() {
        let (shared, _tmp) = test_shared();
        let app = router(shared.clone());

        let resp = app
            .clone()
            .oneshot(req("GET", "/api/status", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let status = body_json(resp).await;
        assert_eq!(status["paused"], false);
        assert_eq!(status["capture"]["state"], "starting");

        let wrong = app
            .clone()
            .oneshot(req("GET", "/api/status", Some("wrong-token"), Body::empty()))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        let with_cookie = Request::builder()
            .uri("/api/status")
            .header("host", "localhost:8083")
            .header("cookie", format!("foo=bar; lr_token={TOKEN}; baz=1"))
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(with_cookie).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let wrong_cookie = Request::builder()
            .uri("/api/status")
            .header("host", "127.0.0.1:8083")
            .header("cookie", "lr_token=nope")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(wrong_cookie).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        // Unknown API route with token → JSON 404.
        let resp = app.clone().oneshot(req("GET", "/api/nope", Some(TOKEN), Body::empty())).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(body_json(resp).await["error"].is_string());

        // Public static files never expose API data and don't require a token.
        let resp = app.clone().oneshot(req("GET", "/favicon.svg", None, Body::empty())).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn pause_and_resume_roundtrip() {
        let (shared, _tmp) = test_shared();
        let app = router(shared.clone());
        let resp = app
            .clone()
            .oneshot(req("POST", "/api/pause", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let st = body_json(resp).await;
        assert_eq!(st["paused"], true);
        assert_eq!(st["capture"]["state"], "paused");
        assert!(shared.is_paused());

        let resp = app
            .oneshot(req("POST", "/api/resume", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let st = body_json(resp).await;
        assert_eq!(st["paused"], false);
        assert!(!shared.is_paused());
    }

    #[tokio::test]
    async fn search_timeline_days_apps_frame_and_image() {
        let (shared, _tmp) = test_shared();
        let now = util::now_ms();
        let day = util::local_day_key(now);
        let (day_start, _) = util::day_range_ms(&day).unwrap();
        let id1 = seed_frame(&shared, "Fatal 0x80070005 at C:\\path\\file.rs while saving", "Code.exe", "main.rs - Visual Studio Code", day_start + 1000, None);
        let id2 = seed_frame(&shared, "", "chrome.exe", "Shop", day_start + 2000, Some("A photo of bright blue shoes on a wooden table"));
        let app = router(shared.clone());

        // Search: OCR hit with escaped <b> highlight.
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/search?q=0x80070005", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sr = body_json(resp).await;
        assert_eq!(sr["results"][0]["id"], id1);
        assert!(sr["results"][0]["snippet"].as_str().unwrap().contains("<b>0x80070005</b>"));
        assert_eq!(sr["results"][0]["sources"][0], "ocr");

        // Search: caption hit and mode filter.
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/search?q=blue%20shoes&mode=visual", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let sr = body_json(resp).await;
        assert_eq!(sr["results"][0]["id"], id2);
        assert!(sr["results"][0]["sources"].as_array().unwrap().iter().any(|s| s == "caption"));
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/search?q=blue%20shoes&mode=text", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(body_json(resp).await["results"].as_array().unwrap().len(), 0);

        // Invalid mode / day are 400 JSON errors.
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/search?q=x&mode=bogus", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(resp).await["error"].is_string());

        // Timeline defaults to today, ascending by ts.
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/timeline", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let tl = body_json(resp).await;
        assert_eq!(tl["day"], day.as_str());
        assert_eq!(tl["total"], 2);
        assert_eq!(tl["frames"][0]["id"], id1);
        assert_eq!(tl["frames"][1]["id"], id2);
        assert_eq!(tl["frames"][0]["has_image"], true);
        assert_eq!(tl["frames"][1]["has_caption"], true);
        assert_eq!(tl["frames"][0]["has_caption"], false);
        assert_eq!(tl["frames"][0]["tiles_changed"], 7);

        // Timeline with app filter and day filter.
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/timeline?app=chrome.exe&day=2026-01-01", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let tl = body_json(resp).await;
        assert_eq!(tl["total"], 0);
        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/api/timeline?app=chrome.exe&day={day}"), Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let tl = body_json(resp).await;
        assert_eq!(tl["total"], 1);
        assert_eq!(tl["frames"][0]["id"], id2);

        // Days & apps.
        let resp = app.clone().oneshot(req("GET", "/api/days", Some(TOKEN), Body::empty())).await.unwrap();
        let days = body_json(resp).await;
        assert_eq!(days["days"][0]["day"], day.as_str());
        assert_eq!(days["days"][0]["frames"], 2);
        let resp = app.clone().oneshot(req("GET", "/api/apps", Some(TOKEN), Body::empty())).await.unwrap();
        let apps = body_json(resp).await;
        assert_eq!(apps["apps"].as_array().unwrap().len(), 2);

        // Frame detail.
        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/api/frame/{id2}"), Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let det = body_json(resp).await;
        assert_eq!(det["id"], id2);
        assert_eq!(det["captions"][0]["caption"], "A photo of bright blue shoes on a wooden table");
        assert_eq!(det["captions"][0]["model"], "vlm");
        assert_eq!(det["has_image"], true);

        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/api/frame/{id1}"), Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        let det = body_json(resp).await;
        assert!(det["text"].as_str().unwrap().contains("0x80070005"));
        assert_eq!(det["captions"].as_array().unwrap().len(), 0);

        let resp = app
            .clone()
            .oneshot(req("GET", "/api/frame/99999", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Image bytes with WebP content type.
        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/api/frame/{id1}/image"), Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "image/webp");
        let bytes = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], b"RIFFfake-webp-data");

        // Image for unknown frame → 404; image missing from disk → 404 JSON.
        let resp = app
            .clone()
            .oneshot(req("GET", "/api/frame/424242/image", Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        std::fs::remove_file(shared.paths.images_dir.join(format!("2026/12/18/{}_0.webp", day_start + 1000))).unwrap();
        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/api/frame/{id1}/image"), Some(TOKEN), Body::empty()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(body_json(resp).await["error"].is_string());
    }
}
