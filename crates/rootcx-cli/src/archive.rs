use anyhow::Result;
use flate2::Compression;
use flate2::write::GzEncoder;
use std::path::Path;
use walkdir::WalkDir;

const EXCLUDE: &[&str] = &["node_modules", ".git", ".rootcx"];

/// Identical content packs to identical bytes, wherever and whenever it was
/// built, so a release digest identifies what it deploys.
pub fn pack_dir(root: &Path, rel: &Path) -> Result<Vec<u8>> {
    let full = root.join(rel);
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = tar::Builder::new(encoder);
    tar.mode(tar::HeaderMode::Deterministic);

    for entry in WalkDir::new(&full).sort_by_file_name().into_iter().filter_entry(|e| {
        !EXCLUDE.iter().any(|ex| e.file_name().to_string_lossy() == *ex)
    }) {
        let entry = entry?;
        let path = entry.path();
        if path == full {
            continue;
        }
        let rel_path = path.strip_prefix(&full)?;
        if entry.file_type().is_dir() {
            tar.append_dir(rel_path, path)?;
        } else if entry.file_type().is_file() {
            let mut f = std::fs::File::open(path)?;
            tar.append_file(rel_path, &mut f)?;
        }
    }

    let encoder = tar.into_inner()?;
    Ok(encoder.finish()?)
}

#[cfg(test)]
mod tests {
    use super::pack_dir;
    use flate2::read::GzDecoder;
    use std::collections::BTreeSet;
    use std::path::Path;

    fn entries(bytes: &[u8]) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut tar = tar::Archive::new(GzDecoder::new(bytes));
        for e in tar.entries().unwrap() {
            let e = e.unwrap();
            if e.header().entry_type().is_file() {
                out.insert(e.path().unwrap().to_string_lossy().into_owned());
            }
        }
        out
    }

    #[test]
    fn packs_files_relative_to_subdir() {
        let root = crate::testutil::scratch("archive-rel");
        crate::testutil::touch_with(&root, "backend/index.ts", "hello");
        crate::testutil::touch_with(&root, "backend/agent/system.md", "md");
        let tar = pack_dir(&root, Path::new("backend")).unwrap();
        let files = entries(&tar);
        assert!(files.contains("index.ts"), "got {files:?}");
        assert!(files.contains("agent/system.md"), "got {files:?}");
    }

    #[test]
    fn ships_the_lockfile_but_not_local_state() {
        let root = crate::testutil::scratch("archive-excl");
        crate::testutil::touch_with(&root, "backend/index.ts", "keep");
        crate::testutil::touch_with(&root, "backend/bun.lock", "pins");
        crate::testutil::touch_with(&root, "backend/node_modules/pkg/a.js", "nope");
        crate::testutil::touch_with(&root, "backend/.git/HEAD", "nope");
        crate::testutil::touch_with(&root, "backend/.rootcx/cache", "nope");
        let files = entries(&pack_dir(&root, Path::new("backend")).unwrap());
        assert_eq!(files, BTreeSet::from(["bun.lock".to_string(), "index.ts".to_string()]));
    }

    #[test]
    fn identical_content_packs_to_identical_bytes() {
        let pack = |tag: &str, order: [&str; 2], mtime: u64| {
            let root = crate::testutil::scratch(tag);
            for name in order {
                crate::testutil::touch_with(&root, &format!("dist/{name}"), name);
                let file = std::fs::File::options().write(true).open(root.join("dist").join(name)).unwrap();
                file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime)).unwrap();
            }
            pack_dir(&root, Path::new("dist")).unwrap()
        };
        // Different directories, creation order and timestamps: as on two CI runners.
        assert_eq!(pack("archive-a", ["a.js", "b.js"], 1), pack("archive-b", ["b.js", "a.js"], 2));
    }
}
