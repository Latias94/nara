use std::fmt::Write as _;

use nara_editor_core::spatial_ai::{
    ProposalDecisionWire, ProposalOpWire, ProposalStateWire, ProposalStatus,
};

use super::*;

pub(super) struct ProposalReview {
    id: String,
    displayed: Option<ProposalStatus>,
}

pub(super) fn seed_proposal_review(store: &mut DataStore) {
    set_bool(store, "nara.proposal.open", false);
    set_bool(store, "nara.proposal.can_accept", false);
    set_bool(store, "nara.proposal.multiple", false);
    set_str(store, "nara.proposal.id", "");
    set_str(store, "nara.proposal.title", "");
    set_str(store, "nara.proposal.details", "");
}

impl EditorApp {
    pub(super) fn show_proposal_review(&mut self) -> bool {
        self.proposal_review = self.workspace.as_ref().and_then(|ws| {
            Some(ProposalReview {
                id: ws.documents.queued_proposals().next()?.to_owned(),
                displayed: None,
            })
        });
        self.proposal_review.is_some()
    }

    pub(super) fn navigate_proposals(&mut self, choice: &str) -> bool {
        if choice == "close" {
            return self.proposal_review.take().is_some();
        }
        let (Some(review), Some(ws)) = (&mut self.proposal_review, &self.workspace) else {
            return false;
        };
        let ids: Vec<_> = ws.documents.queued_proposals().collect();
        let Some(index) = ids.iter().position(|&id| id == review.id) else {
            return false;
        };
        let next = if choice == "next" {
            (index + 1) % ids.len()
        } else {
            (index + ids.len() - 1) % ids.len()
        };
        review.id = ids[next].to_owned();
        review.displayed = None;
        true
    }

    pub(super) fn sync_proposal_review(&mut self, store: &mut DataStore) {
        set_bool(store, "nara.proposal.open", false);
        let (Some(review), Some(ws)) = (&mut self.proposal_review, &mut self.workspace) else {
            return;
        };
        // A proposal can become stale and retire while the review is open.
        let Ok(status) = ws.documents.proposal_status(&review.id) else {
            self.show_proposal_review();
            return;
        };
        let Some(proposal) = ws.documents.proposal_submission(&review.id) else {
            self.show_proposal_review();
            return;
        };
        let count = ws.documents.queued_proposals().len();
        let index = ws
            .documents
            .queued_proposals()
            .position(|id| id == review.id)
            .unwrap_or(0)
            + 1;
        let target = ws
            .tabs
            .iter()
            .find(|tab| tab.id == status.document_id)
            .map_or("Scene", |tab| tab.title.as_str());
        let state = match status.state {
            ProposalStateWire::Pending => "Ready for review",
            ProposalStateWire::AutoMergeable => "Merge available",
            ProposalStateWire::DeferredByLease => "Waiting for gesture",
            _ => "Conflict",
        };
        let title = format!("{target} · {state} · {index}/{count}");
        let details = describe_proposal(&status, proposal.summary.as_deref(), &proposal.ops);
        set_bool(store, "nara.proposal.open", true);
        set_bool(
            store,
            "nara.proposal.can_accept",
            can_accept(&status) && !ws.session().gesture_active(),
        );
        set_bool(store, "nara.proposal.multiple", count > 1);
        set_str(store, "nara.proposal.id", &review.id);
        set_str(store, "nara.proposal.title", title);
        set_str(store, "nara.proposal.details", details);
        review.displayed = Some(status);
    }

    pub(super) fn decide_proposal(&mut self, id: &str, accept: bool) -> bool {
        let (Some(review), Some(ws)) = (&self.proposal_review, &mut self.workspace) else {
            return false;
        };
        if review.id != id || review.displayed.is_none() {
            return false;
        }
        let decision = if accept {
            match ws.documents.proposal_status(id) {
                Ok(current)
                    if can_accept(&current) && review.displayed.as_ref() == Some(&current) => {}
                _ => {
                    ws.warn(
                        "The proposal review changed. Check its current details before accepting.",
                    );
                    return true;
                }
            }
            ProposalDecisionWire::AcceptAll {
                proposal_id: id.to_owned(),
            }
        } else {
            ProposalDecisionWire::Reject {
                proposal_id: id.to_owned(),
            }
        };
        match ws.documents.decide_proposal(decision) {
            Ok(result) => {
                if accept {
                    ws.switch_tab(result.status.document_id);
                    self.viewport
                        .detect_scene_mode(ws.session().document().scene());
                    ws.request_preview_assets();
                    ws.success(&format!("Accepted AI proposal {id}"));
                } else {
                    ws.info(format!("Rejected AI proposal {id}"));
                }
                self.show_proposal_review();
            }
            Err(error) => ws.warn(format!("Could not decide AI proposal {id}: {error}")),
        }
        true
    }
}

fn can_accept(status: &ProposalStatus) -> bool {
    matches!(
        status.state,
        ProposalStateWire::Pending | ProposalStateWire::AutoMergeable
    )
}

fn describe_proposal(
    status: &ProposalStatus,
    summary: Option<&str>,
    ops: &[ProposalOpWire],
) -> String {
    let mut details = status.proposal_id.clone();
    if let Some(summary) = summary {
        let _ = write!(details, "\n{summary}");
    }
    if let Some(message) = &status.message {
        let _ = write!(details, "\n{message}");
    }
    let _ = write!(details, "\n\n{} operation(s)", ops.len());
    for (index, op) in ops.iter().enumerate() {
        if details.len() >= 16 * 1024 {
            let _ = write!(details, "\n… {} more operation(s)", ops.len() - index);
            break;
        }
        let line = match op {
            ProposalOpWire::SetField {
                entity,
                component,
                field_path,
                value_ron,
            } => format!("Set {component}.{field_path} on {entity} to {value_ron}"),
            ProposalOpWire::SetTransform3d {
                entity,
                translation,
                rotation,
                scale,
            } => format!(
                "Transform {entity}\nPosition {translation} · Rotation {rotation} · Scale {scale}"
            ),
            ProposalOpWire::CreateEntity {
                entity,
                name,
                parent,
                components_ron,
            } => {
                let mut line = format!("Create {} ({entity})", name.as_deref().unwrap_or("entity"));
                if let Some(parent) = parent {
                    let _ = write!(line, " under {parent}");
                }
                for (component, value) in components_ron {
                    let _ = write!(line, "\n{component} = {value}");
                }
                line
            }
            ProposalOpWire::DeleteEntity { entity } => format!("Delete entity {entity}"),
            ProposalOpWire::PatchBitmask {
                entity,
                component,
                field_path,
                set_bits,
                clear_bits,
            } => format!(
                "Patch {component}.{field_path} on {entity}\nSet bits {set_bits:?} · Clear bits {clear_bits:?}"
            ),
            ProposalOpWire::PatchSet {
                entity,
                component,
                field_path,
                add,
                remove,
            } => format!(
                "Patch {component}.{field_path} on {entity}\nAdd {add:?} · Remove {remove:?}"
            ),
        };
        let end = line.floor_char_boundary(2048);
        let _ = write!(
            details,
            "\n\n{}{}",
            &line[..end],
            if end < line.len() { "…" } else { "" }
        );
    }
    details
}
