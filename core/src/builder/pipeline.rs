use super::{
    files::{self, Files},
    release,
};
use crate::{api_error::ApiError, routes::SharedRuntime};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

pub(super) const FINISH_CANCELLATION: &str =
    "UPDATE rootcx_system.source_runs SET status='interrupted',phase='cancelled',error_code='CANCELLED',
     message='Request cancelled.',updated_at=now() WHERE id=$1 AND status='coding' AND phase='cancelling'";

pub struct Runner {
    pub(super) url: String,
    pub(super) token: String,
}

pub(super) fn http_client(timeout: Duration) -> Result<reqwest::Client, ApiError> {
    let mut client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    if let Ok(path) = std::env::var("ROOTCX_BUILDER_CA_FILE") {
        let pem = std::fs::read(path)
            .map_err(|_| ApiError::Unavailable("builder CA file cannot be read".into()))?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem)
            .map_err(|_| ApiError::Unavailable("invalid builder CA certificate".into()))?;
        if certificates.is_empty() {
            return Err(ApiError::Unavailable("builder CA bundle is empty".into()));
        }
        for certificate in certificates {
            client = client.add_root_certificate(certificate);
        }
    }
    client
        .build()
        .map_err(|e| ApiError::Internal(e.to_string()))
}
impl Runner {
    pub fn configured() -> Result<Self, ApiError> {
        let url = std::env::var("ROOTCX_BUILDER_URL")
            .map_err(|_| ApiError::Unavailable("application builder is not configured".into()))?;
        let parsed = url::Url::parse(&url)
            .map_err(|_| ApiError::Unavailable("invalid builder URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(ApiError::Unavailable("invalid builder URL".into()));
        }
        let token = std::env::var("ROOTCX_BUILDER_TOKEN")
            .ok()
            .filter(|s| s.len() >= 32)
            .ok_or_else(|| {
                ApiError::Unavailable("builder authentication is not configured".into())
            })?;
        Ok(Self { url, token })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Built {
    files: Files,
    frontend: String,
    summary: String,
}

pub async fn execute(
    rt: SharedRuntime,
    runner: Runner,
    id: Uuid,
    app: String,
    user: Uuid,
    _base: String,
    prompt: String,
) {
    // The transaction owns a cross-process lease; cancellation/connection loss releases it.
    let mut lease = match rt.pool().begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error=?e,"builder lease unavailable");
            return;
        }
    };
    let claimed: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,73422))")
            .bind(id.to_string())
            .fetch_one(&mut *lease)
            .await
            .unwrap_or(false);
    if !claimed {
        return;
    }
    let base = match super::conversations::claim(&rt, id, &app).await {
        Ok(Some(base)) => base,
        Ok(None) => return,
        Err(error) => {
            tracing::error!(run_id=%id, error=?error,"builder admission failed");
            return;
        }
    };
    let result = tokio::select! {
        result = tokio::time::timeout(
        Duration::from_secs(1200),
        process(&rt, runner, id, &app, user, &base, &prompt),
    )
    => result,
        _ = rt.shutdown_token().cancelled() => Ok(Err(ApiError::Unavailable("Core is shutting down".into()))),
        error = watch_lease(&mut lease) => Ok(Err(error)),
    };
    let error = match result {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("{e:?}"),
        Err(_) => "application change timed out".into(),
    };
    let (code, message) = failure(&error);
    let failed = sqlx::query("UPDATE rootcx_system.source_runs SET status=CASE WHEN status='publishing' THEN 'needs_recovery' ELSE 'failed' END,error=$2,error_code=CASE WHEN status='publishing' THEN 'PUBLICATION_RECOVERY_REQUIRED' ELSE $4 END,message=CASE WHEN status='publishing' THEN 'Publication needs recovery before continuing.' ELSE $3 END,updated_at=now() WHERE id=$1 AND status IN ('coding','publishing') AND phase<>'cancelling'")
        .bind(id).bind(&error).bind(message).bind(code).execute(rt.pool()).await;
    if matches!(failed, Ok(ref result) if result.rows_affected() == 0)
        && sqlx::query(FINISH_CANCELLATION)
            .bind(id)
            .execute(rt.pool())
            .await
            .is_ok_and(|r| r.rows_affected() == 1)
    {
        return;
    }
    tracing::error!(run_id=%id, app_id=%app, error=%error, "application change failed");
}

pub(super) fn failure(error: &str) -> (&'static str, &'static str) {
    let cases = [
        ("AI_CREDITS_EXHAUSTED", "AI_CREDITS_EXHAUSTED", "Insufficient AI credits. Refill and retry."),
        ("AI_CONFIGURATION", "AI_CONFIGURATION", "The AI service configuration needs attention."),
        ("AI_UNAVAILABLE", "AI_UNAVAILABLE", "The AI service is temporarily unavailable. Retry later."),
        ("BUILDER_BUSY", "BUILDER_BUSY", "The builder is busy. Retry later."),
        ("AI_LIMIT_REACHED", "AI_LIMIT_REACHED", "The AI execution limit was reached. Try a smaller request."),
        ("BUILD_TIMEOUT", "BUILD_TIMEOUT", "The change timed out. You can retry."),
        ("timed out", "BUILD_TIMEOUT", "The change timed out. You can retry."),
        ("builder transport", "BUILDER_UNAVAILABLE", "The builder is temporarily unavailable. Retry later."),
        ("BUILD_FAILED", "BUILD_FAILED", "The change failed validation. Your application was not modified."),
        ("agent produced no source change", "NO_SOURCE_CHANGE", "No source change was produced. Clarify the request and retry."),
    ];
    cases.iter().find_map(|(pattern, code, message)| error.contains(pattern).then_some((*code, *message)))
        .unwrap_or(("BUILD_INTERNAL", "The change could not be completed. The diagnostic was recorded."))
}

async fn watch_lease(lease: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> ApiError {
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        match tokio::time::timeout(
            Duration::from_secs(10),
            sqlx::query("SELECT 1").execute(&mut **lease),
        )
        .await
        {
            Ok(Ok(_)) => {}
            _ => return ApiError::Unavailable("application change lease was lost".into()),
        }
    }
}

async fn state(rt: &SharedRuntime, id: Uuid, status: &str, message: &str) -> Result<(), ApiError> {
    sqlx::query(
        "UPDATE rootcx_system.source_runs SET status=$2,phase=$2,message=$3,updated_at=now() WHERE id=$1",
    )
    .bind(id)
    .bind(status)
    .bind(message)
    .execute(rt.pool())
    .await?;
    Ok(())
}

// Observe the durable request across Core processes. Dropping request_build
// closes its HTTP stream, which aborts the upstream session in the builder.
async fn wait_for_stop(rt: &SharedRuntime, id: Uuid) -> Result<(), ApiError> {
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let stopping: bool = sqlx::query_scalar(
            "SELECT phase='cancelling' FROM rootcx_system.source_runs WHERE id=$1",
        )
        .bind(id)
        .fetch_one(rt.pool())
        .await?;
        if stopping {
            return Ok(());
        }
    }
}

async fn request_build(
    rt: &SharedRuntime,
    client: &reqwest::Client,
    runner: &Runner,
    id: Uuid,
    app: &str,
    base: &str,
    conversation: Option<Uuid>,
    prompt: &str,
    narration_prompt: &str,
    sources: &Files,
    exact: bool,
) -> Result<Built, ApiError> {
    let (path, body) = if exact {
        (
            "compile",
            json!({"runId":id,"appId":app,"baseCommit":base,"files":sources}),
        )
    } else {
        (
            "build",
            json!({"runId":id,"appId":app,"baseCommit":base,"prompt":prompt,"narrationPrompt":narration_prompt,"conversationId":conversation,"files":sources}),
        )
    };
    let mut response = client
        .post(format!("{}/{path}", runner.url.trim_end_matches('/')))
        .bearer_auth(&runner.token)
        .header("accept", "application/x-ndjson")
        .json(&body)
        .send()
        .await
        .map_err(|e| ApiError::Unavailable(format!("builder transport: {e}")))?;
    if response.status() == reqwest::StatusCode::PAYMENT_REQUIRED {
        return Err(ApiError::Unavailable("AI_CREDITS_EXHAUSTED".into()));
    }
    if !response.status().is_success() {
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| ApiError::Unavailable(e.to_string()))?
        {
            if body.len() + chunk.len() > 4096 {
                break;
            }
            body.extend_from_slice(&chunk);
        }
        // Keep only known codes; runner diagnostics may contain source or credentials.
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let code = match payload["error"].as_str().unwrap_or("") {
            code @ ("AI_UNAVAILABLE" | "AI_CONFIGURATION" | "AI_LIMIT_REACHED" | "BUILD_FAILED"
            | "BUILD_TIMEOUT") => code,
            _ if status == reqwest::StatusCode::SERVICE_UNAVAILABLE => "BUILDER_BUSY",
            _ if status == reqwest::StatusCode::GATEWAY_TIMEOUT => "BUILD_TIMEOUT",
            _ => "BUILD_FAILED",
        };
        return Err(ApiError::Unavailable(code.into()));
    }
    let streaming = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/x-ndjson"));
    let mut bytes = Vec::new();
    let mut scanned = 0;
    let mut completed = None;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ApiError::Unavailable(format!("builder transport: {e}")))?
    {
        if bytes.len() + chunk.len() > 160 * 1024 * 1024 {
            return Err(ApiError::BadRequest("build output too large".into()));
        }
        bytes.extend_from_slice(&chunk);
        if streaming {
            while let Some(offset) = bytes[scanned..].iter().position(|b| *b == b'\n') {
                let end = scanned + offset;
                let event: serde_json::Value = serde_json::from_slice(&bytes[..end])
                    .map_err(|e| ApiError::BadRequest(format!("invalid builder event: {e}")))?;
                match event["type"].as_str() {
                    Some("progress") if completed.is_none() => {
                        if matches!(
                            event["phase"].as_str(),
                            Some(
                                "understanding" | "editing" | "checking" | "repairing" | "waiting"
                            )
                        ) {
                            let message = event["message"]
                                .as_str()
                                .filter(|s| !s.is_empty() && s.len() <= 1200);
                            sqlx::query("UPDATE rootcx_system.source_runs SET phase=$2,message=COALESCE($3,message),updated_at=now() WHERE id=$1 AND status='coding' AND phase<>'cancelling'")
                                .bind(id).bind(event["phase"].as_str()).bind(message).execute(rt.pool()).await?;
                        }
                    }
                    Some("result") if completed.is_none() => {
                        let mut result = event;
                        result.as_object_mut().unwrap().remove("type");
                        completed = Some(serde_json::from_value::<Built>(result).map_err(|e| {
                            ApiError::BadRequest(format!("invalid builder result: {e}"))
                        })?);
                    }
                    Some("error") => {
                        let code = match event["error"].as_str().unwrap_or("") {
                            code @ ("AI_CREDITS_EXHAUSTED"
                            | "AI_UNAVAILABLE"
                            | "AI_CONFIGURATION"
                            | "AI_LIMIT_REACHED"
                            | "BUILD_FAILED"
                            | "BUILD_TIMEOUT") => code,
                            _ => "BUILD_FAILED",
                        };
                        return Err(ApiError::Unavailable(code.into()));
                    }
                    _ => return Err(ApiError::BadRequest("invalid builder event order".into())),
                }
                bytes.drain(..=end);
                scanned = 0;
            }
            scanned = bytes.len();
        }
    }
    let built: Built = if streaming {
        if !bytes.is_empty() {
            return Err(ApiError::Unavailable(
                "builder transport ended mid-event".into(),
            ));
        }
        completed
            .ok_or_else(|| ApiError::Unavailable("builder transport ended without result".into()))?
    } else {
        serde_json::from_slice(&bytes)
            .map_err(|e| ApiError::BadRequest(format!("invalid builder response: {e}")))?
    };
    Ok(built)
}

pub(super) async fn stage(
    root: &std::path::Path,
    id: Uuid,
    base: &str,
    sources: &Files,
) -> Result<String, ApiError> {
    let workspace = root.join(".git").join("builds").join(id.to_string());
    tokio::fs::create_dir_all(workspace.parent().unwrap())
        .await
        .map_err(files::io)?;
    files::git(
        root,
        &[
            "worktree",
            "add",
            "--detach",
            workspace.to_str().unwrap(),
            base,
        ],
    )
    .await?;
    let result = async {
        // Clear tracked files only; the Core-owned .git worktree link remains untouched.
        files::git(
            &workspace,
            &["rm", "-r", "--force", "--ignore-unmatch", "--", "."],
        )
        .await?;
        files::write(&workspace, sources).await?;
        files::commit(&workspace, &format!("Application change {id}")).await
    }
    .await;
    let _ = files::git(
        root,
        &["worktree", "remove", "--force", workspace.to_str().unwrap()],
    )
    .await;
    result
}

async fn process(
    rt: &SharedRuntime,
    runner: Runner,
    id: Uuid,
    app: &str,
    user: Uuid,
    base: &str,
    prompt: &str,
) -> Result<(), ApiError> {
    let root = rt.data_dir().join("sources").join(app);
    let before = files::snapshot(&root, base).await?;
    let client = http_client(Duration::from_secs(1000))?;
    let (conversation,candidate): (Option<Uuid>,Option<String>) =
        sqlx::query_as("SELECT conversation_id,CASE WHEN external_installation IS NOT NULL THEN commit_id END FROM rootcx_system.source_runs WHERE id=$1")
            .bind(id)
            .fetch_one(rt.pool())
            .await?;
    let mut sources = match &candidate {
        Some(commit) => {
            super::sync::verify_publication(rt, id, app, base, commit).await?;
            let snapshot=files::snapshot(&root, commit).await?;
            if before.contains_key("backend/index.ts") && !snapshot.contains_key("backend/index.ts") {
                return Err(ApiError::BadRequest("BUILD_FAILED: cannot silently remove a deployed backend".into()));
            }
            snapshot
        }
        None => before.clone(),
    };
    let mut request = prompt.to_owned();
    let mut attempt = 0;
    let built = loop {
        let build = request_build(
            rt,
            &client,
            &runner,
            id,
            app,
            base,
            conversation,
            &request,
            prompt,
            &sources,
            candidate.is_some(),
        );
        let built = tokio::select! {
            result = build => result?,
            result = wait_for_stop(rt, id), if conversation.is_some() && candidate.is_none() => {
                result?;
                return Err(ApiError::Conflict("change cancelled".into()));
            }
        };
        if candidate.is_some() && built.files != sources {
            return Err(ApiError::BadRequest(
                "BUILD_FAILED: compiler modified submitted sources".into(),
            ));
        }
        // Validate before staging or installing anything. Repair the rejected sources,
        // while keeping the published base and the user's conversation unchanged.
        files::decode(&built.files)?;
        match files::manifest(&built.files, app) {
            Ok(_) => break built,
            Err(ApiError::BadRequest(diagnostic)) if candidate.is_none() && attempt < 2 => {
                attempt += 1;
                sqlx::query("UPDATE rootcx_system.source_runs SET phase='repairing',message=$2,updated_at=now() WHERE id=$1 AND status='coding' AND phase<>'cancelling'")
                    .bind(id).bind("J’ai repéré un point à ajuster. Je le corrige avant de continuer.").execute(rt.pool()).await?;
                request = format!(
                    "Core rejected the generated manifest before publication. Repair the current source files according to the RootCX documentation, preserving the original user request below. Do not deploy independently. Core validation diagnostic:\n{}\nOriginal user request:\n{prompt}",
                    diagnostic.chars().take(12000).collect::<String>()
                );
                sources = built.files;
            }
            Err(error) => return Err(error),
        }
    };
    // A response can race the stop request. Seal the row before writing any
    // Git objects, backups or deployment artifacts, even on a no-change reply.
    if candidate.is_none() {
        let answered = before == built.files;
        let sealed = sqlx::query(
            "UPDATE rootcx_system.source_runs SET
             status=CASE WHEN $2 THEN 'succeeded' ELSE 'coding' END,
             phase=CASE WHEN $2 THEN 'answered' ELSE 'finalizing' END,
             message=CASE WHEN $2 THEN $3 ELSE message END,updated_at=now()
             WHERE id=$1 AND status='coding' AND phase<>'cancelling'",
        )
        .bind(id)
        .bind(answered)
        .bind(built.summary.chars().take(2000).collect::<String>())
        .execute(rt.pool())
        .await?;
        if sealed.rows_affected() == 0 {
            return Err(ApiError::Conflict("change cancelled".into()));
        }
        if answered {
            return Ok(());
        }
    }
    let frontend = STANDARD
        .decode(&built.frontend)
        .map_err(|_| ApiError::BadRequest("invalid frontend archive".into()))?;
    release::validate_archive(&frontend)?;
    let commit = if let Some(commit) = candidate {
        commit
    } else {
        let commit = stage(&root, id, base, &built.files).await?;
        files::git(
            &root,
            &["update-ref", &format!("refs/changes/{id}"), &commit],
        )
        .await?;
        commit
    };
    let prepared = root.join(".git").join("prepared").join(id.to_string());
    tokio::fs::create_dir_all(&prepared)
        .await
        .map_err(files::io)?;
    tokio::fs::write(prepared.join("frontend.tar.gz"), &frontend)
        .await
        .map_err(files::io)?;
    sqlx::query("UPDATE rootcx_system.source_runs SET commit_id=$2,updated_at=now() WHERE id=$1")
        .bind(id)
        .bind(&commit)
        .execute(rt.pool())
        .await?;
    backup(&client, &root, app, &commit).await?;
    // Re-check live authority after the potentially long model/build phase.
    if !crate::auth::identity::principal_enabled(rt.pool(), user).await {
        return Err(ApiError::Forbidden("requester is no longer active".into()));
    }
    for perm in ["admin:apps.deploy", "admin:apps.install"] {
        crate::governance::authority::require_perm(rt.pool(), user, perm).await?;
    }
    state(
        rt,
        id,
        "publishing",
        "J’applique et vérifie votre modification.",
    )
    .await?;
    finish(
        rt,
        id,
        app,
        user,
        base,
        &commit,
        &built.files,
        frontend,
        &built.summary,
    )
    .await?;
    Ok(())
}

async fn finish(
    rt: &SharedRuntime,
    id: Uuid,
    app: &str,
    user: Uuid,
    base: &str,
    commit: &str,
    sources: &Files,
    frontend: Vec<u8>,
    summary: &str,
) -> Result<(), ApiError> {
    let root = rt.data_dir().join("sources").join(app);
    let manifest = files::manifest(sources, app)?;
    super::sync::verify_publication(rt, id, app, base, commit).await?;
    release::publish(rt, app, user, &manifest, sources, frontend).await?;
    // Publication recovery may resume after the Git ref moved but before SQL committed.
    let current = String::from_utf8(files::git(&root, &["rev-parse", "main"]).await?).unwrap();
    if current.trim() != commit {
        files::git(&root, &["update-ref", "refs/heads/main", commit, base]).await?;
    }
    files::git(&root, &["reset", "--hard", commit]).await?;
    let mut tx = rt.pool().begin().await?;
    let updated=sqlx::query("UPDATE rootcx_system.source_projects SET head_commit=$2,deployed_commit=$2 WHERE app_id=$1 AND head_commit IN ($2,$3)")
        .bind(app).bind(commit).bind(base).execute(&mut *tx).await?;
    if updated.rows_affected() != 1 {
        return Err(ApiError::Conflict(
            "source revision changed during publication".into(),
        ));
    }
    let summary = if summary.trim().is_empty() {
        "Votre application a été mise à jour."
    } else {
        summary
    };
    sqlx::query("UPDATE rootcx_system.source_runs SET status='succeeded',message=$2,error=NULL,error_code=NULL,updated_at=now() WHERE id=$1")
        .bind(id).bind(summary.chars().take(2000).collect::<String>()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn resume(
    rt: SharedRuntime,
    id: Uuid,
    app: String,
    user: Uuid,
    base: String,
    commit: String,
) {
    let recovery = async {
        let mut lease = rt.pool().begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,73422))")
            .bind(id.to_string())
            .execute(&mut *lease)
            .await?;
        let root = rt.data_dir().join("sources").join(&app);
        let sources = files::snapshot(&root, &commit).await?;
        let frontend = tokio::fs::read(
            root.join(".git/prepared")
                .join(id.to_string())
                .join("frontend.tar.gz"),
        )
        .await
        .map_err(files::io)?;
        if !crate::auth::identity::principal_enabled(rt.pool(), user).await {
            return Err(ApiError::Forbidden("requester disabled".into()));
        }
        for perm in ["admin:apps.deploy", "admin:apps.install"] {
            crate::governance::authority::require_perm(rt.pool(), user, perm).await?;
        }
        tokio::select! {
            result = finish(&rt, id, &app, user, &base, &commit, &sources, frontend, "") => result,
            error = watch_lease(&mut lease) => Err(error),
        }
    };
    let result = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(1200), recovery) =>
            result.unwrap_or_else(|_| Err(ApiError::Unavailable("publication recovery timed out".into()))),
        _ = rt.shutdown_token().cancelled() => Err(ApiError::Unavailable("Core is shutting down".into())),
    };
    if let Err(e) = result {
        tracing::error!(run_id=%id,error=?e,"publication recovery failed");
        let _=sqlx::query("UPDATE rootcx_system.source_runs SET status='needs_recovery',error=$2,error_code='PUBLICATION_RECOVERY_REQUIRED',message='Publication needs recovery before continuing.',updated_at=now() WHERE id=$1").bind(id).bind(format!("{e:?}")).execute(rt.pool()).await;
    }
}

pub(super) async fn backup(
    client: &reqwest::Client,
    root: &std::path::Path,
    app: &str,
    commit: &str,
) -> Result<(), ApiError> {
    let url = match std::env::var("ROOTCX_BUILDER_BACKUP_URL") {
        Ok(url) => url,
        Err(_)
            if std::env::var("ROOTCX_BUILDER_ALLOW_UNBACKED_SOURCES").as_deref() == Ok("true") =>
        {
            return Ok(());
        }
        Err(_) => {
            return Err(ApiError::Unavailable(
                "source backup must be configured before publishing".into(),
            ));
        }
    };
    let url =
        url::Url::parse(&url).map_err(|_| ApiError::Unavailable("invalid backup URL".into()))?;
    let local_http = std::env::var("ROOTCX_BUILDER_ALLOW_LOCAL_HTTP").as_deref() == Ok("true")
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if (url.scheme() != "https" && !local_http)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ApiError::Unavailable(
            "backup requires an HTTPS object receiver".into(),
        ));
    }
    let file = root.join(".git").join(format!("{commit}.bundle"));
    files::git(root, &["bundle", "create", file.to_str().unwrap(), "--all"]).await?;
    let bytes = tokio::fs::read(&file).await.map_err(files::io)?;
    let token = std::env::var("ROOTCX_BUILDER_BACKUP_TOKEN")
        .map_err(|_| ApiError::Unavailable("backup authentication missing".into()))?;
    use sha2::{Digest, Sha256};
    let checksum = hex::encode(Sha256::digest(&bytes));
    let expected_size = bytes.len() as u64;
    let response = client
        .put(format!(
            "{}/{app}/{commit}.bundle",
            url.as_str().trim_end_matches('/')
        ))
        .bearer_auth(token)
        .header("content-type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .map_err(|e| ApiError::Unavailable(format!("source backup failed: {e}")))?;
    if !response.status().is_success() {
        return Err(ApiError::Unavailable(
            "source backup was not acknowledged".into(),
        ));
    }
    let receipt: serde_json::Value = response
        .json()
        .await
        .map_err(|_| ApiError::Unavailable("invalid backup receipt".into()))?;
    if receipt["sha256"].as_str() != Some(&checksum)
        || receipt["bytes"].as_u64() != Some(expected_size)
    {
        return Err(ApiError::Unavailable(
            "backup checksum was not acknowledged".into(),
        ));
    }
    let _ = tokio::fs::remove_file(file).await;
    Ok(())
}
