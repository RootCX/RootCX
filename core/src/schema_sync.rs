use std::collections::{HashMap, HashSet};

use sqlx::{Connection, PgPool};
use tracing::info;

use crate::RuntimeError;
use crate::data_types::{FieldType, sql_default};
use crate::manifest::{identity_index_name, is_system_field, list_identity_indexes, quote_ident, resolve_on_delete};
use rootcx_types::{EntityContract, FieldContract, SchemaChange, SchemaVerification};

#[derive(Debug, Clone, PartialEq)]
pub struct FkInfo {
    pub constraint_name: String,
    pub delete_rule: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DbColumn {
    pub name: String,
    pub pg_type: String,
    pub not_null: bool,
    pub default_expr: Option<String>,
    pub fk: Option<FkInfo>,
}

#[derive(Debug, Clone)]
pub enum ColumnDiff {
    Add { field: FieldContract, pg_type: String },
    Drop { column_name: String },
    AlterType { column_name: String, from_type: String, to_type: String },
    SetNotNull { column_name: String },
    DropNotNull { column_name: String },
    SetDefault { column_name: String, default_sql: String },
    DropDefault { column_name: String },
    // CHECK constraints (enum-derived AND declarative) are NOT column-diffs — they
    // are reconciled by tag in `reconcile_checks`, exactly like indexes.
    ReplaceFkConstraint { column_name: String, old_constraint_name: String, new_constraint_name: String, target_table: String, delete_rule: String },
}

#[derive(Debug, Clone)]
pub struct TableDiff {
    pub schema_name: String,
    pub table_name: String,
    pub changes: Vec<ColumnDiff>,
}

fn normalize_pg_type(manifest_pg_type: &str) -> String {
    match manifest_pg_type {
        "TIMESTAMPTZ" => "timestamp with time zone".into(),
        other => other.to_ascii_lowercase(),
    }
}

fn resolve_pg_type(field: &FieldContract, pk_types: &HashMap<String, String>) -> String {
    if field.field_type == "entity_link" {
        if let Some(refs) = &field.references {
            return pk_types.get(&refs.entity).cloned().unwrap_or_else(|| "UUID".into());
        }
        return "UUID".into();
    }
    FieldType::from_field(field)
        .expect("resolve_pg_type requires a validated manifest")
        .postgres_type()
}

fn defaults_match(pg_expr: &str, desired: &str) -> bool {
    let normalized = pg_expr.split("::").next().unwrap_or(pg_expr).trim();
    normalized == desired.trim()
}

fn pg_delete_rule_char_to_str(c: &str) -> &str {
    match c {
        "c" => "CASCADE",
        "r" | "a" => "RESTRICT",
        "n" => "SET NULL",
        _ => "RESTRICT",
    }
}

pub fn compute_diff(
    schema_name: &str,
    table_name: &str,
    db_columns: &[DbColumn],
    manifest_fields: &[FieldContract],
    pk_types: &HashMap<String, String>,
) -> TableDiff {
    let mut changes = Vec::new();

    let db_map: HashMap<&str, &DbColumn> = db_columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let manifest_names: HashSet<&str> = manifest_fields.iter().map(|f| f.name.as_str()).collect();

    for field in manifest_fields {
        if is_system_field(&field.name) {
            continue;
        }

        let desired_pg_type = resolve_pg_type(field, pk_types);
        let desired_normalized = normalize_pg_type(&desired_pg_type);

        match db_map.get(field.name.as_str()) {
            None => {
                changes.push(ColumnDiff::Add { field: field.clone(), pg_type: desired_pg_type.clone() });
            }
            Some(db_col) => {
                if db_col.pg_type != desired_normalized {
                    changes.push(ColumnDiff::AlterType {
                        column_name: field.name.clone(),
                        from_type: db_col.pg_type.clone(),
                        to_type: desired_pg_type.clone(),
                    });
                }

                let is_pk = field.is_primary_key.unwrap_or(false) || field.name == "id";
                let want_not_null = field.required && !is_pk;
                if want_not_null && !db_col.not_null {
                    changes.push(ColumnDiff::SetNotNull { column_name: field.name.clone() });
                } else if !want_not_null && db_col.not_null && !is_pk {
                    changes.push(ColumnDiff::DropNotNull { column_name: field.name.clone() });
                }

                let desired_default = field.default_value.as_ref().and_then(|value| {
                    let field_type = FieldType::from_field(field)
                        .expect("compute_diff requires a validated manifest");
                    sql_default(value, &field_type)
                });
                match (&db_col.default_expr, &desired_default) {
                    (None, Some(sql)) => {
                        changes
                            .push(ColumnDiff::SetDefault { column_name: field.name.clone(), default_sql: sql.clone() });
                    }
                    (Some(_), None) => {
                        changes.push(ColumnDiff::DropDefault { column_name: field.name.clone() });
                    }
                    (Some(existing), Some(desired)) => {
                        if !defaults_match(existing, desired) {
                            changes.push(ColumnDiff::SetDefault {
                                column_name: field.name.clone(),
                                default_sql: desired.clone(),
                            });
                        }
                    }
                    (None, None) => {}
                }

                // Enum CHECKs are reconciled by `reconcile_checks` (tag-owned),
                // not here — see the declarative-checks section below.

                if field.field_type == "entity_link" {
                    if let (Some(fk_info), Some(refs)) = (&db_col.fk, &field.references) {
                        let desired = resolve_on_delete(field);
                        let current = pg_delete_rule_char_to_str(&fk_info.delete_rule);
                        if current != desired {
                            let (target_schema, target_entity) = match crate::manifest::parse_entity_ref(&refs.entity) {
                                crate::manifest::RefTarget::Core(name) => {
                                    match crate::manifest::resolve_core_entity(&name) {
                                        Some((s, t, _, _)) => (s.to_string(), t.to_string()),
                                        None => continue,
                                    }
                                }
                                _ => (schema_name.to_string(), refs.entity.clone()),
                            };
                            changes.push(ColumnDiff::ReplaceFkConstraint {
                                column_name: field.name.clone(),
                                old_constraint_name: fk_info.constraint_name.clone(),
                                new_constraint_name: format!("fk_{}_{}_{}_{}",
                                    schema_name, table_name, field.name, target_entity),
                                target_table: format!("{}.{}", quote_ident(&target_schema), quote_ident(&target_entity)),
                                delete_rule: desired.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    for db_col in db_columns {
        if is_system_field(&db_col.name) {
            continue;
        }
        if !manifest_names.contains(db_col.name.as_str()) {
            changes.push(ColumnDiff::Drop { column_name: db_col.name.clone() });
        }
    }

    TableDiff { schema_name: schema_name.to_string(), table_name: table_name.to_string(), changes }
}

fn generate_using_clause(col_name: &str, to: &str) -> String {
    let col = quote_ident(col_name);
    if to.starts_with("NUMERIC") {
        return format!(" USING NULLIF({col}::text, '')::{to}");
    }
    match to {
        "DOUBLE PRECISION" => format!(" USING NULLIF({col}, '')::DOUBLE PRECISION"),
        "BOOLEAN" => format!(
            " USING CASE WHEN {col} IN ('true','1','yes','t') THEN true \
             WHEN {col} IN ('false','0','no','f') THEN false ELSE NULL END"
        ),
        _ => format!(" USING {col}::{to}"),
    }
}

pub fn generate_ddl(diff: &TableDiff) -> Vec<String> {
    let fq = format!("{}.{}", quote_ident(&diff.schema_name), quote_ident(&diff.table_name));
    // Phase ordering: drop constraints → alter types → add columns → nullability → defaults → add constraints → drop columns
    let mut phases: [Vec<String>; 7] = Default::default();
    for change in &diff.changes {
        emit_ddl_phases(&fq, change, &mut phases);
    }
    phases.into_iter().flatten().collect()
}

fn emit_ddl_phases(fq: &str, change: &ColumnDiff, p: &mut [Vec<String>; 7]) {
    match change {
        ColumnDiff::Add { field, pg_type } => {
            let col = quote_ident(&field.name);
            p[2].push(format!("ALTER TABLE {fq} ADD COLUMN IF NOT EXISTS {col} {pg_type}"));
            if field.required {
                p[3].push(format!("ALTER TABLE {fq} ALTER COLUMN {col} SET NOT NULL"));
            }
            if let Some(ref val) = field.default_value
                && let Ok(field_type) = FieldType::from_field(field)
                && let Some(sql) = sql_default(val, &field_type) {
                    p[4].push(format!("ALTER TABLE {fq} ALTER COLUMN {col} SET DEFAULT {sql}"));
                }
        }
        ColumnDiff::Drop { column_name } => {
            p[6].push(format!("ALTER TABLE {fq} DROP COLUMN IF EXISTS {} CASCADE", quote_ident(column_name)));
        }
        ColumnDiff::AlterType { column_name, to_type, .. } => {
            let col = quote_ident(column_name);
            let using = generate_using_clause(column_name, to_type);
            p[1].push(format!("ALTER TABLE {fq} ALTER COLUMN {col} TYPE {to_type}{using}"));
        }
        ColumnDiff::SetNotNull { column_name } => {
            p[3].push(format!("ALTER TABLE {fq} ALTER COLUMN {} SET NOT NULL", quote_ident(column_name)));
        }
        ColumnDiff::DropNotNull { column_name } => {
            p[3].push(format!("ALTER TABLE {fq} ALTER COLUMN {} DROP NOT NULL", quote_ident(column_name)));
        }
        ColumnDiff::SetDefault { column_name, default_sql } => {
            p[4].push(format!("ALTER TABLE {fq} ALTER COLUMN {} SET DEFAULT {default_sql}", quote_ident(column_name)));
        }
        ColumnDiff::DropDefault { column_name } => {
            p[4].push(format!("ALTER TABLE {fq} ALTER COLUMN {} DROP DEFAULT", quote_ident(column_name)));
        }
        ColumnDiff::ReplaceFkConstraint { column_name, old_constraint_name, new_constraint_name, target_table, delete_rule } => {
            p[0].push(format!("ALTER TABLE {fq} DROP CONSTRAINT IF EXISTS {}", quote_ident(old_constraint_name)));
            p[5].push(format!(
                "ALTER TABLE {fq} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {}({}) ON DELETE {delete_rule}",
                quote_ident(new_constraint_name), quote_ident(column_name), target_table, quote_ident("id")
            ));
        }
    }
}

async fn apply_ddl(pool: &PgPool, statements: &[String]) -> Result<(), RuntimeError> {
    if statements.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await.map_err(RuntimeError::Schema)?;
    for stmt in statements {
        sqlx::query(stmt).execute(&mut *tx).await.map_err(RuntimeError::Schema)?;
    }
    tx.commit().await.map_err(RuntimeError::Schema)?;
    Ok(())
}

/// Columns that installing `entities` would drop or convert while they still
/// hold values, as `entity.column` descriptions. Empty columns lose nothing.
pub async fn data_loss(
    pool: &PgPool,
    app_id: &str,
    entities: &[EntityContract],
    pk_types: &HashMap<String, String>,
) -> Result<Vec<String>, RuntimeError> {
    let mut lost = Vec::new();
    for entity in entities {
        let db_columns = introspect_table(pool, app_id, &entity.entity_name).await?;
        if db_columns.is_empty() {
            continue;
        }
        let diff = compute_diff(app_id, &entity.entity_name, &db_columns, &entity.fields, pk_types);
        for change in &diff.changes {
            let (column, effect) = match change {
                ColumnDiff::Drop { column_name } => (column_name, "dropped".to_string()),
                ColumnDiff::AlterType { column_name, from_type, to_type } => {
                    (column_name, format!("converted from {from_type} to {to_type}"))
                }
                _ => continue,
            };
            let holds_values: bool = sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM {}.{} WHERE {} IS NOT NULL)",
                quote_ident(app_id),
                quote_ident(&entity.entity_name),
                quote_ident(column),
            ))
            .fetch_one(pool)
            .await
            .map_err(RuntimeError::Schema)?;
            if holds_values {
                lost.push(format!("{}.{column} holds values that would be {effect}", entity.entity_name));
            }
        }
    }
    Ok(lost)
}

pub async fn sync_schema(
    pool: &PgPool,
    app_id: &str,
    entities: &[EntityContract],
    pk_types: &HashMap<String, String>,
) -> Result<(), RuntimeError> {
    let mut has_type_changes = false;

    for entity in entities {
        let db_columns = introspect_table(pool, app_id, &entity.entity_name).await?;

        if db_columns.is_empty() {
            continue;
        }

        let diff = compute_diff(app_id, &entity.entity_name, &db_columns, &entity.fields, pk_types);

        if !diff.changes.is_empty() {
            has_type_changes |= diff.changes.iter().any(|c| matches!(c, ColumnDiff::AlterType { .. }));
            let stmts = generate_ddl(&diff);
            info!(
                table = %format!("{}.{}", app_id, entity.entity_name),
                changes = diff.changes.len(),
                statements = stmts.len(),
                "applying schema sync"
            );
            apply_ddl(pool, &stmts).await?;
        }

    }

    // Rules after every column: a rule may read any column of its entity, and
    // the whole app is preflighted before any constraint or index changes.
    crate::rules::reconcile(pool, app_id, entities).await?;

    // Invalidate sqlx prepared-statement caches after column type changes
    // to prevent stale parameter-type bindings (e.g. f64 sent as TEXT).
    if has_type_changes {
        let mut conns = Vec::new();
        while let Some(conn) = pool.try_acquire() {
            conns.push(conn);
        }
        for conn in &mut conns {
            conn.clear_cached_statements().await.ok();
        }
    }

    Ok(())
}

// ── Legacy rule identity ─────────────────────────────────────────────
//
// Declarative checks and indexes are compiled and reconciled by `crate::rules`
// (ADR 0010). What stays here is how older Cores named and tagged indexes, so
// objects they created can be recognized and adopted.

/// Stable hash of an index's DEFINITION (not its name): columns + per-column
/// sort/nulls/ops/expr, unique, method, partial predicate, storage params.
/// Same name + different definition → different hash → replace.
pub(crate) fn index_spec_hash(idx: &rootcx_types::IndexContract) -> String {
    use rootcx_types::IndexColumn;
    let mut s = String::new();
    s.push_str(if idx.unique { "u|" } else { "_|" });
    s.push_str(idx.using.as_deref().unwrap_or("btree"));
    s.push('|');
    for c in &idx.columns {
        match c {
            IndexColumn::Name(n) => s.push_str(n),
            IndexColumn::Spec(sp) => {
                for f in [&sp.column, &sp.expr, &sp.sort, &sp.nulls, &sp.ops] {
                    s.push_str(f.as_deref().unwrap_or(""));
                    s.push(':');
                }
            }
        }
        s.push(',');
    }
    s.push('|');
    s.push_str(idx.where_clause.as_deref().unwrap_or(""));
    s.push('|');
    for (k, v) in &idx.with {
        s.push_str(k);
        s.push('=');
        s.push_str(v);
        s.push(';');
    }
    fnv1a_hex(&s)
}

/// FNV-1a hex digest — the shared spec-hash primitive for indexes and checks.
fn fnv1a_hex(s: &str) -> String {
    let mut h = 0xcbf29ce484222325u64;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Deterministic index name when the manifest omits one: `ix_<entity>_<n>` with
/// a short hash of the full spec so two unnamed indexes never collide. Capped at
/// Postgres's 63-byte identifier limit.
pub(crate) fn resolve_index_name(entity: &str, idx: &rootcx_types::IndexContract) -> String {
    if let Some(n) = &idx.name {
        return n.clone();
    }
    use rootcx_types::IndexColumn;
    let parts: Vec<String> = idx.columns.iter().map(|c| match c {
        IndexColumn::Name(n) => n.clone(),
        IndexColumn::Spec(s) => s.column.clone().unwrap_or_else(|| "expr".into()),
    }).collect();
    let mut hash = 0u64;
    for b in format!("{:?}{}{:?}", parts, idx.unique, idx.where_clause).bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(b as u64);
    }
    let base = format!("ix_{entity}_{}{}", parts.join("_"), if idx.unique { "_uq" } else { "" });
    let suffix = format!("_{:x}", hash & 0xffffff);
    let max = 63 - suffix.len();
    format!("{}{}", base.chars().take(max).collect::<String>(), suffix)
}

pub async fn introspect_table(
    pool: &PgPool,
    schema_name: &str,
    table_name: &str,
) -> Result<Vec<DbColumn>, RuntimeError> {
    let fq = format!("{}.{}", quote_ident(schema_name), quote_ident(table_name));
    let exists: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'r'")
    .bind(schema_name)
    .bind(table_name)
    .fetch_optional(pool)
    .await
    .map_err(RuntimeError::Schema)?;

    if exists.is_none() {
        return Ok(vec![]);
    }

    let rows: Vec<(String, String, bool, Option<String>)> = sqlx::query_as(&format!(
        "SELECT \
            a.attname, \
            format_type(a.atttypid, a.atttypmod), \
            a.attnotnull, \
            pg_get_expr(d.adbin, d.adrelid) \
         FROM pg_attribute a \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE a.attrelid = '{fq}'::regclass \
           AND a.attnum > 0 \
           AND NOT a.attisdropped \
         ORDER BY a.attnum"
    ))
    .fetch_all(pool)
    .await
    .map_err(RuntimeError::Schema)?;

    let fk_rows: Vec<(String, String, String)> = sqlx::query_as(&format!(
        "SELECT a.attname, con.conname, con.confdeltype::text \
         FROM pg_constraint con \
         JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = ANY(con.conkey) \
         WHERE con.conrelid = '{fq}'::regclass AND con.contype = 'f'"
    ))
    .fetch_all(pool)
    .await
    .map_err(RuntimeError::Schema)?;

    let fk_map: HashMap<String, FkInfo> = fk_rows
        .into_iter()
        .map(|(col, name, rule)| (col, FkInfo { constraint_name: name, delete_rule: rule }))
        .collect();

    Ok(rows
        .into_iter()
        .map(|(name, pg_type, not_null, default_expr)| {
            let fk = fk_map.get(&name).cloned();
            DbColumn { name, pg_type, not_null, default_expr, fk }
        })
        .collect())
}

pub async fn list_tables_in_schema(pool: &PgPool, schema_name: &str) -> Result<Vec<String>, RuntimeError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT c.relname FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind = 'r' \
         ORDER BY c.relname",
    )
    .bind(schema_name)
    .fetch_all(pool)
    .await
    .map_err(RuntimeError::Schema)?;

    Ok(rows.into_iter().map(|(name,)| name).collect())
}

pub(crate) fn find_orphaned_tables(db_tables: &[String], manifest_entities: &[EntityContract]) -> Vec<String> {
    let manifest_names: HashSet<&str> = manifest_entities.iter().map(|e| e.entity_name.as_str()).collect();
    db_tables.iter().filter(|t| !manifest_names.contains(t.as_str())).cloned().collect()
}

fn column_diff_to_schema_change(entity: &str, diff: &ColumnDiff) -> SchemaChange {
    let (change_type, column, detail) = match diff {
        ColumnDiff::Add { field, pg_type } => ("add_column", &field.name, Some(pg_type.clone())),
        ColumnDiff::Drop { column_name } => ("drop_column", column_name, None),
        ColumnDiff::AlterType { column_name, from_type, to_type } => {
            ("alter_type", column_name, Some(format!("{from_type} → {to_type}")))
        }
        ColumnDiff::SetNotNull { column_name } => ("set_not_null", column_name, None),
        ColumnDiff::DropNotNull { column_name } => ("drop_not_null", column_name, None),
        ColumnDiff::SetDefault { column_name, default_sql } => ("set_default", column_name, Some(default_sql.clone())),
        ColumnDiff::DropDefault { column_name } => ("drop_default", column_name, None),
        ColumnDiff::ReplaceFkConstraint { column_name, delete_rule, .. } => {
            ("alter_fk_delete_rule", column_name, Some(delete_rule.clone()))
        }
    };
    SchemaChange { entity: entity.to_string(), change_type: change_type.to_string(), column: column.clone(), detail }
}

pub async fn verify_all(
    pool: &PgPool,
    app_id: &str,
    entities: &[EntityContract],
    pk_types: &HashMap<String, String>,
) -> Result<SchemaVerification, RuntimeError> {
    let mut changes = Vec::new();
    for entity in entities {
        let db_columns = introspect_table(pool, app_id, &entity.entity_name).await?;
        if db_columns.is_empty() {
            changes.push(SchemaChange {
                entity: entity.entity_name.clone(),
                change_type: "create_table".to_string(),
                column: String::new(),
                detail: Some(format!("{} fields", entity.fields.len())),
            });
            continue;
        }
        let diff = compute_diff(app_id, &entity.entity_name, &db_columns, &entity.fields, pk_types);
        changes.extend(diff.changes.iter().map(|c| column_diff_to_schema_change(&entity.entity_name, c)));
    }

    let db_tables = list_tables_in_schema(pool, app_id).await?;
    for table in find_orphaned_tables(&db_tables, entities) {
        changes.push(SchemaChange {
            entity: table,
            change_type: "drop_table".to_string(),
            column: String::new(),
            detail: None,
        });
    }

    changes.extend(verify_identity_indexes(pool, app_id, entities).await?);
    changes.extend(crate::rules::verify(pool, app_id, entities).await?);

    Ok(SchemaVerification { compliant: changes.is_empty(), changes })
}

async fn verify_identity_indexes(
    pool: &PgPool,
    app_id: &str,
    entities: &[EntityContract],
) -> Result<Vec<SchemaChange>, RuntimeError> {
    let mut changes = Vec::new();
    for entity in entities {
        let expected = identity_index_name(entity);
        let existing = list_identity_indexes(pool, app_id, &entity.entity_name).await?;

        if let Some(ref idx_name) = expected {
            if !existing.contains(idx_name) {
                changes.push(SchemaChange {
                    entity: entity.entity_name.clone(),
                    change_type: "add_identity_index".to_string(),
                    column: entity.identity_key.clone().unwrap_or_default(),
                    detail: entity.identity_kind.clone(),
                });
            }
        }

        for name in &existing {
            if expected.as_ref() != Some(name) {
                changes.push(SchemaChange {
                    entity: entity.entity_name.clone(),
                    change_type: "drop_identity_index".to_string(),
                    column: name.clone(),
                    detail: None,
                });
            }
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rootcx_types::{FieldContract, FieldReference};
    use serde_json::json;

    fn db_col(name: &str, pg_type: &str, not_null: bool) -> DbColumn {
        DbColumn { name: name.to_string(), pg_type: pg_type.to_string(), not_null, default_expr: None, fk: None }
    }

    fn db_col_with_default(name: &str, pg_type: &str, not_null: bool, default: &str) -> DbColumn {
        DbColumn { name: name.to_string(), pg_type: pg_type.to_string(), not_null, default_expr: Some(default.to_string()), fk: None }
    }

    fn db_col_with_fk(name: &str, pg_type: &str, not_null: bool, fk_name: &str, delete_rule: &str) -> DbColumn {
        DbColumn {
            name: name.to_string(),
            pg_type: pg_type.to_string(),
            not_null,
            default_expr: None,
            fk: Some(FkInfo { constraint_name: fk_name.to_string(), delete_rule: delete_rule.to_string() }),
        }
    }

    fn mfield(name: &str, field_type: &str) -> FieldContract {
        FieldContract {
            name: name.to_string(),
            field_type: field_type.to_string(),
            precision: None,
            scale: None,
            required: false,
            default_value: None,
            enum_values: None,
            references: None,
            is_primary_key: None,
            on_delete: None,
            sensitive: false,
            owner: false,
        rules: Default::default(), unknown: Default::default(),
        }
    }

    fn empty_pk_types() -> HashMap<String, String> {
        HashMap::new()
    }

    fn find_diff<'a>(changes: &'a [ColumnDiff], pred: impl Fn(&ColumnDiff) -> bool) -> &'a ColumnDiff {
        changes.iter().find(|c| pred(c)).expect("expected diff not found")
    }

    fn mentity(name: &str, fields: Vec<FieldContract>) -> EntityContract {
        EntityContract { entity_name: name.to_string(), fields, share: None, identity_kind: None, identity_key: None, indexes: vec![], checks: vec![], derived_from: None, unknown: Default::default() }
    }

    // ── normalize / defaults ─────────────────────────────────────────

    #[test]
    fn normalize_all_types() {
        for (input, expected) in [
            ("TEXT", "text"),
            ("DOUBLE PRECISION", "double precision"),
            ("BOOLEAN", "boolean"),
            ("DATE", "date"),
            ("TIMESTAMPTZ", "timestamp with time zone"),
            ("JSONB", "jsonb"),
            ("UUID", "uuid"),
            ("TEXT[]", "text[]"),
            ("DOUBLE PRECISION[]", "double precision[]"),
            ("NUMERIC(24,8)", "numeric(24,8)"),
        ] {
            assert_eq!(normalize_pg_type(input), expected, "normalize({input})");
        }
    }

    #[test]
    fn defaults_match_cases() {
        assert!(defaults_match("'hello'", "'hello'"));
        assert!(defaults_match("'hello'::text", "'hello'"));
        assert!(defaults_match("42", "42"));
        assert!(defaults_match("42::double precision", "42"));
        assert!(!defaults_match("'old'", "'new'"));
        assert!(!defaults_match("'old'::text", "'new'"));
    }

    // ── compute_diff ─────────────────────────────────────────────────

    #[test]
    fn diff_no_changes() {
        let db = vec![db_col("name", "text", false)];
        let manifest = vec![mfield("name", "text")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        assert!(diff.changes.is_empty(), "expected no changes: {:?}", diff.changes);
    }

    #[test]
    fn diff_add_column() {
        let db = vec![db_col("name", "text", false)];
        let manifest = vec![mfield("name", "text"), mfield("email", "text")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        assert_eq!(diff.changes.len(), 1);
        match &diff.changes[0] {
            ColumnDiff::Add { field, pg_type } => {
                assert_eq!(field.name, "email");
                assert_eq!(pg_type, "TEXT");
            }
            other => panic!("expected Add, got: {other:?}"),
        }
    }

    #[test]
    fn diff_add_multiple_columns() {
        let db = vec![db_col("name", "text", false)];
        let manifest = vec![mfield("name", "text"), mfield("email", "text"), mfield("age", "number")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        let adds: Vec<_> = diff.changes.iter().filter(|c| matches!(c, ColumnDiff::Add { .. })).collect();
        assert_eq!(adds.len(), 2);
    }

    #[test]
    fn diff_drop_column() {
        let db = vec![db_col("name", "text", false), db_col("legacy", "text", false)];
        let manifest = vec![mfield("name", "text")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        assert_eq!(diff.changes.len(), 1);
        match &diff.changes[0] {
            ColumnDiff::Drop { column_name } => assert_eq!(column_name, "legacy"),
            other => panic!("expected Drop, got: {other:?}"),
        }
    }

    #[test]
    fn diff_protected_columns_never_dropped() {
        let db = vec![
            db_col("id", "uuid", true),
            db_col("created_at", "timestamp with time zone", true),
            db_col("updated_at", "timestamp with time zone", true),
            db_col("name", "text", false),
        ];
        let manifest = vec![mfield("name", "text")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        let drops: Vec<_> = diff.changes.iter().filter(|c| matches!(c, ColumnDiff::Drop { .. })).collect();
        assert!(drops.is_empty(), "protected columns should never be dropped: {drops:?}");
    }

    #[test]
    fn diff_alter_type_text_to_number() {
        let db = vec![db_col("score", "text", false)];
        let manifest = vec![mfield("score", "number")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        let alter = find_diff(&diff.changes, |c| matches!(c, ColumnDiff::AlterType { .. }));
        match alter {
            ColumnDiff::AlterType { from_type, to_type, .. } => {
                assert_eq!(from_type, "text");
                assert_eq!(to_type, "DOUBLE PRECISION");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn diff_alter_type_number_to_text() {
        let db = vec![db_col("score", "double precision", false)];
        let manifest = vec![mfield("score", "text")];
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        let alter = find_diff(&diff.changes, |c| matches!(c, ColumnDiff::AlterType { .. }));
        match alter {
            ColumnDiff::AlterType { from_type, to_type, .. } => {
                assert_eq!(from_type, "double precision");
                assert_eq!(to_type, "TEXT");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn diff_set_not_null() {
        let db = vec![db_col("email", "text", false)];
        let mut f = mfield("email", "text");
        f.required = true;
        let diff = compute_diff("app", "tbl", &db, &[f], &empty_pk_types());
        assert!(
            diff.changes.iter().any(|c| matches!(c, ColumnDiff::SetNotNull { column_name } if column_name == "email"))
        );
    }

    #[test]
    fn diff_drop_not_null() {
        let db = vec![db_col("email", "text", true)];
        let manifest = vec![mfield("email", "text")]; // required = false
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        assert!(
            diff.changes.iter().any(|c| matches!(c, ColumnDiff::DropNotNull { column_name } if column_name == "email"))
        );
    }

    #[test]
    fn diff_add_default() {
        let db = vec![db_col("status", "text", false)];
        let mut f = mfield("status", "text");
        f.default_value = Some(json!("N/A"));
        let diff = compute_diff("app", "tbl", &db, &[f], &empty_pk_types());
        assert!(diff.changes.iter().any(|c| matches!(c, ColumnDiff::SetDefault { column_name, default_sql }
                if column_name == "status" && default_sql == "'N/A'")));
    }

    #[test]
    fn diff_drop_default() {
        let db = vec![db_col_with_default("status", "text", false, "'old'::text")];
        let manifest = vec![mfield("status", "text")]; // no default
        let diff = compute_diff("app", "tbl", &db, &manifest, &empty_pk_types());
        assert!(
            diff.changes
                .iter()
                .any(|c| matches!(c, ColumnDiff::DropDefault { column_name } if column_name == "status"))
        );
    }

    #[test]
    fn diff_combined_changes() {
        // Column exists as "text, nullable, no default" but manifest wants "number, required, default 0"
        let db = vec![db_col("score", "text", false)];
        let mut f = mfield("score", "number");
        f.required = true;
        f.default_value = Some(json!(0));
        let diff = compute_diff("app", "tbl", &db, &[f], &empty_pk_types());
        assert!(diff.changes.iter().any(|c| matches!(c, ColumnDiff::AlterType { .. })));
        assert!(diff.changes.iter().any(|c| matches!(c, ColumnDiff::SetNotNull { .. })));
        assert!(diff.changes.iter().any(|c| matches!(c, ColumnDiff::SetDefault { .. })));
    }

    #[test]
    fn diff_entity_link_resolution() {
        let mut pk = HashMap::new();
        pk.insert("accounts".to_string(), "TEXT".to_string());
        let db = vec![]; // no columns = new column
        let mut f = mfield("account_id", "entity_link");
        f.references = Some(FieldReference { entity: "accounts".to_string(), field: "id".to_string() });
        let diff = compute_diff("app", "tbl", &db, &[f], &pk);
        match &diff.changes[0] {
            ColumnDiff::Add { pg_type, .. } => assert_eq!(pg_type, "TEXT"),
            other => panic!("expected Add, got: {other:?}"),
        }
    }

    #[test]
    fn compute_diff_empty_db_produces_adds_for_all_fields() {
        let fields = vec![mfield("name", "text"), mfield("email", "text")];
        let diff = compute_diff("app", "tbl", &[], &fields, &empty_pk_types());
        assert_eq!(diff.changes.len(), 2);
        assert!(
            diff.changes.iter().all(|c| matches!(c, ColumnDiff::Add { .. })),
            "all changes should be Add: {:?}",
            diff.changes
        );
    }

    // ── generate_ddl ─────────────────────────────────────────────────

    #[test]
    fn ddl_empty_diff() {
        let diff = TableDiff { schema_name: "app".into(), table_name: "tbl".into(), changes: vec![] };
        assert!(generate_ddl(&diff).is_empty());
    }

    #[test]
    fn ddl_add_column_format() {
        let diff = TableDiff {
            schema_name: "app".into(),
            table_name: "tbl".into(),
            changes: vec![ColumnDiff::Add { field: mfield("email", "text"), pg_type: "TEXT".into() }],
        };
        let stmts = generate_ddl(&diff);
        assert!(
            stmts.iter().any(|s| s.contains("ADD COLUMN IF NOT EXISTS") && s.contains("\"email\"") && s.contains("TEXT")),
            "stmts: {stmts:?}"
        );
    }

    #[test]
    fn ddl_drop_column_cascade() {
        let diff = TableDiff {
            schema_name: "app".into(),
            table_name: "tbl".into(),
            changes: vec![ColumnDiff::Drop { column_name: "legacy".into() }],
        };
        let stmts = generate_ddl(&diff);
        assert!(
            stmts.iter().any(|s| s.contains("DROP COLUMN IF EXISTS") && s.contains("\"legacy\"") && s.contains("CASCADE")),
            "stmts: {stmts:?}"
        );
    }

    #[test]
    fn ddl_alter_type_using() {
        let diff = TableDiff {
            schema_name: "app".into(),
            table_name: "tbl".into(),
            changes: vec![ColumnDiff::AlterType {
                column_name: "score".into(),
                from_type: "text".into(),
                to_type: "DOUBLE PRECISION".into(),
            }],
        };
        let stmts = generate_ddl(&diff);
        let stmt = &stmts[0];
        assert!(stmt.contains("ALTER COLUMN"), "stmt: {stmt}");
        assert!(stmt.contains("TYPE DOUBLE PRECISION"), "stmt: {stmt}");
        assert!(stmt.contains("USING"), "stmt: {stmt}");
    }

    #[test]
    fn ddl_alter_type_to_decimal_tolerates_empty_text_values() {
        let diff = TableDiff {
            schema_name: "app".into(),
            table_name: "tbl".into(),
            changes: vec![ColumnDiff::AlterType {
                column_name: "price".into(),
                from_type: "text".into(),
                to_type: "NUMERIC(19,4)".into(),
            }],
        };

        let statements = generate_ddl(&diff);
        assert_eq!(statements.len(), 1, "{statements:?}");
        assert!(
            statements[0].contains("USING NULLIF(\"price\"::text, '')::NUMERIC(19,4)"),
            "{}",
            statements[0]
        );
    }

    #[test]
    fn ddl_statement_ordering() {
        // Column-level phases: alter type → add column → nullability → default →
        // drop column. (CHECKs are no longer column-diffs; they reconcile apart.)
        let diff = TableDiff {
            schema_name: "app".into(),
            table_name: "tbl".into(),
            changes: vec![
                ColumnDiff::AlterType {
                    column_name: "score".into(),
                    from_type: "text".into(),
                    to_type: "DOUBLE PRECISION".into(),
                },
                ColumnDiff::Add { field: mfield("email", "text"), pg_type: "TEXT".into() },
                ColumnDiff::SetNotNull { column_name: "name".into() },
                ColumnDiff::SetDefault { column_name: "role".into(), default_sql: "'user'".into() },
                ColumnDiff::Drop { column_name: "legacy".into() },
            ],
        };
        let stmts = generate_ddl(&diff);
        let alter_type_pos = stmts.iter().position(|s| s.contains("TYPE DOUBLE PRECISION")).unwrap();
        let add_col_pos = stmts.iter().position(|s| s.contains("ADD COLUMN")).unwrap();
        let set_not_null_pos = stmts.iter().position(|s| s.contains("SET NOT NULL")).unwrap();
        let set_default_pos = stmts.iter().position(|s| s.contains("SET DEFAULT")).unwrap();
        let drop_col_pos = stmts.iter().position(|s| s.contains("DROP COLUMN")).unwrap();

        assert!(alter_type_pos < add_col_pos, "ALTER TYPE before ADD COLUMN");
        assert!(add_col_pos < set_not_null_pos, "ADD COLUMN before SET NOT NULL");
        assert!(set_not_null_pos < set_default_pos, "SET NOT NULL before SET DEFAULT");
        assert!(set_default_pos < drop_col_pos, "SET DEFAULT before DROP COLUMN");
    }

    // ── column_diff_to_schema_change ─────────────────────────────────

    #[test]
    fn column_diff_to_schema_change_all_variants() {
        let cases: Vec<(ColumnDiff, &str, &str, Option<&str>)> = vec![
            (
                ColumnDiff::Add { field: mfield("email", "text"), pg_type: "TEXT".into() },
                "add_column",
                "email",
                Some("TEXT"),
            ),
            (ColumnDiff::Drop { column_name: "legacy".into() }, "drop_column", "legacy", None),
            (
                ColumnDiff::AlterType {
                    column_name: "score".into(),
                    from_type: "text".into(),
                    to_type: "DOUBLE PRECISION".into(),
                },
                "alter_type",
                "score",
                Some("text → DOUBLE PRECISION"),
            ),
            (ColumnDiff::SetNotNull { column_name: "email".into() }, "set_not_null", "email", None),
            (ColumnDiff::DropNotNull { column_name: "email".into() }, "drop_not_null", "email", None),
            (
                ColumnDiff::SetDefault { column_name: "status".into(), default_sql: "'active'".into() },
                "set_default",
                "status",
                Some("'active'"),
            ),
            (ColumnDiff::DropDefault { column_name: "status".into() }, "drop_default", "status", None),
            (
                ColumnDiff::ReplaceFkConstraint {
                    column_name: "list_id".into(),
                    old_constraint_name: "fk_old".into(),
                    new_constraint_name: "fk_new".into(),
                    target_table: "\"app\".\"lists\"".into(),
                    delete_rule: "CASCADE".into(),
                },
                "alter_fk_delete_rule",
                "list_id",
                Some("CASCADE"),
            ),
        ];

        for (diff, expected_type, expected_col, expected_detail) in cases {
            let sc = column_diff_to_schema_change("tbl", &diff);
            assert_eq!(sc.entity, "tbl");
            assert_eq!(sc.change_type, expected_type, "diff: {diff:?}");
            assert_eq!(sc.column, expected_col, "diff: {diff:?}");
            assert_eq!(sc.detail.as_deref(), expected_detail, "diff: {diff:?}");
        }
    }

    // ── orphaned tables ──────────────────────────────────────────────

    #[test]
    fn find_orphaned_tables_detects_removed_entity() {
        let db_tables = vec!["tasks".to_string(), "notes".to_string()];
        let entities = vec![mentity("tasks", vec![mfield("name", "text")])];
        let orphans = find_orphaned_tables(&db_tables, &entities);
        assert_eq!(orphans, vec!["notes"]);
    }

    #[test]
    fn find_orphaned_tables_no_orphans() {
        let db_tables = vec!["tasks".to_string()];
        let entities = vec![mentity("tasks", vec![mfield("name", "text")])];
        let orphans = find_orphaned_tables(&db_tables, &entities);
        assert!(orphans.is_empty());
    }

    #[test]
    fn find_orphaned_tables_empty_manifest() {
        let db_tables = vec!["tasks".to_string(), "notes".to_string()];
        let entities: Vec<EntityContract> = vec![];
        let orphans = find_orphaned_tables(&db_tables, &entities);
        assert_eq!(orphans, vec!["tasks", "notes"]);
    }

    #[test]
    fn find_orphaned_tables_empty_db() {
        let db_tables: Vec<String> = vec![];
        let entities = vec![mentity("tasks", vec![mfield("name", "text")])];
        let orphans = find_orphaned_tables(&db_tables, &entities);
        assert!(orphans.is_empty());
    }

    // ── FK delete rule sync ─────────────────────────────────────────

    fn entity_link_field(name: &str, target: &str, required: bool, on_delete: Option<rootcx_types::OnDeletePolicy>) -> FieldContract {
        FieldContract {
            name: name.to_string(),
            field_type: "entity_link".to_string(),
            precision: None,
            scale: None,
            required,
            default_value: None,
            enum_values: None,
            references: Some(FieldReference { entity: target.to_string(), field: "id".to_string() }),
            sensitive: false,
            owner: false,
            is_primary_key: None,
            on_delete,
            rules: Default::default(), unknown: Default::default(),
        }
    }

    #[test]
    fn diff_fk_delete_rule_change() {
        use rootcx_types::OnDeletePolicy;
        let cases: Vec<(&str, Option<OnDeletePolicy>, bool, &str)> = vec![
            ("n", Some(OnDeletePolicy::Cascade),  false, "CASCADE"),
            ("n", Some(OnDeletePolicy::Restrict), false, "RESTRICT"),
            ("c", Some(OnDeletePolicy::SetNull),  false, "SET NULL"),
            ("c", Some(OnDeletePolicy::Restrict), true,  "RESTRICT"),
            ("r", Some(OnDeletePolicy::Cascade),  true,  "CASCADE"),
            ("n", None,                           true,  "RESTRICT"),
            ("r", None,                           false, "SET NULL"),
        ];
        for (db_rule, on_delete, required, expected_clause) in &cases {
            let db = vec![db_col_with_fk("list_id", "uuid", *required, "fk_app_items_list_id_lists", db_rule)];
            let manifest = vec![entity_link_field("list_id", "lists", *required, *on_delete)];
            let mut pk = HashMap::new();
            pk.insert("lists".to_string(), "UUID".to_string());
            let diff = compute_diff("app", "items", &db, &manifest, &pk);
            let fk_change = diff.changes.iter().find(|c| matches!(c, ColumnDiff::ReplaceFkConstraint { .. }));
            assert!(fk_change.is_some(),
                "db_rule={db_rule}, on_delete={on_delete:?}, required={required}: expected ReplaceFkConstraint");
            match fk_change.unwrap() {
                ColumnDiff::ReplaceFkConstraint { delete_rule, old_constraint_name, .. } => {
                    assert_eq!(delete_rule, *expected_clause,
                        "db_rule={db_rule}, on_delete={on_delete:?}: expected {expected_clause}");
                    assert_eq!(old_constraint_name, "fk_app_items_list_id_lists");
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn diff_fk_delete_rule_no_change() {
        use rootcx_types::OnDeletePolicy;
        let cases: Vec<(&str, Option<OnDeletePolicy>, bool)> = vec![
            ("c", Some(OnDeletePolicy::Cascade), true),
            ("n", Some(OnDeletePolicy::SetNull), false),
            ("r", Some(OnDeletePolicy::Restrict), true),
            ("n", None, false),
            ("r", None, true),
        ];
        for (db_rule, on_delete, required) in &cases {
            let db = vec![db_col_with_fk("list_id", "uuid", *required, "fk_app_items_list_id_lists", db_rule)];
            let manifest = vec![entity_link_field("list_id", "lists", *required, *on_delete)];
            let mut pk = HashMap::new();
            pk.insert("lists".to_string(), "UUID".to_string());
            let diff = compute_diff("app", "items", &db, &manifest, &pk);
            let fk_changes: Vec<_> = diff.changes.iter()
                .filter(|c| matches!(c, ColumnDiff::ReplaceFkConstraint { .. }))
                .collect();
            assert!(fk_changes.is_empty(),
                "db_rule={db_rule}, on_delete={on_delete:?}, required={required}: expected no FK change, got: {fk_changes:?}");
        }
    }

    #[test]
    fn diff_fk_no_existing_fk_skips() {
        use rootcx_types::OnDeletePolicy;
        let db = vec![db_col("list_id", "uuid", true)];
        let manifest = vec![entity_link_field("list_id", "lists", true, Some(OnDeletePolicy::Cascade))];
        let mut pk = HashMap::new();
        pk.insert("lists".to_string(), "UUID".to_string());
        let diff = compute_diff("app", "items", &db, &manifest, &pk);
        assert!(
            !diff.changes.iter().any(|c| matches!(c, ColumnDiff::ReplaceFkConstraint { .. })),
            "no existing FK in DB → should not produce ReplaceFkConstraint"
        );
    }

    // ── declarative indexes ──────────────────────────────────────────

    use rootcx_types::{IndexColumn, IndexContract};

    fn idx(columns: Vec<IndexColumn>) -> IndexContract {
        IndexContract { columns, ..Default::default() }
    }
    fn col(name: &str) -> IndexColumn { IndexColumn::Name(name.into()) }

    #[test]
    fn index_spec_hash_reflects_definition() {
        let base = idx(vec![col("a"), col("b")]);
        let h = index_spec_hash(&base);
        assert_eq!(h, index_spec_hash(&base.clone()), "same spec → same hash");
        // every definitional axis must move the hash
        let mut uq = base.clone(); uq.unique = true;
        assert_ne!(index_spec_hash(&uq), h, "unique changes hash");
        let mut cols = base.clone(); cols.columns = vec![col("a")];
        assert_ne!(index_spec_hash(&cols), h, "columns change hash");
        let mut whr = base.clone(); whr.where_clause = Some("a IS NOT NULL".into());
        assert_ne!(index_spec_hash(&whr), h, "where changes hash");
        let mut using = base.clone(); using.using = Some("gin".into());
        assert_ne!(index_spec_hash(&using), h, "method changes hash");
        let mut with = base.clone(); with.with.insert("fillfactor".into(), "70".into());
        assert_ne!(index_spec_hash(&with), h, "storage params change hash");
        // name is NOT part of the hash (it's the key, not the definition)
        let mut named = base.clone(); named.name = Some("whatever".into());
        assert_eq!(index_spec_hash(&named), h, "name is not part of the spec hash");
    }

    #[test]
    fn index_name_derivation_deterministic_and_capped() {
        let i = idx(vec![col("last_name"), col("first_name")]);
        let a = resolve_index_name("person", &i);
        let b = resolve_index_name("person", &i);
        assert_eq!(a, b, "auto name must be deterministic");
        assert!(a.starts_with("ix_person_last_name_first_name"), "{a}");
        assert!(a.len() <= 63, "must respect pg identifier limit: {a}");
        // explicit name wins
        let mut named = i.clone(); named.name = Some("custom".into());
        assert_eq!(resolve_index_name("person", &named), "custom");
        // unique changes the derived name
        let mut uq = i.clone(); uq.unique = true;
        assert_ne!(resolve_index_name("person", &uq), a);
    }

    #[test]
    fn ddl_replace_fk_constraint() {
        let diff = TableDiff {
            schema_name: "app".into(),
            table_name: "items".into(),
            changes: vec![ColumnDiff::ReplaceFkConstraint {
                column_name: "list_id".into(),
                old_constraint_name: "fk_old".into(),
                new_constraint_name: "fk_new".into(),
                target_table: "\"app\".\"lists\"".into(),
                delete_rule: "CASCADE".into(),
            }],
        };
        let stmts = generate_ddl(&diff);
        assert_eq!(stmts.len(), 2, "expected DROP + ADD: {stmts:?}");
        assert!(stmts[0].contains("DROP CONSTRAINT IF EXISTS") && stmts[0].contains("\"fk_old\""),
            "first stmt should drop old FK: {}", stmts[0]);
        assert!(stmts[1].contains("ADD CONSTRAINT") && stmts[1].contains("ON DELETE CASCADE"),
            "second stmt should create new FK: {}", stmts[1]);
    }

}
