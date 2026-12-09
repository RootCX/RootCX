mod harness;
use axum::{Json, Router, routing::post};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

// This integration binary has a single test. Configure the managed OIDC provider before
// starting any async tasks, just like a tenant process receiving its deployment environment.
#[test]
fn application_session_uses_the_native_user_and_stops_at_installation_replacement() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    unsafe {
        std::env::set_var("ROOTCX_OIDC_ISSUER", &issuer);
        std::env::set_var("ROOTCX_OIDC_CLIENT_ID", "fixture-runtime");
        std::env::set_var("ROOTCX_OIDC_CLIENT_SECRET", "fixture-secret");
        std::env::set_var("ROOTCX_PUBLIC_URL", "https://runtime.example.test");
    }
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let binding=Uuid::new_v4();
        let install=Arc::new(OnceLock::<Uuid>::new());
        let registration=install.clone();
        let provider=Router::new().route("/api/oidc/application-session",post(move |Json(body):Json<Value>| {
            let installation=*registration.get().unwrap();
            async move {
                assert_eq!(body["origin"],"https://team.example.test");
                assert_eq!(body["audience"],"https://runtime.example.test");
                assert_eq!(body["binding"],binding.to_string());
                Json(json!({"origin":body["origin"],"audience":body["audience"],"generation":binding,
                    "app":"office","installation":installation,"loginPath":"/identity/login",
                    "subject":"employee","entryParams":{}}))
            }
        }));
        listener.set_nonblocking(true).unwrap();
        let listener=tokio::net::TcpListener::from_std(listener).unwrap();
        let service=tokio::spawn(async move {axum::serve(listener,provider).await.unwrap()});
        let rt=harness::TestRuntime::boot().await;
        rt.install("office","notes").await;
        let installed:Uuid=sqlx::query_scalar("SELECT id FROM rootcx_system.app_installations WHERE app_id='office' AND active")
            .fetch_one(rt.pool()).await.unwrap();
        install.set(installed).unwrap();
        let uid:Uuid=sqlx::query_scalar("UPDATE rootcx_system.users SET oidc_provider='rootcx',oidc_sub='employee' WHERE email='admin@test.local' RETURNING id")
            .fetch_one(rt.pool()).await.unwrap();
        let session="f".repeat(43);
        let marker=format!("app-session.{}",B64.encode(Sha256::digest(session.as_bytes())));
        let request=|path: &str| rt.client.get(rt.url(&format!("/api/v1/application-domain/{binding}/{path}")))
            .header("host","team.example.test").header("cookie",format!("__Host-rcx-session={session}")).bearer_auth(&marker);
        let me=request("api/v1/auth/me").send().await.unwrap();
        assert_eq!(me.status(),200);
        assert_eq!(me.json::<Value>().await.unwrap()["id"],uid.to_string());
        assert_eq!(request("api/v1/apps/office/collections/notes").send().await.unwrap().status(),200);
        let mut tx=rt.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('office'))").execute(&mut *tx).await.unwrap();
        let pending=tokio::spawn(request("api/v1/apps/office/collections/notes").send());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!pending.is_finished());
        sqlx::query("UPDATE rootcx_system.app_installations SET active=false WHERE id=$1").bind(installed).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(pending.await.unwrap().unwrap().status(),404);
        assert_eq!(rt.get_json("/api/v1/auth/me").await.0,200);
        service.abort();
    });
}
