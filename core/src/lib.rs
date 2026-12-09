mod api_error;
mod application_domain;
mod builder;
pub mod app_migrations;
pub mod auth;
mod crons;
mod data_types;
mod error;
pub mod extensions;
pub mod governance;
mod ipc;
mod agent_harness;
mod jobs;
mod manifest;
pub mod mcp;
mod mcp_tools;
mod mcp_files;
mod mcp_server;
mod principal;
mod platform_frontend;
mod routes;
mod rules;
mod scheduler;
mod schema;
pub mod schema_sync;
mod secrets;
mod seed;
pub mod server;
pub mod tools;
mod tool_executor;
pub mod webhooks;
pub mod worker;
mod worker_manager;
mod worker_sandbox;

pub use error::RuntimeError;
/// Worker IPC wire types exposed for the governance contract suite (Category 4):
/// the worker is never handed a token (`RpcCaller`) nor a DB URL (`Discover`).
pub use ipc::{OutboundMessage, RpcCaller};

use std::path::PathBuf;
use std::sync::Arc;

use auth::AuthConfig;
use extensions::{RuntimeExtension, builtin_extensions};
use rootcx_types::{OsStatus, PostgresStatus, RuntimeStatus, ServiceState};
use mcp::McpManager;
use scheduler::SchedulerHandle;
use secrets::SecretManager;
use sqlx::PgPool;
use tools::ToolRegistry;
use tracing::info;
use extensions::agents::approvals::PendingApprovals;
use worker_manager::WorkerManager;

const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Max connections in the shared pool (HTTP, agents, app SQL, held-open app
/// transactions). The TX-session cap (`sql_proxy::TX_MAX_CONCURRENT`) is held
/// strictly below this — enforced by a compile-time assert there — so held-open
/// transactions can never starve the auto-commit / HTTP / agent paths. Well
/// under PG server `max_connections` (50).
pub(crate) const POOL_MAX_CONNECTIONS: u32 = 20;

pub struct Runtime {
    database_url: String,
    extensions: Vec<Box<dyn RuntimeExtension>>,
    auth_config: Arc<auth::AuthConfig>,
    tool_registry: Arc<ToolRegistry>,
    mcp_manager: Arc<McpManager>,
    pending_approvals: PendingApprovals,
    resources_dir: PathBuf,
    data_dir: PathBuf,
    bun_bin: PathBuf,
    /// Overrides the cap derived from the pod's memory limit. Set by tests and
    /// by `ROOTCX_MAX_WORKERS`; `None` means derive it.
    max_workers: Option<usize>,
    assistant_dir: Option<PathBuf>,
}

impl Runtime {
    /// Use a local assistant bundle instead of downloading the release at boot.
    /// Also allows integration tests to use a deterministic, offline worker.
    pub fn with_assistant_dir(mut self, path: PathBuf) -> Self {
        self.assistant_dir = Some(path);
        self
    }

    /// Cap the worker pool explicitly instead of deriving it from the pod's
    /// memory limit. Exists so the cap's behaviour at the limit is testable
    /// without a 512 MiB container.
    pub fn with_max_workers(mut self, max: usize) -> Self {
        self.max_workers = Some(max);
        self
    }

    pub fn new(database_url: String, data_dir: PathBuf, resources_dir: PathBuf, bun_bin: PathBuf) -> Self {
        let auth_config = AuthConfig::load(&data_dir).expect("failed to load auth config");

        let extensions = builtin_extensions(Arc::clone(&auth_config));

        let tool_registry = Arc::new(ToolRegistry::default());
        tool_registry.register(tools::query_data::QueryDataTool);
        tool_registry.register(tools::mutate_data::MutateDataTool);
        tool_registry.register(tools::list_apps::ListAppsTool);
        tool_registry.register(tools::delete_app::DeleteAppTool);
        tool_registry.register(tools::delete_app::AppDeletionStatusTool);
        tool_registry.register(tools::describe_app::DescribeAppTool);
        tool_registry.register(tools::list_integrations::ListIntegrationsTool);
        tool_registry.register(tools::call_integration::CallIntegrationTool);
        tool_registry.register(tools::http_request::HttpRequestTool);
        tool_registry.register(tools::invoke_agent::InvokeAgentTool);
        tool_registry.register(tools::list_actions::ListActionsTool);
        tool_registry.register(tools::call_action::CallActionTool);
        tool_registry.register(tools::reply_file::ReplyFileTool);
        tool_registry.register(tools::reply_now::ReplyNowTool);
        if tools::execute_sandbox::available() { tool_registry.register(tools::execute_sandbox::ExecuteSandboxTool); }

        let mcp_manager = Arc::new(McpManager::new(Arc::clone(&tool_registry), bun_bin.clone()));

        Self {
            database_url,
            extensions,
            auth_config,
            tool_registry,
            mcp_manager,
            pending_approvals: PendingApprovals::new(),
            resources_dir,
            data_dir,
            bun_bin,
            max_workers: None,
            assistant_dir: None,
        }
    }

    pub async fn boot(self, api_port: u16) -> Result<ReadyRuntime, RuntimeError> {
        info!("runtime boot sequence starting");

        // Explicit pool sizing: the sqlx default (10 conns, 30s acquire) is too
        // small and too patient for a governed runtime where HTTP, agents, and
        // app SQL (incl. held-open transactions, capped below by the TX
        // semaphore) all share this pool. A 10s acquire fails fast instead of
        // hanging callers. See POOL_MAX_CONNECTIONS.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(POOL_MAX_CONNECTIONS)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .after_connect(|connection, _| Box::pin(async move {
                // Core renders literal-only defaults and generated policy SQL.
                // Never inherit a legacy database setting that treats backslashes
                // as escapes inside the standard string literals we quote.
                // Apply this to every connection, including schema reconciliation.
                sqlx::query("SET standard_conforming_strings = on")
                    .execute(connection).await?;
                Ok(())
            }))
            .connect(&self.database_url)
            .await
            .map_err(RuntimeError::Database)?;

        // Child environments are explicit. Hosted workers additionally use OS
        // isolation; mutating the process environment here is not thread-safe.

        schema::bootstrap(&pool).await?;

        // Migrations can add foreign keys to the auth table, but the auth
        // extension must still run after migrations so legacy username-based
        // schemas can be transformed by their versioned migration first.
        crate::extensions::auth::bootstrap_users_table(&pool).await?;
        sqlx::migrate!("./migrations").run(&pool).await.map_err(|e| RuntimeError::Schema(e.into()))?;

        let secret_manager = Arc::new(SecretManager::new(&self.data_dir)?);

        for ext in &self.extensions {
            ext.bootstrap(&pool).await?;
        }
        crons::add_deferred_constraints(&pool).await?;

        // Backfill delegations for pre-existing triggers (runs after extensions
        // have added the created_by columns to hooks/webhooks/crons tables).
        crate::governance::delegation::migrate_existing_triggers(&pool).await?;

        extensions::oidc::seed_from_env(&pool, &secret_manager).await?;

        let apps_dir = self.data_dir.join("apps");
        std::fs::create_dir_all(&apps_dir).map_err(|e| RuntimeError::Worker(format!("create apps dir: {e}")))?;

        let isolated_workers = worker_sandbox::enabled()?;
        #[cfg(unix)]
        let worker_storage_listener = if isolated_workers {
            Some(worker_sandbox::storage_listener().await.map_err(|e| RuntimeError::Worker(format!("worker storage: {e}")))?)
        } else { None };
        let runtime_url = format!("http://127.0.0.1:{api_port}");
        let upload_nonces = Arc::new(std::sync::Mutex::new(extensions::storage::nonce::NonceStore::default()));
        let wm = Arc::new(WorkerManager::new(
            apps_dir, runtime_url.clone(), self.bun_bin.clone(), pool.clone(),
            Arc::clone(&self.tool_registry), self.pending_approvals.clone(),
            Arc::clone(&secret_manager), Arc::clone(&upload_nonces),
            self.max_workers,
        ));
        wm.init_self_ref();
        wm.spawn_reaper();

        seed::seed_assistant(
            &pool, &self.data_dir, &self.bun_bin, &wm, &secret_manager,
            self.assistant_dir.as_deref(),
        ).await?;
        let workflow_events = extensions::workflows::events::WorkflowEvents::default();
        let scheduler = scheduler::spawn_scheduler(pool.clone(), Arc::clone(&wm), Arc::clone(&self.tool_registry), workflow_events.clone());
        extensions::storage::spawn_upload_cleanup(pool.clone(), scheduler.cancel.clone());

        extensions::integrations::catalog::upgrade_bundled(
            &pool, &self.resources_dir, &self.data_dir.join("apps"), &self.extensions, &secret_manager,
        ).await;
        wm.start_deployed_apps(&pool, &secret_manager).await;

        self.tool_registry.sync_to_db(&pool).await;
        extensions::mcp::start_registered_servers(&pool, &secret_manager, &self.mcp_manager).await;

        info!("runtime boot complete");
        Ok(ReadyRuntime {
            pool,
            extensions: self.extensions,
            auth_config: self.auth_config,
            secret_manager,
            worker_manager: wm,
            tool_registry: self.tool_registry,
            mcp_manager: self.mcp_manager,
            pending_approvals: self.pending_approvals,
            scheduler,
            workflow_events,
            upload_nonces,
            #[cfg(unix)]
            worker_storage_listener: std::sync::Mutex::new(worker_storage_listener),
            runtime_url,
            resources_dir: self.resources_dir,
            data_dir: self.data_dir,
            bun_bin: self.bun_bin,
        })
    }
}

/// Nothing mutates after boot — shared via Arc, no Mutex.
pub struct ReadyRuntime {
    pool: PgPool,
    extensions: Vec<Box<dyn RuntimeExtension>>,
    auth_config: Arc<auth::AuthConfig>,
    secret_manager: Arc<SecretManager>,
    worker_manager: Arc<WorkerManager>,
    tool_registry: Arc<ToolRegistry>,
    mcp_manager: Arc<McpManager>,
    pending_approvals: PendingApprovals,
    scheduler: SchedulerHandle,
    workflow_events: extensions::workflows::events::WorkflowEvents,
    upload_nonces: Arc<std::sync::Mutex<extensions::storage::nonce::NonceStore>>,
    #[cfg(unix)]
    worker_storage_listener: std::sync::Mutex<Option<tokio::net::UnixListener>>,
    runtime_url: String,
    resources_dir: PathBuf,
    data_dir: PathBuf,
    bun_bin: PathBuf,
}

/// How long in-flight work may take to finish during shutdown. Sized under
/// Kubernetes' default 30s `terminationGracePeriodSeconds`, so the drain
/// completes before the kubelet escalates to SIGKILL.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

impl ReadyRuntime {
    /// Ordered so nothing new starts while what is running finishes: the
    /// scheduler stops taking messages off the queue FIRST, then workers are
    /// given a grace period to complete and archive what they already hold, and
    /// only then does the pool close under them. Stopping workers first (the old
    /// order) killed jobs the scheduler was still handing out.
    pub async fn shutdown(&self) {
        info!("runtime shutting down");
        self.scheduler.cancel.cancel();
        self.mcp_manager.stop_all().await;
        self.worker_manager.stop_all(SHUTDOWN_GRACE).await;
        self.pool.close().await;
        info!("runtime shutdown complete");
    }

    pub fn status(&self) -> OsStatus {
        OsStatus {
            runtime: RuntimeStatus {
                version: RUNTIME_VERSION.to_string(),
                state: ServiceState::Online,
            },
            postgres: PostgresStatus {
                state: ServiceState::Online,
                port: None,
                data_dir: None,
            },
        }
    }

    pub fn auth_config(&self) -> &Arc<auth::AuthConfig> { &self.auth_config }
    pub fn pool(&self) -> &PgPool { &self.pool }
    pub(crate) fn shutdown_token(&self) -> &tokio_util::sync::CancellationToken { &self.scheduler.cancel }
    pub fn workflow_events(&self) -> &extensions::workflows::events::WorkflowEvents { &self.workflow_events }
    /// Nudge the scheduler to poll now instead of waiting for the next tick.
    pub fn wake_scheduler(&self) { self.scheduler.wake.notify_one(); }
    pub fn extensions(&self) -> &[Box<dyn RuntimeExtension>] { &self.extensions }
    pub fn secret_manager(&self) -> &Arc<SecretManager> { &self.secret_manager }
    pub fn worker_manager(&self) -> &Arc<WorkerManager> { &self.worker_manager }
    pub fn tool_registry(&self) -> &Arc<ToolRegistry> { &self.tool_registry }
    pub fn mcp_manager(&self) -> &Arc<McpManager> { &self.mcp_manager }
    pub fn pending_approvals(&self) -> &PendingApprovals { &self.pending_approvals }
    pub fn scheduler_wake(&self) -> &Arc<tokio::sync::Notify> { &self.scheduler.wake }

    /// `(seconds_stalled, restart_count, free_dispatch_slots)` for the job
    /// scheduler. A stalled scheduler means no job, cron or workflow is running,
    /// which is invisible from every other signal the pod emits.
    pub fn scheduler_health(&self) -> (Option<u64>, u64, usize) {
        (self.scheduler.stalled_for(), self.scheduler.restarts(), self.scheduler.free_slots())
    }

    /// `(live_workers, cap)` for the worker pool.
    pub async fn worker_pool_usage(&self) -> (usize, usize) {
        self.worker_manager.pool_usage().await
    }

    pub fn bun_bin(&self) -> &std::path::Path { &self.bun_bin }
    pub fn resources_dir(&self) -> &std::path::Path { &self.resources_dir }
    pub fn data_dir(&self) -> &std::path::Path { &self.data_dir }
    pub fn upload_nonces(&self) -> &Arc<std::sync::Mutex<extensions::storage::nonce::NonceStore>> { &self.upload_nonces }
    pub fn runtime_url(&self) -> &str { &self.runtime_url }
}
