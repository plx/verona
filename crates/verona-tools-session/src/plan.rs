//! A session task list, updated as one snapshot and rendered to the client (#178).

pub mod handoff;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use verona_tools::{
    context::ToolContext,
    meta::{ConcurrencyClass, ToolMeta},
    result::{ClientRendering, ToolError, ToolResult},
    tool::Tool,
};

/// The registered name of the session planning tool.
pub const NAME: &str = "update_plan";
const MAX_ITEMS: usize = 100;
/// The most characters in one item's text, counted as the schema's
/// `maxLength` counts them.
const MAX_TEXT_CHARS: usize = 500;

/// Progress of a single task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Work has not started.
    Pending,
    /// Work is underway.
    InProgress,
    /// Work is finished.
    Completed,
}

/// One entry in the ordered list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanItem {
    /// Single-line description of the work.
    pub text: String,
    /// Its current status.
    pub status: Status,
}

/// The current task list, initially empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Tasks in display order.
    pub items: Vec<PlanItem>,
}

impl Plan {
    /// Decode a complete replacement list from the tool arguments.
    ///
    /// # Errors
    /// Rejects unknown fields, malformed statuses and empty or oversized labels.
    pub fn from_update(args: Value) -> Result<Self, ToolError> {
        let plan: Self = serde_json::from_value(args)
            .map_err(|err| ToolError::invalid_arguments(err.to_string()))?;
        if plan.items.len() > MAX_ITEMS {
            return Err(ToolError::invalid_arguments(
                "a plan can contain at most 100 items",
            ));
        }
        for item in &plan.items {
            if item.text.trim().is_empty()
                || item.text.chars().count() > MAX_TEXT_CHARS
                || item.text.chars().any(char::is_control)
            {
                return Err(ToolError::invalid_arguments(
                    "each task needs a single-line description of 1 to 500 characters",
                ));
            }
        }
        Ok(plan)
    }

    fn result(&self) -> ToolResult {
        let text = if self.items.is_empty() {
            "The plan is empty.".to_owned()
        } else {
            self.items
                .iter()
                .map(|item| {
                    let marker = match item.status {
                        Status::Pending => "[ ]",
                        Status::InProgress => "[in progress]",
                        Status::Completed => "[x]",
                    };
                    format!("{marker} {}", item.text)
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        ToolResult::text(text.clone())
            .with_structured(json!(self))
            .with_rendering(ClientRendering::Text { text })
    }
}

/// Read the current plan or replace its entire ordered list.
///
/// The scheduler supplies the session's latest committed plan for reads.
/// An update takes effect when its successful operation is committed.
#[derive(Debug)]
pub struct PlanTool;

#[async_trait]
impl Tool for PlanTool {
    fn name(&self) -> &'static str {
        NAME
    }
    fn description(&self) -> &'static str {
        "Show the session task list with {}, or replace it with all items in display order. Each item has text and status (pending, in_progress, completed). An empty list clears the plan."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","additionalProperties":false,"properties":{
            "items":{"type":"array","maxItems":MAX_ITEMS,"description":"The complete replacement list. Omit to show the current plan.",
            "items":{"type":"object","additionalProperties":false,"required":["text","status"],"properties":{
                "text":{"type":"string","minLength":1,"maxLength":MAX_TEXT_CHARS},
                "status":{"type":"string","enum":["pending","in_progress","completed"]}}}}
        }})
    }
    fn meta(&self) -> ToolMeta {
        // This tool never changes the workspace. Serialize its updates with
        // other calls so consecutive reads observe committed session state.
        ToolMeta::read_only().with_concurrency(ConcurrencyClass::Write)
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        if args.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(ctx.environment_as::<Plan>()?.result())
        } else {
            Ok(Plan::from_update(args)?.result())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn malformed_or_oversized_lists_are_rejected() {
        for args in [
            json!({"items":null}),
            json!({"items":[],"other":1}),
            json!({"items":[{"text":"  ","status":"pending"}]}),
            json!({"items":[{"text":"two\nlines","status":"pending"}]}),
            json!({"items":[{"text":"x","status":"later"}]}),
            json!({"items":[{"text":"x".repeat(MAX_TEXT_CHARS+1),"status":"completed"}]}),
            json!({"items":vec![json!({"text":"x","status":"pending"});MAX_ITEMS+1]}),
        ] {
            assert!(Plan::from_update(args).is_err());
        }
        assert_eq!(
            Plan::from_update(json!({"items":[]})).unwrap(),
            Plan::default()
        );
    }

    proptest! {
        #[test]
        fn a_valid_update_preserves_order_status_and_client_text(
            entries in prop::collection::vec(("[A-Za-z0-9]{1,24}", 0u8..3), 0..20)
        ) {
            let statuses=[Status::Pending,Status::InProgress,Status::Completed];
            let plan=Plan {items:entries.into_iter().map(|(text,status)| PlanItem {text,status:statuses[usize::from(status)]}).collect()};
            let loaded=Plan::from_update(json!(plan)).unwrap();
            prop_assert_eq!(&loaded,&plan);
            let result=loaded.result();
            prop_assert_eq!(result.structured,Some(json!(plan)));
            let text=result.content[0].as_text().unwrap();
            prop_assert!(matches!(&result.rendering,Some(ClientRendering::Text{text:shown}) if shown==text), "rendering differs");
            for task in plan.items { prop_assert!(text.contains(&task.text)); }
        }
    }
}
