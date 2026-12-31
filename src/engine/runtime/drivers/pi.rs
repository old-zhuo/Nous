use super::*;

impl Stream<'_> {
    pub(super) async fn pi(&mut self, rpc: &mut Pipe, prompt: &str, compact: bool) -> Result<()> {
        if compact {
            rpc.send(json!({"type":"compact","id":"compact"})).await?;
            self.awaiting_usage = true;
        } else {
            rpc.send(json!({"type":"prompt","message":prompt,"id":"task"}))
                .await?
        }
        let mut start = 0;
        let mut failure = String::new();
        let mut started = false;
        loop {
            let v = if started && !compact {
                self.next_interactive(rpc).await?
            } else {
                rpc.next().await?
            };
            if v["toolName"] == "subagent" {
                self.observer.pi(&v);
                self.observe()?;
            }
            match text(&v["type"]) {
                "extension_error"
                    if self.needs_attachments
                        && self
                            .pi_extension
                            .is_some_and(|path| path == Path::new(text(&v["extensionPath"]))) =>
                {
                    bail!(
                        "Pi extension failed; attachment access may be unavailable: {}",
                        text(&v["error"])
                    )
                }
                "response" if v["success"] == false => bail!("Pi: {}", text(&v["error"])),
                "response" if v["id"] == "compact" => {
                    self.answer = "Context compacted by Pi".into();
                    break;
                }
                "message_start" => {
                    if started && v["message"]["role"] == "user" {
                        self.confirm_input(None)?;
                    }
                    if v["message"]["role"] == "assistant" {
                        self.awaiting_usage = true;
                    }
                    started = true;
                    start = self.answer.len();
                }
                "message_update" => {
                    let e = &v["assistantMessageEvent"];
                    if e["type"] == "text_delta" {
                        self.delta(text(&e["delta"]));
                    }
                }
                "message_end" if v["message"]["role"] == "assistant" => {
                    let m = &v["message"];
                    self.actual = text(&m["model"]).into();
                    self.usage = m["usage"].clone();
                    let mut row = self.row();
                    if let Some(provider) = m["provider"].as_str().filter(|p| !p.is_empty()) {
                        row.provider = provider.into();
                    }
                    native_usage(Pi, row, &self.usage).record();
                    self.awaiting_usage = false;
                    failure = text(&m["errorMessage"]).into();
                    if self.answer.len() == start {
                        self.delta(&contents(&m["content"]));
                    }
                }
                "tool_execution_start" => {
                    let key = text(&v["toolCallId"]);
                    let node = self.call(key, text(&v["toolName"]), &v["args"].to_string())?;
                    if v["toolName"] == "subagent" {
                        self.observer.call(key, node);
                    }
                }
                "tool_execution_end" => self.result(
                    text(&v["toolCallId"]),
                    text(&v["toolName"]),
                    &contents(&v["result"]["content"]),
                    v["isError"] == true,
                )?,
                "extension_ui_request" => self.control(rpc, &v).await?,
                "agent_end" => {
                    ensure!(failure.is_empty(), "Pi: {failure}");
                    self.ensure_consumed()?;
                    break;
                }
                _ => {}
            }
        }
        let state = rpc
            .exchange(json!({"id":"state","type":"get_state"}), Some(self))
            .await?;
        self.native = text(&state["data"]["sessionFile"]).into();
        Ok(())
    }
    pub(super) async fn pi_control(&mut self, rpc: &mut Pipe, v: &Value) -> Result<()> {
        let mut reply = json!({"type":"extension_ui_response","id":v["id"]});
        let title = text(&v["title"]);
        match text(&v["method"]) {
            "confirm" => reply["confirmed"] = self.approve(title, &v["message"]).await?.into(),
            "select" | "input" | "editor" => {
                reply["value"] = self
                    .ask(
                        title,
                        serde_json::from_value(v["options"].clone()).unwrap_or_default(),
                    )
                    .await?
                    .into()
            }
            _ => return Ok(()),
        }
        rpc.send(reply).await
    }
}
