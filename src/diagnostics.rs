//! Numeric, local-only observations piggyback on the session journal. They are
//! never used to drive execution, recover an input, or grant capabilities.
use crate::store::operations::{Operation, Status};
use crate::*;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

pub(crate) const INDEX_AT: u64 = 1024 * 1024;
#[derive(Serialize, Deserialize, Clone, Copy)]
pub(crate) struct Anchor {
    pub offset: u64,
    pub seq: i64,
    pub run: i64,
}

pub(crate) fn enabled() -> bool {
    std::env::var_os("NOUS_RUN_DIAGNOSTICS").is_none_or(|v| v != "0")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    Completed,
    StoppedByUser,
    CatalogUnavailable,
    DeliveryBlocked,
    BudgetExceeded,
    ExternalDisconnected,
    Failed,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Executor {
    Cell,
    Codex,
    Pi,
    Claude,
    Shell,
    Unknown,
}
impl Executor {
    pub(crate) fn named(v: &Value) -> Option<Self> {
        match v.as_str()? {
            "cell" => Some(Self::Cell),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            "claude" => Some(Self::Claude),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    User,
    PersonalDelegation,
    Peer,
    Wake,
    Shell,
    Compact,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mark {
    Input {
        executor: Executor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handoff: Option<Box<crate::store::handoff::Report>>,
        source: Source,
        steering: bool,
        enqueued_at: Option<i64>,
    },
    Request(Box<RequestStats>),
    Budget(Box<crate::budget::Snapshot>),
    Native {
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
    },
    Policy {
        denied: bool,
    },
    End {
        at: i64,
        reason: Reason,
    },
    Blocked {
        queue: i64,
        reason: Reason,
    },
}

impl Mark {
    pub(crate) fn input(
        p: &Pending,
        steering: bool,
        data: &Value,
        enqueued_at: Option<i64>,
    ) -> Self {
        let executor = match data["executor"].as_str() {
            _ if p.mode == "shell" => Executor::Shell,
            Some("cell") => Executor::Cell,
            Some("codex") => Executor::Codex,
            Some("pi") => Executor::Pi,
            Some("claude") => Executor::Claude,
            _ => Executor::Unknown,
        };
        let source = match p.mode.as_str() {
            "shell" => Source::Shell,
            "compact" => Source::Compact,
            "wake" => Source::Wake,
            _ if p.peer() && data["source"]["personal"] == true => Source::PersonalDelegation,
            _ if p.peer() => Source::Peer,
            _ => Source::User,
        };
        Self::Input {
            executor,
            handoff: if steering {
                None
            } else {
                serde_json::from_value(data["handoff"].clone()).ok()
            },
            source,
            steering,
            enqueued_at,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Size {
    bytes: u64,
    estimated_tokens: u64,
}
impl Size {
    fn push(&mut self, text: &str) {
        if !text.is_empty() {
            self.bytes += text.len() as u64;
            self.estimated_tokens += context::estimate(text);
        }
    }
    fn json(&mut self, v: &Value) {
        if !v.is_null() {
            self.bytes += json_bytes(v);
            self.estimated_tokens += context::wire_cost(v);
        }
    }
}

// Count JSON bytes without allocating another copy of the entire payload.
fn json_bytes(v: &Value) -> u64 {
    #[derive(Default)]
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Count::default();
    serde_json::to_writer(&mut out, v).expect("JSON value to byte counter");
    out.0
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct RequestStats {
    pub retry: bool,
    compact: bool,
    request_bytes: u64,
    estimated_input: u64,
    reserved_tokens: Option<u64>,
    system: Size,
    tools: Size,
    rules: Size,
    history: Size,
    evidence: Size,
    attachments: Size,
    pub reported_input: Option<u64>,
    pub reported_output: Option<u64>,
}

impl RequestStats {
    // Component sizes describe logical content, not HTTP framing. Count the
    // serialized request independently, after applying the provider adapter.
    pub(crate) fn capture(
        m: &Model,
        entries: &[Entry],
        root: &Value,
        body: &Value,
        compact: bool,
    ) -> Self {
        let mut s = Self {
            compact,
            request_bytes: json_bytes(body),
            reserved_tokens: m
                .capabilities
                .window()
                .map(|n| n.saturating_sub(m.capabilities.budget_for(Some(n)))),
            ..Self::default()
        };
        let header = root["content"].as_str().unwrap_or_default();
        let (intro, rules) = header.split_once('\n').unwrap_or((header, ""));
        s.system.push(intro);
        s.rules.push(rules);
        for key in ["system", "instructions"] {
            s.system.json(&body[key]);
        }
        s.tools.json(&body["tools"]);
        let messages = body.get("messages").unwrap_or(&body["input"]);
        s.estimated_input = context::wire_cost(messages)
            + context::wire_cost(&body["tools"])
            + context::wire_cost(&body["system"])
            + context::wire_cost(&body["instructions"]);
        if compact {
            // A handoff is a rendered transcript. Do not charge the dropped tail.
            for msg in messages.as_array().into_iter().flatten().skip(1) {
                s.history.json(msg);
            }
            return s;
        }
        for e in entries {
            match e.kind.as_str() {
                "tool" => s.evidence.push(&e.text),
                "assistant" => {
                    s.history.push(&e.text);
                    s.history.json(&e.data["calls"]);
                    s.history.json(&e.data["reasoning"]);
                }
                "user" | "peer" | "wake" | "summary" | "subagent" => s.history.push(&e.text),
                _ => continue,
            }
            for change in e.data["context"].as_array().into_iter().flatten() {
                s.rules.push(change["content"].as_str().unwrap_or_default());
            }
            if e.data.get("attachments").is_some() {
                s.attachments.push(&attachments::prompt(e));
            }
            if model::vision(m) {
                for url in e.data["images"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    s.attachments.bytes += url.len() as u64;
                    s.attachments.estimated_tokens += 2048;
                }
            }
        }
        s
    }
}

// Decode only whitelisted fields. No message bodies, provider URLs, file names,
// arguments or free-form errors can reach inspect, even from an edited journal.
#[derive(Deserialize)]
struct Id {
    id: i64,
}

#[derive(Deserialize)]
struct Enqueue {
    item: Id,
}

#[derive(Deserialize)]
struct Node {
    id: i64,
    kind: String,
}

#[derive(Deserialize)]
struct Append {
    take: Option<i64>,
    nodes: Vec<Node>,
    interrupted: bool,
}

#[derive(Deserialize)]
struct Columns {
    task: Option<Box<Task>>,
    enqueue: Option<Enqueue>,
    append: Option<Append>,
    drop: Option<i64>,
}

#[derive(Deserialize)]
struct Row {
    operation: Option<Operation>,
    #[serde(default, deserialize_with = "read_hint")]
    seek: Option<Anchor>,
    seq: i64,
    at: i64,
    event: Columns,
    #[serde(default)]
    run: Vec<Mark>,
}

#[derive(Default, Serialize)]
struct View {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    delegations: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handoff: Option<Box<crate::store::handoff::Report>>,
    operations: BTreeMap<i64, Operation>,
    run_id: Option<i64>,
    executor: Option<Executor>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    reason: Option<Reason>,
    inputs: Vec<Value>,
    tool_calls: Option<u64>,
    tool_results: Option<u64>,
    policy_denied: u64,
    observe_would_block: u64,
    budget: Option<Box<crate::budget::Snapshot>>,
    native_usage: Option<Value>,
    requests: Option<Vec<RequestStats>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked_queue: Option<i64>,
}

impl View {
    fn render(&self) -> Value {
        let mut v = json!(self);
        if let Some(budget) = &self.budget {
            v["budget"]["finalized"] = json!(self.ended_at.is_some());
            v["budget"]["token_status"] = json!(budget.token_status());
        }
        if self.reason.is_some() {
            for op in self
                .operations
                .values()
                .filter(|o| o.status == Status::Started)
            {
                v["operations"][op.id.to_string()]["status"] = json!("unknown");
            }
        }
        // A crash can precede the next durable observation. Committed
        // attempts are still visible, but their count isn't a final total.
        let final_requests = self.requests.as_ref().filter(|_| self.ended_at.is_some());
        v["attempts"] = json!(final_requests.map(Vec::len));
        v["retries"] = json!(final_requests.map(|r| r.iter().filter(|a| a.retry).count()));
        v["request_bytes"] = json!(final_requests.and_then(|r| {
            r.iter()
                .try_fold(0u64, |n, a| n.checked_add(a.request_bytes))
        }));
        v["status"] = json!(match (self.blocked_queue, self.reason) {
            (Some(_), _) => "not_admitted",
            (_, Some(Reason::Completed)) => "completed",
            (_, Some(Reason::StoppedByUser)) => "stopped",
            (_, Some(Reason::BudgetExceeded)) => "paused",
            (_, Some(Reason::Interrupted)) => "interrupted",
            (_, Some(_)) => "failed",
            (_, None) if self.executor.is_none() => "unknown",
            _ => "unfinished",
        });
        v
    }
}

#[derive(Default)]
struct Reader {
    delegations: BTreeMap<i64, BTreeMap<String, Value>>,
    pending: BTreeMap<i64, Operation>,
    waiting: BTreeMap<i64, i64>,
    runs: Vec<View>,
}

impl Reader {
    fn active(&mut self) -> Option<&mut View> {
        self.runs
            .last_mut()
            .filter(|v| v.reason.is_none() && v.executor.is_some())
    }

    fn apply(&mut self, row: Row) {
        if let Some(task) = row.event.task {
            // An acknowledgement can arrive several runs later. Correlate by
            // input node, never by the most recently active conversation.
            let mut v = json!({"state": task.state, "delivery_status":task.delivery_status(),
                "verification_status":task.verification_status(),"files":task.artifacts.len(),
                "delivery_node":task.node,"delivery_head":task.delivery_head,
                "notified":task.notified});
            if let Some(c) = &task.verification {
                v["check"] = json!({"verifier":"operator_shell","command_node":c.command_node,
                    "output_node":c.output_node,"exit_code":c.exit_code,"checked_at":c.checked_at});
            }
            self.delegations
                .entry(task.source_node)
                .or_default()
                .insert(task.id, v);
        }
        if let Some(op) = row.operation {
            if op.status == Status::Started {
                self.pending.insert(op.id, op);
            } else {
                self.pending.remove(&op.id);
            }
            if let Some(v) = self.runs.last_mut() {
                v.operations.insert(op.id, op);
            }
        }
        if let Some(q) = row.event.enqueue {
            self.waiting.insert(q.item.id, row.at);
        }
        if let Some(key) = row.event.drop {
            self.waiting.remove(&key);
        }
        let mut admission = None;
        for mark in row.run {
            match mark {
                Mark::Input {
                    executor,
                    handoff,
                    source,
                    steering,
                    enqueued_at,
                } => admission = Some((executor, source, steering, enqueued_at, handoff)),
                Mark::Native {
                    input,
                    output,
                    cached,
                } => {
                    if let Some(v) = self.active() {
                        let scope = if v.executor == Some(Executor::Claude) {
                            "last_turn"
                        } else {
                            "last_request"
                        };
                        v.native_usage = Some(
                            json!({"scope":scope,"input":input,"output":output,"cached":cached}),
                        );
                    }
                }
                Mark::Budget(stats) => {
                    if let Some(v) = self.active() {
                        v.budget = Some(stats);
                    }
                }
                Mark::Policy { denied } => {
                    if let Some(v) = self.active() {
                        if denied {
                            v.policy_denied += 1
                        } else {
                            v.observe_would_block += 1
                        }
                    }
                }
                Mark::Request(r) => {
                    if let Some(requests) = self.active().and_then(|v| v.requests.as_mut()) {
                        requests.push(*r);
                    }
                }
                Mark::End { at, reason } => {
                    if let Some(v) = self.active() {
                        v.reason = Some(reason);
                        v.ended_at = Some(at);
                    }
                }
                Mark::Blocked { queue, reason } => self.runs.push(View {
                    blocked_queue: Some(queue),
                    ended_at: Some(row.at),
                    reason: Some(reason),
                    ..View::default()
                }),
            }
        }
        let Some(a) = row.event.append else { return };
        if let Some(key) = a.take {
            let wait = self
                .waiting
                .remove(&key)
                .or_else(|| admission.as_ref().and_then(|a| a.3))
                .and_then(|at| row.at.checked_sub(at))
                .and_then(|d| u64::try_from(d).ok());
            let node = a.nodes.first().map(|n| n.id);
            let Some((executor, source, steering, _, handoff)) = admission else {
                // Old and disabled logs cannot reliably distinguish a steering
                // receipt from a new turn. Never guess the previous run's end.
                self.runs.push(View {
                    inputs: vec![json!({"queue":key,"node":node})],
                    ..View::default()
                });
                return;
            };
            if !steering {
                self.runs.push(View {
                    run_id: node,
                    executor: Some(executor),
                    handoff,
                    started_at: Some(row.at),
                    tool_calls: Some(0),
                    tool_results: Some(0),
                    requests: (executor == Executor::Cell).then(Vec::new),
                    ..View::default()
                });
            }
            if let Some(v) = self.active() {
                v.inputs.push(json!({"queue":key,"node":node,"source":source,"steering":steering,"queue_ms":wait}));
            }
        }
        if let Some(v) = self.active() {
            if let Some(n) = &mut v.tool_calls {
                *n += a.nodes.iter().filter(|n| n.kind == "call").count() as u64;
            }
            if let Some(n) = &mut v.tool_results {
                *n += a.nodes.iter().filter(|n| n.kind == "tool").count() as u64;
            }
            if a.interrupted {
                v.reason = Some(Reason::Interrupted);
                // Recovery time isn't the time the old Host actually exited.
            }
        }
    }
}

/// Only read the committed prefix. Do not initialize a profile, start a Host,
/// repair a torn tail, replay a request, or route this command over SSH.
pub fn inspect(id: &str, last: bool, run: Option<i64>) -> Result<Value> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid session id"
    );
    let path = home().join("sessions/v2").join(format!("{id}.jsonl"));
    ensure!(path.symlink_metadata()?.is_file(), "not a session file");
    let file = fs::File::open(path)?;
    // A busy Host may append throughout this query. Freeze the byte horizon.
    let len = file.metadata()?.len();
    let mut input = BufReader::new(std::io::Read::take(file, len));
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line)?;
    #[derive(Deserialize)]
    struct Header {
        version: u32,
        session: Identity,
    }
    #[derive(Deserialize)]
    struct Identity {
        id: String,
    }
    let header: Header =
        serde_json::from_slice(&line).map_err(|_| anyhow::anyhow!("invalid session header"))?;
    ensure!(
        line.ends_with(b"\n") && header.session.id == id && header.version == 2,
        "invalid session header"
    );
    let header_len = line.len() as u64;
    let mut file = input.into_inner().into_inner();
    let anchor = if (last || run.is_some()) && len > INDEX_AT {
        locate(&mut file, header_len, len, run)
    } else {
        None
    };
    let (start, mut seq) = anchor.map_or((header_len, 0), |a| (a.offset, a.seq - 1));
    file.seek(SeekFrom::Start(start))?;
    let mut input = BufReader::new(file.take(len - start));
    let mut reader = Reader::default();
    loop {
        line.clear();
        input.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            break;
        }
        let row: Row = serde_json::from_slice(&line)
            .map_err(|_| anyhow::anyhow!("invalid diagnostic record after {seq}"))?;
        seq += 1;
        ensure!(row.seq == seq, "non-contiguous session log");
        reader.apply(row);
        if last && reader.runs.len() > 1 {
            reader.runs.drain(..reader.runs.len() - 1);
        }
    }
    if let Some(id) = run {
        reader.runs.retain(|v| v.run_id == Some(id));
        ensure!(!reader.runs.is_empty(), "run not found");
    }
    for view in &mut reader.runs {
        for node in view.inputs.iter().filter_map(|i| i["node"].as_i64()) {
            if let Some(tasks) = reader.delegations.remove(&node) {
                view.delegations.extend(tasks);
            }
        }
    }
    let skip = if last {
        reader.runs.len().saturating_sub(1)
    } else {
        0
    };
    Ok(
        json!({"schema":1,"incomplete_tail":!line.is_empty(),"indexed":anchor.is_some(),"scan_bytes":len-start,
            "unresolved":reader.pending.keys().collect::<Vec<_>>(),
            "runs":reader.runs[skip..].iter().map(View::render).collect::<Vec<_>>() }),
    )
}

fn read_hint<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Anchor>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(d)?).ok())
}
// An in-journal hint contains no paths and is never followed by Host replay.
// Missing, stale, oversized or torn hints fall back to a sequential scan.
fn locate(file: &mut fs::File, header: u64, len: u64, wanted: Option<i64>) -> Option<Anchor> {
    let mut buf = vec![0; 65536];
    file.seek(SeekFrom::Start(len - buf.len() as u64)).ok()?;
    file.read_exact(&mut buf).ok()?;
    if buf.pop() != Some(b'\n') {
        return None;
    }
    let split = buf.iter().rposition(|&b| b == b'\n')?;
    let mut row: Row = serde_json::from_slice(&buf[split + 1..]).ok()?;
    let mut bound = len - 65536 + split as u64 + 1;
    for _ in 0..1024 {
        let a = row.seek?;
        if a.seq <= 0 || a.seq >= row.seq || a.offset < header || a.offset >= bound {
            return None;
        }
        file.seek(SeekFrom::Start(a.offset - 1)).ok()?;
        let mut stream = BufReader::new(file.take((bound - a.offset + 1).min(1024 * 1024)));
        let mut prev = [0];
        stream.read_exact(&mut prev).ok()?;
        if prev != *b"\n" {
            return None;
        }
        buf.clear();
        stream.read_until(b'\n', &mut buf).ok()?;
        if !buf.ends_with(b"\n") {
            return None;
        }
        row = serde_json::from_slice(&buf).ok()?;
        let first = row.event.append.as_ref()?.nodes.first()?;
        if row.seq != a.seq
            || first.id != a.run
            || !row.run.iter().any(|m| {
                matches!(
                    m,
                    Mark::Input {
                        steering: false,
                        ..
                    }
                )
            })
        {
            return None;
        }
        if wanted.is_none_or(|id| id >= a.run) {
            return Some(a);
        }
        bound = a.offset;
    }
    None
}
