//! Immutable route bindings belong to the destination Host. Changing a default
//! never rewrites a journal; an admitted turn keeps its already frozen choice.
use super::*;
use delegation::{Choice, Mode, Policy};

impl State {
    pub(super) fn check_removal(
        &self,
        providers: &providers::Providers,
        action: &str,
        value: &str,
    ) -> Result<()> {
        let channel;
        let prefix = match action {
            "remove_profile" => None,
            "remove_channel" => Some(format!("{value}/")),
            _ => {
                channel = serde_json::from_str::<Value>(value)
                    .map_err(|_| anyhow::anyhow!("Invalid channel"))?;
                let Some(id) = channel["id"].as_str().filter(|id| !id.is_empty()) else {
                    return Ok(());
                };
                let cat = providers.available(&self.config).0;
                if cat.channels.iter().any(|c| {
                    c.id == id
                        && channel["url"]
                            .as_str()
                            .is_some_and(|s| s.trim().trim_end_matches('/') == c.url)
                }) {
                    return Ok(());
                }
                Some(format!("{id}/"))
            }
        };
        let uses = |name: &str| {
            prefix
                .as_ref()
                .map_or(name == value, |p| name.starts_with(p))
        };
        ensure!(
            !self.store.defaults.values().any(|c| uses(&c.model)),
            "Change the Nous or agent default first"
        );
        let policy = Policy::load(&home(), &self.config.hosts[0])?;
        let choices = match policy.mode {
            Mode::Default => &[][..],
            Mode::Fixed => std::slice::from_ref(&policy.fixed),
            Mode::Auto => &policy.tiers[..],
        };
        ensure!(
            !choices.iter().any(|c| uses(&c.model)),
            "Change the delegation policy first"
        );
        for s in self.store.all()? {
            ensure!(
                !uses(&s.model),
                "Model in use by a session. Switch its model first."
            );
            if s.queued > 0 {
                ensure!(
                    !self
                        .store
                        .pending(&s.id)?
                        .iter()
                        .any(|p| p.delegation.as_ref().is_some_and(|c| uses(&c.model))),
                    "Model in use by a queued delegation"
                );
            }
        }
        ensure!(
            !self.runs.values().any(|r| uses(&r.active_model)),
            "Model in use by a running turn"
        );
        Ok(())
    }
    pub(super) fn set_default(
        &mut self,
        providers: &providers::Providers,
        value: &str,
    ) -> Result<Reply> {
        let (scope, choice): (String, Option<Choice>) = serde_json::from_str(value)?;
        let (cat, _, agents) = self.registry.catalog(providers, &self.config);
        ensure!(
            if scope == "nous" {
                choice.is_some()
            } else {
                agents.iter().any(|a| a.id == scope)
            },
            "Unknown default scope"
        );
        if let Some(c) = &choice {
            ensure!(scope == "nous" || c.agent == scope, "Wrong executor");
            c.validate(&agents, &cat)?;
        }
        self.store.save_default(scope, choice)?;
        self.rev += 1;
        Ok(Reply::default())
    }
    pub(super) fn agent_choice(
        &self,
        id: &str,
        agents: &[AgentInfo],
        cat: &Catalog,
    ) -> Result<Choice> {
        delegation::Routes {
            agents,
            catalog: cat,
            defaults: &self.store.defaults,
        }
        .for_agent(id)
    }
    pub(super) fn start_choice(
        &self,
        args: &Value,
        agents: &[AgentInfo],
        cat: &Catalog,
    ) -> Result<Choice> {
        delegation::Routes {
            agents,
            catalog: cat,
            defaults: &self.store.defaults,
        }
        .start(args)
    }
}

// Modified for Nous.
