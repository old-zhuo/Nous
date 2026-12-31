use super::*;

impl Stream<'_> {
    pub(super) async fn codex(
        &mut self,
        rpc: &mut Pipe,
        prompt: &str,
        resume: Option<&str>,
    ) -> Result<()> {
        rpc.exchange(wire::initialize(), Some(self)).await?;
        rpc.send(json!({"method":"initialized"})).await?;
        let mut params = json!({"cwd":tools::cwd(&self.turn.session)});
        let method = if let Some(native) = resume {
            params["threadId"] = native.into();
            "thread/resume"
        } else {
            "thread/start"
        };
        if !self.turn.capability.id.is_empty() {
            params["model"] = json!(self.turn.capability.id);
        }
        let thread = rpc
            .exchange(json!({"id":2,"method":method,"params":params}), Some(self))
            .await?;
        self.native = thread["result"]["thread"]["id"]
            .as_str()
            .context("missing thread id")?
            .into();
        self.actual = text(&thread["result"]["model"]).into();
        let mut params = json!({"threadId":self.native,"input":[{"type":"text","text":prompt,"text_elements":[]}]});
        if !self.turn.session.effort.is_empty() {
            params["effort"] = json!(self.turn.session.effort);
        }
        if self.turn.capability.priority && self.turn.session.custom_parameters {
            params["serviceTierForTurn"] = json!(if self.turn.session.fast {
                "priority"
            } else {
                "default"
            });
        }
        let turn = rpc
            .exchange(
                json!({"id":wire::TURN_START_ID,"method":"turn/start","params":params}),
                Some(self),
            )
            .await?;
        ensure!(
            self.turn_id.is_empty() || turn["result"]["turn"]["id"] == self.turn_id,
            "mismatched startup turn"
        );
        self.turn_id = turn["result"]["turn"]["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("missing turn id")?
            .into();
        self.awaiting_usage = true;
        let mut seen = std::collections::HashSet::new();
        loop {
            let v = self.next_interactive(rpc).await?;
            let p = &v["params"];
            let method = text(&v["method"]);
            if !v["id"].is_null() && !method.is_empty() {
                self.control(rpc, &v).await?;
                continue;
            }
            if p["threadId"].as_str().is_some_and(|t| t != self.native) {
                if v["id"].is_null() && self.observer.codex_child(method, p) {
                    self.observe()?;
                }
                continue;
            }
            if p["turnId"].as_str().is_some_and(|t| t != self.turn_id) {
                continue;
            }
            let item = &p["item"];
            let key = text(&item["id"]);
            let name = text(&item["type"]);
            match method {
                "item/started" | "item/completed"
                    if matches!(name, "collabAgentToolCall" | "subAgentActivity")
                        && !key.is_empty() =>
                {
                    let started = method == "item/started";
                    if !self.observer.has_call(key) {
                        let node = if name == "collabAgentToolCall" {
                            self.call(key,name,&json!({"tool":item["tool"],"model":item["model"],"prompt":item["prompt"]}).to_string())?
                        } else {
                            // Activity is a notification, not another tool call.
                            self.head()?
                        };
                        self.observer.call(key, node);
                    }
                    self.observer.codex(item, started);
                    self.observe()?;
                    if !started && name == "collabAgentToolCall" {
                        self.result(key, name, text(&item["status"]), item["status"] == "failed")?;
                    }
                }
                "item/started" if name == "userMessage" => {
                    if let Some(id) = item["clientId"]
                        .as_str()
                        .and_then(|v| v.strip_prefix("nous-steer-"))
                    {
                        self.confirm_input(Some(id.parse()?))?;
                    }
                }
                "item/agentMessage/delta" => {
                    seen.insert(text(&p["itemId"]).to_owned());
                    self.delta(text(&p["delta"]));
                }
                "item/completed" if name == "agentMessage" => {
                    if !seen.contains(key) {
                        self.delta(text(&item["text"]));
                    }
                }
                "item/started" | "item/completed"
                    if matches!(
                        name,
                        "commandExecution"
                            | "fileChange"
                            | "mcpToolCall"
                            | "webSearch"
                            | "dynamicToolCall"
                    ) =>
                {
                    if method == "item/started" {
                        let mut args = json!({"command":item["command"],"tool":item["tool"],"arguments":item["arguments"],"changes":item["changes"]});
                        for k in ["cwd", "query", "server"] {
                            if let Some(text) = item[k].as_str() {
                                args[k] = text.into()
                            }
                        }
                        self.call(key, name, &args.to_string())?;
                    } else {
                        let value = match name {
                            "commandExecution" => &item["aggregatedOutput"],
                            "fileChange" => &item["changes"],
                            _ => &item["result"],
                        };
                        self.record_result(
                            key,
                            name,
                            &value
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| value.to_string()),
                            matches!(
                                item["status"].as_str(),
                                Some("failed" | "declined" | "cancelled")
                            ) || item["success"] == false
                                || item["exitCode"].as_i64().is_some_and(|n| n != 0),
                            item,
                        )?;
                    }
                }
                "thread/tokenUsage/updated" => {
                    // Codex sends cumulative totals across turns. Only the last
                    // request is incremental; repeated snapshots are not calls.
                    let next = &p["tokenUsage"];
                    if next["last"].is_object()
                        && (next["total"].is_null() || next["total"] != self.usage["total"])
                    {
                        native_usage(Codex, self.row(), next).record();
                        self.awaiting_usage = false;
                    }
                    self.usage = next.clone();
                }
                "turn/completed" if p["turn"]["id"] == self.turn_id => {
                    ensure!(
                        p["turn"]["status"] == "completed",
                        "Codex {}: {}",
                        p["turn"]["status"],
                        text(&p["turn"]["error"]["message"])
                    );
                    // An accepted input with a missing receipt is ambiguous.
                    // Pause rather than silently submitting it a second time.
                    self.ensure_consumed()?;
                    return Ok(());
                }
                _ => {}
            }
        }
    }
    pub(super) async fn codex_control(&mut self, rpc: &mut Pipe, v: &Value) -> Result<()> {
        let p = &v["params"];
        let method = text(&v["method"]);
        let requested = text(&p["turnId"]);
        let invalid = || json!({"id":v["id"],"error":{"code":-32602,"message":"Inactive or unconfirmed thread or turn"}});
        if self.native.is_empty() || p["threadId"] != self.native || requested.is_empty() {
            return rpc.send(invalid()).await;
        }
        if self.turn_id.is_empty()
            && let Some(turn) = rpc.confirm_turn(Duration::from_millis(350)).await?
        {
            self.turn_id = turn;
        }
        if self.turn_id.is_empty() {
            // Some peers wait for a denial before returning turn/start. Never
            // send answers, permissions or a grant while the scope is unknown.
            if !matches!(
                method,
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
            ) {
                return rpc.send(invalid()).await;
            }
            if !self
                .approve(&format!("{method} (pending turn confirmation)"), p)
                .await?
            {
                return rpc
                    .send(json!({"id":v["id"],"result":{"decision":"decline"}}))
                    .await;
            }
            if let Some(turn) = rpc.confirm_turn(Duration::from_secs(2)).await? {
                self.turn_id = turn;
            }
            let decision = if self.turn_id == requested {
                "accept"
            } else {
                self.notice("Codex turn could not be confirmed. Approval withheld.")?;
                "decline"
            };
            return rpc
                .send(json!({"id":v["id"],"result":{"decision":decision}}))
                .await;
        }
        if self.turn_id != requested {
            return rpc.send(invalid()).await;
        }
        let result = match method {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                json!({"decision":if self.approve(method,p).await?{"accept"}else{"decline"}})
            }
            "mcpServer/elicitation/request" => {
                if let Some(content) = one_time_form(p) {
                    if self.approve("MCP", p).await? {
                        json!({"action":"accept","content":content})
                    } else {
                        json!({"action":"decline"})
                    }
                } else {
                    json!({"action":"cancel"})
                }
            }
            "item/permissions/requestApproval" => {
                json!({"permissions":if self.approve(method,p).await?{p["permissions"].clone()}else{json!({})},"scope":"turn"})
            }
            "item/tool/requestUserInput" => {
                let mut answers = json!({});
                for q in p["questions"].as_array().context("invalid questions")? {
                    let options = q["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|o| text(&o["label"]).into())
                        .collect();
                    answers[text(&q["id"])] =
                        json!({"answers":[self.ask(text(&q["question"]),options).await?]});
                }
                json!({"answers":answers})
            }
            _ => {
                rpc.send(
                    json!({"id":v["id"],"error":{"code":-32601,"message":"Unsupported request"}}),
                )
                .await?;
                return Ok(());
            }
        };
        rpc.send(json!({"id":v["id"],"result":result})).await
    }
}
// A generic approval is never a persistent MCP grant or a submitted form.
fn one_time_form(p: &Value) -> Option<Value> {
    if p["mode"] != "form" {
        return None;
    }
    let schema = &p["requestedSchema"];
    let mut content = json!({});
    for (name, field) in schema["properties"].as_object().into_iter().flatten() {
        let options = field["enum"].as_array().into_iter().flatten().chain(
            field["oneOf"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| &o["const"]),
        );
        for choice in options {
            if matches!(
                text(choice),
                "once" | "accept" | "allow" | "approve" | "allowOnce" | "allow_once"
            ) {
                content[name] = choice.clone();
                break;
            }
        }
    }
    for required in schema["required"].as_array().into_iter().flatten() {
        content.get(required.as_str()?)?;
    }
    Some(content)
}
