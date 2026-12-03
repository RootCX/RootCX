pub mod auth;
mod crons;
pub(crate) mod crud;
pub(crate) mod deploy;
mod icon;
pub(crate) mod introspection;
mod jobs;
pub mod llm_models;
pub(crate) mod query_params;
mod secrets;
mod upload;
mod webhooks;
mod workers;

use std::sync::Arc;

use axum::Json;
use serde_json::{Value as JsonValue, json};
use sqlx::PgPool;

use crate::ReadyRuntime;
use crate::api_error::ApiError;
use crate::auth::identity::Identity;
use crate::secrets::SecretManager;
use crate::worker_manager::WorkerManager;
use rootcx_types::{AppManifest, AppType, InstalledApp, OsStatus, SchemaVerification};

pub type SharedRuntime = Arc<ReadyRuntime>;

pub(crate) fn pool(rt: &SharedRuntime) -> PgPool {
    rt.pool().clone()
}

pub(crate) fn wm(rt: &SharedRuntime) -> Arc<WorkerManager> {
    rt.worker_manager().clone()
}

pub(crate) fn pool_and_secrets(rt: &SharedRuntime) -> (PgPool, Arc<SecretManager>) {
    (rt.pool().clone(), rt.secret_manager().clone())
}

fn parse_uuid(id: &str) -> Result<sqlx::types::Uuid, ApiError> {
    id.parse::<sqlx::types::Uuid>().map_err(|_| ApiError::BadRequest(format!("invalid UUID: '{id}'")))
}

/// Liveness. Answers "is this process worth keeping" — a Kubernetes
/// `livenessProbe` RESTARTS the pod when this fails, so it must only fail for
/// conditions a restart actually fixes. A database outage is not one of them:
/// failing here during a blip would restart every tenant's pod in a loop and
/// make the outage worse. Readiness is the probe that must react to that, and it
/// is `/ready`.
///
/// `status` is derived, not hardcoded. It previously read `"ok"` unconditionally,
/// even in the `?full` branch that had just computed `database.reachable: false`,
/// so an operator reading the body was told the opposite of what it measured.
pub async fn health(
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<JsonValue> {
    if params.get("full").is_some() {
        let db_reachable = db_ping(rt.pool()).await;
        let workers = wm(&rt).all_statuses().await;
        let (stalled_secs, restarts, free_slots) = rt.scheduler_health();
        let (workers_live, workers_cap) = rt.worker_pool_usage().await;
        return Json(json!({
            "status": if db_reachable && stalled_secs.is_none() { "ok" } else { "degraded" },
            "memory": read_cgroup_memory(),
            "cpu": read_cgroup_cpu(),
            "disk": read_disk_usage(rt.data_dir()),
            "database": { "reachable": db_reachable },
            // A wedged scheduler leaves the API perfectly healthy while every
            // job, cron and workflow silently stops. Nothing else reports it.
            "scheduler": { "stalled_secs": stalled_secs, "restarts": restarts, "free_slots": free_slots },
            // At the cap, callers needing a new identity are refused. It is the
            // only warning before that, and the signal that the plan is too small.
            "worker_pool": { "live": workers_live, "cap": workers_cap },
            // Surfaced because an all-workers-down tenant is exactly the outage
            // shape that reached a customer before it reached us.
            "workers": workers.iter()
                .map(|(app, s)| (app.clone(), json!(format!("{s:?}"))))
                .collect::<serde_json::Map<_, _>>(),
        }));
    }
    Json(json!({ "status": "ok" }))
}

/// Readiness. Answers "should this pod receive traffic" — failing takes the pod
/// out of the Service's endpoints without restarting it, and it returns on its
/// own once the dependency recovers. This is where a database outage belongs.
///
/// Probes read the STATUS CODE, not the body, which is why this returns 503
/// rather than a JSON field: a `"status": "degraded"` inside a 200 is invisible
/// to Kubernetes.
pub async fn ready(
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
) -> (axum::http::StatusCode, Json<JsonValue>) {
    let db_reachable = db_ping(rt.pool()).await;
    let code = if db_reachable {
        axum::http::StatusCode::OK
    } else {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(json!({
        "ready": db_reachable,
        "database": { "reachable": db_reachable },
    })))
}

fn read_cgroup_memory() -> JsonValue {
    let current = std::fs::read_to_string("/sys/fs/cgroup/memory.current")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let max = std::fs::read_to_string("/sys/fs/cgroup/memory.max")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    json!({ "current_bytes": current, "limit_bytes": max })
}

fn read_cgroup_cpu() -> JsonValue {
    let content = match std::fs::read_to_string("/sys/fs/cgroup/cpu.stat") {
        Ok(c) => c,
        Err(_) => return json!(null),
    };
    let mut usage_usec: Option<u64> = None;
    let mut nr_periods: Option<u64> = None;
    let mut nr_throttled: Option<u64> = None;
    let mut throttled_usec: Option<u64> = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let val = parts.next().and_then(|v| v.parse::<u64>().ok());
        match key {
            "usage_usec" => usage_usec = val,
            "nr_periods" => nr_periods = val,
            "nr_throttled" => nr_throttled = val,
            "throttled_usec" => throttled_usec = val,
            _ => {}
        }
    }
    json!({
        "usage_usec": usage_usec,
        "periods": nr_periods,
        "throttled_periods": nr_throttled,
        "throttled_usec": throttled_usec
    })
}

fn read_disk_usage(path: &std::path::Path) -> JsonValue {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let c_path = match CString::new(path.as_os_str().as_encoded_bytes()) {
        Ok(p) => p,
        Err(_) => return json!(null),
    };

    unsafe {
        let mut stat = MaybeUninit::<libc::statvfs>::uninit();
        if libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return json!(null);
        }
        let stat = stat.assume_init();
        let total = stat.f_blocks as u64 * stat.f_frsize as u64;
        let available = stat.f_bavail as u64 * stat.f_frsize as u64;
        let used = total.saturating_sub(available);
        json!({ "total_bytes": total, "used_bytes": used, "available_bytes": available })
    }
}

async fn db_ping(pool: &PgPool) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sqlx::query("SELECT 1").execute(pool),
    )
    .await
    .is_ok_and(|r| r.is_ok())
}

pub async fn get_status(
    _identity: Identity,
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
) -> Result<Json<OsStatus>, ApiError> {
    Ok(Json(rt.status()))
}

pub async fn install_app(
    identity: Identity,
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
    Json(manifest): Json<AppManifest>,
) -> Result<Json<JsonValue>, ApiError> {
    let (pool, secrets) = pool_and_secrets(&rt);
    if !crate::extensions::rbac::is_first_boot(&pool).await? {
        let ok = crate::governance::authority::has_permission_db(&pool, identity.user_id, "admin:apps.install").await?
            || crate::governance::authority::has_permission_db(&pool, identity.user_id, "platform:apps.create").await?;
        if !ok {
            return Err(ApiError::Forbidden("permission denied: admin:apps.install or platform:apps.create".into()));
        }
    }
    crate::builder::guard_external_mutation(&rt, &manifest.app_id).await?;
    crate::manifest::install_app(&pool, &manifest, rt.extensions(), identity.user_id, &secrets).await?;
    Ok(Json(json!({ "message": format!("app '{}' installed", manifest.app_id) })))
}

pub async fn list_apps(
    _identity: Identity,
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Vec<InstalledApp>>, ApiError> {
    let pool = pool(&rt);
    let data_dir = rt.data_dir().to_path_buf();

    let type_filter = params.get("type").and_then(|t| match t.as_str() {
        "app" => Some(AppType::App),
        "agent" => Some(AppType::Agent),
        "integration" => Some(AppType::Integration),
        _ => None,
    });

    let rows = sqlx::query_as::<_, (String, String, String, String, Option<sqlx::types::JsonValue>, bool, Option<String>)>(
        "SELECT a.id, a.name, a.version, a.status, a.manifest,
                EXISTS(SELECT 1 FROM rootcx_system.agents ag WHERE ag.app_id = a.id) AS is_agent,
                a.icon
         FROM rootcx_system.apps a
         WHERE a.status != 'system'
         ORDER BY a.name",
    )
    .fetch_all(&pool)
    .await?;

    let frontends = deploy::list_frontends(&data_dir);

    Ok(Json(rows.into_iter()
        .filter_map(|(id, name, version, status, manifest, is_agent, icon)| {
            let app_type = if is_agent {
                AppType::Agent
            } else if manifest.as_ref().and_then(|m| m.get("type")).and_then(|t| t.as_str()) == Some("integration") {
                AppType::Integration
            } else {
                AppType::App
            };

            if type_filter.is_some_and(|f| f != app_type) { return None; }

            let entities = manifest
                .and_then(|m| m.get("dataContract")?.as_array()
                    .map(|a| a.iter().filter_map(|e| e.get("entityName")?.as_str().map(String::from)).collect()))
                .unwrap_or_default();
            let has_frontend = frontends.contains(&id);
            Some(InstalledApp { id, name, version, status, app_type, entities, has_frontend, icon })
        })
        .collect()))
}

pub async fn get_app(
    _identity: Identity,
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
    axum::extract::Path(app_id): axum::extract::Path<String>,
) -> Result<Json<JsonValue>, ApiError> {
    let pool = pool(&rt);
    let row = sqlx::query_as::<_, (String, String, String, String, JsonValue, Option<String>)>(
        "SELECT id, name, version, status, COALESCE(manifest->'dataContract', '[]'::jsonb), icon \
         FROM rootcx_system.apps WHERE id = $1",
    )
    .bind(&app_id)
    .fetch_optional(&pool)
    .await?
    .ok_or_else(|| ApiError::NotFound(format!("app '{app_id}' not found")))?;
    let (id, name, version, status, data_contract, icon) = row;
    Ok(Json(json!({
        "id": id,
        "name": name,
        "version": version,
        "status": status,
        "dataContract": data_contract,
        "icon": icon,
    })))
}

pub async fn uninstall_app(
    identity: Identity,
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
    axum::extract::Path(app_id): axum::extract::Path<String>,
) -> Result<Json<JsonValue>, ApiError> {
    let pool = rt.pool();
    let agent: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM rootcx_system.agents WHERE app_id=$1)")
        .bind(&app_id).fetch_one(pool).await?;
    if !agent {
        crate::governance::app_deletion::authorize(pool, identity.user_id).await?;
        return Err(ApiError::Conflict("prepare and confirm an application deletion operation first".into()));
    }
    // Registered agents have their existing lifecycle and caller confirmation.
    // Recheck the kind under the lifecycle lock so this cannot delete an ordinary app.
    crate::governance::authority::require_perm(pool, identity.user_id, "admin:apps.install").await?;
    crate::manifest::uninstall_agent(pool, &app_id, identity.user_id).await?;
    let _ = rt.worker_manager().stop_app(&app_id).await;
    for directory in ["apps", "frontends"] {
        let path = rt.data_dir().join(directory).join(&app_id);
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {},
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(ApiError::Internal(format!("agent cleanup: {error}"))),
        }
    }
    Ok(Json(json!({ "message": format!("app '{app_id}' uninstalled") })))
}

pub async fn verify_schema(
    _identity: Identity,
    axum::extract::State(rt): axum::extract::State<SharedRuntime>,
    Json(manifest): Json<AppManifest>,
) -> Result<Json<SchemaVerification>, ApiError> {
    let pool = pool(&rt);
    crate::manifest::validate_manifest(&manifest).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let pk_types = crate::manifest::build_pk_type_map(&manifest.data_contract);
    Ok(Json(crate::schema_sync::verify_all(&pool, &manifest.app_id, &manifest.data_contract, &pk_types).await?))
}

pub use crud::{bulk_create_records, create_record, delete_record, federated_query, get_record, list_records, query_records, update_record};
pub use deploy::{deploy_backend, deploy_frontend, serve_frontend, serve_frontend_root, serve_share_frontend};
pub use jobs::{enqueue_job, list_jobs};
pub use secrets::{delete_secret, list_secrets, set_secret};
pub use secrets::{delete_platform_secret, get_platform_env, list_platform_secrets, set_platform_secret};
pub use upload::upload_file;
pub use introspection::{execute_query, list_schemas, list_tables};
pub use crons::{create_cron, delete_cron, list_all_crons, list_cron_runs, list_crons, trigger_cron, update_cron};
pub use workers::{all_worker_statuses, rpc_proxy, start_worker, stop_worker, worker_status};
pub use icon::get_icon;
pub use webhooks::{list_webhooks, rotate_webhook_url};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_uuid_rejects_invalid() {
        for input in ["not-a-uuid", "", "550e8400-e29b-41d4-a716-44665544000g"] {
            let err = parse_uuid(input).unwrap_err();
            assert!(format!("{err:?}").contains("invalid UUID"), "input: {input:?}");
        }
    }
}
