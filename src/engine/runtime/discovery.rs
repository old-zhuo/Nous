//! Each adapter owns one cancellable discovery generation. Both replacement
//! and publication are serialized by the same Host lock.
use super::*;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::time::{Instant, timeout_at};

// An OS path lookup can outlive its waiter. Keep its slot until the blocking
// call actually returns, even after a newer discovery cancels this generation.
async fn path_io<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(6);
    let permit = SLOTS.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        read()
    })
    .await?)
}

impl Driver {
    pub(super) async fn probe_command(&self) -> Result<Command> {
        let driver = self.clone();
        path_io(move || driver.command()).await?
    }
}

struct Probe {
    kind: Adapter,
    generation: CancellationToken,
    config: managed::Config,
}
impl Probe {
    async fn discover(
        &self,
        wait: Duration,
        load: impl FnOnce() -> Driver + Send + 'static,
    ) -> Driver {
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut d = match timeout(wait, path_io(load)).await {
            Ok(Ok(driver)) => driver,
            result => {
                // Don't re-advertise a previously verified path or model list.
                let mut d = Driver::from_sources(self.kind, self.config.clone(), vec![]);
                d.probed = true;
                d.timed_out = result.is_err();
                d.status = if d.timed_out {
                    "Path discovery timed out"
                } else {
                    "Path discovery failed"
                }
                .into();
                return d;
            }
        };
        if !d.path.as_os_str().is_empty() && timeout_at(deadline, d.detect()).await.is_err() {
            d.status = "Probe timed out".into();
            d.timed_out = true;
            d.probed = true;
            d.models.clear();
            d.catalog_ready = false;
            d.auth = "unknown";
        }
        d
    }
}

impl Registry {
    pub(in crate::engine) fn invalidate_probes(&self) {
        for d in &self.0 {
            d.generation.cancel();
        }
    }
    fn begin_probe(&mut self, kind: Adapter) -> Probe {
        let d = self.0.iter_mut().find(|d| d.kind == kind).unwrap();
        d.generation.cancel();
        d.generation = CancellationToken::new();
        Probe {
            kind,
            generation: d.generation.clone(),
            config: d.config.clone(),
        }
    }
    fn publish_probe(&mut self, probe: Probe, mut result: Driver) -> bool {
        if probe.generation.is_cancelled() || probe.kind != result.kind {
            return false;
        }
        let slot = self.0.iter_mut().find(|d| d.kind == probe.kind).unwrap();
        // A scheduled version check can finish while the same CLI is probing.
        // Keep newer management metadata without discarding protocol results.
        if slot.config != probe.config && slot.config.same_source(&result.config) {
            result.config = slot.config.clone();
        }
        result.generation = probe.generation;
        *slot = result;
        true
    }
}
impl Engine {
    async fn run_probe(&self, probe: Probe) {
        let kind = probe.kind;
        let result = tokio::select! {
            _=self.shutdown.cancelled()=>return,
            _=probe.generation.cancelled()=>return,
            d=probe.discover(Duration::from_secs(5),move || Driver::load(kind))=>d,
        };
        let mut st = self.lock();
        if st.config.harness.native() && st.registry.publish_probe(probe, result) {
            st.rev += 1;
        }
    }
    pub(in crate::engine) async fn refresh_agent(&self, id: &str) -> Result<()> {
        let probe = {
            let mut st = self.lock();
            ensure!(
                st.config.harness.native(),
                "Policy denied: native discovery"
            );
            st.registry.begin_probe(adapter(id)?)
        };
        self.run_probe(probe).await;
        Ok(())
    }
    pub(in crate::engine) async fn rediscover(&self) {
        let mut tasks = FuturesUnordered::new();
        {
            let mut st = self.lock();
            if !st.config.harness.native() {
                return;
            }
            for kind in [Pi, Codex, Claude] {
                tasks.push(self.run_probe(st.registry.begin_probe(kind)));
            }
        }
        // Keep Discover's completion semantics for CLI callers. Sync readers
        // see the new revision as soon as each individual driver is ready.
        while tasks.next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_check_does_not_cancel_discovery_or_lose_new_metadata() {
        let mut registry = Registry::new();
        let probe = registry.begin_probe(Claude);
        let mut found = registry.resolve("agent:claude/");
        let mut config = found.config.clone();
        config.latest = "3.2.0".into();
        config.checked += 1;
        registry.update_config("claude", config);
        found.version = "3.1.0".into();
        found.catalog_ready = true;
        assert!(
            !probe.generation.is_cancelled(),
            "version check cancelled active discovery"
        );
        assert!(registry.publish_probe(probe, found));
        let current = registry.resolve("agent:claude/");
        assert_eq!(current.config.latest, "3.2.0");
        assert_eq!(current.version, "3.1.0");
        let probe = registry.begin_probe(Claude);
        let mut changed = current.config.clone();
        changed.custom = "different".into();
        registry.update_config("claude", changed);
        assert!(!registry.publish_probe(probe, current));
    }
    #[tokio::test]
    async fn path_timeout_never_advertises_a_late_result() {
        let mut registry = Registry::new();
        let probe = registry.begin_probe(Pi);
        let mut old = registry.resolve("agent:pi/");
        old.catalog_ready = true;
        old.path = "old".into();
        let (release, wait) = std::sync::mpsc::channel();
        let (done, finished) = tokio::sync::oneshot::channel();
        let result = probe
            .discover(Duration::from_millis(50), move || {
                let _ = wait.recv_timeout(Duration::from_secs(2));
                let _ = done.send(());
                old
            })
            .await;
        assert!(result.timed_out && result.probed && !result.catalog_ready);
        assert!(result.path.as_os_str().is_empty() && result.models.is_empty());
        assert!(registry.publish_probe(probe, result));
        release.send(()).unwrap();
        finished.await.unwrap();
        let d = registry.resolve("agent:pi/");
        assert_eq!(d.matrix(true, false).protocol, "timeout");
        assert!(!d.catalog_ready);
    }
    #[test]
    fn outdated_discovery_cannot_overwrite_current_source_or_hide_other_drivers() {
        let mut registry = Registry::new();
        let old = registry.begin_probe(Codex);
        let fast = registry.begin_probe(Pi);
        let current = registry.begin_probe(Codex);
        let result = Driver::load(Codex);
        assert!(registry.publish_probe(current, result.clone()));
        assert!(!registry.publish_probe(old, result));
        assert!(registry.publish_probe(fast, Driver::load(Pi)));
        let old = registry.begin_probe(Pi);
        registry.reload("pi").unwrap();
        assert!(!registry.publish_probe(old, Driver::load(Pi)));
        let revoked = registry.begin_probe(Claude);
        registry.invalidate_probes();
        assert!(!registry.publish_probe(revoked, Driver::load(Claude)));
    }
}
