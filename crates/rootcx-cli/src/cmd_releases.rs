//! The releases Core keeps for an app, and the return to the one before.

use anyhow::{Context, Result};
use rootcx_types::AppManifest;
use rootcx_types::release::ReleaseInfo;

use crate::{deploy, diff, session};

pub async fn list(app_id: Option<String>) -> Result<()> {
    let app_id = resolve(app_id)?;
    let releases = session::connect().await?.list_releases(&app_id).await.context("list releases")?;
    if releases.is_empty() {
        println!("no release of {app_id} yet: `rootcx deploy` creates one");
    }
    for release in &releases {
        let by = release.activated_by.as_deref().map(|b| format!(" by {b}")).unwrap_or_default();
        println!("{} {}  {}{by}", if release.active { "*" } else { " " }, describe(release), release.activated_at);
    }
    Ok(())
}

pub async fn rollback(app_id: Option<String>, accept_data_loss: bool) -> Result<()> {
    let app_id = resolve(app_id)?;
    let client = session::connect().await?;
    let release = client
        .rollback_release(&app_id, diff::accepts_data_loss(accept_data_loss))
        .await
        .map_err(deploy::explain)
        .context("rollback failed")?;
    println!("✓ {app_id} runs {} again", describe(&release));
    Ok(())
}

/// The digest, then the Git ref and commit a pipeline deployed it from.
fn describe(release: &ReleaseInfo) -> String {
    let commit = release.commit.as_deref().map(|c| c.get(..12).unwrap_or(c));
    match (release.git_ref.as_deref(), commit) {
        (Some(r), Some(c)) => format!("{} ({r} {c})", release.digest),
        (Some(s), None) | (None, Some(s)) => format!("{} ({s})", release.digest),
        (None, None) => release.digest.clone(),
    }
}

/// The app named on the command line, or the one in this directory.
pub fn resolve(app_id: Option<String>) -> Result<String> {
    if let Some(app_id) = app_id {
        return Ok(app_id);
    }
    let manifest = std::fs::read("manifest.json").context("no manifest.json here: pass the app id")?;
    Ok(serde_json::from_slice::<AppManifest>(&manifest).context("invalid manifest.json")?.app_id)
}
