mod harness;
use axum::{Json, Router, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use harness::TestRuntime;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const SYNC: &str = "/api/v1/apps/sync_test/source-sync";

fn tree(files: &Value) -> String {
    let dir = tempfile::tempdir().unwrap();
    for (name, encoded) in files.as_object().unwrap() {
        std::fs::create_dir_all(dir.path().join(name).parent().unwrap()).unwrap();
        std::fs::write(
            dir.path().join(name),
            STANDARD.decode(encoded.as_str().unwrap()).unwrap(),
        )
        .unwrap();
    }
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["write-tree"])
}

async fn wait(rt: &TestRuntime, id: &Value) -> Value {
    let path = format!("{SYNC}/changes/{}", id.as_str().unwrap());
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (status, result) = rt.get_json(&path).await;
            assert_eq!(status, 200, "{result}");
            if !matches!(
                result["status"].as_str(),
                Some("queued" | "building" | "publishing")
            ) {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap()
}

#[test]
fn exact_revision_survives_retry_and_recovery() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    unsafe {
        std::env::set_var(
            "ROOTCX_BUILDER_URL",
            format!("http://{}", listener.local_addr().unwrap()),
        );
        std::env::set_var(
            "ROOTCX_BUILDER_TOKEN",
            "builder-integration-token-000000000000",
        );
        std::env::set_var("ROOTCX_BUILDER_ALLOW_UNBACKED_SOURCES", "true");
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async move {
        let runner=tokio::spawn(async move {
            let router=Router::new().route("/compile",post(|Json(mut input):Json<Value>|async move{
                assert!(input.get("prompt").is_none());
                tokio::time::sleep(Duration::from_millis(350)).await;
                if input["files"]["code"]==STANDARD.encode("reject"){
                    input["files"]["code"]=json!(STANDARD.encode("rewritten"));
                }
                let archive=harness::make_tar_gz(&[("index.html",b"<html>external</html>")]);
                Json(json!({"files":input["files"],"frontend":STANDARD.encode(archive),"summary":"Applied"}))
            }).head(||async{axum::http::StatusCode::NO_CONTENT}));
            axum::serve(tokio::net::TcpListener::from_std(listener).unwrap(),router).await.unwrap();
        });
        let rt=TestRuntime::boot().await;
        let manifest=json!({"appId":"sync_test","name":"Sync Test","version":"1.0.0","dataContract":[]});
        assert_eq!(rt.post_json("/api/v1/apps",&manifest).await.0,200);
        let mut files=json!({"manifest.json":STANDARD.encode(serde_json::to_vec(&manifest).unwrap()),"code":STANDARD.encode("original")});
        assert_eq!(rt.post_json("/api/v1/apps/sync_test/sources",&json!({"files":files})).await.0,200);
        let (status,project)=rt.get_json(SYNC).await;
        assert_eq!(status,200,"{project}");
        assert_eq!(project["head"]["tree"],tree(&files));
        let base=project["head"]["sha"].as_str().unwrap();
        let install=project["installationId"].as_str().unwrap();
        let revision=|sha:&str|format!("{SYNC}/revisions/{sha}?installationId={install}");
        assert_eq!(rt.get_json(&revision(base)).await.1["files"],files);
        let other=rt.create_user("reader@test.local").await;
        assert_eq!(rt.request_as(reqwest::Method::GET,SYNC,&other,None).await.0,403);
        let changes=format!("{SYNC}/changes");
        files["code"]=json!(STANDARD.encode([0,255,42]));
        let make=|source:&Value,head:&str|json!({"installationId":install,"expectedHead":head,"tree":tree(source),"files":source,"requestId":Uuid::new_v4()});
        let mut sql=files.clone();
        sql["backend/migrations/001.SQL"]=json!(STANDARD.encode("SELECT 1"));
        assert_eq!(rt.post_json(&changes,&make(&sql,base)).await.1["status"],"rejected");
        assert_eq!(rt.get_json(SYNC).await.1,project);
        let input=make(&files,base);
        let mut invalid=input.clone();
        invalid["installationId"]=json!(Uuid::new_v4());
        assert_eq!(rt.post_json(&changes,&invalid).await.0,403);
        let mut invalid=input.clone();
        invalid["tree"]=project["head"]["tree"].clone();
        assert_eq!(rt.post_json(&changes,&invalid).await.1["status"],"rejected");
        let (status,queued)=rt.post_json(&changes,&input).await;
        assert_eq!(status,200,"{queued}");
        assert_eq!(queued["status"],"queued");
        let result=wait(&rt,&input["requestId"]).await;
        assert_eq!(result["status"],"succeeded","{result}");
        assert_eq!(result["head"]["tree"],input["tree"]);
        assert_eq!(rt.post_json(&changes,&input).await.1,result);
        assert_eq!(rt.post_json(&changes,&invalid).await.0,409);
        assert_eq!(rt.post_json(&changes,&make(&files,base)).await.1["status"],"stale");
        let sha=result["head"]["sha"].as_str().unwrap();
        assert_eq!(rt.get_json(&revision(sha)).await.1["files"],files);
        assert_eq!(rt.get_json(&revision(base)).await.0,200);
        assert_eq!(rt.get_json("/api/v1/apps/sync_test/sources").await.1["changeKind"],"external");
        let served=rt.client.get(rt.url("/apps/sync_test/")).send().await.unwrap().text().await.unwrap();
        assert!(served.contains("external"));
        sqlx::query("UPDATE rootcx_system.source_projects SET head_commit=$1,deployed_commit=NULL WHERE app_id='sync_test'").bind(base).execute(rt.pool()).await.unwrap();
        let id=result["id"].as_str().unwrap();
        sqlx::query("UPDATE rootcx_system.source_runs SET status='needs_recovery' WHERE id=$1::uuid").bind(id).execute(rt.pool()).await.unwrap();
        assert_eq!(rt.post_json(&changes,&make(&files,base)).await.1["status"],"busy");
        assert_eq!(rt.post_json(&format!("/api/v1/apps/sync_test/changes/{id}/retry-publication"),&json!({})).await.0,200);
        assert_eq!(wait(&rt,&input["requestId"]).await,result);
        files["code"]=json!(STANDARD.encode("reject"));
        let rejected=make(&files,sha);
        assert_eq!(rt.post_json(&changes,&rejected).await.1["status"],"queued");
        let failed=wait(&rt,&rejected["requestId"]).await;
        assert_eq!(failed["status"],"failed");
        let bad:String=sqlx::query_scalar("SELECT commit_id FROM rootcx_system.source_runs WHERE id=$1::uuid").bind(failed["id"].as_str().unwrap()).fetch_one(rt.pool()).await.unwrap();
        assert_eq!(rt.get_json(&revision(&bad)).await.0,404);
        assert_eq!(rt.get_json(SYNC).await.1["head"],result["head"]);
        runner.abort();
        rt.shutdown().await;
    });
}
