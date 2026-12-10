//! A real Core, in process, on a throwaway Postgres.

use std::net::TcpListener;
use std::sync::Arc;

use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::{ContainerAsync, GenericImage, ImageExt, runners::AsyncRunner};

pub struct TestCore {
    pub base_url: String,
    pub rt: Arc<rootcx_core::ReadyRuntime>,
    _container: ContainerAsync<GenericImage>,
    _tmp: tempfile::TempDir,
}

pub async fn boot_core() -> TestCore {
    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let core_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../core");
    let resources = rootcx_platform::dirs::resources_dir(core_manifest.to_str().unwrap())
        .expect("core/resources not found -- run `make deps` first");
    let bun_bin = rootcx_platform::bin::binary_path(&resources, "bun");
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();

    let container = GenericImage::new("ghcr.io/rootcx/postgresql", "16-pgmq-cron")
        .with_exposed_port(5432_u16.tcp())
        .with_wait_for(WaitFor::message_on_stderr("database system is ready to accept connections"))
        .with_entrypoint("/pg-entrypoint.sh")
        .with_user("root")
        .with_env_var("POSTGRES_USER", "rootcx")
        .with_env_var("POSTGRES_PASSWORD", "rootcx")
        .with_env_var("POSTGRES_DB", "rootcx")
        .with_env_var("PGDATA", "/tmp/pgdata")
        .start().await.expect("failed to start postgres");

    let pg_port = container.get_host_port_ipv4(5432).await.unwrap();
    let db_url = format!("postgresql://rootcx:rootcx@127.0.0.1:{pg_port}/rootcx");

    let rt = Arc::new(
        rootcx_core::Runtime::new(db_url, data_dir, resources, bun_bin)
            .boot(port).await.expect("boot failed")
    );
    let rt2 = Arc::clone(&rt);
    tokio::spawn(async move { rootcx_core::server::serve(rt2, port).await.ok(); });

    let base_url = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    for _ in 0..100 {
        if http.get(format!("{base_url}/health")).send().await.is_ok() { break; }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    TestCore { base_url, rt, _container: container, _tmp: tmp }
}

impl TestCore {
    /// An access token for a new user, optionally a Core admin.
    pub async fn token(&self, email: &str, admin: bool) -> String {
        let pool = self.rt.pool();
        let id: sqlx::types::Uuid = sqlx::query_scalar("INSERT INTO rootcx_system.users (email) VALUES ($1) RETURNING id")
            .bind(email).fetch_one(pool).await.unwrap();
        if admin {
            sqlx::query("INSERT INTO rootcx_system.rbac_assignments (user_id, role) VALUES ($1, 'admin')")
                .bind(id).execute(pool).await.unwrap();
        }
        rootcx_core::auth::jwt::encode_access(self.rt.auth_config(), id, email).unwrap()
    }
}
