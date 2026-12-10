use std::collections::HashMap;
use std::sync::Arc;

use rootcx_types::release::ReleaseInfo;
use rootcx_types::{AppManifest, InstalledApp, OsStatus, SchemaVerification};
use serde_json::Value as JsonValue;

mod action_approvals;
pub use action_approvals::{
    ActionApproval, ActionApprovalRequest, ActionApprovalStatus, ActionApprovals,
};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("API error ({status}): {message}")]
    Api { status: u16, message: String },
}

/// Credentials that release exactly one app; `client_secret` is only ever returned once,
/// so the type has no `Debug` that could print it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployKey {
    pub client_id: String,
    pub client_secret: String,
    pub credential_id: String,
    pub expires_at: String,
}

#[derive(Clone)]
pub struct RuntimeClient {
    base_url: String,
    client: reqwest::Client,
    token: Arc<std::sync::RwLock<Option<String>>>,
}

impl RuntimeClient {
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
            token: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    fn api(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.base_url)
    }

    fn authed(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(ref t) = *self.token.read().unwrap() { req.bearer_auth(t) } else { req }
    }

    pub fn set_token(&self, token: Option<String>) {
        *self.token.write().unwrap() = token;
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn token(&self) -> Option<String> {
        self.token.read().unwrap().clone()
    }

    pub async fn is_available(&self) -> bool {
        self.client.get(format!("{}/health", self.base_url)).send().await.is_ok()
    }

    pub async fn status(&self) -> Result<OsStatus, ClientError> {
        let resp = self.authed(self.client.get(self.api("/status"))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    /// Client-credentials grant (RFC 6749 section 4.4): a service account's key for an access token.
    pub async fn client_credentials_token(&self, client_id: &str, client_secret: &str) -> Result<String, ClientError> {
        #[derive(serde::Deserialize)]
        struct AccessToken { access_token: String }
        let form = [("grant_type", "client_credentials"), ("client_id", client_id), ("client_secret", client_secret)];
        let resp = self.client.post(self.api("/auth/token")).form(&form).send().await?;
        Ok(check_response(resp).await?.json::<AccessToken>().await?.access_token)
    }

    pub async fn create_deploy_key(&self, app_id: &str, expires_in_days: Option<u32>) -> Result<DeployKey, ClientError> {
        let resp = self.authed(self.client.post(self.api(&format!("/apps/{app_id}/deploy-keys"))))
            .json(&serde_json::json!({ "expiresInDays": expires_in_days }))
            .send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn me(&self) -> Result<JsonValue, ClientError> {
        let resp = self.authed(self.client.get(self.api("/auth/me"))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn list_all_agents(&self) -> Result<Vec<JsonValue>, ClientError> {
        let resp = self.authed(self.client.get(self.api("/agents"))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn list_agent_sessions(&self, app_id: &str) -> Result<Vec<JsonValue>, ClientError> {
        let resp = self.authed(self.client.get(self.api(&format!("/apps/{app_id}/agent/sessions")))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn install_app(&self, manifest: &AppManifest, accept_data_loss: bool) -> Result<String, ClientError> {
        let mut req = self.client.post(self.api("/apps"));
        if accept_data_loss {
            req = req.query(&[("acceptDataLoss", "true")]);
        }
        let resp = self.authed(req).json(manifest).send().await?;
        extract_message(resp).await
    }

    pub async fn list_apps(&self) -> Result<Vec<InstalledApp>, ClientError> {
        let resp = self.authed(self.client.get(self.api("/apps"))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn uninstall_app(&self, app_id: &str) -> Result<(), ClientError> {
        let resp = self.authed(self.client.delete(self.api(&format!("/apps/{app_id}")))).send().await?;
        check_response(resp).await?;
        Ok(())
    }

    pub async fn get_app(&self, app_id: &str) -> Result<JsonValue, ClientError> {
        let resp = self.authed(self.client.get(self.api(&format!("/apps/{app_id}")))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn query_records(&self, app_id: &str, entity: &str, body: &JsonValue) -> Result<JsonValue, ClientError> {
        let resp = self
            .authed(self.client.post(self.api(&format!("/apps/{app_id}/collections/{entity}/query"))))
            .json(body)
            .send()
            .await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn list_records(&self, app_id: &str, entity: &str) -> Result<Vec<JsonValue>, ClientError> {
        let resp = self.authed(self.client.get(self.api(&format!("/apps/{app_id}/collections/{entity}")))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn create_record(&self, app_id: &str, entity: &str, data: &JsonValue) -> Result<JsonValue, ClientError> {
        let resp = self
            .authed(self.client.post(self.api(&format!("/apps/{app_id}/collections/{entity}"))))
            .json(data)
            .send()
            .await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn bulk_create_records(&self, app_id: &str, entity: &str, data: &[JsonValue]) -> Result<Vec<JsonValue>, ClientError> {
        let resp = self
            .authed(self.client.post(self.api(&format!("/apps/{app_id}/collections/{entity}/bulk"))))
            .json(&data)
            .send()
            .await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn get_record(&self, app_id: &str, entity: &str, id: &str) -> Result<JsonValue, ClientError> {
        let resp = self
            .authed(self.client.get(self.api(&format!("/apps/{app_id}/collections/{entity}/{id}"))))
            .send()
            .await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn update_record(
        &self,
        app_id: &str,
        entity: &str,
        id: &str,
        data: &JsonValue,
    ) -> Result<JsonValue, ClientError> {
        let resp = self
            .authed(self.client.patch(self.api(&format!("/apps/{app_id}/collections/{entity}/{id}"))))
            .json(data)
            .send()
            .await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn delete_record(&self, app_id: &str, entity: &str, id: &str) -> Result<(), ClientError> {
        let resp = self
            .authed(self.client.delete(self.api(&format!("/apps/{app_id}/collections/{entity}/{id}"))))
            .send()
            .await?;
        check_response(resp).await?;
        Ok(())
    }

    pub async fn verify_schema(&self, manifest: &AppManifest) -> Result<SchemaVerification, ClientError> {
        let resp = self.authed(self.client.post(self.api("/apps/schema/verify"))).json(manifest).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    /// Applies a release built by `rootcx build` in one request; Core keeps it
    /// for a rollback. `commit` and `git_ref` say what Git holds it.
    pub async fn deploy_release(
        &self,
        app_id: &str,
        release: Vec<u8>,
        accept_data_loss: bool,
        commit: Option<&str>,
        git_ref: Option<&str>,
    ) -> Result<ReleaseInfo, ClientError> {
        let part = reqwest::multipart::Part::bytes(release).mime_str("application/x-tar").map_err(ClientError::Http)?;
        let mut query = vec![("commit", commit), ("ref", git_ref)];
        query.push(("acceptDataLoss", accept_data_loss.then_some("true")));
        let query: Vec<_> = query.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).collect();
        let req = self.client.post(self.api(&format!("/apps/{app_id}/releases"))).query(&query);
        let resp = self.authed(req).multipart(reqwest::multipart::Form::new().part("archive", part)).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn list_releases(&self, app_id: &str) -> Result<Vec<ReleaseInfo>, ClientError> {
        let resp = self.authed(self.client.get(self.api(&format!("/apps/{app_id}/releases")))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    /// Applies again the release that was active before the current one.
    pub async fn rollback_release(&self, app_id: &str, accept_data_loss: bool) -> Result<ReleaseInfo, ClientError> {
        let mut req = self.client.post(self.api(&format!("/apps/{app_id}/releases/rollback")));
        if accept_data_loss {
            req = req.query(&[("acceptDataLoss", "true")]);
        }
        check_response(self.authed(req).send().await?).await?.json().await.map_err(Into::into)
    }

    pub async fn deploy_app(&self, app_id: &str, archive: Vec<u8>) -> Result<String, ClientError> {
        self.upload_archive(&format!("/apps/{app_id}/deploy"), archive).await
    }

    pub async fn deploy_frontend(&self, app_id: &str, archive: Vec<u8>) -> Result<String, ClientError> {
        self.upload_archive(&format!("/apps/{app_id}/frontend"), archive).await
    }

    async fn upload_archive(&self, path: &str, archive: Vec<u8>) -> Result<String, ClientError> {
        let part = reqwest::multipart::Part::bytes(archive)
            .mime_str("application/gzip")
            .map_err(ClientError::Http)?;
        let form = reqwest::multipart::Form::new().part("archive", part);
        let resp = self.authed(self.client.post(self.api(path))).multipart(form).send().await?;
        extract_message(resp).await
    }

    pub async fn start_worker(&self, app_id: &str) -> Result<String, ClientError> {
        self.worker_action(app_id, "start").await
    }

    pub async fn stop_worker(&self, app_id: &str) -> Result<String, ClientError> {
        self.worker_action(app_id, "stop").await
    }

    pub async fn worker_status(&self, app_id: &str) -> Result<String, ClientError> {
        let resp = self.authed(self.client.get(self.api(&format!("/apps/{app_id}/worker/status")))).send().await?;
        let body: JsonValue = check_response(resp).await?.json().await?;
        Ok(body["status"].as_str().unwrap_or("unknown").to_string())
    }

    pub async fn list_integrations(&self) -> Result<Vec<JsonValue>, ClientError> {
        let resp = self.authed(self.client.get(self.api("/integrations"))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn get_platform_env(&self) -> Result<HashMap<String, String>, ClientError> {
        let resp = self.authed(self.client.get(self.api("/platform/secrets/env"))).send().await?;
        let body: HashMap<String, String> = check_response(resp).await?.json().await?;
        Ok(body)
    }

    pub async fn list_platform_secrets(&self) -> Result<Vec<String>, ClientError> {
        let resp = self.authed(self.client.get(self.api("/platform/secrets"))).send().await?;
        check_response(resp).await?.json().await.map_err(Into::into)
    }

    pub async fn set_platform_secret(&self, key: &str, value: &str) -> Result<(), ClientError> {
        let body = serde_json::json!({ "key": key, "value": value });
        let resp = self.authed(self.client.post(self.api("/platform/secrets"))).json(&body).send().await?;
        check_response(resp).await?;
        Ok(())
    }

    pub async fn delete_platform_secret(&self, key: &str) -> Result<(), ClientError> {
        let resp = self.authed(self.client.delete(self.api(&format!("/platform/secrets/{key}")))).send().await?;
        check_response(resp).await?;
        Ok(())
    }

    async fn worker_action(&self, app_id: &str, action: &str) -> Result<String, ClientError> {
        let resp = self
            .authed(self.client.post(self.api(&format!("/apps/{app_id}/worker/{action}"))))
            .send()
            .await?;
        extract_message(resp).await
    }
}

async fn extract_message(resp: reqwest::Response) -> Result<String, ClientError> {
    let body: JsonValue = check_response(resp).await?.json().await?;
    Ok(body["message"].as_str().unwrap_or("ok").to_string())
}

async fn check_response(resp: reqwest::Response) -> Result<reqwest::Response, ClientError> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let body: JsonValue = resp.json().await.unwrap_or_default();
    let message = body["error"].as_str().unwrap_or("unknown error").to_string();
    Err(ClientError::Api { status, message })
}
