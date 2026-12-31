//! Plan a replay boundary independently of prompt rendering. Each entry is
//! charged once. A measured prefix is valid only on its original route.
use super::*;

pub(super) struct Window {
    pub limit: u64,
    overhead: u64,
    pressured: bool,
}

#[derive(Clone, Copy, Default)]
struct Charge {
    tokens: u64,
    images: u64,
}
impl Charge {
    fn for_entry(entry: &Entry) -> Self {
        let images = entry.data["images"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|s| s.len() as u64)
            .sum();
        Self {
            tokens: cost(entry),
            images,
        }
    }
    fn add(&mut self, part: Self) {
        self.tokens = self.tokens.saturating_add(part.tokens);
        self.images = self.images.saturating_add(part.images);
    }
}

const TOO_LARGE: &str = "Context too large. Shorten the message or switch models.";
fn prompt(kind: &str) -> bool {
    matches!(kind, "user" | "peer" | "wake")
}

impl Window {
    pub fn new(m: &Model, init: &Value, tools: &[Value], pressure: u32) -> Result<Self> {
        let capacity = m.capabilities.budget_for(m.capabilities.window());
        let overhead = estimate(init["content"].as_str().context("missing initialization")?)
            + estimate(&serde_json::to_string(tools)?);
        let limit = capacity
            .saturating_sub(overhead)
            .max(256)
            .checked_shr(pressure)
            .unwrap_or(0);
        ensure!(limit > 0, TOO_LARGE);
        Ok(Self {
            limit,
            overhead,
            pressured: pressure != 0,
        })
    }
    // None replays the complete path. Some(n) hands off only entries[..n].
    pub fn boundary(&self, path: &[Entry], model: &Model, manual: bool) -> Result<Option<usize>> {
        if manual {
            return Ok(Some(path.len()));
        }
        let summary = path.first().filter(|e| e.kind == "summary");
        let fence = summary.map_or(0, |e| e.id);
        let mut total = Charge::default();
        let charges: Vec<_> = path
            .iter()
            .map(|entry| {
                let charge = Charge::for_entry(entry);
                total.add(charge);
                if entry.id > fence
                    && entry.kind == "assistant"
                    && model.matches_entry(entry)
                    && let Some(n) = entry.data["usage"]["total"].as_u64().filter(|n| *n > 0)
                {
                    total.tokens = n.saturating_sub(self.overhead);
                }
                charge
            })
            .collect();
        if !self.pressured && total.tokens < self.limit && total.images < 34 * 1024 * 1024 {
            return Ok(None);
        }
        ensure!(path.len() > 1, TOO_LARGE);
        let mut tail = Charge::default();
        let mut cut = path.len();
        for (i, entry) in path.iter().enumerate().rev() {
            tail.add(charges[i]);
            if tail.tokens > self.limit / 3 || tail.images > 20 * 1024 * 1024 {
                break;
            }
            if prompt(&entry.kind) || entry.kind == "assistant" {
                cut = i
            }
        }
        // Existing summaries do not count as progress. Never discard an
        // unanswered input or start the retained suffix with a tool result.
        let floor = usize::from(summary.is_some());
        if cut <= floor {
            cut = path.len()
        }
        let last = path.len() - 1;
        if prompt(&path[last].kind) {
            ensure!(last > floor && charges[last].tokens < self.limit, TOO_LARGE);
            cut = cut.min(last);
        }
        Ok(Some(cut))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_suffix_has_a_valid_boundary_for_every_budget() -> Result<()> {
        let model = Config::parse(TEMPLATE)?.models.remove(0);
        for last in ["user", "peer", "wake", "tool"] {
            let entries = ["summary", "user", "assistant", "tool", last].map(|kind| Entry {
                kind: kind.into(),
                text: "test".into(),
                ..Default::default()
            });
            for limit in [64, 128, 256, 512, 4096] {
                let w = Window {
                    limit,
                    overhead: 0,
                    pressured: true,
                };
                let cut = w.boundary(&entries, &model, false)?.unwrap();
                assert!(cut > 1);
                assert!(cut == entries.len() || entries[cut].kind != "tool");
                if prompt(last) {
                    assert!(cut < entries.len());
                }
                assert_eq!(w.boundary(&entries, &model, true)?, Some(entries.len()));
            }
        }
        Ok(())
    }
    #[test]
    fn extreme_pressure_and_untrusted_usage_do_not_wrap() -> Result<()> {
        let m = Config::parse(TEMPLATE)?.models.remove(0);
        assert!(Window::new(&m, &json!({"content":""}), &[], u32::MAX).is_err());
        let mut total = Charge {
            tokens: u64::MAX,
            images: u64::MAX,
        };
        total.add(Charge {
            tokens: 1,
            images: 1,
        });
        assert_eq!(total.tokens, u64::MAX);
        assert_eq!(total.images, u64::MAX);
        Ok(())
    }
}
