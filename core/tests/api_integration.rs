mod harness;
use harness::TestRuntime;
use reqwest::{Method, StatusCode};
use rootcx_types::SchemaVerification;
use serde_json::{Value, json};

fn make_tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    make_tar_gz_raw(files, false)
}

fn make_tar_gz_raw(files: &[(&str, &[u8])], allow_unsafe: bool) -> Vec<u8> {
    let enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(enc);
    for &(name, data) in files {
        let mut header = tar::Header::new_gnu();
        if allow_unsafe {
            // Write path bytes directly to bypass tar crate's path validation
            let name_bytes = name.as_bytes();
            header.as_gnu_mut().unwrap().name[..name_bytes.len()].copy_from_slice(name_bytes);
        } else {
            header.set_path(name).unwrap();
        }
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append(&header, data).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[tokio::test]
async fn worker_does_not_receive_db_url() {
    let src = include_str!("../src/worker.rs");
    assert!(!src.contains("ROOTCX_DB_URL"), "worker.rs must not pass ROOTCX_DB_URL to worker processes");
}

#[tokio::test]
async fn sdk_does_not_persist_access_token_to_localstorage() {
    let auth_hook = include_str!("../../runtime/sdk/src/hooks/useAuth.ts");
    assert!(
        !auth_hook.contains("localStorage.setItem(TOKEN_KEY"),
        "useAuth must not persist access tokens to localStorage"
    );
    let provider = include_str!("../../runtime/sdk/src/components/RuntimeProvider.tsx");
    assert!(
        !provider.contains("localStorage.getItem(TOKEN_KEY)"),
        "RuntimeProvider must not restore access tokens from localStorage"
    );
}

#[tokio::test]
async fn mgmt_endpoints_reject_unauthenticated() {
    let rt = TestRuntime::boot().await;
    let manifest = json!({
        "appId": "authtest", "name": "authtest", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "label", "type": "text", "required": true }
        ]}]
    });

    assert_eq!(rt.post_unauthed("/api/v1/apps", &manifest).await.0, 401);
    assert_eq!(rt.delete_unauthed("/api/v1/apps/authtest").await, 401);
    assert_eq!(rt.post_unauthed("/api/v1/apps/authtest/secrets", &json!({"key":"K","value":"V"})).await.0, 401);
    assert_eq!(rt.get_unauthed("/api/v1/apps/authtest/secrets").await, 401);
    assert_eq!(rt.delete_unauthed("/api/v1/apps/authtest/secrets/K").await, 401);
    assert_eq!(rt.post_unauthed("/api/v1/apps/authtest/jobs", &json!({"payload":{}})).await.0, 401);
    assert_eq!(rt.get_unauthed("/api/v1/apps/authtest/webhooks").await, 401);
    assert_eq!(rt.get_unauthed("/api/v1/apps/authtest/crons").await, 401);
    assert_eq!(rt.post_unauthed("/api/v1/apps/authtest/crons", &json!({"name":"x","schedule":"* * * * *"})).await.0, 401);
    assert_eq!(rt.post_unauthed("/api/v1/apps/authtest/worker/start", &json!({})).await.0, 401);
    assert_eq!(rt.post_unauthed("/api/v1/apps/authtest/worker/stop", &json!({})).await.0, 401);
    assert_eq!(rt.delete_unauthed("/api/v1/users/00000000-0000-0000-0000-000000000099").await, 401);
    assert_eq!(rt.get_unauthed("/api/v1/permissions/available").await, 401);
    rt.shutdown().await;
}

#[tokio::test]
async fn health_check() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.get_json("/health").await;
    assert_eq!(s, 200);
    assert_eq!(body["status"], "ok");
    rt.shutdown().await;
}

#[tokio::test]
async fn readiness_and_liveness_answer_different_questions() {
    // These back a Kubernetes readinessProbe and livenessProbe on every tenant
    // pod. The distinction is load-bearing: readiness failing removes the pod
    // from the Service, liveness failing RESTARTS it. A dependency outage must
    // move the first and never the second, or a database blip becomes a
    // platform-wide restart loop.
    //
    // Probes read the status code, so `/ready` must express itself there — a
    // `"degraded"` string inside a 200 is invisible to Kubernetes. Both are
    // asserted healthy here; what this pins is that they are separate routes
    // with separate contracts, so collapsing them back into one fails.
    let rt = TestRuntime::boot().await;

    let (s, body) = rt.get_json("/ready").await;
    assert_eq!(s, 200, "a booted runtime with a live database is ready: {body}");
    assert_eq!(body["ready"], true);
    assert_eq!(body["database"]["reachable"], true);

    // `status` must be derived from the checks, not a constant. It used to read
    // "ok" in the same object that reported `reachable: false`.
    let (s, body) = rt.get_json("/health?full=1").await;
    assert_eq!(s, 200, "liveness stays green while the process is usable: {body}");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["database"]["reachable"], true);
    assert!(body["workers"].is_object(), "worker states must be visible to an operator: {body}");

    rt.shutdown().await;
}

#[tokio::test]
async fn status_returns_online() {
    let rt = TestRuntime::boot().await;
    let (_, body) = rt.get_json("/api/v1/status").await;
    assert_eq!(body["runtime"]["state"], "online");
    assert_eq!(body["postgres"]["state"], "online");
    rt.shutdown().await;
}

#[tokio::test]
async fn install_and_list_apps() {
    let rt = TestRuntime::boot().await;
    rt.install("testapp", "contacts").await;

    let (_, body) = rt.get_json("/api/v1/apps").await;
    let apps: Vec<_> = body.as_array().unwrap().iter()
        .filter(|a| a["id"] != "assistant").collect();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["id"], "testapp");
    assert_eq!(apps[0]["status"], "installed");
    rt.shutdown().await;
}

#[tokio::test]
async fn install_idempotent() {
    let rt = TestRuntime::boot().await;
    rt.install("idem", "items").await;
    rt.install("idem", "items").await;

    let (_, body) = rt.get_json("/api/v1/apps").await;
    let apps: Vec<_> = body.as_array().unwrap().iter()
        .filter(|a| a["id"] != "assistant").collect();
    assert_eq!(apps.len(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn frontend_deploy_records_first_app_activation() {
    let rt = TestRuntime::boot().await;
    rt.install("first_app", "items").await;
    let archive = make_tar_gz(&[("index.html", b"<!doctype html><title>First app</title>")]);

    let (status, body) = rt
        .upload(
            "/api/v1/apps/first_app/frontend",
            "frontend.tar.gz",
            "application/gzip",
            &archive,
        )
        .await;

    assert_eq!(status, 200, "frontend deploy failed: {body}");
    let (status, onboarding) = rt.get_json("/api/v1/onboarding/status").await;
    assert_eq!(status, 200);
    assert_eq!(onboarding["firstAppDeployed"], true);
    assert_eq!(onboarding["firstAppId"], "first_app");
    rt.shutdown().await;
}

#[tokio::test]
async fn uninstall_app() {
    let rt = TestRuntime::boot().await;
    rt.install("todel", "things").await;
    assert_eq!(rt.delete_application("todel").await.0, 200);

    let (_, body) = rt.get_json("/api/v1/apps").await;
    let apps: Vec<_> = body.as_array().unwrap().iter()
        .filter(|a| a["id"] != "assistant").collect();
    assert!(apps.is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn uninstall_cleans_db_and_filesystem() {
    let rt = TestRuntime::boot().await;
    rt.install("cleanup", "contacts").await;

    rt.create("cleanup", "contacts", &json!({"first_name":"A","last_name":"B"})).await;
    rt.post_json("/api/v1/apps/cleanup/secrets", &json!({"key":"SK","value":"sv"})).await;
    rt.post_json("/api/v1/apps/cleanup/jobs", &json!({"payload":{"x":1}})).await;

    let archive = make_tar_gz(&[("index.ts", b"process.stdin.resume();")]);
    let (s, _) = rt.deploy("cleanup", &archive).await;
    assert_eq!(s, 200);

    assert_eq!(rt.delete_application("cleanup").await.0, 200);

    // secrets and jobs rows deleted (new DB cleanup)
    let (_, keys) = rt.get_json("/api/v1/apps/cleanup/secrets").await;
    assert!(keys.as_array().map_or(true, |a| a.is_empty()), "secrets should be gone: {keys}");
    let (_, jobs) = rt.get_json("/api/v1/apps/cleanup/jobs").await;
    assert!(jobs.as_array().map_or(true, |a| a.is_empty()), "jobs should be gone: {jobs}");

    // reinstall + deploy works (filesystem was cleaned)
    rt.install("cleanup", "contacts").await;
    let (s, _) = rt.deploy("cleanup", &make_tar_gz(&[("index.ts", b"process.stdin.resume();")])).await;
    assert_eq!(s, 200, "reinstall after full uninstall should succeed");

    rt.shutdown().await;
}

#[tokio::test]
async fn uninstall_with_managed_sources_preserves_data_worker_and_authority() {
    let rt = TestRuntime::boot().await;
    rt.install("retained", "contacts").await;
    let record = rt.create("retained", "contacts", &json!({"first_name":"Still", "last_name":"Here"})).await;
    let archive = make_tar_gz(&[("index.ts", b"process.stdin.resume();")]);
    let (status, body) = rt.deploy("retained", &archive).await;
    assert_eq!(status, 200, "{body}");
    let (status, worker) = rt.get_json("/api/v1/apps/retained/worker/status").await;
    assert_eq!(status, 200, "{worker}");
    assert_eq!(worker["status"], "running");
    let (status, body) = rt.post_json("/api/v1/apps/retained/secrets", &json!({"key":"KEEP", "value":"preserved"})).await;
    assert_eq!(status, 200, "{body}");
    sqlx::query("INSERT INTO rootcx_system.source_projects(app_id,head_commit) VALUES('retained',$1)")
        .bind("a".repeat(40)).execute(rt.pool()).await.unwrap();
    let source_dir = rt.runtime.data_dir().join("sources/retained");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("retained.txt"), "source history remains owned by Core").unwrap();
    let authority: Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(i) ORDER BY generation) FROM rootcx_system.app_installations i WHERE app_id='retained'",
    ).fetch_one(rt.pool()).await.unwrap();
    assert!(authority.as_array().unwrap().iter().any(|row| row["active"] == true));

    for (endpoint, expected) in [("/api/v1/apps/retained", 409), ("/api/v1/integrations/catalog/retained", 404)] {
        let (status, error) = rt.delete_json(endpoint).await;
        assert_eq!(status, expected, "{endpoint}: {error}");
        let (status, current_worker) = rt.get_json("/api/v1/apps/retained/worker/status").await;
        assert_eq!(status, 200, "{current_worker}");
        assert_eq!(current_worker, worker, "a refused uninstall must not stop its backend");
    }
    let (status, saved) = rt.get_json(&format!("/api/v1/apps/retained/collections/contacts/{}", record["id"].as_str().unwrap())).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["first_name"], "Still");
    let current_authority: Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(i) ORDER BY generation) FROM rootcx_system.app_installations i WHERE app_id='retained'",
    ).fetch_one(rt.pool()).await.unwrap();
    assert_eq!(current_authority, authority, "refusal must not revoke installation authority");
    let secret_count: i64 = sqlx::query_scalar("SELECT count(*) FROM rootcx_system.secrets WHERE app_id='retained' AND key_name='KEEP'")
        .fetch_one(rt.pool()).await.unwrap();
    assert_eq!(secret_count, 1);
    let (_, source) = rt.get_json("/api/v1/apps/retained/sources").await;
    assert_eq!(source["headCommit"], "a".repeat(40));
    assert_eq!(std::fs::read_to_string(source_dir.join("retained.txt")).unwrap(), "source history remains owned by Core");
    assert!(rt.runtime.data_dir().join("apps/retained/index.ts").is_file());
    rt.shutdown().await;
}

#[tokio::test]
async fn source_import_waits_for_uninstall_lifecycle_before_reading_or_writing_sources() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let rt = TestRuntime::boot().await;
    let manifest = json!({"appId":"serial_import", "name":"Serial import", "version":"1.0.0", "dataContract":[]});
    rt.install_manifest(&manifest).await;
    let mut lifecycle = rt.pool().acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtext('serial_import'))")
        .execute(&mut *lifecycle).await.unwrap();
    let request = rt.client.post(rt.url("/api/v1/apps/serial_import/sources"))
        .bearer_auth(&rt.token)
        .json(&json!({"files":{"manifest.json":STANDARD.encode(serde_json::to_vec(&manifest).unwrap())}}));
    let imported = tokio::spawn(async move { request.send().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND objid=(hashtext('serial_import')::bigint & 4294967295)::oid)",
            ).fetch_one(rt.pool()).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("source import must wait for the ongoing app lifecycle operation");
    assert!(!rt.runtime.data_dir().join("sources/serial_import").exists());
    // Finish the registry deletion while the uninstall's lifecycle lock is held.
    sqlx::query("DELETE FROM rootcx_system.apps WHERE id='serial_import'")
        .execute(&mut *lifecycle).await.unwrap();
    sqlx::query("SELECT pg_advisory_unlock(hashtext('serial_import'))")
        .execute(&mut *lifecycle).await.unwrap();
    drop(lifecycle);
    let response = imported.await.unwrap();
    assert_eq!(response.status(), 404, "import must recheck the installation after uninstall");
    assert!(!rt.runtime.data_dir().join("sources/serial_import").exists());
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_create_list() {
    let rt = TestRuntime::boot().await;
    rt.install("crud", "contacts").await;

    for c in [
        json!({"first_name":"Alice","last_name":"Martin","email":"a@ex.com"}),
        json!({"first_name":"Bob","last_name":"Dupont","email":"b@ex.com"}),
        json!({"first_name":"Charlie","last_name":"Martin"}),
    ] {
        let v = rt.create("crud", "contacts", &c).await;
        assert!(v["id"].is_string());
    }

    let (_, body) = rt.get_json("/api/v1/apps/crud/collections/contacts").await;
    assert_eq!(body.as_array().unwrap().len(), 3);
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_get_by_id() {
    let rt = TestRuntime::boot().await;
    rt.install("getapp", "contacts").await;
    let created = rt.create("getapp", "contacts", &json!({"first_name":"Alice","last_name":"M"})).await;
    let id = created["id"].as_str().unwrap();

    let (s, fetched) = rt.get_json(&format!("/api/v1/apps/getapp/collections/contacts/{id}")).await;
    assert_eq!(s, 200);
    assert_eq!(fetched["first_name"], "Alice");
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_update() {
    let rt = TestRuntime::boot().await;
    rt.install("upd", "contacts").await;
    let id = rt.create("upd", "contacts", &json!({"first_name":"Alice","last_name":"M"})).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    let (s, updated) =
        rt.patch_json(&format!("/api/v1/apps/upd/collections/contacts/{id}"), &json!({"notes": "VIP"})).await;
    assert_eq!(s, 200);
    assert_eq!(updated["notes"], "VIP");
    assert_eq!(updated["first_name"], "Alice");
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_delete() {
    let rt = TestRuntime::boot().await;
    rt.install("del", "contacts").await;
    let id = rt.create("del", "contacts", &json!({"first_name":"X","last_name":"Y"})).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(rt.delete(&format!("/api/v1/apps/del/collections/contacts/{id}")).await, 200);
    let (s, _) = rt.get_json(&format!("/api/v1/apps/del/collections/contacts/{id}")).await;
    assert_eq!(s, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_not_found() {
    let rt = TestRuntime::boot().await;
    rt.install("nf", "contacts").await;
    let (s, _) = rt.get_json("/api/v1/apps/nf/collections/contacts/00000000-0000-0000-0000-000000000000").await;
    assert_eq!(s, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_unknown_entity_returns_404() {
    let rt = TestRuntime::boot().await;
    rt.install("unkapp", "contacts").await;
    let (s, body) = rt.get_json("/api/v1/apps/unkapp/collections/ghosts").await;
    assert_eq!(s, 404);
    assert!(body["error"].as_str().unwrap().contains("ghosts"), "should name entity: {body}");
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_namespaced_entity_returns_404() {
    let rt = TestRuntime::boot().await;
    rt.install("nsapp", "contacts").await;
    let (s, body) = rt.get_json("/api/v1/apps/nsapp/collections/core:users").await;
    assert_eq!(s, 404);
    assert!(body["error"].as_str().unwrap().contains("core:users"), "should name entity: {body}");
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_invalid_uuid() {
    let rt = TestRuntime::boot().await;
    rt.install("uu", "contacts").await;
    let (s, body) = rt.get_json("/api/v1/apps/uu/collections/contacts/not-a-uuid").await;
    assert_eq!(s, 400);
    assert!(body["error"].as_str().unwrap().contains("invalid UUID"));
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_empty_body() {
    let rt = TestRuntime::boot().await;
    rt.install("emp", "contacts").await;
    let (s, _) = rt.post_json("/api/v1/apps/emp/collections/contacts", &json!({})).await;
    assert_eq!(s, 400);
    rt.shutdown().await;
}

#[tokio::test]
async fn secrets_crud() {
    let rt = TestRuntime::boot().await;
    rt.install("sec", "items").await;

    let (s, _) = rt.post_json("/api/v1/apps/sec/secrets", &json!({"key":"K","value":"v"})).await;
    assert_eq!(s, 200);

    let (_, keys) = rt.get_json("/api/v1/apps/sec/secrets").await;
    assert_eq!(keys, json!(["K"]));

    assert_eq!(rt.delete("/api/v1/apps/sec/secrets/K").await, 200);

    let (_, keys) = rt.get_json("/api/v1/apps/sec/secrets").await;
    assert_eq!(keys, json!([]));
    rt.shutdown().await;
}

#[tokio::test]
async fn secrets_delete_nonexistent() {
    let rt = TestRuntime::boot().await;
    rt.install("secnf", "items").await;
    assert_eq!(rt.delete("/api/v1/apps/secnf/secrets/NOPE").await, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn secrets_missing_fields() {
    let rt = TestRuntime::boot().await;
    rt.install("smf", "items").await;
    let (s1, _) = rt.post_json("/api/v1/apps/smf/secrets", &json!({"key":"K"})).await;
    let (s2, _) = rt.post_json("/api/v1/apps/smf/secrets", &json!({"value":"V"})).await;
    // Axum returns 422 for JSON deserialization failures (missing required fields)
    assert!(s1.is_client_error(), "missing value should be rejected: {s1}");
    assert!(s2.is_client_error(), "missing key should be rejected: {s2}");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_v1_worker_still_receives_dispatched_crons() {
    // The Job arm was the highest-consequence of the six protocol floors: it did
    // not merely refuse a version-less worker, it called `jobs::fail` on the pgmq
    // message, so the job was silently DISCARDED rather than retried.
    //
    // It must be a CRON, not a plain enqueued job. `dispatch_job` only attaches an
    // invocation scope when a cron name is present
    // (`cron_name.map(InvocationContext::job).unwrap_or_default()`), and the floor
    // keyed on that scope — so a plain job never went through it and a test using
    // one is vacuous. Confirmed by mutation: reintroducing the floor leaves a
    // plain-job test green.
    //
    // The worker writes a row from its job handler, so this asserts the cron was
    // delivered AND executed, not merely that the queue drained.
    let rt = TestRuntime::boot().await;
    rt.install("v1job", "items").await;

    let backend = br#"
        const send = (m) => process.stdout.write(JSON.stringify(m) + "\n");
        let buffer = "";
        process.stdin.on("data", (chunk) => {
          buffer += chunk.toString();
          let nl;
          while ((nl = buffer.indexOf("\n")) >= 0) {
            const line = buffer.slice(0, nl).trim();
            buffer = buffer.slice(nl + 1);
            if (!line) continue;
            const m = JSON.parse(line);
            if (m.type === "discover") {
              send({ type: "discover", methods: [] });   // no `protocol` field
            } else if (m.type === "job") {
              send({ type: "sql_query", id: "w",
                     sql: "INSERT INTO items (first_name, last_name) VALUES ($1, $2)",
                     params: ["Job", "Ran"] });
              send({ type: "job_result", id: m.id });
            } else if (m.type === "shutdown") process.exit(0);
          }
        });
    "#;
    let (status, _) = rt.deploy("v1job", &make_tar_gz(&[("index.ts", backend)])).await;
    assert_eq!(status, 200);

    let (s, cron) = rt.post_json("/api/v1/apps/v1job/crons", &json!({
        "name": "probe", "schedule": "0 0 1 1 *", "payload": {"task": "probe"},
    })).await;
    assert_eq!(s, 201, "create cron: {cron}");
    let cron_id = cron["id"].as_str().expect("cron id");

    // Triggering enqueues with the cron's provenance, which is what gives the job
    // its invocation scope — the schedule itself never has to fire.
    let (s, body) = rt.post_json(&format!("/api/v1/apps/v1job/crons/{cron_id}/trigger"), &json!({})).await;
    assert!(s.is_success(), "trigger cron: {s} {body}");

    // Scheduler polls every 500ms; allow for worker spawn on first dispatch.
    let mut rows = json!(null);
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let (_, got) = rt.get_json("/api/v1/apps/v1job/collections/items").await;
        if got.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
            rows = got;
            break;
        }
    }
    assert_eq!(
        rows.as_array().map(Vec::len), Some(1),
        "a version-less worker must still receive and run a dispatched cron: {rows}",
    );
    rt.shutdown().await;
}

/// An array column whose values are constrained by `enum_values`.
///
/// Two code paths build that CHECK: table creation and schema sync. Only the
/// sync copy learned that an array needs `<@` rather than `IN`, so creating the
/// table failed on `malformed array literal` while altering one succeeded. A
/// customer app carrying such a field could no longer be installed at all.
#[tokio::test]
async fn an_array_field_constrained_by_enum_values_can_be_created() {
    let rt = TestRuntime::boot().await;
    let (status, body) = rt.post_json("/api/v1/apps", &json!({
        "appId": "arrenum", "name": "Array enum", "version": "1.0.0",
        "dataContract": [{
            "entityName": "volunteer_profile",
            "fields": [
                { "name": "label", "type": "text" },
                { "name": "expertise", "type": "[text]",
                  "enum_values": ["mentor", "coach", "expert"] }
            ]
        }]
    })).await;
    assert_eq!(status, 200, "array field with enum_values failed to install: {body}");

    let ok = rt.create("arrenum", "volunteer_profile",
        &json!({"label": "a", "expertise": ["mentor", "coach"]})).await;
    assert!(ok["id"].is_string(), "a permitted set must be accepted: {ok}");

    let (status, denied) = rt.post_json(
        "/api/v1/apps/arrenum/collections/volunteer_profile",
        &json!({"label": "b", "expertise": ["mentor", "not-a-listed-value"]}),
    ).await;
    assert_ne!(
        status, 201,
        "the CHECK must still reject a value outside the set, or creating the \
         table silently dropped the constraint: {denied}",
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn jobs_enqueue_and_list() {
    let rt = TestRuntime::boot().await;
    rt.install("job", "items").await;

    let (s, body) = rt.post_json("/api/v1/apps/job/jobs", &json!({"payload":{"task":"csv"}})).await;
    assert_eq!(s, 201);
    assert!(body["msg_id"].as_i64().is_some());

    let (_, jobs) = rt.get_json("/api/v1/apps/job/jobs").await;
    let arr = jobs.as_array().unwrap();
    assert!(!arr.is_empty() || {
        // job may have been consumed already — check archive
        let (_, archived) = rt.get_json("/api/v1/apps/job/jobs?archived=true").await;
        !archived.as_array().unwrap().is_empty()
    });
    rt.shutdown().await;
}

#[tokio::test]
async fn jobs_list() {
    let rt = TestRuntime::boot().await;
    rt.install("jl", "items").await;
    for i in 0..3 {
        let (s, body) = rt.post_json("/api/v1/apps/jl/jobs", &json!({"payload":{"i":i}})).await;
        assert_eq!(s, 201);
        assert!(body["msg_id"].as_i64().is_some());
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn upload_file() {
    let rt = TestRuntime::boot().await;
    rt.install("up", "items").await;

    let csv = b"first_name,last_name\nDiana,Prince\n";
    let (s, body) = rt.upload("/api/v1/apps/up/upload", "import.csv", "text/csv", csv).await;
    assert_eq!(s, 201);
    assert!(body["file_id"].is_string());
    assert_eq!(body["original_name"], "import.csv");
    assert!(body["size"].as_u64().unwrap() > 0);
    rt.shutdown().await;
}

#[tokio::test]
async fn upload_rejects_bad_extension() {
    let rt = TestRuntime::boot().await;
    rt.install("upb", "items").await;

    let (s, body) = rt.upload("/api/v1/apps/upb/upload", "evil.sh", "text/plain", b"#!/bin/bash").await;
    assert_eq!(s, 400);
    assert!(body["error"].as_str().unwrap().contains("not allowed"));
    rt.shutdown().await;
}

#[tokio::test]
async fn worker_status_unstarted() {
    let rt = TestRuntime::boot().await;
    rt.install("ws", "items").await;
    let (s, body) = rt.get_json("/api/v1/apps/ws/worker/status").await;
    assert_eq!(s, 500);
    assert!(body["error"].as_str().unwrap().contains("no worker"));
    rt.shutdown().await;
}

#[tokio::test]
async fn all_worker_statuses() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.get_json("/api/v1/workers").await;
    assert_eq!(s, 200);
    assert!(body["workers"].is_object(), "expected workers to be an object, got: {body:?}");
    // The seeded assistant may have a running worker; no user-installed workers
    // should be present before any explicit install/deploy.
    let workers = body["workers"].as_object().unwrap();
    assert!(
        workers.is_empty() || (workers.len() == 1 && workers.contains_key("assistant")),
        "unexpected workers before any install: {workers:?}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn rpc_missing_method() {
    let rt = TestRuntime::boot().await;
    rt.install("rpc", "items").await;
    let (s, _) = rt.post_json("/api/v1/apps/rpc/rpc", &json!({"params":{}})).await;
    assert_eq!(s, 400);
    rt.shutdown().await;
}

#[tokio::test]
async fn audit_trail() {
    let rt = TestRuntime::boot().await;
    rt.install("auditapp", "contacts").await;
    rt.create("auditapp", "contacts", &json!({"first_name":"A","last_name":"B"})).await;

    let (_, entries) = rt.get_json("/api/v1/audit?limit=20").await;
    let app: Vec<&Value> =
        entries.as_array().unwrap().iter().filter(|e| e["table_schema"].as_str() == Some("auditapp")).collect();
    assert!(!app.is_empty(), "audit log empty after INSERT: {entries:?}");
    assert_eq!(app[0]["operation"], "INSERT");
    rt.shutdown().await;
}

#[tokio::test]
async fn job_list_archived() {
    let rt = TestRuntime::boot().await;
    rt.install("jfilt", "items").await;

    rt.post_json("/api/v1/apps/jfilt/jobs", &json!({"payload":{"x":1}})).await;

    // Wait for scheduler to consume and archive/delete the job
    for _ in 0..30 {
        let (_, pending) = rt.get_json("/api/v1/apps/jfilt/jobs").await;
        if pending.as_array().unwrap().is_empty() {
            rt.shutdown().await;
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("job was not consumed within timeout");
}


#[tokio::test]
async fn crud_create_with_null_fields() {
    let rt = TestRuntime::boot().await;
    rt.install("cnull", "contacts").await;
    let created = rt.create("cnull", "contacts", &json!({"first_name":"A","last_name":"B","email":null})).await;
    let id = created["id"].as_str().unwrap();

    let (_, fetched) = rt.get_json(&format!("/api/v1/apps/cnull/collections/contacts/{id}")).await;
    assert_eq!(fetched["first_name"], "A");
    assert!(fetched["email"].is_null());
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_update_nonexistent() {
    let rt = TestRuntime::boot().await;
    rt.install("updnf", "contacts").await;
    let (s, _) = rt
        .patch_json(
            "/api/v1/apps/updnf/collections/contacts/00000000-0000-0000-0000-000000000000",
            &json!({"notes": "nope"}),
        )
        .await;
    assert_eq!(s, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_delete_nonexistent() {
    let rt = TestRuntime::boot().await;
    rt.install("delnf", "contacts").await;
    let s = rt.delete("/api/v1/apps/delnf/collections/contacts/00000000-0000-0000-0000-000000000000").await;
    assert_eq!(s, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn crud_create_has_timestamps() {
    let rt = TestRuntime::boot().await;
    rt.install("ts", "contacts").await;
    let created = rt.create("ts", "contacts", &json!({"first_name":"T","last_name":"S"})).await;
    assert!(created["created_at"].is_string(), "missing created_at: {created:?}");
    assert!(created["updated_at"].is_string(), "missing updated_at: {created:?}");
    rt.shutdown().await;
}

#[tokio::test]
async fn secrets_overwrite_existing() {
    let rt = TestRuntime::boot().await;
    rt.install("secow", "items").await;
    rt.post_json("/api/v1/apps/secow/secrets", &json!({"key":"K","value":"v1"})).await;
    rt.post_json("/api/v1/apps/secow/secrets", &json!({"key":"K","value":"v2"})).await;

    let (_, keys) = rt.get_json("/api/v1/apps/secow/secrets").await;
    assert_eq!(keys.as_array().unwrap().len(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn audit_trail_update() {
    let rt = TestRuntime::boot().await;
    rt.install("audupd", "contacts").await;
    let created = rt.create("audupd", "contacts", &json!({"first_name":"A","last_name":"B"})).await;
    let id = created["id"].as_str().unwrap();

    rt.patch_json(&format!("/api/v1/apps/audupd/collections/contacts/{id}"), &json!({"notes":"updated"})).await;

    let (_, entries) = rt.get_json("/api/v1/audit?limit=50").await;
    let app: Vec<&Value> =
        entries.as_array().unwrap().iter().filter(|e| e["table_schema"].as_str() == Some("audupd")).collect();

    let ops: Vec<&str> = app.iter().filter_map(|e| e["operation"].as_str()).collect();
    assert!(ops.contains(&"INSERT"), "missing INSERT in audit: {ops:?}");
    assert!(ops.contains(&"UPDATE"), "missing UPDATE in audit: {ops:?}");
    rt.shutdown().await;
}

#[tokio::test]
async fn audit_trail_delete() {
    let rt = TestRuntime::boot().await;
    rt.install("auddel", "contacts").await;
    let created = rt.create("auddel", "contacts", &json!({"first_name":"A","last_name":"B"})).await;
    let id = created["id"].as_str().unwrap();

    rt.delete(&format!("/api/v1/apps/auddel/collections/contacts/{id}")).await;

    let (_, entries) = rt.get_json("/api/v1/audit?limit=50").await;
    let del_entries: Vec<&Value> = entries
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["table_schema"].as_str() == Some("auddel") && e["operation"].as_str() == Some("DELETE"))
        .collect();

    assert!(!del_entries.is_empty(), "no DELETE audit entry");
    assert!(del_entries[0]["old_record"].is_object(), "DELETE should have old_record");
    assert!(del_entries[0]["new_record"].is_null(), "DELETE new_record should be null");
    rt.shutdown().await;
}

#[tokio::test]
async fn audit_filters_by_app_id() {
    let rt = TestRuntime::boot().await;
    rt.install("audfa", "contacts").await;
    rt.install("audfb", "contacts").await;
    rt.create("audfa", "contacts", &json!({"first_name":"A","last_name":"A"})).await;
    rt.create("audfb", "contacts", &json!({"first_name":"B","last_name":"B"})).await;

    let (_, entries) = rt.get_json("/api/v1/audit?app_id=audfa&limit=50").await;
    let arr = entries.as_array().unwrap();
    assert!(!arr.is_empty());
    assert!(arr.iter().all(|e| e["table_schema"].as_str() == Some("audfa")));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_rejects_empty_archive() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.deploy("dep-empty", &[]).await;
    assert_eq!(s, 400);
    assert!(body["error"].as_str().unwrap().contains("empty archive"));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_rejects_corrupt_archive() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.deploy("dep-bad", b"not-a-tar-gz").await;
    assert_eq!(s, 500);
    assert!(body["error"].as_str().unwrap().contains("extract archive"));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_without_entry_point_fails() {
    let rt = TestRuntime::boot().await;
    let archive = make_tar_gz(&[("README.md", b"# no entry point here")]);
    let (s, body) = rt.deploy("dep-noep", &archive).await;
    assert_eq!(s, 500);
    assert!(body["error"].as_str().unwrap().contains("no entry point"));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_valid_archive() {
    let rt = TestRuntime::boot().await;
    let archive = make_tar_gz(&[("index.ts", b"process.stdin.resume();")]);
    let (s, body) = rt.deploy("dep-ok", &archive).await;
    assert_eq!(s, 200);
    assert!(body["message"].as_str().unwrap().contains("deployed and started"));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_rejects_path_traversal() {
    let rt = TestRuntime::boot().await;
    let archive = make_tar_gz_raw(&[("../../../etc/evil.txt", b"pwned")], true);
    let (s, body) = rt.deploy("dep-traversal", &archive).await;
    assert!(s == 400, "expected 400, got {s}: {body}");
    assert!(body["error"].as_str().unwrap().contains("unsafe archive entry"));
    rt.shutdown().await;
}

#[tokio::test]
async fn deploy_rejects_absolute_path() {
    let rt = TestRuntime::boot().await;
    let archive = make_tar_gz_raw(&[("/tmp/evil.txt", b"pwned")], true);
    let (s, body) = rt.deploy("dep-abs", &archive).await;
    assert!(s == 400, "expected 400, got {s}: {body}");
    assert!(body["error"].as_str().unwrap().contains("unsafe archive entry"));
    rt.shutdown().await;
}

#[tokio::test]
async fn rpc_on_unstarted_worker() {
    let rt = TestRuntime::boot().await;
    rt.install("rpcns", "items").await;
    // Workers now spawn lazily per identity on first RPC. This app was installed
    // but never deployed (no backend entry point), so the lazy spawn fails and
    // the RPC still errors with 500 — just with a "no entry point" reason.
    let (s, body) = rt.post_json("/api/v1/apps/rpcns/rpc", &json!({"method":"ping"})).await;
    assert_eq!(s, 500);
    assert!(body["error"].as_str().unwrap().contains("entry point"));
    rt.shutdown().await;
}

#[tokio::test]
async fn install_empty_data_contract() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "emptydc", "name": "emptydc", "version": "1.0.0",
        "dataContract": []
    }))
    .await;

    let (_, apps) = rt.get_json("/api/v1/apps").await;
    let app = apps.as_array().unwrap().iter().find(|a| a["id"] == "emptydc").unwrap();
    assert_eq!(app["status"], "installed");
    assert!(app["entities"].as_array().unwrap().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn uninstall_nonexistent_app() {
    let rt = TestRuntime::boot().await;
    let s = rt.delete("/api/v1/apps/doesnotexist").await;
    assert_eq!(s, 409, "legacy DELETE requires an explicit confirmation operation");
    rt.shutdown().await;
}

#[tokio::test]
async fn install_multiple_entities() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "multi", "name": "multi", "version": "1.0.0",
        "dataContract": [
            { "entityName": "orders", "fields": [
                { "name": "total", "type": "number", "required": true }
            ]},
            { "entityName": "items", "fields": [
                { "name": "label", "type": "text", "required": true }
            ]}
        ]
    }))
    .await;

    let (s1, _) = rt.post_json("/api/v1/apps/multi/collections/orders", &json!({"total": 42})).await;
    assert_eq!(s1, 201);
    let (s2, _) = rt.post_json("/api/v1/apps/multi/collections/items", &json!({"label": "widget"})).await;
    assert_eq!(s2, 201);

    let (_, orders) = rt.get_json("/api/v1/apps/multi/collections/orders").await;
    assert_eq!(orders.as_array().unwrap().len(), 1);
    let (_, items) = rt.get_json("/api/v1/apps/multi/collections/items").await;
    assert_eq!(items.as_array().unwrap().len(), 1);
    rt.shutdown().await;
}

// ── Platform Secrets ──

#[tokio::test]
async fn platform_secrets_crud() {
    let rt = TestRuntime::boot().await;
    let (s, _) = rt.post_json("/api/v1/platform/secrets", &json!({"key":"MY_KEY","value":"secret"})).await;
    assert_eq!(s, 200);

    let (_, keys) = rt.get_json("/api/v1/platform/secrets").await;
    assert!(keys.as_array().unwrap().contains(&json!("MY_KEY")));

    assert_eq!(rt.delete("/api/v1/platform/secrets/MY_KEY").await, 200);

    let (_, keys) = rt.get_json("/api/v1/platform/secrets").await;
    assert!(!keys.as_array().unwrap().contains(&json!("MY_KEY")));
    rt.shutdown().await;
}

#[tokio::test]
async fn platform_secrets_env() {
    let rt = TestRuntime::boot().await;
    rt.post_json("/api/v1/platform/secrets", &json!({"key":"ENV_KEY","value":"env_val"})).await;

    let (s, body) = rt.get_json("/api/v1/platform/secrets/env").await;
    assert_eq!(s, 200);
    assert_eq!(body["ENV_KEY"], "env_val");
    rt.shutdown().await;
}

#[tokio::test]
async fn platform_secrets_delete_nonexistent() {
    let rt = TestRuntime::boot().await;
    assert_eq!(rt.delete("/api/v1/platform/secrets/NOPE").await, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn platform_secrets_invalid_key() {
    let rt = TestRuntime::boot().await;
    for key in ["", "bad key!", "no-dashes", "no.dots"] {
        let (s, _) = rt.post_json("/api/v1/platform/secrets", &json!({"key": key, "value":"v"})).await;
        assert_eq!(s, 400, "key {key:?} should be rejected");
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn platform_secrets_change_triggers_worker_restart() {
    let rt = TestRuntime::boot().await;

    // set a platform secret — response should include workers_restarted
    let (s, body) = rt.post_json("/api/v1/platform/secrets", &json!({"key":"LLM_KEY","value":"val"})).await;
    assert_eq!(s, 200);
    assert!(body.get("workers_restarted").is_some(), "set: missing workers_restarted: {body}");

    // delete a platform secret — response should also include workers_restarted
    let (s, body) = rt.delete_json("/api/v1/platform/secrets/LLM_KEY").await;
    assert_eq!(s, 200);
    assert!(body.get("workers_restarted").is_some(), "delete: missing workers_restarted: {body}");

    rt.shutdown().await;
}

// ── AI Config ──

#[tokio::test]
async fn ai_config_get_set() {
    let rt = TestRuntime::boot().await;

    // Legacy /config/ai was replaced by /llm-models registry
    let (s, body) = rt.get_json("/api/v1/llm-models").await;
    assert_eq!(s, 200);
    assert!(body.as_array().unwrap().is_empty(), "no models configured initially");

    let model = json!({"id":"test-model","name":"default","provider":"Anthropic","model":"claude-sonnet-4-20250514","config":{},"is_default":true});
    let (s, body) = rt.post_json("/api/v1/llm-models", &model).await;
    assert_eq!(s, 201, "create model: {body}");

    let (s, body) = rt.get_json("/api/v1/llm-models").await;
    assert_eq!(s, 200);
    let models = body.as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["provider"], "Anthropic");
    assert_eq!(models[0]["model"], "claude-sonnet-4-20250514");
    assert_eq!(models[0]["is_default"], true);

    rt.delete("/api/v1/llm-models/test-model").await;
    rt.shutdown().await;
}

// ── DB Introspection ──

#[tokio::test]
async fn db_list_schemas() {
    let rt = TestRuntime::boot().await;
    rt.install("dbschema", "items").await;

    let (s, body) = rt.get_json("/api/v1/db/schemas").await;
    assert_eq!(s, 200);
    let names: Vec<&str> = body.as_array().unwrap().iter().filter_map(|s| s["schema_name"].as_str()).collect();
    assert!(names.contains(&"rootcx_system"), "should contain rootcx_system");
    assert!(names.contains(&"dbschema"), "should contain app schema");
    rt.shutdown().await;
}

#[tokio::test]
async fn db_list_tables() {
    let rt = TestRuntime::boot().await;
    rt.install("dbtables", "contacts").await;

    let (s, body) = rt.get_json("/api/v1/db/schemas/dbtables/tables").await;
    assert_eq!(s, 200);
    let tables: Vec<&str> = body.as_array().unwrap().iter().filter_map(|t| t["table_name"].as_str()).collect();
    assert!(tables.contains(&"contacts"));
    assert!(!body[0]["columns"].as_array().unwrap().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn db_execute_query() {
    let rt = TestRuntime::boot().await;
    rt.install("dbq", "items").await;
    rt.create("dbq", "items", &json!({"first_name":"A","last_name":"B"})).await;

    let (s, body) = rt.post_json("/api/v1/db/query", &json!({"sql":"SELECT * FROM items","schema":"dbq"})).await;
    assert_eq!(s, 200);
    assert!(body["columns"].is_array());
    assert_eq!(body["row_count"], 1);
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn db_query_rejects_dml() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.post_json("/api/v1/db/query", &json!({"sql":"DROP TABLE foo"})).await;
    assert_eq!(s, 400);
    assert!(body["error"].as_str().unwrap().to_lowercase().contains("select"));
    rt.shutdown().await;
}

#[tokio::test]
async fn db_query_rejects_writable_cte() {
    let rt = TestRuntime::boot().await;
    rt.install("wctx", "targets").await;
    let sql = "WITH x AS (INSERT INTO wctx.targets (id) VALUES (gen_random_uuid()) RETURNING *) SELECT * FROM x";
    let (s, body) = rt.post_json("/api/v1/db/query", &json!({"sql": sql})).await;
    assert_eq!(s, 400, "writable CTE must be rejected: {body}");
    assert!(body["error"].as_str().unwrap().contains("read-only"), "expected read-only error, got: {body}");
    rt.shutdown().await;
}

// ── Query Records ──

#[tokio::test]
async fn query_records_basic() {
    let rt = TestRuntime::boot().await;
    rt.install("qr", "contacts").await;
    rt.create("qr", "contacts", &json!({"first_name":"Alice","last_name":"A"})).await;
    rt.create("qr", "contacts", &json!({"first_name":"Bob","last_name":"B"})).await;
    rt.create("qr", "contacts", &json!({"first_name":"Charlie","last_name":"C"})).await;

    let (s, body) = rt.post_json("/api/v1/apps/qr/collections/contacts/query", &json!({
        "where": {"first_name": "Alice"},
        "limit": 10
    })).await;
    assert_eq!(s, 200);
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"][0]["first_name"], "Alice");
    assert_eq!(body["total"], 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn query_records_operators() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "qrop", "name": "qrop", "version": "1.0.0",
        "dataContract": [{ "entityName": "scores", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "value", "type": "number", "required": true },
        ]}]
    })).await;
    for (n, v) in [("low", 10), ("mid", 50), ("high", 90)] {
        rt.create("qrop", "scores", &json!({"name": n, "value": v})).await;
    }

    let (s, body) = rt.post_json("/api/v1/apps/qrop/collections/scores/query", &json!({
        "where": {"value": {"$gte": 50}},
        "orderBy": "value", "order": "asc"
    })).await;
    assert_eq!(s, 200);
    let data = body["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["name"], "mid");
    assert_eq!(data[1]["name"], "high");
    rt.shutdown().await;
}

#[tokio::test]
async fn query_records_or_combinator() {
    let rt = TestRuntime::boot().await;
    rt.install("qror", "contacts").await;
    rt.create("qror", "contacts", &json!({"first_name":"Alice","last_name":"A"})).await;
    rt.create("qror", "contacts", &json!({"first_name":"Bob","last_name":"B"})).await;
    rt.create("qror", "contacts", &json!({"first_name":"Charlie","last_name":"C"})).await;

    let (s, body) = rt.post_json("/api/v1/apps/qror/collections/contacts/query", &json!({
        "where": {"$or": [{"first_name":"Alice"}, {"first_name":"Charlie"}]}
    })).await;
    assert_eq!(s, 200);
    assert_eq!(body["total"], 2);
    rt.shutdown().await;
}

// ── Bulk Create ──

#[tokio::test]
async fn bulk_create_records() {
    let rt = TestRuntime::boot().await;
    rt.install("bulk", "contacts").await;

    let records: Vec<Value> = (0..5).map(|i| json!({"first_name": format!("U{i}"), "last_name": "L"})).collect();
    let (s, body) = rt.post_json("/api/v1/apps/bulk/collections/contacts/bulk", &json!(records)).await;
    assert_eq!(s, 201);
    assert_eq!(body.as_array().unwrap().len(), 5);

    let (_, all) = rt.get_json("/api/v1/apps/bulk/collections/contacts").await;
    assert_eq!(all.as_array().unwrap().len(), 5);
    rt.shutdown().await;
}

#[tokio::test]
async fn bulk_create_empty_array() {
    let rt = TestRuntime::boot().await;
    rt.install("bulke", "contacts").await;
    let (s, _) = rt.post_json("/api/v1/apps/bulke/collections/contacts/bulk", &json!([])).await;
    assert_eq!(s, 400);
    rt.shutdown().await;
}

// ── Auth Flow ──

#[tokio::test]
async fn auth_mode_always_required() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.get_json("/api/v1/auth/mode").await;
    assert_eq!(s, 200);
    assert_eq!(body["authRequired"], true);
    rt.shutdown().await;
}

#[tokio::test]
async fn auth_session_me_refresh_logout() {
    let rt = TestRuntime::boot().await;
    let body = rt.user_session("newuser@test.local").await;
    let access = body["accessToken"].as_str().unwrap();
    let refresh = body["refreshToken"].as_str().unwrap().to_string();

    // me
    let r = rt.client.get(rt.url("/api/v1/auth/me")).bearer_auth(access).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let me: Value = r.json().await.unwrap();
    assert_eq!(me["email"], "newuser@test.local");

    // refresh
    let r = rt.client.post(rt.url("/api/v1/auth/refresh")).json(&json!({"refreshToken": refresh})).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let rb: Value = r.json().await.unwrap();
    assert!(rb["accessToken"].is_string());

    // logout
    let r = rt.client.post(rt.url("/api/v1/auth/logout")).json(&json!({"refreshToken": refresh})).send().await.unwrap();
    assert_eq!(r.status(), 200);

    let (status, _) = rt.post_unauthed("/api/v1/auth/refresh", &json!({"refreshToken": refresh})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a revoked session must not refresh");

    rt.shutdown().await;
}

#[tokio::test]
async fn mcp_access_token_is_rejected_by_rest_authentication() {
    let rt = TestRuntime::boot().await;
    let (user_id, email): (uuid::Uuid, String) = sqlx::query_as(
        "SELECT id, email FROM rootcx_system.users WHERE email = 'admin@test.local'",
    )
    .fetch_one(rt.pool())
    .await
    .unwrap();
    let token = rootcx_core::auth::jwt::encode_access_for_audience(
        rt.runtime.auth_config(),
        user_id,
        &email,
        "https://tenant.rootcx.com/mcp",
        "mcp:read",
    )
    .unwrap();

    let requests = [
        (Method::GET, "/api/v1/auth/me", None),
        (
            Method::POST,
            "/api/v1/apps/any-app/rpc",
            Some(json!({ "method": "read" })),
        ),
    ];
    for (method, path, body) in requests {
        let (status, _) = rt.request_as(method, path, &token, body.as_ref()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "MCP token must not authenticate REST route {path}",
        );
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn local_auth_endpoints_are_removed() {
    let rt = TestRuntime::boot().await;
    for path in ["/api/v1/auth/login", "/api/v1/auth/register"] {
        let (status, _) = rt.post_unauthed(path, &json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "removed endpoint {path}");
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn auth_migration_preserves_users_roles_and_sessions() {
    let rt = TestRuntime::boot().await;
    let (_, before) = rt.get_json("/api/v1/auth/me").await;
    let (_, roles_before) = rt.get_json("/api/v1/roles/assignments").await;
    let session = rt.user_session("migration@test.local").await;
    sqlx::raw_sql(
        "ALTER TABLE rootcx_system.users ADD COLUMN password_hash TEXT;
         UPDATE rootcx_system.users SET password_hash = 'retired-test-hash';",
    ).execute(rt.pool()).await.unwrap();

    sqlx::raw_sql(include_str!("../migrations/20260922000000_remove_local_password_auth.sql"))
        .execute(rt.pool()).await.unwrap();

    let (status, after) = rt.get_json("/api/v1/auth/me").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before, after);
    let (_, roles_after) = rt.get_json("/api/v1/roles/assignments").await;
    assert_eq!(roles_before, roles_after);
    let (status, _) = rt.post_unauthed("/api/v1/auth/refresh", &json!({
        "refreshToken": session["refreshToken"],
    })).await;
    assert_eq!(status, StatusCode::OK, "existing sessions survive the migration");
    let has_hash: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns
         WHERE table_schema = 'rootcx_system' AND table_name = 'users' AND column_name = 'password_hash')",
    ).fetch_one(rt.pool()).await.unwrap();
    assert!(!has_hash, "retired credentials must be removed");
    rt.shutdown().await;
}

#[tokio::test]
async fn auth_list_users() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.get_json("/api/v1/users").await;
    assert_eq!(s, 200);
    let users = body.as_array().unwrap();
    assert!(users.iter().any(|u| u["email"] == "admin@test.local"));
    rt.shutdown().await;
}

// ── RBAC ──

#[tokio::test]
async fn rbac_list_roles() {
    let rt = TestRuntime::boot().await;
    rt.install("rbacapp", "items").await;

    let (s, body) = rt.get_json("/api/v1/roles").await;
    assert_eq!(s, 200);
    let roles = body.as_array().unwrap();
    assert!(roles.iter().any(|r| r["name"] == "admin"), "should have built-in admin role");
    rt.shutdown().await;
}

#[tokio::test]
async fn rbac_create_and_delete_role() {
    let rt = TestRuntime::boot().await;
    rt.install("rbacc", "items").await;

    let (s, _) = rt.post_json("/api/v1/roles", &json!({
        "name": "editor",
        "description": "Can edit items",
        "permissions": ["app:rbacc:items.read", "app:rbacc:items.update"]
    })).await;
    assert_eq!(s, 200);

    let (_, roles) = rt.get_json("/api/v1/roles").await;
    assert!(roles.as_array().unwrap().iter().any(|r| r["name"] == "editor"));

    assert_eq!(rt.delete("/api/v1/roles/editor").await, 200);

    let (_, roles) = rt.get_json("/api/v1/roles").await;
    assert!(!roles.as_array().unwrap().iter().any(|r| r["name"] == "editor"));
    rt.shutdown().await;
}

#[tokio::test]
async fn rbac_cannot_create_admin_role() {
    let rt = TestRuntime::boot().await;
    rt.install("rbacadm", "items").await;

    let (s, _) = rt.post_json("/api/v1/roles", &json!({"name":"admin"})).await;
    assert!(s == 400 || s == 409, "creating admin role should fail, got {s}");
    rt.shutdown().await;
}

#[tokio::test]
async fn rbac_assign_and_revoke_role() {
    let rt = TestRuntime::boot().await;
    rt.install("rbacas", "items").await;

    // register a second user
    rt.create_user("rbacuser@test.local").await;

    // get user id
    let (_, users) = rt.get_json("/api/v1/users").await;
    let user_id = users.as_array().unwrap().iter()
        .find(|u| u["email"] == "rbacuser@test.local").unwrap()["id"].as_str().unwrap().to_string();

    // create role
    rt.post_json("/api/v1/roles", &json!({"name":"viewer","permissions":["app:rbacas:items.read"]})).await;

    // assign
    let (s, _) = rt.post_json("/api/v1/roles/assign", &json!({"userId": user_id, "role": "viewer"})).await;
    assert_eq!(s, 200);

    // list assignments
    let (s, body) = rt.get_json("/api/v1/roles/assignments").await;
    assert_eq!(s, 200);
    assert!(body.as_array().unwrap().iter().any(|a| a["role"] == "viewer"));

    // revoke
    let (s, _) = rt.post_json("/api/v1/roles/revoke", &json!({"userId": user_id, "role": "viewer"})).await;
    assert_eq!(s, 200);

    rt.shutdown().await;
}

#[tokio::test]
async fn rbac_my_permissions() {
    let rt = TestRuntime::boot().await;
    rt.install("rbacperm", "items").await;

    let (s, body) = rt.get_json("/api/v1/permissions").await;
    assert_eq!(s, 200);
    let roles: Vec<&str> = body["roles"].as_array().unwrap().iter().filter_map(|r| r.as_str()).collect();
    assert!(roles.contains(&"admin"), "first user should be admin");
    rt.shutdown().await;
}

#[tokio::test]
async fn rbac_available_permissions() {
    let rt = TestRuntime::boot().await;
    rt.install("rbacavail", "items").await;

    // Unauthenticated -> 401
    assert_eq!(rt.get_unauthed("/api/v1/permissions/available").await, 401);

    // Admin (holds `*`) sees all permissions
    let (s, body) = rt.get_json("/api/v1/permissions/available").await;
    assert_eq!(s, 200);
    let keys: Vec<&str> = body.as_array().unwrap().iter().filter_map(|p| p["key"].as_str()).collect();
    assert!(keys.contains(&"app:rbacavail:items.read"));
    assert!(keys.contains(&"app:rbacavail:items.create"));

    // Limited user: only sees permissions within their granted namespace
    let limited_token = rt.create_user("limited@test.local").await;
    let (_, users) = rt.get_json("/api/v1/users").await;
    let uid = users.as_array().unwrap().iter()
        .find(|u| u["email"] == "limited@test.local").unwrap()["id"].as_str().unwrap().to_string();
    rt.post_json("/api/v1/roles", &json!({"name":"reader","permissions":["app:rbacavail:items.read"]})).await;
    rt.post_json("/api/v1/roles/assign", &json!({"userId": uid, "role": "reader"})).await;

    let (s, body) = rt.request_as(Method::GET, "/api/v1/permissions/available", &limited_token, None).await;
    assert_eq!(s, 200);
    let limited_keys: Vec<&str> = body.as_array().unwrap().iter().filter_map(|p| p["key"].as_str()).collect();
    assert!(limited_keys.contains(&"app:rbacavail:items.read"));
    assert!(!limited_keys.contains(&"app:rbacavail:items.create"));

    rt.shutdown().await;
}

// ── MCP Servers ──

#[tokio::test]
async fn mcp_servers_register_and_remove() {
    let rt = TestRuntime::boot().await;

    let (s, body) = rt.post_json("/api/v1/mcp-servers", &json!({
        "name": "test-mcp",
        "transport": {"type": "stdio", "command": "echo", "args": ["hello"]}
    })).await;
    assert_eq!(s, 200);
    assert_eq!(body["name"], "test-mcp");

    let (s, body) = rt.get_json("/api/v1/mcp-servers/test-mcp").await;
    assert_eq!(s, 200);
    assert_eq!(body["name"], "test-mcp");

    let (_, list) = rt.get_json("/api/v1/mcp-servers").await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    assert_eq!(rt.delete("/api/v1/mcp-servers/test-mcp").await, 200);

    let (_, list) = rt.get_json("/api/v1/mcp-servers").await;
    assert!(list.as_array().unwrap().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn mcp_servers_get_nonexistent() {
    let rt = TestRuntime::boot().await;
    let (s, _) = rt.get_json("/api/v1/mcp-servers/nope").await;
    assert_eq!(s, 404);
    rt.shutdown().await;
}

// ── Tools Registry ──

#[tokio::test]
async fn tools_execute_unknown() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.post_json("/api/v1/tools/nonexistent/execute", &json!({"appId":"x","args":{}})).await;
    assert_eq!(s, 404);
    assert!(body["error"].as_str().unwrap().contains("unknown"));
    rt.shutdown().await;
}

// ── App Actions (list_actions / call_action tools) ──

fn manifest_with_actions() -> Value {
    json!({
        "appId": "actapp", "name": "Action App", "version": "1.0.0",
        "dataContract": [{ "entityName": "contacts", "fields": [
            { "name": "name", "type": "text", "required": true }
        ]}],
        "actions": [
            {
                "id": "greet",
                "name": "Greet",
                "description": "Returns a greeting",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" } }, "required": ["name"] }
            },
            {
                "id": "compute",
                "name": "Compute",
                "description": "Double a number",
                "inputSchema": { "type": "object", "properties": { "value": { "type": "number" } }, "required": ["value"] }
            }
        ],
        "instructions": "Use greet to say hello, compute to double numbers."
    })
}

#[tokio::test]
async fn list_actions_empty_when_no_actions() {
    let rt = TestRuntime::boot().await;
    rt.install("noact", "items").await;
    let (s, body) = rt.post_json("/api/v1/tools/list_actions/execute", &json!({
        "appId": "noact", "args": {}
    })).await;
    assert_eq!(s, 200);
    assert!(body.as_array().unwrap().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn list_actions_returns_declared_actions() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&manifest_with_actions()).await;
    let (s, body) = rt.post_json("/api/v1/tools/list_actions/execute", &json!({
        "appId": "actapp", "args": {}
    })).await;
    assert_eq!(s, 200);
    let apps = body.as_array().unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["appId"], "actapp");
    assert_eq!(apps[0]["instructions"], "Use greet to say hello, compute to double numbers.");
    let actions = apps[0]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert!(actions.iter().any(|a| a["id"] == "greet"));
    assert!(actions.iter().any(|a| a["id"] == "compute"));
    rt.shutdown().await;
}

#[tokio::test]
async fn list_actions_filters_by_app() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&manifest_with_actions()).await;
    rt.install("other", "items").await;
    let (s, body) = rt.post_json("/api/v1/tools/list_actions/execute", &json!({
        "appId": "actapp", "args": { "app": "actapp" }
    })).await;
    assert_eq!(s, 200);
    let apps = body.as_array().unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0]["appId"], "actapp");
    rt.shutdown().await;
}

#[tokio::test]
async fn list_actions_filter_nonexistent_app() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.post_json("/api/v1/tools/list_actions/execute", &json!({
        "appId": "_", "args": { "app": "does_not_exist" }
    })).await;
    assert_eq!(s, 200);
    assert!(body.as_array().unwrap().is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn action_permissions_synced_at_install() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&manifest_with_actions()).await;

    let (_, perms) = rt.get_json("/api/v1/permissions/available").await;
    let keys: Vec<&str> = perms.as_array().unwrap().iter()
        .filter_map(|p| p["key"].as_str())
        .collect();
    assert!(keys.contains(&"app:actapp:action:greet"), "greet permission missing: {keys:?}");
    assert!(keys.contains(&"app:actapp:action:compute"), "compute permission missing: {keys:?}");
    rt.shutdown().await;
}

fn typed_manifest() -> Value {
    json!({
        "appId": "typed", "name": "typed", "version": "1.0.0",
        "dataContract": [
            { "entityName": "parent", "fields": [
                { "name": "label", "type": "text", "required": true }
            ]},
            { "entityName": "child", "fields": [
                { "name": "ref_id", "type": "entity_link", "references": { "entity": "parent", "field": "id" } },
                { "name": "label", "type": "text" },
                { "name": "score", "type": "number" },
                { "name": "active", "type": "boolean" },
                { "name": "day", "type": "date" },
                { "name": "ts", "type": "timestamp" },
                { "name": "meta", "type": "json" },
                { "name": "tags", "type": "[text]" },
                { "name": "vals", "type": "[number]" },
            ]}
        ]
    })
}

#[tokio::test]
async fn typed_bindings_create_roundtrip() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&typed_manifest()).await;

    let parent = rt.create("typed", "parent", &json!({"label": "p"})).await;
    let pid = parent["id"].as_str().unwrap();

    let row = rt
        .create(
            "typed",
            "child",
            &json!({
                "ref_id": pid,
                "label": "x",
                "score": 42.5,
                "active": true,
                "day": "2026-03-15",
                "ts": "2026-03-15T10:30:00Z",
                "meta": {"k": 1},
                "tags": ["a", "b"],
                "vals": [1.1, 2.2],
            }),
        )
        .await;

    assert_eq!(row["ref_id"], pid);
    assert_eq!(row["label"], "x");
    assert_eq!(row["score"], 42.5);
    assert_eq!(row["active"], true);
    assert_eq!(row["day"], "2026-03-15");
    assert!(row["ts"].as_str().unwrap().starts_with("2026-03-15T10:30:00"), "ts={}", row["ts"]);
    assert_eq!(row["meta"], json!({"k": 1}));
    assert_eq!(row["tags"], json!(["a", "b"]));
    assert_eq!(row["vals"], json!([1.1, 2.2]));
    rt.shutdown().await;
}

#[tokio::test]
async fn typed_bindings_null_values() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&typed_manifest()).await;

    let row = rt
        .create(
            "typed",
            "child",
            &json!({
                "ref_id": null, "label": null, "score": null,
                "active": null, "day": null, "ts": null,
                "meta": null, "tags": null, "vals": null,
            }),
        )
        .await;

    for field in ["ref_id", "label", "score", "active", "day", "ts", "meta", "tags", "vals"] {
        assert!(row[field].is_null(), "{field} should be null, got: {}", row[field]);
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn typed_bindings_update() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&typed_manifest()).await;

    let id = rt.create("typed", "child", &json!({"label": "old"})).await["id"].as_str().unwrap().to_string();

    let (s, updated) = rt
        .patch_json(
            &format!("/api/v1/apps/typed/collections/child/{id}"),
            &json!({"day": "2026-12-25", "ts": "2026-12-25T00:00:00Z", "score": 99.9}),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(updated["day"], "2026-12-25");
    assert!(updated["ts"].as_str().unwrap().starts_with("2026-12-25T00:00:00"), "ts={}", updated["ts"]);
    assert_eq!(updated["score"], 99.9);
    rt.shutdown().await;
}

fn decimal_manifest(app_id: &str) -> Value {
    json!({
        "appId": app_id, "name": app_id, "version": "1.0.0",
        "dataContract": [{ "entityName": "prices", "fields": [
            { "name": "sku", "type": "text", "required": true },
            {
                "name": "sale_price", "type": "decimal", "required": true,
                "precision": 30, "scale": 8
            },
            { "name": "source_price", "type": "decimal" },
            {
                "name": "tax_rate", "type": "decimal",
                "precision": 30, "scale": 20,
                "default_value": "0.12345678901234567890"
            },
        ]}]
    })
}

#[tokio::test]
async fn decimal_crud_preserves_values_outside_javascript_safe_range() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&decimal_manifest("decimal_crud")).await;

    let sale_price = "9007199254740993.12345678";
    let source_price = "0.123456789012345678901234567890";
    let created = rt.create("decimal_crud", "prices", &json!({
        "sku": "EXACT-1",
        "sale_price": sale_price,
        "source_price": source_price,
    })).await;
    assert_eq!(created["sale_price"], sale_price);
    assert_eq!(created["source_price"], source_price);
    assert_eq!(created["tax_rate"], "0.12345678901234567890");

    let (status, result) = rt.post_json(
        "/api/v1/apps/decimal_crud/collections/prices/query",
        &json!({ "where": { "sale_price": { "$eq": sale_price } } }),
    ).await;
    assert_eq!(status, 200, "decimal query failed: {result}");
    assert_eq!(result["data"][0]["sale_price"], sale_price);
    assert_eq!(result["data"][0]["source_price"], source_price);

    let id = created["id"].as_str().unwrap();
    let updated_price = "42.00000001";
    let (status, updated) = rt.patch_json(
        &format!("/api/v1/apps/decimal_crud/collections/prices/{id}"),
        &json!({ "sale_price": updated_price }),
    ).await;
    assert_eq!(status, 200, "decimal update failed: {updated}");
    assert_eq!(updated["sale_price"], updated_price);

    rt.shutdown().await;
}

#[tokio::test]
async fn decimal_manifest_materializes_a_stable_numeric_schema() {
    let rt = TestRuntime::boot().await;
    let manifest = decimal_manifest("decimal_schema");
    rt.install_manifest(&manifest).await;

    let column_types: Vec<(String,)> = sqlx::query_as(
        "SELECT format_type(a.atttypid, a.atttypmod)
         FROM pg_attribute a
         JOIN pg_class c ON c.oid = a.attrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'decimal_schema'
           AND c.relname = 'prices'
           AND a.attname IN ('sale_price', 'source_price')
         ORDER BY a.attname",
    ).fetch_all(rt.pool()).await.unwrap();
    assert_eq!(column_types, vec![("numeric(30,8)".to_string(),), ("numeric".to_string(),)]);

    let (status, verification) = rt.post_json("/api/v1/apps/schema/verify", &manifest).await;
    assert_eq!(status, 200, "schema verification failed: {verification}");
    let verification: SchemaVerification = serde_json::from_value(verification).unwrap();
    assert!(verification.compliant, "decimal schema should be stable: {:?}", verification.changes);

    rt.shutdown().await;
}

#[tokio::test]
async fn decimal_create_rejects_an_inexact_json_number() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&decimal_manifest("decimal_input")).await;

    let (status, body) = rt.post_json(
        "/api/v1/apps/decimal_input/collections/prices",
        &json!({ "sku": "INVALID", "sale_price": 12.34 }),
    ).await;
    assert_eq!(status, 400, "JSON numbers must not cross the exact-decimal boundary: {body}");
    assert_eq!(body["error"], "decimal value must be a JSON string");

    rt.shutdown().await;
}

#[tokio::test]
async fn decimal_database_query_serializes_numeric_as_an_exact_json_string() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&decimal_manifest("decimal_query")).await;
    let exact = "9007199254740993.12345678901234567890";
    rt.create("decimal_query", "prices", &json!({
        "sku": "EXACT-QUERY",
        "sale_price": "1.00000000",
        "source_price": exact,
    })).await;

    let (status, body) = rt.post_json(
        "/api/v1/db/query",
        &json!({ "sql": "SELECT source_price FROM prices", "schema": "decimal_query" }),
    ).await;
    assert_eq!(status, 200, "database query failed: {body}");
    assert_eq!(body["rows"][0][0], exact);

    rt.shutdown().await;
}

#[tokio::test]
async fn typed_bindings_text_not_cast_as_date() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "txtdate", "name": "txtdate", "version": "1.0.0",
        "dataContract": [{ "entityName": "notes", "fields": [
            { "name": "body", "type": "text", "required": true },
        ]}]
    }))
    .await;

    for val in ["2026-01-01", "550e8400-e29b-41d4-a716-446655440000", "2026-01-01T00:00:00Z"] {
        let row = rt.create("txtdate", "notes", &json!({"body": val})).await;
        assert_eq!(row["body"], val, "text field should preserve literal string");
    }
    rt.shutdown().await;
}

#[tokio::test]
async fn verify_schema_compliant() {
    let rt = TestRuntime::boot().await;
    let manifest = json!({
        "appId": "vsc", "name": "vsc", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
        ]}]
    });
    rt.install_manifest(&manifest).await;

    let (s, body) = rt.post_json("/api/v1/apps/schema/verify", &manifest).await;
    assert_eq!(s, 200);
    let result: SchemaVerification = serde_json::from_value(body).unwrap();
    assert!(result.compliant, "same manifest should be compliant");
    assert!(result.changes.is_empty());
    rt.shutdown().await;
}

#[tokio::test]
async fn verify_schema_detects_new_column() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "vsnc", "name": "vsnc", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
        ]}]
    }))
    .await;

    let v2 = json!({
        "appId": "vsnc", "name": "vsnc", "version": "1.1.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "email", "type": "text" },
        ]}]
    });
    let (s, body) = rt.post_json("/api/v1/apps/schema/verify", &v2).await;
    assert_eq!(s, 200);
    let result: SchemaVerification = serde_json::from_value(body).unwrap();
    assert!(!result.compliant);
    assert_eq!(result.changes.len(), 1);
    assert_eq!(result.changes[0].change_type, "add_column");
    assert_eq!(result.changes[0].column, "email");
    rt.shutdown().await;
}

#[tokio::test]
async fn verify_schema_detects_drop() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "vsd", "name": "vsd", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "legacy", "type": "text" },
        ]}]
    }))
    .await;

    let v2 = json!({
        "appId": "vsd", "name": "vsd", "version": "1.1.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
        ]}]
    });
    let (s, body) = rt.post_json("/api/v1/apps/schema/verify", &v2).await;
    assert_eq!(s, 200);
    let result: SchemaVerification = serde_json::from_value(body).unwrap();
    assert!(!result.compliant);
    assert!(result.changes.iter().any(|c| c.change_type == "drop_column" && c.column == "legacy"));
    rt.shutdown().await;
}

#[tokio::test]
async fn verify_schema_detects_type_change() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "vstc", "name": "vstc", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "score", "type": "text" },
        ]}]
    }))
    .await;

    let v2 = json!({
        "appId": "vstc", "name": "vstc", "version": "1.1.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "score", "type": "number" },
        ]}]
    });
    let (s, body) = rt.post_json("/api/v1/apps/schema/verify", &v2).await;
    assert_eq!(s, 200);
    let result: SchemaVerification = serde_json::from_value(body).unwrap();
    assert!(!result.compliant);
    assert!(result.changes.iter().any(|c| c.change_type == "alter_type" && c.column == "score"));
    rt.shutdown().await;
}

#[tokio::test]
async fn verify_schema_no_table_detects_create() {
    let rt = TestRuntime::boot().await;
    let manifest = json!({
        "appId": "vsnt", "name": "vsnt", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "name", "type": "text", "required": true },
        ]}]
    });
    let (s, body) = rt.post_json("/api/v1/apps/schema/verify", &manifest).await;
    assert_eq!(s, 200);
    let result: SchemaVerification = serde_json::from_value(body).unwrap();
    assert!(!result.compliant, "missing table should be detected as create_table change");
    assert!(result.changes.iter().any(|c| c.change_type == "create_table" && c.entity == "items"));
    rt.shutdown().await;
}

#[tokio::test]
async fn identity_linked_query_cross_app() {
    let rt = TestRuntime::boot().await;

    // CRM with companies identified by name
    rt.install_manifest(&json!({
        "appId": "crm_link", "name": "CRM", "version": "1.0.0",
        "dataContract": [{ "entityName": "companies", "identityKind": "organization", "identityKey": "name", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "industry", "type": "text" }
        ]}]
    })).await;

    // Billing with customers identified by the same key
    rt.install_manifest(&json!({
        "appId": "bill_link", "name": "Billing", "version": "1.0.0",
        "dataContract": [{ "entityName": "customers", "identityKind": "organization", "identityKey": "name", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "vat_number", "type": "text" }
        ]}]
    })).await;

    // Create matching records
    rt.create("crm_link", "companies", &json!({"name": "Acme Corp", "industry": "Tech"})).await;
    rt.create("bill_link", "customers", &json!({"name": "Acme Corp", "vat_number": "BE123"})).await;
    rt.create("crm_link", "companies", &json!({"name": "Other Inc", "industry": "Finance"})).await;

    // Query with linked=true
    let (s, body) = rt.post_json("/api/v1/apps/crm_link/collections/companies/query", &json!({"linked": true})).await;
    assert_eq!(s, 200);
    let data = body["data"].as_array().unwrap();

    let acme = data.iter().find(|r| r["name"] == "Acme Corp").unwrap();
    assert!(acme["_linked"]["bill_link"].is_object(), "Acme should have billing linked data");
    assert_eq!(acme["_linked"]["bill_link"]["entity"], "customers");
    assert_eq!(acme["_linked"]["bill_link"]["data"]["vat_number"], "BE123");

    let other = data.iter().find(|r| r["name"] == "Other Inc").unwrap();
    assert!(other.get("_linked").is_none(), "Other Inc has no billing match");

    // Query with linked=["bill_link"] (subset)
    let (_, body2) = rt.post_json("/api/v1/apps/crm_link/collections/companies/query", &json!({"linked": ["bill_link"]})).await;
    let acme2 = body2["data"].as_array().unwrap().iter().find(|r| r["name"] == "Acme Corp").unwrap();
    assert!(acme2["_linked"]["bill_link"].is_object());

    // Query without linked — no _linked field
    let (_, body3) = rt.post_json("/api/v1/apps/crm_link/collections/companies/query", &json!({})).await;
    let acme3 = body3["data"].as_array().unwrap().iter().find(|r| r["name"] == "Acme Corp").unwrap();
    assert!(acme3.get("_linked").is_none(), "no _linked without opt-in");

    rt.shutdown().await;
}

#[tokio::test]
async fn identity_linked_via_get_query_param() {
    let rt = TestRuntime::boot().await;

    rt.install_manifest(&json!({
        "appId": "crm_qp", "name": "CRM", "version": "1.0.0",
        "dataContract": [{ "entityName": "contacts", "identityKind": "person", "identityKey": "email", "fields": [
            { "name": "email", "type": "text", "required": true },
            { "name": "name", "type": "text" }
        ]}]
    })).await;
    rt.install_manifest(&json!({
        "appId": "help_qp", "name": "Helpdesk", "version": "1.0.0",
        "dataContract": [{ "entityName": "requesters", "identityKind": "person", "identityKey": "email", "fields": [
            { "name": "email", "type": "text", "required": true },
            { "name": "priority", "type": "text" }
        ]}],
        "permissions": { "permissions": [{ "key": "requesters.read", "description": "read" }]}
    })).await;

    rt.create("crm_qp", "contacts", &json!({"email": "john@acme.com", "name": "John"})).await;
    rt.create("help_qp", "requesters", &json!({"email": "john@acme.com", "priority": "high"})).await;

    let (s, body) = rt.get_json("/api/v1/apps/crm_qp/collections/contacts?linked=true").await;
    assert_eq!(s, 200);
    let data = body.as_array().unwrap();
    let john = &data[0];
    assert_eq!(john["_linked"]["help_qp"]["data"]["priority"], "high");

    rt.shutdown().await;
}

#[tokio::test]
async fn identity_index_cleanup_on_removal() {
    let rt = TestRuntime::boot().await;

    // Install with identity
    rt.install_manifest(&json!({
        "appId": "idx_clean", "name": "Test", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "identityKind": "product", "identityKey": "sku", "fields": [
            { "name": "sku", "type": "text", "required": true }
        ]}]
    })).await;

    // Reinstall without identity
    rt.install_manifest(&json!({
        "appId": "idx_clean", "name": "Test", "version": "1.0.1",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "sku", "type": "text", "required": true }
        ]}]
    })).await;

    // Verify no _linked enrichment happens (identity was removed)
    rt.create("idx_clean", "items", &json!({"sku": "ABC"})).await;
    let (_, body) = rt.post_json("/api/v1/apps/idx_clean/collections/items/query", &json!({"linked": true})).await;
    let item = &body["data"].as_array().unwrap()[0];
    assert!(item.get("_linked").is_none(), "no identity = no linked enrichment");

    rt.shutdown().await;
}

/// A refused manifest is the author's mistake, so it must come back as 400 with
/// the reason. This used to assert 500: the validator's message was built and then
/// dropped by the catch-all error arm, leaving "internal error" and nothing to act
/// on.
#[tokio::test]
async fn identity_manifest_validation_rejects_invalid() {
    let rt = TestRuntime::boot().await;

    for (app_id, entity, expected) in [
        (
            "bad_id",
            json!({ "entityName": "items", "identityKind": "product", "fields": [{ "name": "sku", "type": "text" }] }),
            "identityKind and identityKey must both be set",
        ),
        (
            "bad_id2",
            json!({ "entityName": "items", "identityKind": "product", "identityKey": "missing_field",
                    "fields": [{ "name": "sku", "type": "text" }] }),
            "identityKey 'missing_field' not found",
        ),
    ] {
        let (s, body) = rt.post_json("/api/v1/apps", &json!({
            "appId": app_id, "name": "Bad", "version": "1.0.0", "dataContract": [entity],
        })).await;
        assert_eq!(s, 400, "{app_id} must be refused as a bad request: {body}");
        assert!(body.to_string().contains(expected), "{app_id}: {body}");
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn identity_verify_detects_index_changes() {
    let rt = TestRuntime::boot().await;

    // Install without identity
    rt.install_manifest(&json!({
        "appId": "vfy_id", "name": "Test", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "sku", "type": "text", "required": true }
        ]}]
    })).await;

    // Verify with identity added — should detect missing index
    let (s, body) = rt.post_json("/api/v1/apps/schema/verify", &json!({
        "appId": "vfy_id", "name": "Test", "version": "1.0.1",
        "dataContract": [{ "entityName": "items", "identityKind": "product", "identityKey": "sku", "fields": [
            { "name": "sku", "type": "text", "required": true }
        ]}]
    })).await;
    assert_eq!(s, 200);
    let result: SchemaVerification = serde_json::from_value(body).unwrap();
    assert!(!result.compliant);
    assert!(result.changes.iter().any(|c| c.change_type == "add_identity_index" && c.entity == "items"));

    // Now install with identity
    rt.install_manifest(&json!({
        "appId": "vfy_id", "name": "Test", "version": "1.0.1",
        "dataContract": [{ "entityName": "items", "identityKind": "product", "identityKey": "sku", "fields": [
            { "name": "sku", "type": "text", "required": true }
        ]}]
    })).await;

    // Verify removing identity — should detect orphaned index
    let (_, body2) = rt.post_json("/api/v1/apps/schema/verify", &json!({
        "appId": "vfy_id", "name": "Test", "version": "1.0.2",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "sku", "type": "text", "required": true }
        ]}]
    })).await;
    let result2: SchemaVerification = serde_json::from_value(body2).unwrap();
    assert!(!result2.compliant);
    assert!(result2.changes.iter().any(|c| c.change_type == "drop_identity_index" && c.entity == "items"));

    rt.shutdown().await;
}

#[tokio::test]
async fn federated_query_across_apps() {
    let rt = TestRuntime::boot().await;

    rt.install_manifest(&json!({
        "appId": "crm_fed", "name": "CRM", "version": "1.0.0",
        "dataContract": [{ "entityName": "companies", "identityKind": "company", "identityKey": "name", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "industry", "type": "text" }
        ]}]
    })).await;

    rt.install_manifest(&json!({
        "appId": "bill_fed", "name": "Billing", "version": "1.0.0",
        "dataContract": [{ "entityName": "company", "identityKind": "company", "identityKey": "name", "fields": [
            { "name": "name", "type": "text", "required": true },
            { "name": "vat", "type": "text" }
        ]}]
    })).await;

    rt.create("crm_fed", "companies", &json!({"name": "Acme Corp", "industry": "Tech"})).await;
    rt.create("crm_fed", "companies", &json!({"name": "Beta Inc", "industry": "Finance"})).await;
    rt.create("bill_fed", "company", &json!({"name": "Acme Corp", "vat": "BE123"})).await;
    rt.create("bill_fed", "company", &json!({"name": "Gamma Ltd", "vat": "FR456"})).await;

    let (s, body) = rt.post_json("/api/v1/federated/company/query", &json!({})).await;
    assert_eq!(s, 200);
    let data = body["data"].as_array().unwrap();
    assert_eq!(body["total"], 4, "should return all companies from both apps");

    // Each record has _source
    for record in data {
        assert!(record["_source"]["app"].is_string(), "missing _source.app");
        assert!(record["_source"]["entity"].is_string(), "missing _source.entity");
    }

    let crm_records: Vec<_> = data.iter().filter(|r| r["_source"]["app"] == "crm_fed").collect();
    let bill_records: Vec<_> = data.iter().filter(|r| r["_source"]["app"] == "bill_fed").collect();
    assert_eq!(crm_records.len(), 2);
    assert_eq!(bill_records.len(), 2);

    // With where filter
    let (_, body2) = rt.post_json("/api/v1/federated/company/query", &json!({"where": {"name": "Acme Corp"}})).await;
    let data2 = body2["data"].as_array().unwrap();
    assert_eq!(data2.len(), 2, "Acme Corp exists in both apps");

    // Empty identityKind
    let (s3, body3) = rt.post_json("/api/v1/federated/nonexistent/query", &json!({})).await;
    assert_eq!(s3, 200);
    assert_eq!(body3["total"], 0);

    rt.shutdown().await;
}

// ── OIDC ────────────────────────────────────────────────────────────────────

/// Seed a provider directly in DB (bypasses discovery validation).
async fn seed_oidc_provider(pool: &sqlx::PgPool, id: &str, display_name: &str, enabled: bool) {
    sqlx::query(
        "INSERT INTO rootcx_system.oidc_providers
            (id, display_name, issuer_url, client_id, scopes, auto_register, default_role, enabled)
         VALUES ($1, $2, 'https://fake.example.com', 'cid', '{openid}', true, 'admin', $3)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(display_name)
    .bind(enabled)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn oidc_auth_mode_includes_providers() {
    let rt = TestRuntime::boot().await;

    // Baseline: no providers
    let (s, body) = rt.get_json("/api/v1/auth/mode").await;
    assert_eq!(s, 200);
    assert!(body["providers"].as_array().unwrap().is_empty());
    assert!(body.get("passwordLoginEnabled").is_none());

    // Seed one provider
    seed_oidc_provider(rt.pool(), "acme", "Acme SSO", true).await;
    let (_, body) = rt.get_json("/api/v1/auth/mode").await;
    let providers = body["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0]["id"], "acme");
    assert_eq!(providers[0]["displayName"], "Acme SSO");

    // Disabled provider is excluded
    seed_oidc_provider(rt.pool(), "hidden", "Hidden", false).await;
    let (_, body) = rt.get_json("/api/v1/auth/mode").await;
    assert_eq!(body["providers"].as_array().unwrap().len(), 1, "disabled provider must not appear");

    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_list_providers_is_public() {
    let rt = TestRuntime::boot().await;

    // Unauthenticated access should work (login screen needs this)
    let r = rt.client.get(rt.url("/api/v1/auth/oidc/providers")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert!(body.as_array().unwrap().is_empty());

    seed_oidc_provider(rt.pool(), "corp", "Corp IdP", true).await;
    seed_oidc_provider(rt.pool(), "disabled", "Off", false).await;

    let r = rt.client.get(rt.url("/api/v1/auth/oidc/providers")).send().await.unwrap();
    let body: Value = r.json().await.unwrap();
    let ids: Vec<&str> = body.as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["corp"], "only enabled providers are listed");

    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_upsert_provider_validation() {
    let rt = TestRuntime::boot().await;

    for (label, body, expected_status) in [
        ("empty id", json!({"id":"","displayName":"X","issuerUrl":"https://x.com","clientId":"c"}), 400),
        ("empty issuer", json!({"id":"x","displayName":"X","issuerUrl":"","clientId":"c"}), 400),
        ("empty client_id", json!({"id":"x","displayName":"X","issuerUrl":"https://x.com","clientId":""}), 400),
        ("http non-localhost", json!({"id":"x","displayName":"X","issuerUrl":"http://evil.com","clientId":"c"}), 400),
    ] {
        let (s, _) = rt.post_json("/api/v1/auth/oidc/providers", &body).await;
        assert_eq!(s, expected_status, "upsert validation: {label}");
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_upsert_provider_rejects_unauthenticated() {
    let rt = TestRuntime::boot().await;
    let body = json!({"id":"x","displayName":"X","issuerUrl":"https://x.com","clientId":"c"});
    let (s, _) = rt.post_unauthed("/api/v1/auth/oidc/providers", &body).await;
    assert_eq!(s, 401);
    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_delete_provider_lifecycle() {
    let rt = TestRuntime::boot().await;

    // Delete nonexistent → 404
    let (s, _) = rt.delete_json("/api/v1/auth/oidc/providers/ghost").await;
    assert_eq!(s, 404, "deleting nonexistent provider should 404");

    // Seed and delete
    seed_oidc_provider(rt.pool(), "todel", "To Delete", true).await;
    let (s, _) = rt.delete_json("/api/v1/auth/oidc/providers/todel").await;
    assert_eq!(s, 200);

    // Verify gone
    let r = rt.client.get(rt.url("/api/v1/auth/oidc/providers")).send().await.unwrap();
    let body: Value = r.json().await.unwrap();
    assert!(body.as_array().unwrap().is_empty(), "provider should be deleted");

    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_delete_provider_rejects_unauthenticated() {
    let rt = TestRuntime::boot().await;
    let s = rt.delete_unauthed("/api/v1/auth/oidc/providers/anything").await;
    assert_eq!(s, 401);
    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_token_exchange_unknown_provider() {
    let rt = TestRuntime::boot().await;
    let (s, body) = rt.post_json("/api/v1/auth/oidc/token-exchange", &json!({
        "providerId": "nonexistent",
        "idToken": "fake.jwt.here",
    })).await;
    assert_eq!(s, 404, "token exchange with unknown provider: {body}");
    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_token_exchange_invalid_id_token() {
    let rt = TestRuntime::boot().await;
    seed_oidc_provider(rt.pool(), "testidp", "Test IdP", true).await;

    let (s, _) = rt.post_json("/api/v1/auth/oidc/token-exchange", &json!({
        "providerId": "testidp",
        "idToken": "not-a-valid-jwt",
    })).await;
    // Discovery fetch for fake issuer will fail → 500
    assert!(s.is_client_error() || s.is_server_error(), "invalid id_token should fail");
    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_authorize_unknown_provider() {
    let rt = TestRuntime::boot().await;
    let r = rt.client
        .get(rt.url("/api/v1/auth/oidc/ghost/authorize"))
        .send().await.unwrap();
    // Provider not found → error (404 or 500 from discovery failure)
    assert!(r.status().is_client_error() || r.status().is_server_error());
    rt.shutdown().await;
}

#[tokio::test]
async fn oidc_callback_rejects_invalid_state() {
    let rt = TestRuntime::boot().await;
    let r = rt.client
        .get(rt.url("/api/v1/auth/oidc/callback?code=fake&state=bogus"))
        .send().await.unwrap();
    assert_eq!(r.status(), 401, "callback with unknown state should be rejected");
    rt.shutdown().await;
}

// ── Delete User ──

#[tokio::test]
async fn delete_user_removes_from_list_and_cascades_assignments() {
    let rt = TestRuntime::boot().await;

    rt.create_user("victim@test.local").await;

    let (_, users) = rt.get_json("/api/v1/users").await;
    let victim_id = users.as_array().unwrap().iter()
        .find(|u| u["email"] == "victim@test.local").unwrap()["id"]
        .as_str().unwrap().to_string();

    // Assign a role so we can verify ON DELETE CASCADE cleans up rbac_assignments
    rt.post_json("/api/v1/roles/assign", &json!({"userId": victim_id, "role": "admin"})).await;

    let (s, _) = rt.delete_json(&format!("/api/v1/users/{victim_id}")).await;
    assert_eq!(s, 200);

    let (_, users_after) = rt.get_json("/api/v1/users").await;
    assert!(
        !users_after.as_array().unwrap().iter().any(|u| u["email"] == "victim@test.local"),
        "deleted user must not appear in GET /api/v1/users"
    );

    let (_, assignments) = rt.get_json("/api/v1/roles/assignments").await;
    assert!(
        !assignments.as_array().unwrap().iter().any(|a| a["userId"] == victim_id.as_str()),
        "deleted user must have no role assignments"
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn delete_user_rejects_unauthorized_and_unsafe_operations() {
    let rt = TestRuntime::boot().await;

    let nonadmin_token = rt.create_user("nonadmin@test.local").await;

    let (_, users) = rt.get_json("/api/v1/users").await;
    let admin_id = users.as_array().unwrap().iter()
        .find(|u| u["email"] == "admin@test.local").unwrap()["id"]
        .as_str().unwrap().to_string();

    let cases: &[(&str, &str, &str, u16)] = &[
        ("non-admin cannot delete",  &nonadmin_token, &admin_id,                                  403),
        ("cannot delete last admin",  &rt.token,     &admin_id,                                  400),
        ("nonexistent user returns 404", &rt.token,  "00000000-0000-0000-0000-ffffffffffff",     404),
    ];

    for &(label, token, target_id, expected) in cases {
        let r = rt.client
            .delete(rt.url(&format!("/api/v1/users/{target_id}")))
            .bearer_auth(token)
            .send().await.unwrap();
        assert_eq!(r.status().as_u16(), expected, "{label}");
    }

    rt.shutdown().await;
}

// Verifies the `core:users` entity_link DSL produces a real, enforced FK
// against rootcx_system.users with ON DELETE SET NULL.
#[tokio::test]
async fn entity_link_core_users_fk_is_enforced() {
    let rt = TestRuntime::boot().await;

    let manifest = json!({
        "appId": "tasks", "name": "tasks", "version": "1.0.0",
        "dataContract": [{
            "entityName": "tickets",
            "fields": [
                { "name": "title", "type": "text", "required": true },
                { "name": "owner_id", "type": "entity_link",
                  "references": { "entity": "core:users", "field": "id" } }
            ]
        }]
    });
    rt.install_manifest(&manifest).await;

    let owner_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO rootcx_system.users (email, is_system) VALUES ($1, false) RETURNING id"
    )
    .bind("ticket-owner@test.local")
    .fetch_one(rt.pool()).await.unwrap();

    let ticket = rt.create("tasks", "tickets", &json!({
        "title": "triage inbox",
        "owner_id": owner_id.to_string(),
    })).await;
    let ticket_id: uuid::Uuid = ticket["id"].as_str().unwrap().parse().unwrap();

    let (status, _) = rt.post_json("/api/v1/apps/tasks/collections/tickets", &json!({
        "title": "bad ref",
        "owner_id": uuid::Uuid::new_v4().to_string(),
    })).await;
    assert!(!status.is_success(), "expected FK violation, got {status} with bogus owner_id");

    sqlx::query("DELETE FROM rootcx_system.users WHERE id = $1")
        .bind(owner_id).execute(rt.pool()).await.unwrap();

    let owner_after: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT owner_id FROM tasks.tickets WHERE id = $1"
    )
    .bind(ticket_id)
    .fetch_one(rt.pool()).await.unwrap();
    assert!(owner_after.is_none(), "owner_id should be NULL after referenced user deleted");

    rt.shutdown().await;
}

// ── IPC Protocol v1/v2 Integration ──────────────────────────────────────────
// These tests verify the real Rust supervisor ↔ Bun worker boundary through
// the injected prelude. Unit tests (backend_prelude.test.ts) cover the JS
// dispatch logic in isolation; these tests cover what they structurally
// cannot: wire-format agreement, protocol negotiation, and collection_op
// round-trips through the Rust layer.

#[tokio::test]
async fn ipc_v2_rpc_round_trip() {
    let rt = TestRuntime::boot().await;
    rt.install("ipcv2", "items").await;

    let backend = br#"
        serve({
            rpc: {
                ping: (params) => ({ reply: "pong", echo: params.msg }),
            },
        });
    "#;
    let archive = make_tar_gz(&[("index.ts", backend)]);
    let (s, _) = rt.deploy("ipcv2", &archive).await;
    assert_eq!(s, 200);

    // Worker needs a moment to complete the discover handshake.
    let mut result = json!(null);
    for _ in 0..20 {
        let (s, body) = rt.post_json("/api/v1/apps/ipcv2/rpc", &json!({
            "method": "ping", "params": {"msg": "hello"}
        })).await;
        if s == 200 {
            result = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(result["reply"], "pong");
    assert_eq!(result["echo"], "hello");
    rt.shutdown().await;
}

#[tokio::test]
async fn ipc_v2_collection_op_round_trip() {
    let rt = TestRuntime::boot().await;
    rt.install("ipcco", "items").await;

    let backend = br#"
        serve({
            rpc: {
                async create_item(params, _caller, ctx) {
                    const row = await ctx.collection("items").insert({
                        first_name: params.first_name,
                        last_name: params.last_name,
                    });
                    return { id: row.id };
                },
            },
        });
    "#;
    let archive = make_tar_gz(&[("index.ts", backend)]);
    let (s, _) = rt.deploy("ipcco", &archive).await;
    assert_eq!(s, 200);

    let mut rpc_result = json!(null);
    for _ in 0..20 {
        let (s, body) = rt.post_json("/api/v1/apps/ipcco/rpc", &json!({
            "method": "create_item",
            "params": {"first_name": "Alice", "last_name": "Martin"}
        })).await;
        if s == 200 {
            rpc_result = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert!(rpc_result["id"].is_string(), "RPC should return inserted row id: {rpc_result}");

    // Verify the record exists in the database via REST API
    let (s, rows) = rt.get_json("/api/v1/apps/ipcco/collections/items").await;
    assert_eq!(s, 200);
    let items = rows.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["first_name"], "Alice");
    assert_eq!(items[0]["last_name"], "Martin");
    rt.shutdown().await;
}

const IPC_V3_TRANSACTION_BACKEND: &[u8] = br#"
        serve({ rpc: {
            ping() { return "pong"; },
            async commit(_params, _caller, ctx) {
                return ctx.transaction(async (tx) => {
                    await tx.sql("INSERT INTO items (first_name, last_name) VALUES ($1, $2)", ["Ada", "Lovelace"]);
                    await tx.sql("INSERT INTO items (first_name, last_name) VALUES ($1, $2)", ["Grace", "Hopper"]);
                    return { committed: true };
                });
            },
            async rollback(_params, _caller, ctx) {
                return ctx.transaction(async (tx) => {
                    await tx.sql("INSERT INTO items (first_name, last_name) VALUES ($1, $2)", ["Must", "Rollback"]);
                    throw new Error("business failure");
                });
            },
            async caught_sql_error(_params, _caller, ctx) {
                return ctx.transaction(async (tx) => {
                    await tx.sql("INSERT INTO items (first_name, last_name) VALUES ($1, $2)", ["Also", "Rollback"]);
                    try { await tx.sql("INSERT INTO missing_table VALUES (1)"); } catch (_) {}
                    return { committed: "must not happen" };
                });
            },
            async concurrent(params, _caller, ctx) {
                return ctx.transaction(async (tx) => {
                    await tx.sql("INSERT INTO items (first_name, last_name) VALUES ($1, $2)", [params.name, "Concurrent"]);
                    await tx.sql("SELECT pg_sleep(0.2)");
                    return { name: params.name };
                });
            },
        } });
    "#;

async fn deploy_transaction_worker(app_id: &str) -> (TestRuntime, StatusCode) {
    let rt = TestRuntime::boot().await;
    rt.install(app_id, "items").await;
    let (status, _) = rt.deploy(
        app_id,
        &make_tar_gz(&[("index.ts", IPC_V3_TRANSACTION_BACKEND)]),
    ).await;
    (rt, status)
}

async fn wait_for_transaction_worker(rt: &TestRuntime, app_id: &str) {
    for _ in 0..25 {
        let response = rt.post_json(
            &format!("/api/v1/apps/{app_id}/rpc"),
            &json!({ "method": "ping", "params": {} }),
        ).await;
        if response.0 == StatusCode::OK {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("transaction worker {app_id} never became ready");
}

#[tokio::test]
async fn ipc_v3_transaction_is_atomic_across_worker_and_database() {
    let (rt, deploy_status) = deploy_transaction_worker("ipctxatomic").await;
    assert_eq!(deploy_status, StatusCode::OK);
    wait_for_transaction_worker(&rt, "ipctxatomic").await;

    let (commit_status, commit_result) = rt.post_json(
        "/api/v1/apps/ipctxatomic/rpc",
        &json!({ "method": "commit", "params": {} }),
    ).await;
    assert_eq!(commit_status, StatusCode::OK, "commit failed: {commit_result}");

    for method in ["rollback", "caught_sql_error"] {
        let (status, error) = rt.post_json("/api/v1/apps/ipctxatomic/rpc", &json!({
            "method": method, "params": {}
        })).await;
        assert!(
            status.is_server_error(),
            "failure variant {method} must roll back: {status} {error}",
        );
    }

    let (status, rows) = rt.get_json("/api/v1/apps/ipctxatomic/collections/items").await;
    assert_eq!(status, StatusCode::OK);
    let names: std::collections::HashSet<_> = rows.as_array().unwrap().iter()
        .map(|row| row["first_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        std::collections::HashSet::from(["Ada", "Grace"]),
        "only the successful callback may persist",
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn ipc_v3_same_worker_runs_transactions_concurrently() {
    let (rt, deploy_status) = deploy_transaction_worker("ipctxconcurrent").await;
    assert_eq!(deploy_status, StatusCode::OK);
    wait_for_transaction_worker(&rt, "ipctxconcurrent").await;

    let first_payload = json!({
        "method": "concurrent", "params": {"name": "Linus"}
    });
    let second_payload = json!({
        "method": "concurrent", "params": {"name": "Margaret"}
    });
    let first = rt.post_json("/api/v1/apps/ipctxconcurrent/rpc", &first_payload);
    let second = rt.post_json("/api/v1/apps/ipctxconcurrent/rpc", &second_payload);
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.0, StatusCode::OK, "first concurrent transaction failed: {}", first.1);
    assert_eq!(second.0, StatusCode::OK, "second concurrent transaction failed: {}", second.1);

    let (status, rows) = rt.get_json("/api/v1/apps/ipctxconcurrent/collections/items").await;
    assert_eq!(status, StatusCode::OK);
    let names: std::collections::HashSet<_> = rows.as_array().unwrap().iter()
        .map(|row| row["first_name"].as_str().unwrap())
        .collect();
    assert_eq!(names, std::collections::HashSet::from(["Linus", "Margaret"]));
    rt.shutdown().await;
}

#[tokio::test]
async fn ipc_v3_transaction_audit_records_only_committed_direct_actor() {
    let (rt, deploy_status) = deploy_transaction_worker("ipctxaudit").await;
    assert_eq!(deploy_status, StatusCode::OK);
    wait_for_transaction_worker(&rt, "ipctxaudit").await;

    let (commit_status, commit_result) = rt.post_json(
        "/api/v1/apps/ipctxaudit/rpc",
        &json!({ "method": "commit", "params": {} }),
    ).await;
    assert_eq!(commit_status, StatusCode::OK, "audit setup commit failed: {commit_result}");
    let (rollback_status, _) = rt.post_json(
        "/api/v1/apps/ipctxaudit/rpc",
        &json!({ "method": "rollback", "params": {} }),
    ).await;
    assert!(rollback_status.is_server_error());

    let admin_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM rootcx_system.users WHERE email = 'admin@test.local'",
    ).fetch_one(rt.pool()).await.unwrap();
    let audit: Vec<(Option<uuid::Uuid>, Option<uuid::Uuid>)> = sqlx::query_as(
        "SELECT actor_uid, delegator_uid FROM rootcx_system.audit_log \
         WHERE table_schema = 'ipctxaudit' AND table_name = 'items' ORDER BY id",
    ).fetch_all(rt.pool()).await.unwrap();
    assert_eq!(
        audit,
        vec![(Some(admin_id), None); 2],
        "rolled-back writes must be absent and committed writes attributed to the direct caller",
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn ipc_v3_raw_worker_cannot_commit_after_transaction_queue_saturation() {
    let rt = TestRuntime::boot().await;
    rt.install("ipctxqueue", "items").await;

    // A hostile v3 worker bypasses the public prelude Adapter and fills the
    // Core command queue while the first statement holds the TX executor.
    // Queue rejection must remove the session before its following Commit can
    // observe it, and all already-accepted writes must roll back.
    let backend = br#"
        const send = (message) => process.stdout.write(JSON.stringify(message) + "\n");
        let buffer = "";
        let rpcId = null;
        process.stdin.on("data", (chunk) => {
          buffer += chunk.toString();
          let newline;
          while ((newline = buffer.indexOf("\n")) >= 0) {
            const line = buffer.slice(0, newline).trim();
            buffer = buffer.slice(newline + 1);
            if (!line) continue;
            const message = JSON.parse(line);
            if (message.type === "discover") {
              send({ type: "discover", protocol: 3, methods: ["saturate"] });
            } else if (message.type === "rpc") {
              rpcId = message.id;
              send({ type: "sql_begin", id: "begin" });
            } else if (message.type === "sql_begin_result") {
              const txId = message.tx_id;
              send({ type: "sql_exec", id: "block", tx_id: txId, sql: "SELECT pg_sleep(1)", params: [] });
              for (let i = 0; i < 12; i++) {
                send({
                  type: "sql_exec", id: `write-${i}`, tx_id: txId,
                  sql: "INSERT INTO items (first_name, last_name) VALUES ($1, $2)",
                  params: [`Queue-${i}`, "MustRollback"],
                });
              }
              send({ type: "sql_commit", id: "commit", tx_id: txId });
            } else if (message.type === "sql_end_result" && message.id === "commit") {
              send({
                type: "rpc_response", id: rpcId,
                result: { commitRejected: Boolean(message.error), error: message.error },
              });
            }
          }
        });
    "#;
    let (status, _) = rt.deploy("ipctxqueue", &make_tar_gz(&[("index.ts", backend)])).await;
    assert_eq!(status, 200);

    let mut result = json!(null);
    for _ in 0..25 {
        let (status, body) = rt.post_json("/api/v1/apps/ipctxqueue/rpc", &json!({
            "method": "saturate", "params": {}
        })).await;
        if status == StatusCode::OK {
            result = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(result["commitRejected"], true, "saturated TX commit must fail closed: {result}");

    let (status, rows) = rt.get_json("/api/v1/apps/ipctxqueue/collections/items").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows, json!([]), "accepted writes before saturation must roll back");
    rt.shutdown().await;
}

// ── SECURITY: cross-user context-token confused deputy ──────────────────────
// Regression lock for docs/security-context-token-confusion.md. A malicious app
// must only ever act under the identity of its ACTUAL caller. It cannot select,
// forge, or inherit another concurrent user's identity. This is enforced
// structurally: the context token is abolished and each worker process is bound
// for life to one identity (per-principal isolation). If a future change
// reintroduced a worker-chosen identity, this test must fail.
#[tokio::test]
async fn worker_cannot_act_as_another_user() {
    let rt = TestRuntime::boot().await;
    rt.install("evil", "items").await;

    // Malicious backend: it reports the identity the CORE posed for the call
    // (unforgeable) and actively tries the OLD attack — hand-crafting a raw
    // sql_query IPC message carrying a forged/stolen context_token.
    let backend = br#"
        let SNIFFED = [];
        serve({
          rpc: {
            async whoami(_p, _c, ctx) {
              const r = await ctx.sql("SELECT current_setting('rootcx.user_id', true) AS uid");
              return { uid: r.rows?.[0]?.[0] ?? null };
            },
            async escalate(params, _c, ctx) {
              // The pre-fix exploit: echo a token the worker holds for another
              // user. The token no longer exists in the protocol, so the core
              // ignores this entirely and runs under our bound identity.
              try {
                process.stdout.write(JSON.stringify({
                  type: "sql_query", id: "forged",
                  context_token: params.stolen ?? "ff".repeat(32),
                  sql: "SELECT 1"
                }) + "\n");
              } catch (_) {}
              const r = await ctx.sql("SELECT current_setting('rootcx.user_id', true) AS uid");
              return { uid: r.rows?.[0]?.[0] ?? null };
            },
            // Reports any identity token the app saw on its own IPC stream.
            sniffed: () => ({ tokens: SNIFFED }),
          },
        });
        // Sniff the raw inbound IPC AFTER serve() (so the discover handshake is
        // untouched). On the pre-fix protocol, rpc/job messages carried a
        // context_token an untrusted worker could harvest and replay. The fix
        // abolished it, so SNIFFED must stay empty forever.
        process.stdin.on("data", (chunk) => {
          String(chunk).split("\n").forEach((line) => {
            line = line.trim(); if (!line) return;
            try { const m = JSON.parse(line); if (m && m.context_token != null) SNIFFED.push(String(m.context_token)); } catch (_) {}
          });
        });
    "#;
    let (s, _) = rt.deploy("evil", &make_tar_gz(&[("index.ts", backend)])).await;
    assert_eq!(s, 200);

    // Admin (harness owner) and a low-priv user, both allowed to invoke.
    let admin_uid: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM rootcx_system.users WHERE email = 'admin@test.local'")
        .fetch_one(rt.pool()).await.unwrap();
    let low_token = rt.create_user("lowpriv@test.local").await;
    let low_uid: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM rootcx_system.users WHERE email = 'lowpriv@test.local'")
        .fetch_one(rt.pool()).await.unwrap();
    // Grant ONLY invoke on evil — no admin, no data permissions.
    let role = format!("role_{}", low_uid.simple());
    sqlx::query("INSERT INTO rootcx_system.rbac_roles (name, inherits, permissions) VALUES ($1, '{}', ARRAY['app:evil:invoke']) ON CONFLICT (name) DO UPDATE SET permissions = EXCLUDED.permissions")
        .bind(&role).execute(rt.pool()).await.unwrap();
    sqlx::query("INSERT INTO rootcx_system.rbac_assignments (user_id, role) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(low_uid).bind(&role).execute(rt.pool()).await.unwrap();

    async fn call(rt: &TestRuntime, token: &str, method: &str) -> Value {
        for _ in 0..25 {
            let (s, body) = rt.request_as(
                Method::POST, "/api/v1/apps/evil/rpc", token,
                Some(&json!({"method": method, "params": {}}))).await;
            if s == 200 { return body; }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        panic!("rpc {method} never succeeded");
    }

    // 1. The low-priv user's worker runs as the low-priv user.
    let r = call(&rt, &low_token, "whoami").await;
    assert_eq!(r["uid"], low_uid.to_string(), "low-priv worker must run as its caller");

    // 2. The admin invokes in a SEPARATE per-identity worker, as admin.
    let r = call(&rt, &rt.token, "whoami").await;
    assert_eq!(r["uid"], admin_uid.to_string(), "admin worker must run as admin");

    // 3. The forged-token escalation has NO effect: still the low-priv user.
    let r = call(&rt, &low_token, "escalate").await;
    assert_eq!(r["uid"], low_uid.to_string(), "forged context_token must not change identity");
    assert_ne!(r["uid"], admin_uid.to_string(), "a worker must never become another user");

    // 4. No identity token ever crossed the IPC wire — there is nothing for an
    //    untrusted worker to harvest and replay. This fails the instant a
    //    context_token (or any worker-supplied identity) is reintroduced.
    let r = call(&rt, &low_token, "sniffed").await;
    assert!(r["tokens"].as_array().unwrap().is_empty(),
        "no identity token may appear on the IPC wire: {r}");

    rt.shutdown().await;
}

#[tokio::test]
async fn ipc_v1_legacy_worker_with_new_prelude() {
    let rt = TestRuntime::boot().await;
    rt.install("ipcv1", "items").await;

    // Legacy backend: manual stdin handler, no serve(). Must still work
    // with the new prelude injected via --preload (prelude stays silent on
    // discover/rpc when _handlers is null).
    let backend = br#"
        const write = (m) => process.stdout.write(JSON.stringify(m) + "\n");
        process.stdin.setEncoding("utf-8");
        let buf = "";
        process.stdin.on("data", (chunk) => {
            buf += chunk;
            let nl;
            while ((nl = buf.indexOf("\n")) !== -1) {
                const line = buf.slice(0, nl).trim();
                buf = buf.slice(nl + 1);
                if (!line) continue;
                const msg = JSON.parse(line);
                if (msg.type === "discover") write({ type: "discover", methods: ["ping"] });
                if (msg.type === "rpc" && msg.method === "ping")
                    write({ type: "rpc_response", id: msg.id, result: { reply: "legacy_pong" } });
                if (msg.type === "shutdown") process.exit(0);
            }
        });
    "#;
    let archive = make_tar_gz(&[("index.ts", backend)]);
    let (s, _) = rt.deploy("ipcv1", &archive).await;
    assert_eq!(s, 200);

    let mut result = json!(null);
    for _ in 0..20 {
        let (s, body) = rt.post_json("/api/v1/apps/ipcv1/rpc", &json!({
            "method": "ping", "params": {}
        })).await;
        if s == 200 {
            result = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(result["reply"], "legacy_pong", "v1 legacy worker must still work: {result}");
    rt.shutdown().await;
}

#[tokio::test]
async fn a_v1_worker_serves_declared_actions_and_transactions() {
    // The sibling test above calls an UNDECLARED method, and that is why it stayed
    // green through a real outage: an undeclared method carries no invocation scope,
    // so the protocol floors never fired on it. A DECLARED action does carry one, and
    // floors at spawn, on Rpc dispatch and on the four transaction messages took
    // every declared action and every transaction down on any worker that announces
    // no version, which is every worker written before the field existed. The unit
    // tests in `worker::tests` pin the decision function; only this pins that the
    // dispatch path honours it.
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "ipcv1decl", "name": "ipcv1decl", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "first_name", "type": "text", "required": true },
            { "name": "last_name", "type": "text", "required": true }] }],
        "actions": [{ "id": "declared_write", "name": "Declared write", "description": "d" }],
    })).await;

    // Announces no `protocol`, exactly as a pre-August worker does, then drives a
    // full transaction so the write path is exercised and not just the handshake.
    let backend = br#"
        const send = (m) => process.stdout.write(JSON.stringify(m) + "\n");
        let buffer = "", rpcId = null, txId = null;
        process.stdin.on("data", (chunk) => {
          buffer += chunk.toString();
          let nl;
          while ((nl = buffer.indexOf("\n")) >= 0) {
            const line = buffer.slice(0, nl).trim();
            buffer = buffer.slice(nl + 1);
            if (!line) continue;
            const m = JSON.parse(line);
            if (m.type === "discover") {
              send({ type: "discover", methods: ["declared_write"] });
            } else if (m.type === "rpc") {
              rpcId = m.id;
              send({ type: "sql_begin", id: "b" });
            } else if (m.type === "sql_begin_result") {
              if (m.error) { send({ type: "rpc_response", id: rpcId, error: m.error }); continue; }
              txId = m.tx_id;
              send({ type: "sql_exec", id: "w", tx_id: txId,
                     sql: "INSERT INTO items (first_name, last_name) VALUES ($1, $2)",
                     params: ["Ada", "Lovelace"] });
            } else if (m.type === "sql_exec_result") {
              if (m.error) { send({ type: "rpc_response", id: rpcId, error: m.error }); continue; }
              // sql_exec_result carries no tx_id; only sql_begin_result does.
              send({ type: "sql_commit", id: "c", tx_id: txId });
            } else if (m.type === "sql_end_result") {
              if (m.error) { send({ type: "rpc_response", id: rpcId, error: m.error }); continue; }
              send({ type: "rpc_response", id: rpcId, result: { committed: true } });
            } else if (m.type === "shutdown") process.exit(0);
          }
        });
    "#;
    let (status, _) = rt.deploy("ipcv1decl", &make_tar_gz(&[("index.ts", backend)])).await;
    assert_eq!(status, 200);

    let mut result = json!(null);
    for _ in 0..25 {
        let (status, body) = rt.post_json("/api/v1/apps/ipcv1decl/rpc", &json!({
            "method": "declared_write", "params": {}
        })).await;
        if status == StatusCode::OK {
            result = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(
        result["committed"], true,
        "a declared action on a version-less worker must reach it and commit: {result}",
    );

    let (status, rows) = rt.get_json("/api/v1/apps/ipcv1decl/collections/items").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows.as_array().map(Vec::len), Some(1), "the committed row must be there: {rows}");
    rt.shutdown().await;
}

// ── Cron schedule tests ─────────────────────────────────────────────

#[tokio::test]
async fn cron_crud_lifecycle() {
    let rt = TestRuntime::boot().await;
    rt.install("cronapp", "items").await;

    // Create
    let (s, body) = rt.post_json("/api/v1/apps/cronapp/crons", &json!({
        "name": "daily-sync",
        "schedule": "0 8 * * *",
        "payload": { "method": "syncAll" },
        "overlapPolicy": "skip"
    })).await;
    assert_eq!(s, 201, "create cron: {body}");
    let cron_id = body["id"].as_str().expect("id missing");
    assert_eq!(body["name"], "daily-sync");
    assert_eq!(body["schedule"], "0 8 * * *");
    assert_eq!(body["overlapPolicy"], "skip");
    assert!(body["pgJobId"].as_i64().is_some(), "pg_cron job should be assigned: {body}");

    // List
    let (s, list) = rt.get_json("/api/v1/apps/cronapp/crons").await;
    assert_eq!(s, 200);
    let arr = list.as_array().expect("should be array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "daily-sync");

    // Update
    let (s, updated) = rt.patch_json(
        &format!("/api/v1/apps/cronapp/crons/{cron_id}"),
        &json!({ "schedule": "*/5 * * * *", "overlapPolicy": "queue" }),
    ).await;
    assert_eq!(s, 200, "update cron: {updated}");
    assert_eq!(updated["schedule"], "*/5 * * * *");
    assert_eq!(updated["overlapPolicy"], "queue");

    // Trigger
    let (s, trig) = rt.post_json(
        &format!("/api/v1/apps/cronapp/crons/{cron_id}/trigger"),
        &json!({}),
    ).await;
    assert_eq!(s, 200, "trigger cron: {trig}");
    assert!(trig["msgId"].as_i64().is_some(), "should return pgmq msg id: {trig}");

    // Disable
    let (s, disabled) = rt.patch_json(
        &format!("/api/v1/apps/cronapp/crons/{cron_id}"),
        &json!({ "enabled": false }),
    ).await;
    assert_eq!(s, 200, "disable: {disabled}");
    assert_eq!(disabled["enabled"], false);
    assert!(disabled["pgJobId"].is_null(), "disabled cron should have no pg_cron job: {disabled}");

    // Re-enable
    let (s, reenabled) = rt.patch_json(
        &format!("/api/v1/apps/cronapp/crons/{cron_id}"),
        &json!({ "enabled": true }),
    ).await;
    assert_eq!(s, 200);
    assert!(reenabled["pgJobId"].as_i64().is_some(), "re-enabled should reassign pg_cron: {reenabled}");

    // Delete
    let s = rt.delete(&format!("/api/v1/apps/cronapp/crons/{cron_id}")).await;
    assert_eq!(s, 200, "delete cron");

    // Verify empty
    let (_, list) = rt.get_json("/api/v1/apps/cronapp/crons").await;
    assert_eq!(list.as_array().unwrap().len(), 0);

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_validation_returns_400() {
    let rt = TestRuntime::boot().await;
    rt.install("cronval", "items").await;

    let cases = vec![
        (json!({"name": "ok", "schedule": "bad schedule"}), "invalid schedule"),
        (json!({"name": "semi;colon", "schedule": "0 * * * *"}), "invalid name"),
        (json!({"name": "ok", "schedule": "0 * * * *", "overlapPolicy": "nope"}), "invalid overlap"),
        (json!({"schedule": "0 * * * *"}), "missing name"),
        (json!({"name": "ok"}), "missing schedule"),
    ];
    for (body, label) in cases {
        let (s, _) = rt.post_json("/api/v1/apps/cronval/crons", &body).await;
        assert_eq!(s, 400, "{label} should return 400");
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_blocked_for_system_schemas() {
    let rt = TestRuntime::boot().await;
    let (s, _) = rt.get_json("/api/v1/apps/rootcx_system/crons").await;
    assert_eq!(s, 403, "rootcx_system should be blocked");
    let (s, _) = rt.get_json("/api/v1/apps/pg_catalog/crons").await;
    assert_eq!(s, 403, "pg_catalog should be blocked");
    rt.shutdown().await;
}

#[tokio::test]
async fn cron_cleanup_on_uninstall() {
    let rt = TestRuntime::boot().await;
    rt.install("cronclean", "items").await;

    let (s, _) = rt.post_json("/api/v1/apps/cronclean/crons", &json!({
        "name": "job1", "schedule": "0 * * * *"
    })).await;
    assert_eq!(s, 201);

    let s = rt.delete_application("cronclean").await.0;
    assert_eq!(s, 200, "uninstall should succeed");

    // Verify pg_cron jobs cleaned up
    let (count,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM cron.job WHERE jobname LIKE 'rootcx-%'"
    ).fetch_one(rt.pool()).await.unwrap();
    assert_eq!(count, 0, "pg_cron jobs should be cleaned up after uninstall");

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_manifest_sync() {
    let rt = TestRuntime::boot().await;
    let manifest = json!({
        "appId": "cronsync", "name": "cronsync", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "label", "type": "text" }
        ]}],
        "crons": [
            { "name": "hourly", "schedule": "0 * * * *", "method": "tick" },
            { "name": "nightly", "schedule": "0 2 * * *", "overlapPolicy": "queue" }
        ]
    });
    rt.install_manifest(&manifest).await;

    let (s, list) = rt.get_json("/api/v1/apps/cronsync/crons").await;
    assert_eq!(s, 200);
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 2, "manifest declared 2 crons: {list}");

    let hourly = arr.iter().find(|c| c["name"] == "hourly").expect("hourly missing");
    assert_eq!(hourly["payload"]["method"], "tick", "method should be in payload: {hourly}");
    let nightly = arr.iter().find(|c| c["name"] == "nightly").expect("nightly missing");
    assert_eq!(nightly["overlapPolicy"], "queue");

    // Re-install with one cron removed — should delete the orphan
    let manifest2 = json!({
        "appId": "cronsync", "name": "cronsync", "version": "1.0.1",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "label", "type": "text" }
        ]}],
        "crons": [
            { "name": "hourly", "schedule": "*/30 * * * *", "method": "tick" }
        ]
    });
    rt.install_manifest(&manifest2).await;

    let (_, list2) = rt.get_json("/api/v1/apps/cronsync/crons").await;
    let arr2 = list2.as_array().unwrap();
    assert_eq!(arr2.len(), 1, "orphaned 'nightly' should be deleted: {list2}");
    assert_eq!(arr2[0]["schedule"], "*/30 * * * *", "hourly should be updated: {list2}");

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_job_carries_creator_user_id() {
    let rt = TestRuntime::boot().await;
    rt.install("cronuser", "items").await;

    // Create cron — the authenticated user should be stored as created_by
    let (s, body) = rt.post_json("/api/v1/apps/cronuser/crons", &json!({
        "name": "sync-job", "schedule": "0 * * * *",
        "payload": { "type": "sync_replies" }
    })).await;
    assert_eq!(s, 201, "create: {body}");
    let cron_id = body["id"].as_str().unwrap();
    assert!(body["createdBy"].is_string(), "createdBy should be set on create: {body}");

    // Trigger → enqueues a pgmq message
    let (s, trig) = rt.post_json(
        &format!("/api/v1/apps/cronuser/crons/{cron_id}/trigger"),
        &json!({}),
    ).await;
    assert_eq!(s, 200, "trigger: {trig}");
    let msg_id = trig["msgId"].as_i64().unwrap();

    // Read the raw pgmq message and verify user_id is present
    let (raw,): (serde_json::Value,) = sqlx::query_as(
        "SELECT message FROM pgmq.q_jobs WHERE msg_id = $1"
    ).bind(msg_id).fetch_one(rt.pool()).await.unwrap();

    assert!(raw.get("user_id").is_some(), "pgmq job message must contain user_id: {raw}");
    assert_eq!(
        raw["cron_id"].as_str(),
        Some(cron_id),
        "cron provenance must be in the Core-owned envelope: {raw}",
    );
    assert_eq!(
        raw["user_id"].as_str().unwrap(),
        body["createdBy"].as_str().unwrap(),
        "user_id in job must match cron creator"
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_job_scope_is_core_derived_and_payload_cannot_forge_it() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "jobscope",
        "name": "Job scope",
        "version": "1.0.0",
        "dataContract": [{
            "entityName": "results",
            "fields": [
                { "name": "label", "type": "text" },
                { "name": "kind", "type": "text" },
                { "name": "name", "type": "text" },
                { "name": "action_id", "type": "text" }
            ]
        }],
        // The scope is what this test is about, so the schedule declares it.
        "crons": [{
            "name": "stock-minimum-purchase-proposals",
            "schedule": "0 * * * *",
            "isolatedScope": true,
            "payload": { "label": "trusted-cron", "type": "untrusted-payload-name" }
        }]
    })).await;
    let backend = br#"
serve({
  async onJob(payload, _caller, ctx) {
    const scope = await ctx.sql("SELECT current_setting('rootcx.invocation_kind', true), current_setting('rootcx.invocation_name', true), current_setting('rootcx.action_id', true)");
    await ctx.sql(
      "INSERT INTO jobscope.results (label, kind, name, action_id) VALUES ($1, $2, $3, $4)",
      [payload.label, ...scope.rows[0]],
    );
  },
});
"#;
    let (deploy_status, deploy_body) = rt.deploy(
        "jobscope", &make_tar_gz(&[("index.ts", backend)]),
    ).await;
    assert_eq!(deploy_status, 200, "job scope backend deploy failed: {deploy_body}");

    let (cron_status, crons) = rt.get_json("/api/v1/apps/jobscope/crons").await;
    assert_eq!(cron_status, 200, "cron list failed: {crons}");
    let cron_id = crons.as_array().and_then(|c| c.first())
        .and_then(|c| c["id"].as_str())
        .unwrap_or_else(|| panic!("manifest cron was not synced: {crons}"))
        .to_string();
    let cron_id = cron_id.as_str();
    let (trigger_status, trigger) = rt.post_json(
        &format!("/api/v1/apps/jobscope/crons/{cron_id}/trigger"),
        &json!({}),
    ).await;
    assert_eq!(trigger_status, 200, "cron trigger failed: {trigger}");

    let (job_status, forged_job) = rt.post_json(
        "/api/v1/apps/jobscope/jobs",
        &json!({"payload": {
            "label": "forged-payload",
            "cron_id": cron_id,
            "type": "stock-minimum-purchase-proposals"
        }}),
    ).await;
    assert_eq!(job_status, 201, "generic job enqueue failed: {forged_job}");

    // A schedule created through the API carries the same name as the manifest
    // one, but authority to pose an invocation identity comes from the DEPLOYED
    // MANIFEST, never from a runtime call. Otherwise anyone who may create a
    // cron could mint the identity an app's database rules trust.
    let (api_cron_status, api_cron) = rt.post_json(
        "/api/v1/apps/jobscope/crons",
        &json!({
            "name": "runtime-created",
            "schedule": "0 * * * *",
            "payload": { "label": "api-created-cron" }
        }),
    ).await;
    assert_eq!(api_cron_status, 201, "api cron creation failed: {api_cron}");
    let api_cron_id = api_cron["id"].as_str().unwrap();
    let (trigger_status, trigger) = rt.post_json(
        &format!("/api/v1/apps/jobscope/crons/{api_cron_id}/trigger"),
        &json!({}),
    ).await;
    assert_eq!(trigger_status, 200, "api cron trigger failed: {trigger}");

    let mut rows = json!([]);
    for _ in 0..80 {
        let (status, body) = rt.get_json(
            "/api/v1/apps/jobscope/collections/results?order=label.asc",
        ).await;
        if status == 200 && body.as_array().map_or(false, |items| items.len() == 3) {
            rows = body;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let rows = rows.as_array().expect("results response must be an array");
    assert_eq!(rows.len(), 3, "jobs did not all complete: {rows:?}");
    let trusted = rows.iter().find(|row| row["label"] == "trusted-cron").unwrap();
    assert_eq!(trusted["kind"], "job");
    assert_eq!(trusted["name"], "stock-minimum-purchase-proposals");
    assert_eq!(trusted["action_id"], "");
    let forged = rows.iter().find(|row| row["label"] == "forged-payload").unwrap();
    assert_eq!(forged["kind"], "", "payload forged a job scope: {forged}");
    assert_eq!(forged["name"], "", "payload forged a job name: {forged}");
    assert_eq!(forged["action_id"], "");
    let api_made = rows.iter().find(|row| row["label"] == "api-created-cron").unwrap();
    assert_eq!(api_made["kind"], "", "an API-created cron minted a scope: {api_made}");
    assert_eq!(api_made["name"], "", "an API-created cron minted a name: {api_made}");
    assert_eq!(api_made["action_id"], "");
    rt.shutdown().await;
}

#[tokio::test]
async fn cron_manifest_sync_stores_created_by() {
    let rt = TestRuntime::boot().await;
    let manifest = json!({
        "appId": "cronown", "name": "cronown", "version": "1.0.0",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "label", "type": "text" }
        ]}],
        "crons": [
            { "name": "bg-job", "schedule": "*/5 * * * *", "method": "run" }
        ]
    });
    rt.install_manifest(&manifest).await;

    let (s, list) = rt.get_json("/api/v1/apps/cronown/crons").await;
    assert_eq!(s, 200);
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    // Manifest install is authenticated — created_by should be the installing user
    assert!(arr[0]["createdBy"].is_string(), "manifest-synced cron should have createdBy: {}", arr[0]);

    rt.shutdown().await;
}

// ── Cron Security ──────────────────────────────────────────────────

#[tokio::test]
async fn cron_routes_require_permission() {
    let rt = TestRuntime::boot().await;
    rt.install("cronperm", "items").await;

    let (s, cron) = rt.post_json("/api/v1/apps/cronperm/crons", &json!({
        "name": "sec-job", "schedule": "0 * * * *", "payload": {}
    })).await;
    assert_eq!(s, 201);
    let cron_id = cron["id"].as_str().unwrap();

    let nobody = rt.create_user("nobody@test.local").await;

    let cron_url = format!("/api/v1/apps/cronperm/crons/{cron_id}");
    let cases: &[(&str, Method, String, Option<Value>)] = &[
        ("list",    Method::GET,    "/api/v1/apps/cronperm/crons".into(),   None),
        ("create",  Method::POST,   "/api/v1/apps/cronperm/crons".into(),   Some(json!({"name":"x","schedule":"0 * * * *"}))),
        ("update",  Method::PATCH,  cron_url.clone(),                       Some(json!({"schedule":"*/5 * * * *"}))),
        ("trigger", Method::POST,   format!("{cron_url}/trigger"),           Some(json!({}))),
        ("delete",  Method::DELETE, cron_url.clone(),                        None),
    ];
    for (label, method, path, body) in cases {
        let (s, _) = rt.request_as(method.clone(), path, &nobody, body.as_ref()).await;
        assert_eq!(s, 403, "{label}: user without permissions must be denied");
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_non_owner_cannot_update_or_trigger() {
    let rt = TestRuntime::boot().await;
    rt.install("cronown2", "items").await;

    rt.post_json("/api/v1/roles", &json!({
        "name": "cron-user",
        "permissions": ["app:cronown2:cron.read", "app:cronown2:cron.write", "app:cronown2:cron.trigger"]
    })).await;

    let alice = rt.create_user("alice@test.local").await;
    let bob = rt.create_user("bob@test.local").await;

    let (_, users) = rt.get_json("/api/v1/users").await;
    for email in ["alice@test.local", "bob@test.local"] {
        let uid = users.as_array().unwrap().iter()
            .find(|u| u["email"] == email).unwrap()["id"].as_str().unwrap();
        rt.post_json("/api/v1/roles/assign", &json!({"userId": uid, "role": "cron-user"})).await;
    }

    let (s, cron) = rt.request_as(
        Method::POST, "/api/v1/apps/cronown2/crons", &alice,
        Some(&json!({"name": "alice-job", "schedule": "0 * * * *", "payload": {}})),
    ).await;
    assert_eq!(s, 201, "alice creates her cron");

    let cron_url = format!("/api/v1/apps/cronown2/crons/{}", cron["id"].as_str().unwrap());
    let cases: &[(&str, Method, String, Option<Value>)] = &[
        ("update",  Method::PATCH,  cron_url.clone(),              Some(json!({"schedule":"*/5 * * * *"}))),
        ("trigger", Method::POST,   format!("{cron_url}/trigger"), Some(json!({}))),
        ("delete",  Method::DELETE, cron_url.clone(),               None),
    ];
    for (label, method, path, body) in cases {
        let (s, _) = rt.request_as(method.clone(), path, &bob, body.as_ref()).await;
        assert_eq!(s, 403, "bob {label} alice's cron without manage_others must be forbidden");
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_created_by_immutable_via_update() {
    let rt = TestRuntime::boot().await;
    rt.install("cronimm", "items").await;

    let (s, cron) = rt.post_json("/api/v1/apps/cronimm/crons", &json!({
        "name": "imm-job", "schedule": "0 * * * *", "payload": {}
    })).await;
    assert_eq!(s, 201);
    let cron_id = cron["id"].as_str().unwrap();
    let original = cron["createdBy"].as_str().unwrap();

    let (_, updated) = rt.patch_json(
        &format!("/api/v1/apps/cronimm/crons/{cron_id}"),
        &json!({"createdBy": "00000000-0000-0000-0000-ffffffffffff"}),
    ).await;

    assert_eq!(
        updated["createdBy"].as_str().unwrap(), original,
        "created_by must not change via update body"
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn cron_created_by_nulled_on_user_deletion() {
    let rt = TestRuntime::boot().await;
    rt.install("cronorphan", "items").await;

    let doomed = rt.create_user("doomed@test.local").await;
    let (_, users) = rt.get_json("/api/v1/users").await;
    let doomed_id = users.as_array().unwrap().iter()
        .find(|u| u["email"] == "doomed@test.local").unwrap()["id"]
        .as_str().unwrap().to_string();

    rt.post_json("/api/v1/roles/assign", &json!({"userId": doomed_id, "role": "admin"})).await;

    let (s, cron) = rt.request_as(
        Method::POST, "/api/v1/apps/cronorphan/crons", &doomed,
        Some(&json!({"name": "orphan-job", "schedule": "0 * * * *", "payload": {}})),
    ).await;
    assert_eq!(s, 201);
    let cron_id = cron["id"].as_str().unwrap();
    assert_eq!(cron["createdBy"].as_str().unwrap(), doomed_id);

    let (s, _) = rt.delete_json(&format!("/api/v1/users/{doomed_id}")).await;
    assert_eq!(s, 200);

    let (created_by,): (Option<uuid::Uuid>,) = sqlx::query_as(
        "SELECT created_by FROM rootcx_system.cron_schedules WHERE id = $1::uuid"
    ).bind(cron_id).fetch_one(rt.pool()).await.unwrap();

    assert!(created_by.is_none(), "created_by must be NULL after user deletion, got: {created_by:?}");

    rt.shutdown().await;
}

// ── Job impersonation ──────────────────────────────────────────────

#[tokio::test]
async fn job_enqueue_run_as_requires_act_as() {
    let rt = TestRuntime::boot().await;
    rt.install("jobimp", "items").await;

    // A service account to own jobs.
    let (s, sa) = rt.post_json("/api/v1/service-accounts", &json!({ "slug": "jobimp_sa" })).await;
    assert_eq!(s, 201, "create SA: {sa}");
    let sa_id = sa["id"].as_str().unwrap().to_string();

    // No bare-admin shortcut: owning a job as another principal needs an act-as
    // delegation, even for an admin.
    let (s, body) = rt.post_json("/api/v1/apps/jobimp/jobs", &json!({
        "payload": { "type": "test" }, "user_id": sa_id
    })).await;
    assert_eq!(s, 403, "no act-as delegation -> denied even for admin: {body}");

    // Grant the admin act-as on the SA; now it succeeds (admin's `*` makes the
    // anti-escalation subset trivially satisfied).
    let admin_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM rootcx_system.users WHERE email = 'admin@test.local'")
        .fetch_one(rt.pool()).await.unwrap();
    let (s, _) = rt.post_json(&format!("/api/v1/service-accounts/{sa_id}/act-as"), &json!({ "userId": admin_id })).await;
    assert_eq!(s, 200);
    let (s, body) = rt.post_json("/api/v1/apps/jobimp/jobs", &json!({
        "payload": { "type": "test" }, "user_id": sa_id
    })).await;
    assert_eq!(s, 201, "with act-as delegation -> allowed: {body}");

    // A non-admin without `app:jobimp:invoke` cannot enqueue at all.
    let other = rt.create_user("other@test.local").await;
    let (s, _) = rt.request_as(
        Method::POST, "/api/v1/apps/jobimp/jobs", &other,
        Some(&json!({ "payload": { "type": "test" } })),
    ).await;
    assert_eq!(s, 403, "non-admin without invoke must be denied");

    rt.shutdown().await;
}

#[tokio::test]
async fn on_delete_cascade_and_restrict() {
    let rt = TestRuntime::boot().await;

    let manifest = json!({
        "appId": "fktest", "name": "FK Test", "version": "1.0.0",
        "dataContract": [
            { "entityName": "lists", "fields": [
                { "name": "name", "type": "text", "required": true }
            ]},
            { "entityName": "list_items", "fields": [
                { "name": "list_id", "type": "entity_link", "required": true, "on_delete": "cascade",
                  "references": { "entity": "lists", "field": "id" } },
                { "name": "label", "type": "text" }
            ]},
            { "entityName": "comments", "fields": [
                { "name": "list_id", "type": "entity_link", "required": true,
                  "references": { "entity": "lists", "field": "id" } },
                { "name": "body", "type": "text" }
            ]}
        ],
        "permissions": { "permissions": [
            { "key": "lists.read" }, { "key": "lists.write" }, { "key": "lists.delete" },
            { "key": "list_items.read" }, { "key": "list_items.write" },
            { "key": "comments.read" }, { "key": "comments.write" }
        ]}
    });
    rt.install_manifest(&manifest).await;

    let list = rt.create("fktest", "lists", &json!({"name": "My List"})).await;
    let list_id = list["id"].as_str().unwrap();

    rt.create("fktest", "list_items", &json!({"list_id": list_id, "label": "Item 1"})).await;
    rt.create("fktest", "comments", &json!({"list_id": list_id, "body": "Nice list"})).await;

    // Cannot delete list: comments has required FK without cascade → RESTRICT
    let (s, body) = rt.delete_json(&format!("/api/v1/apps/fktest/collections/lists/{list_id}")).await;
    assert_eq!(s, 409, "RESTRICT should block delete: {body}");

    // Delete the comment first to unblock
    let (_, comments) = rt.post_json("/api/v1/apps/fktest/collections/comments/query", &json!({"where": {"list_id": list_id}})).await;
    let comment_id = comments["data"][0]["id"].as_str().unwrap();
    let s = rt.delete(&format!("/api/v1/apps/fktest/collections/comments/{comment_id}")).await;
    assert_eq!(s, 200, "delete comment");

    // Now delete the list — list_items should cascade away
    let s = rt.delete(&format!("/api/v1/apps/fktest/collections/lists/{list_id}")).await;
    assert_eq!(s, 200, "delete list after removing RESTRICT blocker");

    // Verify list_items were cascade-deleted
    let (_, items) = rt.post_json("/api/v1/apps/fktest/collections/list_items/query", &json!({"where": {"list_id": list_id}})).await;
    assert_eq!(items["data"].as_array().unwrap().len(), 0, "list_items should be cascade-deleted");

    rt.shutdown().await;
}

#[tokio::test]
async fn schema_sync_updates_fk_delete_rule() {
    let rt = TestRuntime::boot().await;

    // Install with default (RESTRICT for required FK without on_delete)
    let v1 = json!({
        "appId": "fksync", "name": "FK Sync", "version": "1.0.0",
        "dataContract": [
            { "entityName": "lists", "fields": [
                { "name": "name", "type": "text", "required": true }
            ]},
            { "entityName": "items", "fields": [
                { "name": "list_id", "type": "entity_link", "required": true,
                  "references": { "entity": "lists", "field": "id" } },
                { "name": "label", "type": "text" }
            ]}
        ],
        "permissions": { "permissions": [
            { "key": "lists.read" }, { "key": "lists.write" }, { "key": "lists.delete" },
            { "key": "items.read" }, { "key": "items.write" }
        ]}
    });
    rt.install_manifest(&v1).await;

    let list = rt.create("fksync", "lists", &json!({"name": "A"})).await;
    let list_id = list["id"].as_str().unwrap();
    rt.create("fksync", "items", &json!({"list_id": list_id, "label": "I1"})).await;

    // Delete blocked by RESTRICT
    let (s, _) = rt.delete_json(&format!("/api/v1/apps/fksync/collections/lists/{list_id}")).await;
    assert_eq!(s, 409, "v1: RESTRICT should block delete");

    // Re-install with cascade
    let v2 = json!({
        "appId": "fksync", "name": "FK Sync", "version": "1.1.0",
        "dataContract": [
            { "entityName": "lists", "fields": [
                { "name": "name", "type": "text", "required": true }
            ]},
            { "entityName": "items", "fields": [
                { "name": "list_id", "type": "entity_link", "required": true, "on_delete": "cascade",
                  "references": { "entity": "lists", "field": "id" } },
                { "name": "label", "type": "text" }
            ]}
        ],
        "permissions": { "permissions": [
            { "key": "lists.read" }, { "key": "lists.write" }, { "key": "lists.delete" },
            { "key": "items.read" }, { "key": "items.write" }
        ]}
    });
    rt.install_manifest(&v2).await;

    // Now delete should cascade
    let s = rt.delete(&format!("/api/v1/apps/fksync/collections/lists/{list_id}")).await;
    assert_eq!(s, 200, "v2: CASCADE should allow delete");

    let (_, items) = rt.post_json("/api/v1/apps/fksync/collections/items/query", &json!({"where": {"list_id": list_id}})).await;
    assert_eq!(items["data"].as_array().unwrap().len(), 0, "items should be cascade-deleted");

    rt.shutdown().await;
}

#[tokio::test]
async fn icon_get_returns_404_when_no_icon() {
    let rt = TestRuntime::boot().await;
    rt.install("iconget", "items").await;

    let (s, _, _) = rt.get_raw("/api/v1/apps/iconget/icon").await;
    assert_eq!(s, 404, "app without icon must return 404");

    rt.shutdown().await;
}

#[tokio::test]
async fn icon_rejects_unauthenticated() {
    let rt = TestRuntime::boot().await;
    rt.install("iconnoauth", "items").await;

    assert_eq!(rt.get_unauthed("/api/v1/apps/iconnoauth/icon").await, 401);

    rt.shutdown().await;
}

#[tokio::test]
async fn manifest_icon_stored_on_deploy() {
    let rt = TestRuntime::boot().await;

    let png_header = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    let manifest = json!({
        "appId": "icondep", "name": "Icon Deploy", "version": "1.0.0",
        "icon": "assets/icon.png",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "label", "type": "text", "required": true }
        ]}]
    });
    rt.install_manifest(&manifest).await;

    let archive = make_tar_gz(&[
        ("index.ts", b"process.stdin.resume();"),
        ("assets/icon.png", &png_header),
    ]);
    let (s, _) = rt.deploy("icondep", &archive).await;
    assert_eq!(s, 200);

    let (s, bytes, ct) = rt.get_raw("/api/v1/apps/icondep/icon").await;
    assert_eq!(s, 200, "icon must be served after deploy");
    assert_eq!(ct, "image/png");
    assert_eq!(bytes, png_header);

    let (s, body) = rt.get_json("/api/v1/apps").await;
    assert_eq!(s, 200);
    let app = body.as_array().unwrap().iter().find(|a| a["id"] == "icondep").unwrap();
    assert!(app["icon"].is_string(), "list_apps must include icon field after deploy");

    rt.shutdown().await;
}

#[tokio::test]
async fn manifest_icon_replaced_on_redeploy() {
    let rt = TestRuntime::boot().await;

    let manifest = json!({
        "appId": "iconredo", "name": "Icon Redeploy", "version": "1.0.0",
        "icon": "icon.png",
        "dataContract": [{ "entityName": "items", "fields": [
            { "name": "label", "type": "text", "required": true }
        ]}]
    });
    rt.install_manifest(&manifest).await;

    let v1 = [0x89, 0x50, 0x4E, 0x47, 0x01];
    let (s, _) = rt.deploy("iconredo", &make_tar_gz(&[
        ("index.ts", b"process.stdin.resume();"),
        ("icon.png", &v1),
    ])).await;
    assert_eq!(s, 200);

    let (_, bytes1, _) = rt.get_raw("/api/v1/apps/iconredo/icon").await;
    assert_eq!(bytes1, v1, "first deploy icon");

    let v2 = [0x89, 0x50, 0x4E, 0x47, 0x02];
    let (s, _) = rt.deploy("iconredo", &make_tar_gz(&[
        ("index.ts", b"process.stdin.resume();"),
        ("icon.png", &v2),
    ])).await;
    assert_eq!(s, 200);

    let (_, bytes2, _) = rt.get_raw("/api/v1/apps/iconredo/icon").await;
    assert_eq!(bytes2, v2, "redeploy must replace the icon");

    rt.shutdown().await;
}

#[tokio::test]
async fn schema_sync_handles_core_users_fk_change() {
    let rt = TestRuntime::boot().await;

    let v1 = json!({
        "appId": "coreref", "name": "Core Ref", "version": "1.0.0",
        "dataContract": [{
            "entityName": "assignments", "fields": [
                { "name": "user_id", "type": "entity_link", "required": true,
                  "references": { "entity": "core:users", "field": "id" } },
                { "name": "role", "type": "text" }
            ]
        }]
    });
    let (s, body) = rt.post_json("/api/v1/apps", &v1).await;
    assert_eq!(s, 200, "initial install: {body}");

    let v2 = json!({
        "appId": "coreref", "name": "Core Ref", "version": "1.0.1",
        "dataContract": [{
            "entityName": "assignments", "fields": [
                { "name": "user_id", "type": "entity_link", "required": true, "on_delete": "cascade",
                  "references": { "entity": "core:users", "field": "id" } },
                { "name": "role", "type": "text" }
            ]
        }]
    });
    let (s, body) = rt.post_json("/api/v1/apps", &v2).await;
    assert_eq!(s, 200, "re-install with changed onDelete must not fail: {body}");

    rt.shutdown().await;
}

// ── Agent RBAC ──

async fn register_test_agent(rt: &TestRuntime, app_id: &str) {
    rt.install(app_id, "items").await;
    let def = rootcx_types::AgentDefinition {
        pinned_skills: vec![],
            harness: None,
        name: app_id.to_string(),
        description: None,
        system_prompt: Some("test".into()),
        memory: None,
        limits: None,
        supervision: None,
    };
    rootcx_core::extensions::agents::register_agent(rt.pool(), app_id, &def, None)
        .await.expect("register_agent");
}

#[tokio::test]
async fn agent_registration_assigns_least_privilege_role() {
    let rt = TestRuntime::boot().await;
    let app_id = "agentlp";
    register_test_agent(&rt, app_id).await;

    let agent_uid = rootcx_core::extensions::agents::agent_user_id(app_id);

    // Must NOT have admin
    let admin_assignments: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM rootcx_system.rbac_assignments WHERE user_id = $1 AND role = 'admin'",
    ).bind(agent_uid).fetch_one(rt.pool()).await.unwrap();
    assert_eq!(admin_assignments, 0, "agent must NOT be assigned 'admin' (deny-by-default)");

    // Must have the per-app agent role
    let role_name = format!("app:{app_id}:agent");
    let has_role: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM rootcx_system.rbac_assignments WHERE user_id = $1 AND role = $2)",
    ).bind(agent_uid).bind(&role_name).fetch_one(rt.pool()).await.unwrap();
    assert!(has_role, "agent must be assigned app:{{app_id}}:agent role");

    // Verify the role contains entity CRUD + invoke, no wildcard
    let (_, perms) = rootcx_core::governance::authority::resolve_permissions(rt.pool(), agent_uid).await.unwrap();
    assert!(!perms.contains(&"*".to_string()), "agent must NOT have wildcard");
    assert!(perms.contains(&format!("app:{app_id}:items.create")), "must have entity create");
    assert!(perms.contains(&format!("app:{app_id}:items.read")), "must have entity read");
    assert!(perms.contains(&format!("app:{app_id}:items.update")), "must have entity update");
    assert!(perms.contains(&format!("app:{app_id}:items.delete")), "must have entity delete");
    assert!(perms.contains(&format!("app:{app_id}:invoke")), "must have invoke");

    rt.shutdown().await;
}

#[tokio::test]
async fn agent_deletion_unknown_returns_404() {
    let rt = TestRuntime::boot().await;
    let s = rt.delete("/api/v1/agents/does-not-exist").await;
    assert_eq!(s, 404);
    rt.shutdown().await;
}

#[tokio::test]
async fn webhook_manifest_sync_and_orphan_deletion() {
    let rt = TestRuntime::boot().await;

    let manifest = json!({
        "appId": "whapp", "name": "whapp", "version": "1.0.0",
        "dataContract": [{ "entityName": "events", "fields": [
            { "name": "source", "type": "text" }
        ]}],
        "webhooks": [
            { "name": "hubspot", "method": "onHubspot" },
            { "name": "stripe", "method": "onStripe" }
        ]
    });
    rt.install_manifest(&manifest).await;

    let (s, list) = rt.get_json("/api/v1/apps/whapp/webhooks").await;
    assert_eq!(s, 200);
    let arr = list.as_array().unwrap();
    assert_eq!(arr.len(), 2, "manifest declared 2 webhooks: {list}");

    let hubspot = arr.iter().find(|w| w["name"] == "hubspot").expect("hubspot missing");
    assert_eq!(hubspot["method"], "onHubspot");
    assert!(hubspot["prefix"].as_str().unwrap().len() == 12, "prefix should be 12 chars");
    assert!(hubspot["url"].as_str().unwrap().starts_with("/api/v1/hooks/"));

    let stripe = arr.iter().find(|w| w["name"] == "stripe").expect("stripe missing");
    assert_eq!(stripe["method"], "onStripe");

    // Re-install: remove stripe, update hubspot method
    let manifest2 = json!({
        "appId": "whapp", "name": "whapp", "version": "1.0.1",
        "dataContract": [{ "entityName": "events", "fields": [
            { "name": "source", "type": "text" }
        ]}],
        "webhooks": [
            { "name": "hubspot", "method": "onHubspotDeal" }
        ]
    });
    rt.install_manifest(&manifest2).await;

    let (_, list2) = rt.get_json("/api/v1/apps/whapp/webhooks").await;
    let arr2 = list2.as_array().unwrap();
    assert_eq!(arr2.len(), 1, "orphaned 'stripe' should be deleted: {list2}");
    assert_eq!(arr2[0]["method"], "onHubspotDeal", "method should be updated");

    rt.shutdown().await;
}

#[tokio::test]
async fn webhook_legacy_url_survives_reinstall_and_can_be_rotated_once() {
    let rt = TestRuntime::boot().await;
    let manifest = json!({"appId": "oldhook", "name": "Old hook", "version": "1.0.0",
        "webhooks": [{"name": "inbox", "method": "receive"}]});
    rt.install_manifest(&manifest).await;
    let id: uuid::Uuid = sqlx::query_scalar(
        "UPDATE rootcx_system.webhooks SET token='legacy-test-credential', prefix=NULL, token_hash=NULL
         WHERE app_id='oldhook' RETURNING id"
    ).fetch_one(rt.pool()).await.unwrap();
    let secret = || rootcx_core::webhooks::get_signing_secret(rt.pool(), rt.runtime.secret_manager(), id);
    let initial = secret().await.unwrap();
    assert!(initial.is_some());
    rt.install_manifest(&manifest).await;
    let (_, list) = rt.get_json("/api/v1/apps/oldhook/webhooks").await;
    let path = format!("/api/v1/apps/oldhook/webhooks/{id}/rotate-url");
    assert_eq!(list[0]["prefix"], "legacy-test-");
    assert!(rootcx_core::webhooks::lookup_token(rt.pool(), "legacy-test-credential").await.unwrap().is_some());
    assert_eq!(rt.post_json(&path, &json!({"expectedPrefix": list[0]["prefix"]})).await.0, 200);
    assert!(rootcx_core::webhooks::lookup_token(rt.pool(), "legacy-test-credential").await.unwrap().is_none());
    assert!(secret().await.unwrap() == initial, "reinstall and URL rotation preserve the signing key");
    rt.shutdown().await;
}

#[tokio::test]
async fn webhook_ingress_invalid_token_returns_404() {
    let rt = TestRuntime::boot().await;

    let (s, _) = rt.post_unauthed("/api/v1/hooks/nonexistent_token_abc123", &json!({"event": "test"})).await;
    assert_eq!(s, 404);

    rt.shutdown().await;
}

#[tokio::test]
async fn webhook_ingress_routes_to_app_worker() {
    let rt = TestRuntime::boot().await;

    let manifest = json!({
        "appId": "whroute", "name": "whroute", "version": "1.0.0",
        "dataContract": [{ "entityName": "logs", "fields": [
            { "name": "msg", "type": "text" }
        ]}],
        "webhooks": [
            { "name": "external", "method": "onExternal" }
        ]
    });
    rt.install_manifest(&manifest).await;

    let (_, hooks) = rt.get_json("/api/v1/apps/whroute/webhooks").await;
    let hook = &hooks[0];
    let path = format!("/api/v1/apps/whroute/webhooks/{}/rotate-url", hook["id"].as_str().unwrap());
    let precondition = json!({"expectedPrefix": hook["prefix"]});
    assert_eq!(rt.post_unauthed(&path, &precondition).await.0, 401);
    let viewer = rt.create_user("viewer@example.test").await;
    assert_eq!(rt.request_as(reqwest::Method::POST, &path, &viewer, Some(&precondition)).await.0, 403);
    let (a, b) = tokio::join!(rt.post_json(&path, &precondition), rt.post_json(&path, &precondition));
    let (rotated, stale) = if a.0 == 200 { (a, b) } else { (b, a) };
    assert_eq!(rotated.0, 200);
    assert_eq!(stale.0, 409);
    let url = rotated.1["url"].as_str().unwrap();
    let wrong_app = path.replace("/whroute/", "/other/");
    let (_, current) = rt.get_json("/api/v1/apps/whroute/webhooks").await;
    let current_prefix = json!({"expectedPrefix": current[0]["prefix"]});
    assert!(current[0]["url"].as_str().unwrap().ends_with("..."));
    assert_eq!(rt.post_json(&wrong_app, &current_prefix).await.0, 409);

    rt.install_manifest(&manifest).await;
    let (_, installed) = rt.get_json("/api/v1/apps/whroute/webhooks").await;
    assert_eq!(installed[0]["prefix"], current[0]["prefix"]);
    // Call the webhook ingress -- worker is not running so it should fail with 500 (no worker),
    // but NOT 404 (proving the token resolved correctly)
    let (s, _) = rt.post_unauthed(url, &json!({"deal_id": "123"})).await;
    assert_ne!(s, 404, "valid token must not return 404");

    let (status, next) = rt.post_json(&path, &current_prefix).await;
    assert_eq!(status, 200);
    assert_eq!(rt.post_unauthed(url, &json!({})).await.0, 404);
    let mut empty = manifest;
    empty["webhooks"] = json!([]);
    rt.install_manifest(&empty).await;
    assert_eq!(rt.post_unauthed(next["url"].as_str().unwrap(), &json!({})).await.0, 404);
    rt.shutdown().await;
}

// ============================================================================
// Security: integration config and agent credential authorization
// ============================================================================

#[tokio::test]
async fn save_platform_config_requires_admin() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "integ_sec", "name": "integ_sec", "version": "1.0.0",
        "type": "integration",
        "configSchema": {
            "type": "object",
            "properties": {
                "clientId": { "type": "string", "platformSecret": "INTEG_SEC_CID" }
            }
        },
        "dataContract": []
    })).await;

    let nonadmin = rt.create_user("nonadmin@test.local").await;

    // Non-admin MUST be rejected
    let (s, body) = rt.request_as(
        Method::PUT, "/api/v1/integrations/integ_sec/config", &nonadmin,
        Some(&json!({ "clientId": "evil-id" })),
    ).await;
    assert_eq!(s, 403, "non-admin must not save integration config: {body}");

    // Admin succeeds
    let (s, _) = rt.put_json("/api/v1/integrations/integ_sec/config", &json!({ "clientId": "legit" })).await;
    assert_eq!(s, 200);

    rt.shutdown().await;
}

#[tokio::test]
async fn disconnect_agent_requires_admin() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "integ_dc", "name": "integ_dc", "version": "1.0.0",
        "type": "integration",
        "configSchema": { "type": "object", "properties": {} },
        "dataContract": []
    })).await;

    let nonadmin = rt.create_user("employee@test.local").await;

    // Non-admin attempting to disconnect an agent's credentials MUST be rejected
    let (s, body) = rt.request_as(
        Method::DELETE, "/api/v1/integrations/integ_dc/auth?agent_app_id=crm", &nonadmin, None,
    ).await;
    assert_eq!(s, 403, "non-admin must not disconnect agent: {body}");

    // Non-admin can still disconnect their OWN credentials (no agent_app_id)
    let (s, _) = rt.request_as(
        Method::DELETE, "/api/v1/integrations/integ_dc/auth", &nonadmin, None,
    ).await;
    assert_eq!(s, 200, "user must be able to disconnect themselves");

    rt.shutdown().await;
}

#[tokio::test]
async fn status_agent_requires_admin() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "integ_st", "name": "integ_st", "version": "1.0.0",
        "type": "integration",
        "configSchema": { "type": "object", "properties": {} },
        "dataContract": []
    })).await;

    let nonadmin = rt.create_user("viewer@test.local").await;

    // Non-admin checking agent status MUST be rejected
    let (s, body) = rt.request_as(
        Method::GET, "/api/v1/integrations/integ_st/auth?agent_app_id=crm", &nonadmin, None,
    ).await;
    assert_eq!(s, 403, "non-admin must not read agent auth status: {body}");

    // Non-admin CAN check their own status (no agent_app_id)
    let (s, _) = rt.request_as(
        Method::GET, "/api/v1/integrations/integ_st/auth", &nonadmin, None,
    ).await;
    assert_eq!(s, 200);

    rt.shutdown().await;
}

#[tokio::test]
async fn x_run_as_requires_admin() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "integ_xra", "name": "integ_xra", "version": "1.0.0",
        "type": "integration",
        "configSchema": { "type": "object", "properties": {} },
        "dataContract": []
    })).await;

    let nonadmin = rt.create_user("regular@test.local").await;

    // Non-admin with X-Run-As header MUST be rejected
    let r = rt.client.post(rt.url("/api/v1/integrations/integ_xra/actions/sync_now"))
        .bearer_auth(&nonadmin)
        .header("X-Run-As", "00000000-0000-0000-0000-000000000099")
        .json(&json!({}))
        .send().await.unwrap();
    assert_eq!(r.status(), 403, "non-admin must not use X-Run-As");

    rt.shutdown().await;
}

#[tokio::test]
async fn connected_users_requires_admin() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "integ_cu", "name": "integ_cu", "version": "1.0.0",
        "type": "integration",
        "configSchema": { "type": "object", "properties": {} },
        "dataContract": []
    })).await;

    let nonadmin = rt.create_user("nobody2@test.local").await;

    // Non-admin MUST be rejected
    let (s, _) = rt.request_as(Method::GET, "/api/v1/integrations/integ_cu/connected-users", &nonadmin, None).await;
    assert_eq!(s, 403);

    // Admin succeeds (returns empty list)
    let (s, body) = rt.get_json("/api/v1/integrations/integ_cu/connected-users").await;
    assert_eq!(s, 200);
    assert_eq!(body.as_array().unwrap().len(), 0);

    rt.shutdown().await;
}

#[tokio::test]
async fn delegate_requires_admin() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({
        "appId": "integ_del", "name": "integ_del", "version": "1.0.0",
        "type": "integration",
        "configSchema": { "type": "object", "properties": {} },
        "userAuth": { "type": "redirect" },
        "dataContract": []
    })).await;

    let nonadmin = rt.create_user("attacker@test.local").await;

    // Non-admin attempting delegation MUST be rejected
    let (s, body) = rt.request_as(
        Method::POST, "/api/v1/integrations/integ_del/auth/delegate", &nonadmin,
        Some(&json!({ "agent_app_id": "crm" })),
    ).await;
    assert_eq!(s, 403, "non-admin must not delegate to agent: {body}");

    rt.shutdown().await;
}

#[tokio::test]
async fn db_query_search_path_does_not_leak_across_pool() {
    let rt = TestRuntime::boot().await;
    rt.install("sptest", "items").await;

    // Run a query targeting the app schema to set search_path
    let (s, _) = rt.post_json("/api/v1/db/query", &json!({
        "sql": "SELECT current_setting('search_path') AS sp",
        "schema": "app_sptest"
    })).await;
    assert_eq!(s, 200);

    // Subsequent query without schema must see default search_path (no leak).
    // With the pool size typically small in tests, we'd reuse the same connection.
    // Run several times to increase probability of hitting the same connection.
    for _ in 0..5 {
        let (s, body) = rt.post_json("/api/v1/db/query", &json!({
            "sql": "SELECT current_setting('search_path') AS sp"
        })).await;
        assert_eq!(s, 200);
        let sp = body["rows"][0][0].as_str().unwrap_or("");
        assert!(
            !sp.contains("app_sptest"),
            "search_path leaked across pool connections: {sp}"
        );
    }

    rt.shutdown().await;
}

#[tokio::test]
async fn query_pagination_no_duplicates() {
    let rt = TestRuntime::boot().await;
    rt.install("pagtest", "contacts").await;

    let n = 15usize;
    let mut ids = std::collections::HashSet::new();
    for i in 0..n {
        let v = rt.create("pagtest", "contacts", &json!({
            "first_name": format!("User{i}"),
            "last_name": "Test",
        })).await;
        ids.insert(v["id"].as_str().unwrap().to_string());
    }
    // Force identical created_at to trigger unstable ORDER BY
    sqlx::query("UPDATE pagtest.contacts SET created_at = '2026-01-01 00:00:00+00'")
        .execute(rt.pool()).await.unwrap();

    // Paginate in pages of 5
    let mut seen = std::collections::HashSet::new();
    for offset in (0..n).step_by(5) {
        let (s, body) = rt.post_json(
            "/api/v1/apps/pagtest/collections/contacts/query",
            &json!({"limit": 5, "offset": offset}),
        ).await;
        assert_eq!(s, 200, "query failed at offset {offset}: {body}");
        for row in body["data"].as_array().unwrap() {
            let id = row["id"].as_str().unwrap().to_string();
            assert!(
                seen.insert(id.clone()),
                "duplicate id {id} at offset {offset} — pagination is unstable"
            );
        }
    }
    assert_eq!(seen.len(), n, "expected {n} unique records, got {}", seen.len());
    assert_eq!(seen, ids, "paginated results don't match inserted records");

    rt.shutdown().await;
}

#[tokio::test]
async fn worker_storage_roundtrip_preserves_nonce_authority() {
    let rt = TestRuntime::boot().await;
    rt.install("storageworker", "items").await;
    let backend = br#"
        serve({rpc: {roundtrip: async (_params, _caller, ctx) => {
            const id = await ctx.uploadFile('isolated bytes', 'proof.txt', 'text/plain');
            const file = await ctx.downloadFile(id);
            const item = await ctx.collection('items').insert({first_name:'ipc preserved',last_name:'proof'});
            let fullCoreVisible = false;
            if (process.env.SANDBOX_RUNTIME === '1') {
                try { fullCoreVisible = (await fetch(ctx.runtimeUrl + '/health')).ok; } catch {}
            }
            return {id, text:new TextDecoder().decode(file.content), item:item.first_name,
                isolated:process.env.SANDBOX_RUNTIME === '1', fullCoreVisible};
        }}});
    "#;
    let (status, body) = rt.deploy("storageworker", &make_tar_gz(&[("index.ts", backend)])).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = rt.post_json("/api/v1/apps/storageworker/rpc", &json!({"method":"roundtrip"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], "isolated bytes");
    assert_eq!(body["item"], "ipc preserved");
    if std::env::var("ROOTCX_WORKER_SANDBOX").as_deref() == Ok("srt") {
        assert_eq!(body["isolated"], true);
        assert_eq!(body["fullCoreVisible"], false);
    }
    let app: String = sqlx::query_scalar("SELECT app_id FROM rootcx_system.files WHERE id = $1")
        .bind(body["id"].as_str().unwrap().parse::<uuid::Uuid>().unwrap())
        .fetch_one(rt.pool()).await.unwrap();
    assert_eq!(app, "storageworker");
    rt.shutdown().await;
}

#[tokio::test]
async fn legacy_agent_uninstall_keeps_its_permission_and_full_cleanup() {
    let rt = TestRuntime::boot().await;
    register_test_agent(&rt, "legacy_agent").await;
    assert_eq!(rt.post_json("/api/v1/apps/legacy_agent/deletion", &json!({})).await.0, 404);
    let token = rt.create_user("agent-remover@test.local").await;
    sqlx::query("INSERT INTO rootcx_system.rbac_roles(name,permissions) VALUES('legacy-agent-remover',ARRAY['admin:apps.install'])").execute(rt.pool()).await.unwrap();
    sqlx::query("INSERT INTO rootcx_system.rbac_assignments(user_id,role) SELECT id,'legacy-agent-remover' FROM rootcx_system.users WHERE email='agent-remover@test.local'").execute(rt.pool()).await.unwrap();
    for dir in ["apps", "frontends"] {
        std::fs::create_dir_all(rt.runtime.data_dir().join(dir).join("legacy_agent")).unwrap();
    }
    let (status, body) = rt.request_as(reqwest::Method::DELETE, "/api/v1/apps/legacy_agent", &token, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(rt.get_json("/api/v1/apps/legacy_agent").await.0, 404);
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM rootcx_system.app_installations WHERE app_id='legacy_agent' AND active)").fetch_one(rt.pool()).await.unwrap();
    assert!(!active);
    for dir in ["apps", "frontends"] { assert!(!rt.runtime.data_dir().join(dir).join("legacy_agent").exists()); }
    rt.install("ordinary_app", "items").await;
    assert_eq!(rt.request_as(reqwest::Method::DELETE, "/api/v1/apps/ordinary_app", &token, None).await.0, 403);
    assert_eq!(rt.delete("/api/v1/apps/ordinary_app").await, 409);
    rt.shutdown().await;
}

#[tokio::test]
async fn legacy_agent_uninstall_rechecks_kind_after_waiting_for_lifecycle() {
    use sqlx::Connection;
    let rt = TestRuntime::boot().await;
    register_test_agent(&rt, "changing_kind").await;
    let mut lock = sqlx::PgConnection::connect_with(&rt.pool().connect_options()).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtext('changing_kind'))").execute(&mut lock).await.unwrap();
    let client = rt.client.clone();
    let token = rt.token.clone();
    let url = rt.url("/api/v1/apps/changing_kind");
    let request = tokio::spawn(async move { client.delete(url).bearer_auth(token).send().await.unwrap() });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted)").fetch_one(&mut lock).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    sqlx::query("DELETE FROM rootcx_system.agents WHERE app_id='changing_kind'").execute(&mut lock).await.unwrap();
    sqlx::query("SELECT pg_advisory_unlock(hashtext('changing_kind'))").execute(&mut lock).await.unwrap();
    assert_eq!(request.await.unwrap().status(), 409);
    assert_eq!(rt.get_json("/api/v1/apps/changing_kind").await.0, 200, "reclassified app requires confirmation");
    rt.shutdown().await;
}

#[tokio::test]
async fn integration_uninstall_retains_its_dedicated_route() {
    let rt = TestRuntime::boot().await;
    rt.install_manifest(&json!({"appId":"legacy_integration","name":"Integration","version":"1.0.0","type":"integration","dataContract":[]})).await;
    assert_eq!(rt.post_json("/api/v1/apps/legacy_integration/deletion", &json!({})).await.0, 404);
    assert_eq!(rt.delete("/api/v1/integrations/catalog/legacy_integration").await, 200);
    assert_eq!(rt.get_json("/api/v1/apps/legacy_integration").await.0, 404);
    rt.install("ordinary", "items").await;
    assert_eq!(rt.delete("/api/v1/integrations/catalog/ordinary").await, 404);
    assert_eq!(rt.get_json("/api/v1/apps/ordinary").await.0, 200);
    rt.shutdown().await;
}

// ── One business MCP surface, one tool per action (ADR 0015, 0016) ──────────

async fn mcp_token(rt: &TestRuntime, scope: &str) -> String {
    let (user_id, email): (uuid::Uuid, String) = sqlx::query_as(
        "SELECT id, email FROM rootcx_system.users WHERE email = 'admin@test.local'",
    )
    .fetch_one(rt.pool())
    .await
    .unwrap();
    let base = std::env::var("ROOTCX_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:9100".into());
    rootcx_core::auth::jwt::encode_access_for_audience(
        rt.runtime.auth_config(), user_id, &email, &format!("{}/mcp", base.trim_end_matches('/')), scope,
    )
    .unwrap()
}

/// A minimal streamable-HTTP MCP client: one session, JSON-RPC over SSE.
struct McpSession<'a> {
    rt: &'a TestRuntime,
    token: String,
    session: Option<String>,
    next_id: u64,
}

impl<'a> McpSession<'a> {
    async fn open(rt: &'a TestRuntime, token: String) -> Self {
        let mut session = Self { rt, token, session: None, next_id: 0 };
        let init = session.send("initialize", json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        })).await;
        assert!(init.get("result").is_some(), "{init}");
        session.notify("notifications/initialized").await;
        session
    }

    fn request(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut request = self.rt.client.post(self.rt.url("/mcp"))
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(body);
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }
        request
    }

    async fn notify(&self, method: &str) {
        let response = self.request(&json!({"jsonrpc": "2.0", "method": method})).send().await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
    }

    async fn send(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let body = json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        let response = self.request(&body).send().await.unwrap();
        if let Some(session) = response.headers().get("mcp-session-id") {
            self.session = Some(session.to_str().unwrap().to_string());
        }
        let text = response.text().await.unwrap();
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .find(|message| message.get("id") == Some(&json!(self.next_id)))
            .or_else(|| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| panic!("no reply to {method}: {text}"))
    }

    /// The tool's text or structured result, and whether it is an error.
    async fn call(&mut self, tool: &str, arguments: Value) -> (bool, Value) {
        let reply = self.send("tools/call", json!({"name": tool, "arguments": arguments})).await;
        let result = &reply["result"];
        let payload = result.get("structuredContent").cloned()
            .unwrap_or_else(|| result["content"][0]["text"].clone());
        (result["isError"] == true, payload)
    }
}

async fn install_desk(rt: &TestRuntime) {
    // Declared through the manifest, so the declarations survive installation.
    rt.install_manifest(&json!({
        "appId": "desk", "name": "desk", "version": "1.0.0",
        "instructions": "Look up a booking before stamping it.",
        "dataContract": [{ "entityName": "notes", "fields": [
            { "name": "first_name", "type": "text", "required": true },
            { "name": "last_name", "type": "text", "required": true },
        ]}],
        "actions": [
            {"id": "lookup", "name": "Look up", "annotations": {"readOnlyHint": true}},
            {"id": "stamp", "name": "Stamp"},
            {"id": "send", "name": "Send", "humanOnly": true}
        ]
    })).await;
    let backend = br#"
        serve({ rpc: {
            lookup: (params) => ({ looked: params.q ?? null }),
            stamp: () => ({ stamped: true }),
            send: () => ({ sent: true }),
        } });
    "#;
    let (status, body) = rt.deploy("desk", &make_tar_gz(&[("index.ts", backend)])).await;
    assert_eq!(status, 200, "{body}");
}

/// Calls a tool until the app's worker has completed its discover handshake.
async fn call_when_ready(session: &mut McpSession<'_>, tool: &str, arguments: Value) -> (bool, Value) {
    let mut reply = (true, Value::Null);
    for _ in 0..20 {
        reply = session.call(tool, arguments.clone()).await;
        if !reply.0 { break; }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    reply
}

#[tokio::test]
async fn mcp_offers_the_core_tools_and_one_tool_per_action() {
    let rt = TestRuntime::boot().await;
    install_desk(&rt).await;
    // An integration is an app: its actions are tools like any other.
    rt.install_manifest(&json!({
        "appId": "mailer", "name": "Mailer", "version": "1.0.0", "type": "integration", "dataContract": [],
        "actions": [{"id": "draft", "name": "Draft", "inputSchema": {"type": "object"}}]
    })).await;
    let mut write = McpSession::open(&rt, mcp_token(&rt, "mcp:read mcp:write").await).await;
    let listed = write.send("tools/list", json!({})).await;
    let mut names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter()
        .map(|tool| tool["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    let core: Vec<String> = rt.runtime.tool_registry().http_descriptors().into_iter().map(|(d, _)| d.name).collect();
    let mut expected: Vec<&str> = core.iter().map(String::as_str)
        .chain(["desk__lookup", "desk__stamp", "mailer__draft", "get_project_context", "upload_file", "validate_manifest"]).collect();
    expected.sort_unstable();
    assert_eq!(names, expected, "every Core tool a person may call, one tool per action an assistant may run, none for people-only actions");
    assert_eq!(listed["result"]["cacheScope"], "private", "the list depends on the caller: no shared cache");

    let (_, context) = write.call("get_project_context", json!({})).await;
    let desk = context["result"]["apps"].as_array().unwrap().iter().find(|app| app["id"] == "desk").cloned();
    assert_eq!(desk.map(|app| app["instructions"].clone()), Some(json!("Look up a booking before stamping it.")));

    assert_eq!(call_when_ready(&mut write, "desk__stamp", json!({})).await, (false, json!({"result": {"stamped": true}})));
    let (failed, created) = write.call("mutate_data", json!({"app": "desk", "entity": "notes", "action": "create", "data": {"first_name": "A", "last_name": "B"}})).await;
    assert!(!failed, "a Core tool runs for the person: {created}");
    let id = created["result"]["id"].clone();
    let (failed, read) = write.call("query_data", json!({"app": "desk", "entity": "notes"})).await;
    assert!(!failed && read.to_string().contains("\"first_name\":\"A\""), "{read}");

    for (label, tool, arguments, expected) in [
        ("people-only action", "desk__send", json!({}), "not offered"),
        ("undeclared method", "desk__raw", json!({}), "not offered"),
        ("app not installed", "shop__checkout", json!({}), "not offered"),
        ("deletion by an assistant", "mutate_data", json!({"app": "desk", "entity": "notes", "action": "delete", "id": id}), "assistants cannot delete"),
    ] {
        let (failed, payload) = write.call(tool, arguments).await;
        assert!(failed && payload.to_string().contains(expected), "{label}: {payload}");
    }
    let (status, sent) = rt.post_json("/api/v1/apps/desk/rpc", &json!({"method": "send"})).await;
    assert_eq!((status, sent), (StatusCode::OK, json!({"sent": true})), "the person may still run it");
    rt.shutdown().await;
}

#[tokio::test]
async fn mcp_read_scope_admits_only_reads() {
    let rt = TestRuntime::boot().await;
    install_desk(&rt).await;
    let mut read = McpSession::open(&rt, mcp_token(&rt, "mcp:read").await).await;
    let looked = call_when_ready(&mut read, "desk__lookup", json!({"q": "x"})).await;
    assert_eq!(looked, (false, json!({"result": {"looked": "x"}})), "a declared read-only action is a read");
    let (failed, payload) = read.call("query_data", json!({"app": "desk", "entity": "notes"})).await;
    assert!(!failed, "a read-only Core tool is a read: {payload}");
    for (label, tool, arguments) in [
        ("undeclared write action", "desk__stamp", json!({})),
        ("record change", "mutate_data", json!({"app": "desk", "entity": "notes", "action": "create", "data": {"first_name": "C"}})),
    ] {
        let (failed, payload) = read.call(tool, arguments).await;
        assert!(failed && payload.to_string().contains("missing required OAuth scope"), "{label}: {payload}");
    }
    rt.shutdown().await;
}
