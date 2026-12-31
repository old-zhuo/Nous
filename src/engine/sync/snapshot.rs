//! Nous projection pipeline. Under the writer lock capture one consistent
//! revision and immutable disk offsets. Only the worker reads journal bodies.
use super::*;
use crate::store::ReadPlan;

pub(in crate::engine) struct Query {
    pub stream: Option<Box<StreamCursor>>,
    pub contact: bool,
    pub id: String,
    pub after: i64,
    pub revision: u64,
}

#[derive(Default)]
struct Work {
    reply: Reply,
    history: Option<ReadPlan>,
    measure: Option<Measurement>,
}

struct Measurement {
    key: ProjectionKey,
    plan: ReadPlan,
    model: Model,
    root: context::Initialization,
    personal: bool,
    config: Config,
}
impl Measurement {
    fn resolve(self, sid: &str) -> Result<(ProjectionKey, metrics::ContextMetrics)> {
        let mut entries = self.plan.load(|_| {})?;
        let primary = self.personal && continuity::main(sid);
        let root = continuity::effective_root(&mut entries, self.root)?.message;
        let (defs, _) =
            continuity::project_tools(&mut entries, &self.config, self.personal, primary);
        let usage = context::measure(&entries, &self.model, root, defs, sid);
        Ok((self.key, usage))
    }
}

impl Engine {
    pub(in crate::engine) async fn sync_reply(&self, query: Query) -> Result<Reply> {
        let Work {
            mut reply,
            history,
            measure,
        } = self.lock().prepare_sync(&self.providers, &query)?;
        if history.is_none() && measure.is_none() {
            return Ok(reply);
        }
        // One blocking dispatch per response; never retain the state guard
        // across disk reads or waits, and never publish a partially read reply.
        let sid = query.id;
        let (entries, usage) = tokio::task::spawn_blocking(move || -> Result<_> {
            let entries = history.map(|p| p.load(redact)).transpose()?;
            let usage = measure.map(|m| m.resolve(&sid)).transpose()?;
            Ok((entries, usage))
        })
        .await??;
        if let Some(entries) = entries {
            reply
                .snapshot
                .as_mut()
                .context("history without snapshot")?
                .entries = entries;
        }
        if let Some((key, usage)) = usage {
            reply
                .metrics
                .as_mut()
                .context("missing session metrics")?
                .context = Some(usage);
            if let Some((wanted, slot)) = self
                .lock()
                .projections
                .get_mut(&reply.snapshot.as_ref().context("missing snapshot")?.id)
                && *wanted == key
            {
                *slot = Some(usage);
            }
        }
        Ok(reply)
    }
}

impl State {
    fn prepare_sync(&mut self, providers: &providers::Providers, q: &Query) -> Result<Work> {
        let id = q.id.as_str();
        let checkpoint = q
            .stream
            .as_deref()
            .filter(|c| self.accepts(c, id, q.contact, q.after, q.revision));
        if let Some(reply) = checkpoint.and_then(|c| self.incremental(c)) {
            return Ok(Work {
                reply,
                ..Default::default()
            });
        }
        let reset = q.stream.is_some() && checkpoint.is_none();
        let (after, revision) = if reset { (0, 0) } else { (q.after, q.revision) };
        let mut work = Work::default();
        if !id.is_empty()
            && (revision != self.rev || self.runs.contains_key(id))
            && !self.store.get(id)?.model.starts_with("agent:")
        {
            work.reply.metrics = Some(Box::new(metrics::Metrics::new(
                self.store.meter(id)?.snapshot(),
                self.projections.get(id).and_then(|(_, c)| *c),
            )));
        }
        if revision == self.rev {
            return Ok(work);
        }
        let mut snap = self.overview(providers, id, q.contact)?;
        let mut last = 0;
        if !id.is_empty() {
            let plan = self.select_session(id, after, &mut snap)?;
            work.history = (!plan.is_empty()).then_some(plan);
            let session = snap
                .sessions
                .iter()
                .find(|s| s.id == id)
                .context("unknown session")?;
            last = session.last;
            if let Some(m) = providers
                .available(&self.config)
                .1
                .into_iter()
                .find(|m| m.name == session.model)
            {
                work.measure = self.measurement(session, m)?;
            } else {
                self.projections.remove(id);
                work.reply.metrics = None;
            }
        }
        if q.stream.is_some() {
            work.reply.cursor = Some(self.cursor(id, q.contact, last, &work.reply));
        }
        work.reply.snapshot = Some(snap);
        Ok(work)
    }

    fn overview(
        &self,
        providers: &providers::Providers,
        id: &str,
        contact: bool,
    ) -> Result<Snapshot> {
        let (catalog, routes, agents) = self.registry.catalog(providers, &self.config);
        let mut agents = agents;
        self.agent_progress_fields(&mut agents);
        let mut snap = Snapshot {
            subagent_settings: Some(subagent::settings::load()),
            directory_policy: Some(DirectoryPolicy {
                revision: self.directory_revision.clone(),
                full: self.config.full_project_access,
                roots: self.config.project_roots.clone(),
                default: self.config.default_project_directory.clone(),
            }),
            routed_starts: true,
            workspaces: self.workspaces.paths(&[]),
            route_defaults: Some(self.store.defaults.clone()),
            catalog,
            id: id.into(),
            revision: self.rev,
            sessions: self.store.all()?,
            contact: if contact {
                self.store.contact()
            } else {
                Vec::new()
            },
            personal_path: personal_path()?,
            tasks: self
                .store
                .tasks()
                .map(|t| {
                    let mut t = t.clone();
                    if t.source != id {
                        t.result.clear();
                        t.acceptance.clear();
                        t.artifacts.clear();
                        // Keep the derived status available without exposing content digests.
                        if !t.artifact_digest.is_empty() {
                            t.artifact_digest = "redacted".into();
                            if let Some(c) = &mut t.verification {
                                c.artifact_digest = "redacted".into();
                            }
                        }
                    }
                    t.signature.clear();
                    t.endpoint.clear();
                    t
                })
                .collect(),
            models: routes,
            agents,
            links: self.network.links(id),
            extensions: self.config.extensions.clone(),
            root: dirs::home_dir().unwrap_or_default().display().to_string(),
            ..Default::default()
        };
        self.store
            .resolve_sessions(&mut snap.sessions, &snap.catalog)?;
        for session in &mut snap.sessions {
            if let Some(run) = self.runs.get(&session.id) {
                session.activity = run.live.action.clone();
            }
        }

        Ok(snap)
    }
    fn select_session(&self, id: &str, after: i64, snap: &mut Snapshot) -> Result<ReadPlan> {
        snap.subagents = self.summaries(id);
        snap.child_tokens = self.child_tokens(id);
        let (reset, plan) = self.store.delta(id, after)?;
        snap.reset = reset;

        snap.queue = self.store.pending(id)?;
        snap.can_steer = self.can_steer(id)?;
        for item in &mut snap.queue {
            item.delivering = self
                .runs
                .get(id)
                .is_some_and(|r| r.delivering.contains(&item.id));
            if !item.peer() {
                continue;
            }
            let env: Value = serde_json::from_str(&item.text)?;
            item.text = format!(
                "{} {} · {}",
                env["agent"].as_str().unwrap_or_default(),
                clip(env["from"].as_str().unwrap_or_default(), 8),
                env["message"].as_str().unwrap_or_default()
            );
        }

        if let Some(run) = self.runs.get(id) {
            snap.live = run.live.clone();
        }
        Ok(plan)
    }
    fn measurement(&mut self, session: &Session, mut m: Model) -> Result<Option<Measurement>> {
        let id = &session.id;
        m.effort.clone_from(&session.effort);
        m.fast = session.fast;
        let key = ProjectionKey {
            head: session.head,
            route: m.capabilities.route.clone(),
            model: m.name.clone(),
            effort: m.effort.clone(),
            window: m.capabilities.window(),
            vision: model::vision(&m),
            config_epoch: self.config_epoch,
        };

        if self
            .projections
            .get(id)
            .is_some_and(|(old, value)| old == &key && value.is_some())
        {
            return Ok(None);
        }
        let plan = self.store.model_path(id)?;
        let root = self.store.initialization(id)?;
        self.projections.insert(id.clone(), (key.clone(), None));
        Ok(Some(Measurement {
            key,
            plan,
            model: m,
            root,
            personal: session.personal,
            config: self.config.clone(),
        }))
    }
}

impl State {
    pub(in crate::engine) fn agent_progress_fields(&self, agents: &mut [AgentInfo]) {
        for a in agents {
            a.pending_proxy = a.auto_update
                && self.pending_proxy.contains(&a.id)
                && !self.jobs.contains_key(&a.id);
            if let Some(progress) = self.jobs.get(&a.id) {
                a.progress = progress.clone();
            } else if let Some(error) = self.job_errors.get(&a.id) {
                a.progress = format!("Error: {error}");
            }
        }
    }
}
