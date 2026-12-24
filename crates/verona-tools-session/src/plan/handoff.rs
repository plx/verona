//! Present the current session plan for a one-time permission change (#205).

use async_trait::async_trait;
use serde_json::{Value, json};
use verona_tools::{
    context::ToolContext,
    meta::{ConcurrencyClass, ToolMeta},
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_types::PermissionMode;

use super::{Plan, Status};

/// The built-in operation that requests review of the saved task list.
pub const NAME: &str = "submit_plan";

/// The only transition a plan approval can request.
pub const TARGET: PermissionMode = PermissionMode::AcceptEdits;

/// Describe the permission change independently of the model's text.
pub const EXPLANATION: &str = "Switch this session from plan to accept-edits. Future workspace edits run without asking unless a rule or path restriction intervenes.";

/// Render the full proposal without the generic argument-summary limit.
/// Quote the model's task text separately from the trusted explanation.
///
/// # Errors
/// Requires an empty argument object and a previously saved nonempty plan.
pub fn summary(plan: &Plan, args: &Value) -> Result<String, ToolError> {
    if !args.as_object().is_some_and(serde_json::Map::is_empty) {
        return Err(ToolError::invalid_arguments(
            "submit_plan takes no arguments. Save the plan with update_plan first.",
        ));
    }
    if plan.items.is_empty() {
        return Err(ToolError::invalid_arguments(
            "Save a nonempty plan with update_plan before asking for approval.",
        ));
    }
    let tasks = plan
        .items
        .iter()
        .map(|item| {
            let status = match item.status {
                Status::Pending => "pending",
                Status::InProgress => "in progress",
                Status::Completed => "completed",
            };
            format!("[{status}] {:?}", item.text)
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "{EXPLANATION}\nProposed tasks\n{}",
        tasks.join("\n")
    ))
}

/// Request review of the committed plan. The scheduler supplies the reviewed
/// plan only after an explicit approval. It commits the user's control and the
/// successful operation together. The tool itself has no authority to edit.
#[derive(Debug)]
pub struct SubmitPlan;

#[async_trait]
impl Tool for SubmitPlan {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> &'static str {
        "In plan mode, ask the user to approve the saved task list and switch to accept-edits. Save the complete plan with update_plan first. Call submit_plan with {} last and wait for the result before requesting writes."
    }

    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{},"additionalProperties":false})
    }

    fn meta(&self) -> ToolMeta {
        // The tool requests a user action. It must never overlap a plan update.
        ToolMeta::read_only()
            .with_concurrency(ConcurrencyClass::Write)
            .with_idempotent(false)
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let plan = ctx.environment_as::<Plan>()?;
        summary(plan, &args)?;
        Ok(ToolResult::text(
            "The user approved the plan. This session now uses accept-edits. Existing rules and protected paths still apply.",
        ).with_structured(json!({"permission_mode": TARGET, "plan": plan})))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::PlanItem;
    use proptest::prelude::*;
    use verona_tools::context::{EnvironmentHandle, test_operation_id};

    /// The journal keeps this result, and clients read it.
    #[tokio::test]
    async fn an_approved_plan_records_the_new_mode_by_its_configuration_name() {
        let plan =
            Plan::from_update(json!({"items":[{"text":"real","status":"pending"}]})).unwrap();
        let ctx =
            ToolContext::new(test_operation_id(1)).with_environment(EnvironmentHandle::new(plan));
        let result = SubmitPlan.call(&ctx, json!({})).await.unwrap();
        assert_eq!(
            result.structured,
            Some(json!({
                "permission_mode": "accept-edits",
                "plan": {"items": [{"text": "real", "status": "pending"}]},
            }))
        );
    }

    #[test]
    fn neither_an_empty_plan_nor_a_model_supplied_replacement_can_be_approved() {
        assert!(summary(&Plan::default(), &json!({})).is_err());
        let plan =
            Plan::from_update(json!({"items":[{"text":"real","status":"pending"}]})).unwrap();
        for args in [json!({"items":[]}), json!({"mode":"bypass"}), json!(null)] {
            assert!(summary(&plan, &args).is_err());
        }
    }

    proptest! {
        #[test]
        fn the_prompt_contains_every_task_once_in_order(
            labels in proptest::collection::vec("[a-zA-Z0-9]{1,48}", 1..20)
        ) {
            let plan = Plan { items: labels.iter().map(|text| PlanItem {
                text: text.clone(), status: Status::Pending
            }).collect() };
            let shown = summary(&plan, &json!({})).unwrap();
            let lines = shown.lines().skip(2).collect::<Vec<_>>();
            prop_assert_eq!(lines.len(), labels.len());
            for (line, label) in lines.iter().zip(labels) {
                prop_assert_eq!(*line, format!("[pending] {label:?}"));
            }
        }
    }
}
