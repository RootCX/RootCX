use std::path::Path;

use anyhow::{Context, Result, bail};
use rootcx_client::{ClientError, RuntimeClient};
use rootcx_types::AppManifest;
use rootcx_types::release::{self, Release};

use crate::{archive, bun, session};

/// Deploys a release built by `rootcx build`, or builds the current project first.
pub async fn run(release_file: Option<&Path>, accept_data_loss: bool) -> Result<()> {
    let release = match release_file {
        Some(path) => Release::from_bytes(&std::fs::read(path).with_context(|| format!("read {}", path.display()))?)?,
        None => build(&std::env::current_dir()?).await?,
    };
    // Authenticate after the build so it cannot outlive the short-lived access token.
    upload(&session::connect().await?, release, accept_data_loss).await
}

pub async fn build_to(out: &Path) -> Result<()> {
    let release = build(&std::env::current_dir()?).await?;
    let bytes = release.to_bytes()?;
    std::fs::write(out, &bytes).with_context(|| format!("write {}", out.display()))?;
    println!("✓ built {} {} → {}", release.manifest()?.app_id, release::digest(&bytes), out.display());
    Ok(())
}

/// Builds without credentials or Core URL: the frontend calls the Core that
/// serves it, so one release fits every environment.
pub async fn build(dir: &Path) -> Result<Release> {
    let manifest = std::fs::read(dir.join("manifest.json"))
        .with_context(|| format!("no manifest.json in {}. Run `rootcx new <name>` first", dir.display()))?;
    let app_id = serde_json::from_slice::<AppManifest>(&manifest).context("invalid manifest.json")?.app_id;
    let ci = std::env::var("CI").ok();

    if dir.join("package.json").exists() {
        let bun = bun::ensure().await?;
        if !dir.join("node_modules").exists() {
            println!("→ installing dependencies");
            bun::exec(&bun, dir, &install_args(dir, ci.as_deref())?, &[]).await?;
        }
        if dir.join("src").exists() {
            println!("→ building frontend");
            bun::exec(&bun, dir, &["run", "build", "--", &format!("--base=/apps/{app_id}/")], &[]).await?;
        }
    }
    let backend = dir.join("backend");
    if backend.join("package.json").exists() {
        // Core installs exactly what this lockfile pins.
        let mut args = install_args(&backend, ci.as_deref())?;
        args.push("--lockfile-only");
        println!("→ locking backend dependencies");
        bun::exec(&bun::ensure().await?, &backend, &args, &[]).await?;
    }

    let plan = plan_deploy(dir);
    if plan.warn_missing_dist {
        eprintln!("⚠ package.json without dist/: the frontend is not uploaded");
    }
    let pack = |include: bool, rel: &str| include.then(|| archive::pack_dir(dir, Path::new(rel))).transpose();
    Ok(Release { backend: pack(plan.backend, "backend")?, frontend: pack(plan.frontend, "dist")?, manifest })
}

/// Core refuses a manifest that would drop or convert columns holding values
/// unless `accept_data_loss`, before it changes anything.
pub async fn upload(client: &RuntimeClient, release: Release, accept_data_loss: bool) -> Result<()> {
    let manifest = release.manifest()?;
    let app_id = &manifest.app_id;
    let bytes = release.to_bytes()?;
    println!("→ deploying {app_id} {}", release::digest(&bytes));
    // A Core older than releases answers 404 here. Ask before uploading:
    // behind a proxy, its early 404 to an upload can come back as a 502.
    if let Err(ClientError::Api { status: 404, .. }) = client.list_releases(app_id).await {
        upload_steps(client, &manifest, release, accept_data_loss).await?;
    } else {
        let (commit, git_ref) = ci_source();
        let deploy = client.deploy_release(app_id, bytes, accept_data_loss, commit.as_deref(), git_ref.as_deref());
        deploy.await.map_err(explain)?;
    }
    println!("✓ deployed {app_id}");
    Ok(())
}

async fn upload_steps(client: &RuntimeClient, manifest: &AppManifest, release: Release, accept_data_loss: bool) -> Result<()> {
    let app_id = &manifest.app_id;
    client.install_app(manifest, accept_data_loss).await.map_err(explain)?;
    // Core restarts the worker as part of a backend deploy.
    if let Some(tar) = release.backend {
        println!("→ uploading backend ({} bytes)", tar.len());
        client.deploy_app(app_id, tar).await.context("deploy_app failed")?;
    }
    if let Some(tar) = release.frontend {
        println!("→ uploading frontend ({} bytes)", tar.len());
        client.deploy_frontend(app_id, tar).await.context("deploy_frontend failed")?;
    }
    Ok(())
}

/// Says how to accept a data loss Core refused.
pub fn explain(error: ClientError) -> anyhow::Error {
    match error {
        ClientError::Api { status: 409, message } if message.contains("would lose data") => anyhow::anyhow!(
            "{message}\nIf this loss is intended, run again with --accept-data-loss (ROOTCX_ACCEPT_DATA_LOSS=true in CI)"
        ),
        other => anyhow::Error::new(other).context("deploy failed"),
    }
}

/// The commit and ref a pipeline deploys, as GitHub Actions and GitLab CI expose them.
fn ci_source() -> (Option<String>, Option<String>) {
    let first = |names: [&str; 2]| names.into_iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()));
    (first(["GITHUB_SHA", "CI_COMMIT_SHA"]), first(["GITHUB_REF_NAME", "CI_COMMIT_REF_NAME"]))
}

/// In CI, dependencies come only from the committed lockfile, so every
/// environment deploys exactly what Git pins. `CI` follows the convention
/// shared by CI systems and package managers: set and not "false".
fn install_args(dir: &Path, ci: Option<&str>) -> Result<Vec<&'static str>> {
    let in_ci = ci.is_some_and(|v| !v.is_empty() && v != "false");
    if !in_ci {
        return Ok(vec!["install"]);
    }
    if !["bun.lock", "bun.lockb"].iter().any(|f| dir.join(f).is_file()) {
        bail!("no lockfile in {}: CI installs dependencies only from a committed lockfile. Run `bun install` there and commit bun.lock", dir.display());
    }
    Ok(vec!["install", "--frozen-lockfile"])
}

#[derive(Debug, PartialEq, Eq)]
pub struct DeployPlan {
    pub backend: bool,
    pub frontend: bool,
    pub warn_missing_dist: bool,
}

/// Decide what to upload based on the project layout.
pub fn plan_deploy(cwd: &Path) -> DeployPlan {
    let has_backend = cwd.join("backend").is_dir();
    let has_dist = cwd.join("dist").is_dir();
    let has_pkg = cwd.join("package.json").is_file();
    DeployPlan {
        backend: has_backend,
        frontend: has_dist,
        warn_missing_dist: !has_dist && has_pkg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_installs_only_from_a_committed_lockfile() {
        let cases = [
            ("local", None, None, "install"),
            ("CI=false", Some("false"), None, "install"),
            ("empty CI", Some(""), None, "install"),
            ("CI with bun.lock", Some("true"), Some("bun.lock"), "install --frozen-lockfile"),
            ("CI with legacy bun.lockb", Some("1"), Some("bun.lockb"), "install --frozen-lockfile"),
            ("CI without lockfile", Some("true"), None, "refused"),
            ("CI with a foreign lockfile", Some("true"), Some("package-lock.json"), "refused"),
        ];
        for (label, ci, lockfile, expected) in cases {
            let p = crate::testutil::scratch(&format!("deploy-install-{}", label.replace([' ', '='], "-")));
            if let Some(f) = lockfile {
                crate::testutil::touch(&p.join(f));
            }
            let got = match install_args(&p, ci) {
                Ok(args) => args.join(" "),
                Err(e) if e.to_string().contains("commit bun.lock") => "refused".into(),
                Err(e) => panic!("{label}: unexpected error {e}"),
            };
            assert_eq!(got, expected, "{label}");
        }
    }

    #[test]
    fn empty_dir_does_nothing() {
        let p = crate::testutil::scratch("deploy-empty");
        assert_eq!(
            plan_deploy(&p),
            DeployPlan { backend: false, frontend: false, warn_missing_dist: false }
        );
    }

    #[test]
    fn agent_only_project_uploads_backend() {
        let p = crate::testutil::scratch("deploy-agent");
        std::fs::create_dir_all(p.join("backend")).unwrap();
        assert_eq!(
            plan_deploy(&p),
            DeployPlan { backend: true, frontend: false, warn_missing_dist: false }
        );
    }

    #[test]
    fn built_app_uploads_frontend() {
        let p = crate::testutil::scratch("deploy-built");
        std::fs::create_dir_all(p.join("dist")).unwrap();
        crate::testutil::touch(&p.join("package.json"));
        let plan = plan_deploy(&p);
        assert!(plan.frontend);
        assert!(!plan.warn_missing_dist);
    }

    #[test]
    fn unbuilt_app_warns_about_missing_dist() {
        let p = crate::testutil::scratch("deploy-unbuilt");
        crate::testutil::touch(&p.join("package.json"));
        let plan = plan_deploy(&p);
        assert!(!plan.frontend);
        assert!(plan.warn_missing_dist, "should warn: user forgot to run build");
    }

    #[test]
    fn no_package_json_no_warning() {
        let p = crate::testutil::scratch("deploy-nopkg");
        std::fs::create_dir_all(p.join("backend")).unwrap();
        assert!(!plan_deploy(&p).warn_missing_dist);
    }

    #[test]
    fn full_app_agent_does_everything() {
        let p = crate::testutil::scratch("deploy-full");
        std::fs::create_dir_all(p.join("backend")).unwrap();
        std::fs::create_dir_all(p.join("dist")).unwrap();
        crate::testutil::touch(&p.join("package.json"));
        assert_eq!(
            plan_deploy(&p),
            DeployPlan { backend: true, frontend: true, warn_missing_dist: false }
        );
    }
}
