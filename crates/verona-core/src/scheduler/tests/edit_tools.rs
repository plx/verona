//! Which edit tools a request offers while it replays reasoning (#1217), and
//! what a call gets when the record of that offer cannot be read (#791).

use super::web_search::{
    allow_scopes, ask_again, deny_search, hosted, sent, switch_model, thinking, thought,
};
use super::*;
use verona_model::epoch::EpochReason;
use verona_store::objects::{Object, ObjectError, ObjectMeta, ObjectStore, PutOutcome};
use verona_tools_fs::edit::{EditTool, MultiEditTool};
use verona_tools_fs::state::FileStateTracker;
use verona_tools_patch::selection::{EditPolicy, EditStyle};
use verona_tools_patch::tool::PatchTool;
use verona_types::{ANTHROPIC_NAMESPACE, MediaType};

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
        Arc::new(EditTool::new(Arc::clone(&files))),
        Arc::new(MultiEditTool::new(Arc::clone(&files))),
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

/// How a [`Damaged`] store fails.
#[derive(Debug, Clone, Copy)]
enum Damage {
    Missing,
    Malformed,
}

/// A store that has lost the frozen model configurations, which record the
/// edit tools that each invocation was offered.
struct Damaged {
    inner: Arc<dyn ObjectStore>,
    damage: Damage,
}

impl ObjectStore for Damaged {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        self.inner.put(media_type, bytes)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        let mut object = self.inner.get(digest)?;
        if String::from_utf8_lossy(&object.bytes).contains("\"edit_style\"") {
            match self.damage {
                Damage::Missing => return Err(ObjectError::NotFound(*digest)),
                Damage::Malformed => object.bytes = b"{}".to_vec(),
            }
        }
        Ok(object)
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        self.inner.meta(digest)
    }

    fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
        self.inner.exists(digest)
    }
}

/// The model did nothing wrong when Verona cannot read what it offered, so the
/// run fails and the model is not told that the tool was not offered.
#[tokio::test]
async fn an_edit_call_fails_the_run_when_its_offer_cannot_be_read() {
    const REFUSAL: &str = "edit was not offered to this invocation";
    let run = async |model: Option<&str>, damage: Option<Damage>| {
        let arguments = json!({"path": "a.txt", "old_string": "a", "new_string": "b"});
        let script = Script::new()
            .turn(Turn::new().tool_call("call", "edit", arguments))
            .turn(Turn::new().text("Done."));
        let (mut agent, _) = hosted(script);
        if let Some(model) = model {
            switch_model(&mut agent, model);
        }
        if let Some(damage) = damage {
            let env = agent.session.env().clone();
            let store = Arc::new(Damaged {
                inner: Arc::clone(&env.store),
                damage,
            });
            agent.session = Session::open(SessionEnv { store, ..env }, agent.session.id()).unwrap();
        }
        let result = agent.run().await;
        let call = agent.session.state().operations.records().next();
        let recorded = call.map(|record| recorded(&agent, record.id));
        (result.map(|run| run.stop), recorded)
    };

    // The record can be read, and it alone decides whether to refuse the call.
    for (model, refused) in [(None, false), (Some(PATCHES), true)] {
        let (stop, result) = run(model, None).await;
        assert_eq!(stop.unwrap(), LoopStop::EndTurn);
        let result = result.unwrap().to_string();
        assert_eq!(result.contains(REFUSAL), refused, "{result}");
    }

    let (error, result) = run(None, Some(Damage::Missing)).await;
    assert!(
        matches!(
            &error,
            Err(LoopError::Settings(SettingsError::Store(
                ObjectError::NotFound(_)
            )))
        ),
        "{error:?}"
    );
    assert_eq!(result, None);
    let (error, result) = run(None, Some(Damage::Malformed)).await;
    assert!(
        matches!(
            &error,
            Err(LoopError::Settings(SettingsError::Decode { .. }))
        ),
        "{error:?}"
    );
    assert_eq!(result, None);
}
