//! Bounded text-only transcript. Keep goals and recent results without
//! materializing a second copy of the entire conversation.
use super::*;
use std::collections::VecDeque;
const GAP: &str = "\n[…]\n";

struct Excerpt {
    limit: usize,
    head: String,
    tail: VecDeque<u8>,
    split: bool,
}
impl Excerpt {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            head: String::new(),
            tail: VecDeque::new(),
            split: false,
        }
    }
    fn push(&mut self, text: &str) {
        if !self.split && self.head.len() + text.len() <= self.limit {
            self.head.push_str(text);
            return;
        }
        let half = self.limit.saturating_sub(GAP.len()) / 2;
        if !self.split {
            self.split = true;
            let n = half.saturating_sub(self.head.len()).min(text.len());
            self.head.push_str(&text[..text.floor_char_boundary(n)]);
            self.tail
                .extend(self.head.as_bytes().iter().rev().take(half).rev());
            self.head
                .truncate(self.head.floor_char_boundary(half.min(self.head.len())));
        }
        let suffix = &text.as_bytes()[text.len().saturating_sub(half)..];
        let drop = (self.tail.len() + suffix.len()).saturating_sub(half);
        self.tail.drain(..drop);
        self.tail.extend(suffix);
    }
    fn finish(mut self) -> String {
        if self.split && self.limit >= GAP.len() {
            while self.tail.front().is_some_and(|b| b & 0xc0 == 0x80) {
                self.tail.pop_front();
            }
            self.head.push_str(GAP);
            self.head.push_str(
                std::str::from_utf8(self.tail.make_contiguous()).expect("whole UTF-8 suffix"),
            );
        }
        self.head
    }
}

pub(super) fn render(entries: &[Entry], budget: u64, originals: &continuity::Originals) -> String {
    let mut transcript = Excerpt::new(budget as usize);
    let cut = entries.len();
    let per = (budget as usize / cut.max(1)).clamp(100, 48000);
    for (index, e) in entries[..cut].iter().enumerate() {
        let delivered = chat_messages(e);
        let mut detail = match &delivered {
            Some(messages) => messages.join("\n\n"),
            None => originals.get(&e.id).unwrap_or(&e.text).clone(),
        };
        for update in e.data["context"].as_array().into_iter().flatten() {
            detail.push('\n');
            detail.push_str(update["content"].as_str().unwrap_or_default());
        }
        if e.kind == "assistant"
            && let Some(calls) = e.data["calls"].as_array().filter(|a| !a.is_empty())
        {
            // In a text-only summary, quote the actual delivery instead of
            // treating intended, rejected or retried arguments as user-visible.
            let results = &entries[index + 1..cut];
            if calls.iter().any(|c| c["name"] == chat::NAME) {
                let mut visible = calls.clone();
                for call in &mut visible {
                    if call["name"] == chat::NAME
                        && results
                            .iter()
                            .take_while(|r| r.kind == "tool")
                            .any(|r| r.data["id"] == call["id"] && r.data["chat_call"].is_i64())
                    {
                        call["arguments"] = Value::Null;
                    }
                }
                detail.push_str(&Value::Array(visible).to_string());
            } else {
                detail.push_str(&e.data["calls"].to_string());
            }
            for call in calls {
                if !results
                    .iter()
                    .take_while(|r| r.kind == "tool")
                    .any(|r| r.data["id"] == call["id"])
                {
                    detail.push_str(&format!("\nTool {}: {}", call["id"], model::UNKNOWN_RESULT));
                }
            }
        }
        let kind = if delivered.is_some() {
            "assistant (delivered)"
        } else {
            if let Some(n) = e.data["name"].as_str() {
                detail = format!("{n}: {detail}");
            }
            &e.kind
        };
        transcript.push(&format!(
            "\n{kind}: {}",
            clip(
                &detail,
                if e.kind == "user" || e.kind == "summary" {
                    per.max(4096)
                } else {
                    per
                }
            )
        ));
    }
    transcript.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_budget_is_independent_of_chunk_boundaries() {
        let text = "起点🌏".to_owned() + &"中间段/".repeat(1024) + "终点🧪";
        for budget in [0, 1, 9, 55, 1024, 100000] {
            let mut single = Excerpt::new(budget);
            single.push(&text);
            let mut parts = Excerpt::new(budget);
            for ch in text.chars() {
                parts.push(ch.encode_utf8(&mut [0; 4]));
            }
            let result = parts.finish();
            assert_eq!(single.finish(), result);
            assert!(result.len() <= budget);
            if budget >= 55 {
                assert!(result.starts_with("起点") && result.ends_with("终点🧪"));
            }
        }
    }
    #[test]
    fn streaming_anchor_matches_persisted_format() {
        let b = json!({"input":[{"text":"🤖\n\""}],"tools":[{"id":1}],"instructions":"你好"});
        let items = messages(&b);
        assert_eq!(
            signature(&b, items),
            fingerprint(
                &serde_json::to_string(&(&b["tools"], &b["system"], &b["instructions"], items))
                    .unwrap()
            )
        );
    }
}
