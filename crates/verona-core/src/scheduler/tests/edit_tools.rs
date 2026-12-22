//! Which edit tools a request offers while it replays reasoning (#1217).

use super::web_search::{
    allow_scopes, ask_again, deny_search, hosted, sent, switch_model, thinking, thought,
};
use super::*;
use verona_model::epoch::EpochReason;
use verona_tools_fs::edit::{EditTool, MultiEditTool};
use verona_tools_fs::state::FileStateTracker;
use verona_tools_patch::selection::{EditPolicy, EditStyle};
use verona_tools_patch::tool::PatchTool;
use verona_types::ANTHROPIC_NAMESPACE;

/// A model that [`policy`] gives `apply_patch`. The one that [`hosted`] starts
/// with gets `edit`.
const PATCHES: &str = "claude-sonnet-5-5";

pub(super) fn policy() -> EditPolicy {
    EditPolicy {
        default: None,
        families: [("claude-sonnet".parse().unwrap(), EditStyle::Patch)].into(),
    }
}

pub(super) fn tools() -> [Arc<dyn Tool>; 3] {
    let files = Arc::new(FileStateTracker::default());
    [
        Arc::new(EditTool::new(files.clone())),
        Arc::new(MultiEditTool::new(files.clone())),
        Arc::new(PatchTool::new(files)),
    ]
}

fn style_of(request: &CanonicalRequest) -> EditStyle {
    let tools = request.preamble.tools.iter().map(|tool| tool.spec.name());
    let names: Vec<_> = tools
        .filter(|name| ["edit", "multi_edit", "apply_patch"].contains(name))
        .collect();
    match names[..] {
        ["apply_patch"] => EditStyle::Patch,
        ["edit", "multi_edit"] => EditStyle::ExactReplace,
        _ => panic!("not one interface: {names:?}"),
    }
}

/// The edit tools and the search of each request, and how many thoughts it
/// replayed.
fn offered(provider: &ScriptedProvider) -> Vec<(EditStyle, Offer, usize)> {
    let requests = provider.canonical_requests();
    let styles = requests.iter().map(style_of);
    styles
        .zip(sent(provider))
        .map(|(style, (search, thoughts))| (style, search, thoughts))
        .collect()
}

#[tokio::test]
async fn thinking_from_two_edit_tools_starts_one_epoch() {
    // The second case also withdraws hosted search from the same request.
    for (rule, search) in [(None, Offer::Hosted), (Some(deny_search()), Offer::Absent)] {
        let script = Script::new()
            .turn(thinking().text("One."))
            .turn(thinking().text("Two."))
            .turn(thinking().text("Three."))
            .turn(Turn::new().text("Four."));
        let (mut agent, provider) = hosted(script);
        let first = agent.run().await.unwrap().invocations[0];
        ask_again(&mut agent).await;
        let old_epoch = agent.session.epoch().unwrap().id;
        // An earlier version could change the edit tools and keep the thinking.
        agent.edit_styles.record(first, Some(EditStyle::Patch));
        allow_scopes(&mut agent, rule);
        switch_model(&mut agent, PATCHES);
        ask_again(&mut agent).await;
        let epoch = agent.session.epoch().unwrap().clone();
        assert_ne!(epoch.id, old_epoch);
        assert_eq!(epoch.reason, EpochReason::PreambleChange);
        ask_again(&mut agent).await;
        assert_eq!(agent.session.epoch().unwrap().id, epoch.id);
        // The new epoch chooses for the model that it starts with.
        assert_eq!(
            offered(&provider),
            [
                (EditStyle::ExactReplace, Offer::Hosted, 0),
                (EditStyle::ExactReplace, Offer::Hosted, 1),
                (EditStyle::Patch, search, 0),
                (EditStyle::Patch, search, 1),
            ]
        );
    }
}

#[tokio::test]
async fn only_reasoning_that_the_provider_can_read_holds_the_edit_tools() {
    for (namespace, after) in [
        (ANTHROPIC_NAMESPACE.as_str(), EditStyle::ExactReplace),
        ("openai", EditStyle::Patch),
    ] {
        let other = Turn::new().block(thought(namespace)).text("One.");
        let script = Script::new().turn(other).turn(Turn::new().text("Two."));
        let (mut agent, provider) = hosted(script);
        agent.run().await.unwrap();
        let epoch = agent.session.epoch().unwrap().id;
        switch_model(&mut agent, PATCHES);
        ask_again(&mut agent).await;
        assert_eq!(
            offered(&provider),
            [
                (EditStyle::ExactReplace, Offer::Hosted, 0),
                (after, Offer::Hosted, 1),
            ],
            "{namespace}"
        );
        assert_eq!(agent.session.epoch().unwrap().id, epoch);
    }
}
