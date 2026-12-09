//! Deploy keys: client credentials that release exactly one app. Each app has one
//! deploy account (`sa+deploy.{app}@localhost`), an ordinary service account whose
//! granted authority is the app-scoped install and deploy keys. Revoking and
//! disabling go through the usual service-account routes.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use uuid::Uuid;

use super::{MANAGE, mint_credential};
use crate::api_error::ApiError;
use crate::auth::identity::Identity;
use crate::governance::authority::{require_app_perm, require_perm};
use crate::routes::{self, SharedRuntime};

const RELEASE_KEYS: [&str; 2] = ["admin:apps.install", "admin:apps.deploy"];

#[derive(Deserialize)]
pub(super) struct CreateDeployKey {
    #[serde(rename = "expiresInDays")]
    expires_in_days: Option<i64>,
}

pub(super) async fn create(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path(app_id): Path<String>,
    Json(body): Json<CreateDeployKey>,
) -> Result<(StatusCode, Json<JsonValue>), ApiError> {
    crate::manifest::validate_app_id(&app_id)?;
    let pool = routes::pool(&rt);
    require_perm(&pool, identity.user_id, MANAGE).await?;
    // Only someone who may release the app can hand that authority to its deploy account.
    for key in RELEASE_KEYS {
        require_app_perm(&pool, identity.user_id, key, &app_id).await?;
    }

    // `.` is outside the service-account slug alphabet, so no hand-made account can be adopted here.
    let email = format!("sa+deploy.{app_id}@localhost");
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO rootcx_system.users (id, email, display_name, is_system, kind, owner_of_record) \
         VALUES (gen_random_uuid(), $1, $2, true, 'service', $3) ON CONFLICT (email) DO NOTHING",
    )
    .bind(&email)
    .bind(format!("Deploy {app_id}"))
    .bind(identity.user_id)
    .execute(&mut *tx)
    .await?;
    let sa: Uuid = sqlx::query_scalar(
        "SELECT id FROM rootcx_system.users u WHERE email = $1 AND kind = 'service' AND disabled_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM rootcx_system.public_execution_principals p WHERE p.user_id = u.id)",
    )
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ApiError::Conflict(format!("{email} is not an enabled service account")))?;

    let role = format!("app:{app_id}:deployer");
    let perms: Vec<String> = RELEASE_KEYS.iter().map(|key| format!("{key}:{app_id}")).collect();
    sqlx::query(
        "INSERT INTO rootcx_system.rbac_roles (name, description, permissions) VALUES ($1, $2, $3) \
         ON CONFLICT (name) DO UPDATE SET permissions = EXCLUDED.permissions",
    )
    .bind(&role)
    .bind(format!("Deploy {app_id}"))
    .bind(&perms)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO rootcx_system.rbac_assignments (user_id, role) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(sa)
        .bind(&role)
        .execute(&mut *tx)
        .await?;
    let cred = mint_credential(&mut *tx, sa, "deploy", body.expires_in_days).await?;
    tx.commit().await?;

    Ok((StatusCode::CREATED, Json(json!({
        "clientId": sa,
        "clientSecret": cred.key,
        "credentialId": cred.id,
        "expiresAt": cred.expires_at.to_rfc3339(),
    }))))
}
