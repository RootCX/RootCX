//! Real deploy/DB boundaries: app SQL is never executed or silently recorded.

mod harness;

use std::fs;
use std::path::Path;

use rootcx_core::app_migrations;
use serde_json::json;

fn write_migration(app_dir: &Path, name: &str, sql: &str) {
    let dir = app_dir.join("migrations");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), sql).unwrap();
}

#[tokio::test]
async fn pending_sql_is_refused_before_any_statement_or_bookkeeping() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("crm", "contacts").await;
    let app_dir = rt.runtime.data_dir().join("apps/crm");
    // The first file would succeed under the former owner runner; refusing only
    // dangerous-looking statements or failing partway through is insufficient.
    write_migration(
        &app_dir,
        "001_seed.sql",
        "INSERT INTO crm.contacts (first_name, last_name) VALUES ('injected', 'owner');",
    );
    write_migration(
        &app_dir,
        "002_owner.sql",
        "ALTER ROLE rootcx_app_executor BYPASSRLS;",
    );
    write_migration(&app_dir, "003_upper.SQL", "SELECT 1;");
    for _ in 0..2 {
        let error = app_migrations::run(rt.pool(), "crm", &app_dir)
            .await
            .unwrap_err();
        for expected in [
            "001_seed.sql",
            "002_owner.sql",
            "003_upper.SQL",
            "declarative manifest",
            "administrator",
            "No SQL was executed",
        ] {
            assert!(error.contains(expected), "missing {expected}: {error}");
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM crm.contacts")
        .fetch_one(rt.pool())
        .await
        .unwrap();
    assert_eq!(count, 0, "not even the first pending statement may execute");
    let ledger: bool =
        sqlx::query_scalar("SELECT to_regclass('crm.schema_migrations') IS NOT NULL")
            .fetch_one(rt.pool())
            .await
            .unwrap();
    assert!(!ledger, "refusal must not create bookkeeping");
    let bypass: bool = sqlx::query_scalar(
        "SELECT rolbypassrls FROM pg_roles WHERE rolname = 'rootcx_app_executor'",
    )
    .fetch_one(rt.pool())
    .await
    .unwrap();
    assert!(!bypass, "migration SQL must never acquire owner authority");
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_accepts_no_pending_files_and_preserves_legacy_history() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("crm", "contacts").await;
    let backend = b"serve({rpc: {ping: () => 'ready'}});";
    sqlx::raw_sql(
        "CREATE TABLE crm.schema_migrations (filename text PRIMARY KEY);
        INSERT INTO crm.schema_migrations VALUES ('001_old.sql');",
    )
    .execute(rt.pool())
    .await
    .unwrap();
    for extra in [
        None,
        Some(("migrations/README.txt", b"not SQL".as_slice())),
        Some((
            "migrations/001_old.sql",
            b"THIS MUST NEVER BE PARSED OR EXECUTED".as_slice(),
        )),
    ] {
        let mut files = vec![("index.ts", backend.as_slice())];
        files.extend(extra);
        let (status, body) = rt.deploy("crm", &harness::make_tar_gz(&files)).await;
        assert_eq!(status, 200, "no pending files: {body}");
        assert_eq!(body["migrationsApplied"], json!([]));
        let (status, body) = rt
            .post_json("/api/v1/apps/crm/rpc", &json!({"method": "ping"}))
            .await;
        assert_eq!(status, 200, "deployed backend must run: {body}");
    }
    let app_dir = rt.runtime.data_dir().join("apps/crm");
    write_migration(
        &app_dir,
        "002_pending.sql",
        "DELETE FROM crm.schema_migrations;",
    );
    let error = app_migrations::run(rt.pool(), "crm", &app_dir)
        .await
        .unwrap_err();
    assert!(error.contains("002_pending.sql"), "{error}");
    assert!(
        !error.contains("001_old.sql"),
        "only pending files should be reported: {error}"
    );
    let history: Vec<String> =
        sqlx::query_scalar("SELECT filename FROM crm.schema_migrations ORDER BY filename")
            .fetch_all(rt.pool())
            .await
            .unwrap();
    assert_eq!(
        history,
        ["001_old.sql"],
        "neither erase history nor mark pending files applied"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_refuses_pending_sql_before_install_scripts_and_worker_start() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("crm", "contacts").await;
    let archive = harness::make_tar_gz(&[
        (
            "index.ts",
            b"serve({rpc: {ping: () => 'should not start'}});",
        ),
        (
            "package.json",
            br#"{"scripts":{"preinstall":"touch install-ran"}}"#,
        ),
        (
            "migrations/001_audit.sql",
            b"CREATE TABLE crm.audit_trail (note text);",
        ),
    ]);
    let (status, body) = rt.deploy("crm", &archive).await;
    assert_eq!(status, 400, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("001_audit.sql") && error.contains("declarative manifest"),
        "{body}"
    );
    assert!(
        !rt.runtime.data_dir().join("apps/crm/install-ran").exists(),
        "pending SQL must be checked before install scripts"
    );
    assert!(
        rt.runtime
            .worker_manager()
            .worker_status("crm")
            .await
            .is_err(),
        "refused deploy must not spawn a worker"
    );
    // Staged deploys never publish refused archives. Existing files must still
    // be checked on manual/lazy starts and after a Core restart.
    let app_dir = rt.runtime.data_dir().join("apps/crm");
    assert!(
        !app_dir.join("index.ts").exists(),
        "refused backend must not be published"
    );
    write_migration(
        &app_dir,
        "001_audit.sql",
        "CREATE TABLE crm.audit_trail (note text);",
    );
    fs::write(
        app_dir.join("index.ts"),
        "serve({rpc: {ping: () => 'should not start'}});",
    )
    .unwrap();
    let error = rt
        .runtime
        .worker_manager()
        .start_app(rt.pool(), rt.runtime.secret_manager(), "crm")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("001_audit.sql"),
        "manual start must also refuse: {error}"
    );
    let table: bool = sqlx::query_scalar("SELECT to_regclass('crm.audit_trail') IS NOT NULL")
        .fetch_one(rt.pool())
        .await
        .unwrap();
    assert!(!table, "app SQL cannot execute through backend upload");
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_installs_dependencies_without_running_package_scripts() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("script_probe", "records").await;
    let app_dir = rt.runtime.data_dir().join("apps/script_probe");
    let root_marker = app_dir.join("root-install-ran");
    let dependency_marker = app_dir.join("dependency-install-ran");
    let marker_script = |path: &Path| format!(
        ": > '{}'", path.to_string_lossy().replace('\'', "'\\''"),
    );
    let package = json!({
        "name": "script-probe", "version": "1.0.0",
        "scripts": {"preinstall": marker_script(&root_marker)},
        "dependencies": {"local-probe": "file:./dependency"},
        "trustedDependencies": ["local-probe"]
    }).to_string();
    let dependency = json!({
        "name": "local-probe", "version": "1.0.0",
        "main": "index.js",
        "scripts": {"postinstall": marker_script(&dependency_marker)}
    }).to_string();
    let archive = harness::make_tar_gz(&[
        ("index.ts", b"import { value } from 'local-probe'; serve({rpc: {ping: () => value}});"),
        ("package.json", package.as_bytes()),
        ("dependency/package.json", dependency.as_bytes()),
        ("dependency/index.js", b"export const value = 'ready';"),
    ]);
    let (status, body) = rt.deploy("script_probe", &archive).await;
    assert_eq!(status, 200, "{body}");
    assert!(!root_marker.exists(), "root package scripts must not run with Core authority");
    assert!(!dependency_marker.exists(), "trusted dependency scripts must not run with Core authority");
    let (status, body) = rt
        .post_json("/api/v1/apps/script_probe/rpc", &json!({"method": "ping"}))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "ready", "installed dependency must be usable: {body}");
    rt.shutdown().await;
}

#[tokio::test]
async fn packaged_dependencies_survive_backend_activation() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("packaged", "records").await;
    // Registry and tarball dependencies go through Bun's package cache.
    let probe = harness::make_tar_gz(&[
        ("package/package.json", br#"{"name":"packaged-probe","version":"1.0.0","main":"index.js"}"#),
        ("package/index.js", b"export const value = 'packaged';"),
    ]);
    let archive = harness::make_tar_gz(&[
        ("index.ts", b"import { value } from 'packaged-probe'; serve({rpc: {ping: () => value}});"),
        ("package.json", br#"{"name":"packaged","version":"1.0.0","dependencies":{"packaged-probe":"file:./probe.tgz"}}"#),
        ("probe.tgz", &probe),
    ]);
    let (status, body) = rt.deploy("packaged", &archive).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = rt.post_json("/api/v1/apps/packaged/rpc", &json!({"method": "ping"})).await;
    assert_eq!((status.as_u16(), body), (200, json!("packaged")));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_installs_only_what_the_shipped_lockfile_pins() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("locked", "records").await;
    let source = tempfile::tempdir().unwrap();
    let package = |deps: serde_json::Value| json!({"name": "locked", "version": "1.0.0", "dependencies": deps}).to_string();
    let probe = |name: &str| json!({"name": name, "version": "1.0.0", "main": "index.js"}).to_string();
    let locked = package(json!({"local-probe": "file:./dependency"}));
    fs::create_dir_all(source.path().join("dependency")).unwrap();
    fs::write(source.path().join("package.json"), &locked).unwrap();
    fs::write(source.path().join("dependency/package.json"), probe("local-probe")).unwrap();
    let lock = std::process::Command::new(rt.runtime.bun_bin())
        .args(["install", "--lockfile-only"])
        .current_dir(source.path())
        .status()
        .unwrap();
    assert!(lock.success(), "bun must write the fixture lockfile");
    let lockfile = fs::read(source.path().join("bun.lock")).unwrap();
    let archive = |package: &str| harness::make_tar_gz(&[
        ("index.ts", b"import { value } from 'local-probe'; serve({rpc: {ping: () => value}});"),
        ("package.json", package.as_bytes()),
        ("bun.lock", &lockfile),
        ("dependency/package.json", probe("local-probe").as_bytes()),
        ("dependency/index.js", b"export const value = 'locked';"),
        ("other/package.json", probe("other-probe").as_bytes()),
        ("other/index.js", b"export const value = 'other';"),
    ]);

    let (status, body) = rt.deploy("locked", &archive(&locked)).await;
    assert_eq!(status, 200, "a matching lockfile deploys: {body}");

    let drifted = package(json!({"local-probe": "file:./dependency", "other-probe": "file:./other"}));
    let (status, body) = rt.deploy("locked", &archive(&drifted)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("bun.lock"), "{body}");
    let (status, body) = rt.post_json("/api/v1/apps/locked/rpc", &json!({"method": "ping"})).await;
    assert_eq!((status.as_u16(), body), (200, json!("locked")), "a refused release must leave the running one in place");
    rt.shutdown().await;
}

#[tokio::test]
async fn unreadable_migration_directory_or_history_fails_closed() {
    let rt = harness::TestRuntime::boot().await;
    rt.install("crm", "contacts").await;
    let app_dir = rt.runtime.data_dir().join("apps/crm");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("migrations"), "not a directory").unwrap();
    assert!(
        app_migrations::run(rt.pool(), "crm", &app_dir)
            .await
            .is_err(),
        "invalid migration directory must not be treated as absent"
    );
    fs::remove_file(app_dir.join("migrations")).unwrap();
    write_migration(&app_dir, "001_pending.sql", "SELECT 1;");
    sqlx::query("CREATE TABLE crm.schema_migrations (wrong_column text)")
        .execute(rt.pool())
        .await
        .unwrap();
    let error = app_migrations::run(rt.pool(), "crm", &app_dir)
        .await
        .unwrap_err();
    assert!(
        error.contains("read migration history"),
        "unreadable history cannot mean already applied: {error}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn installs_that_would_lose_stored_values_need_explicit_acceptance() {
    let rt = harness::TestRuntime::boot().await;
    let manifest = |fields: serde_json::Value| {
        json!({ "appId": "guard", "name": "guard", "version": "1.0.0",
                "dataContract": [{ "entityName": "items", "fields": fields }] })
    };
    rt.install_manifest(&manifest(json!([
        { "name": "name", "type": "text", "required": true },
        { "name": "notes", "type": "text" },
        { "name": "score", "type": "text" },
        { "name": "spare", "type": "text" },
    ])))
    .await;
    rt.create("guard", "items", &json!({ "name": "a", "notes": "keep me", "score": "high" })).await;

    for (label, fields) in [
        ("dropping a column that holds values", json!([
            { "name": "name", "type": "text", "required": true },
            { "name": "score", "type": "text" },
            { "name": "spare", "type": "text" },
        ])),
        ("converting a column that holds values", json!([
            { "name": "name", "type": "text", "required": true },
            { "name": "notes", "type": "text" },
            { "name": "score", "type": "number" },
            { "name": "spare", "type": "text" },
        ])),
    ] {
        let (status, body) = rt.post_json("/api/v1/apps", &manifest(fields)).await;
        assert_eq!(status, 409, "{label}: {body}");
    }
    let (_, rows) = rt.get_json("/api/v1/apps/guard/collections/items").await;
    assert_eq!((rows[0]["notes"].as_str(), rows[0]["score"].as_str()), (Some("keep me"), Some("high")), "a refused install changed nothing");

    // An empty column holds nothing to lose.
    rt.install_manifest(&manifest(json!([
        { "name": "name", "type": "text", "required": true },
        { "name": "notes", "type": "text" },
        { "name": "score", "type": "text" },
    ])))
    .await;

    let (status, body) = rt
        .post_json("/api/v1/apps?acceptDataLoss=true", &manifest(json!([{ "name": "name", "type": "text", "required": true }])))
        .await;
    assert_eq!(status, 200, "an accepted loss installs: {body}");
    let (_, rows) = rt.get_json("/api/v1/apps/guard/collections/items").await;
    assert!(rows[0].get("notes").is_none(), "the accepted drop was applied: {rows}");
    rt.shutdown().await;
}

/// A release as `rootcx build` packs it: version `n` answers `n` and serves "v{n}".
fn release(n: u32, code: bool) -> Vec<u8> {
    let manifest = json!({"appId": "shop", "name": "shop", "version": format!("1.0.{n}")});
    rootcx_types::release::Release {
        manifest: manifest.to_string().into_bytes(),
        backend: code.then(|| harness::make_tar_gz(&[("index.ts", format!("serve({{rpc: {{ping: () => {n}}}}});").as_bytes())])),
        frontend: code.then(|| harness::make_tar_gz(&[("index.html", format!("v{n}").as_bytes())])),
    }
    .to_bytes()
    .unwrap()
}

async fn running(rt: &harness::TestRuntime) -> (serde_json::Value, String) {
    let (_, ping) = rt.post_json("/api/v1/apps/shop/rpc", &json!({"method": "ping"})).await;
    let (_, page, _) = rt.get_raw("/apps/shop/").await;
    (ping, String::from_utf8(page).unwrap())
}

#[tokio::test]
async fn a_rollback_runs_the_previous_release_again_from_what_core_kept() {
    let rt = harness::TestRuntime::boot().await;
    for n in [1, 2] {
        let path = format!("/api/v1/apps/shop/releases?ref=v{n}&commit=c{n}");
        let (status, body) = rt.upload(&path, "rootcx-release.tar", "application/x-tar", &release(n, true)).await;
        assert_eq!(status, 200, "release {n}: {body}");
    }
    assert_eq!(running(&rt).await, (json!(2), "v2".into()));

    let (status, body) = rt.post_json("/api/v1/apps/shop/releases/rollback", &json!({})).await;
    assert_eq!((status.as_u16(), body["ref"].clone(), body["commit"].clone()), (200, json!("v1"), json!("c1")), "{body}");
    assert_eq!(running(&rt).await, (json!(1), "v1".into()), "backend and frontend of release 1 run again");

    let (_, history) = rt.get_json("/api/v1/apps/shop/releases").await;
    let refs: Vec<_> = history.as_array().unwrap().iter().map(|r| (r["ref"].clone(), r["active"].clone())).collect();
    assert_eq!(refs, [(json!("v1"), json!(true)), (json!("v2"), json!(false))]);
    rt.shutdown().await;
}

#[tokio::test]
async fn a_release_without_a_backend_or_a_frontend_removes_the_ones_in_place() {
    let rt = harness::TestRuntime::boot().await;
    for (n, code) in [(1, true), (2, false)] {
        let (status, body) = rt.upload("/api/v1/apps/shop/releases", "r.tar", "application/x-tar", &release(n, code)).await;
        assert_eq!(status, 200, "release {n}: {body}");
    }
    let (rpc, _) = rt.post_json("/api/v1/apps/shop/rpc", &json!({"method": "ping"})).await;
    let (page, _, _) = rt.get_raw("/apps/shop/").await;
    assert!(!rpc.is_success() && !page.is_success(), "release 2 runs no code: rpc {rpc}, page {page}");
    rt.shutdown().await;
}

#[tokio::test]
async fn core_keeps_the_ten_most_recent_releases_of_an_app() {
    let rt = harness::TestRuntime::boot().await;
    let deploy = async |n| {
        let (status, body) = rt.upload("/api/v1/apps/shop/releases", "r.tar", "application/x-tar", &release(n, false)).await;
        assert_eq!(status, 200, "release {n}: {body}");
    };
    deploy(1).await;
    let (status, body) = rt.post_json("/api/v1/apps/shop/releases/rollback", &json!({})).await;
    assert_eq!(status, 409, "a first release has nothing to roll back to: {body}");

    for n in 2..=12 {
        deploy(n).await;
    }
    let (_, history) = rt.get_json("/api/v1/apps/shop/releases").await;
    assert_eq!(history.as_array().unwrap().len(), 10, "{history}");
    let kept = std::fs::read_dir(rt.runtime.data_dir().join("releases/shop")).unwrap().count();
    assert_eq!(kept, 10, "a pruned release leaves no file behind");
    rt.shutdown().await;
}
