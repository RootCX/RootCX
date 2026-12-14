//! A remote can submit one immutable candidate. Only the publication pipeline moves main.
use super::*;
use axum::extract::Query;
use std::path::Path as Directory;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Scope {
    installation_id: Uuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Submission {
    request_id: Uuid,
    installation_id: Uuid,
    expected_head: String,
    tree: String,
    files: Files,
}

fn oid(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) async fn tree(root: &Directory, sha: &str) -> Result<String, ApiError> {
    if !oid(sha) {
        return Err(ApiError::BadRequest("invalid revision".into()));
    }
    let bytes = files::git(root, &["rev-parse", "--verify", &format!("{sha}^{{tree}}")]).await?;
    let tree = String::from_utf8_lossy(&bytes).trim().to_owned();
    if !oid(&tree) {
        return Err(ApiError::Internal("invalid source tree".into()));
    }
    Ok(tree)
}

async fn project(rt: &SharedRuntime, app: &str) -> Result<(Uuid, String), ApiError> {
    sqlx::query_as(
        "SELECT i.id,p.head_commit FROM rootcx_system.source_projects p
        JOIN rootcx_system.app_installations i ON i.app_id=p.app_id AND i.active WHERE p.app_id=$1",
    )
    .bind(app)
    .fetch_optional(rt.pool())
    .await?
    .ok_or_else(|| ApiError::NotFound("application sources unavailable".into()))
}

async fn compiler() -> Result<pipeline::Runner, ApiError> {
    let runner = pipeline::Runner::configured()?;
    let available = pipeline::http_client(std::time::Duration::from_secs(5))?
        .head(format!("{}/compile", runner.url.trim_end_matches('/')))
        .bearer_auth(&runner.token)
        .send()
        .await
        .is_ok_and(|response| response.status() == reqwest::StatusCode::NO_CONTENT);
    if !available {
        return Err(ApiError::Unavailable(
            "exact revision compiler unavailable".into(),
        ));
    }
    Ok(runner)
}

pub(super) async fn current(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path(app): Path<String>,
) -> Result<Json<Value>, ApiError> {
    authorize(&rt, &identity, &app).await?;
    compiler().await?;
    let (installation, sha) = project(&rt, &app).await?;
    let tree = tree(&rt.data_dir().join("sources").join(app), &sha).await?;
    Ok(Json(
        json!({"version":1,"installationId":installation,"publication":"immediate","head":{"sha":sha,"tree":tree}}),
    ))
}

pub(super) async fn revision(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path((app, sha)): Path<(String, String)>,
    Query(scope): Query<Scope>,
) -> Result<Json<Value>, ApiError> {
    authorize(&rt, &identity, &app).await?;
    let _guard = crate::governance::cross_app::lock_app_lifecycle(rt.pool(), &app).await?;
    let (installation, head) = project(&rt, &app).await?;
    if installation != scope.installation_id || !oid(&sha) {
        return Err(ApiError::NotFound("revision unavailable".into()));
    }
    let root = rt.data_dir().join("sources").join(&app);
    if head != sha {
        let admitted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM rootcx_system.source_runs
            WHERE app_id=$1 AND status='succeeded' AND (commit_id=$2 OR base_commit=$2))",
        )
        .bind(&app)
        .bind(&sha)
        .fetch_one(rt.pool())
        .await?;
        if !admitted {
            return Err(ApiError::NotFound("revision unavailable".into()));
        }
        files::git(&root, &["merge-base", "--is-ancestor", &sha, &head]).await?;
    }
    let tree = tree(&root, &sha).await?;
    let files = files::snapshot(&root, &sha).await?;
    Ok(Json(
        json!({"installationId":installation,"sha":sha,"tree":tree,"files":files}),
    ))
}

#[derive(sqlx::FromRow)]
struct Receipt {
    id: Uuid,
    request_id: Uuid,
    external_installation: Uuid,
    external_tree: String,
    base_commit: String,
    commit_id: String,
    status: String,
    error_code: Option<String>,
}

impl Receipt {
    fn response(self) -> Json<Value> {
        let status = match self.status.as_str() {
            "coding" => "building",
            "interrupted" => "busy",
            "failed" if self.error_code.as_deref() == Some("STALE_BASE") => "stale",
            "failed"
                if matches!(
                    self.error_code.as_deref(),
                    Some("BUILDER_BUSY" | "BUILDER_UNAVAILABLE")
                ) =>
            {
                "busy"
            }
            other => other,
        };
        let mut result = json!({"id":self.id,"requestId":self.request_id,"installationId":self.external_installation,"status":status});
        if status == "succeeded" {
            result["head"] = json!({"sha":self.commit_id,"tree":self.external_tree});
        }
        Json(result)
    }
}

async fn receipt(
    rt: &SharedRuntime,
    app: &str,
    user: Uuid,
    request: Uuid,
) -> Result<Option<Receipt>, ApiError> {
    Ok(sqlx::query_as("SELECT r.id,request_id,external_installation,external_tree,base_commit,commit_id,status,error_code
        FROM rootcx_system.source_runs r JOIN rootcx_system.app_installations i
        ON i.id=r.external_installation AND i.app_id=r.app_id AND i.active
        WHERE r.app_id=$1 AND r.requested_by=$2 AND r.request_id=$3")
        .bind(app).bind(user).bind(request).fetch_optional(rt.pool()).await?)
}

pub(super) async fn status(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path((app, request)): Path<(String, Uuid)>,
) -> Result<Json<Value>, ApiError> {
    authorize(&rt, &identity, &app).await?;
    receipt(&rt, &app, identity.user_id, request)
        .await?
        .map(Receipt::response)
        .ok_or_else(|| ApiError::NotFound("source change not found".into()))
}

pub(super) async fn submit(
    identity: Identity,
    State(rt): State<SharedRuntime>,
    Path(app): Path<String>,
    Json(input): Json<Submission>,
) -> Result<Json<Value>, ApiError> {
    authorize(&rt, &identity, &app).await?;
    let request = input.request_id;
    let user = identity.user_id;
    let installation = input.installation_id;
    let outcome = |status: &str| {
        Json(json!({"requestId":request,"installationId":installation,"status":status}))
    };
    if !oid(&input.expected_head) || !oid(&input.tree) {
        return Ok(outcome("rejected"));
    }
    let root = rt.data_dir().join("sources").join(&app);
    let _guard = crate::governance::cross_app::lock_app_lifecycle(rt.pool(), &app).await?;
    crate::governance::app_deletion::ensure_available(rt.pool(), &app).await?;
    let (active, head) = project(&rt, &app).await?;
    if active != installation {
        return Err(ApiError::Forbidden("installation changed".into()));
    }
    if let Some(old) = receipt(&rt, &app, user, request).await? {
        if old.base_commit != input.expected_head
            || old.external_tree != input.tree
            || files::snapshot(&root, &old.commit_id).await? != input.files
        {
            return Err(ApiError::Conflict("request id already used".into()));
        }
        return Ok(old.response());
    }
    if head != input.expected_head {
        return Ok(outcome("stale"));
    }
    if files::manifest(&input.files, &app).is_err() {
        return Ok(outcome("rejected"));
    }
    // Pending scripts must fail before manifest installation, including during recovery.
    let pending = input
        .files
        .keys()
        .filter_map(|path| path.strip_prefix("backend/migrations/"))
        .filter(|name| !name.contains('/') && name.to_ascii_lowercase().ends_with(".sql"))
        .map(str::to_owned)
        .collect();
    if crate::app_migrations::check_pending(rt.pool(), &app, pending)
        .await
        .is_err()
    {
        return Ok(outcome("rejected"));
    }
    let runner = compiler().await?;
    let id = Uuid::new_v4();
    // Prepare outside the global admission lock. An unreferenced object can be garbage collected.
    let candidate = pipeline::stage(&root, id, &head, &input.files).await?;
    if tree(&root, &candidate).await? != input.tree
        || files::snapshot(&root, &candidate).await? != input.files
    {
        return Ok(outcome("rejected"));
    }
    let mut tx = rt.pool().begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(73423)")
        .execute(&mut *tx)
        .await?;
    let current: String = sqlx::query_scalar(
        "SELECT head_commit FROM rootcx_system.source_projects WHERE app_id=$1 FOR UPDATE",
    )
    .bind(&app)
    .fetch_one(&mut *tx)
    .await?;
    if current != head {
        return Ok(outcome("stale"));
    }
    let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM rootcx_system.source_runs WHERE
        (app_id=$1 AND status IN ('queued','coding','publishing','needs_recovery'))
        OR (app_id=$1 AND requested_by=$2 AND request_id=$3))
        OR (SELECT count(*) FROM rootcx_system.source_runs WHERE status IN ('queued','coding','publishing'))>=32")
        .bind(&app).bind(user).bind(request).fetch_one(&mut *tx).await?;
    if blocked {
        return Ok(outcome("busy"));
    }
    files::git(
        &root,
        &["update-ref", &format!("refs/changes/{id}"), &candidate],
    )
    .await?;
    sqlx::query("INSERT INTO rootcx_system.source_runs
        (id,app_id,requested_by,request_id,base_commit,prompt,status,commit_id,external_installation,external_tree)
        VALUES($1,$2,$3,$4,$5,'','queued',$6,$7,$8)")
        .bind(id).bind(&app).bind(user).bind(request).bind(&head).bind(candidate).bind(installation).bind(&input.tree)
        .execute(&mut *tx).await?;
    tx.commit().await?;
    tokio::spawn(pipeline::execute(
        rt,
        runner,
        id,
        app,
        user,
        head,
        String::new(),
    ));
    Ok(outcome("queued"))
}

pub(super) async fn verify_publication(
    rt: &SharedRuntime,
    id: Uuid,
    app: &str,
    base: &str,
    commit: &str,
) -> Result<(), ApiError> {
    let external:Option<(Uuid,String)>=sqlx::query_as("SELECT external_installation,external_tree FROM rootcx_system.source_runs WHERE id=$1 AND external_installation IS NOT NULL")
        .bind(id).fetch_optional(rt.pool()).await?;
    if let Some((installation, expected)) = external {
        let (active, head) = project(rt, app).await?;
        if installation != active
            || head != base
            || tree(&rt.data_dir().join("sources").join(app), commit).await? != expected
        {
            return Err(ApiError::Conflict(
                "source installation or revision changed".into(),
            ));
        }
    }
    Ok(())
}
