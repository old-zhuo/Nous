//! Personal starts only. The origin owns policy; only the destination can
//! validate the pinned route against its current executor catalog.
use crate::*;
use serde_json::json;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Default,
    Fixed,
    Auto,
}

pub const TIERS: [&str; 3] = ["light", "regular", "complex"];
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Choice {
    pub agent: String,
    pub model: String,
    // Cell route IDs include the provider/account, URL and underlying model.
    pub route: String,
    pub effort: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Policy {
    pub mode: Mode,
    pub fixed: Choice,
    pub tiers: [Choice; 3],
}

pub fn levels(c: &Capability) -> impl Iterator<Item = &String> {
    c.levels.iter().filter(|v| !v.is_empty() && *v != "auto")
}
impl Choice {
    pub fn validate<'a>(
        &self,
        agents: &[AgentInfo],
        catalog: &'a Catalog,
    ) -> Result<&'a Capability> {
        ensure!(
            agents
                .iter()
                .any(|a| a.id == self.agent && a.routes.contains(&self.model)),
            "Delegation route unavailable"
        );
        ensure!(
            !catalog.routing_blocked.contains(&self.model),
            "Delegation route unavailable; review credentials or model settings"
        );
        let c = catalog
            .metadata
            .get(&self.model)
            .context("Missing delegation capability")?;
        ensure!(
            c.visible() && !c.route.is_empty() && self.route == c.route,
            "Delegation route changed; review policy"
        );
        ensure!(
            self.effort
                .as_ref()
                .is_none_or(|e| levels(c).any(|l| l == e)),
            "Unsupported delegation effort"
        );
        Ok(c)
    }
}
fn file(dir: &Path, h: &Host) -> PathBuf {
    dir.join(format!(
        "delegation-{}.json",
        context::fingerprint(&h.name).replace('/', "_")
    ))
}
pub(crate) fn endpoint(h: &Host) -> String {
    context::fingerprint(&serde_json::to_string(h).unwrap())
}
impl Policy {
    pub fn load(dir: &Path, h: &Host) -> Result<Self> {
        let bytes = match fs::read(file(dir, h)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            r => r?,
        };
        let (key, policy): (String, Self) =
            serde_json::from_slice(&bytes).context("Invalid delegation policy")?;
        ensure!(key == endpoint(h), "Delegation Host changed; review policy");
        Ok(policy)
    }
    pub fn save(&self, dir: &Path, h: &Host) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut tmp, &(endpoint(h), self))?;
        tmp.as_file().sync_all()?;
        tmp.persist(file(dir, h))?;
        Ok(())
    }
    /// Agent/model in old calls are defaults, not proof of a user override.
    /// Keep legacy starts wire-compatible. A distinct operation ensures old
    /// Hosts reject pinned routes or effort rather than silently ignoring them.
    pub(crate) fn apply(&self, args: &mut Value) -> Result<bool> {
        let map = args.as_object_mut().context("Invalid delegation")?;
        map.remove("binding");
        let tier = match map.get("tier") {
            None => 1,
            Some(t) => TIERS
                .iter()
                .position(|s| t == s)
                .context("Invalid task tier")?,
        };
        let explicit = match map.remove("user_override") {
            None => false,
            Some(v) => v.as_bool().context("Invalid user_override")?,
        };
        if let Some(v) = map.get("effort") {
            ensure!(v.as_str().is_some_and(|v| !v.is_empty()), "Invalid effort");
        }
        if explicit {
            ensure!(
                args["model"].as_str().is_some_and(|v| !v.is_empty()),
                "User override requires a model route"
            );
        } else if self.mode != Mode::Default {
            let c = if self.mode == Mode::Fixed {
                &self.fixed
            } else {
                args["tier"] = json!(TIERS[tier]);
                &self.tiers[tier]
            };
            ensure!(
                !c.route.is_empty() && !c.model.is_empty(),
                "Incomplete delegation policy"
            );
            args["agent"] = json!(c.agent);
            args["model"] = json!(c.model);
            args["binding"] = json!(c.route);
            if args.get("effort").is_none()
                && let Some(v) = &c.effort
            {
                args["effort"] = json!(v);
            }
        }
        Ok(args.get("binding").is_some() || args.get("effort").is_some())
    }
}

/// A single catalog view is used from parsing through validation. Pinned
/// choices fail closed if their account, model or capability has changed.
pub(crate) struct Routes<'a> {
    pub agents: &'a [AgentInfo],
    pub catalog: &'a Catalog,
    pub defaults: &'a std::collections::BTreeMap<String, Choice>,
}
struct Request<'a> {
    agent: &'a str,
    model: Option<&'a str>,
    binding: Option<&'a str>,
    effort: Option<&'a str>,
}
impl<'a> Request<'a> {
    fn parse(args: &'a Value) -> Result<Self> {
        let field = |key: &str| {
            args.get(key)
                .map(|v| v.as_str().with_context(|| format!("Invalid {key}")))
                .transpose()
        };
        Ok(Self {
            agent: field("agent")?.context("Unknown agent")?,
            model: field("model")?,
            binding: field("binding")?,
            effort: field("effort")?,
        })
    }
}
impl Routes<'_> {
    pub fn for_agent(&self, id: &str) -> Result<Choice> {
        self.resolve(Request {
            agent: id,
            model: None,
            binding: None,
            effort: None,
        })
    }
    pub fn start(&self, args: &Value) -> Result<Choice> {
        self.resolve(Request::parse(args)?)
    }
    fn resolve(&self, req: Request<'_>) -> Result<Choice> {
        let executor = self
            .agents
            .iter()
            .find(|a| a.id == req.agent)
            .context("Unknown agent")?;
        let default = self
            .defaults
            .get(req.agent)
            .filter(|_| req.model.is_none() && req.binding.is_none());
        if let Some(saved) = default {
            ensure!(saved.agent == req.agent, "Wrong executor")
        }
        let model = req
            .model
            .or_else(|| default.map(|c| c.model.as_str()))
            .or_else(|| executor.routes.first().map(String::as_str))
            .context("No available route")?;
        let capability = self
            .catalog
            .metadata
            .get(model)
            .context("Route unavailable")?;
        let binding = req.binding.or_else(|| default.map(|c| c.route.as_str()));
        let effort = req
            .effort
            .or_else(|| default.and_then(|c| c.effort.as_deref()));
        let choice = Choice {
            agent: req.agent.into(),
            model: model.into(),
            route: binding.unwrap_or(&capability.route).into(),
            effort: effort.map(String::from),
        };
        if binding.is_some() || effort.is_some() {
            choice.validate(self.agents, self.catalog)?;
        } else {
            ensure!(executor.routes.contains(&choice.model), "Route unavailable");
            ensure!(
                !self.catalog.routing_blocked.contains(model),
                "Route unavailable; review credentials or model settings"
            );
        }
        Ok(choice)
    }
}

#[cfg(test)]
fn select(args: &Value, agents: &[AgentInfo], cat: &Catalog) -> Result<Choice> {
    Routes {
        agents,
        catalog: cat,
        defaults: &Default::default(),
    }
    .start(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_effort_inherits_the_binding_but_explicit_model_does_not() -> Result<()> {
        let mut cat = Catalog::default();
        let agents = [AgentInfo {
            id: "pi".into(),
            routes: vec!["one".into(), "two".into()],
            ..Default::default()
        }];
        for key in ["one", "two"] {
            cat.metadata.insert(
                key.into(),
                Capability {
                    route: key.into(),
                    levels: vec!["high".into(), "low".into()],
                    ..Default::default()
                },
            );
        }
        let defaults = [("pi".to_string(), choice("two"))].into_iter().collect();
        let routes = Routes {
            agents: &agents,
            catalog: &cat,
            defaults: &defaults,
        };
        assert_eq!(routes.for_agent("pi")?, choice("two"));
        let bound = routes.start(&json!({"agent":"pi","effort":"low"}))?;
        assert_eq!(bound.route, "two");
        assert_eq!(bound.effort.as_deref(), Some("low"));
        let explicit = routes.start(&json!({"agent":"pi","model":"one"}))?;
        assert_eq!(explicit.route, "one");
        assert_eq!(explicit.effort, None);
        assert!(
            routes
                .start(&json!({"agent":"pi","model":"two","binding":"gone"}))
                .is_err()
        );
        assert!(routes.start(&json!({"agent":"pi","effort":false})).is_err());
        Ok(())
    }

    fn choice(name: &str) -> Choice {
        Choice {
            agent: "pi".into(),
            model: name.into(),
            route: name.into(),
            effort: Some("high".into()),
        }
    }
    #[test]
    fn policy_modes_and_explicit_choices() -> Result<()> {
        let mut p = Policy::default();
        let legacy = json!({"agent":"cell","model":"legacy"});
        let mut a = legacy.clone();
        assert!(!p.apply(&mut a)?);
        assert_eq!(a, legacy);
        p.mode = Mode::Fixed;
        assert!(p.apply(&mut a).is_err());
        p.fixed = choice("fixed");
        assert!(p.apply(&mut a)?);
        assert_eq!(a["model"], "fixed");
        p.mode = Mode::Auto;
        p.tiers = TIERS.map(choice);
        for t in TIERS {
            let mut a = legacy.clone();
            a["tier"] = json!(t);
            assert!(p.apply(&mut a)?);
            assert_eq!(a["agent"], "pi");
            assert_eq!(a["model"], t);
            assert_eq!(a["effort"], "high");
        }
        let mut a = legacy.clone();
        a["effort"] = json!("low");
        p.apply(&mut a)?;
        assert_eq!(a["model"], "regular");
        assert_eq!(a["effort"], "low");
        let mut a = legacy.clone();
        a["user_override"] = json!(true);
        p.apply(&mut a)?;
        assert_eq!(a, legacy);
        assert!(p.apply(&mut json!({"tier":"unknown"})).is_err());
        Ok(())
    }
    #[test]
    fn host_and_route_identity_are_pinned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let h = Host {
            name: "local".into(),
            ..Default::default()
        };
        let mut remote = Host {
            name: "remote".into(),
            ssh: "example".into(),
            ..Default::default()
        };
        let p = Policy {
            mode: Mode::Fixed,
            fixed: choice("m"),
            ..Default::default()
        };
        p.save(dir.path(), &remote)?;
        assert_eq!(Policy::load(dir.path(), &remote)?, p);
        assert_eq!(Policy::load(dir.path(), &h)?, Policy::default());
        remote.ssh.push('2');
        assert!(Policy::load(dir.path(), &remote).is_err());
        fs::write(file(dir.path(), &h), "{")?;
        assert!(Policy::load(dir.path(), &h).is_err());
        let mut catalog = Catalog::default();
        let agents = [AgentInfo {
            id: "pi".into(),
            routes: vec!["m".into()],
            ..Default::default()
        }];
        let mut a = json!({});
        p.apply(&mut a)?;
        assert!(select(&a, &agents, &catalog).is_err());
        catalog.metadata.insert(
            "m".into(),
            Capability {
                route: "m".into(),
                ..Default::default()
            },
        );
        assert!(select(&a, &agents, &catalog).is_err());
        catalog
            .metadata
            .get_mut("m")
            .unwrap()
            .levels
            .push("high".into());
        assert_eq!(select(&a, &agents, &catalog)?, p.fixed);
        catalog.metadata.get_mut("m").unwrap().route = "changed".into();
        assert!(select(&a, &agents, &catalog).is_err());
        Ok(())
    }
}
