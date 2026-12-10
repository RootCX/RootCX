//! What a change does to an app's stored data, read from Git alone: a pull
//! request needs neither a Core nor a deploy key to know it. Without data to
//! look at, every dropped or converted column counts as a loss; Core checks the
//! values it really holds when the release is deployed.

use std::fmt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use rootcx_types::{AppManifest, EntityContract, FieldContract};

pub fn run(base: &str, accept_data_loss: bool) -> Result<()> {
    check(&std::env::current_dir()?, base, accepts_data_loss(accept_data_loss))
}

/// `--accept-data-loss`, or `ROOTCX_ACCEPT_DATA_LOSS=true` from a pipeline.
pub fn accepts_data_loss(flag: bool) -> bool {
    flag || std::env::var("ROOTCX_ACCEPT_DATA_LOSS").as_deref() == Ok("true")
}

fn check(dir: &Path, base: &str, accept_data_loss: bool) -> Result<()> {
    let after = std::fs::read(dir.join("manifest.json")).with_context(|| format!("no manifest.json in {}", dir.display()))?;
    let after: AppManifest = serde_json::from_slice(&after).context("invalid manifest.json")?;
    let before = manifest_at(dir, base)?.map(|m| m.data_contract).unwrap_or_default();

    let changes = compare(&before, &after.data_contract);
    if changes.is_empty() {
        println!("✓ no data change since {base}");
        return Ok(());
    }
    for change in &changes {
        println!("{change}");
    }
    let losses = changes.iter().filter(|c| c.loses_data()).count();
    if losses > 0 && !accept_data_loss {
        bail!("{losses} change(s) can lose stored data. If that is intended, pass --accept-data-loss");
    }
    Ok(())
}

/// The manifest committed at `base`, or `None` when the app is new there.
fn manifest_at(dir: &Path, base: &str) -> Result<Option<AppManifest>> {
    // A ref is never an option: `git show --output=…` would write files.
    if base.starts_with('-') {
        bail!("invalid Git ref {base}");
    }
    let git = |args: &[&str]| Command::new("git").args(args).current_dir(dir).output().context("run git");
    let commit = git(&["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")])?;
    if !commit.status.success() {
        bail!("{base} is not a commit of this repository: fetch it first, CI checkouts are often shallow");
    }
    let commit = String::from_utf8_lossy(&commit.stdout).trim().to_string();
    let shown = git(&["show", &format!("{commit}:./manifest.json")])?;
    if !shown.status.success() {
        return Ok(None);
    }
    serde_json::from_slice(&shown.stdout).map(Some).with_context(|| format!("invalid manifest.json at {base}"))
}

#[derive(Debug, PartialEq)]
enum Change {
    NewEntity(String),
    /// Core keeps the table of an entity removed from the manifest.
    KeptEntity(String),
    NewField { column: String, kind: String },
    DroppedField(String),
    Retyped { column: String, from: String, to: String },
}

impl Change {
    fn loses_data(&self) -> bool {
        matches!(self, Change::DroppedField(_) | Change::Retyped { .. })
    }
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::NewEntity(e) => write!(f, "+ {e}"),
            Change::KeptEntity(e) => write!(f, "  {e}: removed from the manifest, its table and data are kept"),
            Change::NewField { column, kind } => write!(f, "+ {column} ({kind})"),
            Change::DroppedField(c) => write!(f, "- {c}: dropped with its values (data loss)"),
            Change::Retyped { column, from, to } => {
                write!(f, "~ {column}: {from} → {to}, values that do not convert are lost (data loss)")
            }
        }
    }
}

fn compare(before: &[EntityContract], after: &[EntityContract]) -> Vec<Change> {
    let mut changes = Vec::new();
    for entity in after {
        let Some(old) = before.iter().find(|e| e.entity_name == entity.entity_name) else {
            changes.push(Change::NewEntity(entity.entity_name.clone()));
            continue;
        };
        let column = |field: &FieldContract| format!("{}.{}", entity.entity_name, field.name);
        for field in &entity.fields {
            match old.fields.iter().find(|f| f.name == field.name) {
                None => changes.push(Change::NewField { column: column(field), kind: kind(field) }),
                Some(was) if kind(was) != kind(field) => {
                    changes.push(Change::Retyped { column: column(field), from: kind(was), to: kind(field) })
                }
                Some(_) => {}
            }
        }
        for was in old.fields.iter().filter(|w| !entity.fields.iter().any(|f| f.name == w.name)) {
            if !rootcx_types::SYSTEM_FIELDS.contains(&was.name.as_str()) {
                changes.push(Change::DroppedField(column(was)));
            }
        }
    }
    for old in before.iter().filter(|o| !after.iter().any(|e| e.entity_name == o.entity_name)) {
        changes.push(Change::KeptEntity(old.entity_name.clone()));
    }
    changes
}

fn kind(field: &FieldContract) -> String {
    match (field.precision, field.scale) {
        (Some(p), Some(s)) => format!("{}({p},{s})", field.field_type),
        (Some(p), None) => format!("{}({p})", field.field_type),
        _ => field.field_type.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entities(value: serde_json::Value) -> Vec<EntityContract> {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_dropped_or_converted_columns_lose_data() {
        let before = entities(json!([
            { "entityName": "items", "fields": [
                { "name": "name", "type": "text" },
                { "name": "notes", "type": "text" },
                { "name": "price", "type": "decimal", "precision": 10, "scale": 2 },
            ]},
            { "entityName": "legacy", "fields": [{ "name": "x", "type": "text" }] },
        ]));
        let cases = [
            ("unchanged", json!([{ "name": "name", "type": "text" }, { "name": "notes", "type": "text" }, { "name": "price", "type": "decimal", "precision": 10, "scale": 2 }]), vec![]),
            ("field added", json!([{ "name": "name", "type": "text" }, { "name": "notes", "type": "text" }, { "name": "price", "type": "decimal", "precision": 10, "scale": 2 }, { "name": "email", "type": "text" }]), vec![]),
            ("field dropped", json!([{ "name": "name", "type": "text" }, { "name": "price", "type": "decimal", "precision": 10, "scale": 2 }]), vec!["items.notes"]),
            ("type changed", json!([{ "name": "name", "type": "text" }, { "name": "notes", "type": "number" }, { "name": "price", "type": "decimal", "precision": 10, "scale": 2 }]), vec!["items.notes"]),
            ("precision changed", json!([{ "name": "name", "type": "text" }, { "name": "notes", "type": "text" }, { "name": "price", "type": "decimal", "precision": 8, "scale": 2 }]), vec!["items.price"]),
        ];
        for (label, fields, expected) in cases {
            // `legacy` leaves the manifest in every case: Core keeps its table.
            let after = entities(json!([{ "entityName": "items", "fields": fields }, { "entityName": "added", "fields": [] }]));
            let lost: Vec<String> = compare(&before, &after)
                .into_iter()
                .filter(Change::loses_data)
                .map(|c| match c {
                    Change::DroppedField(col) | Change::Retyped { column: col, .. } => col,
                    other => panic!("{label}: {other} counted as a loss"),
                })
                .collect();
            assert_eq!(lost, expected, "{label}");
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn manifest(fields: serde_json::Value) -> String {
        json!({ "appId": "shop", "name": "shop", "version": "1.0.0",
                "dataContract": [{ "entityName": "items", "fields": fields }] })
        .to_string()
    }

    #[test]
    fn a_committed_column_dropped_in_the_working_tree_fails_unless_accepted() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("manifest.json"), manifest(json!([{ "name": "notes", "type": "text" }]))).unwrap();
        git(dir.path(), &["add", "manifest.json"]);
        git(dir.path(), &["commit", "-qm", "v1"]);
        std::fs::write(dir.path().join("manifest.json"), manifest(json!([]))).unwrap();

        let refused = check(dir.path(), "HEAD", false).unwrap_err().to_string();
        assert!(refused.contains("--accept-data-loss"), "{refused}");
        check(dir.path(), "HEAD", true).expect("an accepted loss passes");
    }

    #[test]
    fn the_base_ref_must_exist_but_may_predate_the_app() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "before the app"]);
        std::fs::write(dir.path().join("manifest.json"), manifest(json!([{ "name": "notes", "type": "text" }]))).unwrap();

        check(dir.path(), "HEAD", false).expect("a new app loses nothing");
        for base in ["missing", "--output=x"] {
            let err = check(dir.path(), base, false).unwrap_err().to_string();
            assert!(err.contains(base), "{base}: {err}");
        }
    }
}
