//! Jarvis Dashboard approval card actions beyond approve, skip and revise
//! (#2875): Discord's QuickRefine presets, Recompose on a superseded draft
//! and Decline on a calendar auto-accept, through the same handler calls.
use augmentagent_approval_discord::{
    ApprovalActionHandler, ApprovalActionOutcome, MAX_REDRAFT_ITERATIONS, PRESETS,
};
use augmentagent_store::Store;
use serde_json::{json, Value};

use crate::web_surface::web_outcome_json;
use crate::web_surface_transport::OpError;

/// The verbs this module answers; any other verb returns `None` so the base
/// `action.resolve` handles it.
pub async fn resolve(
    actions: &dyn ApprovalActionHandler,
    store: &Store,
    action_id: &str,
    verb: &str,
    preset: Option<&str>,
) -> Option<Result<Value, OpError>> {
    let outcome = match verb {
        "quick_refine" => match quick_refine(actions, store, action_id, preset).await {
            Ok(outcome) => outcome,
            Err(error) => return Some(Err(error)),
        },
        "recompose" => actions.recompose(action_id).await,
        "calendar_decline" => actions.calendar_decline(action_id).await,
        _ => return None,
    };
    Some(web_outcome_json(&outcome).map(|outcome| json!({ "outcome": outcome })))
}

/// Discord's QuickRefine (#34): the preset's canned feedback through the
/// same revise, capped at `MAX_REDRAFT_ITERATIONS`, with the preset choice,
/// redraft count and revision triple recorded as Discord records them.
async fn quick_refine(
    actions: &dyn ApprovalActionHandler,
    store: &Store,
    action_id: &str,
    preset: Option<&str>,
) -> Result<ApprovalActionOutcome, OpError> {
    let preset = preset
        .and_then(|id| PRESETS.iter().find(|p| p.id == id))
        .ok_or_else(|| OpError::new("bad_request", "unknown refine preset"))?;
    if store.redraft_count(action_id).unwrap_or(0) >= MAX_REDRAFT_ITERATIONS {
        return Err(OpError::new(
            "bad_request",
            "Refine limit reached for this draft: Approve, Skip, or Revise with a note.",
        ));
    }
    let original = store
        .get_action_with_email(action_id)
        .ok()
        .flatten()
        .map(|a| a.action.draft_body.unwrap_or_default());
    let outcome = actions.revise(action_id, preset.feedback).await;
    if let ApprovalActionOutcome::Revised { draft, .. } = &outcome {
        if let Some(original) = &original {
            if let Err(error) = store.record_revision_triple(action_id, original, preset.feedback, draft) {
                tracing::warn!(action_id, "web quick_refine: record triple failed: {error}");
            }
        }
        if let Err(error) = store.record_redraft(action_id, Some(preset.id)) {
            tracing::warn!(action_id, "web quick_refine: record_redraft failed: {error}");
        }
    }
    Ok(outcome)
}

#[cfg(test)]
#[path = "web_card_actions_tests.rs"]
mod tests;
