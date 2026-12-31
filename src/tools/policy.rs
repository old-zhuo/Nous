//! Policy is enforced by the Host. It constrains Nous tools, not arbitrary
//! native processes. Restrictive profiles therefore exclude native adapters.
use super::catalog::{Effect, Scope};
use super::*;

#[derive(Default, Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Observe,
    ReadOnly,
    WorkspaceEdit,
    Trusted,
}

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Harness {
    pub budget: budget::Limits,
    pub mode: Mode,
    pub deny: Vec<String>,
    pub confirm_changes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_idle_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_verification: Option<bool>,
}

impl Harness {
    pub(crate) fn read_only(effect: Effect) -> bool {
        matches!(
            effect,
            Effect::Read | Effect::Question | Effect::Child | Effect::Chat
        )
    }
    pub(crate) fn strict(&self) -> bool {
        matches!(self.mode, Mode::ReadOnly | Mode::WorkspaceEdit)
    }
    pub(crate) fn native(&self) -> bool {
        !self.strict() && !self.confirm_changes && self.deny.is_empty() && !self.budget.enabled()
    }
    pub(crate) fn permits(&self, scope: Scope, name: &str, effect: Effect) -> bool {
        if self.budget.enabled() && effect == Effect::Peer {
            return false;
        }
        if self.deny.iter().any(|d| d == name) || (scope.is_child() && self.confirm(effect)) {
            return false;
        }
        if !self.strict() {
            return true;
        }
        Self::read_only(effect) || (effect == Effect::Edit && self.mode == Mode::WorkspaceEdit)
    }
    pub(crate) fn confirm(&self, effect: Effect) -> bool {
        self.confirm_changes && matches!(effect, Effect::Edit | Effect::Shell | Effect::Extension)
    }
    pub(crate) fn extension(&self, name: &str, automatic: bool) -> bool {
        !self.strict()
            && !(automatic && self.confirm_changes)
            && !self.deny.iter().any(|d| d == name)
    }
}

pub(crate) fn same_extension(old: &Config, live: &Config, name: &str, slot: &str) -> bool {
    let find = |cfg: &Config| {
        cfg.extensions
            .iter()
            .position(|e| e.name == name && e.slot == slot)
    };
    find(old).zip(find(live)).is_some_and(|(i, j)| {
        let (a, b) = (&old.extensions[i], &live.extensions[j]);
        a.command == b.command && a.schema == b.schema
    })
}

// Top-level extension contract. Nested or provider-specific validation remains
// the responsibility of the extension.
pub(crate) fn extension_input(schema: &str, raw: &str) -> Result<()> {
    let schema: Value = serde_json::from_str(schema)?;
    let args: Value = serde_json::from_str(raw)?;
    let fields = args.as_object().context("Expected extension object")?;
    if let Some(req) = schema["required"].as_array() {
        for key in req {
            ensure!(
                fields.contains_key(key.as_str().context("Invalid required property")?),
                "Missing required extension argument"
            );
        }
    }
    for (key, value) in fields {
        let field = &schema["properties"][key];
        ensure!(
            !field.is_null() || schema["additionalProperties"] != false,
            "Unexpected extension argument"
        );
        let valid = match field["type"].as_str() {
            Some("string") => value.is_string(),
            Some("number") => value.is_number(),
            Some("integer") => value.is_i64() || value.is_u64(),
            Some("boolean") => value.is_boolean(),
            Some("object") => value.is_object(),
            Some("array") => value.is_array(),
            Some("null") => value.is_null(),
            _ => true,
        };
        ensure!(
            valid
                && field["enum"]
                    .as_array()
                    .is_none_or(|choices| choices.contains(value)),
            "Invalid extension argument"
        );
    }
    Ok(())
}

// Resolve before image probing and before creating any directories. Nonexistent
// descendants are allowed only for write. A symlink is never a creation prefix.
pub(crate) fn checked_path(root: &Path, file: &str, create: bool) -> Result<PathBuf> {
    use std::path::Component;
    let root = root.canonicalize()?;
    let supplied = Path::new(file);
    ensure!(
        !file.is_empty()
            && !supplied
                .components()
                .any(|p| matches!(p, Component::ParentDir)),
        "Use a workspace path"
    );
    let path = root.join(supplied);
    let relative = if supplied.is_absolute() {
        let mut check = path.as_path();
        while create && !check.try_exists()? && !check.is_symlink() {
            check = check.parent().context("Missing workspace")?;
        }
        let resolved = check.canonicalize()?;
        ensure!(resolved.starts_with(&root), "Path outside workspace");
        resolved
            .join(path.strip_prefix(check)?)
            .strip_prefix(&root)?
            .to_owned()
    } else {
        supplied.to_owned()
    };
    let mut current = root;
    for part in relative.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(s) => {
                #[cfg(windows)]
                ensure!(
                    !s.to_string_lossy().contains(':'),
                    "Expected workspace file"
                );
                current.push(s)
            }
            _ => anyhow::bail!("Use a workspace path"),
        }
        match current.symlink_metadata() {
            Ok(m) => {
                ensure!(!m.is_symlink(), "Workspace link not permitted");
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    ensure!(
                        m.file_attributes() & 0x400 == 0,
                        "Workspace link not permitted"
                    );
                }
            }
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(
        current.is_dir() || current.is_file() || (create && !current.try_exists()?),
        "Expected workspace file"
    );
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extension_shape_is_checked_before_command_dispatch() {
        let schema = r#"{"properties":{"k":{"type":"integer"}},"required":["k"],"additionalProperties":false}"#;
        assert!(extension_input(schema, r#"{"k":1}"#).is_ok());
        for bad in ["{}", r#"{"k":"1"}"#, r#"{"k":1,"extra":true}"#] {
            assert!(extension_input(schema, bad).is_err());
        }
    }
    #[test]
    fn narrow_profiles_never_grant_native_execution_or_follow_escape_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("project");
        fs::create_dir(&root)?;
        let outside = dir.path().join("private");
        fs::write(&outside, "outside")?;
        assert!(checked_path(&root, "../private", false).is_err());
        assert!(checked_path(&root, outside.to_str().unwrap(), false).is_err());
        assert!(!checked_path(&root, "ok/new", true)?.exists());
        assert!(!root.join("ok").exists());
        for mode in [Mode::ReadOnly, Mode::WorkspaceEdit] {
            let h = Harness {
                mode,
                ..Default::default()
            };
            assert!(!h.native());
            assert!(!h.extension("ctx", true));
            assert!(!h.permits(Scope::Project, "shell", Effect::Shell));
            assert_eq!(
                h.permits(Scope::Project, "edit", Effect::Edit),
                mode == Mode::WorkspaceEdit
            );
        }
        Ok(())
    }
}
