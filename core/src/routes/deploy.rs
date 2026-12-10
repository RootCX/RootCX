use std::path::{Path, PathBuf};
use std::process::Stdio;

use axum::Json;
use axum::extract::{Multipart, Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde_json::{Value as JsonValue, json};
use tracing::info;

use super::SharedRuntime;
use crate::api_error::ApiError;
use crate::auth::identity::Identity;

pub(crate) async fn read_archive(multipart: &mut Multipart) -> Result<Vec<u8>, ApiError> {
    let mut field = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .ok_or_else(|| ApiError::BadRequest("missing 'archive' field".into()))?;

    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|e| ApiError::BadRequest(e.to_string()))? {
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(ApiError::BadRequest("empty archive".into()));
    }
    Ok(bytes)
}

async fn extract_to(bytes: Vec<u8>, dest: &Path) -> Result<(), ApiError> {
    if dest.exists() {
        tokio::fs::remove_dir_all(dest).await.map_err(|e| ApiError::Internal(format!("clear dir: {e}")))?;
    }
    tokio::fs::create_dir_all(dest).await.map_err(|e| ApiError::Internal(format!("create dir: {e}")))?;
    let d = dest.to_path_buf();
    tokio::task::spawn_blocking(move || safe_unpack(&bytes, &d))
        .await
        .map_err(|e| ApiError::Internal(format!("extract task: {e}")))?
}

pub async fn deploy_backend(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    AxumPath(app_id): AxumPath<String>,
    mut multipart: Multipart,
) -> Result<Json<JsonValue>, ApiError> {
    if app_id == "core" {
        return Err(ApiError::BadRequest("reserved app_id".into()));
    }
    crate::governance::authority::require_app_perm(rt.pool(), identity.user_id, "admin:apps.deploy", &app_id).await?;
    crate::builder::guard_external_mutation(&rt, &app_id).await?;

    let bytes = read_archive(&mut multipart).await?;
    let applied = deploy_backend_archive(&rt, &app_id, identity.user_id, bytes).await?;
    Ok(Json(json!({ "message": format!("app '{app_id}' deployed and started"), "migrationsApplied": applied })))
}

pub(crate) async fn deploy_backend_archive(rt: &SharedRuntime, app_id: &str, user_id: uuid::Uuid, bytes: Vec<u8>) -> Result<Vec<String>, ApiError> {
    let app_dir = rt.data_dir().join("apps").join(app_id);
    let bun_bin = rt.bun_bin().to_path_buf();
    let pool = rt.pool().clone();
    let secrets = rt.secret_manager().clone();
    let wm = rt.worker_manager().clone();

    let _lifecycle = crate::governance::cross_app::lock_app_lifecycle(&pool, &app_id).await?;
    let staged = rt.data_dir().join("apps").join(format!(".staged-{app_id}-{}", uuid::Uuid::new_v4()));
    extract_to(bytes, &staged).await?;

    // Prepare dependencies before stopping the active worker.
    let applied = crate::app_migrations::run(&pool, &app_id, &staged)
        .await
        .map_err(ApiError::BadRequest)?;

    if staged.join("package.json").exists() {
        install_deps(&bun_bin, &staged).await?;
    }
    let revision = crate::governance::approved_actions::begin_deployment(&pool, app_id, user_id).await?;
    let previous = rt.data_dir().join("apps").join(format!(".previous-{app_id}-{}", uuid::Uuid::new_v4()));
    let _ = wm.stop_app(app_id).await;
    if app_dir.exists() { tokio::fs::rename(&app_dir, &previous).await.map_err(|e| ApiError::Internal(e.to_string()))?; }
    if let Err(error) = tokio::fs::rename(&staged, &app_dir).await {
        if previous.exists() { let _ = tokio::fs::rename(&previous, &app_dir).await; }
        return Err(ApiError::Internal(format!("activate backend: {error}")));
    }
    info!(app_id = %app_id, dir = %app_dir.display(), "backend deployed");

    if let Some(def) = crate::extensions::agents::config::load_agent_json(&app_dir).await {
        crate::extensions::agents::register_agent(&pool, &app_id, &def, Some(user_id))
            .await
            .map_err(|e| ApiError::Internal(format!("agent registration: {e}")))?;
    }

    store_manifest_icon(&pool, &app_id, &app_dir).await;

    // Preserve governance of existing legacy tables on redeploy.
    crate::extensions::rbac::govern_schema_tables(&pool, Some(&app_id))
        .await
        .map_err(|e| ApiError::Internal(format!("governing app tables: {e}")))?;

    crate::governance::approved_actions::finish_deployment(&pool, &app_id, revision, &app_dir).await?;
    let _ = wm.stop_app(&app_id).await;
    wm.start_app(&pool, &secrets, &app_id).await?;

    if previous.exists() { let _ = tokio::fs::remove_dir_all(previous).await; }
    Ok(applied)
}

fn safe_unpack(bytes: &[u8], dest: &std::path::Path) -> Result<(), ApiError> {
    let tar_err = |e| ApiError::Internal(format!("extract archive: {e}"));
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    for entry in archive.entries().map_err(tar_err)? {
        let mut entry = entry.map_err(tar_err)?;
        let path = entry.path().map_err(tar_err)?;
        if path.is_absolute() || path.components().any(|c| c == std::path::Component::ParentDir) {
            return Err(ApiError::BadRequest(format!("unsafe archive entry: {}", path.display())));
        }
        entry.unpack_in(dest).map_err(tar_err)?;
    }
    Ok(())
}

async fn install_deps(bun_bin: &Path, dir: &Path) -> Result<(), ApiError> {
    info!(bin = %bun_bin.display(), dir = %dir.display(), "installing dependencies");
    // A shipped lockfile pins every version, so each environment runs what Git holds.
    let frozen = dir.join("bun.lock").exists() || dir.join("bun.lockb").exists();
    // Without HOME, Bun caches inside node_modules through absolute links that
    // break once the staged directory is activated. This install gets its own
    // cache, never shared with another app's archive.
    let mut cache = dir.as_os_str().to_owned();
    cache.push(".bun-cache");
    let out = tokio::time::timeout(std::time::Duration::from_secs(120), tokio::process::Command::new(bun_bin)
        // An archive is untrusted even when an operator may deploy it. Package
        // scripts must not regain the Core authority removed from app migrations.
        .env_clear()
        .env("BUN_INSTALL_CACHE_DIR", &cache)
        .arg("install")
        .arg("--ignore-scripts")
        .args(frozen.then_some("--frozen-lockfile"))
        .kill_on_drop(true)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output())
        .await;
    let _ = tokio::fs::remove_dir_all(&cache).await;
    let out = out
        .map_err(|_| ApiError::Unavailable("backend dependency installation timed out".into()))?
        .map_err(|e| ApiError::Internal(format!("{} install: {e}", bun_bin.display())))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("lockfile is frozen") {
            return Err(ApiError::BadRequest(
                "backend bun.lock does not match backend/package.json: update bun.lock and commit it".into(),
            ));
        }
        return Err(ApiError::Internal(format!("{} install: {stderr}", bun_bin.display())));
    }
    Ok(())
}

async fn store_manifest_icon(pool: &sqlx::PgPool, app_id: &str, app_dir: &Path) {
    use crate::extensions::storage::backend::{PostgresBackend, StorageBackend};

    let icon_path: Option<String> = sqlx::query_scalar(
        "SELECT manifest->>'icon' FROM rootcx_system.apps WHERE id = $1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten();

    let icon_path = match icon_path {
        Some(p) if !p.is_empty() => p,
        _ => return,
    };

    let rel = std::path::Path::new(&icon_path);
    if rel.is_absolute() || rel.components().any(|c| c == std::path::Component::ParentDir) {
        tracing::warn!(app_id, icon_path, "manifest icon path rejected (unsafe)");
        return;
    }

    let file = app_dir.join(rel);
    let data = match tokio::fs::read(&file).await {
        Ok(d) if !d.is_empty() => d,
        _ => {
            tracing::warn!(app_id, icon_path, "manifest icon file not found or empty");
            return;
        }
    };

    let ct = content_type(&file);
    if !ct.starts_with("image/") {
        tracing::warn!(app_id, icon_path, ct, "manifest icon not an image");
        return;
    }

    let old_icon: Option<String> = sqlx::query_scalar("SELECT icon FROM rootcx_system.apps WHERE id = $1")
        .bind(app_id)
        .fetch_one(pool)
        .await
        .ok()
        .flatten();

    let file_id = uuid::Uuid::new_v4();
    if let Err(e) = PostgresBackend.put(pool, file_id, app_id, &icon_path, ct, &data, None).await {
        tracing::error!(app_id, icon_path, %e, "failed to store manifest icon");
        return;
    }

    if let Err(e) = sqlx::query("UPDATE rootcx_system.apps SET icon = $1, updated_at = now() WHERE id = $2")
        .bind(file_id.to_string())
        .bind(app_id)
        .execute(pool)
        .await
    {
        tracing::error!(app_id, %e, "failed to update app icon reference");
        return;
    }

    if let Some(old_id) = old_icon {
        if let Ok(old_uuid) = old_id.parse::<uuid::Uuid>() {
            let _ = PostgresBackend.delete(pool, old_uuid, app_id).await;
        }
    }

    tracing::info!(app_id, icon_path, "manifest icon stored");
}

// ── Frontend deploy & serve ──────────────────────────────────────────

pub async fn deploy_frontend(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    AxumPath(app_id): AxumPath<String>,
    mut multipart: Multipart,
) -> Result<Json<JsonValue>, ApiError> {
    if app_id == "core" {
        return Err(ApiError::BadRequest("reserved app_id".into()));
    }
    crate::governance::authority::require_app_perm(rt.pool(), identity.user_id, "admin:apps.deploy", &app_id).await?;
    crate::builder::guard_external_mutation(&rt, &app_id).await?;

    let bytes = read_archive(&mut multipart).await?;
    deploy_frontend_archive(&rt, &app_id, identity.user_id, bytes).await?;
    Ok(Json(json!({ "message": format!("frontend for '{app_id}' deployed"), "url": format!("/apps/{app_id}/") })))
}

pub(crate) async fn deploy_frontend_archive(rt: &SharedRuntime, app_id: &str, user_id: uuid::Uuid, bytes: Vec<u8>) -> Result<(), ApiError> {
    let frontend_dir = rt.data_dir().join("frontends").join(app_id);
    extract_to(bytes, &frontend_dir).await?;
    info!(app_id = %app_id, dir = %frontend_dir.display(), "frontend deployed");
    crate::extensions::onboarding::record_first_app(rt.pool(), user_id, app_id).await?;
    Ok(())
}

pub fn list_frontends(data_dir: &Path) -> std::collections::HashSet<String> {
    let dir = data_dir.join("frontends");
    std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("index.html").exists())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

pub async fn serve_frontend_root(
    state: State<SharedRuntime>,
    AxumPath(app_id): AxumPath<String>,
) -> impl IntoResponse {
    serve_frontend(state, AxumPath((app_id, String::new()))).await
}

/// GET /share/{token} — serves the frontend index.html of the app that owns
/// the share token. The SPA on the client side then reads the token from the
/// URL and calls the public API to resolve what to render.
///
/// This does NOT verify the token cryptographically (no constant-time hash
/// check) — it's only used to route to the correct HTML bundle. The real
/// security enforcement happens on the API call the SPA makes afterwards.
pub async fn serve_share_frontend(
    State(rt): State<SharedRuntime>,
    AxumPath(token): AxumPath<String>,
) -> impl IntoResponse {
    use crate::extensions::sharing;
    use axum::http::HeaderMap;

    let mut headers = HeaderMap::new();
    headers.insert(header::HeaderName::from_static("x-robots-tag"), "noindex, nofollow".parse().unwrap());

    let pool = rt.pool().clone();
    let Some(app_id) = sharing::resolve_app_id(&pool, &token).await else {
        headers.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        return (StatusCode::NOT_FOUND, headers, b"not found".to_vec());
    };

    let index = rt.data_dir().join("frontends").join(&app_id).join("index.html");
    match tokio::fs::read(&index).await {
        Ok(bytes) => {
            headers.insert(header::CONTENT_TYPE, "text/html; charset=utf-8".parse().unwrap());
            headers.insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
            (StatusCode::OK, headers, crate::platform_frontend::without_legacy(bytes, &app_id))
        }
        Err(_) => {
            headers.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
            (StatusCode::NOT_FOUND, headers, b"not found".to_vec())
        }
    }
}

pub async fn serve_frontend(
    State(rt): State<SharedRuntime>,
    AxumPath((app_id, path)): AxumPath<(String, String)>,
) -> impl IntoResponse {
    let frontend_dir = rt.data_dir().join("frontends").join(&app_id);

    let requested = PathBuf::from(&path);
    if requested.components().any(|c| c == std::path::Component::ParentDir) {
        return not_found();
    }

    let file_path = frontend_dir.join(&requested);
    let is_asset = file_path.is_file();
    let file_path = if is_asset { file_path } else { frontend_dir.join("index.html") };

    match tokio::fs::read(&file_path).await {
        Ok(bytes) => {
            let ct = content_type(&file_path).to_string();
            let bytes = if file_path == frontend_dir.join("index.html") { crate::platform_frontend::configured(bytes, &app_id) } else { bytes };
            // Hashed asset filenames are immutable; HTML needs revalidation
            let cache = if file_path.extension().is_some_and(|ext| ext == "html") { "no-store" }
                else if is_asset { "public, max-age=31536000, immutable" } else { "no-cache" };
            (StatusCode::OK, [(header::CONTENT_TYPE, ct), (header::CACHE_CONTROL, cache.to_string())], bytes)
        }
        Err(_) => not_found(),
    }
}

fn not_found() -> (StatusCode, [(header::HeaderName, String); 2], Vec<u8>) {
    (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain".to_string()), (header::CACHE_CONTROL, "no-cache".to_string())], b"not found".to_vec())
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("map") => "application/json",
        _ => "application/octet-stream",
    }
}
