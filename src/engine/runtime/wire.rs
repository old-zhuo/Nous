//! A single reader owns the pipe across startup, steering and completion.
//! Partial lines survive cancellation of next() by an incoming user message.
use super::*;
use std::collections::VecDeque;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_BACKLOG: usize = 8 * 1024 * 1024;
const MAX_EVENTS: usize = 128;
pub(super) const TURN_START_ID: u64 = 3;

struct Frames<R> {
    reader: R,
    partial: Vec<u8>,
}
impl<R: AsyncBufRead + Unpin> Frames<R> {
    async fn read(&mut self) -> Result<Value> {
        loop {
            let bytes = self.reader.fill_buf().await.context(Disconnected)?;
            let eof = bytes.is_empty();
            if eof && self.partial.is_empty() {
                return Err(Disconnected.into());
            }
            let end = bytes.iter().position(|b| *b == b'\n');
            let n = end.unwrap_or(bytes.len());
            ensure!(
                self.partial.len() + n <= MAX_FRAME,
                "native protocol frame exceeds 4 MiB"
            );
            self.partial.extend_from_slice(&bytes[..n]);
            self.reader.consume(n + usize::from(end.is_some()));
            if !eof && end.is_none() {
                continue;
            }
            if self.partial.iter().all(u8::is_ascii_whitespace) {
                self.partial.clear();
                continue;
            }
            let value: Value =
                serde_json::from_slice(&self.partial).context("invalid agent protocol frame")?;
            self.partial.clear();
            ensure!(value.is_object(), "expected native protocol object");
            return Ok(value);
        }
    }
}
#[derive(Default)]
struct Backlog {
    frames: VecDeque<(bool, Vec<u8>)>,
    bytes: usize,
}
fn is_control(v: &Value) -> bool {
    (!v["id"].is_null() && v["method"].is_string())
        || matches!(text(&v["type"]), "control_request" | "extension_ui_request")
}
impl Backlog {
    fn push(&mut self, v: &Value) -> Result<()> {
        let frame = serde_json::to_vec(v)?;
        ensure!(
            self.frames.len() < MAX_EVENTS && self.bytes + frame.len() <= MAX_BACKLOG,
            "native startup event queue exceeded"
        );
        self.bytes += frame.len();
        self.frames.push_back((is_control(v), frame));
        Ok(())
    }
    fn pop(&mut self) -> Result<Option<Value>> {
        self.take(0)
    }
    fn pop_control(&mut self) -> Result<Option<Value>> {
        match self.frames.iter().position(|(control, _)| *control) {
            Some(i) => self.take(i),
            None => Ok(None),
        }
    }
    fn take(&mut self, i: usize) -> Result<Option<Value>> {
        let Some((_, f)) = self.frames.remove(i) else {
            return Ok(None);
        };
        self.bytes -= f.len();
        Ok(Some(serde_json::from_slice(&f)?))
    }
}

pub(super) struct Pipe {
    child: Process,
    output: Frames<BufReader<ChildStdout>>,
    input: ChildStdin,
    pending: Backlog,
    start_reply: Option<Value>,
    pub(super) dispatched: bool,
    pub(super) idle: Option<Duration>,
}

fn matches_response(v: &Value, id: &Value) -> bool {
    if id.is_null() {
        v["response"]["request_id"] == "init" && v["type"] != "control_request"
    } else {
        v["id"] == *id && v["method"].is_null() && v["type"] != "extension_ui_request"
    }
}
pub(super) fn initialize() -> Value {
    json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"nous","title":"Nous","version":env!("CARGO_PKG_VERSION")}}})
}
impl Pipe {
    pub(super) fn open(mut cmd: Command) -> Result<Self> {
        let mut child = Process::spawn(cmd.stdin(Stdio::piped()).stdout(Stdio::piped()))?;
        Ok(Self {
            output: Frames {
                reader: BufReader::new(child.stdout.take().unwrap()),
                partial: Vec::new(),
            },
            input: child.stdin.take().unwrap(),
            child,
            pending: Backlog::default(),
            start_reply: None,
            dispatched: false,
            idle: None,
        })
    }
    pub(super) async fn send(&mut self, v: Value) -> Result<()> {
        let mut b = serde_json::to_vec(&v)?;
        b.push(b'\n');
        // From the first write attempt onward a partial send can reach the CLI.
        self.dispatched |= v["method"] == "turn/start"
            || matches!(text(&v["type"]), "prompt" | "compact" | "user");
        timeout(Duration::from_secs(45), async {
            self.input.write_all(&b).await?;
            self.input.flush().await
        })
        .await
        .context("native protocol write timeout")
        .context(Disconnected)?
        .context(Disconnected)
    }
    // During turn/start the peer can request a decision before acknowledging
    // the turn. Only the actual RPC response can establish the active turn.
    pub(super) async fn confirm_turn(&mut self, wait: Duration) -> Result<Option<String>> {
        let id = json!(TURN_START_ID);
        let read = async {
            loop {
                let v = self.output.read().await.context(Disconnected)?;
                if matches_response(&v, &id) {
                    ensure!(
                        v["error"].is_null() && v["success"] != false,
                        "Codex rejected turn/start"
                    );
                    let turn = v["result"]["turn"]["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .context("missing turn id")?
                        .to_owned();
                    self.start_reply = Some(v);
                    return Ok(turn);
                }
                self.pending.push(&v).context(Disconnected)?;
            }
        };
        timeout(wait, read).await.ok().transpose()
    }
    pub(super) fn buffered(&mut self) -> Result<Option<Value>> {
        self.pending.pop()
    }
    pub(super) async fn next(&mut self) -> Result<Value> {
        if let Some(v) = self.pending.pop()? {
            return Ok(v);
        }
        // This only covers waiting on a complete frame. Permission questions
        // and human input run outside the read, with no idle deadline.
        if let Some(limit) = self.idle {
            return timeout(limit, self.output.read())
                .await
                .context("native runtime idle timeout; review external state before resuming")
                .context(Disconnected)?
                .context(Disconnected);
        }
        self.output.read().await.context(Disconnected)
    }
    pub(super) async fn request(&mut self, msg: Value) -> Result<Value> {
        self.exchange(msg, None).await
    }
    pub(super) async fn exchange(
        &mut self,
        msg: Value,
        mut stream: Option<&mut drivers::Stream<'_>>,
    ) -> Result<Value> {
        let id = msg["id"].clone();
        self.send(msg).await?;
        let mut remaining = Duration::from_secs(45);
        loop {
            // Measure active handshake time. A human answering a control request
            // can take longer than the protocol deadline.
            let start = std::time::Instant::now();
            let v = timeout(remaining, self.output.read())
                .await
                .context("agent handshake timeout")
                .context(Disconnected)?
                .context(Disconnected)?;
            remaining = remaining.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(anyhow::anyhow!("agent handshake timeout")).context(Disconnected);
            }
            if matches_response(&v, &id) {
                ensure!(
                    v["error"].is_null()
                        && v["success"] != false
                        && v["response"]["subtype"] != "error",
                    "Agent rejected request: {}",
                    clip(&v["error"].to_string(), 512)
                );
                return Ok(v);
            }
            if is_control(&v) {
                let live = stream
                    .as_deref_mut()
                    .context("interactive request during unattended probe")?;
                live.control(self, &v).await?;
                // A peer can block turn/start on multiple outstanding decisions.
                // Service controls read ahead while waiting for the first scope.
                while self.start_reply.is_none()
                    && let Some(request) = self.pending.pop_control()?
                {
                    live.control(self, &request).await?;
                }
                if let Some(reply) = self.start_reply.take() {
                    ensure!(matches_response(&reply, &id), "unexpected turn/start reply");
                    return Ok(reply);
                }
            } else if v["type"] != "control_response"
                && (v["id"].is_null() || (v["type"].is_string() && v["type"] != "response"))
            {
                // A reply to an older request must never satisfy a later request.
                self.pending.push(&v).context(Disconnected)?;
            }
        }
    }
    pub(super) async fn codex_init(&mut self) -> Result<()> {
        self.request(initialize()).await?;
        self.send(json!({"method":"initialized"})).await
    }
    pub(super) async fn close(mut self) {
        drop(self.input);
        if !matches!(
            timeout(Duration::from_secs(2), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            let _ = self.child.kill().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_queue_is_ordered_and_bounded() {
        let mut q = Backlog::default();
        for i in 0..MAX_EVENTS {
            q.push(&json!({"i":i})).unwrap();
        }
        assert!(q.push(&json!({})).is_err());
        for i in 0..MAX_EVENTS {
            assert_eq!(q.pop().unwrap().unwrap()["i"], i);
        }
        assert_eq!(q.bytes, 0);
        let large = json!({"data":"x".repeat(MAX_FRAME-12)});
        q.push(&large).unwrap();
        q.push(&large).unwrap();
        assert!(q.push(&json!({"more":true})).is_err());
        assert!(!matches_response(
            &json!({"method":"approval","id":3}),
            &json!(3)
        ));
    }
    #[tokio::test]
    async fn fragmented_frames_survive_steering_and_reject_oversize() -> Result<()> {
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut frames = Frames {
            reader: BufReader::new(reader),
            partial: Vec::new(),
        };
        writer.write_all(b"\n{\"key\":").await?;
        assert!(
            timeout(Duration::from_millis(20), frames.read())
                .await
                .is_err()
        );
        writer.write_all(b"1}\r\n").await?;
        assert_eq!(frames.read().await?["key"], 1);
        let buf = vec![b'a'; MAX_FRAME + 1];
        let mut frames = Frames {
            reader: buf.as_slice(),
            partial: Vec::new(),
        };
        assert!(
            frames
                .read()
                .await
                .unwrap_err()
                .to_string()
                .contains("4 MiB")
        );
        Ok(())
    }
}
