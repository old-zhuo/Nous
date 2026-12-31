mod epochs;
pub(crate) mod managed;
mod network;
mod permission;
mod routes;
mod runtime;
mod scheduler;
mod subagents;
mod sync;
mod title;
use crate::{store::Store, tools::Progress, *};
use store::operations::Kind as OpKind;

use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio_util::sync::CancellationToken;

// The final counter for a killed request is unknowable. Persist the reservation
// before handing it to HTTP and leave the in-flight result explicitly open.
tokio::task_local! { static OWNER: (Engine,String); }
pub(crate) fn request_checkpoint() -> Result<()> {
    if !diagnostics::enabled() {
        return Ok(());
    }
    OWNER
        .try_with(|(engine, id)| {
            let mut st = engine.lock();
            let run = st.runs.get(id).context("Turn ended before request")?;
            ensure!(!run.cancel.is_cancelled(), "cancelled");
            st.budget_checkpoint(id)
        })
        .unwrap_or(Ok(()))
}

fn redact(entry: &mut Entry) {
    if let Some(data) = entry.data.as_object_mut() {
        data.remove("output");
        data.remove("native");
        data.remove("native_usage");
        data.remove("personal_digest");
        data.remove("account");
        data.remove("anchor");
        data.remove("root");
        data.remove("quotes");
        // A committed answer and its call nodes occupy consecutive IDs in
        // one atomic append. Provider call IDs alone are not session-unique.
        if entry.kind == "assistant"
            && let Some(calls) = data.get_mut("calls").and_then(Value::as_array_mut)
        {
            for (i, call) in calls.iter_mut().enumerate() {
                call["nodeId"] = (entry.id + 1 + i as i64).into();
            }
        }
        if let Some(images) = data.get_mut("images").and_then(Value::as_array_mut) {
            images.fill(Value::Null);
        }
    }
}
struct Waiting {
    questions: ask::Questions,
    metadata: Value,
    setup_ms: u64,
    resume: tokio::sync::oneshot::Sender<()>,
}
struct Run {
    budget: budget::Budget,
    policy: tools::policy::Harness,
    children: subagents::Scope,
    changes: sync::Changes,
    directory_answer: Option<tokio::sync::oneshot::Sender<DirectoryChoice>>,
    declined: std::collections::HashSet<String>,
    depth: u8,
    steering_route: Option<String>,
    active_model: String,
    incoming: Arc<tokio::sync::Notify>,
    delivering: Vec<i64>,
    token: String,
    agent: String,
    chain: Vec<String>,
    meter: metrics::Meter,
    waiting: Option<Waiting>,
    cancel: CancellationToken,
    live: Live,
}
#[derive(Clone, PartialEq, Eq)]
struct ProjectionKey {
    head: i64,
    route: String,
    model: String,
    effort: String,
    window: Option<u64>,
    vision: bool,
    config_epoch: u64,
}
struct State {
    actions: HashMap<String, (String, CancellationToken)>,
    archive: subagents::Archive,
    directory_revision: String,
    registry: runtime::Registry,
    transfers: HashMap<String, managed::Transfer>,
    proxy_jobs: std::collections::HashSet<String>,
    pending_proxy: std::collections::HashSet<String>,
    jobs: HashMap<String, String>,
    job_errors: HashMap<String, String>,
    network: network::Network,
    workspaces: workspaces::Registry,
    projections: HashMap<String, (ProjectionKey, Option<metrics::ContextMetrics>)>,
    config_epoch: u64,
    idle_assessment: epochs::IdleAssessment,
    store: Store,
    config: Config,
    runs: HashMap<String, Run>,
    rev: u64,
    streams: u64,
    instance: String,
}
impl State {
    // Serialize admission, durable result and wake-up with Stop, Sync and
    // competing clients. Never acknowledge before the result is in the log.
    fn finish_question(
        &mut self,
        id: &str,
        node: i64,
        answers: Option<Vec<ask::Answer>>,
    ) -> Result<()> {
        let run = self
            .runs
            .get_mut(id)
            .filter(|r| {
                r.live.question == Some(node) && r.cancel.is_cancelled() == answers.is_none()
            })
            .context("Question expired")?;
        let wait = run.waiting.as_ref().context("Question expired")?;
        let cancelled = answers.is_none();
        let mut data = wait.metadata.clone();
        let text = if let Some(answers) = answers {
            wait.questions.validate(&answers)?;
            json!({"answers": answers}).to_string()
        } else if let Some(reason) = run.budget.snapshot().stopped_by {
            data["stopped_by"] = json!(reason);
            format!("Run budget exhausted ({reason:?})")
        } else {
            "Cancelled by user".to_owned()
        };
        data["ms"] = wait.setup_ms.into();
        data["failed"] = cancelled.into();
        data["cancelled"] = cancelled.into();
        self.store.push(id, "tool", &text, data)?;
        run.live = Live::default();
        let wait = run.waiting.take().unwrap();
        run.refresh_activity();
        let _ = wait.resume.send(());
        Ok(())
    }
    fn budget_checkpoint(&mut self, id: &str) -> Result<()> {
        if !diagnostics::enabled() {
            return Ok(());
        }
        let run = &self.runs[id];
        run.meter
            .mark(diagnostics::Mark::Budget(Box::new(run.budget.snapshot())));
        self.store.state(id, "running")
    }
    fn token_notice(&mut self, id: &str) -> Result<()> {
        let run = &self.runs[id];
        let Some(text) = run.budget.token_notice() else {
            return Ok(());
        };
        if diagnostics::enabled() {
            run.meter
                .mark(diagnostics::Mark::Budget(Box::new(run.budget.snapshot())));
        }
        self.store
            .push(id, "notice", &text, json!({"token_budget":true}))?;
        self.rev += 1;
        Ok(())
    }
}
#[derive(Clone)]
pub struct Engine {
    shared: Arc<Mutex<State>>,
    providers: providers::Providers,
    quota: Arc<tokio::sync::Mutex<quota::Service>>,
    pub shutdown: CancellationToken,
    // Retain sole writer ownership through the last background task.
    _writer: Arc<std::fs::File>,
    // Includes asynchronous mutations that temporarily release the state lock.
    route_gate: Arc<tokio::sync::RwLock<()>>,
    admission: Arc<tokio::sync::RwLock<()>>,
}
fn workspace_image(session: &Session, path: &str) -> Result<String> {
    let root = std::fs::canonicalize(&session.path)?;
    let file = tools::file_path(session, path).canonicalize()?;
    ensure!(file.starts_with(&root), "Image outside workspace");
    image_url(&file)?.context("Invalid image")
}
async fn probe_tool_image(session: &Session, file: String) -> Result<Option<(String, String)>> {
    let session = session.clone();
    tokio::task::spawn_blocking(move || {
        Ok(image_url(&tools::file_path(&session, &file))?.map(|url| (file, url)))
    })
    .await?
}
// The transport has already authenticated and bound the offer to a session.
// Reject nested requests and local authority even on this internal entry point.
fn validate_remote_input(req: &Request, files: &[attachments::Attachment]) -> Result<()> {
    ensure!(
        matches!(req, Request::Start { mode, .. } | Request::Submit { mode, .. }
            if matches!(mode.as_str(), "follow" | "steer"))
            && files.iter().all(|a| a.source == "remote"
                && a.path.is_empty()
                && a.identity.is_empty()
                && a.targets.is_empty()),
        "Invalid remote attachment request"
    );
    Ok(())
}
fn validate_images(mode: &str, images: &[String]) -> Result<()> {
    ensure!(
        matches!(mode, "follow" | "steer")
            && images.len() <= 8
            && images.iter().map(String::len).sum::<usize>() <= 24 * 1024 * 1024
            && images
                .iter()
                .all(|s| s.starts_with("data:image/") && s.contains(";base64,")),
        "Invalid or oversized image"
    );
    Ok(())
}
fn personal_path() -> Result<String> {
    Ok(std::path::absolute(home().join("personal"))?
        .display()
        .to_string())
}
fn project_path(path: &str) -> Result<PathBuf> {
    let path = if path == "~" || path.starts_with("~/") {
        dirs::home_dir()
            .context("no home directory")?
            .join(path.trim_start_matches('~').trim_start_matches('/'))
    } else {
        PathBuf::from(path)
    };
    ensure!(
        path.is_absolute() && path.is_dir(),
        "enter an existing absolute project directory or ~/path on this host"
    );
    Ok(path)
}
fn browse(path: &str) -> Result<Directory> {
    let root = project_path(path)?;
    let mut children = vec![];
    for entry in fs::read_dir(&root)?.flatten() {
        if entry.path().is_dir() {
            children.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path().display().to_string(),
            ));
        }
    }
    children.sort_by_cached_key(|p| p.0.to_lowercase());
    Ok(Directory {
        path: root.display().to_string(),
        parent: root.parent().map(|p| p.display().to_string()),
        children,
    })
}
impl State {
    fn can_steer(&self, id: &str) -> Result<bool> {
        let model = self.store.get(id)?.model;
        Ok(self
            .runs
            .get(id)
            .is_some_and(|r| r.steering_route.as_ref() == Some(&model) && !r.cancel.is_cancelled()))
    }
    fn wake(&self, id: &str) {
        if let Some(run) = self.runs.get(id) {
            run.incoming.notify_one();
        }
    }
    fn check_queued(&self, id: &str, key: i64) -> Result<()> {
        ensure!(
            !self
                .runs
                .get(id)
                .is_some_and(|r| r.delivering.contains(&key)),
            "already started"
        );
        Ok(())
    }
    fn admit_steer(&mut self, turn: &runtime::Turn) -> Result<Option<Pending>> {
        let id = &turn.session.id;
        if !self.store.next_pending(id)?.is_some_and(Pending::steering) {
            return Ok(None);
        }
        self.check_delivery(id)?;
        let p = self
            .store
            .admit(id, true, turn.metadata())?
            .context("missing steering input")?;
        let run = self.runs.get_mut(id).context("not running")?;
        for sender in network::chain(&p) {
            if !run.chain.contains(&sender) {
                run.chain.push(sender);
            }
        }
        self.rev += 1;
        Ok(Some(p))
    }
}
impl Engine {
    pub fn start(writer: std::fs::File) -> Result<Self> {
        let config = Config::load()?;
        let providers = providers::Providers::new(config.cell)?;
        let engine = Self {
            shared: Arc::new(Mutex::new(State {
                actions: HashMap::new(),
                archive: subagents::Archive::load()?,
                registry: runtime::Registry::new(),
                transfers: Default::default(),
                proxy_jobs: Default::default(),
                pending_proxy: Default::default(),
                jobs: Default::default(),
                job_errors: Default::default(),
                network: network::Network::load()?,
                workspaces: workspaces::Registry::load()?,
                projections: HashMap::new(),
                config_epoch: 0,
                idle_assessment: Default::default(),
                directory_revision: uuid::Uuid::new_v4().to_string(),
                store: Store::open()?,
                config,
                runs: HashMap::new(),
                streams: 0,
                instance: uuid::Uuid::new_v4().to_string(),
                rev: now() as u64,
            })),
            providers,
            quota: Default::default(),
            shutdown: CancellationToken::new(),
            _writer: Arc::new(writer),
            admission: Default::default(),
            route_gate: Default::default(),
        };
        engine.launch_tasks();
        // Establish the upgrade watermark before admitting new user turns. A busy
        // workspace is retried by the idle scheduler; never block Host startup.
        engine.launch_idle_context();
        // A conversation may have crossed the idle deadline while offline.
        let resumed = engine.clone();
        tokio::spawn(async move { resumed.idle_context().await });
        engine.schedule_agents();
        // Recover concrete model capability tables before the first resumed turn.
        let need_discovery = engine
            .lock()
            .store
            .all()?
            .iter()
            .any(|s| s.model.starts_with("agent:") && !s.model.ends_with('/'));
        let discover = {
            let st = engine.lock();
            st.config.harness.native() && (need_discovery || st.registry.has_app())
        };
        if discover {
            let e = engine.clone();
            tokio::spawn(async move {
                e.rediscover().await;
            });
        }
        let bg = engine.clone();
        tokio::spawn(async move {
            loop {
                let enabled = bg.lock().config.cell;
                if enabled {
                    bg.providers.refresh().await;
                }
                bg.lock().rev += 1;
                tokio::select! {_=bg.shutdown.cancelled()=>break,_=tokio::time::sleep(std::time::Duration::from_secs(1800))=>{}}
            }
        });
        Ok(engine)
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub async fn handle(&self, req: Request) -> Result<Reply> {
        self.handle_files(req, Vec::new()).await
    }

    // Only the authenticated offer path may supply pre-bound remote references.
    // Never reinterpret them as paths on the receiving Host.
    pub(crate) async fn handle_files(
        &self,
        mut req: Request,
        mut files: Vec<attachments::Attachment>,
    ) -> Result<Reply> {
        let (_switch, _request) = match req {
            Request::UpgradeShutdown => (
                Some(
                    self.admission
                        .try_write()
                        .context("Host has active requests")?,
                ),
                None,
            ),
            // Long polling and passive synchronization are not work to drain.
            Request::Sync { .. } | Request::Mailbox { .. } => (None, None),
            _ => (
                None,
                Some(
                    self.admission
                        .try_read()
                        .context("Host switching; request not sent")?,
                ),
            ),
        };
        ensure!(!self.shutdown.is_cancelled(), "host stopping");
        if !files.is_empty() {
            validate_remote_input(&req, &files)?;
        }
        if let Request::Attached {
            request,
            attachments,
        } = req
        {
            req = *request;
            match &req {
                Request::Start { mode, .. } | Request::Submit { mode, .. }
                    if matches!(mode.as_str(), "follow" | "steer") => {}
                _ => anyhow::bail!("Attachments require a chat message"),
            }
            files =
                tokio::task::spawn_blocking(move || attachments::validate(attachments)).await??;
        }
        match req {
            Request::Timeline { id, query, before } => {
                let (plan, tasks, branch) = {
                    let st = self.lock();
                    let s = st.store.get(&id)?;
                    ensure!(
                        query.len() <= 1024 && s.personal && continuity::main(&id),
                        "Main conversation required"
                    );
                    let tasks = if history::needs_tasks(&query) {
                        st.store
                            .tasks()
                            .filter(|t| t.source == id)
                            .cloned()
                            .collect()
                    } else {
                        vec![]
                    };
                    (st.store.timeline(&id, &query, before)?, tasks, s.branch)
                };
                let owner = id.clone();
                let entries = tokio::task::spawn_blocking(move || {
                    history::read_timeline(plan, &query, &owner, &tasks)
                })
                .await??;
                ensure!(
                    self.lock().store.get(&id)?.branch == branch && continuity::main(&id),
                    "Conversation changed"
                );
                return Ok(Reply {
                    entries,
                    ..Default::default()
                });
            }
            Request::Continuity { id, action } => return self.control(id, action).await,
            Request::PersonalFolder => {
                return Ok(Reply {
                    text: tokio::task::spawn_blocking(personal_files::ensure).await??,
                    ..Default::default()
                });
            }
            Request::Coordinate { request } => return self.coordinate(request).await,
            Request::Register { path } => {
                let path = tokio::task::spawn_blocking(move || project_path(&path)).await??;
                ensure!(
                    path.display().to_string() != personal_path()?,
                    "Personal workspace is not a project"
                );
                let mut st = self.lock();
                if st.workspaces.register(&path.display().to_string(), false)? {
                    st.rev += 1;
                }
                return Ok(Reply::default());
            }
            Request::UndoMemory { id, key } => {
                let path = {
                    let st = self.lock();
                    let s = st.store.get(&id)?;
                    ensure!(
                        s.personal && !st.runs.contains_key(&id),
                        "Wait for the personal turn to finish"
                    );
                    ensure!(s.path == personal_path()?, "Personal workspace moved");
                    s.path
                };
                tokio::task::spawn_blocking(move || personal_files::undo(&path, &key)).await??;
                let mut st = self.lock();
                st.store
                    .push(&id, "notice", "Memory change reverted", Value::Null)?;
                st.rev += 1;
                return Ok(Reply::default());
            }
            Request::Start {
                personal: true,
                ref mut path,
                ..
            } => {
                *path = tokio::task::spawn_blocking(personal_files::ensure).await??;
            }
            _ => {}
        }
        if let Request::Image { id, source } = req {
            // Hold the state lock only to copy the journal offset or workspace root.
            let read: Box<dyn FnOnce() -> Result<String> + Send> = match source {
                ImageRef::Attachment { node, index } => {
                    let plan = self.lock().store.attachment_plan(&id, node)?;
                    Box::new(move || {
                        let entry = plan.single()?;
                        entry.data["images"][index]
                            .as_str()
                            .map(str::to_owned)
                            .context("Missing image")
                    })
                }
                ImageRef::FilePreview { node, index } => {
                    // Never accept a preview path from the client or a delegated entry.
                    let plan = self.lock().store.attachment_plan(&id, node)?;
                    Box::new(move || {
                        let e = plan.single()?;
                        ensure!(e.kind == "user", "Missing image");
                        let a: attachments::Attachment =
                            serde_json::from_value(e.data["attachments"][index].clone())?;
                        crate::image_data_url(&a.preview_bytes()?)?.context("Invalid image")
                    })
                }
                ImageRef::Workspace(path) => {
                    let session = self.lock().store.get(&id)?;
                    Box::new(move || workspace_image(&session, &path))
                }
            };
            return Ok(Reply {
                text: tokio::task::spawn_blocking(read).await??,
                ..Default::default()
            });
        }
        if matches!(&req, Request::Mailbox { .. } | Request::Relay { .. }) {
            anyhow::bail!("Legacy peer relay disabled");
        }
        if let Request::SubAgent {
            id,
            agent,
            after,
            stop,
        } = req
        {
            return self.child_detail(id, agent, after, stop).await;
        }
        if let Request::Peer {
            token,
            name,
            arguments,
        } = req
        {
            return self.peer(&token, &name, arguments).await;
        }
        if matches!(req, Request::Discover) {
            ensure!(
                self.lock().config.harness.native(),
                "Policy denied: native discovery"
            );
            self.rediscover().await;
            let st = self.lock();
            let mut agent_catalog = st.registry.detailed(&self.providers, &st.config);
            st.agent_progress_fields(&mut agent_catalog);
            return Ok(Reply {
                agent_catalog,
                ..Reply::default()
            });
        }
        if let Request::AgentTransfer { token, chunk, done } = req {
            return self.transfer(token, chunk, done);
        }
        if let Request::Agent { id, action, value } = req {
            ensure!(action != "scheduled", "Unknown action");
            self.start_agent(id, action, value)?;
            return Ok(Reply::default());
        }
        // Codex quota has its own grant, independent of Cell and model discovery.
        if let Request::Provider { action, value } = &req
            && let Some(op) = action.strip_prefix("quota.")
        {
            return self
                .quota
                .lock()
                .await
                .handle(&self.providers.http, op, value)
                .await;
        }
        // Never hold the synchronous state mutex across provider IO. A writer
        // excludes new references between the check and the atomic vault save.
        let destructive = matches!(&req, Request::Provider{action,..} if matches!(action.as_str(),"remove_profile"|"remove_channel"|"save_channel"|"channel"));
        let _write = if destructive {
            Some(self.route_gate.write().await)
        } else {
            None
        };
        let _read = if !destructive
            && matches!(
                &req,
                Request::Start { .. } | Request::New { .. } | Request::Change { .. }
            )
            || matches!(&req, Request::Provider{action,..} if matches!(action.as_str(),"route_default"|"default"))
        {
            Some(self.route_gate.read().await)
        } else {
            None
        };
        if let Request::Provider { action, value } = &req {
            if action == "route_default" {
                return self.lock().set_default(&self.providers, value);
            }
            if destructive {
                self.lock().check_removal(&self.providers, action, value)?;
            }
        }
        if matches!(
            req,
            Request::Login { .. } | Request::Callback { .. } | Request::Provider { .. }
        ) {
            ensure!(
                self.lock().config.cell,
                "Nous Cell is disabled on this Host"
            );
            if let Request::Provider { action, value } = &req
                && matches!(
                    action.as_str(),
                    "preferences"
                        | "title_route"
                        | "title_effort"
                        | "profile"
                        | "remove_profile"
                        | "add_models"
                        | "test_model"
                )
            {
                let cfg = self.lock().config.clone();
                let result = if action == "preferences" {
                    self.providers.save_preferences(&cfg, value).await
                } else if action.starts_with("title_") {
                    self.providers.save_title(&cfg, action, value).await
                } else {
                    self.providers.manage_profile(&cfg, action, value).await
                };
                self.lock().rev += 1;
                return result;
            }
            if let Request::Provider { action, value } = &req
                && action == "default"
            {
                ensure!(
                    self.providers
                        .available(&self.lock().config)
                        .1
                        .iter()
                        .any(|m| m.name == *value && m.capabilities.visible()),
                    "unknown model"
                );
            }
            let result = self.providers.manage(req).await;
            self.lock().rev += 1;
            return result;
        }
        if let Request::Browse { path } = req {
            return Ok(Reply {
                directory: Some(tokio::task::spawn_blocking(move || browse(&path)).await??),
                ..Default::default()
            });
        }
        if let Request::Extension {
            project,
            id,
            name,
            input,
        } = req
        {
            let op = uuid::Uuid::new_v4().simple().to_string();
            let cancel = self.shutdown.child_token();
            let (path, cmd, intent) = {
                let mut st = self.lock();
                ensure!(
                    st.config.harness.extension(&name, false),
                    "Policy denied: action"
                );
                let path = if let Some(project) = project {
                    project_path(&project)?
                } else {
                    tools::cwd(&st.store.get(&id)?)
                };
                let ext = st
                    .config
                    .extensions
                    .iter()
                    .find(|e| e.name == name && matches!(e.slot.as_str(), "panel" | "prompt"))
                    .context("no such action")?;
                let cmd = ext.command.clone();
                let intent = if st.store.get(&id).is_ok() {
                    Some(
                        st.store
                            .begin_operation(&id, OpKind::Extension, None, false)?,
                    )
                } else {
                    None
                };
                st.actions.insert(op.clone(), (id.clone(), cancel.clone()));
                (path, cmd, intent)
            };
            let text = tools::shell(
                &path,
                &cmd,
                Some(json!({"session":id,"input":input})),
                60,
                &cancel,
                Arc::new(|_| {}),
            )
            .await;
            let mut st = self.lock();
            st.actions.remove(&op);
            if let Some(intent) = intent {
                st.store.end_operation(&id, intent, text.is_err())?;
            }
            return Ok(Reply {
                text: text.with_context(|| format!("Action {op}"))?,
                id,
                ..Default::default()
            });
        }
        if let Request::Search { query } = req {
            let plan = self.lock().store.search_plan()?;
            let hits = tokio::task::spawn_blocking(move || plan.run(&query)).await??;
            return Ok(Reply {
                hits,
                ..Default::default()
            });
        }
        if let Request::Sync {
            stream,
            contact,
            id,
            after,
            revision,
        } = req
        {
            return self
                .sync_reply(sync::Query {
                    stream,
                    contact,
                    id,
                    after,
                    revision,
                })
                .await;
        }
        // Project discovery can block on network filesystems. Keep it outside
        // the admission lock; publication and duplicate detection are serialized.
        let mut start_hash = String::new();
        let initialization = match &req {
            Request::New { path, .. } | Request::Start { path, .. } => {
                if let Request::Start {
                    id, text, images, ..
                } = &req
                {
                    ensure!(
                        !text.trim().is_empty() || !images.is_empty() || !files.is_empty(),
                        "empty message"
                    );
                    start_hash = context::fingerprint(&if files.is_empty() {
                        serde_json::to_string(&req)?
                    } else {
                        serde_json::to_string(&(&req, &files))?
                    });
                    if self.lock().store.published(id, &start_hash)? {
                        return Ok(Reply {
                            id: id.clone(),
                            ..Default::default()
                        });
                    }
                }
                let personal = matches!(req, Request::Start { personal: true, .. });
                let primary =
                    matches!(&req,Request::Start{personal:true,id,..} if continuity::main(id));
                let project = project_path(path)?.display().to_string();
                let instructions = self.lock().config.instructions.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        if primary {
                            context::Initialization::primary(&project, &instructions)
                        } else if personal {
                            context::Initialization::personal(&project, &instructions)
                        } else {
                            context::Initialization::new(&project, &instructions)
                        }
                    })
                    .await?,
                )
            }
            _ => None,
        };
        let mut st = self.lock();
        let mut r = Reply::default();
        ensure!(!self.shutdown.is_cancelled(), "host stopping");
        if !matches!(
            req,
            Request::Tree { .. } | Request::Preview { .. } | Request::DirectoryProbe { .. }
        ) {
            st.rev += 1;
        }
        match req {
            Request::Attached { .. }
            | Request::Discover
            | Request::PersonalFolder
            | Request::Timeline { .. }
            | Request::Continuity { .. }
            | Request::Register { .. }
            | Request::UndoMemory { .. }
            | Request::Coordinate { .. }
            | Request::Image { .. }
            | Request::Agent { .. }
            | Request::AgentTransfer { .. }
            | Request::Peer { .. }
            | Request::Mailbox { .. }
            | Request::SubAgent { .. }
            | Request::Relay { .. } => unreachable!(),
            Request::SetSubagentSettings { expected, settings } => {
                let (catalog, models, _) = st.registry.catalog(&self.providers, &st.config);
                subagent::settings::save(&expected, &settings, &catalog, &models)?;
            }
            Request::DirectoryProbe { target } => return st.directory_probe(target),
            Request::DirectoryUpdate { revision, change } => {
                st.directory_update(&revision, change)?
            }
            Request::DirectoryAnswer {
                id,
                nonce,
                host,
                choice,
            } => {
                let run = st
                    .runs
                    .get_mut(&id)
                    .filter(|run| {
                        !run.cancel.is_cancelled()
                            && run
                                .live
                                .directory_prompt
                                .as_ref()
                                .is_some_and(|p| p.nonce == nonce && p.host == host)
                    })
                    .context("Expired directory request")?;
                run.directory_answer
                    .take()
                    .context("Already answered")?
                    .send(choice)
                    .map_err(|_| anyhow::anyhow!("Expired directory request"))?;
                run.live.directory_prompt = None;
            }
            Request::Link {
                id,
                peer,
                connected,
            } => {
                let a = st.store.get(&id)?;
                let b = st.store.get(&peer)?;
                ensure!(
                    !connected || !(a.personal || b.personal),
                    "Personal conversations use one-way coordination"
                );
                st.network.link(&id, &peer, connected)?;
            }
            Request::New { path, model, title } => {
                let path = project_path(&path)?;
                let (cat, models, agents) = st.registry.catalog(&self.providers, &st.config);
                let mut overrides = std::collections::BTreeMap::new();
                let model = if !model.is_empty() {
                    model
                } else if let Some(c) = st.store.defaults.get("cell") {
                    c.validate(&agents, &cat)?;
                    if let Some(e) = &c.effort {
                        overrides.insert(c.route.clone(), (Some(e.clone()), None));
                    }
                    c.model.clone()
                } else {
                    models.first().context("No models found")?.clone()
                };
                ensure!(models.contains(&model), "unknown model");
                r.id = st.store.create(
                    &path.display().to_string(),
                    if title.is_empty() {
                        "New session"
                    } else {
                        &title
                    },
                    &model,
                    initialization.unwrap(),
                    overrides,
                )?;
            }
            Request::Start {
                personal,
                id,
                path,
                model,
                effort,
                fast,
                text,
                mode,
                images,
            } => {
                ensure!(
                    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid start id"
                );
                let path = project_path(&path)?.display().to_string();
                if st.store.published(&id, &start_hash)? {
                    r.id = id;
                    return Ok(r);
                }
                ensure!(
                    !text.trim().is_empty() || !images.is_empty() || !files.is_empty(),
                    "empty message"
                );
                ensure!(
                    matches!(mode.as_str(), "follow" | "steer" | "shell"),
                    "unknown mode"
                );
                let (catalog, models, agents) = st.registry.catalog(&self.providers, &st.config);
                let follow_personal =
                    personal && model.is_empty() && effort.is_none() && fast.is_none();
                let mut model = model;
                let mut effort = effort;
                if follow_personal && let Some(d) = st.store.defaults.get("nous") {
                    d.validate(&agents, &catalog)?;
                    model.clone_from(&d.model);
                } else if !personal
                    && model.is_empty()
                    && let Some(d) = st.store.defaults.get("cell")
                {
                    d.validate(&agents, &catalog)?;
                    model.clone_from(&d.model);
                    if effort.is_none() {
                        effort.clone_from(&d.effort);
                    }
                }
                let model = models
                    .into_iter()
                    .find(|n| model.is_empty() || n == &model)
                    .context("unknown model")?;
                let c = catalog
                    .metadata
                    .get(&model)
                    .context("missing model capability")?;
                if !images.is_empty() {
                    validate_images(&mode, &images)?;
                    ensure!(
                        self.providers
                            .available(&st.config)
                            .1
                            .iter()
                            .any(|m| m.name == model && model::vision(m)),
                        "Select a model with image input"
                    );
                }
                ensure!(
                    effort.as_ref().is_none_or(|v| c.levels.contains(v)),
                    "Unsupported reasoning effort"
                );
                ensure!(fast.is_none() || c.priority, "Priority not available");
                let mut params = std::collections::BTreeMap::new();
                if effort.is_some() || fast.is_some() {
                    params.insert(c.route.clone(), (effort, fast));
                }
                let session = Session {
                    personal,
                    follow_personal,
                    id: id.clone(),
                    path,
                    model,
                    title: "New session".into(),
                    state: "idle".into(),
                    updated: now(),
                    ..Default::default()
                };
                st.store.start(
                    session,
                    initialization.unwrap(),
                    params,
                    start_hash,
                    Pending {
                        attachments: files,
                        id: 1,
                        text,
                        mode,
                        ..Default::default()
                    },
                    images,
                )?;
                self.spawn_worker(&mut st, &id);
                r.id = id;
            }
            Request::Submit {
                branch,
                id,
                text,
                mode,
                images,
            } => {
                if !images.is_empty() {
                    validate_images(&mode, &images)?;
                    let name = st.store.get(&id)?.model;
                    ensure!(
                        self.providers
                            .available(&st.config)
                            .1
                            .iter()
                            .any(|m| m.name == name && model::vision(m)),
                        "Select a model with image input"
                    );
                }
                let s = st.store.get(&id)?;
                ensure!(
                    mode != "compact"
                        || st
                            .registry
                            .catalog(&self.providers, &st.config)
                            .2
                            .iter()
                            .any(|a| a.routes.contains(&s.model)
                                && a.features.iter().any(|f| f == "compact")),
                    "Manual compaction unavailable"
                );
                ensure!(
                    matches!(mode.as_str(), "steer" | "follow" | "compact" | "shell"),
                    "unknown mode"
                );
                ensure!(
                    !text.trim().is_empty() || !images.is_empty() || !files.is_empty(),
                    "empty message"
                );
                ensure!(
                    branch.is_none_or(|b| b == s.branch),
                    "Branch changed; review the new path before sending"
                );
                let start = !st.runs.contains_key(&id);
                let mode = if !start && mode == "steer" && !st.can_steer(&id)? {
                    "follow".into()
                } else {
                    mode
                };
                st.store
                    .enqueue_attached(&id, text, mode, images, None, files)?;
                st.wake(&id);
                if start {
                    self.spawn_worker(&mut st, &id);
                }
                r.id = id;
            }
            Request::Resume { id } => {
                st.store.cleared(&id)?;
                let s = st.store.get(&id)?;
                ensure!(
                    s.queued > 0 && !st.runs.contains_key(&id),
                    "no paused queue to resume"
                );
                // An installed native driver may not have published its catalog
                // yet. Keep the queue paused rather than starting a failing worker.
                if let Err(e) = st.bound_choice(&s)
                    && e.is::<runtime::CatalogNotReady>()
                {
                    // This rejection happens before dispatch. Record the
                    // paused state without admitting or reordering anything.
                    if diagnostics::enabled() {
                        let queue = st.store.next_pending(&id)?.context("missing input")?.id;
                        st.store.meter(&id)?.mark(diagnostics::Mark::Blocked {
                            queue,
                            reason: diagnostics::Reason::CatalogUnavailable,
                        });
                        st.store.state(&id, &s.state)?;
                        st.rev += 1;
                    }
                    return Err(e);
                }
                st.store.state(&id, "running")?;
                self.spawn_worker(&mut st, &id);
            }
            Request::Answer { id, node, answers } => {
                st.finish_question(&id, node, Some(answers))?;
            }
            Request::CancelQuestion { id, node } => {
                st.runs
                    .get(&id)
                    .filter(|r| r.live.question == Some(node) && !r.cancel.is_cancelled())
                    .context("Question expired")?
                    .cancel
                    .cancel();
            }
            Request::Stop { id } => {
                let mut stopped = false;
                for (op, (owner, token)) in &st.actions {
                    if owner == &id || op == &id {
                        token.cancel();
                        stopped = true;
                    }
                }
                if let Some(run) = st.runs.get(&id) {
                    run.cancel.cancel();
                    stopped = true;
                }
                ensure!(stopped, "not running");
            }
            Request::Dequeue { id, key } => {
                st.check_queued(&id, key)?;
                st.store.drop_pending(&id, key)?;
            }
            Request::Retime { id, key, steer } => {
                st.check_queued(&id, key)?;
                ensure!(!steer || st.can_steer(&id)?, "Steering unavailable");
                ensure!(
                    !steer || st.runs[&id].delivering.iter().all(|k| *k < key),
                    "already started"
                );
                st.store.retime(&id, key, steer)?;
                st.wake(&id);
            }
            Request::Recall {
                id,
                key,
                count,
                bytes,
            } => {
                st.check_queued(&id, key)?;
                r.recalled_attachments = st
                    .store
                    .pending(&id)?
                    .into_iter()
                    .find(|p| p.id == key)
                    .context("already started")?
                    .attachments;
                (r.text, r.recalled_images) = st.store.recall(&id, key, count, bytes)?;
            }
            Request::DeleteSession { id, expected } => {
                ensure!(
                    !st.runs.contains_key(&id),
                    "Stop the session and clear its queue before deleting it"
                );
                ensure!(
                    st.network.links(&id).is_empty(),
                    "Disconnect linked sessions before deleting this session"
                );
                st.store.delete_session(&id, expected)?;
                st.archive.delete(&id)?;
                st.projections.remove(&id);
            }
            Request::Change { id, field, value } => {
                st.store.get(&id)?;
                match field.as_str() {
                    "review_operation" => {
                        ensure!(
                            !st.runs.contains_key(&id)
                                && !st.actions.values().any(|(owner, _)| owner == &id),
                            "Operation still running"
                        );
                        st.store.review(&id, value.parse()?)?;
                        r.text = "Reviewed. No replay or automatic resume.".into();
                    }
                    "pinned" => {
                        st.store.configure(&id, |s, _| {
                            s.pinned = value.parse()?;
                            Ok(())
                        })?;
                    }
                    "inherit_personal" | "agent" => {
                        let (cat, models, agents) =
                            st.registry.catalog(&self.providers, &st.config);
                        let personal = field == "inherit_personal";
                        let c = if personal {
                            ensure!(st.store.get(&id)?.personal, "Not a personal conversation");
                            if let Some(c) = st.store.defaults.get("nous") {
                                c.validate(&agents, &cat)?;
                                c.clone()
                            } else {
                                let name = models.first().context("No models found")?;
                                delegation::Choice {
                                    model: name.clone(),
                                    route: cat.metadata[name].route.clone(),
                                    ..Default::default()
                                }
                            }
                        } else {
                            st.agent_choice(&value, &agents, &cat)?
                        };
                        st.store.configure(&id, |raw, params| {
                            raw.follow_personal = personal;
                            raw.model = c.model;
                            if personal {
                                // Preserve per-route overrides on other configurations.
                                params.remove(&c.route);
                            } else if let Some(effort) = c.effort {
                                params.entry(c.route).or_default().0.get_or_insert(effort);
                            }
                            Ok(())
                        })?;
                    }
                    "effort" | "fast" | "parameters" | "model" => {
                        let (cat, _, _) = st.registry.catalog(&self.providers, &st.config);
                        let target = if field == "model" {
                            value.clone()
                        } else {
                            st.store.get(&id)?.model
                        };
                        st.permitted_driver(&target)?;
                        let c = cat.metadata.get(&target).context("model not found")?;
                        ensure!(
                            !c.preferences.disabled && (field != "model" || c.visible()),
                            "model not found"
                        );
                        st.store.configure(&id, |raw, params| {
                            if matches!(field.as_str(), "model" | "effort" | "fast") {
                                raw.follow_personal = false;
                            }
                            match field.as_str() {
                                "model" => {
                                    raw.model = target;
                                }
                                "fast" => {
                                    ensure!(c.priority, "Priority not available");
                                    params.entry(c.route.clone()).or_default().1 =
                                        if value.is_empty() {
                                            None
                                        } else {
                                            Some(value.parse()?)
                                        };
                                }
                                "effort" => {
                                    ensure!(
                                        value.is_empty() || c.levels.contains(&value),
                                        "Unsupported reasoning effort"
                                    );
                                    params.entry(c.route.clone()).or_default().0 =
                                        (!value.is_empty()).then_some(value);
                                }
                                _ => {
                                    ensure!(value == "default", "unknown value");
                                    params.remove(&c.route);
                                }
                            }
                            Ok(())
                        })?;
                    }
                    "title" => {
                        ensure!(!value.trim().is_empty(), "empty value");
                        st.store.configure(&id, |s, _| {
                            s.title = value;
                            Ok(())
                        })?;
                    }
                    _ => anyhow::bail!("unknown field"),
                }
            }
            Request::Tree { id } => {
                let session = st.store.get(&id)?;
                r.head = session.head;
                r.tree_cursor = Some(session.last);
                r.tree = st.store.tree(&id)?;
            }
            Request::Preview { id, node } => {
                r.head = st.store.get(&id)?.head;
                let mut e = st.store.preview(&id, node)?;
                redact(&mut e);
                r.preview = Some(e);
            }
            Request::Jump { id, node, expected } => {
                let s = st.store.get(&id)?;
                ensure!(
                    expected.is_none_or(|head| head == s.head),
                    "Head changed; refresh the tree"
                );
                ensure!(
                    !st.runs.contains_key(&id) && s.queued == 0,
                    "stop worker and resolve queue first"
                );
                st.store.jump(&id, node)?;
                r.id = id;
                r.head = node;
            }
            req @ (Request::Edit { .. } | Request::Branch { .. }) => {
                let (id, node, text, expected, edit) = match req {
                    Request::Edit {
                        id,
                        node,
                        text,
                        expected,
                    } => (id, node, text, expected, true),
                    Request::Branch {
                        id,
                        node,
                        text,
                        expected,
                    } => (id, node, text, expected, false),
                    _ => unreachable!(),
                };
                let s = st.store.get(&id)?;
                ensure!(
                    expected.is_none_or(|head| head == s.head),
                    "Head changed; refresh the tree"
                );
                ensure!(
                    !st.runs.contains_key(&id) && s.queued == 0,
                    "stop worker and resolve queue first"
                );
                ensure!(!text.trim().is_empty(), "empty message");
                let (parent, images) = if edit {
                    let old = st.store.preview(&id, node)?;
                    ensure!(
                        old.kind == "user",
                        "edit requires a user node and nonempty message"
                    );
                    let images: Vec<String> = old
                        .data
                        .get("images")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()?
                        .unwrap_or_default();
                    if !images.is_empty() {
                        let name = &s.model;
                        ensure!(
                            self.providers
                                .available(&st.config)
                                .1
                                .iter()
                                .any(|m| &m.name == name && model::vision(m)),
                            "Select a model with image input"
                        );
                    }
                    files = attachments::from_entry(&old)?;
                    (old.parent, images)
                } else {
                    (node, vec![])
                };
                st.store.enqueue_attached(
                    &id,
                    text,
                    "follow".into(),
                    images,
                    Some(parent),
                    files,
                )?;
                self.spawn_worker(&mut st, &id);
                r.id = id;
                r.head = parent;
            }
            Request::Reload => {
                let config = Config::load()?;
                ensure!(
                    config.cell == st.config.cell,
                    "Restart the Host to enable or disable Nous Cell"
                );
                st.directory_revision = uuid::Uuid::new_v4().to_string();
                for (_, token) in st.actions.values() {
                    token.cancel();
                }
                st.registry.invalidate_probes();
                if !config.harness.native() {
                    for run in st
                        .runs
                        .values()
                        .filter(|r| !r.agent.is_empty() && r.agent != "cell")
                    {
                        run.cancel.cancel();
                    }
                }
                st.config = config;
                st.config_epoch += 1;
            }
            Request::UpgradeShutdown => {
                ensure!(
                    st.runs.is_empty()
                        && st.jobs.is_empty()
                        && st.proxy_jobs.is_empty()
                        && st.transfers.is_empty()
                        && st.store.all()?.iter().all(Session::upgrade_idle)
                        && st.store.tasks().all(Task::finished),
                    "Host has pending work"
                );
                self.shutdown.cancel();
            }
            Request::Shutdown => {
                ensure!(
                    st.runs.is_empty() && st.actions.is_empty(),
                    "host has active sessions"
                );
                self.shutdown.cancel();
            }
            Request::Search { .. }
            | Request::Sync { .. }
            | Request::Extension { .. }
            | Request::Browse { .. }
            | Request::Login { .. }
            | Request::Callback { .. }
            | Request::Provider { .. } => unreachable!(),
        }
        Ok(r)
    }
    // Both adapters explicitly publish a replacement at stream start/reset.
    // Between replacements only append to the two potentially large strings.
    fn publish(
        &self,
        id: &str,
        action: &str,
        mut frame: Entry,
        text: &str,
        thought: Option<&str>,
        append: bool,
    ) {
        let mut st = self.lock();
        let stamp = st.rev + 1;
        let Some(run) = st.runs.get_mut(id) else {
            return;
        };
        let old = run.live.draft.take();
        let append = append
            && run.live.tools.is_empty()
            && run.live.text.is_empty()
            && run.live.question.is_none()
            && run.live.directory_prompt.is_none()
            && old.as_ref().is_some_and(|e| {
                let [body, reasoning] = live_sync::lengths(e);
                text.get(body..).is_some() && thought.unwrap_or_default().get(reasoning..).is_some()
            });
        let mut prior = old.filter(|_| append).unwrap_or_default();
        prior.text.push_str(&text[prior.text.len()..]);
        frame.text = prior.text;
        if let Some(t) = thought {
            let mut reasoning = match prior.data.get_mut("reasoning").map(Value::take) {
                Some(Value::String(s)) => s,
                _ => String::new(),
            };
            reasoning.push_str(&t[reasoning.len()..]);
            frame.data["reasoning"] = Value::String(reasoning);
        }
        if run.live.action != action {
            run.changes.action = stamp;
        }
        run.live = Live {
            action: action.into(),
            draft: Some(frame),
            ..Default::default()
        };
        run.changes.draft = stamp;
        if append {
            st.streamed();
        } else {
            st.rev += 1;
        }
    }
    fn progress(&self, id: &str, label: &str, call: Option<&str>) -> Progress {
        let (engine, id, label) = (self.clone(), id.to_string(), label.to_string());
        let call = call.map(str::to_owned);
        let progress = move |out: String| {
            let mut st = engine.lock();
            let stamp = st.rev + 1;
            if let Some(run) = st.runs.get_mut(&id) {
                if run.live.action != label {
                    run.changes.action = stamp;
                    run.live.action.clone_from(&label);
                }
                if let Some(key) = &call {
                    run.changes.tools.insert(key.clone(), stamp);
                    run.live.tools.insert(key.clone(), out);
                } else {
                    run.changes.text = stamp;
                    run.live.text = out;
                }
                st.streamed();
            }
        };
        progress(String::new());
        Arc::new(progress)
    }
    async fn host_shell(
        &self,
        s: &Session,
        item: Pending,
        cancel: &CancellationToken,
        meter: &metrics::Meter,
    ) -> Result<()> {
        let id = &s.id;

        let (op, scopes) = {
            let mut st = self.lock();
            ensure!(
                st.config.harness.extension("shell", false)
                    && st.runs[id].policy == st.config.harness,
                "Policy denied: explicit Shell"
            );
            budget::tool("shell", &item.text)?;
            let node = st.store.get(id)?.head;
            let scopes = if st.config.harness.task_verification == Some(false) {
                Default::default()
            } else {
                st.store.check_files(id)?
            };
            (
                st.store
                    .begin_operation(id, OpKind::Shell, Some(node), false)?,
                scopes,
            )
        };
        let capture = || {
            let path = s.path.clone();
            let files = scopes.clone();
            async move {
                if files.is_empty() {
                    return Default::default();
                }
                tokio::task::spawn_blocking(move || artifacts::capture(&path, &files))
                    .await
                    .unwrap_or_default()
            }
        };
        let mut stamps: artifacts::Stamps = capture().await;
        let timer = meter.tool();
        let start = std::time::Instant::now();
        let output = tools::shell(
            &tools::cwd(s),
            &item.text,
            None,
            86400,
            cancel,
            self.progress(id, "Shell", None),
        )
        .await;
        drop(timer);
        if !stamps.is_empty() {
            let after = capture().await;
            stamps.retain(|key, digest| after.get(key) == Some(digest));
        }
        let mut st = self.lock();
        let output = match output {
            Ok(v) => v,
            Err(mut e) => {
                if let Some(f) = e.downcast_mut::<tools::ShellFailure>() {
                    f.2 = stamps;
                }
                st.store.end_operation(id, op, true)?;
                return Err(e);
            }
        };
        st.store.append_receipt(
            id,
            Entry {
                kind: "output".into(),
                text: output,
                at: now(),
                data: json!({"ms":start.elapsed().as_millis(),"shell_exit":0,"checked_deliveries":stamps}),
                ..Default::default()
            },
            Some(op.receipt(false)),
        )?;
        st.runs.get_mut(id).unwrap().live = Live::default();
        st.rev += 1;
        Ok(())
    }
    async fn cell_turn(
        &self,
        turn: &runtime::Turn,
        item: Pending,
        cancel: &CancellationToken,
        meter: &metrics::Meter,
    ) -> Result<()> {
        let id = &turn.session.id;
        let (cfg, s, model, root) = {
            let st = self.lock();
            let s = turn.session.clone();
            let mut model = self
                .providers
                .available(&st.config)
                .1
                .into_iter()
                .find(|m| m.name == s.model && !m.capabilities.preferences.disabled);
            if let Some(m) = &mut model {
                m.effort.clone_from(&s.effort);
                m.fast = s.fast;
            }
            ensure!(
                st.runs[id].policy == st.config.harness,
                "Policy changed before execution"
            );
            (st.config.clone(), s, model, st.store.initialization(id)?)
        };
        let model = model.context("model missing; change model or reload configuration")?;
        if let Some(choice) = &item.delegation {
            ensure!(
                model.capabilities.route == choice.route
                    && model.extra.get("model").is_none_or(|v| v == &model.id),
                "Delegation provider changed"
            );
        }
        let m = &model;
        let primary = s.personal && continuity::main(id);
        let manual = item.mode == "compact";
        let mut pending_input = (!manual && !item.peer()).then_some(item.text);
        let mut pressure = 0;
        let mut summaries = 0;
        loop {
            ensure!(!cancel.is_cancelled(), "cancelled");
            let plan = {
                let mut st = self.lock();
                // Child usage may have settled during a prompt or tool batch.
                // Deliver it before the next round without splitting the batch.
                if cfg.harness.budget.reported_tokens != 0 {
                    st.token_notice(id)?;
                }
                st.store.model_path(id)?
            };
            let mut entries = tokio::task::spawn_blocking(move || plan.load(|_| {})).await??;
            let root = continuity::effective_root(&mut entries, root.clone())?;
            loop {
                if let Some(input) = pending_input.take() {
                    let project = s.path.clone();
                    let personal = s.personal;
                    let instructions = cfg.instructions.clone();
                    let mut sources = tokio::task::spawn_blocking({
                        let input = input.clone();
                        move || {
                            if primary {
                                context::primary_sources(&project, &instructions, &input)
                            } else if personal {
                                context::personal_sources(&project, &instructions, &input)
                            } else {
                                context::sources(&project, &instructions, &input)
                            }
                        }
                    })
                    .await?;
                    for e in cfg.extensions.iter().filter(|e| e.slot == "context") {
                        if !cfg.harness.extension(&e.name, true) {
                            continue;
                        }
                        let op = {
                            let mut st = self.lock();
                            ensure!(
                                st.config.harness.extension(&e.name, true)
                                    && st.config.harness == cfg.harness
                                    && tools::policy::same_extension(
                                        &cfg, &st.config, &e.name, "context"
                                    ),
                                "Policy denied: context extension changed"
                            );
                            budget::tool(&e.name, &input)?;
                            st.store
                                .begin_operation(id, OpKind::Extension, None, false)?
                        };
                        let _timer = meter.tool();
                        let output = tools::shell(
                            &tools::cwd(&s),
                            &e.command,
                            Some(json!({"session":id,"input":input})),
                            60,
                            cancel,
                            self.progress(id, &e.name, None),
                        )
                        .await;
                        self.lock().store.end_operation(id, op, output.is_err())?;
                        let output = output?;
                        sources.insert(
                            format!("Extension {}", e.name),
                            format!("{}:\n{output}", e.description),
                        );
                    }
                    let updates = context::changes(&root, &entries, sources);
                    if !updates.is_empty() {
                        let last = entries.last_mut().context("missing input")?;
                        let mut st = self.lock();
                        st.store.append_context(id, last.id, updates.clone())?;
                        st.config_epoch += 1;
                        last.data["context"] = updates.into();
                    }
                }
                // Admit one node at a time so each user gets its own context updates.
                // Drain to a fixed point before issuing a single model request.
                if manual {
                    break;
                }
                let Some(input) = self.next_steer(turn)? else {
                    break;
                };
                pending_input = (!input.peer()).then_some(input.text);
                let delta = self.lock().store.latest_input(id)?;
                entries.extend(tokio::task::spawn_blocking(move || delta.load(|_| {})).await??);
            }
            let (mut defs, originals) = if self.lock().config.harness == cfg.harness {
                continuity::project_tools(&mut entries, &cfg, s.personal, primary)
            } else {
                // A changed policy invalidates this turn's remaining grants.
                // Avoid projecting evidence when its recovery tool is unavailable.
                (vec![], Default::default())
            };
            {
                let st = self.lock();
                let scope = tools::catalog::Scope::session(s.personal, primary);
                defs.retain(|d| {
                    let n = d["function"]["name"].as_str().unwrap_or_default();
                    scope.effect(&cfg, n) != tools::catalog::Effect::Extension
                        || tools::policy::same_extension(&cfg, &st.config, n, "tool")
                });
            }
            let plan = if primary {
                let usage = context::measure(&entries, m, root.message.clone(), defs.clone(), id);
                let limit = continuity::limit(m);
                if manual || pressure > 0 || usage.used >= limit {
                    ensure!(
                        summaries < 3,
                        "Context too large. Shorten the message or switch models."
                    );
                    let fresh = context::Initialization::primary(&s.path, &cfg.instructions);
                    let mode = if manual {
                        continuity::Boundary::Manual
                    } else {
                        continuity::Boundary::Pressure(pressure + summaries)
                    };
                    let tasks = self
                        .lock()
                        .store
                        .tasks()
                        .filter(|t| t.source == *id && t.branch == s.branch)
                        .cloned()
                        .collect::<Vec<_>>();
                    let mut next = continuity::checkpoint(
                        &entries,
                        fresh,
                        &tasks,
                        mode,
                        &continuity::settings(id),
                        limit.saturating_sub(usage.tools + usage.system),
                    )?;
                    continuity::record_usage(&mut next, &entries, m, defs, id, usage.used);
                    let mut st = self.lock();
                    ensure!(!cancel.is_cancelled(), "cancelled");
                    st.store.append(id, next)?;
                    metrics::checkpoint(id);
                    st.rev += 1;
                    if manual {
                        break;
                    }
                    summaries += 1;
                    pressure = 0;
                    continue;
                }
                context::Plan {
                    messages: std::iter::once(root.message.clone())
                        .chain(model::history(&entries, m))
                        .collect(),
                    compact: false,
                    retain: 0,
                }
            } else {
                context::project_with_originals(
                    &entries,
                    m,
                    &root.message,
                    &defs,
                    manual,
                    pressure,
                    &originals,
                )?
            };
            drop(originals);
            let compact = plan.compact;
            ensure!(
                !compact || summaries < 2,
                "Context too large. Shorten the message or switch models."
            );
            let mut gate = permission::Batch::new(
                &cfg,
                tools::catalog::Scope::session(s.personal, primary),
                &defs,
            );
            let request = model::body(m, id, plan.messages, if compact { vec![] } else { defs });
            let stats = diagnostics::enabled().then(|| {
                diagnostics::RequestStats::capture(m, &entries, &root.message, &request, compact)
            });
            let anchor = (!compact).then(|| context::anchor(&request));
            let at = now();
            let mut answer = model::Answer::default();
            let update = |a: &model::Answer| {
                self.publish(
                    id,
                    if compact { "Summarizing" } else { a.action() },
                    a.frame(&m.name, compact, at),
                    &a.text,
                    Some(&a.reasoning),
                    !a.text.is_empty() || !a.reasoning.is_empty() || !a.calls.is_empty(),
                );
            };
            update(&answer);
            let result = tokio::select! {
                _=cancel.cancelled()=>Err(anyhow::anyhow!("cancelled")),
                result = model::complete(&self.providers, m, request, &mut answer, meter, update,model::Origin::Chat { id, primary, personal: s.personal, compact, stats:stats.as_ref() }) => result,
            };
            if cfg.harness.budget.reported_tokens != 0 {
                self.lock().token_notice(id)?;
            }
            if result.is_err() {
                update(&answer);
            }
            match result {
                Err(e) if pressure < 3 && context::overflow(&e.to_string()) => {
                    pressure += 1;
                    continue;
                }
                other => other?,
            };
            ensure!(!compact || !answer.text.is_empty(), "Empty summary");
            if !compact {
                summaries = 0;
                pressure = 0;
            }
            if answer.usage.is_object() {
                answer.usage["route"] = m.capabilities.route.clone().into();
            }
            let calls = answer.calls_in_order();
            ensure!(
                !compact || calls.is_empty(),
                "Unexpected tool during summary"
            );
            gate.approve(self, id, &calls, cancel).await?;
            let mut entry = answer.draft(&m.name, compact, at);
            if !answer.actual_model.is_empty() {
                entry.data["reported_model"] = json!(answer.actual_model);
            }
            let meta = json!({"executor":"cell","effort":s.effort,"fast":s.fast,"anchor":anchor,"tokens":answer.tokens,"model_id":m.id,"provider":m.api,"account":m.account,"usage":answer.usage});
            if let Value::Object(meta) = meta {
                entry.data.as_object_mut().unwrap().extend(meta);
            }
            entry.data["output"] = Value::Array(answer.items.values().cloned().collect());
            let last_call;
            {
                let mut st = self.lock();
                st.rev += 1;
                if compact && plan.retain > 0 {
                    entry.data["firstKept"] = entries[entries.len() - plan.retain].id.into();
                }
                st.store.append(id, entry)?;
                // The call nodes are contiguous in the just-committed group.
                last_call = if calls.is_empty() {
                    0
                } else {
                    st.store.get(id)?.head
                };
                if let Some(r) = st.runs.get_mut(id) {
                    r.live = Live::default();
                }
            }
            gate.first = last_call + 1 - calls.len() as i64;
            if compact && !manual {
                summaries += 1;

                pressure = 0;
                continue;
            }
            if compact {
                break;
            }
            // Only adjacent file reads can overlap. Never move a read across
            // a shell, a write, an extension or an externally billed request.
            // A successful chat-only answer is final. Avoid an extra model
            // request just to obtain empty text or a redundant closing line.
            let mut complete = true;
            let mut remaining = calls.as_slice();
            while !remaining.is_empty() {
                if s.personal && remaining[0].name == chat::NAME {
                    let node = last_call + 1 - remaining.len() as i64;
                    let mut st = self.lock();
                    ensure!(
                        !cancel.is_cancelled() && st.runs.contains_key(id),
                        "cancelled"
                    );
                    let _timer = meter.tool();
                    gate.check(&st.config, &st.runs[id].token, node, remaining[0])?;
                    budget::tool(&remaining[0].name, &remaining[0].arguments)?;
                    complete &= st.store.emit_chat(id, remaining[0], node)?;
                    st.rev += 1;
                    remaining = &remaining[1..];
                    continue;
                }
                complete = false;
                let count = remaining
                    .iter()
                    .take(4)
                    .take_while(|c| c.name == "read")
                    .count()
                    .max(1);
                let (batch, rest) = remaining.split_at(count);
                let jobs = batch.iter().enumerate().map(|(i, call)| {
                    let node = last_call + 1 - (remaining.len() - i) as i64;
                    self.run_tool(&s, &gate, m, call, node, cancel)
                });
                for result in futures_util::future::join_all(jobs).await {
                    result?;
                }
                remaining = rest;
            }
            if self.collect_children(id, complete, cancel).await? {
                continue;
            }
            if complete {
                let Some(input) = self.next_steer(turn)? else {
                    break;
                };
                pending_input = (!input.peer()).then_some(input.text);
            }
        }
        Ok(())
    }
    fn next_steer(&self, turn: &runtime::Turn) -> Result<Option<Pending>> {
        let mut st = self.lock();
        if !st.can_steer(&turn.session.id)? {
            return Ok(None);
        }
        st.admit_steer(turn)
    }

    async fn wait_for_answer(
        &self,
        id: &str,
        node: i64,
        call: &model::Call,
        questions: ask::Questions,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let setup = std::time::Instant::now();
        let (resume, done) = tokio::sync::oneshot::channel();
        {
            let mut st = self.lock();
            ensure!(!cancel.is_cancelled(), "cancelled");
            let run = st.runs.get_mut(id).context("not running")?;
            run.live.action = ask::WAITING.into();
            run.live.question = Some(node);
            run.live.tools.insert(call.id.clone(), String::new());
            run.waiting = Some(Waiting {
                questions,
                metadata: json!({"id":call.id, "name":call.name, "args":call.arguments, "images":[]}),
                setup_ms: setup.elapsed().as_millis() as u64,
                resume,
            });
            run.refresh_activity();
            if run.policy.budget.enabled() {
                st.budget_checkpoint(id)?;
            }
            st.rev += 1;
        }
        tokio::select! {
            result = done => result?,
            _ = cancel.cancelled() => {
                let mut st = self.lock();
                // An answer may already have committed before Stop won the select.
                if st.runs.get(id).is_some_and(|r| r.live.question == Some(node)) {
                    st.finish_question(id,node,None)?;
                    st.rev += 1;
                }
            }
        }
        Ok(())
    }

    async fn run_tool(
        &self,
        s: &Session,
        gate: &permission::Batch<'_>,
        m: &Model,
        call: &model::Call,
        node: i64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let id = s.id.as_str();
        ensure!(!cancel.is_cancelled(), "cancelled");
        let timer = self.lock().runs[id].meter.tool();
        let cfg = gate.cfg;
        let allowed = {
            let st = self.lock();
            gate.check(&st.config, &st.runs[id].token, node, call)
        };
        let start = std::time::Instant::now();
        let mut images = vec![];
        let mut file_kind = None;
        let mut receipt = |(text, kind)| {
            file_kind = kind;
            text
        };
        let denied = allowed.is_err();
        if !denied {
            budget::tool(&call.name, &call.arguments)?;
        }
        if diagnostics::enabled() {
            let shadow = matches!(cfg.harness.mode, tools::policy::Mode::Observe)
                && allowed
                    .as_ref()
                    .is_ok_and(|e| !tools::policy::Harness::read_only(*e));
            if denied || shadow {
                self.lock().runs[id]
                    .meter
                    .mark(diagnostics::Mark::Policy { denied });
            }
        }
        let mut operation = None;
        let result = if let Err(e) = allowed {
            Err(e)
        } else if call.name == "ask_user" {
            match ask::Questions::parse(&call.arguments) {
                Ok(questions) => {
                    drop(timer);
                    return self
                        .wait_for_answer(id, node, call, questions, cancel)
                        .await;
                }
                Err(err) => Err(err),
            }
        } else {
            let progress = self.progress(id, &call.name, Some(&call.id));
            let parsed = (|| -> Result<Value> {
                let mut args: Value = serde_json::from_str(&call.arguments)?;
                ensure!(args.is_object(), "Expected tool arguments");
                if cfg.harness.strict()
                    && matches!(call.name.as_str(), "read" | "write" | "edit" | "search")
                {
                    ensure!(
                        call.name != "read" || args.get("query").is_none(),
                        "Use workspace search"
                    );
                    let file = args["path"]
                        .as_str()
                        .or_else(|| (call.name == "search").then_some("."))
                        .context("Missing path")?;
                    args["path"] = json!(tools::policy::checked_path(
                        &tools::cwd(s),
                        file,
                        call.name == "write"
                    )?);
                }
                Ok(args)
            })();
            if parsed.is_ok()
                && let Some(kind) = OpKind::tool(allowed?, &call.name)
            {
                let mut st = self.lock();
                gate.check(&st.config, &st.runs[id].token, node, call)?;
                ensure!(!cancel.is_cancelled(), "cancelled");
                operation = Some(st.store.begin_operation(id, kind, Some(node), false)?);
            }
            match parsed {
                Ok(args) if call.name == "search" && cfg.harness.strict() => {
                    let root = tools::cwd(s);
                    let cancel = cancel.clone();
                    tokio::task::spawn_blocking(move || {
                        subagents::search_workspace(
                            &root.canonicalize()?,
                            PathBuf::from(args["path"].as_str().context("Missing path")?),
                            args["query"].as_str().context("Missing query")?,
                            &cancel,
                        )
                    })
                    .await?
                }
                Ok(args) if subagent::is_tool(&call.name) => {
                    self.child_tool(s, node, &call.name, args, cancel).await
                }
                Ok(args) if crate::peer::is_tool(&call.name) => {
                    let token = self.lock().runs[id].token.clone();
                    self.peer(&token, &call.name, args).await.map(|r| r.text)
                }
                Ok(args)
                    if call.name == "read_evidence"
                        && ((s.personal && continuity::main(id))
                            || continuity::project_evidence(cfg, s.personal)) =>
                {
                    let node = args["node"].as_i64().unwrap_or(0);
                    self.lock().store.evidence(id, node).and_then(|e| {
                        ensure!(
                            s.personal || continuity::project_text(&e),
                            "Expected a successful text read"
                        );
                        let offset = match args.get("offset") {
                            Some(v) if !s.personal => v.as_u64().context("Invalid offset")?,
                            _ => args["offset"].as_u64().unwrap_or_default(),
                        };
                        continuity::evidence(e, offset)
                    })
                }
                Ok(args) if matches!(call.name.as_str(), "web_search" | "web_fetch") => {
                    web::run(&self.providers, call.name == "web_search", &args, cancel).await
                }
                Ok(args) if call.name == "read" => {
                    let probe = match args["path"].as_str() {
                        Some(file) => probe_tool_image(s, file.to_owned()).await,
                        None => Ok(None),
                    };
                    match probe {
                        Ok(Some((file, url))) if model::vision(m) => {
                            images.push(url);
                            Ok(format!("Image: {file}"))
                        }
                        Ok(Some(_)) => Err(anyhow::anyhow!("Select a model with image input")),
                        Ok(None) => tools::execute(cfg, s, &call.name, args, cancel, progress)
                            .await
                            .map(&mut receipt),
                        // Report probe errors alongside other tool results, not as turn failures.
                        Err(err) => Err(err),
                    }
                }
                Ok(args) => tools::execute(cfg, s, &call.name, args, cancel, progress)
                    .await
                    .map(&mut receipt),
                Err(e) => Err(e),
            }
        };
        drop(timer);
        let failed = result.is_err();
        let mut text = result.unwrap_or_else(|e| format!("Error: {e:#}"));
        if !denied && budget::outcome(call, &text) {
            text.push_str("\n[Repeat limit reached. Review this result before requesting the same operation.]");
        }
        let mut st = self.lock();
        st.rev += 1;
        let mut data = json!({
            "id":call.id, "name":call.name, "args":call.arguments, "failed":failed,
            "cancelled":failed && cancel.is_cancelled(), "images":images, "ms":start.elapsed().as_millis()
        });
        if let Some(kind) = file_kind {
            data["file_kind"] = json!(kind)
        }
        if denied {
            data["policy_denied"] = true.into();
        }
        st.store.append_receipt(
            id,
            Entry {
                kind: "tool".into(),
                text,
                data,
                at: now(),
                ..Default::default()
            },
            operation.map(|op| op.receipt(failed)),
        )?;
        if let Some(r) = st.runs.get_mut(id) {
            r.live.tools.remove(&call.id);
            r.changes.tools.remove(&call.id);
            if r.live.tools.is_empty() {
                r.live.action.clear();
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn tool_image_probe_preserves_image_size_error_and_text_fallback() -> Result<()> {
    use std::io::Write;
    let dir = tempfile::tempdir()?;
    let s = Session {
        path: dir.path().display().to_string(),
        ..Default::default()
    };
    fs::write(dir.path().join("plain.txt"), "plain text")?;
    assert!(probe_tool_image(&s, "plain.txt".into()).await?.is_none());
    assert!(probe_tool_image(&s, "missing".into()).await?.is_none());

    let mut image = fs::File::create(dir.path().join("image.png"))?;
    image.write_all(b"\x89PNG\r\n\x1a\n")?;
    let (file, url) = probe_tool_image(&s, "image.png".into())
        .await?
        .context("expected an image")?;
    assert_eq!(file, "image.png");
    assert_eq!(url, "data:image/png;base64,iVBORw0KGgo=");

    image.set_len(8 * 1024 * 1024 + 1)?;
    let error = probe_tool_image(&s, "image.png".into()).await.unwrap_err();
    assert_eq!(error.to_string(), "Image exceeds 8 MiB");
    Ok(())
}

#[test]
fn remote_attachment_input_rejects_local_authority_and_nested_operations() -> Result<()> {
    let d = tempfile::tempdir()?;
    let path = d.path().join("sample.txt");
    fs::write(&path, "fixture")?;
    let local = attachments::select(&path)?;
    let mut remote = local.clone();
    remote.source = "remote".into();
    remote.path.clear();
    remote.identity.clear();
    let submit = |mode: &str| Request::Submit {
        id: "destination".into(),
        text: String::new(),
        mode: mode.into(),
        branch: None,
        images: vec![],
    };
    let files = std::slice::from_ref(&remote);
    validate_remote_input(&submit("follow"), files)?;
    validate_remote_input(&submit("steer"), files)?;
    assert!(validate_remote_input(&submit("shell"), files).is_err());
    assert!(
        validate_remote_input(
            &submit("follow").with_attachments(vec![local.clone()]),
            files
        )
        .is_err()
    );
    assert!(validate_remote_input(&submit("follow"), &[local]).is_err());
    assert!(attachments::validate(files.to_vec()).is_err());
    remote.targets.push("local".into());
    assert!(validate_remote_input(&submit("follow"), &[remote]).is_err());
    Ok(())
}

// Modified for Nous.
