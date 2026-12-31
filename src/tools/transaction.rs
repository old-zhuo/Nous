//! Optimistic file edits. Stage and sync outside the commit gate. Only the
//! original-content check and atomic replacement serialize Nous writers.
use super::*;
use crate::attachments::identity;
use std::io::Read;

struct Original {
    text: String,
    stamp: String,
    permissions: fs::Permissions,
}

impl Original {
    fn read(mut file: fs::File) -> Result<Self> {
        let stamp = identity(&file)?;
        let permissions = file.metadata()?.permissions();
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        ensure!(identity(&file)? == stamp, "concurrent change; read again");
        Ok(Self {
            text,
            stamp,
            permissions,
        })
    }
    fn verify(&self, path: &Path) -> Result<()> {
        ensure!(!path.is_symlink(), "concurrent change; read again");
        let mut options = fs::File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
            // Exclude in-place writers while checking. Windows replacement
            // requires closing this handle before persist.
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        }
        let mut file = options.open(path)?;
        let mut current = String::new();
        file.read_to_string(&mut current)?;
        ensure!(
            current == self.text
                && !path.is_symlink()
                && identity(&fs::File::open(path)?)? == self.stamp,
            "concurrent change; read again"
        );
        Ok(())
    }
}

pub(super) struct Write<'a> {
    path: &'a Path,
    before: Option<Original>,
    after: String,
}
impl<'a> Write<'a> {
    pub(super) fn prepare(path: &'a Path, op: &str, args: &Value) -> Result<Self> {
        let before = match fs::File::open(path) {
            Ok(file) => Some(Original::read(file)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let after = match op {
            "write" => arg(args, "content")?.to_owned(),
            "edit" => {
                let original = &before.as_ref().context("file does not exist")?.text;
                let from = arg(args, "old")?;
                let to = arg(args, "new")?;
                let at = original.find(from).context("old text must match once")?;
                ensure!(
                    !from.is_empty() && original.rfind(from) == Some(at),
                    "old text must match once"
                );
                let mut result = String::with_capacity(original.len() - from.len() + to.len());
                result.push_str(&original[..at]);
                result.push_str(to);
                result.push_str(&original[at + from.len()..]);
                result
            }
            _ => anyhow::bail!("Unsupported file operation"),
        };
        Ok(Self {
            path,
            before,
            after,
        })
    }
    pub(super) fn commit(
        self,
        display: &str,
        cancel: &CancellationToken,
    ) -> Result<(String, &'static str)> {
        ensure!(!cancel.is_cancelled(), "cancelled");
        let parent = self.path.parent().context("invalid file")?;
        fs::create_dir_all(parent)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        if let Some(old) = &self.before {
            staged.as_file().set_permissions(old.permissions.clone())?
        }
        std::io::Write::write_all(&mut staged, self.after.as_bytes())?;
        staged.as_file().sync_all()?;
        {
            // External applications are independent writers and may still
            // change a file after verification. Never retry an ambiguous edit.
            static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _gate = COMMIT.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(old) = &self.before {
                old.verify(self.path)?;
                ensure!(!cancel.is_cancelled(), "cancelled");
                staged.persist(self.path)?;
            } else {
                ensure!(!cancel.is_cancelled(), "cancelled");
                staged.persist_noclobber(self.path)?;
            }
        }
        let kind = match self.before.as_ref() {
            None => "created",
            Some(old) if old.text == self.after => "unchanged",
            _ => "modified",
        };
        let prev = self.before.as_ref().map_or("", |old| old.text.as_str());
        let patch = if prev.len() + self.after.len() < 500_000 {
            similar::TextDiff::from_lines(prev, &self.after)
                .unified_diff()
                .context_radius(2)
                .header(display, display)
                .to_string()
        } else {
            String::new()
        };
        Ok((
            format!(
                "{} bytes written to {display}\n{}",
                self.after.len(),
                clip(&patch, 16000)
            ),
            kind,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn equal_text_in_a_replaced_file_still_requires_a_fresh_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("report");
        fs::write(&path, "same")?;
        let tx = Write::prepare(&path, "edit", &json!({"old":"same","new":"overwritten"}))?;
        fs::rename(&path, dir.path().join("original"))?;
        fs::write(&path, "same")?;
        let result = tx.commit("report", &CancellationToken::new());
        assert!(result.is_err(), "a replaced target was overwritten");
        assert_eq!(fs::read_to_string(&path)?, "same");
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }
    #[test]
    fn stale_edit_and_cancel_do_not_overwrite_new_content() -> Result<()> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("notes");
        fs::write(&path, "a")?;
        let tx = |to: &str| Write::prepare(&path, "edit", &json!({"old":"a","new":to}));
        let one = tx("first")?;
        let two = tx("second")?;
        let token = CancellationToken::new();
        one.commit("notes", &token)?;
        assert!(
            two.commit("notes", &token)
                .unwrap_err()
                .to_string()
                .contains("concurrent change")
        );
        let three = Write::prepare(&path, "write", &json!({"content":"late"}))?;
        fs::write(&path, "external")?;
        assert!(three.commit("notes", &token).is_err());
        let four = Write::prepare(&path, "write", &json!({"content":"cancelled"}))?;
        token.cancel();
        assert!(four.commit("notes", &token).is_err());
        assert_eq!(fs::read_to_string(path)?, "external");
        assert_eq!(fs::read_dir(d.path())?.count(), 1);
        Ok(())
    }
    #[test]
    fn concurrent_creation_has_exactly_one_winner() -> Result<()> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("new");
        let prepare = |v: &str| Write::prepare(&path, "write", &json!({"content":v}));
        let a = prepare("a")?;
        let b = prepare("b")?;
        std::thread::scope(|scope| {
            let run = |t: Write| t.commit("new", &CancellationToken::new()).is_ok();
            let first = scope.spawn(move || run(a));
            assert_ne!(run(b), first.join().unwrap());
        });
        assert!(matches!(fs::read_to_string(path)?.as_str(), "a" | "b"));
        Ok(())
    }
}

// Modified for Nous.
