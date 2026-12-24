# Glossary: verona-model

Shared terms, the pointers into the data-model spec, and the Types table are
in the [root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **Event forms**: `SessionEvent<T>` is the envelope around a payload.
  `RawEvent` keeps the payload as JSON and writes back every field it read;
  store, copy and display events with it. `JournalEvent<P>` is typed when
  this version reads the kind at that schema version, and raw otherwise.
  `StoredEvent` is a journal row: `EventColumns` and the whole event as
  JSON bytes (`crates/verona-model/src/event.rs`). verona-store has a second
  `StoredEvent`; see its [glossary](../verona-store/GLOSSARY.md).
- **Reducer and session state**: `apply`
  (`crates/verona-model/src/apply.rs`) folds one `AnyEvent` into a
  `SessionState` and reads nothing else (spec 3.5). `ContextState`
  (`crates/verona-model/src/transition.rs`) is the state's context side,
  and `SessionInfo` (`crates/verona-model/src/state.rs`) what the
  `session.*` events say. The code calls these derived views projections;
  see [Projection](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Path**: `Path` (`crates/verona-model/src/tree.rs`), one selection
  through an epoch's `EntryTree` from its root to a head entry: the shape of
  a context. It is not a file path.
- **Copy**: an entry whose `derived_from` lists the entries it repeats
  (`EntryBase::is_copy`, `crates/verona-model/src/entry.rs`). A copy never
  replays provider-bound content (spec 4.5).
- **Retention, anchor and carry set**: `Retention` is `region`, `anchored`
  to an `Anchor` (the session or an open attempt), or `rederivable`
  (`crates/verona-model/src/entry.rs`). The carry set is the copies a
  transition appends after its cut. `check_carry`
  (`crates/verona-model/src/carry.rs`) refuses a transition that removes an
  anchored entry whose anchor stays open, unless it carries a copy or
  records a disposition. `OperationAnchor`
  (`crates/verona-model/src/operation.rs`) is separate: the session or
  attempt whose closure must settle an operation.
- **Scope markers and resume point**: `scope_open` and `scope_succession`
  entries (`EntryBody`, `crates/verona-model/src/entry.rs`) are host
  structure that model text cannot create. `AttemptStack`
  (`crates/verona-model/src/tree.rs`) is derived from a path's markers and
  never stored. An `OpenAttempt`'s `resume_point` is the entry just before
  its opening marker. A successor inherits its predecessor's resume point.
  A finish or an unwind cuts back to it. For a committed attempt,
  `SessionState::covered_region` (`crates/verona-model/src/transition/region.rs`)
  returns the original entries in order. A fold covers only its recorded
  interval, excluding any copied tail.
- **Scope status message**: `ScopeStatus`
  (`crates/verona-model/src/proposal.rs`), the content entry in which the
  harness tells the model the context pressure and the outstanding operations
  of the top attempt (spec 7). Its sources mark it, not its text. A retry in
  place of a result may cut it away (spec 8.5).
- **Protocol group and legal cut**: a protocol group (`ProtocolGroupId`,
  `crates/verona-model/src/id.rs`) is entries a provider requires together,
  such as tool calls and their results. The caller says when one is
  complete through `ProtocolRules`, and a `LegalCut` proves a cut was
  validated; only `LegalCut::validate` builds one
  (`crates/verona-model/src/cut.rs`).
- **Transition class and transition operation**: `TransitionClass` is
  `extend`, `cut_and_extend` or `rebuild` (spec 5.2). `TransitionOperation`
  (`crates/verona-model/src/transition.rs`) is the semantic change, such as
  `scope.enter` or `context.fold`, and not an operation in the spec 12.2
  sense (`OperationRecord`, `crates/verona-model/src/operation.rs`). The
  reducer refuses `scope.continue`.
- **Approval mode**: `ApprovalMode` (`manual`, `accept_all` or `auto`,
  `crates/verona-model/src/control.rs`) says who decides one `DecisionKind`.
  It is not the permission mode (`PermissionMode`,
  `crates/verona-types/src/permission.rs`).
- **Disposition**: one type per subject. `MessageDisposition`
  (`crates/verona-model/src/message.rs`): how a message was handled.
  `OperationDispositionKind` (`crates/verona-model/src/operation.rs`): what
  happens to an operation when its attempt closes. `ClosureDisposition`
  (`crates/verona-model/src/scope.rs`): how an attempt ended.
  `rebuild::Disposition` (`crates/verona-model/src/rebuild.rs`): why an
  entry has no place in a new epoch.
- **Measurement**: two types. `pressure::Measurement`
  (`crates/verona-model/src/pressure.rs`) is one path's estimated request
  size against `PressureThresholds`, with its `PressureTier`: `fits`,
  `soft` or `hard`. `policy::Measurement`
  (`crates/verona-model/src/policy.rs`) is a value derived from the journal
  for experiments.
