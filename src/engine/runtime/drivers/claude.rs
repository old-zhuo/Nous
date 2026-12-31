use super::*;

impl Stream<'_> {
    pub(super) async fn claude(&mut self, rpc: &mut Pipe, prompt: &str) -> Result<()> {
        let mut init = claude_init();
        init["request"]["forwardSubagentText"] = true.into();
        rpc.exchange(init, Some(self)).await?;
        rpc.send(json!({"type":"user","message":{"role":"user","content":prompt},"parent_tool_use_id":null,"session_id":""})).await?;
        let mut ledger = ClaudeLedger::default();
        let mut streamed = false;
        let mut tools = HashMap::new();
        let mut replay_deadline = None;
        loop {
            let v = if let Some(deadline) = replay_deadline {
                tokio::time::timeout_at(deadline, self.next_interactive(rpc))
                    .await
                    .context("Claude did not acknowledge pending input")??
            } else {
                self.next_interactive(rpc).await?
            };
            if self.needs_attachments && v["type"] == "system" && v["subtype"] == "init" {
                ensure!(
                    !v["mcp_servers"]
                        .as_array()
                        .is_some_and(|servers| servers.iter().any(|s| {
                            s["name"] == "nous"
                                && matches!(
                                    text(&s["status"]),
                                    "failed" | "disabled" | "needs-auth"
                                )
                        })),
                    "Claude Code cannot access attachments: Nous MCP server unavailable"
                );
            }
            ledger.observe(&v, || self.row());
            if matches!(text(&v["type"]), "assistant" | "user" | "system") {
                self.observer.claude(&v);
                self.observe()?;
            }
            if let Some(id) = v["session_id"].as_str() {
                self.native = id.into();
            }
            match text(&v["type"]) {
                "control_request" => self.control(rpc, &v).await?,
                "stream_event" if v["parent_tool_use_id"].is_null() => {
                    let d = &v["event"]["delta"];
                    if d["type"] == "text_delta" {
                        streamed = true;
                        self.delta(text(&d["text"]));
                    }
                }
                "user" if v["isReplay"] == true => {
                    if let Some(key) = self.replays.remove(text(&v["uuid"])) {
                        // A batched replay can trail the first text_delta of the
                        // *new* answer. Never commit that delta as the old answer.
                        let partial = streamed.then(|| std::mem::take(&mut self.answer));
                        self.confirm_input(Some(key))?;
                        if let Some(partial) = partial {
                            self.answer = partial;
                            self.show(false);
                        }
                        replay_deadline = None;
                    }
                }
                "assistant" | "user" if v["parent_tool_use_id"].is_null() => {
                    let m = &v["message"];
                    if let Some(id) = m["model"].as_str() {
                        self.actual = id.into();
                    }
                    for block in m["content"].as_array().into_iter().flatten() {
                        match text(&block["type"]) {
                            "text" if v["type"] == "assistant" => {
                                if !streamed {
                                    self.delta(text(&block["text"]));
                                }
                                streamed = false;
                            }
                            "tool_use" => {
                                let key = text(&block["id"]);
                                let name = text(&block["name"]);
                                tools.insert(key.to_owned(), name.to_owned());
                                let node = self.call(key, name, &block["input"].to_string())?;
                                if matches!(name, "Agent" | "Task") {
                                    self.observer.claude_call(key, node, &block["input"]);
                                    self.observe()?;
                                }
                            }
                            "tool_result" => {
                                let key = text(&block["tool_use_id"]);
                                self.result(
                                    key,
                                    &tools.remove(key).unwrap_or_default(),
                                    &contents(&block["content"]),
                                    block["is_error"] == true,
                                )?;
                            }
                            _ => {}
                        }
                    }
                }
                "result" => {
                    ensure!(
                        v["is_error"] == false && v["subtype"] == "success",
                        "Claude: {} {}",
                        text(&v["result"]),
                        v["errors"]
                    );
                    if self.answer.is_empty() {
                        self.delta(text(&v["result"]));
                    }
                    self.usage = v["usage"].clone();
                    // With no tool calls Claude can emit result before replaying
                    // already-written stdin. Keep this same session alive.
                    if self.replays.is_empty() {
                        return Ok(());
                    }
                    replay_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(45));
                }
                _ => {}
            }
        }
    }
    pub(super) async fn claude_control(&mut self, rpc: &mut Pipe, v: &Value) -> Result<()> {
        let r = &v["request"];
        let name = text(&r["tool_name"]);
        let mut input = r["input"].clone();
        let allow = if r["subtype"] != "can_use_tool" {
            false
        } else if name == "AskUserQuestion" {
            let mut answers = json!({});
            for q in input["questions"]
                .as_array()
                .context("invalid Claude questions")?
            {
                let title = text(&q["question"]);
                let options = q["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| text(&o["label"]).into())
                    .collect();
                answers[title] = self.ask(title, options).await?.into();
            }
            input["answers"] = answers;
            true
        } else {
            self.approve(name, &input).await?
        };
        let response = if allow {
            json!({"behavior":"allow","updatedInput":input})
        } else {
            json!({"behavior":"deny","message":"Not authorized"})
        };
        rpc.send(json!({"type":"control_response","response":{"subtype":"success","request_id":v["request_id"],"response":response}})).await?;
        Ok(())
    }
}
// Claude can emit a stream and several assistant blocks for one message id.
// Fold them together before recording; the final result is a turn aggregate,
// not another request. Keep only counters in memory, including on cancellation.
#[derive(Default)]
struct ClaudeLedger {
    pending: HashMap<String, UsageRow>,
    current: HashMap<String, String>,
}
impl ClaudeLedger {
    fn observe(&mut self, event: &Value, row: impl FnOnce() -> UsageRow) {
        let parent = text(&event["parent_tool_use_id"]);
        match text(&event["type"]) {
            "result" => {
                if self.pending.is_empty()
                    || (self.pending.len() == 1
                        && event["usage"]["input_tokens"].is_u64()
                        && event["usage"]["output_tokens"].is_u64())
                {
                    let row = self
                        .pending
                        .drain()
                        .next()
                        .map(|(_, r)| r)
                        .unwrap_or_else(row);
                    native_usage(Claude, row, &event["usage"]).record();
                } else {
                    self.flush();
                }
                self.current.clear();
            }
            "stream_event" if event["event"]["type"] == "message_delta" => {
                if let Some(id) = self.current.get(parent)
                    && let Some(r) = self.pending.get_mut(id)
                {
                    r.at = now();
                    r.output = event["event"]["usage"]["output_tokens"]
                        .as_u64()
                        .or(r.output);
                }
            }
            "stream_event" | "assistant" => {
                let stream = event["type"] == "stream_event";
                let m = if stream {
                    &event["event"]["message"]
                } else {
                    &event["message"]
                };
                if !m.is_object() || m["model"] == "<synthetic>" {
                    return;
                }
                let id = text(&m["id"]);
                if stream {
                    self.current.insert(parent.into(), id.into());
                }
                let mut next = native_usage(Claude, row(), &m["usage"]);
                if let Some(model) = m["model"].as_str() {
                    next.model = model.into();
                }
                let r = self
                    .pending
                    .entry(id.into())
                    .or_insert_with(|| next.clone());
                r.input = next.input.or(r.input);
                r.cached = next.cached.or(r.cached);
                r.written = next.written.or(r.written);
                r.output = r.output.max(next.output);
                r.at = now();
            }
            _ => {}
        }
    }
    fn flush(&mut self) {
        for (_, row) in self.pending.drain() {
            row.record();
        }
    }
}
impl Drop for ClaudeLedger {
    fn drop(&mut self) {
        self.flush();
    }
}
