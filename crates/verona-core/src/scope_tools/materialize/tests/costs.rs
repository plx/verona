//! An offline report counts each entry as preparation sends it (#943).

use std::collections::{BTreeMap, BTreeSet};

use super::dialect::split_round;
use super::*;
use crate::api::{PreviewError, entry_costs};
use crate::prepare::RequestCosts;
use verona_model::invocation::WireDialect as RecordedDialect;
use verona_permissions::provenance::TOOL_NOTICE;
use verona_provider::request::{RequestItem, ToolLoad};
use verona_tokens::{estimator::TokenEstimator, heuristic::HeuristicEstimator};
use verona_tools::tool::{ToolDefinition, ToolVariant};
use verona_types::BaselineTokens;

type Costs = BTreeMap<EntryId, BaselineTokens>;

fn costs(s: &Session, latest: Option<&InvocationInput>) -> Costs {
    let config = ModelConfig::new("claude-sonnet-4-5");
    entry_costs(
        s.store(),
        s.state(),
        s.epoch().unwrap(),
        latest.map(|input| (input, &config)),
        &HeuristicEstimator::default(),
    )
    .unwrap()
}

fn item_cost(item: &Item) -> BaselineTokens {
    RequestCosts::item_tokens(item, &HeuristicEstimator::default())
}

/// The counts of the live path, checked against the request preparation
/// freezes for it: together they are the cost of all of its items.
fn checked(s: &Session) -> (Costs, RequestCosts) {
    let prepared = frozen(s);
    let counted = costs(s, Some(&prepared.input));
    let estimator = HeuristicEstimator::default();
    let mut fixed = prepared.request.clone();
    fixed.items.clear();
    let omitted = prepared.lowered.omitted_blocks();
    let request = RequestCosts::count(&prepared.request, &omitted, &estimator);
    assert_eq!(
        counted.values().copied().fold(
            RequestCosts::count(&fixed, &omitted, &estimator).total_tokens(),
            BaselineTokens::saturating_add
        ),
        request.total_tokens()
    );
    (counted, request)
}

/// What preparation charges to `entry`.
fn charged(request: &RequestCosts, entry: &ContextEntry) -> BaselineTokens {
    request
        .kept_tokens(|kept| kept == entry.id())
        .saturating_sub(request.kept_tokens(|_| false))
}

/// Every entry costs exactly what preparation charges to it.
fn same_as_prepared(s: &Session) -> Costs {
    let (counted, request) = checked(s);
    for entry in s.state().context.head().unwrap().entries() {
        assert_eq!(
            counted[&entry.id()],
            charged(&request, entry),
            "{:?}",
            entry.body
        );
    }
    counted
}

fn last(s: &Session) -> EntryId {
    s.state().context.head().unwrap().head_id().unwrap()
}

#[test]
fn a_placed_result_costs_its_message() {
    let mut s = session();
    let attempt = open_scope(&mut s, None);
    close_scope(&mut s, attempt, false).unwrap();
    let counted = same_as_prepared(&s);
    assert_eq!(
        counted[&last(&s)],
        item_cost(&Item::text(Role::User, "selected result"))
    );
}

#[test]
fn a_result_without_a_projection_costs_the_line_that_reports_the_closure() {
    let mut s = session();
    let attempt = open_scope(&mut s, None);
    let event = s.next_id();
    let mut projection = trace(&s, event, &[], 0, false);
    projection.rung = Rung::RESULT;
    close_projection(&mut s, attempt, event, projection).unwrap();
    let counted = same_as_prepared(&s);
    let sent = frozen(&s).request.items.pop().unwrap().item;
    let [ContentBlock::Text(line)] = sent.content.as_slice() else {
        panic!("expected one line: {sent:?}")
    };
    assert!(line.text.contains("closed (Completed)"), "{}", line.text);
    assert_eq!(counted[&last(&s)], item_cost(&sent));
}

#[test]
fn tool_results_and_an_answered_call_include_the_untrusted_notice() {
    let mut s = session();
    let group = s.next_id();
    let calls = Item::assistant(vec![
        ToolCallBlock::new("enter-1", "scope_enter", json!({})).into(),
        ToolCallBlock::new("read-2", "read", json!({})).into(),
    ]);
    let sibling = answer("read-2", "sibling");
    let batch = vec![
        content(&s, &calls, Some(group)),
        content(&s, &sibling, Some(group)),
    ];
    let read = batch[1].id;
    append_items(&mut s, batch);
    let attempt = open_scope(&mut s, Some(group));
    close_scope(&mut s, attempt, false).unwrap();

    let counted = same_as_prepared(&s);
    let notice = HeuristicEstimator::default().count_text(TOOL_NOTICE).tokens;
    let noticed = |item: &Item| item_cost(item).saturating_add(notice);
    assert_eq!(counted[&read], noticed(&sibling));
    assert_eq!(
        counted[&last(&s)],
        noticed(&answer("enter-1", "selected result"))
    );
}

#[test]
fn an_epoch_without_tool_labels_counts_no_notice() {
    let mut preamble = RequestPreamble::default();
    preamble.label_tool_results = false;
    let mut s = Session::create(session().env().clone()).unwrap();
    s.start_epoch(&preamble).unwrap();
    let [_, result] = round(&mut s, "read-1");
    assert_eq!(
        costs(&s, None)[&result],
        item_cost(&answer("read-1", "observed!"))
    );
}

#[test]
fn a_loaded_tool_costs_the_definition_for_the_latest_model() {
    let schema = json!({"type":"object"});
    let variant = ToolVariant {
        description: "A longer description for one model family".into(),
        input_schema: schema.clone(),
    };
    let mut tool = ToolDefinition::new("mcp__demo__echo", "Echo", schema.clone());
    tool.variants = [("claude".parse().unwrap(), variant.clone())].into();
    let mut load = ToolLoad {
        call_id: "search-1".into(),
        name: tool.name.to_string(),
        description: tool.description.clone(),
        input_schema: schema,
    };
    let mut preamble = serde_json::to_value(RequestPreamble::default()).unwrap();
    preamble["deferred_tools"] = json!([tool]);
    let preamble: RequestPreamble = serde_json::from_value(preamble).unwrap();
    let mut s = Session::create(session().env().clone()).unwrap();
    s.start_epoch(&preamble).unwrap();
    let entry = NewEntry::new(
        s.next_id(),
        EntryBody::Capability {
            action: CapabilityAction::Add,
            capability_ref: s.put_json(&load).unwrap(),
        },
    );
    append_items(&mut s, vec![entry]);

    assert_eq!(costs(&s, None)[&last(&s)], item_cost(&load.manual()));
    // `costs` gives the settings of a Claude model with an invocation.
    let input = frozen(&session()).input;
    load.description = variant.description;
    assert_eq!(
        costs(&s, Some(&input))[&last(&s)],
        item_cost(&load.manual())
    );
}

#[test]
fn a_replayed_trace_costs_every_item_it_expands_to() {
    let mut s = session();
    let before = last(&s);
    let chosen = round(&mut s, "read-a");
    let fact = legacy_note(&mut s);
    let event = s.next_id();
    let mut projection = trace(&s, event, &chosen, 0, true);
    projection.stated_facts.push(fact);
    fold_trace(&mut s, before, event, projection).unwrap();

    let (counted, request) = checked(&s);
    let entries = s.state().context.head().unwrap().entries();
    let (result, earlier) = entries.split_last().unwrap();
    for entry in earlier {
        assert_eq!(counted[&entry.id()], charged(&request, entry));
    }
    // The input names the entry of each item, also of the fact, so none of them
    // counts as new in the next request (#1394).
    let prepared = frozen(&s);
    let sources = prepared.input.included_source_refs.iter();
    let sent: BTreeSet<_> = sources
        .filter_map(|source| match source {
            SourceRef::Entry { entry } => Some(entry.entry_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        request.kept_tokens(|entry| sent.contains(&entry)),
        request.total_tokens()
    );
    // Preparation files the archived round under its own entries. Here it
    // belongs to the result, like the fact. The items are copies, so the
    // request leaves out the thought that came with the call.
    let mut request = prepared.request;
    let trace = &mut request.items[earlier.len()..];
    assert_eq!(trace.len(), 4);
    let blocks =
        |trace: &[RequestItem]| -> usize { trace.iter().map(|item| item.item.content.len()).sum() };
    let recorded = blocks(trace);
    for item in trace.iter_mut() {
        item.item.content.retain(|block| !block.is_provider_bound());
    }
    assert_eq!(blocks(trace), recorded - 1);
    assert_eq!(
        counted[&result.id()],
        trace.iter().map(|item| item_cost(&item.item)).sum()
    );
}

#[test]
fn a_trace_follows_the_dialect_of_the_latest_invocation() {
    let mut s = session();
    let (_, after, selected) = split_round(&mut s);
    let event = s.next_id();
    let projection = trace(&s, event, &selected, 0, true);
    fold_trace(&mut s, after, event, projection).unwrap();
    let mut input = frozen(&s).input;
    assert_eq!(input.wire_dialect, Some(RecordedDialect::Messages));
    let messages = costs(&s, Some(&input))[&last(&s)];
    assert_eq!(costs(&s, None)[&last(&s)], messages);
    // Only Responses can replay this round natively.
    input.wire_dialect = Some(RecordedDialect::Responses);
    assert!(costs(&s, Some(&input))[&last(&s)] > messages);
}

#[test]
fn a_path_that_no_request_can_carry_has_no_costs() {
    let count = |s: &Session, state: &SessionState, epoch: &verona_model::epoch::Epoch| {
        entry_costs(
            s.store(),
            state,
            epoch,
            None,
            &HeuristicEstimator::default(),
        )
    };
    let mut s = session();
    let mut unreadable = s.epoch().unwrap().clone();
    unreadable.preamble_ref = ObjectRef::of(b"unavailable preamble");
    let counted = count(&s, s.state(), &unreadable);
    assert!(matches!(counted, Err(PreviewError::Read(_))), "{counted:?}");
    let counted = count(&s, &SessionState::default(), s.epoch().unwrap());
    assert!(
        matches!(counted, Err(PreviewError::NoContext)),
        "{counted:?}"
    );
    let mut entry = content(&s, &Item::text(Role::User, "lost"), None);
    let EntryBody::Content { content_ref, .. } = &mut entry.body else {
        panic!("expected content")
    };
    *content_ref = ObjectRef::of(b"unavailable content");
    append_items(&mut s, vec![entry]);
    let counted = count(&s, s.state(), s.epoch().unwrap());
    assert!(
        matches!(
            counted,
            Err(PreviewError::Prepare(
                crate::prepare::PrepareError::Materialize { .. }
            ))
        ),
        "{counted:?}"
    );
}
