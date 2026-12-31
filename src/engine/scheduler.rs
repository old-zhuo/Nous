//! The session lock protects admission and release of a single queue owner.
//! An admitted turn can wait on models, tools or children without this lock.
use super::*;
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
    Blocked(String),
    Failed(String),
}
impl Exit {
    fn state(&self) -> &'static str {
        match self {
            Self::Drained => "idle",
            Self::Cancelled | Self::Blocked(_) => "stopped",
            Self::Failed(_) => "failed",
        }
    }
    fn after(result: Result<()>, cancelled: bool) -> Option<Self> {
        if cancelled {
            Some(Self::Cancelled)
        } else {
            result.err().map(|err| Self::Failed(format!("{err:#}")))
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
        let failed = |e: anyhow::Error| Exit::Failed(format!("{e:#}"));
        if self.store.next_pending(id).map_err(failed)?.is_none() {
            return Err(Exit::Drained);
        }
        self.check_delivery(id)
            .map_err(|e| Exit::Blocked(e.to_string()))?;
        let selection = self.selection(providers, id).map_err(|e| {
            if e.is::<runtime::CatalogNotReady>() {
                Exit::Blocked(e.to_string())
            } else {
                failed(e)
            }
        })?;
        let item = self
            .store
            .admit(id, false, selection.metadata())
            .map_err(failed)?
            .ok_or(Exit::Drained)?;
        let anchor = self.store.get(id).map_err(failed)?.head;
        let run = self.runs.get_mut(id).expect("owned session");
        run.bind(&item, &selection, anchor);
        Ok(Admission {
            item,
            meter: run.meter.clone(),
            selection,
        })
    }

    fn finalize(&mut self, id: &str, exit: Exit, delivery: Option<GitVersion>, started: bool) {
        let run = self.runs.remove(id).expect("session finalized twice");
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
            Exit::Blocked(message) => Some(("notice", message.as_str())),
            Exit::Failed(message) => Some(("error", message.as_str())),
        };
        if let Some((kind, message)) = notice
            && let Err(e) = self.store.push(id, kind, message, Value::Null)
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
        let mut delivery = None;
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
            if let Some(exit) = Exit::after(result, cancel.is_cancelled()) {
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
    ) -> (Result<()>, Option<GitVersion>) {
        let Admission {
            item,
            selection,
            meter,
        } = task;
        // Naming only needs the first message, not the turn's response or tool results.
        if item.id == 1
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
        let turn = std::panic::AssertUnwindSafe(selection.execute(self, item, cancel, &meter))
            .catch_unwind();
        tokio::pin!(turn);
        // Bound crash loss on long operations without per-token or per-Sync writes.
        let outcome = loop {
            tokio::select! {
                result = &mut turn => break result.unwrap_or_else(|_| Err(anyhow::anyhow!("turn panicked"))),
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    let mut st = self.lock();
                    if st.runs[id].waiting.is_none() && let Err(e) = st.store.state(id,"running") {
                        eprintln!("metrics checkpoint: {e}");
                    }
                }
            }
        };
        self.retire_children(id).await;
        meter.pause();
        let changes = if let Some(before) = before {
            let path = path.clone();
            tokio::task::spawn_blocking(move || personal_files::changes(&path, before))
                .await
                .unwrap_or_default()
        } else {
            vec![]
        };
        let delivery = if self.lock().store.tracking(id) {
            tokio::task::spawn_blocking(move || workspaces::git(&path))
                .await
                .ok()
                .flatten()
        } else {
            None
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
        assert_eq!(Exit::Blocked("catalog".into()).state(), "stopped");
        assert_eq!(Exit::Drained.state(), "idle");
    }
}

// Modified for Nous.
