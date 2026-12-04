use super::{authorize, files, pipeline, release};
use crate::{api_error::ApiError, auth::identity::Identity, routes::SharedRuntime};
use axum::{
    Json,
    extract::{Path, State},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path as FsPath, time::Duration};
use uuid::Uuid;

pub(super) fn enabled() -> bool {
    std::env::var("ROOTCX_BUILDER_ROOT_PREVIEW").as_deref() == Ok("true")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Target {
    installation_id: Uuid,
    installed_site_url: Option<String>,
}

async fn revision(rt: &SharedRuntime, app: &str, install: Uuid) -> Result<String, ApiError> {
    sqlx::query_scalar("SELECT COALESCE(s.deployed_commit, s.head_commit) FROM rootcx_system.source_projects s JOIN rootcx_system.app_installations i ON i.app_id=s.app_id WHERE s.app_id=$1 AND i.id=$2 AND i.active")
        .bind(app).bind(install).fetch_optional(rt.pool()).await?
        .ok_or_else(|| ApiError::Conflict("installed source revision unavailable".into()))
}

async fn rebuild(
    app: &str,
    sources: &files::Files,
    installed_site_url: Option<&str>,
) -> Result<Vec<u8>, ApiError> {
    let runner = pipeline::Runner::configured()?;
    let client = pipeline::http_client(Duration::from_secs(900))?;
    let mut res = client
        .post(format!(
            "{}/rebuild-frontend",
            runner.url.trim_end_matches('/')
        ))
        .bearer_auth(runner.token)
        .json(&json!({"appId": app, "files": sources, "installedSiteUrl": installed_site_url}))
        .send()
        .await
        .map_err(|_| ApiError::Unavailable("builder unavailable".into()))?;
    if !res.status().is_success() {
        return Err(ApiError::Unavailable("frontend rebuild unavailable".into()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| ApiError::Unavailable("incomplete builder response".into()))?
    {
        if bytes.len() + chunk.len() > 68 * 1024 * 1024 {
            return Err(ApiError::BadRequest("frontend archive too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    #[derive(Deserialize)]
    struct Artifact<'a> {
        frontend: &'a str,
    }
    let artifact: Artifact = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::BadRequest("invalid builder response".into()))?;
    STANDARD
        .decode(artifact.frontend)
        .map_err(|_| ApiError::BadRequest("invalid frontend archive".into()))
}

// Reproducing the mounted build proves the sources correspond to the actual
// installed frontend, including first imports which have no deployed_commit.
const MOUNT_MISMATCH: &str = "mounted frontend differs from source build";

fn stage(app: &str, current: &FsPath, temp: &FsPath, archive: &[u8]) -> Result<(), ApiError> {
    let mut mounted_index = false;
    for (path, content) in release::archive_entries(archive)? {
        if let Ok(relative) = path.strip_prefix("root-preview") {
            let target = temp.join(relative);
            std::fs::create_dir_all(target.parent().unwrap()).map_err(files::io)?;
            std::fs::write(target, content).map_err(files::io)?;
        } else {
            let stored = std::fs::read(current.join(&path))
                .map_err(|_| ApiError::Conflict(MOUNT_MISMATCH.into()))?;
            let equal = if path == FsPath::new("index.html") {
                mounted_index = true;
                crate::platform_frontend::without_legacy(stored, app)
                    == crate::platform_frontend::without_legacy(content, app)
            } else {
                stored == content
            };
            if !equal {
                return Err(ApiError::Conflict(MOUNT_MISMATCH.into()));
            }
        }
    }
    if !mounted_index || !temp.join("index.html").is_file() || !temp.join("assets.json").is_file() {
        return Err(ApiError::BadRequest("incomplete root preview".into()));
    }
    Ok(())
}

pub(super) async fn prepare(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path(app): Path<String>,
    Json(target): Json<Target>,
) -> Result<Json<Value>, ApiError> {
    if !enabled() {
        return Err(ApiError::NotFound("root preview is disabled".into()));
    }
    authorize(&rt, &identity, &app).await?;
    if let Some(value) = &target.installed_site_url {
        let valid = value.len() <= 2048
            && url::Url::parse(value).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            });
        if !valid {
            return Err(ApiError::BadRequest("invalid public build URL".into()));
        }
    }
    let commit = revision(&rt, &app, target.installation_id).await?;
    let mounted = rt.data_dir().join("frontends").join(&app);
    let current = tokio::fs::canonicalize(&mounted).await.map_err(files::io)?;
    let dest = current.join("root-preview");
    if dest.join("assets.json").is_file() {
        return Ok(Json(json!({"ready": true})));
    }
    let mut lease = rt.pool().begin().await?;
    let acquired: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 73424))")
            .bind(&app)
            .fetch_one(&mut *lease)
            .await?;
    if !acquired {
        return Err(ApiError::Unavailable("preview build in progress".into()));
    }
    let sources = files::snapshot(&rt.data_dir().join("sources").join(&app), &commit).await?;
    let mut installed_site_url = None;
    loop {
        let archive = rebuild(&app, &sources, installed_site_url).await?;
        let _lifecycle = crate::governance::cross_app::lock_app_lifecycle(rt.pool(), &app).await?;
        authorize(&rt, &identity, &app).await?;
        if commit != revision(&rt, &app, target.installation_id).await?
            || current != tokio::fs::canonicalize(&mounted).await.map_err(files::io)?
        {
            return Err(ApiError::Conflict(
                "application changed during preview build".into(),
            ));
        }
        let staging = tempfile::Builder::new()
            .prefix(".preview-")
            .tempdir_in(current.parent().unwrap())
            .map_err(files::io)?;
        let (app, current, dest) = (app.clone(), current.clone(), dest.clone());
        let result = tokio::task::spawn_blocking(move || {
            stage(&app, &current, staging.path(), &archive)?;
            if dest.exists() {
                return Err(ApiError::Conflict(
                    "root preview path already exists".into(),
                ));
            }
            std::fs::rename(staging.path(), dest).map_err(files::io)
        })
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        // Older imports may have embedded their published address at build time.
        // The alternate recipe is accepted only by the same full artifact comparison.
        if installed_site_url.is_none()
            && target.installed_site_url.is_some()
            && matches!(&result, Err(ApiError::Conflict(message)) if message == MOUNT_MISMATCH)
        {
            installed_site_url = target.installed_site_url.as_deref();
            continue;
        }
        result?;
        break;
    }
    Ok(Json(json!({"ready": true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, path, *data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }
    #[test]
    fn backfill_preserves_the_installed_frontend_and_refuses_a_mismatched_asset() {
        let current = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let payload = archive(&[
            ("index.html", b"mounted"),
            ("main.js", b"app"),
            ("root-preview/index.html", b"root"),
            ("root-preview/assets.json", b"{}"),
        ]);
        std::fs::write(current.path().join("index.html"), b"mounted").unwrap();
        std::fs::write(current.path().join("main.js"), b"app").unwrap();
        stage("sample", current.path(), temp.path(), &payload).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("index.html")).unwrap(),
            b"root"
        );
        assert_eq!(
            std::fs::read(current.path().join("index.html")).unwrap(),
            b"mounted"
        );
        std::fs::write(current.path().join("main.js"), b"new release").unwrap();
        assert!(matches!(
            stage("sample", current.path(), temp.path(), &payload),
            Err(ApiError::Conflict(_))
        ));
    }
}
