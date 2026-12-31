//! Authorizations live only as long as this response batch. A model cannot
//! supply a grant. All choices are collected before committing the contiguous
//! assistant + call group, so approval messages cannot split its results.
use super::*;
use tools::catalog::{Effect, Scope};

pub(super) struct Batch<'a> {
    pub cfg: &'a Config,
    scope: Scope,
    offered: std::collections::HashSet<String>,
    // None means no positive approval. Each slot belongs to one unique call.
    approved: Vec<Option<String>>,
    pub first: i64,
}

fn binding(token: &str, index: usize, call: &model::Call) -> String {
    context::fingerprint(&json!([token, index, call.name, call.id, call.arguments]).to_string())
}

impl<'a> Batch<'a> {
    pub fn new(cfg: &'a Config, scope: Scope, defs: &[Value]) -> Self {
        Self {
            cfg,
            scope,
            offered: defs
                .iter()
                .filter_map(|d| d["function"]["name"].as_str().map(str::to_owned))
                .collect(),
            approved: vec![],
            first: 0,
        }
    }
    pub fn filter(&self, live: &Config, call: &model::Call) -> Result<Effect> {
        let name = call.name.as_str();
        let effect = self.scope.effect(self.cfg, name);
        if effect == Effect::Child && name == "spawn_agent" {
            ensure!(
                subagent::settings::load().enabled,
                "Nous Sub Agents disabled"
            );
        }
        ensure!(
            self.offered.contains(name),
            "Tool not permitted for this session: {name}"
        );
        ensure!(
            self.cfg.harness == live.harness
                && live.harness.permits(self.scope, name, effect)
                && self.scope.effect(live, name) == effect,
            "Policy denied: tool authorization changed"
        );
        if effect == Effect::Extension {
            ensure!(
                tools::policy::same_extension(self.cfg, live, name, "tool"),
                "Policy denied: extension removed or changed"
            );
            if let Some(schema) = live
                .extensions
                .iter()
                .find(|e| e.name == name && e.slot == "tool")
                .and_then(|e| e.schema.as_deref())
            {
                tools::policy::extension_input(schema, &call.arguments)?;
            }
        }
        Ok(effect)
    }
    pub fn check(
        &self,
        live: &Config,
        token: &str,
        node: i64,
        call: &model::Call,
    ) -> Result<Effect> {
        let effect = self.filter(live, call)?;
        if live.harness.confirm(effect) {
            let i = usize::try_from(node - self.first)?;
            ensure!(
                self.approved.get(i).and_then(Option::as_deref)
                    == Some(binding(token, i, call).as_str()),
                "Policy denied: approval not granted"
            );
        }
        Ok(effect)
    }
    pub async fn approve(
        &mut self,
        engine: &Engine,
        id: &str,
        calls: &[&model::Call],
        cancel: &CancellationToken,
    ) -> Result<()> {
        for (i, call) in calls.iter().enumerate() {
            let mut grant = None;
            let effect = self.filter(&engine.lock().config, call);
            if effect.is_ok_and(|e| self.cfg.harness.confirm(e)) && call.arguments.len() <= 32000 {
                let token = engine.lock().runs[id].token.clone();
                // Extension commands can contain secrets. Identify the local
                // definition without copying the command into model history.
                let (scope, revision) = {
                    let st = engine.lock();
                    (
                        tools::cwd(&st.store.get(id)?).display().to_string(),
                        st.directory_revision.clone(),
                    )
                };
                let detail = format!(
                    "Allow once? · {}\nWorkspace: {}\n{}",
                    call.name, scope, call.arguments
                );
                if engine.confirm_once(id, detail, cancel).await?
                    && engine.lock().directory_revision == revision
                {
                    grant = Some(binding(&token, i, call));
                }
            }
            self.approved.push(grant);
        }
        Ok(())
    }
}

impl Engine {
    pub(super) async fn confirm_once(
        &self,
        id: &str,
        detail: String,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let args=json!({"questions":[{"question":detail,"options":[{"label":"Deny"},{"label":"Allow once"}]}]}).to_string();
        let questions = ask::Questions::parse(&args)?;
        let call = model::Call {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: "ask_user".into(),
            arguments: args,
        };
        let node = {
            let mut st = self.lock();
            ensure!(!cancel.is_cancelled(), "cancelled");
            st.store.push(
                id,
                "assistant",
                "",
                json!({"executor":"cell","approval":true,"calls":[call],"blocks":[Block::Call(0)]}),
            )?;
            st.rev += 1;
            st.store.get(id)?.head
        };
        self.wait_for_answer(id, node, &call, questions, cancel)
            .await?;
        ensure!(!cancel.is_cancelled(), "cancelled");
        let e = self.lock().store.preview(id, node + 1)?;
        ensure!(
            e.kind == "tool" && e.data["id"] == call.id,
            "Approval expired"
        );
        let reply: Value = serde_json::from_str(&e.text)?;
        Ok(reply["answers"][0]["selected"][0] == "Allow once")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_grant_does_not_move_to_another_run_position_or_payload() -> Result<()> {
        let cfg = Config::parse(&format!(
            "{TEMPLATE}\n[harness]\nmode='trusted'\nconfirm_changes=true"
        ))?;
        let call = model::Call {
            id: "same".into(),
            name: "write".into(),
            arguments: r#"{"path":"a","content":"x"}"#.into(),
        };
        let mut b = Batch::new(&cfg, Scope::Project, &Scope::Project.schemas(&cfg, false));
        b.approved.push(Some(binding("one", 0, &call)));
        assert!(b.check(&cfg, "one", 0, &call).is_ok());
        assert!(b.check(&cfg, "two", 0, &call).is_err());
        assert!(b.check(&cfg, "one", 1, &call).is_err());
        let changed = model::Call {
            arguments: "{}".into(),
            ..call
        };
        assert!(b.check(&cfg, "one", 0, &changed).is_err());
        Ok(())
    }
}
