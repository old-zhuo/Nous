//! Content evidence for explicitly named delivery files. No recursive scans,
//! Git filters, external commands, or reads under the Host admission lock.
use crate::*;
use std::{collections::BTreeMap, io::Read, path::Path};

pub(crate) type Scopes = BTreeMap<String, Vec<String>>;
pub(crate) type Stamps = BTreeMap<String, String>;

#[derive(Default)]
pub(crate) struct Delivery {
    pub git: Option<GitVersion>,
    pub stamps: Stamps,
}

pub(crate) fn valid(files: &[String]) -> bool {
    !files.is_empty()
        && files.len() <= 32
        && files.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 512
                && !p.contains(['\\', ':', '\0'])
                && p.split('/').all(|s| !matches!(s, "" | "." | ".."))
        })
}

pub(crate) fn parse(args: &Value) -> Result<Vec<String>> {
    let Some(paths) = args.get("artifacts") else {
        return Ok(vec![]);
    };
    let files: Vec<String> = serde_json::from_value(paths.clone())?;
    ensure!(valid(&files), "Expected 1-32 exact relative artifact paths");
    Ok(files)
}

pub(crate) fn stamp(root: &str, paths: &[String]) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use ring::digest::{Context, SHA256};
    if !valid(paths) {
        return None;
    }
    let mut remaining = 32 * 1024 * 1024_u64;
    let mut hash = Context::new(&SHA256);
    let mut buf = [0; 32768];
    for file in paths {
        let path = tools::policy::checked_path(Path::new(root), file, false).ok()?;
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        remaining = remaining.checked_sub(meta.len())?;
        let mut f = std::fs::File::open(path).ok()?;
        hash.update(&(file.len() as u64).to_le_bytes());
        hash.update(file.as_bytes());
        hash.update(&meta.len().to_le_bytes());
        let mut seen = 0;
        loop {
            let n = f.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            seen += n as u64;
            if seen > meta.len() {
                return None;
            }
            hash.update(&buf[..n]);
        }
        if seen != meta.len() {
            return None;
        }
    }
    Some(STANDARD.encode(hash.finish().as_ref()))
}

pub(crate) fn capture(path: &str, scopes: &Scopes) -> Stamps {
    scopes
        .iter()
        .filter_map(|(id, paths)| stamp(path, paths).map(|s| (id.clone(), s)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evidence_is_bound_to_path_bytes_and_scope() -> Result<()> {
        let root = tempfile::tempdir()?;
        let s = root.path().to_str().unwrap();
        let paths = vec!["a".to_string()];
        assert!(stamp(s, &paths).is_none());
        assert!(!valid(&["../outside".into()]));
        assert!(!valid(&["a\\b".into()]));
        for name in ["a", "b"] {
            std::fs::write(root.path().join(name), [0, 255])?;
        }
        let first = stamp(s, &paths).unwrap();
        assert_ne!(first, stamp(s, &["b".into()]).unwrap());
        std::fs::write(root.path().join("a"), [0, 254])?;
        assert_ne!(first, stamp(s, &paths).unwrap());
        std::fs::File::create(root.path().join("a"))?.set_len(32 * 1024 * 1024 + 1)?;
        assert!(stamp(s, &paths).is_none());
        Ok(())
    }
}
