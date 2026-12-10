//! The generated pipelines against real Cores: a build with no credentials,
//! the same release promoted with each environment's deploy key, and data loss
//! accepted only explicitly.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use tokio::process::Command;

/// Runs the rootcx binary like a CI job: isolated HOME, no inherited ROOTCX_* variables.
async fn rootcx(home: &Path, cwd: &Path, args: &[&str], env: &[(String, String)]) -> String {
    let out = run_rootcx(home, cwd, args, env).await;
    assert!(out.status.success(), "rootcx {args:?} failed:\n{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

async fn run_rootcx(home: &Path, cwd: &Path, args: &[&str], env: &[(String, String)]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rootcx"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CI", "true")
        .env("ROOTCX_NO_UPDATE_CHECK", "1")
        .envs(env.iter().cloned())
        .output()
        .await
        .unwrap()
}

/// What `rootcx apps deploy-key create` prints, as the job's environment.
async fn deploy_key(core: &common::TestCore, app: &str) -> Vec<(String, String)> {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".rootcx")).unwrap();
    let session = json!({"url": core.base_url, "token": core.token("admin@test.local", true).await});
    std::fs::write(home.path().join(".rootcx/config.json"), session.to_string()).unwrap();
    let env_file = rootcx(home.path(), home.path(), &["apps", "deploy-key", "create", app], &[]).await;
    env_file.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect()
}

#[tokio::test]
async fn one_release_built_without_credentials_deploys_unchanged_to_every_environment() {
    let (staging, production) = tokio::join!(common::boot_core(), common::boot_core());
    let (staging_key, production_key) = tokio::join!(deploy_key(&staging, "shop"), deploy_key(&production, "shop"));

    let checkout = tempfile::tempdir().unwrap();
    let src = checkout.path();
    std::fs::create_dir_all(src.join("backend")).unwrap();
    std::fs::write(src.join("manifest.json"), json!({"appId": "shop", "name": "Shop"}).to_string()).unwrap();
    std::fs::write(src.join("backend/index.ts"), "serve({rpc: {ping: () => 'released'}});").unwrap();

    // Two build jobs on the same commit, in different places, at different times.
    let (build_home, other_checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    rootcx(build_home.path(), src, &["build", "--out", "release.tar"], &[]).await;
    std::fs::create_dir_all(other_checkout.path().join("backend")).unwrap();
    for f in ["manifest.json", "backend/index.ts"] {
        std::fs::copy(src.join(f), other_checkout.path().join(f)).unwrap();
    }
    rootcx(build_home.path(), other_checkout.path(), &["build", "--out", "release.tar"], &[]).await;
    let release = std::fs::read(src.join("release.tar")).unwrap();
    assert_eq!(release, std::fs::read(other_checkout.path().join("release.tar")).unwrap(), "same commit, same release");

    // Deploy jobs: only the release and the environment's key, no checkout.
    for (core, key) in [(&staging, &staging_key), (&production, &production_key)] {
        let job = tempfile::tempdir().unwrap();
        std::fs::write(job.path().join("release.tar"), &release).unwrap();
        rootcx(job.path(), job.path(), &["deploy", "release.tar"], key).await;

        let (status, body) = rpc(core, "shop", "ping").await;
        assert_eq!((status, body), (200, json!("released")), "{} must run the release", core.base_url);
    }
}

#[tokio::test]
async fn a_deploy_that_drops_stored_values_goes_through_only_when_the_pipeline_accepts_it() {
    let core = common::boot_core().await;
    let key = deploy_key(&core, "shop").await;
    let job = tempfile::tempdir().unwrap();
    let manifest = |fields: serde_json::Value| {
        let m = json!({"appId": "shop", "name": "Shop", "dataContract": [{"entityName": "items", "fields": fields}]});
        std::fs::write(job.path().join("manifest.json"), m.to_string()).unwrap();
    };
    let with = |name: &str, value: &str| [key.clone(), vec![(name.to_string(), value.to_string())]].concat();

    manifest(json!([{"name": "title", "type": "text"}, {"name": "notes", "type": "text"}]));
    rootcx(job.path(), job.path(), &["deploy"], &key).await;
    let created = reqwest::Client::new()
        .post(format!("{}/api/v1/apps/shop/collections/items", core.base_url))
        .bearer_auth(core.token("writer@test.local", true).await)
        .json(&json!({"title": "a", "notes": "keep me"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 201);

    manifest(json!([{"name": "title", "type": "text"}]));
    // What a pipeline renders for an unchecked "accept data loss" input.
    let refused = run_rootcx(job.path(), job.path(), &["deploy"], &with("ROOTCX_ACCEPT_DATA_LOSS", "false")).await;
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && stderr.contains("items.notes"), "the loss must fail the job:\n{stderr}");

    rootcx(job.path(), job.path(), &["deploy"], &with("ROOTCX_ACCEPT_DATA_LOSS", "true")).await;
}

#[tokio::test]
async fn a_rollback_returns_the_app_to_the_release_it_ran_before() {
    let core = common::boot_core().await;
    let key = deploy_key(&core, "shop").await;
    let job = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(job.path().join("backend")).unwrap();
    std::fs::write(job.path().join("manifest.json"), json!({"appId": "shop", "name": "Shop"}).to_string()).unwrap();
    for version in ["v1", "v2"] {
        let code = format!("serve({{rpc: {{ping: () => '{version}'}}}});");
        std::fs::write(job.path().join("backend/index.ts"), code).unwrap();
        let tagged = [key.clone(), vec![("GITHUB_REF_NAME".to_string(), version.to_string())]].concat();
        rootcx(job.path(), job.path(), &["deploy"], &tagged).await;
    }
    assert_eq!(rpc(&core, "shop", "ping").await, (200, json!("v2")));

    rootcx(job.path(), job.path(), &["rollback", "shop"], &key).await;
    assert_eq!(rpc(&core, "shop", "ping").await, (200, json!("v1")), "N-1 runs again");
    let releases = rootcx(job.path(), job.path(), &["releases", "shop"], &key).await;
    let active: Vec<&str> = releases.lines().filter(|l| l.starts_with('*')).collect();
    assert!(active.len() == 1 && active[0].contains("(v1)"), "v1 is the active release:\n{releases}");
}

static CALLS: AtomicUsize = AtomicUsize::new(0);

async fn rpc(core: &common::TestCore, app: &str, method: &str) -> (u16, serde_json::Value) {
    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/apps/{app}/rpc", core.base_url))
        .bearer_auth(core.token(&format!("{method}-{}@test.local", CALLS.fetch_add(1, Ordering::Relaxed)), true).await)
        .json(&json!({"method": method}))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap())
}
