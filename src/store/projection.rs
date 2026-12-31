//! Read-only journal projection for Nous. An append record is the I/O
//! unit, but a branch may select just the prefix of its tool calls.
use super::*;

pub struct ReadPlan {
    pub(super) handoff: bool,
    pub(super) path: PathBuf,
    pub(super) nodes: Vec<(i64, u64)>,
    pub(super) context: BTreeMap<i64, u64>,
}

impl ReadPlan {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub(crate) fn single(self) -> Result<Entry> {
        ensure!(self.nodes.len() == 1, "expected a single journal node");
        self.load(|_| {})?.pop().context("missing journal node")
    }

    pub fn load(self, mut visit: impl FnMut(&mut Entry)) -> Result<Vec<Entry>> {
        self.select(|mut entry| {
            visit(&mut entry);
            Some(entry)
        })
    }
    /// Decode one record at a time so callers can discard private content
    /// before decoding the next record, without retaining an intermediate path.
    pub(crate) fn select<T>(self, mut map: impl FnMut(Entry) -> Option<T>) -> Result<Vec<T>> {
        if self.is_empty() {
            return Ok(Vec::new());
        }
        let mut reader = BufReader::new(File::open(&self.path)?);
        let mut result = Vec::new();
        let mut scratch = Vec::new();
        for batch in self.nodes.chunk_by(|a, b| a.1 == b.1) {
            let mut entry = project_record(Journal::read_group(&mut reader, batch[0].1)?, batch)?;
            if let Some(offset) = self.context.get(&entry.id) {
                reader.seek(SeekFrom::Start(*offset))?;
                scratch.clear();
                reader.read_until(b'\n', &mut scratch)?;
                let Event::Context { node, updates } =
                    serde_json::from_slice::<Record>(&scratch)?.event
                else {
                    anyhow::bail!("missing context")
                };
                ensure!(node == entry.id, "wrong context owner");
                entry.data["context"] = updates.into();
            }
            if self.handoff {
                redact_handoff(&mut entry);
            }
            if let Some(value) = map(entry) {
                result.push(value);
            }
        }
        Ok(result)
    }
}

// Validate the entire selection against the captured offsets. A mismatched
// id is a stale read plan, never evidence that the user cut the branch.
fn project_record(nodes: Vec<Entry>, batch: &[(i64, u64)]) -> Result<Entry> {
    ensure!(
        !batch.is_empty()
            && nodes.len() >= batch.len()
            && nodes
                .iter()
                .zip(batch)
                .all(|(node, (wanted, _))| node.id == *wanted),
        "invalid projection boundary"
    );
    let omitted = nodes.len() - batch.len();
    let mut nodes = nodes.into_iter();
    let mut entry = nodes.next().context("empty record")?;
    if entry.kind != "assistant" {
        ensure!(batch.len() == 1, "unexpected multi-node projection");
        return Ok(entry);
    }
    if !entry.data.is_object() {
        entry.data = json!({});
    }
    let calls: Vec<_> = nodes
        .take(batch.len() - 1)
        .map(|call| {
            let mut data = call.data;
            data["arguments"] = call.text.into();
            data
        })
        .collect();
    if omitted > 0 {
        // A native continuation can include the removed calls. Only the
        // portable content may travel across a branch boundary.
        entry.data["output"] = Value::Null;
        entry.data["cutCalls"] = omitted.into();
        if let Some(blocks) = entry.data["blocks"].as_array_mut() {
            blocks.retain(|b| b["call"].as_u64().is_none_or(|i| i < calls.len() as u64));
        }
        if calls.is_empty() && entry.text.is_empty() {
            entry.text = "[Branch before tool calls; no results included.]".into();
        }
    }
    entry.data["calls"] = Value::Array(calls);
    Ok(entry)
}

fn redact_handoff(entry: &mut Entry) {
    if matches!(entry.kind.as_str(), "user" | "peer")
        && let Some(files) = entry
            .data
            .get_mut("attachments")
            .and_then(Value::as_array_mut)
    {
        for file in files {
            file["path"] = json!("");
            file["identity"] = json!("");
        }
    }
}

#[test]
fn projection_rejects_missing_or_reordered_call_nodes() {
    let batch = || {
        vec![
            Entry {
                id: 1,
                kind: "assistant".into(),
                data: json!({"output":["native"]}),
                ..Default::default()
            },
            Entry {
                id: 2,
                data: json!({}),
                ..Default::default()
            },
            Entry {
                id: 3,
                data: json!({}),
                ..Default::default()
            },
        ]
    };
    assert!(project_record(batch(), &[(1, 0), (3, 0)]).is_err());
    assert!(project_record(batch(), &[(1, 0), (2, 0), (3, 0), (4, 0)]).is_err());
    let cut = project_record(batch(), &[(1, 0), (2, 0)]).unwrap();
    assert!(cut.data["output"].is_null());
    assert_eq!(cut.data["cutCalls"], 1);
    assert_eq!(cut.data["calls"].as_array().unwrap().len(), 1);
}
