//! A durable intent precedes side effects. Its sequence number, not a
//! provider-supplied call ID, keys the receipt. No operation is replayed.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Write,
    Edit,
    Shell,
    Extension,
    Peer,
    Web,
    Native,
}
impl Kind {
    pub fn tool(effect: tools::catalog::Effect, name: &str) -> Option<Self> {
        use tools::catalog::Effect;
        match effect {
            Effect::Edit if name == "write" => Some(Self::Write),
            Effect::Edit => Some(Self::Edit),
            Effect::Shell => Some(Self::Shell),
            Effect::Extension => Some(Self::Extension),
            Effect::Peer => Some(Self::Peer),
            Effect::Web => Some(Self::Web),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Started,
    Returned,
    Failed,
    Reviewed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Operation {
    pub id: i64,
    pub kind: Kind,
    pub node: Option<i64>,
    pub child: bool,
    pub status: Status,
}
impl Operation {
    pub fn receipt(self, failed: bool) -> Self {
        Self {
            status: if failed {
                Status::Failed
            } else {
                Status::Returned
            },
            ..self
        }
    }
}
impl Journal {
    pub(super) fn transition(&mut self, op: Operation) -> Result<()> {
        if op.status == Status::Started {
            ensure!(
                op.id == self.seq && self.pending.insert(op.id, op).is_none(),
                "invalid operation start"
            );
        } else {
            let start = self
                .pending
                .remove(&op.id)
                .context("missing operation intent")?;
            ensure!(
                Operation {
                    status: op.status,
                    ..start
                } == op,
                "mismatched operation receipt"
            );
            // Review unblocks the queue but cannot create a success receipt.
            // Rebuild this annotation on replay, scoped to the active branch.
            if op.status == Status::Reviewed && self.session.head > 0 {
                let node = op
                    .node
                    .filter(|id| !op.child && *id > 0 && *id <= self.session.head)
                    .unwrap_or(self.session.head);
                self.nodes[node as usize - 1].evidence = handoff::Evidence::Unverified;
            }
        }
        Ok(())
    }
    pub(super) fn cleared(&self) -> Result<()> {
        if let Some(op) = self.pending.values().next() {
            anyhow::bail!(
                "Unknown outcome for {:?} #{}. Check external state and run 'nous review {} {}' before continuing. No automatic replay.",
                op.kind,
                op.id,
                self.session.id,
                op.id
            )
        }
        Ok(())
    }
    fn checkpoint(&mut self, op: Operation) -> Result<()> {
        self.commit_with(Event::State(self.session.state.clone()), Some(op))
    }
}
impl Store {
    pub(crate) fn cleared(&self, id: &str) -> Result<()> {
        self.log(id)?.cleared()
    }
    pub(crate) fn begin_operation(
        &mut self,
        id: &str,
        kind: Kind,
        node: Option<i64>,
        child: bool,
    ) -> Result<Operation> {
        let l = self.writer(id)?;
        if l.session.state != "running" {
            l.cleared()?;
        }
        let op = Operation {
            id: l.seq.checked_add(1).context("sequence overflow")?,
            kind,
            node,
            child,
            status: Status::Started,
        };
        l.checkpoint(op)?;
        Ok(op)
    }
    pub(crate) fn end_operation(&mut self, id: &str, op: Operation, failed: bool) -> Result<()> {
        self.writer(id)?.checkpoint(op.receipt(failed))
    }
    pub(crate) fn review(&mut self, id: &str, key: i64) -> Result<()> {
        let l = self.writer(id)?;
        ensure!(
            l.session.state != "running",
            "Stop the running task before review"
        );
        let op = *l
            .pending
            .get(&key)
            .context("No such unresolved operation")?;
        l.checkpoint(Operation {
            status: Status::Reviewed,
            ..op
        })
    }
    pub(crate) fn append_receipt(
        &mut self,
        id: &str,
        entry: Entry,
        op: Option<Operation>,
    ) -> Result<()> {
        self.writer(id)?.append_with(entry, None, false, op)
    }
}
