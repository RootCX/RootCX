//! Releases built by `rootcx build`, applied in one request and kept, so an app
//! returns to the release it ran before without a rebuild.

use axum::Json;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use rootcx_types::release::{self, Release, ReleaseInfo};
use sqlx::PgPool;

use super::SharedRuntime;
use super::deploy::{deploy_backend_archive, deploy_frontend_archive, read_archive};
use crate::RuntimeError;
use crate::api_error::ApiError;
use crate::auth::identity::Identity;
use crate::manifest::DataLoss;

/// Releases kept per app, the most recently active first.
const KEPT: i64 = 10;

/// One release at a time per app, so a deploy and a rollback never mix their
/// manifest and code. Core keeps an app's files on one host, so a process lock
/// is enough.
async fn exclusive(app_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>;
    static RELEASING: std::sync::LazyLock<Locks> = std::sync::LazyLock::new(Default::default);
    let lock = RELEASING.lock().expect("release locks").entry(app_id.to_owned()).or_default().clone();
    lock.lock_owned().await
}

pub(crate) async fn bootstrap(pool: &PgPool) -> Result<(), RuntimeError> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rootcx_system.app_releases (
            app_id       TEXT NOT NULL REFERENCES rootcx_system.apps(id) ON DELETE CASCADE,
            digest       TEXT NOT NULL,
            git_commit   TEXT,
            git_ref      TEXT,
            activated_by UUID,
            activated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
            PRIMARY KEY (app_id, digest)
        )",
    )
    .execute(pool)
    .await
    .map_err(RuntimeError::Schema)?;
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployParams {
    #[serde(default)]
    accept_data_loss: bool,
    commit: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackParams {
    #[serde(default)]
    accept_data_loss: bool,
}

fn data_loss(accept: bool) -> DataLoss {
    if accept { DataLoss::Accept } else { DataLoss::Refuse }
}

/// Releasing touches the manifest and the code: a deploy key holds both rights.
async fn authorize(rt: &SharedRuntime, identity: &Identity, app_id: &str) -> Result<(), ApiError> {
    for key in ["admin:apps.install", "admin:apps.deploy"] {
        crate::governance::authority::require_app_perm(rt.pool(), identity.user_id, key, app_id).await?;
    }
    crate::builder::guard_external_mutation(rt, app_id).await
}

/// Where a Git ref or commit comes from a pipeline, it is shown as is: keep it short and printable.
fn source(value: Option<String>, label: &str) -> Result<Option<String>, ApiError> {
    match value {
        Some(v) if v.len() > 255 || v.chars().any(char::is_control) => {
            Err(ApiError::BadRequest(format!("{label} must be at most 255 printable characters")))
        }
        v => Ok(v.filter(|v| !v.is_empty())),
    }
}

pub async fn deploy_release(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    AxumPath(app_id): AxumPath<String>,
    Query(params): Query<DeployParams>,
    mut multipart: Multipart,
) -> Result<Json<ReleaseInfo>, ApiError> {
    authorize(&rt, &identity, &app_id).await?;
    let (commit, git_ref) = (source(params.commit, "commit")?, source(params.git_ref, "ref")?);
    let bytes = read_archive(&mut multipart).await?;
    let _releasing = exclusive(&app_id).await;
    activate(&rt, &app_id, &identity, bytes, data_loss(params.accept_data_loss), commit, git_ref).await
}

pub async fn list_releases(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    AxumPath(app_id): AxumPath<String>,
) -> Result<Json<Vec<ReleaseInfo>>, ApiError> {
    crate::governance::authority::require_app_perm(rt.pool(), identity.user_id, "admin:apps.deploy", &app_id).await?;
    Ok(Json(history(rt.pool(), &app_id).await?))
}

/// Applies again the release that was active before the current one.
pub async fn rollback_release(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    AxumPath(app_id): AxumPath<String>,
    Query(params): Query<RollbackParams>,
) -> Result<Json<ReleaseInfo>, ApiError> {
    authorize(&rt, &identity, &app_id).await?;
    let _releasing = exclusive(&app_id).await;
    let Some(previous) = history(rt.pool(), &app_id).await?.into_iter().nth(1) else {
        return Err(ApiError::Conflict(format!("'{app_id}' has no earlier release to roll back to")));
    };
    let bytes = tokio::fs::read(stored(&rt, &app_id, &previous.digest))
        .await
        .map_err(|e| ApiError::Internal(format!("read release {}: {e}", previous.digest)))?;
    activate(&rt, &app_id, &identity, bytes, data_loss(params.accept_data_loss), None, None).await
}

fn stored(rt: &SharedRuntime, app_id: &str, digest: &str) -> std::path::PathBuf {
    let name = digest.strip_prefix("sha256:").unwrap_or(digest);
    rt.data_dir().join("releases").join(app_id).join(format!("{name}.tar"))
}

/// Installs the manifest, then the backend and the frontend, then keeps the
/// release. A release is the whole app: one without a backend or a frontend
/// removes the one in place. A failure leaves it out of the history, so a
/// rollback never returns to a release that did not apply.
async fn activate(
    rt: &SharedRuntime,
    app_id: &str,
    identity: &Identity,
    bytes: Vec<u8>,
    data_loss: DataLoss,
    commit: Option<String>,
    git_ref: Option<String>,
) -> Result<Json<ReleaseInfo>, ApiError> {
    let release = Release::from_bytes(&bytes).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let manifest = release.manifest().map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if manifest.app_id != app_id {
        return Err(ApiError::BadRequest(format!("this release is for '{}', not '{app_id}'", manifest.app_id)));
    }
    let user = identity.user_id;
    crate::manifest::install_app(rt.pool(), &manifest, rt.extensions(), user, rt.secret_manager(), data_loss).await?;
    if let Some(backend) = release.backend {
        deploy_backend_archive(rt, app_id, user, backend).await?;
    } else {
        let _lifecycle = crate::governance::cross_app::lock_app_lifecycle(rt.pool(), app_id).await?;
        let _ = rt.worker_manager().stop_app(app_id).await;
        remove_dir(rt, "apps", app_id).await?;
    }
    if let Some(frontend) = release.frontend {
        deploy_frontend_archive(rt, app_id, user, frontend).await?;
    } else {
        remove_dir(rt, "frontends", app_id).await?;
    }

    let digest = release::digest(&bytes);
    let path = stored(rt, app_id, &digest);
    if !path.exists() {
        let io = |e: std::io::Error| ApiError::Internal(format!("keep release {digest}: {e}"));
        tokio::fs::create_dir_all(path.parent().expect("release path has a parent")).await.map_err(io)?;
        let partial = path.with_extension(format!("{}.partial", uuid::Uuid::new_v4()));
        tokio::fs::write(&partial, &bytes).await.map_err(io)?;
        tokio::fs::rename(&partial, &path).await.map_err(io)?;
    }
    sqlx::query(
        "INSERT INTO rootcx_system.app_releases (app_id, digest, git_commit, git_ref, activated_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (app_id, digest) DO UPDATE SET
            activated_at = clock_timestamp(), activated_by = EXCLUDED.activated_by,
            git_commit = COALESCE(EXCLUDED.git_commit, app_releases.git_commit),
            git_ref = COALESCE(EXCLUDED.git_ref, app_releases.git_ref)",
    )
    .bind(app_id)
    .bind(&digest)
    .bind(commit)
    .bind(git_ref)
    .bind(user)
    .execute(rt.pool())
    .await
    .map_err(RuntimeError::Schema)?;

    let pruned: Vec<String> = sqlx::query_scalar(
        "DELETE FROM rootcx_system.app_releases WHERE app_id = $1 AND digest NOT IN (
            SELECT digest FROM rootcx_system.app_releases WHERE app_id = $1 ORDER BY activated_at DESC LIMIT $2
         ) RETURNING digest",
    )
    .bind(app_id)
    .bind(KEPT)
    .fetch_all(rt.pool())
    .await
    .map_err(RuntimeError::Schema)?;
    for old in pruned {
        let _ = tokio::fs::remove_file(stored(rt, app_id, &old)).await;
    }

    let active = history(rt.pool(), app_id).await?.into_iter().next();
    Ok(Json(active.expect("the release just activated is in the history")))
}

async fn remove_dir(rt: &SharedRuntime, kind: &str, app_id: &str) -> Result<(), ApiError> {
    match tokio::fs::remove_dir_all(rt.data_dir().join(kind).join(app_id)).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(ApiError::Internal(format!("remove {kind} of {app_id}: {e}"))),
        _ => Ok(()),
    }
}

/// The app's kept releases, the active one first.
async fn history(pool: &PgPool, app_id: &str) -> Result<Vec<ReleaseInfo>, RuntimeError> {
    let rows: Vec<(String, Option<String>, Option<String>, chrono::DateTime<chrono::Utc>, Option<String>)> = sqlx::query_as(
        "SELECT r.digest, r.git_commit, r.git_ref, r.activated_at, u.email
         FROM rootcx_system.app_releases r LEFT JOIN rootcx_system.users u ON u.id = r.activated_by
         WHERE r.app_id = $1 ORDER BY r.activated_at DESC",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
    .map_err(RuntimeError::Schema)?;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(i, (digest, commit, git_ref, activated_at, activated_by))| ReleaseInfo {
            digest,
            commit,
            git_ref,
            activated_at: activated_at.to_rfc3339(),
            activated_by,
            active: i == 0,
        })
        .collect())
}
