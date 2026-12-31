//! One admitted turn. The scheduler owns cancellation, queue and budget.
//! The selected implementation stays fixed even when discovery runs again.
use super::*;
use futures_util::future::BoxFuture;

pub(super) struct Launch<'a> {
    pub turn: &'a Turn,
    pub engine: &'a Engine,
    pub item: Pending,
    pub cancel: &'a CancellationToken,
    pub meter: &'a metrics::Meter,
}

pub(super) trait Executor: Send + Sync {
    fn launch<'a>(&self, run: Launch<'a>) -> BoxFuture<'a, Result<()>>;
}

pub(super) fn registered(kind: Adapter) -> &'static dyn Executor {
    match kind {
        Cell => &Builtin,
        Pi | Codex | Claude => &Native,
    }
}

struct Builtin;
impl Executor for Builtin {
    fn launch<'a>(&self, run: Launch<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(
            run.engine
                .cell_turn(run.turn, run.item, run.cancel, run.meter),
        )
    }
}
struct Native;
impl Executor for Native {
    fn launch<'a>(&self, run: Launch<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(run.turn.external(run.engine, run.item, run.cancel))
    }
}
