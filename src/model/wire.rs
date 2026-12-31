//! Choose a protocol once per operation. Encoding and stream decoding share
//! this discriminator, including the subscription-only tool namespace.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Protocol {
    Messages,
    Responses,
    Subscription,
    DeepSeek,
    Chat,
}
impl Protocol {
    pub(super) fn of(m: &Model) -> Self {
        match m.api.as_str() {
            "responses" => Self::Responses,
            "anthropic" => Self::Messages,
            "chatgpt" => Self::Subscription,
            "deepseek" => Self::DeepSeek,
            _ => Self::Chat,
        }
    }
    pub(super) fn responses(self) -> bool {
        matches!(self, Self::Responses | Self::Subscription)
    }
    fn tool(self, mut tool: Value) -> Value {
        if !self.responses() && self != Self::Messages {
            return tool;
        }
        let f = &mut tool["function"];
        let mut out = json!({"name":f["name"].take(),"description":f["description"].take()});
        let parameters = f["parameters"].take();
        if self.responses() {
            out["type"] = "function".into();
            out["strict"] = false.into();
            out["parameters"] = parameters;
        } else {
            out["input_schema"] = parameters
        }
        out
    }
    fn add_tools(self, body: &mut Value, defs: Vec<Value>, parallel: Option<bool>) {
        if defs.is_empty() {
            return;
        }
        let tools: Vec<_> = defs.into_iter().map(|t| self.tool(t)).collect();
        if self == Self::Subscription {
            body["tools"] = json!([{"type":"namespace","name":"nous","description":"Tools on the user's workspace host","tools":tools}]);
            if let Some(items) = body["input"].as_array_mut() {
                for item in items {
                    if item["type"] == "function_call" && item["namespace"].is_null() {
                        item["namespace"] = "nous".into();
                    }
                }
            }
        } else {
            body["tools"] = tools.into();
        }
        if self.responses()
            && let Some(enabled) = parallel
        {
            body["parallel_tool_calls"] = enabled.into();
        }
    }
    pub(super) fn encode(
        self,
        m: &Model,
        id: &str,
        messages: Vec<Value>,
        defs: Vec<Value>,
    ) -> Value {
        let mut b = json!({"model":m.id,"stream":true});
        match self {
            Self::Messages => {
                b["max_tokens"] = 8192.into();
                b["messages"] = anthropic(messages).into();
            }
            Self::Responses | Self::Subscription => {
                b["store"] = false.into();
                b["input"] = responses(messages).into();
                b["include"] = json!(["reasoning.encrypted_content"]);
                b["prompt_cache_key"] = format!("nous-{id}").into();
            }
            Self::Chat | Self::DeepSeek => {
                b["messages"] = messages.into();
                if m.stream_usage {
                    b["stream_options"] = json!({"include_usage":true});
                }
            }
        }
        self.add_tools(&mut b, defs, m.capabilities.parallel);
        if let Some(extra) = m.extra.as_object() {
            for (k, v) in extra {
                if v.is_null() {
                    b.as_object_mut().unwrap().remove(k);
                } else {
                    b[k] = v.clone();
                }
            }
        }
        if m.capabilities.supports_max_tokens
            && let Some(limit) = m.capabilities.preferences.max_tokens
        {
            b[if m.mimo() {
                "max_completion_tokens"
            } else {
                "max_tokens"
            }] = limit.into();
        }
        if m.mimo() && !m.effort.is_empty() && b.get("thinking").is_none() {
            b["thinking"] =
                json!({"type": if m.effort == "none" { "disabled" } else { "enabled" }});
        }
        if self == Self::DeepSeek && !m.effort.is_empty() {
            if m.effort == "none" {
                b["thinking"] = json!({"type":"disabled"});
                b.as_object_mut().unwrap().remove("reasoning_effort");
            } else {
                b["thinking"] = json!({"type":"enabled"});
                b["reasoning_effort"] = m.effort.clone().into();
            }
        }
        if self.responses() {
            let effort = if m.effort.is_empty() {
                &m.capabilities.default_level
            } else {
                &m.effort
            };
            if !effort.is_empty() {
                b["reasoning"] = json!({"effort":effort});
                if effort != "none" {
                    b["reasoning"]["summary"] = "auto".into();
                }
            }
            if m.fast && m.capabilities.priority {
                b["service_tier"] = "priority".into()
            }
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tool_encoding_does_not_leak_across_protocols() -> Result<()> {
        let mut m = Config::parse(TEMPLATE)?.models.remove(0);
        m.extra = Value::Null;
        m.capabilities.parallel = Some(false);
        let def = json!({"type":"function","function":{"name":"read","description":"read text","parameters":{"type":"object"}}});
        for api in ["chatgpt", "anthropic", "responses", "deepseek", "openai"] {
            m.api = api.into();
            let b = body(
                &m,
                "id",
                vec![json!({"role":"user","content":"hello"})],
                vec![def.clone()],
            );
            let t = &b["tools"][0];
            match api {
                "chatgpt" => assert_eq!(t["tools"][0]["name"], "read"),
                "anthropic" => assert_eq!(t["input_schema"]["type"], "object"),
                "responses" => assert_eq!(t["parameters"]["type"], "object"),
                _ => assert_eq!(t, &def),
            }
            assert_eq!(
                b.get("parallel_tool_calls").is_some(),
                Protocol::of(&m).responses()
            );
            assert!(body(&m, "id", vec![], vec![]).get("tools").is_none());
        }
        Ok(())
    }
}

// Modified for Nous.
