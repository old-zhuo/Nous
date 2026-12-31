//! The session lock protects admission and release of a single queue owner.
//! An admitted turn can wait on models, tools or children without this lock.
use super::*;
use crate::diagnostics::{Mark, Reason};
use futures_util::FutureExt;

struct Admission {
    item: Pending,
    meter: metrics::Meter,
    selection: runtime::Turn,
}

#[derive(Debug, PartialEq)]
enum Exit {
    Drained,
    Cancelled,
    Blocked(String, Reason),
    Failed(String, Reason, Option<(i32, artifacts::Stamps)>),
}
impl Exit {
    fn state(&self) -> &'static str {
        match self {
            Self::Drained => "idle",
            Self::Cancelled | Self::Blocked(..) => "stopped",
            Self::Failed(..) => "failed",
        }
    }
    fn reason(&self) -> Reason {
        match self {
            Self::Drained => Reason::Completed,
            Self::Cancelled => Reason::StoppedByUser,
            Self::Blocked(_, reason) | Self::Failed(_, reason, _) => *reason,
        }
    }
    fn failed(err: anyhow::Error) -> Self {
        let reason = if err.is::<runtime::Disconnected>() {
            Reason::ExternalDisconnected
        } else {
            Reason::Failed
        };
        let code = err
            .downcast_ref::<tools::ShellFailure>()
            .map(|failure| (failure.0, failure.2.clone()));
        Self::Failed(format!("{err:#}"), reason, code)
    }
    fn after(result: Result<()>, cancelled: bool) -> Option<Self> {
        if cancelled {
            Some(Self::Cancelled)
        } else {
            result.err().map(Self::failed)
        }
    }
}

impl Run {
    fn bind(&mut self, item: &Pending, selection: &runtime::Turn, anchor: i64) {
        self.children.begin(item.id, anchor);
        self.depth = if item.mode == "wake" {
            serde_json::from_str::<Value>(&item.text)
                .ok()
                .and_then(|v| v["depth"].as_u64())
                .unwrap_or(1)
                .min(255) as u8
        } else {
            0
        };
        self.active_model.clone_from(&selection.session.model);
        self.directory_answer = None;
        self.live.directory_prompt = None;
        if item.mode != "wake" {
            self.declined.clear();
        }
        self.token = selection.token.clone();
        self.agent = selection.agent().into();
        self.chain = network::chain(item);
        self.delivering.clear();
        self.steering_route = (selection.supports_steer()
            && !matches!(item.mode.as_str(), "shell" | "compact"))
        .then(|| selection.session.model.clone());
        self.incoming.notify_one();
        self.meter.begin();
    }
    fn partial(self, cancelled: bool) -> Option<Entry> {
        if let Some(mut draft) = self.live.draft
            && draft.data["blocks"]
                .as_array()
                .is_some_and(|b| !b.is_empty())
        {
            draft.data["cancelled"] = cancelled.into();
            draft.kind = "partial".into();
            return Some(draft);
        }
        if self.live.text.is_empty() || (!cancelled && self.live.action == "Shell") {
            return None;
        }
        Some(Entry {
            kind: "partial".into(),
            text: self.live.text,
            data: json!({"cancelled":cancelled}),
            at: now(),
            ..Default::default()
        })
    }
}

impl State {
    fn dispatch(
        &mut self,
        id: &str,
        providers: &providers::Providers,
    ) -> std::result::Result<Admission, Exit> {
        self.rev += 1;
        if self.runs[id].cancel.is_cancelled() {
            return Err(Exit::Cancelled);
        }
        // If the queue drained, a catalog change cannot turn success into failure.
        let failed = Exit::failed;
        let shell = self
            .store
            .next_pending(id)
            .map_err(failed)?
            .ok_or(Exit::Drained)?
            .mode
            == "shell";
        self.check_delivery(id)
            .map_err(|e| Exit::Blocked(e.to_string(), Reason::DeliveryBlocked))?;
        let selection = self.selection(providers, id).map_err(|e| {
            if e.is::<runtime::CatalogNotReady>() {
                Exit::Blocked(e.to_string(), Reason::CatalogUnavailable)
            } else {
                failed(e)
            }
        })?;
        let item = self
            .store
            .admit(id, false, selection.admission_metadata(shell))
            .map_err(failed)?
            .ok_or(Exit::Drained)?;
        let anchor = self.store.get(id).map_err(failed)?.head;
        let run = self.runs.get_mut(id).expect("owned session");
        run.policy = self.config.harness.clone();
        run.budget = budget::Budget::new(run.policy.budget.clone(), run.cancel.clone());
        run.bind(&item, &selection, anchor);
        Ok(Admission {
            item,
            meter: run.meter.clone(),
            selection,
        })
    }

    fn finalize(&mut self, id: &str, exit: Exit, delivery: artifacts::Delivery, started: bool) {
        let run = self.runs.remove(id).expect("session finalized twice");
        if !started
            && exit != Exit::Drained
            && diagnostics::enabled()
            && let Ok(Some(p)) = self.store.next_pending(id)
        {
            run.meter.mark(Mark::Blocked {
                queue: p.id,
                reason: exit.reason(),
            });
        }
        if started
            && let Some(partial) = run.partial(exit == Exit::Cancelled)
            && let Err(e) = self.store.append(id, partial)
        {
            eprintln!("partial: {e}")
        }
        let notice = match &exit {
            Exit::Drained => None,
            Exit::Cancelled if !started => None,
            Exit::Cancelled => Some(("notice", "Stopped by user")),
            Exit::Blocked(message, _) => Some(("notice", message.as_str())),
            Exit::Failed(message, ..) => Some(("error", message.as_str())),
        };
        let data = match &exit {
            Exit::Failed(_, _, Some((code, files))) => {
                json!({"shell_exit":code,"checked_deliveries":files})
            }
            _ => Value::Null,
        };
        if let Some((kind, message)) = notice
            && let Err(e) = self.store.push(id, kind, message, data)
        {
            eprintln!("turn notice: {e}")
        }
        if let Err(e) = self.store.finish(id, exit.state(), delivery) {
            eprintln!("turn finalization: {e}")
        }
    }
}

impl Engine {
    pub(super) fn spawn_worker(&self, st: &mut State, id: &str) {
        let cancel = CancellationToken::new();
        st.runs.insert(
            id.into(),
            Run {
                budget: budget::Budget::new(Default::default(), cancel.clone()),
                policy: st.config.harness.clone(),
                children: Default::default(),
                changes: Default::default(),
                depth: 0,
                steering_route: None,
                active_model: String::new(),
                incoming: Default::default(),
                delivering: vec![],
                token: String::new(),
                agent: String::new(),
                chain: vec![],
                meter: st.store.meter(id).expect("published session"),
                waiting: None,
                directory_answer: None,
                declined: Default::default(),
                cancel: cancel.clone(),
                live: Live::default(),
            },
        );
        let engine = self.clone();
        let name = id.to_owned();
        tokio::spawn(async move {
            engine.worker(name, cancel).await;
        });
    }

    async fn worker(&self, id: String, cancel: CancellationToken) {
        let mut delivery = artifacts::Delivery::default();
        loop {
            let task = {
                let mut state = self.lock();
                match state.dispatch(&id, &self.providers) {
                    Ok(task) => task,
                    Err(exit) => {
                        state.finalize(&id, exit, delivery, false);
                        return;
                    }
                }
            };
            let (result, revision) = self.execute_admitted(&id, task, &cancel).await;
            delivery = revision;
            let mut state = self.lock();
            state.rev += 1;
            // A final child, cancellation or failed retry may settle usage
            // after the parent's last response.
            let result = state.token_notice(&id).and(result);
            let stats = state.runs[&id].budget.snapshot();
            let exit = if let Some(reason) = stats.stopped_by {
                Some(Exit::Blocked(
                    format!(
                        "Run budget exhausted ({reason:?}). Review the latest results. Adjust [harness.budget] and reload if needed. Send a follow-up or resume the paused queue."
                    ),
                    Reason::BudgetExceeded,
                ))
            } else {
                Exit::after(result, cancel.is_cancelled())
            };
            // A worker may immediately bind the next queued input. Finish this
            // run before the next admission, even if the worker stays alive.
            if diagnostics::enabled() {
                if state.runs[&id].agent == "cell" || stats.limits.enabled() {
                    state.runs[&id].meter.mark(Mark::Budget(Box::new(stats)));
                }
                state.runs[&id].meter.mark(Mark::End {
                    at: now(),
                    reason: exit.as_ref().map_or(Reason::Completed, Exit::reason),
                });
            }
            if let Some(exit) = exit {
                state.finalize(&id, exit, delivery, true);
                return;
            }
        }
    }
    async fn execute_admitted(
        &self,
        id: &str,
        task: Admission,
        cancel: &CancellationToken,
    ) -> (Result<()>, artifacts::Delivery) {
        let Admission {
            item,
            selection,
            meter,
        } = task;
        // Naming only needs the first message, not the turn's response or tool results.
        let budget = self.lock().runs[id].budget.clone();
        if item.id == 1
            && !budget.snapshot().limits.enabled()
            && matches!(item.mode.as_str(), "follow" | "steer")
            && self.lock().store.provisional_title(id)
        {
            tokio::spawn(title::generate(
                self.clone(),
                id.to_owned(),
                selection.capability.route.clone(),
                selection.session.personal,
                clip(item.text.trim(), 4096),
            ));
        }
        let path = selection.session.path.clone();
        let before = if selection.session.personal && personal_path().is_ok_and(|p| p == path) {
            let path = path.clone();
            tokio::task::spawn_blocking(move || personal_files::capture(&path))
                .await
                .ok()
        } else {
            None
        };
        let turn = std::panic::AssertUnwindSafe(OWNER.scope(
            (self.clone(), id.to_owned()),
            budget.scope(selection.execute(self, item, cancel, &meter)),
        ))
        .catch_unwind();
        tokio::pin!(turn);
        let deadline = budget.deadline();
        tokio::pin!(deadline);
        // Bound crash loss on long operations without per-token or per-Sync writes.
        let outcome = loop {
            tokio::select! {
                _ = &mut deadline, if !cancel.is_cancelled() => {},
                result = &mut turn => break result.unwrap_or_else(|_| Err(anyhow::anyhow!("turn panicked"))),
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    let mut st = self.lock();
                    let run = &st.runs[id];
                    let saved = if run.policy.budget.enabled() && diagnostics::enabled() {
                        st.budget_checkpoint(id)
                    } else if run.waiting.is_none() {
                        st.store.state(id, "running")
                    } else {
                        Ok(())
                    };
                    if let Err(e) = saved {
                        eprintln!("metrics checkpoint: {e}");
                    }
                }
            }
        };
        self.retire_children(id).await;
        budget.finish();
        meter.pause();
        let changes = if let Some(before) = before {
            let path = path.clone();
            tokio::task::spawn_blocking(move || personal_files::changes(&path, before))
                .await
                .unwrap_or_default()
        } else {
            vec![]
        };
        let active = {
            let st = self.lock();
            let enabled = st.config.harness.task_verification != Some(false);
            st.store
                .active_files(id)
                .map(|files| if enabled { files } else { Default::default() })
        };
        let delivery = if let Some(scopes) = active {
            tokio::task::spawn_blocking(move || artifacts::Delivery {
                git: workspaces::git(&path),
                stamps: artifacts::capture(&path, &scopes),
            })
            .await
            .unwrap_or_default()
        } else {
            artifacts::Delivery::default()
        };

        if !changes.is_empty() {
            let _ = self.lock().store.push(
                id,
                "notice",
                "Memory updated",
                json!({"memory_changes":changes}),
            );
        }
        (outcome, delivery)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_wins_when_execution_and_stop_race() {
        for result in [Ok(()), Err(anyhow::anyhow!("cancelled by transport"))] {
            assert_eq!(Exit::after(result, true), Some(Exit::Cancelled));
        }
        assert_eq!(Exit::after(Ok(()), false), None);
        assert_eq!(
            Exit::after(Err(anyhow::anyhow!("model")), false)
                .unwrap()
                .state(),
            "failed"
        );
        let blocked = Exit::Blocked("catalog".into(), Reason::CatalogUnavailable);
        assert_eq!(blocked.state(), "stopped");
        assert_ne!(blocked.reason(), Exit::Cancelled.reason());
        assert_eq!(
            Exit::failed(anyhow::anyhow!(runtime::Disconnected)).reason(),
            Reason::ExternalDisconnected
        );
        assert_eq!(Exit::Drained.state(), "idle");
    }
}

// Modified for Nous.
