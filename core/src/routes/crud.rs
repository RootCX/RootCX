use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use uuid::Uuid;

use super::{SharedRuntime, parse_uuid, pool};
use crate::api_error::ApiError;
use crate::auth::identity::Identity;
use crate::data_types::{FieldType, FieldTypes, bind_typed, json_value_to_string, row_json};
use crate::governance::enforcement::{self, ContextState};
use crate::manifest::{
    entity_exists, entity_identity, field_type_map, find_entities_by_identity, is_system_field,
    quote_ident,
};

/// RLS context for a direct HTTP user call: the user is the responsible party,
/// not delegated — `check_access` resolves their permissions from the DB. The
/// 9 former `check_app_perm` gates are gone; Postgres RLS is the sole arbiter.
fn http_context(identity: &Identity) -> ContextState {
    ContextState {
        user_id: Some(identity.user_id),
        is_delegated: false,
        effective_perms: vec![],
        connection_id: None,
        audit_actor_id: Some(identity.user_id),
        audit_delegator_id: None,
        public_execution: None,
            approved_action: None,
    }
}

/// Open an RLS-governed transaction for a direct HTTP user request.
async fn http_tx<'a>(
    pool: &'a PgPool,
    app_id: &str,
    identity: &Identity,
) -> Result<sqlx::Transaction<'a, sqlx::Postgres>, ApiError> {
    let (actor, delegator) = identity.actor_pair();
    Ok(enforcement::DataAccess::human(
        app_id,
        &http_context(identity),
        "api",
        enforcement::TIMEOUT_INTERACTIVE_MS,
    )
    .audited(enforcement::Audit { actor, delegator })
    .begin(pool)
    .await?)
}

pub(crate) const MAX_BULK_SIZE: usize = 1000;
const PG_PARAM_LIMIT: usize = 65535;

pub(crate) fn validate_app_id(app_id: &str) -> Result<(), ApiError> {
    if matches!(
        app_id,
        "rootcx_system" | "pg_catalog" | "information_schema"
    ) || app_id.starts_with("pg_")
    {
        return Err(ApiError::Forbidden(format!(
            "access to schema '{app_id}' is blocked"
        )));
    }
    Ok(())
}

async fn ensure_entity(pool: &PgPool, app_id: &str, entity: &str) -> Result<(), ApiError> {
    if !entity_exists(pool, app_id, entity).await? {
        return Err(ApiError::NotFound(format!(
            "entity '{entity}' not found in app '{app_id}'"
        )));
    }
    Ok(())
}

pub(crate) fn table(app_id: &str, entity: &str) -> String {
    format!("{}.{}", quote_ident(app_id), quote_ident(entity))
}

fn require_object(body: &JsonValue) -> Result<&serde_json::Map<String, JsonValue>, ApiError> {
    let obj = body
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("body must be a JSON object".into()))?;
    if obj.is_empty() {
        return Err(ApiError::BadRequest("body must not be empty".into()));
    }
    Ok(obj)
}

const RESERVED_PARAMS: &[&str] = &["limit", "offset", "sort", "order", "linked"];

pub(crate) fn filter_writable_fields(
    obj: &serde_json::Map<String, JsonValue>,
) -> Vec<(&str, &JsonValue)> {
    obj.iter()
        .filter(|(k, _)| !is_system_field(k.as_str()))
        .map(|(k, v)| (k.as_str(), v))
        .collect()
}

fn pg_cast_suffix(field_type: Option<&FieldType>) -> &'static str {
    field_type.map(FieldType::parameter_cast).unwrap_or("")
}

fn is_jsonb_type(field_type: Option<&FieldType>) -> bool {
    field_type.is_some_and(FieldType::is_json)
}

fn filter_bind_value(
    value: &JsonValue,
    field_type: Option<&FieldType>,
) -> Result<String, ApiError> {
    if field_type.is_some_and(FieldType::is_decimal) && !value.is_string() {
        return Err(ApiError::BadRequest(
            "decimal filter values must be JSON strings".into(),
        ));
    }
    Ok(json_value_to_string(value))
}

/// Unknown and sensitive sort keys both fall back to `created_at`: ordering by
/// a hidden field would rank rows by the value it hides.
pub(crate) fn validate_sort_field(field: Option<&String>, types: &FieldTypes) -> String {
    match field {
        Some(f) if types.get(f.as_str()).is_some_and(|f| !f.sensitive) => quote_ident(f),
        _ => "\"created_at\"".to_string(),
    }
}

pub(crate) fn validate_order(s: Option<&String>) -> &'static str {
    match s.map(String::as_str) {
        Some("asc" | "ASC") => "ASC",
        _ => "DESC",
    }
}

pub(crate) fn build_where_clause(
    clause: &JsonValue,
    types: &FieldTypes,
    binds: &mut Vec<String>,
    idx: &mut usize,
) -> Result<String, ApiError> {
    let obj = clause
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("where clause must be a JSON object".into()))?;

    let mut parts: Vec<String> = Vec::new();

    for (key, val) in obj {
        match key.as_str() {
            "$and" | "$or" => parts.push(build_logical(key, val, types, binds, idx)?),
            "$not" => {
                let sub = build_where_clause(val, types, binds, idx)?;
                parts.push(format!("NOT ({sub})"));
            }
            field => parts.push(build_field_condition(field, val, types, binds, idx)?),
        }
    }

    if parts.is_empty() {
        Ok("TRUE".into())
    } else {
        Ok(parts.join(" AND "))
    }
}

fn build_logical(
    op: &str,
    val: &JsonValue,
    types: &FieldTypes,
    binds: &mut Vec<String>,
    idx: &mut usize,
) -> Result<String, ApiError> {
    let sep = if op == "$and" { " AND " } else { " OR " };
    let arr = val
        .as_array()
        .ok_or_else(|| ApiError::BadRequest(format!("{op} must be an array")))?;
    let subs: Vec<String> = arr
        .iter()
        .map(|s| build_where_clause(s, types, binds, idx))
        .collect::<Result<_, _>>()?;
    if subs.is_empty() {
        Ok("TRUE".into())
    } else {
        Ok(format!("({})", subs.join(sep)))
    }
}

pub(crate) fn join_where(conditions: &[String]) -> String {
    if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    }
}

fn build_field_condition(
    field: &str,
    val: &JsonValue,
    types: &FieldTypes,
    binds: &mut Vec<String>,
    idx: &mut usize,
) -> Result<String, ApiError> {
    // A sensitive field is excluded from responses, so allowing it as a filter
    // would turn row presence into an oracle for the value it hides.
    if types.get(field).is_some_and(|f| f.sensitive) {
        return Err(ApiError::BadRequest(format!(
            "field '{field}' is sensitive and cannot be used as a filter"
        )));
    }

    let col = quote_ident(field);
    let manifest_type = types.get(field).map(|f| &f.field_type);
    let cast = pg_cast_suffix(manifest_type);
    let is_jsonb = is_jsonb_type(manifest_type);

    if !val.is_object() {
        if val.is_null() {
            return Ok(format!("{col} IS NULL"));
        }
        *idx += 1;
        binds.push(filter_bind_value(val, manifest_type)?);
        return Ok(format!("{col} = ${}{cast}", *idx));
    }

    let ops = val.as_object().unwrap();
    if !ops.keys().any(|k| k.starts_with('$')) {
        *idx += 1;
        binds.push(val.to_string());
        return Ok(format!("{col} = ${}::jsonb", *idx));
    }

    let mut conditions: Vec<String> = Vec::new();

    for (op, operand) in ops {
        match op.as_str() {
            "$eq" => {
                if operand.is_null() {
                    conditions.push(format!("{col} IS NULL"));
                } else {
                    *idx += 1;
                    binds.push(filter_bind_value(operand, manifest_type)?);
                    conditions.push(format!("{col} = ${}{cast}", *idx));
                }
            }
            "$ne" => {
                if operand.is_null() {
                    conditions.push(format!("{col} IS NOT NULL"));
                } else {
                    *idx += 1;
                    binds.push(filter_bind_value(operand, manifest_type)?);
                    conditions.push(format!("{col} != ${}{cast}", *idx));
                }
            }
            "$gt" | "$gte" | "$lt" | "$lte" => {
                let sql_op = match op.as_str() {
                    "$gt" => ">",
                    "$gte" => ">=",
                    "$lt" => "<",
                    _ => "<=",
                };
                *idx += 1;
                binds.push(filter_bind_value(operand, manifest_type)?);
                conditions.push(format!("{col} {sql_op} ${}{cast}", *idx));
            }
            "$like" | "$ilike" => {
                let kw = if op == "$like" { "LIKE" } else { "ILIKE" };
                *idx += 1;
                binds.push(json_value_to_string(operand));
                let lhs = if is_jsonb {
                    format!("{col}::text")
                } else {
                    col.clone()
                };
                conditions.push(format!("{lhs} {kw} ${}", *idx));
            }
            "$in" | "$nin" => {
                let arr = operand
                    .as_array()
                    .ok_or_else(|| ApiError::BadRequest(format!("{op} must be an array")))?;
                let (empty_val, kw) = if op == "$in" {
                    ("FALSE", "IN")
                } else {
                    ("TRUE", "NOT IN")
                };
                if arr.is_empty() {
                    conditions.push(empty_val.into());
                } else {
                    let phs: Vec<String> = arr
                        .iter()
                        .map(|v| {
                            *idx += 1;
                            let bind = filter_bind_value(v, manifest_type)?;
                            binds.push(bind);
                            Ok(format!("${}{cast}", *idx))
                        })
                        .collect::<Result<_, ApiError>>()?;
                    conditions.push(format!("{col} {kw} ({})", phs.join(", ")));
                }
            }
            "$contains" => {
                let arr = operand
                    .as_array()
                    .ok_or_else(|| ApiError::BadRequest("$contains must be an array".into()))?;
                if !arr.is_empty() {
                    if is_jsonb {
                        *idx += 1;
                        binds.push(operand.to_string());
                        conditions.push(format!("{col} @> ${}::jsonb", *idx));
                    } else {
                        let phs: Vec<String> = arr
                            .iter()
                            .map(|v| {
                                *idx += 1;
                                binds.push(json_value_to_string(v));
                                format!("${}", *idx)
                            })
                            .collect();
                        conditions.push(format!("{col} @> ARRAY[{}]{cast}", phs.join(", ")));
                    }
                }
            }
            "$isNull" => {
                let is_null = operand.as_bool().unwrap_or(true);
                conditions.push(if is_null {
                    format!("{col} IS NULL")
                } else {
                    format!("{col} IS NOT NULL")
                });
            }
            other => {
                return Err(ApiError::BadRequest(format!("unknown operator: '{other}'")));
            }
        }
    }

    Ok(conditions.join(" AND "))
}

#[derive(Deserialize)]
pub struct QueryRequest {
    #[serde(rename = "where", default)]
    where_clause: Option<JsonValue>,
    #[serde(rename = "orderBy")]
    order_by: Option<String>,
    #[serde(default)]
    order: Option<String>,
    #[serde(default = "default_query_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    linked: Option<LinkedOption>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum LinkedOption {
    All(bool),
    Apps(Vec<String>),
}

fn default_query_limit() -> i64 {
    100
}

pub async fn list_records(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity)): Path<(String, String)>,
    identity: Identity,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Vec<JsonValue>>, ApiError> {
    validate_app_id(&app_id)?;
    let pool = pool(&rt);
    ensure_entity(&pool, &app_id, &entity).await?;
    let tbl = table(&app_id, &entity);
    let types = field_type_map(&pool, &app_id, &entity).await?;

    let (mut idx, mut conditions, mut binds) = (0usize, Vec::new(), Vec::new());

    for (key, val) in &params {
        if RESERVED_PARAMS.contains(&key.as_str()) {
            continue;
        }
        conditions.push(build_field_condition(
            key,
            &JsonValue::String(val.clone()),
            &types,
            &mut binds,
            &mut idx,
        )?);
    }

    let wh = join_where(&conditions);
    let sort = validate_sort_field(params.get("sort"), &types);
    let order = validate_order(params.get("order"));
    let limit = params
        .get("limit")
        .map(|l| {
            format!(
                " LIMIT {}",
                l.parse::<i64>().unwrap_or(100).min(1000).max(1)
            )
        })
        .unwrap_or_default();
    let offset = params
        .get("offset")
        .map(|o| format!(" OFFSET {}", o.parse::<i64>().unwrap_or(0).max(0)))
        .unwrap_or_default();

    let row = row_json("t", &types);
    let q = format!("SELECT {row} AS row FROM {tbl} t{wh} ORDER BY {sort} {order}{limit}{offset}");
    let mut query = sqlx::query_as::<_, (JsonValue,)>(&q);
    for s in &binds {
        query = query.bind(s.as_str());
    }

    // Reads now run inside an RLS transaction: no permission visible → 0 rows.
    let mut tx = http_tx(&pool, &app_id, &identity).await?;
    let rows: Vec<(JsonValue,)> = query.fetch_all(&mut *tx).await?;
    let mut data: Vec<JsonValue> = rows.into_iter().map(|(r,)| r).collect();

    if let Some(lp) = params.get("linked") {
        let linked = match lp.as_str() {
            "true" => LinkedOption::All(true),
            apps => LinkedOption::Apps(apps.split(',').map(String::from).collect()),
        };
        enrich_linked(&pool, &mut tx, &app_id, &entity, &mut data, &linked).await?;
    }
    tx.commit().await?;

    Ok(Json(data))
}

async fn enrich_linked(
    pool: &PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_app: &str,
    entity: &str,
    rows: &mut [JsonValue],
    linked: &LinkedOption,
) -> Result<(), ApiError> {
    // entity_identity / find_entities_by_identity read system metadata via the
    // superuser pool (the open tx runs as the restricted executor without
    // rootcx_system access). The DATA reads below run on `tx` so RLS filters
    // each cross-app target by the caller's identity (no perm → 0 rows).
    let Some((identity_kind, identity_key)) = entity_identity(pool, source_app, entity)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    else {
        return Ok(());
    };

    let targets: Vec<_> = find_entities_by_identity(pool, &identity_kind, Some(source_app))
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .into_iter()
        .filter(|(app, _, _)| match linked {
            LinkedOption::All(true) => true,
            LinkedOption::Apps(apps) => apps.contains(app),
            _ => false,
        })
        .collect();

    let key_values: Vec<String> = rows
        .iter()
        .filter_map(|r| {
            r.get(&identity_key)
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .collect();

    if targets.is_empty() || key_values.is_empty() {
        return Ok(());
    }

    for (target_app, target_entity, target_key) in &targets {
        let tbl = table(target_app, target_entity);
        let target_types = field_type_map(pool, target_app, target_entity).await?;
        let row = row_json("t", &target_types);
        let phs: String = (1..=key_values.len())
            .map(|i| format!("${i}"))
            .collect::<Vec<_>>()
            .join(",");
        let q = format!(
            "SELECT {row} AS row FROM {tbl} t WHERE t.{} IN ({phs})",
            quote_ident(target_key)
        );
        let mut query = sqlx::query_as::<_, (JsonValue,)>(&q);
        for v in &key_values {
            query = query.bind(v.as_str());
        }
        let Ok(linked_rows) = query.fetch_all(&mut **tx).await else {
            continue;
        };

        let by_key: HashMap<&str, &JsonValue> = linked_rows
            .iter()
            .filter_map(|(row,)| {
                row.get(target_key)
                    .and_then(|v| v.as_str())
                    .map(|k| (k, row))
            })
            .collect();

        for row in rows.iter_mut() {
            let kv = row
                .get(&identity_key)
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if let Some(&linked_record) = by_key.get(kv) {
                row.as_object_mut()
                    .unwrap()
                    .entry("_linked")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
                    .unwrap()
                    .insert(
                        target_app.clone(),
                        serde_json::json!({
                            "entity": target_entity,
                            "recordId": linked_record.get("id"),
                            "data": linked_record
                        }),
                    );
            }
        }
    }

    Ok(())
}

pub async fn query_records(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity)): Path<(String, String)>,
    identity: Identity,
    Json(body): Json<QueryRequest>,
) -> Result<Json<JsonValue>, ApiError> {
    validate_app_id(&app_id)?;
    let pool = pool(&rt);
    ensure_entity(&pool, &app_id, &entity).await?;
    let tbl = table(&app_id, &entity);
    let types = field_type_map(&pool, &app_id, &entity).await?;

    let (mut idx, mut conditions, mut binds) = (0usize, Vec::new(), Vec::new());

    if let Some(ref w) = body.where_clause {
        let sql = build_where_clause(w, &types, &mut binds, &mut idx)?;
        if sql != "TRUE" {
            conditions.push(sql);
        }
    }

    let wh = join_where(&conditions);
    let sort = validate_sort_field(body.order_by.as_ref(), &types);
    let order = validate_order(body.order.as_ref());
    let limit = body.limit.min(1000).max(1);
    let offset = body.offset.max(0);

    let row = row_json("t", &types);
    let q = format!(
        "SELECT {row} AS row, COUNT(*) OVER() AS total \
         FROM {tbl} t{wh} ORDER BY {sort} {order}, t.id ASC LIMIT {limit} OFFSET {offset}"
    );
    let mut query = sqlx::query_as::<_, (JsonValue, i64)>(&q);
    for s in &binds {
        query = query.bind(s.as_str());
    }

    let mut tx = http_tx(&pool, &app_id, &identity).await?;
    let rows: Vec<(JsonValue, i64)> = query.fetch_all(&mut *tx).await?;

    let total = rows.first().map(|(_, t)| *t).unwrap_or(0);
    let mut data: Vec<JsonValue> = rows.into_iter().map(|(r, _)| r).collect();

    if let Some(ref linked) = body.linked {
        enrich_linked(&pool, &mut tx, &app_id, &entity, &mut data, linked).await?;
    }
    tx.commit().await?;

    Ok(Json(serde_json::json!({ "data": data, "total": total })))
}

pub async fn create_record(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity)): Path<(String, String)>,
    identity: Identity,
    Json(body): Json<JsonValue>,
) -> Result<(StatusCode, Json<JsonValue>), ApiError> {
    validate_app_id(&app_id)?;
    let pool = pool(&rt);
    ensure_entity(&pool, &app_id, &entity).await?;
    let obj = require_object(&body)?;
    let tbl = table(&app_id, &entity);
    let types = field_type_map(&pool, &app_id, &entity).await?;

    let entries = filter_writable_fields(obj);
    if entries.is_empty() {
        return Err(ApiError::BadRequest(
            "body must contain at least one writable field".into(),
        ));
    }

    let cols: Vec<String> = entries.iter().map(|(k, _)| quote_ident(k)).collect();
    let phs: Vec<String> = (1..=entries.len()).map(|i| format!("${i}")).collect();

    let row = row_json(&tbl, &types);
    let q = format!(
        "INSERT INTO {tbl} ({}) VALUES ({}) RETURNING {row} AS row",
        cols.join(", "),
        phs.join(", ")
    );
    let mut tx = http_tx(&pool, &app_id, &identity).await?;
    let mut query = sqlx::query_as::<_, (JsonValue,)>(&q);
    for (k, v) in &entries {
        query = bind_typed(query, v, types.get(*k).map(|f| &f.field_type))
            .map_err(ApiError::BadRequest)?;
    }
    let (row,) = query.fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(row)))
}

fn union_keys(objects: &[&serde_json::Map<String, JsonValue>]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    for obj in objects {
        for k in obj.keys() {
            if is_system_field(k.as_str()) {
                continue;
            }
            if seen.insert(k) {
                keys.push(k.clone());
            }
        }
    }
    keys
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn bulk_insert(
    pool: &PgPool,
    app_id: &str,
    tbl: &str,
    types: &FieldTypes,
    objects: &[&serde_json::Map<String, JsonValue>],
    state: &ContextState,
    actor_uid: Option<Uuid>,
    delegator_uid: Option<Uuid>,
    trigger_ref: &str,
    timeout_ms: u32,
) -> Result<Vec<JsonValue>, ApiError> {
    let keys = union_keys(objects);
    if keys.is_empty() {
        return Err(ApiError::BadRequest(
            "each record must contain at least one writable field".into(),
        ));
    }
    let total_params = objects.len() * keys.len();
    if total_params > PG_PARAM_LIMIT {
        return Err(ApiError::BadRequest(format!(
            "bulk insert requires {total_params} params, limit is {PG_PARAM_LIMIT}"
        )));
    }

    let cols: Vec<String> = keys.iter().map(|k| quote_ident(k)).collect();
    let ncols = keys.len();
    let mut value_tuples = Vec::with_capacity(objects.len());
    for i in 0..objects.len() {
        let base = i * ncols + 1;
        let phs: Vec<String> = (base..base + ncols).map(|j| format!("${j}")).collect();
        value_tuples.push(format!("({})", phs.join(",")));
    }

    let row = row_json(tbl, types);
    let sql = format!(
        "INSERT INTO {tbl} ({}) VALUES {} RETURNING {row} AS row",
        cols.join(","),
        value_tuples.join(",")
    );

    let null_val = JsonValue::Null;
    let mut query = sqlx::query_as::<_, (JsonValue,)>(&sql);
    for obj in objects {
        for key in &keys {
            query = bind_typed(
                query,
                obj.get(key.as_str()).unwrap_or(&null_val),
                types.get(key.as_str()).map(|f| &f.field_type),
            )
            .map_err(ApiError::BadRequest)?;
        }
    }

    let mut tx = enforcement::DataAccess::app(app_id, state, trigger_ref, timeout_ms)
        .audited(enforcement::Audit { actor: actor_uid, delegator: delegator_uid })
        .begin(pool)
        .await?;
    let rows: Vec<(JsonValue,)> = query.fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows.into_iter().map(|(r,)| r).collect())
}

pub async fn bulk_create_records(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity)): Path<(String, String)>,
    identity: Identity,
    Json(body): Json<JsonValue>,
) -> Result<(StatusCode, Json<Vec<JsonValue>>), ApiError> {
    validate_app_id(&app_id)?;
    let db = pool(&rt);
    ensure_entity(&db, &app_id, &entity).await?;
    let records = body
        .as_array()
        .ok_or_else(|| ApiError::BadRequest("body must be a JSON array".into()))?;
    if records.is_empty() {
        return Err(ApiError::BadRequest("array must not be empty".into()));
    }
    if records.len() > MAX_BULK_SIZE {
        return Err(ApiError::BadRequest(format!(
            "batch size {} exceeds max {MAX_BULK_SIZE}",
            records.len()
        )));
    }
    let objects: Vec<&serde_json::Map<String, JsonValue>> = records
        .iter()
        .map(|r| require_object(r))
        .collect::<Result<_, _>>()?;

    let tbl = table(&app_id, &entity);
    let types = field_type_map(&db, &app_id, &entity).await?;
    let (actor, delegator) = identity.actor_pair();
    let created = bulk_insert(
        &db,
        &app_id,
        &tbl,
        &types,
        &objects,
        &http_context(&identity),
        actor,
        delegator,
        "api",
        enforcement::TIMEOUT_INTERACTIVE_MS,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

pub async fn get_record(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity, id)): Path<(String, String, String)>,
    identity: Identity,
) -> Result<Json<JsonValue>, ApiError> {
    validate_app_id(&app_id)?;
    let (uuid, pool) = (parse_uuid(&id)?, pool(&rt));
    ensure_entity(&pool, &app_id, &entity).await?;
    let tbl = table(&app_id, &entity);
    let row = row_json("t", &field_type_map(&pool, &app_id, &entity).await?);
    let q = format!("SELECT {row} AS row FROM {tbl} t WHERE t.id = $1");

    let mut tx = http_tx(&pool, &app_id, &identity).await?;
    let row = sqlx::query_as::<_, (JsonValue,)>(&q)
        .bind(uuid)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;

    row.map(|(r,)| Json(r))
        .ok_or_else(|| ApiError::NotFound(format!("record '{id}' not found")))
}

pub async fn update_record(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity, id)): Path<(String, String, String)>,
    identity: Identity,
    Json(body): Json<JsonValue>,
) -> Result<Json<JsonValue>, ApiError> {
    validate_app_id(&app_id)?;
    let (uuid, pool) = (parse_uuid(&id)?, pool(&rt));
    ensure_entity(&pool, &app_id, &entity).await?;
    let obj = require_object(&body)?;
    let tbl = table(&app_id, &entity);
    let types = field_type_map(&pool, &app_id, &entity).await?;
    let entries = filter_writable_fields(obj);
    let id_param = entries.len() + 1;
    let mut sets: Vec<String> = entries
        .iter()
        .enumerate()
        .map(|(i, (k, _))| format!("{} = ${}", quote_ident(k), i + 1))
        .collect();
    sets.push("\"updated_at\" = now()".to_string());
    let row = row_json(&tbl, &types);
    let q = format!(
        "UPDATE {tbl} SET {} WHERE id = ${id_param} RETURNING {row} AS row",
        sets.join(", ")
    );
    let mut tx = http_tx(&pool, &app_id, &identity).await?;
    let mut query = sqlx::query_as::<_, (JsonValue,)>(&q);
    for (k, v) in &entries {
        query = bind_typed(query, v, types.get(*k).map(|f| &f.field_type))
            .map_err(ApiError::BadRequest)?;
    }
    query = query.bind(uuid);
    let result = query
        .fetch_optional(&mut *tx)
        .await?
        .map(|(r,)| Json(r))
        .ok_or_else(|| ApiError::NotFound(format!("record '{id}' not found")))?;
    tx.commit().await?;
    Ok(result)
}

pub async fn delete_record(
    State(rt): State<SharedRuntime>,
    Path((app_id, entity, id)): Path<(String, String, String)>,
    identity: Identity,
) -> Result<Json<JsonValue>, ApiError> {
    validate_app_id(&app_id)?;
    let (uuid, pool) = (parse_uuid(&id)?, pool(&rt));
    ensure_entity(&pool, &app_id, &entity).await?;
    let tbl = table(&app_id, &entity);
    let q = format!("DELETE FROM {tbl} WHERE id = $1");
    let mut tx = http_tx(&pool, &app_id, &identity).await?;
    let r = sqlx::query(&q).bind(uuid).execute(&mut *tx).await?;
    if r.rows_affected() == 0 {
        return Err(ApiError::NotFound(format!("record '{id}' not found")));
    }
    tx.commit().await?;
    Ok(Json(
        serde_json::json!({ "message": format!("record '{id}' deleted") }),
    ))
}

pub async fn federated_query(
    State(rt): State<SharedRuntime>,
    Path(identity_kind): Path<String>,
    identity: Identity,
    application: Option<axum::Extension<crate::application_domain::ApplicationScope>>,
    Json(body): Json<QueryRequest>,
) -> Result<Json<JsonValue>, ApiError> {
    let pool = pool(&rt);
    let mut targets = find_entities_by_identity(&pool, &identity_kind, None)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    if let Some(axum::Extension(scope)) = application {
        targets.retain(|(app, _, _)| app == &scope.0);
    }
    let mut unions: Vec<String> = Vec::new();
    let mut all_binds: Vec<String> = Vec::new();
    let mut bind_offset = 0usize;

    for (app_id, entity_name, _key) in &targets {
        let tbl = table(app_id, entity_name);
        let types = field_type_map(&pool, app_id, entity_name).await?;
        let (mut idx, mut conditions, mut binds) = (bind_offset, Vec::new(), Vec::new());

        if let Some(ref w) = body.where_clause {
            let sql = build_where_clause(w, &types, &mut binds, &mut idx)?;
            if sql != "TRUE" {
                conditions.push(sql);
            }
        }

        let wh = join_where(&conditions);
        // _source built via bind params to avoid SQL injection from app_id/entity_name
        idx += 1;
        let app_bind = idx;
        binds.push(app_id.clone());
        idx += 1;
        let ent_bind = idx;
        binds.push(entity_name.clone());

        let row = row_json("t", &types);
        unions.push(format!(
            "SELECT {row} || jsonb_build_object('_source', jsonb_build_object('app', ${app_bind}::text, 'entity', ${ent_bind}::text)) AS row FROM {tbl} t{wh}"
        ));

        bind_offset = idx;
        all_binds.extend(binds);
    }

    if unions.is_empty() {
        return Ok(Json(serde_json::json!({ "data": [], "total": 0 })));
    }

    let limit = body.limit.min(1000).max(1);
    let offset = body.offset.max(0);
    let sort_field = body.order_by.as_deref().unwrap_or("created_at");
    if !sort_field
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ApiError::BadRequest(format!(
            "invalid sort field: '{sort_field}'"
        )));
    }
    let order = validate_order(body.order.as_ref());

    let q = format!(
        "SELECT row, COUNT(*) OVER() AS total FROM ({}) sub \
         ORDER BY row->>'{sort_field}' {order}, row->>'id' ASC LIMIT {limit} OFFSET {offset}",
        unions.join(" UNION ALL ")
    );

    let mut query = sqlx::query_as::<_, (JsonValue, i64)>(&q);
    for s in &all_binds {
        query = query.bind(s.as_str());
    }

    // Federated reads span schemas (fully qualified); RLS filters each UNION
    // branch by the caller's identity. search_path is irrelevant here.
    let mut tx = http_tx(&pool, "public", &identity).await?;
    let rows: Vec<(JsonValue, i64)> = query.fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let total = rows.first().map(|(_, t)| *t).unwrap_or(0);
    let data: Vec<JsonValue> = rows.into_iter().map(|(r, _)| r).collect();
    Ok(Json(serde_json::json!({ "data": data, "total": total })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn table_quotes_identifiers() {
        assert_eq!(table("my_app", "contacts"), "\"my_app\".\"contacts\"");
    }

    #[test]
    fn require_object_valid() {
        assert!(require_object(&json!({"a": 1})).is_ok());
    }

    #[test]
    fn require_object_rejects_invalid() {
        for (label, input) in [
            ("empty", json!({})),
            ("array", json!([1, 2])),
            ("string", json!("hello")),
            ("null", json!(null)),
        ] {
            assert!(
                require_object(&input).is_err(),
                "expected error for {label}"
            );
        }
    }

    #[test]
    fn filter_writable_fields_strips_system() {
        let v = json!({"id": "x", "name": "alice", "updated_at": "ts", "email": "e@x.com"});
        let entries = filter_writable_fields(v.as_object().unwrap());
        let mut keys: Vec<&str> = entries.iter().map(|(k, _)| *k).collect();
        keys.sort();
        assert_eq!(keys, vec!["email", "name"]);
    }

    #[test]
    fn union_keys_strips_system_fields() {
        let a = json!({"id": "x", "name": "alice", "updated_at": "ts"});
        let b = json!({"created_at": "ts", "email": "e@x.com"});
        let map_a = a.as_object().unwrap();
        let map_b = b.as_object().unwrap();
        let keys = union_keys(&[map_a, map_b]);
        assert_eq!(keys, vec!["name".to_string(), "email".to_string()]);
    }

    fn types_fixture() -> FieldTypes {
        let decimal_field = serde_json::from_value(json!({
            "name": "price",
            "type": "decimal"
        }))
        .unwrap();
        [
            ("id", FieldType::Uuid),
            ("created_at", FieldType::Timestamp),
            ("updated_at", FieldType::Timestamp),
            ("status", FieldType::Text),
            ("age", FieldType::Number),
            ("active", FieldType::Boolean),
            ("tags", FieldType::TextArray),
            ("references", FieldType::Json),
            ("score", FieldType::Number),
            ("created", FieldType::Timestamp),
            ("price", FieldType::from_field(&decimal_field).unwrap()),
        ]
        .into_iter()
        .map(|(key, value)| {
            (
                key.to_string(),
                crate::data_types::Field {
                    field_type: value,
                    sensitive: false,
                },
            )
        })
        .collect()
    }

    fn sensitive_types() -> FieldTypes {
        let mut types = types_fixture();
        types.insert(
            "password_hash".into(),
            crate::data_types::Field {
                field_type: FieldType::Text,
                sensitive: true,
            },
        );
        types
    }

    /// A sensitive field is absent from responses. Filtering on it would let a
    /// caller confirm a value from row presence alone, so every filter shape
    /// must be refused — including nested inside a logical operator.
    #[test]
    fn sensitive_fields_cannot_be_filtered() {
        for clause in [
            json!({"password_hash": "guess"}),
            json!({"password_hash": {"$eq": "guess"}}),
            json!({"password_hash": {"$like": "abc%"}}),
            json!({"$or": [{"status": "active"}, {"password_hash": "guess"}]}),
            json!({"$not": {"password_hash": "guess"}}),
        ] {
            let (mut binds, mut idx) = (Vec::new(), 0);
            let error = build_where_clause(&clause, &sensitive_types(), &mut binds, &mut idx)
                .expect_err(&format!(
                    "must reject filtering a sensitive field: {clause}"
                ));
            assert!(
                matches!(error, ApiError::BadRequest(ref m) if m.contains("sensitive")),
                "expected a sensitive-field rejection for {clause}, got {error:?}"
            );
        }
    }

    /// Ordering by a hidden field ranks rows by the value it hides, so a
    /// sensitive key must fall back. The readable, unknown, injection-shaped and
    /// absent cases are pinned in the same test because this function was
    /// rewritten for sensitivity and must not have lost its original guards.
    #[test]
    fn sort_key_is_honoured_only_when_readable_and_known() {
        let types = sensitive_types();
        for (input, expected, why) in [
            (Some("password_hash"), "\"created_at\"", "sensitive key"),
            (Some("status"), "\"status\"", "readable declared field"),
            (Some("id"), "\"id\"", "system field"),
            (Some("no_such_column"), "\"created_at\"", "unknown field"),
            (Some("status; DROP TABLE t"), "\"created_at\"", "injection"),
            (None, "\"created_at\"", "no sort requested"),
        ] {
            assert_eq!(
                validate_sort_field(input.map(str::to_string).as_ref(), &types),
                expected,
                "wrong sort key for {why} ({input:?})"
            );
        }
    }

    /// The GET query-param filter now routes through `build_field_condition`
    /// instead of building its own condition. Query params are always strings,
    /// so the emitted SQL and binds must be identical to the previous inline
    /// version for every field type.
    #[test]
    fn get_filter_matches_the_previous_inline_shape() {
        let types = types_fixture();
        for (field, value) in [
            ("status", "active"),
            ("age", "42"),
            ("active", "true"),
            ("created", "2026-01-01T00:00:00Z"),
            ("price", "10.50"),
            ("id", "00000000-0000-0000-0000-000000000000"),
        ] {
            let (mut binds, mut idx) = (Vec::new(), 0);
            let sql = build_field_condition(
                field,
                &JsonValue::String(value.to_string()),
                &types,
                &mut binds,
                &mut idx,
            )
            .expect("readable field must be filterable");

            let expected_cast = pg_cast_suffix(types.get(field).map(|f| &f.field_type));
            assert_eq!(
                sql,
                format!("{} = $1{expected_cast}", quote_ident(field)),
                "SQL shape changed for {field}"
            );
            assert_eq!(binds, vec![value.to_string()], "bind changed for {field}");
        }
    }

    #[test]
    fn where_simple_equality() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql =
            build_where_clause(&json!({"status": "active"}), &types, &mut binds, &mut idx).unwrap();
        assert_eq!(sql, "\"status\" = $1");
        assert_eq!(binds, vec!["active"]);
    }

    #[test]
    fn where_null_shorthand() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql =
            build_where_clause(&json!({"status": null}), &types, &mut binds, &mut idx).unwrap();
        assert_eq!(sql, "\"status\" IS NULL");
        assert!(binds.is_empty());
    }

    #[test]
    fn where_operator_gt() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql =
            build_where_clause(&json!({"age": {"$gt": 18}}), &types, &mut binds, &mut idx).unwrap();
        assert_eq!(sql, "\"age\" > $1::float8");
        assert_eq!(binds, vec!["18"]);
    }

    #[test]
    fn where_decimal_requires_an_exact_string_operand() {
        let types = types_fixture();

        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"price": {"$gte": "9007199254740993.0001"}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert!(sql.contains("::numeric"), "{sql}");
        assert_eq!(binds, vec!["9007199254740993.0001"]);

        let error = build_where_clause(
            &json!({"price": {"$gte": 12.34}}),
            &types,
            &mut Vec::new(),
            &mut 0,
        )
        .expect_err("decimal JSON numbers must be rejected");
        assert!(matches!(
            error,
            ApiError::BadRequest(message)
                if message == "decimal filter values must be JSON strings"
        ));
    }

    #[test]
    fn where_combined_operators() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"age": {"$gte": 18, "$lt": 65}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert!(sql.contains("\"age\" >= $") && sql.contains("\"age\" < $"));
        assert_eq!(binds.len(), 2);
    }

    #[test]
    fn where_in_operator() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"status": {"$in": ["active", "pending"]}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"status\" IN ($1, $2)");
        assert_eq!(binds, vec!["active", "pending"]);
    }

    #[test]
    fn where_in_empty_is_false() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"status": {"$in": []}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "FALSE");
    }

    #[test]
    fn where_nin_operator() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"status": {"$nin": ["deleted", "archived"]}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"status\" NOT IN ($1, $2)");
        assert_eq!(binds, vec!["deleted", "archived"]);
    }

    #[test]
    fn where_nin_empty_is_true() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"status": {"$nin": []}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "TRUE");
    }

    #[test]
    fn where_is_null_operator() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"status": {"$isNull": true}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"status\" IS NULL");
        assert!(binds.is_empty());
    }

    #[test]
    fn where_or_combinator() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"$or": [{"status": "active"}, {"status": "pending"}]}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "(\"status\" = $1 OR \"status\" = $2)");
        assert_eq!(binds, vec!["active", "pending"]);
    }

    #[test]
    fn where_and_combinator() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"$and": [{"age": {"$gt": 18}}, {"age": {"$lt": 65}}]}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "(\"age\" > $1::float8 AND \"age\" < $2::float8)");
    }

    #[test]
    fn where_not_combinator() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"$not": {"status": "deleted"}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "NOT (\"status\" = $1)");
        assert_eq!(binds, vec!["deleted"]);
    }

    #[test]
    fn where_nested_or_and() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let clause = json!({
            "$and": [
                {"$or": [{"status": "active"}, {"status": "pending"}]},
                {"$or": [{"age": {"$gt": 18}}, {"active": true}]}
            ]
        });
        let sql = build_where_clause(&clause, &types, &mut binds, &mut idx).unwrap();
        assert!(sql.starts_with("((\"status\" = $1 OR \"status\" = $2) AND ("));
        assert_eq!(binds.len(), 4);
    }

    #[test]
    fn where_mixed_fields_and_or() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let clause = json!({
            "status": "active",
            "$or": [{"age": {"$gt": 18}}, {"age": {"$lt": 5}}]
        });
        let sql = build_where_clause(&clause, &types, &mut binds, &mut idx).unwrap();
        assert!(sql.contains("\"status\" = $"));
        assert!(sql.contains(" OR "));
    }

    #[test]
    fn where_like_no_cast() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"status": {"$like": "%act%"}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"status\" LIKE $1");
        assert_eq!(binds, vec!["%act%"]);
    }

    #[test]
    fn where_contains_array() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"tags": {"$contains": ["vip"]}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"tags\" @> ARRAY[$1]::text[]");
        assert_eq!(binds, vec!["vip"]);
    }

    #[test]
    fn where_contains_jsonb_array() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let needle = json!([{
            "id": "stripe_invoice_id",
            "type": "custom",
            "label": "Stripe invoice ID",
            "value": "in_123"
        }]);
        let sql = build_where_clause(
            &json!({"references": {"$contains": needle}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"references\" @> $1::jsonb");
        assert_eq!(binds, vec![needle.to_string()]);
    }

    #[test]
    fn where_ilike_jsonb_casts_to_text() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(
            &json!({"references": {"$ilike": "%in_123%"}}),
            &types,
            &mut binds,
            &mut idx,
        )
        .unwrap();
        assert_eq!(sql, "\"references\"::text ILIKE $1");
        assert_eq!(binds, vec!["%in_123%"]);
    }

    #[test]
    fn where_unknown_operator_rejected() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let result = build_where_clause(
            &json!({"status": {"$regex": ".*"}}),
            &types,
            &mut binds,
            &mut idx,
        );
        assert!(result.is_err());
    }

    #[test]
    fn where_empty_clause_is_true() {
        let types = types_fixture();
        let mut binds = Vec::new();
        let mut idx = 0;
        let sql = build_where_clause(&json!({}), &types, &mut binds, &mut idx).unwrap();
        assert_eq!(sql, "TRUE");
    }

    #[test]
    fn pg_cast_suffix_covers_types() {
        assert_eq!(pg_cast_suffix(Some(&FieldType::Number)), "::float8");
        assert_eq!(pg_cast_suffix(Some(&FieldType::Boolean)), "::boolean");
        assert_eq!(pg_cast_suffix(Some(&FieldType::Date)), "::date");
        assert_eq!(pg_cast_suffix(Some(&FieldType::Timestamp)), "::timestamptz");
        assert_eq!(pg_cast_suffix(Some(&FieldType::Uuid)), "::uuid");
        assert_eq!(pg_cast_suffix(Some(&FieldType::EntityLink)), "::uuid");
        assert_eq!(pg_cast_suffix(Some(&FieldType::Text)), "");
        assert_eq!(pg_cast_suffix(None), "");
    }

    #[test]
    fn where_id_field_gets_uuid_cast() {
        let cases = [
            (
                json!({"id": {"$eq": "72c32d24-1ff5-491a-9091-3c579a8e6fd5"}}),
                "\"id\" = $1::uuid",
            ),
            (
                json!({"id": {"$in": ["aaa", "bbb"]}}),
                "\"id\" IN ($1::uuid, $2::uuid)",
            ),
            (
                json!({"id": "72c32d24-1ff5-491a-9091-3c579a8e6fd5"}),
                "\"id\" = $1::uuid",
            ),
        ];
        for (input, expected) in &cases {
            let types = types_fixture();
            let mut binds = Vec::new();
            let mut idx = 0;
            let sql = build_where_clause(input, &types, &mut binds, &mut idx).unwrap();
            assert_eq!(&sql, expected, "failed for input: {input}");
        }
    }

    #[test]
    fn validate_sort_accepts_known_fields() {
        let types = types_fixture();
        assert_eq!(
            validate_sort_field(Some(&"status".into()), &types),
            "\"status\""
        );
        assert_eq!(
            validate_sort_field(Some(&"created_at".into()), &types),
            "\"created_at\""
        );
        assert_eq!(
            validate_sort_field(Some(&"unknown_field".into()), &types),
            "\"created_at\""
        );
        assert_eq!(validate_sort_field(None, &types), "\"created_at\"");
    }
}
