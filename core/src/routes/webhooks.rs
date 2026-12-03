use axum::Json;
use axum::extract::{Path, State};
use serde::Serialize;
use serde_json::{Value as JsonValue, json};
use uuid::Uuid;

use super::{SharedRuntime, pool};
use super::crud::validate_app_id;
use crate::api_error::ApiError;
use crate::auth::identity::Identity;
use crate::governance::authority::{resolve_permissions, has_permission};
use crate::webhooks;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WebhookResponse {
    id: Uuid,
    name: String,
    method: String,
    prefix: String,
    url: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

pub async fn list_webhooks(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path(app_id): Path<String>,
) -> Result<Json<JsonValue>, ApiError> {
    validate_app_id(&app_id)?;
    let db = pool(&rt);

    let (_, perms) = resolve_permissions(&db, identity.user_id).await?;
    if !has_permission(&perms, &format!("app:{app_id}:webhook.read")) {
        return Err(ApiError::Forbidden(format!("missing app:{app_id}:webhook.read")));
    }

    let rows = webhooks::list_webhooks(&db, &app_id).await?;

    let result: Vec<WebhookResponse> = rows.into_iter().map(|r| {
        let prefix = r.prefix.unwrap_or_else(|| r.token.chars().take(12).collect());
        let url = format!("/api/v1/hooks/{}...", &prefix);
        WebhookResponse {
            id: r.id,
            name: r.name,
            method: r.method,
            prefix,
            url,
            created_at: r.created_at,
        }
    }).collect();

    Ok(Json(json!(result)))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateUrl {
    expected_prefix: String,
}

pub async fn rotate_webhook_url(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path((app_id, id)): Path<(String, Uuid)>,
    Json(body): Json<RotateUrl>,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    validate_app_id(&app_id)?;
    let db = rt.pool();
    crate::governance::authority::require_perm(db, identity.user_id, "admin:secrets.manage").await?;
    crate::governance::authority::require_perm(db, identity.user_id, "admin:apps.deploy").await?;
    let token = webhooks::rotate_url(db, &app_id, id, &body.expected_prefix).await?
        .ok_or_else(|| ApiError::Conflict("webhook changed or missing; refresh the list".into()))?;
    tracing::info!(%app_id, webhook_id = %id, actor = %identity.user_id, "webhook URL rotated");
    Ok(([(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({ "url": format!("/api/v1/hooks/{token}") }))))
}
