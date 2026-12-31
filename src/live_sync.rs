//! A cursor is a receipt for a particular projection, not an event subscription.
//! No per-client log or copy of the growing answer is retained by the Host.
use crate::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamCursor {
    pub(crate) instance: String,
    pub(crate) structure: u64,
    pub(crate) id: String,
    pub(crate) contact: bool,
    pub(crate) after: i64,
    pub revision: u64,
    pub(crate) lengths: Option<[usize; 2]>,
    pub(crate) tick: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LivePatch {
    pub id: String,
    pub base: u64,
    pub revision: u64,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub activities: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub child_activity: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) draft: Option<DraftTail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub tools: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DraftTail {
    from: [usize; 2],
    at: i64,
    text: String,
    data: Value,
}

fn thought(e: &Entry) -> &str {
    e.data["reasoning"].as_str().unwrap_or_default()
}
pub(crate) fn lengths(e: &Entry) -> [usize; 2] {
    [e.text.len(), thought(e).len()]
}

impl DraftTail {
    fn validate(&self, old: &Entry) -> Option<()> {
        let next = self.data.as_object()?;
        if self.from != lengths(old) {
            return None;
        }
        match (old.data.get("reasoning"), next.get("reasoning")) {
            (Some(Value::String(_)), Some(Value::String(_))) | (None, None) => Some(()),
            _ => None,
        }
    }

    fn commit(mut self, old: &mut Entry) {
        // Keep the existing prefix allocation, even for a very long answer.
        if let (Some(Value::String(prefix)), Some(Value::String(tail))) = (
            old.data.get_mut("reasoning"),
            self.data.get_mut("reasoning"),
        ) {
            prefix.push_str(tail);
            *tail = std::mem::take(prefix);
        }
        old.text.push_str(&self.text);
        old.at = self.at;
        old.data = self.data;
    }
}

impl LivePatch {
    /// Blocks and call slots may be rewritten. Only text and reasoning have
    /// append semantics within a generation. Never clone the old prefix.
    pub fn append(&mut self, e: &Entry, from: [usize; 2]) -> Option<()> {
        let text = e.text.get(from[0]..)?.to_owned();
        let mut data = serde_json::Map::new();
        for (k, v) in e.data.as_object()? {
            data.insert(
                k.clone(),
                if k == "reasoning" {
                    Value::String(v.as_str()?.get(from[1]..)?.into())
                } else {
                    v.clone()
                },
            );
        }
        self.draft = Some(DraftTail {
            from,
            at: e.at,
            text,
            data: data.into(),
        });
        Some(())
    }
    pub(crate) fn large(&self) -> bool {
        self.draft.as_ref().is_some_and(|d| {
            let calls = d.data["calls"].as_array().into_iter().flatten();
            let call_bytes = calls
                .flat_map(|c| ["id", "name", "arguments"].map(|key| c[key].as_str()))
                .flatten()
                .map(str::len)
                .sum::<usize>();
            d.text.len() + d.data["reasoning"].as_str().map_or(0, str::len) + call_bytes
                >= 256 * 1024
        })
    }
    pub fn changes_live(&self) -> bool {
        self.draft.is_some() || self.text.is_some() || !self.tools.is_empty()
    }
    fn validate(&self, s: &Snapshot) -> Option<Vec<usize>> {
        if self.id != s.id || self.base != s.revision || self.revision <= self.base {
            return None;
        }
        if let Some(draft) = &self.draft {
            draft.validate(s.live.draft.as_ref()?)?;
        }
        if self.child_activity.len() > s.subagents.len() {
            return None;
        }
        let mut slots = Vec::with_capacity(self.child_activity.len());
        for (id, _) in &self.child_activity {
            let index = s.subagents.iter().position(|child| child.id == *id)?;
            if slots.contains(&index) {
                return None;
            }
            slots.push(index);
        }
        Some(slots)
    }

    /// Validate every reference before mutating the projection. A failed
    /// delivery can be retried against the same snapshot without cloning it.
    pub fn apply(self, s: &mut Snapshot) -> bool {
        let Some(children) = self.validate(s) else {
            return false;
        };
        if let Some(d) = self.draft {
            d.commit(s.live.draft.as_mut().expect("validated draft"));
        }
        for (slot, (_, activity)) in children.into_iter().zip(self.child_activity) {
            s.subagents[slot].activity = activity;
        }
        for (id, label) in self.activities {
            if s.id == id {
                s.live.action.clone_from(&label);
            }
            if let Some(row) = s.sessions.iter_mut().find(|v| v.id == id) {
                row.activity = label;
            }
        }
        if let Some(text) = self.text {
            s.live.text = text;
        }
        s.live.tools.extend(self.tools);
        s.revision = self.revision;
        true
    }
}

#[test]
fn child_activity_requires_the_same_projection_and_does_not_replace_parent_draft() {
    let mut s = Snapshot {
        id: "parent".into(),
        revision: 5,
        subagents: vec![subagent::Summary {
            id: "job".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    s.live.text = "draft".into();
    let patch = LivePatch {
        id: "parent".into(),
        base: 5,
        revision: 6,
        child_activity: vec![("job".into(), "read".into())],
        ..Default::default()
    };
    assert!(!patch.changes_live());
    assert!(patch.clone().apply(&mut s));
    assert_eq!(s.subagents[0].activity, "read");
    assert_eq!(s.live.text, "draft");
    assert!(!patch.apply(&mut s));
}

#[test]
fn large_accounts_for_calls_even_without_draft_text() {
    use serde_json::json;
    let mut patch = LivePatch::default();
    let mut entry = Entry {
        data: json!({"calls":[{"arguments":"a".repeat(128 * 1024)}, {"arguments":"b".repeat(128 * 1024 - 1)}]}),
        ..Default::default()
    };
    patch.append(&entry, [0, 0]).unwrap();
    assert!(!patch.large());
    entry.data["calls"][0]["name"] = json!("write");
    patch.append(&entry, [0, 0]).unwrap();
    assert!(patch.large());
}

#[test]
fn invalid_tail_or_child_leaves_entire_projection_untouched() {
    use serde_json::json;
    let mut snapshot = Snapshot {
        id: "parent".into(),
        revision: 9,
        subagents: ["one", "two"]
            .into_iter()
            .map(|id| subagent::Summary {
                id: id.into(),
                activity: "pending".into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    snapshot.live.draft = Some(Entry {
        text: "你好".into(),
        data: json!({"reasoning":"思"}),
        ..Default::default()
    });
    let before = json!(snapshot);
    let mut good = LivePatch {
        id: "parent".into(),
        base: 9,
        revision: 10,
        child_activity: vec![
            ("one".into(), "done".into()),
            ("two".into(), "active".into()),
        ],
        text: Some("next".into()),
        ..Default::default()
    };
    let entry = Entry {
        text: "你好🌎".into(),
        data: json!({"reasoning":"思考"}),
        ..Default::default()
    };
    assert!(good.append(&entry, [1, 3]).is_none());
    good.append(&entry, [6, 3]).unwrap();
    for id in ["absent", "one"] {
        let mut invalid = good.clone();
        invalid.child_activity[1].0 = id.into();
        assert!(!invalid.apply(&mut snapshot));
        assert_eq!(before, json!(snapshot));
    }
    for data in [json!({}), json!({"reasoning":1}), json!(null)] {
        let mut invalid = good.clone();
        invalid.draft.as_mut().unwrap().data = data;
        assert!(!invalid.apply(&mut snapshot));
        assert_eq!(before, json!(snapshot));
    }
    assert!(good.apply(&mut snapshot));
    let draft = snapshot.live.draft.unwrap();
    assert_eq!(draft.text, "你好🌎");
    assert_eq!(draft.data["reasoning"], "思考");
    assert_eq!(snapshot.revision, 10);
    assert_eq!(snapshot.subagents[0].activity, "done");
    assert_eq!(snapshot.subagents[1].activity, "active");
}

// Modified for Nous.
