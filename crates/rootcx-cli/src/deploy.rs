use std::path::Path;

use anyhow::{Context, Result};
use rootcx_types::AppManifest;

use crate::{archive, bun, session};

pub async fn run() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let raw = std::fs::read_to_string(cwd.join("manifest.json"))
        .with_context(|| format!("no manifest.json in {}. Run `rootcx new <name>` first", cwd.display()))?;
    let manifest: AppManifest = serde_json::from_str(&raw).context("invalid manifest.json")?;
    let app_id = &manifest.app_id;
    let session = session::current()?;

    if cwd.join("package.json").exists() {
        let bun = bun::ensure().await?;
        if !cwd.join("node_modules").exists() {
            println!("→ installing dependencies");
            bun::exec(&bun, &cwd, &["install"], &[]).await?;
        }
        if cwd.join("src").exists() {
            println!("→ building frontend");
            let base_flag = format!("--base=/apps/{app_id}/");
            bun::exec(&bun, &cwd, &["run", "build", "--", &base_flag], &[("VITE_ROOTCX_URL", &session.url)]).await?;
        }
    }

    // Authenticate after the build so it cannot outlive the short-lived access token.
    let client = session.connect().await?;
    let plan = plan_deploy(&cwd);
    if plan.warn_missing_dist {
        eprintln!("⚠ package.json without dist/: the frontend is not uploaded");
    }
    println!("→ installing manifest ({app_id})");
    client.install_app(&manifest).await.context("install_app failed")?;

    // Core restarts the worker as part of a backend deploy.
    if plan.backend {
        let tar = archive::pack_dir(&cwd, Path::new("backend"))?;
        println!("→ uploading backend ({} bytes)", tar.len());
        client.deploy_app(app_id, tar).await.context("deploy_app failed")?;
    }
    if plan.frontend {
        let tar = archive::pack_dir(&cwd, Path::new("dist"))?;
        println!("→ uploading frontend ({} bytes)", tar.len());
        client.deploy_frontend(app_id, tar).await.context("deploy_frontend failed")?;
    }

    println!("✓ deployed {app_id}");
    Ok(())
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
