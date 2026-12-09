//! An installed application's alternate origin uses its identity provider's
//! revocable session. Native REST handlers still authorize each operation.
use crate::{
    auth::{identity, jwt, secure_tokens as tokens},
    routes::SharedRuntime,
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;

const PREFIX: &str = "/api/v1/application-domain/";
const FLOW: &str = "__Host-rcx-flow";
const SESSION: &str = "__Host-rcx-session";
type Failure = StatusCode;
type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone)]
struct Gateway {
    runtime: SharedRuntime,
    app_router: Router,
    installation_locks: sqlx::PgPool,
    http: reqwest::Client,
    issuer: Url,
    core: Url,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stamp {
    origin: String,
    login_path: String,
    audience: String,
    generation: Uuid,
    installation: Uuid,
    app: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    entry_params: BTreeMap<String, String>,
}

pub fn routes(runtime: SharedRuntime, app_router: Router) -> Router {
    let Some(issuer) = configured_origin("ROOTCX_OIDC_ISSUER") else {
        return Router::new();
    };
    let Some(core) = configured_origin("ROOTCX_PUBLIC_URL") else {
        return Router::new();
    };
    let Ok(http) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
    else {
        return Router::new();
    };
    // Keep lifecycle guards off the query pool used by the dispatched handler.
    let installation_locks = sqlx::postgres::PgPoolOptions::new()
        .max_connections(6)
        .acquire_timeout(Duration::from_secs(3))
        .connect_lazy_with((*runtime.pool().connect_options()).clone());
    let gateway = Gateway {
        runtime,
        app_router,
        installation_locks,
        http,
        issuer,
        core,
    };
    Router::new()
        .route(
            "/api/v1/application-domain-capability",
            get(|| async { Json(json!({"version":1})) }),
        )
        .route("/api/v1/application-domain/{id}/", any(dispatch))
        .route("/api/v1/application-domain/{id}/{*path}", any(dispatch))
        .with_state(gateway)
}
fn configured_origin(name: &str) -> Option<Url> {
    let u = Url::parse(&std::env::var(name).ok()?).ok()?;
    if u.host_str().is_none()
        || u.cannot_be_a_base()
        || u.path() != "/"
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
        || !(u.scheme() == "https"
            || (u.scheme() == "http" && matches!(u.host_str(), Some("localhost" | "127.0.0.1"))
                || u.scheme() == "http" && u.host_str()?.ends_with(".127.0.0.1.nip.io")))
    {
        return None;
    }
    Some(u)
}
fn cookie(req: &Request, name: &str) -> Option<String> {
    let mut values = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .filter(|(k, _)| *k == name);
    let value = values.next()?.1;
    (values.next().is_none() && value.len() <= 3000).then(|| value.to_owned())
}
fn set_cookie(response: &mut Response, name: &str, value: &str, ttl: u32) -> Result<()> {
    let value = HeaderValue::from_str(&format!(
        "{name}={value}; Path=/; Max-Age={ttl}; Secure; HttpOnly; SameSite=Lax"
    ))
    .map_err(|_| StatusCode::BAD_REQUEST)?;
    response.headers_mut().append(header::SET_COOKIE, value);
    Ok(())
}
fn redirect(u: &Url) -> Result<Response> {
    let location = HeaderValue::from_str(u.as_str()).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response())
}
fn clean_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains("//")
        && !path.contains(['%', '\\'])
        && path
            .split('/')
            .all(|segment| !matches!(segment, "." | ".."))
        && path.len() < 2048
}
fn allowed(path: &str, app: &str, m: &Method) -> bool {
    let read = *m == Method::GET || *m == Method::HEAD;
    if path.starts_with(&format!("/apps/{app}/")) {
        return read;
    }
    if matches!(
        path,
        "/api/v1/auth/me" | "/api/v1/auth/mode" | "/api/v1/permissions"
    ) {
        return read;
    }
    if let Some(tail) = path.strip_prefix(&format!("/api/v1/public/apps/{app}/")) {
        return read && (tail.starts_with("collections/") || tail.starts_with("files/"));
    }
    if integration_action(path) || federated_query(path) {
        return *m == Method::POST;
    }
    let app_path = format!("/api/v1/apps/{app}");
    if path == app_path {
        return read;
    }
    let Some(tail) = path.strip_prefix(&(app_path + "/")) else {
        return false;
    };
    let first = tail.split('/').next().unwrap_or("");
    match first {
        "collections" | "storage" | "integrations" | "agent" => true,
        "rpc" => tail == "rpc" && *m == Method::POST,
        "sources" | "conversations" | "icon" => read,
        "changes" => {
            read || (*m == Method::POST
                && (tail == "changes" || tail.ends_with("/retry-publication")))
        }
        _ => false,
    }
}
fn integration_action(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/integrations/") else {
        return false;
    };
    let segments: Vec<_> = rest.split('/').collect();
    matches!(segments.as_slice(), [integration, "actions", action] if !integration.is_empty() && !action.is_empty())
}
fn federated_query(path: &str) -> bool {
    path.strip_prefix("/api/v1/federated/")
        .and_then(|p| p.strip_suffix("/query"))
        .is_some_and(|identity| !identity.is_empty() && !identity.contains('/'))
}
#[derive(Clone)]
pub(crate) struct ApplicationScope(pub String);
async fn dispatch(State(g): State<Gateway>, req: Request) -> Response {
    let mut res = match run(&g, req).await {
        Ok(res) => res,
        Err(status) => status.into_response(),
    };
    let h = res.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    res
}
struct Binding<'a> {
    g: &'a Gateway,
    id: Uuid,
    origin: String,
}
impl Binding<'_> {
    async fn call(&self, op: &str, secret: &str, verifier: &str) -> Result<Stamp> {
        let target = self
            .g
            .issuer
            .join("/api/oidc/application-session")
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let audience = self.g.core.origin().ascii_serialization();
        let reply = self
            .g
            .http
            .post(target)
            .json(
                &json!({"binding":self.id,"origin":self.origin,"audience":audience,
            "operation":op,"secret":secret,"verifier":verifier}),
            )
            .send()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        match reply.status().as_u16() {
            200 => {}
            401 => return Err(StatusCode::UNAUTHORIZED),
            403 => return Err(StatusCode::FORBIDDEN),
            404 => return Err(StatusCode::NOT_FOUND),
            _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
        }
        let stamp: Stamp = reply
            .json()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if stamp.origin != self.origin
            || stamp.generation != self.id
            || stamp.audience != audience
            || crate::manifest::validate_new_ident(&stamp.app, "app").is_err()
        {
            return Err(StatusCode::NOT_FOUND);
        }
        Ok(stamp)
    }
}
fn issuer_path(issuer: &Url, path: &str) -> Result<Url> {
    let url = issuer
        .join(path)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !path.starts_with('/')
        || path.starts_with("//")
        || url.origin() != issuer.origin()
        || url.username() != ""
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(url)
}
async fn run(g: &Gateway, req: Request) -> Result<Response> {
    let (id, rest) = req
        .uri()
        .path()
        .strip_prefix(PREFIX)
        .and_then(|v| v.split_once('/'))
        .ok_or(StatusCode::NOT_FOUND)?;
    let id = Uuid::parse_str(id).map_err(|_| StatusCode::NOT_FOUND)?;
    let path = format!("/{rest}");
    if !clean_path(&path) || req.headers().contains_key("service-worker") {
        return Err(StatusCode::NOT_FOUND);
    }
    // Only the platform edge selects this audience. A request to the ordinary
    // tenant or issuer origin must never serve customer content in that origin.
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if host.contains(['/', '@', '#', '?', '\\', ',']) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let url = Url::parse(&format!("{}://{host}", g.core.scheme()))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let origin = url.origin().ascii_serialization();
    if url.origin() == g.core.origin() || url.origin() == g.issuer.origin() {
        return Err(StatusCode::NOT_FOUND);
    }
    let b = Binding { g, id, origin };
    let read = matches!(*req.method(), Method::GET | Method::HEAD);
    if !read
        && req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            != Some(&b.origin)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let query = req.uri().query().unwrap_or("").to_string();
    let mut target = Url::parse(&b.origin).map_err(|_| StatusCode::BAD_REQUEST)?;
    let session = cookie(&req, SESSION).filter(|v| tokens::is_well_formed(v));
    if read && path == "/_rootcx/finish" {
        let code = url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .ok_or(StatusCode::BAD_REQUEST)?;
        let flow = cookie(&req, FLOW).ok_or(StatusCode::UNAUTHORIZED)?;
        let (proof, dest) = flow.split_once('.').ok_or(StatusCode::UNAUTHORIZED)?;
        let stamp = b.call("redeem", &code, proof).await?;
        let secret = stamp
            .secret
            .filter(|v| tokens::is_well_formed(v))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let context = b.call("session", &secret, "").await?;
        let base = format!("/apps/{}/", stamp.app);
        let requested = B64
            .decode(dest)
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok())
            .unwrap_or_default();
        let mut next = target.join(&base).map_err(|_| StatusCode::BAD_REQUEST)?;
        if requested.starts_with(&base)
            && let Ok(u) = target.join(&requested)
            && u.origin() == target.origin()
            && clean_path(u.path())
        {
            next = u
        }
        let saved: Vec<(String, String)> = next
            .query_pairs()
            .filter(|(k, _)| {
                !matches!(
                    k.as_ref(),
                    "auth_nonce" | "access_token" | "refresh_token" | "expires_in"
                ) && !context.entry_params.contains_key(k.as_ref())
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        next.set_query(None);
        next.query_pairs_mut()
            .extend_pairs(saved)
            .extend_pairs(context.entry_params)
            .append_pair("auth_nonce", "app-session");
        let mut response = redirect(&next)?;
        set_cookie(&mut response, SESSION, &secret, 8 * 3600)?;
        set_cookie(&mut response, FLOW, "", 0)?;
        return Ok(response);
    }
    let mut authenticated = false;
    let stamp = if let Some(ref secret) = session {
        match b.call("session", secret, "").await {
            Ok(s) => {
                authenticated = true;
                s
            }
            Err(StatusCode::UNAUTHORIZED)
                if read && (path == "/" || path.starts_with("/apps/")) =>
            {
                b.call("binding", "", "").await?
            }
            Err(e) => return Err(e),
        }
    } else {
        b.call("binding", "", "").await?
    };
    let base = format!("/apps/{}/", stamp.app);
    if path == "/_rootcx/domain-health" && read {
        let _guard = lock_installation(g, &stamp).await?;
        return Ok((
            StatusCode::OK,
            [
                ("x-rootcx-domain", stamp.generation.to_string()),
                ("x-rootcx-installation", stamp.installation.to_string()),
            ],
        )
            .into_response());
    }
    let login = path == "/api/v1/auth/oidc/rootcx/authorize";
    if read && (path == "/" || login || (!authenticated && path.starts_with(&base))) {
        if authenticated && !login {
            target.set_path(&base);
            target
                .query_pairs_mut()
                .extend_pairs(stamp.entry_params)
                .append_pair("auth_nonce", "app-session");
            return redirect(&target);
        }
        let proof = tokens::generate();
        let mut destination = base;
        if path.starts_with(&destination) && path.len() + query.len() < 1500 {
            destination = path;
            if !query.is_empty() {
                destination.push('?');
                destination.push_str(&query)
            }
        }
        let mut entry = issuer_path(&g.issuer, &stamp.login_path)?;
        entry
            .query_pairs_mut()
            .append_pair("challenge", &B64.encode(tokens::hash(&proof)));
        let mut response = redirect(&entry)?;
        set_cookie(
            &mut response,
            FLOW,
            &format!("{proof}.{}", B64.encode(destination)),
            600,
        )?;
        return Ok(response);
    }
    if !authenticated {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let secret = session.ok_or(StatusCode::UNAUTHORIZED)?;
    let _guard = lock_installation(g, &stamp).await?;
    let subject = stamp.subject.as_deref().ok_or(StatusCode::UNAUTHORIZED)?;
    let (uid, email): (Uuid, String) = sqlx::query_as(
        "SELECT u.id, u.email FROM rootcx_system.users u
         JOIN rootcx_system.oidc_providers p ON p.id = u.oidc_provider
         WHERE p.id = 'rootcx' AND p.enabled AND rtrim(p.issuer_url, '/') = $2 AND u.oidc_sub = $1",
    )
    .bind(subject)
    .bind(g.issuer.origin().ascii_serialization())
    .fetch_optional(g.runtime.pool())
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .ok_or(StatusCode::UNAUTHORIZED)?;
    if !identity::principal_enabled(g.runtime.pool(), uid).await {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let marker = format!("app-session.{}", B64.encode(tokens::hash(&secret)));
    if req.method() == Method::POST
        && matches!(
            path.as_str(),
            "/api/v1/auth/nonce-exchange" | "/api/v1/auth/refresh" | "/api/v1/auth/logout"
        )
    {
        let payload: Value = serde_json::from_slice(
            &to_bytes(req.into_body(), 4096)
                .await
                .map_err(|_| StatusCode::BAD_REQUEST)?,
        )
        .map_err(|_| StatusCode::BAD_REQUEST)?;
        if path.ends_with("nonce-exchange") {
            if payload["nonce"] != "app-session" {
                return Err(StatusCode::UNAUTHORIZED);
            }
        } else if payload["refreshToken"].as_str() != Some(marker.as_str()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if path.ends_with("logout") {
            b.call("logout", &secret, "").await?;
            let mut response = Json(json!({"message":"logged out"})).into_response();
            set_cookie(&mut response, SESSION, "", 0)?;
            return Ok(response);
        }
        return Ok(
            Json(json!({"accessToken":marker,"refreshToken":marker,"expiresIn":300}))
                .into_response(),
        );
    }
    let list = path == "/api/v1/apps" && read;
    if !list && !allowed(&path, &stamp.app, req.method()) {
        return Err(StatusCode::NOT_FOUND);
    }
    if path.starts_with("/api/") && path != "/api/v1/auth/mode" {
        let actual = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if actual != Some(&marker) {
            return Err(StatusCode::UNAUTHORIZED);
        }
    }
    let access = jwt::encode_access(g.runtime.auth_config(), uid, &email)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (parts, body) = req.into_parts();
    let scoped_integration = integration_action(&path);
    let scoped_federation = federated_query(&path);
    let uri = if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    };
    let mut inner = Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.uri_mut() = uri.parse::<Uri>().map_err(|_| StatusCode::BAD_REQUEST)?;
    copy_request_headers(&parts.headers, inner.headers_mut());
    if scoped_federation {
        inner
            .extensions_mut()
            .insert(ApplicationScope(stamp.app.clone()));
    }
    if scoped_integration {
        // Credential resolution uses the verified app binding, just like a native app-scoped call.
        inner.headers_mut().insert(
            "x-app-id",
            HeaderValue::from_str(&stamp.app).map_err(|_| StatusCode::NOT_FOUND)?,
        );
    }
    inner.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {access}"))
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    );
    let mut response = g
        .app_router
        .clone()
        .oneshot(inner)
        .await
        .unwrap_or_else(|never| match never {});
    if list && response.status().is_success() {
        let mut apps: Vec<Value> = serde_json::from_slice(
            &to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        )
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        apps.retain(|a| a["id"] == stamp.app);
        response = Json(apps).into_response();
    }
    response.headers_mut().remove(header::SET_COOKIE);
    response
        .headers_mut()
        .remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "frame-ancestors 'self'; base-uri 'self'; object-src 'none'; worker-src 'self' blob:",
        ),
    );
    Ok(response)
}
async fn lock_installation(
    g: &Gateway,
    stamp: &Stamp,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut guard = g
        .installation_locks
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // The exclusive install/uninstall lock is also keyed by hashtext(app_id).
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *guard)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtext($1))")
        .bind(&stamp.app)
        .execute(&mut *guard)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM rootcx_system.app_installations WHERE app_id=$1 AND id=$2 AND active)")
        .bind(&stamp.app).bind(stamp.installation).fetch_one(&mut *guard).await.map_err(|_|StatusCode::SERVICE_UNAVAILABLE)?;
    if active {
        Ok(guard)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
fn copy_request_headers(source: &HeaderMap, dest: &mut HeaderMap) {
    for name in [
        "accept",
        "content-type",
        "range",
        "content-range",
        "if-match",
        "upload-offset",
        "x-upload-offset",
    ] {
        if let Some(value) = source.get(name) {
            dest.insert(name, value.clone());
        }
    }
}
