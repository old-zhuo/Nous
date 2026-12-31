//! Only an operator may attach a target journal receipt. The model cannot
//! submit a command or a verdict through discovery, delegation or a wake.
use super::*;

fn current(st: &State, source: &str, key: &str) -> Result<(Task, Host)> {
    ensure!(
        st.config.harness.task_verification != Some(false),
        "Task verification disabled"
    );
    let owner = st.store.get(source)?;
    let task = st.store.task(source, key).context("Unknown delegation")?;
    ensure!(
        owner.personal && owner.branch == task.branch,
        "Task belongs to another branch"
    );
    ensure!(
        task.delivery_status() == "delivered"
            && task.delivery_head >= task.node
            && !task.artifact_digest.is_empty(),
        "Missing frozen delivery evidence"
    );
    let host = st.destination(&task.host)?;
    ensure!(endpoint(&host) == task.endpoint, "Host changed");
    Ok((task.clone(), host))
}

impl Engine {
    pub(super) async fn verify_task(&self, request: Coordination) -> Result<Reply> {
        let source = request.source;
        let key = request.message_id;
        let output = request.args["output_node"]
            .as_i64()
            .filter(|i| *i > 0)
            .context("Expected a Shell output node")?;
        let (task, host) = current(&self.lock(), &source, &key)?;
        if let Some(check) = &task.verification {
            ensure!(
                check.output_node <= output,
                "Cannot replace newer verification"
            );
        }
        let packet = Coordination {
            name: "check_receipt".into(),
            source: source.clone(),
            agent: String::new(),
            message_id: key.clone(),
            args: json!({"session":task.session,"output_node":output,"delivery_head":task.delivery_head,
                "delivery_branch":task.delivery_branch,"signature":task.signature,"node":task.node}),
        };
        let result = timeout(
            Duration::from_secs(30),
            self.route(&host, packet, None, vec![]),
        )
        .await
        .context("Verification unavailable; retry with the same node")??;
        let evidence: TaskCheck = serde_json::from_str(&result.text)?;
        ensure!(
            evidence.artifact_digest == task.artifact_digest
                && evidence.output_node == output
                && evidence.command_node > task.delivery_head
                && evidence.command_node < output
                && evidence.checked_at > 0,
            "Invalid verification receipt"
        );
        let mut st = self.lock();
        let (mut latest, _) = current(&st, &source, &key)?;
        ensure!(
            latest.signature == task.signature
                && latest.delivery_head == task.delivery_head
                && latest.session == task.session
                && latest.artifact_digest == evidence.artifact_digest,
            "Task changed during verification"
        );
        if latest.verification.as_ref() == Some(&evidence) {
            return Ok(reply(summary(&latest)));
        }
        ensure!(
            latest.verification == task.verification,
            "Newer verification already recorded"
        );
        latest.verification = Some(evidence);
        st.store.save_task(latest.clone())?;
        st.rev += 1;
        Ok(reply(summary(&latest)))
    }

    pub(super) async fn check_receipt(
        &self,
        source: &str,
        key: &str,
        args: &Value,
    ) -> Result<Reply> {
        let session = str_arg(args, "session")?;
        let output = args["output_node"]
            .as_i64()
            .context("Missing output node")?;
        let (target, receipt) = {
            let st = self.lock();
            ensure!(
                st.config.harness.task_verification != Some(false),
                "Target verification disabled"
            );
            let s = st.developer(session)?;
            let r = st.receipt(session, key)?;
            ensure!(
                r.source == source
                    && !source.is_empty()
                    && !r.signature.is_empty()
                    && r.signature == args["signature"]
                    && r.node == args["node"]
                    && r.delivery_head == args["delivery_head"]
                    && r.delivery_branch == args["delivery_branch"]
                    && r.delivery_status() == "delivered",
                "Different or legacy delivery"
            );
            ensure!(
                s.head == output
                    && s.branch == r.delivery_branch
                    && s.queued == 0
                    && !st.runs.contains_key(session),
                "Select the latest Shell result on the delivered branch"
            );
            st.store.cleared(session)?;
            (s, r)
        };
        let path = target.path.clone();
        let files = receipt.artifacts.clone();
        let actual = tokio::task::spawn_blocking(move || artifacts::stamp(&path, &files)).await?;
        ensure!(
            actual.as_ref() == Some(&receipt.artifact_digest),
            "Delivery files changed or unavailable"
        );
        if let Some(expected) = receipt.delivery.as_ref() {
            let path = target.path.clone();
            let actual = tokio::task::spawn_blocking(move || workspaces::git(&path)).await?;
            ensure!(
                actual.as_ref() == Some(expected),
                "Delivery version changed; request a fresh delivery"
            );
        }
        let st = self.lock();
        ensure!(
            st.config.harness.task_verification != Some(false),
            "Target verification disabled"
        );
        let live = st.developer(session)?;
        ensure!(
            live.head == output
                && live.branch == target.branch
                && live.path == target.path
                && live.queued == 0
                && !st.runs.contains_key(session),
            "Session changed during verification"
        );
        let evidence = st.store.shell_evidence(session, &receipt, output)?;
        Ok(reply(json!(evidence)))
    }
}
