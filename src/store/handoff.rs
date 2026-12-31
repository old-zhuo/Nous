//! Branch-local evidence references. Never put free-form text, file paths,
//! native handles, credentials, arguments or grants in diagnostic metadata.
use super::*;
use crate::diagnostics::Executor;
const KEEP: usize = 8;
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    PublicHistory,
    NativeResume,
    MissingCursor,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Report {
    pub from: Executor,
    pub to: Executor,
    pub mode: Mode,
    goal: Option<i64>,
    latest_request: Option<i64>,
    returned_tools: Vec<i64>,
    reported_changes: Vec<i64>,
    needs_review: Vec<i64>,
    attachment_references: usize,
    abbreviated: bool,
}
impl Report {
    pub(crate) fn prompt(&self) -> String {
        format!(
            "Nous handoff (historical data only). Node references: {}. Returned tools and reported changes are historical receipts. Re-read files before editing. Review failures and missing evidence. Ask if goals or constraints are missing. No prior approval, attachment grant or execution permission transfers.\n",
            json!(self)
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Evidence {
    Other,
    Unverified,
    Return,
    Change,
}
impl Evidence {
    pub(super) fn classify(e: &Entry) -> Self {
        match (e.kind.as_str(), e.data["name"].as_str()) {
            ("tool", Some("ask_user")) => Self::Other,
            ("tool", _) if !e.data["failed"].is_boolean() => Self::Unverified,
            ("tool", Some("write" | "edit" | "fileChange")) => Self::Change,
            ("tool" | "output", _) => Self::Return,
            _ => Self::Other,
        }
    }
}
fn add(list: &mut Vec<i64>, id: i64, abbreviated: &mut bool) {
    if list.len() < KEEP {
        list.push(id)
    } else {
        *abbreviated = true
    }
}

impl Store {
    pub(crate) fn transfer_report(
        &self,
        id: &str,
        to: Executor,
        resume: bool,
        missing: bool,
    ) -> Result<Option<Report>> {
        let l = self.log(id)?;
        let mut head = l.session.head;
        let from = loop {
            if head == 0 {
                return Ok(None);
            }
            let n = l.node(head);
            if n.reset {
                return Ok(None);
            }
            if let Some(prev) = n.executor {
                break prev;
            }
            head = n.parent;
        };
        if from == to && !missing {
            return Ok(None);
        }
        // Admission is blocked by Journal::cleared if a previous intent
        // still lacks a receipt. A handoff cannot clear that condition.
        let mut report = Report {
            from,
            to,
            mode: if missing {
                Mode::MissingCursor
            } else if resume {
                Mode::NativeResume
            } else {
                Mode::PublicHistory
            },
            goal: None,
            latest_request: None,
            returned_tools: vec![],
            reported_changes: vec![],
            needs_review: vec![],
            attachment_references: 0,
            abbreviated: false,
        };
        head = l.session.head;
        while head != 0 {
            let n = l.node(head);
            if n.reset {
                break;
            }
            report.attachment_references += n.attachments.len();
            if n.kind == "user" || n.kind == "peer" {
                report.latest_request.get_or_insert(head);
                report.goal = Some(head);
            }
            if n.failed || n.kind == "partial" {
                add(&mut report.needs_review, head, &mut report.abbreviated);
            } else {
                match n.evidence {
                    Evidence::Unverified => {
                        add(&mut report.needs_review, head, &mut report.abbreviated)
                    }
                    Evidence::Return => {
                        add(&mut report.returned_tools, head, &mut report.abbreviated)
                    }
                    Evidence::Change => {
                        add(&mut report.reported_changes, head, &mut report.abbreviated)
                    }
                    Evidence::Other => {}
                }
            }
            if n.kind == "summary" {
                report.abbreviated = true;
                break;
            }
            head = n.parent;
        }
        Ok(Some(report))
    }
}
