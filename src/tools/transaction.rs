//! Optimistic file edits. Stage and sync outside the commit gate. Only the
//! original-content check and atomic replacement serialize Nous writers.
use super::*;

pub(super) struct Write<'a> {
    path: &'a Path,
    before: Option<String>,
    after: String,
}
impl<'a> Write<'a> {
    pub(super) fn prepare(path: &'a Path, op: &str, args: &Value) -> Result<Self> {
        let before = match fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let after = match op {
            "write" => arg(args, "content")?.to_owned(),
            "edit" => {
                let original = before.as_deref().context("file does not exist")?;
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
        if self.before.is_some() {
            staged
                .as_file()
                .set_permissions(fs::metadata(self.path)?.permissions())?
        }
        std::io::Write::write_all(&mut staged, self.after.as_bytes())?;
        staged.as_file().sync_all()?;
        {
            // External applications are independent writers and may still
            // change a file after verification. Never retry an ambiguous edit.
            static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _gate = COMMIT.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(old) = &self.before {
                ensure!(
                    !self.path.is_symlink() && fs::read_to_string(self.path)? == *old,
                    "concurrent change; read again"
                );
                ensure!(!cancel.is_cancelled(), "cancelled");
                staged.persist(self.path)?;
            } else {
                ensure!(!cancel.is_cancelled(), "cancelled");
                staged.persist_noclobber(self.path)?;
            }
        }
        let kind = match self.before.as_ref() {
            None => "created",
            Some(old) if old == &self.after => "unchanged",
            _ => "modified",
        };
        let prev = self.before.as_deref().unwrap_or("");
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
        token.cancel();
        assert!(three.commit("notes", &token).is_err());
        assert_eq!(fs::read_to_string(path)?, "first");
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
