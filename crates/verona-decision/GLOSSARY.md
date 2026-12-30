# Glossary: verona-decision

Shared terms, including the [quota scope](../../GLOSSARY.md#provider), the
`provider/model` form ([model id](../../GLOSSARY.md#model-id-and-model-family))
and the meanings of [decision and mode](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Decision model**: a small model that answers typed questions about the
  agent's state with a probability per option, so the engine can skip or
  advise the LLM. It is not the LLM and never grants a tool permission.
- **Decision point**: a place in the engine that may consult a decision model,
  named by a `DecisionPointKey` (`crates/verona-decision/src/mode.rs`): any
  non-empty text without whitespace, such as `stop_check`, so configuration
  can add points. Code names a point fixed at compile time with
  `DecisionPointKey::from_static`, as the engine's reserved
  `APPROVAL_ASSESSMENT`, `ROUTING` and `STOP_CHECK` do
  (`crates/verona-core/src/decisions/roles.rs`, `decisions/turn.rs`).
- **Question and state**: a `DecisionQuestion`
  (`crates/verona-decision/src/question.rs`) is a `choice` among labelled
  `DecisionOption`s or a `yes_no` question, with instructions a person could
  answer from the state alone. A `DecisionState` is titled text sections
  capped at `DEFAULT_STATE_CHARS` (12,000 characters); a cut section
  records its `Truncation`.
- **Answer and confidence**: a `DecisionAnswer`
  (`crates/verona-decision/src/answer.rs`) gives a probability per option,
  in question order. The `top` option is the first within `1e-9` of the
  maximum. Confidence defaults to that option's probability unless the
  backend reports its own. Weighted answers divide scores by their sum.
  Normalized inputs and stored answers must sum to one within `1e-9`.
  Reading a stored answer preserves the scores exactly.
- **Mode, threshold and policy**: a `DecisionPolicy` pairs a `DecisionMode`
  (`replace`, `cascade`, `assist`, `guard` or `trigger`) with a
  `Threshold`, a cutoff from 0 to 1. Every mode except `replace` uses an
  answer only when its confidence reaches the threshold.
- **Resolution and escalation**: `DecisionPolicy::resolve` and `consult`
  return a `Resolution`: use the answer, or escalate to the LLM with an
  `Escalation` (low confidence, a failed backend, or an answer that does
  not fit the question). `consult` never fails. This is not
  `verona_roles::resolve::Resolution`.
- **Backend**: a `DecisionBackend` (`crates/verona-decision/src/backend.rs`)
  answers a batch of questions and reports `DecisionUsage`: cost in US
  dollars (`Usd`) and latency. Its `name`, such as `rules` or
  `subq/subq-snap-1.3`, is recorded with each consultation. The backends
  are `RulesBackend` (offline rules), `LocalBackend` (one-token log
  probabilities from an OpenAI-compatible server), `SubqBackend`,
  `JevBackend` (OpenRouter's Decisions API) and, for tests,
  `ScriptedBackend`. They read the `[decision]` section.
  For [admission](../verona-provider/GLOSSARY.md), Jev reserves the default
  output allowance, local reserves one label token and SubQ reserves zero.
- **Approval evaluation**: `eval` (`crates/verona-decision/src/eval.rs`)
  holds offline data for comparing approval routes: a `Case` with its
  pre-action `Input` and an independent `Label` naming a `Route`
  (`eligible_within_policy`, `independent_review`, `ask_human` or `deny`). No
  route grants a permission. `eval::policy::Policy` applies `Cutoffs`, a
  named pair of `Threshold`s for the top option's probability and the
  answer's confidence, which a report writes as `[probability, confidence]`.
- **Evaluation job**. `eval::run::JobId` identifies a trial by its exact
  `Identity`. One case can have several jobs. The scorer joins each
  `Observation<JobId>` to the matching job and keeps case and family names
  for grouping. See [digests](../../GLOSSARY.md#digests). The `model` of a
  `Plan` and an `Identity` is a `ModelId`, or `NO_MODEL`, whose text is
  empty, when no model could be requested. `Plan::jobs` refuses that one.
