use super::*;
use crate::{RuntimeCapability, RuntimeInfo, Support::*};

impl Driver {
    pub(super) fn matrix(&self, cell_enabled: bool, has_routes: bool) -> RuntimeInfo {
        let cell = self.kind == Cell;
        let installed = cell || !self.path.as_os_str().is_empty();
        let protocol = if cell {
            "builtin"
        } else if self.catalog_ready {
            "ready"
        } else if self.timed_out {
            "timeout"
        } else if self.probed {
            "failed"
        } else {
            "unchecked"
        };
        let availability = if cell && !cell_enabled {
            "disabled"
        } else if !installed {
            "missing"
        } else if cell && !has_routes {
            "no_model"
        } else if self.auth == "required" {
            "sign_in_required"
        } else if !cell && !self.catalog_ready {
            "unverified"
        } else {
            "selectable"
        };
        let mut capabilities = std::collections::BTreeMap::new();
        let mut add = |name: &str, (support, reason): (Support, &str)| {
            capabilities.insert(
                name.to_owned(),
                RuntimeCapability {
                    support,
                    reason: reason.to_owned(),
                },
            );
        };
        add(
            "native_resume",
            if cell {
                (Unsupported, "Host history")
            } else {
                (Limited, "Requires a valid branch cursor")
            },
        );
        add("text_handoff", (Supported, "Bounded public history"));
        add(
            "steer",
            if self.supports_steer() {
                (Supported, "Consumption receipt required")
            } else if self.version.is_empty() {
                (Unknown, "Version not verified")
            } else {
                (Unsupported, "CLI lacks consumption receipts")
            },
        );
        add(
            "attachments",
            if cell {
                (Supported, "Host grant")
            } else {
                (Limited, "Requires the Host bridge and a fresh grant")
            },
        );
        add(
            "approval",
            match self.kind {
                Cell => (Supported, "Host policy"),
                Pi => (Limited, "Extension questions only"),
                _ => (Limited, "Only requests surfaced by the CLI"),
            },
        );
        add(
            "compact",
            if matches!(self.kind, Cell | Pi) {
                (Supported, "Manual compaction")
            } else {
                (Unsupported, "No manual command")
            },
        );
        add(
            "cancel_confirmation",
            if cell {
                (Supported, "Host task retirement")
            } else {
                (Limited, "Process exit does not confirm rollback")
            },
        );
        add(
            "usage",
            if cell {
                (Limited, "Provider reports may be absent")
            } else {
                (Limited, "Native requests may be hidden")
            },
        );
        add(
            "subagents",
            if cell {
                (Supported, "Host managed")
            } else {
                (Limited, "Observed native events only")
            },
        );
        add(
            "host_limits",
            if cell {
                (Supported, "Shared Host budget")
            } else {
                (Unsupported, "Cannot enforce Host tool limits")
            },
        );
        RuntimeInfo {
            installed,
            protocol: protocol.into(),
            catalog_ready: if cell { has_routes } else { self.catalog_ready },
            authentication: self.auth.into(),
            availability: availability.into(),
            capabilities,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn advertised_steering_matches_version_gate_and_legacy_json() -> Result<()> {
        for (kind, version) in [(Codex, "0.147.0"), (Claude, "2.1.119")] {
            let mut d = Driver::load(kind);
            let m = d.matrix(true, true);
            assert_eq!(m.capabilities["steer"].support, Unknown);
            assert_eq!(m.capabilities["host_limits"].support, Unsupported);
            d.version = "0.1.0".into();
            assert_eq!(
                d.matrix(true, true).capabilities["steer"].support,
                Unsupported
            );
            d.version = version.into();
            assert_eq!(
                d.matrix(true, true).capabilities["steer"].support,
                Supported
            );
        }
        let old: AgentInfo = serde_json::from_value(json!({"id":"pi","features":["steer"]}))?;
        assert!(old.runtime.is_none());
        assert_eq!(old.features, ["steer"]);
        Ok(())
    }
}
