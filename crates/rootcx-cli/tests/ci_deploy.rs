//! The generated pipelines in one test: a build with no credentials, then the
//! same release promoted to two Cores with their own deploy keys.

mod common;

use std::path::Path;

use serde_json::json;
use tokio::process::Command;

/// Runs the rootcx binary like a CI job: isolated HOME, no inherited ROOTCX_* variables.
async fn rootcx(home: &Path, cwd: &Path, args: &[&str], env: &[(String, String)]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_rootcx"))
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
        .unwrap();
    assert!(out.status.success(), "rootcx {args:?} failed:\n{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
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

async fn rpc(core: &common::TestCore, app: &str, method: &str) -> (u16, serde_json::Value) {
    let resp = reqwest::Client::new()
        .post(format!("{}/api/v1/apps/{app}/rpc", core.base_url))
        .bearer_auth(core.token(&format!("{method}@test.local"), true).await)
        .json(&json!({"method": method}))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json().await.unwrap())
}
