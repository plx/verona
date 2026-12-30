# Scoped Agent Harness: Core Data Model
## Draft 0.3, revision 7: 23 December 2026

**Status:** Accepted as the basis for implementation on 10 December 2026. Type declarations and operations below are illustrative interfaces, not an implemented library. This draft supersedes 0.2. Changes from here on are made by editing this file, with the reason recorded in the change that makes them.

## 0. What changed since 0.2

Draft 0.2 ended with a list of open questions. This draft records the answers given in discussion and what follows from them. Revision 2 also records the answers to the design questions that the first revision of 0.3 left open. Revision 3 records that the two proposals in 4.4 were accepted as drafted, which leaves no undiscussed proposal in the draft, and declares the shared reference types (3.2). Revision 4 says what answers a scope's entering tool call while the scope is open (4.4, 4.7, 13.2). A review of revision 3 found that the text left that call unanswered until the scope closed. Revision 5 fills gaps that the first implementation found: the stored form of an event (3.2), payloads for the session events (3.8), cancellation requests and the operation events (12.1, 12.2), the transfer of an operation to another session (12.2), and message presentation as a derived fact (12.3). Revision 6 records the wire dialect an invocation input was lowered in, so that replay chooses conversation rules by format and not by adapter ID (13.1). Revision 7 says how the message that shows the facts of a finishing decision is recorded (7), and that a retry in place of a result does not count it as work of the parent (8.5). The list of changes from 0.1 to 0.2 is in draft 0.2.

- **Decided:** answered in discussion.
- **Trial:** adopted as the starting point, with a named fallback if it goes badly (18.3).

| Topic | Decision | Where | Status |
| --- | --- | --- | --- |
| Entry tree | Replaces 0.1's revision-and-length references | 4.2 | Decided |
| Storage layout | One journal per session; one derived catalog and one object store per project. The harness-level log is the union of the session journals | 3.7 | Trial. Fallback: one database per project |
| Projects | Sessions belong to a project, inferred from the repository where possible | 3.7 | Decided in outline |
| Offered cuts | Any point outside an open tool round is legal. The harness offers a small named subset | 4.4 | Decided |
| Handles | An attempt gets a handle when it opens. Cuts are offered on request and are not kept in context | 4.4 | Decided |
| Retention | Messages from outside the model loop are retained for the session by default. Anchored retention generalizes this to attempts | 4.6 | Decided. Attempt anchoring is a Trial and can be dropped |
| Goal visibility | A scope's goal and success criteria are visible to the model working on it, in a brief form by default | 6.1 | Decided |
| Approval modes | Lifecycle proposals and dispositions are decided the way permissions are: manual, accept all, or auto | 7 | Decided |
| Proposals as markup | A proposal can arrive as inline markup in model output as well as by tool call | 7 | Decided in outline |
| Goal revision | Reviewed like any other proposal. 0.2's consent and re-justification rules are removed. In-place succession applies to the top attempt only | 7, 8.4 | Decided. The top-only rule is a Trial |
| Signal declarations | Hints, not exclusive handlers. The direct parent receives by default | 8.3 | Decided |
| Workspace references | A tree hash in a separate object database, taken lazily. Inclusion follows source control's ignore rules, then `.worktreeinclude`, then `.veronaignore`. A 10 MB default size limit | 8.7 | Decided in outline |
| Outcome fields | None mandatory. A narrative and a structured part are both allowed | 9.1 | Decided |
| Traces | Lowered as native tool-call blocks, with rendered text as a cached fallback | 9.3, 13.2 | Decided |
| Handoff | An automatic handoff stays in the same session, as a new epoch. A handoff to a new session is explicit and deferred | 10.3, 10.4 | Decided |
| Operations | An operation is anchored to an attempt, which can be above the one that started it. Outstanding operations inform the decision to finish | 12.2 | Decided in outline |
| Archive retention | A session is discardable when it is past its window and unreachable from any session that is not | 16.3 | Decided |

Section 18.3 lists what is still open.

## 1. Decision in one paragraph

Use one append-only journal per session and derive all harness state from it: configuration and control state as well as the conversation. Represent working context as a path through an immutable tree of entries, so that every change within an epoch either extends the current path or cuts back to an earlier point and extends from there. Structural entries mark open scopes. Closing a scope replaces its region with a result entry that shows one projection of a richer outcome, and that projection can be made coarser later. A scope is one immutable goal and an attempt is one execution of it; changing a goal means replacing the scope with a successor. Every lifecycle change is a recorded proposal and a recorded verdict. Leaving several levels at once is a signal that the harness resolves to a receiving attempt. When the whole sequence must change, start a new epoch from a recorded derivation. Freeze each actual model request separately so a client can distinguish the current working context from the exact input previously sent to a model.

This is event sourcing with deliberately limited context operations. It does not require a distributed event platform, a graph database, or multiple independently authoritative conversation representations.

The purpose of this layer, for now, is to support experiments. Mechanism belongs in the data model. Policy is referenced by identity and can change between sessions without changing the format (section 17).

## 2. Vocabulary and ordering

| Concept | Meaning | Identity / ordering |
| --- | --- | --- |
| Project | The owner of a set of sessions, their content objects, and shared stores | Project ID |
| Session | One ordinary agent loop and its durable history | Session ID |
| Event | A recorded observation or committed harness action | Event ID plus increasing session sequence number |
| Content object | Immutable message content, tool output, code, template, catalog snapshot, or other payload | Object reference |
| Epoch | A period with a fixed preamble and one entry tree | Epoch ID |
| Preamble | The request content that precedes the sequence: system instructions, capability index, declared tool set | Object reference, per epoch |
| Context entry | One occurrence of content or structure in a context | Entry ID |
| Context revision | One selected path through the entry tree | Revision ID |
| Checkpoint | A named, legal cut in a context | Checkpoint ID |
| Scope | One immutable goal, optionally with an outcome contract | Scope ID, globally unique |
| Attempt | One execution of a scope under a particular parent attempt | Attempt ID |
| Proposal / verdict | A requested lifecycle change and the decision on it | Proposal ID |
| Signal | A report from an attempt that something beyond its own goal needs to change | Signal ID |
| Outcome | A narrative and a structured result (both optional), projections, exports, notes, and source references | Outcome ID |
| Projection | One rendering of an outcome at a given level of detail | Projection ID |
| Capability | A tool, tool manual, skill, rule, or other loadable guidance | Object reference |
| Invocation | One model inference using a frozen input | Invocation ID |
| Operation | Tool, script, background job, or other execution | Operation ID |
| Message | A user, client, or cross-session communication | Message ID |
| Policy | Code or prompt text, outside the data model, that makes a decision the data model records | Policy ID with version |

There are three distinct questions:

1. **What happened next?** Use the session event sequence.
2. **What was the continuation context?** Select a context revision.
3. **Where was an item in that context?** Use its position on that revision's path.

Timestamps help with display, duration, and diagnosis. They do not determine event order or context membership. A revision ID need not encode time. Scope lifecycles and retry histories derive their ordering from the events that create and close attempts; they do not need separate clocks.

A late external result has both an original cause and a later local receipt event. Cross-session references express causality without inventing a total chronological order across all agents.

Avoid using "turn" as a storage identity or a universal unit of history. A user turn, model invocation, tool loop, scope attempt, and context revision are different things.

## 3. The session journal

### 3.1 One log drives everything

All session state is the result of applying the journal's events, in order, to a fixed empty state. There is no second source: not a settings file read at startup, not an in-memory flag, not a provider-side conversation.

This has four consequences.

1. **Cold start is replay.** `session.created` carries identity and nothing else. The starting configuration is applied by ordinary events that follow it: the selected model and effort, the permission mode, instruction sources, the capability catalog, and policies.
2. **Ambient inputs enter as snapshots.** Global settings, project instruction files, and installed tools and skills live outside the session. The harness reads them only when an event says so, and the event records the resolved values, or an immutable reference to them, and where they came from. A session never observes a later change to a settings file unless an event applies it.
3. **Resume is replay, then explicit deltas.** Resuming a session reconstructs its state from the journal. If ambient inputs have changed since, the harness may apply them, but as new recorded events that a client can show, such as "project instructions changed since this session was last active." It never applies them silently.
4. **User actions are events.** Choosing a model, changing effort, granting a permission, enabling a capability source, and renaming the session are commands that commit events. They are not side-channel mutations.

~~~ts
type ConfigApplied = {
  layer: "default" | "global" | "project" | "invocation" | "user_action" | "predecessor";
  values_ref: ObjectRef;           // Resolved values, not a path to read again.
  source?: SourceRef;              // File digest, command, or predecessor session.
};
~~~

Stores that outlive a session, such as the installed capability catalog, learned rules, and global settings, are versioned outside the session journal. A session records the version or snapshot it consumed. Section 3.7 proposes where journals and stores live.

### 3.2 Event envelope

~~~ts
type EventRef = {
  session_id: SessionId;
  event_id: EventId;
};

type SessionEvent<T> = {
  id: EventId;
  session_id: SessionId;
  seq: number;                    // Assigned at local commit.
  recorded_at: Timestamp;
  occurred_at?: Timestamp;        // Producer-reported, if useful.

  kind: string;
  schema_version: number;
  actor: ActorRef;
  caused_by: EventRef[];

  attribution?: {
    attempt_id?: AttemptId;
    invocation_id?: InvocationId;
    operation_id?: OperationId;
    policy_id?: PolicyId;
  };

  command_id?: CommandId;          // Deduplicates a submitted command.
  data: T;
};
~~~

The event payload is a versioned, typed record for its event kind. A generic envelope does not imply that arbitrary JSON should control the harness.

The canonical representation is **the journal plus its referenced immutable objects**. A reference to a mutable file path or a dynamically regenerated tool listing is insufficient. Inline small payloads; store large ones in immutable objects with stable references and, preferably, content digests.

Before committing an event that references an object, make that object durably available. A crash may leave an unreferenced object that can later be collected; it must not leave an acknowledged event with missing required content.

**Stored form.** A journal row holds the whole event, envelope and data together, encoded as one JSON object. The columns a store keeps beside it (session, sequence number, event ID, kind, schema version, recorded time) are an index over that object. They are copied from it so the store can order, find, and route events without decoding them.

- The writer builds the row's columns and its stored event from the same value. It knows the sequence number before the append, because an append names the head it expects and fails if the head has moved.
- A reader that finds a column disagreeing with the stored event treats the row as corrupt.
- Exporting a journal is writing out its stored events in order. Nothing has to be reassembled.

**Shared reference types.** Records throughout this document point at events, entries, actors, and sources. The reference types are declared once here.

~~~ts
type Timestamp = number;           // Milliseconds since the Unix epoch, in UTC.

type EntryRef = {
  session_id: SessionId;           // The session whose journal defines the entry.
  entry_id: EntryId;
};

type ActorRef =
  | { type: "user" }
  | { type: "model"; invocation_id?: InvocationId }  // The session's model, or a reviewing model.
  | { type: "harness" }                              // The engine, or a host rule it applies.
  | { type: "command"; template_ref: ObjectRef }     // A command or other template (11.4).
  | { type: "session"; session_id: SessionId }       // Another session: a parent, a child, or a peer.
  | { type: "external"; name: string };              // A hook, a client, or another outside party.

type SourceRef =
  | { type: "event"; event: EventRef }
  | { type: "entry"; entry: EntryRef }
  | { type: "object"; object: ObjectRef }
  | { type: "operation"; operation_id: OperationId }
  | { type: "message"; message_id: MessageId }
  | { type: "invocation"; invocation_id: InvocationId }
  | { type: "session"; session_id: SessionId }       // For example a predecessor session.
  | { type: "external"; locator: string; digest?: ObjectRef };
                                   // A file path, URL, or command, with a digest of what was read.

type NoteRef = {
  session_id: SessionId;
  note_id: NoteId;
};

type ExportRef = {
  id: ExportId;
  kind: string;                    // "script" | "tool_manifest" | "dataset" | "runtime_object"; an open set.
  descriptor_ref: ObjectRef;       // States the export's dependencies and lifetime (9.5).
};
~~~

`ActorRef` and `SourceRef` are open sets. A reader that meets a variant it does not know keeps it as it is, the same way it keeps an event of an unknown kind. A policy that made or informed a decision is named by the `policy_id` beside the actor, not inside it.

### 3.3 Meaningful event families

An initial vocabulary can cover:

- Session creation, project assignment, renaming, resumption, sealing, and continuation (3.8).
- Configuration applied (3.1) and policies selected (17).
- Permission, grant, cancellation, budget, and other session-control changes.
- User or cross-session message receipt, sending, and disposition.
- Epoch started, with its preamble.
- Catalog, skill-listing, instruction, or rule snapshots recorded.
- Model input prepared, dispatch attempted, and model output received or failed.
- Tool or script operation requested, started, completed, failed, cancelled, cancellation requested, outcome unknown, or transferred (12.2).
- Proposal recorded and verdict recorded (7).
- Signal raised and resolved (8.3).
- Context transition committed (5).
- Context pressure measured (10.1).
- Notes, exports, artifacts, learned-rule candidates, and relationships recorded.
- Workspace or runtime state references recorded (8.7).

A context transition includes a semantic operation name such as `scope.enter`, `scope.finish`, `scope.unwind`, `scope.succeed`, `scope.retry`, `context.rewind`, `context.fold`, or `epoch.rebuild`. A client should not have to infer the meaning of a retry from a generic change to the sequence.

Events record facts and chosen values. "Produce a summary later" is a command; the produced summary, chosen source references, and committed transition are facts.

### 3.4 The transcript is a projection

What a client shows as the conversation is one projection of the journal among several. The journal interleaves message events with configuration, control, structural, and operational events. Three projections are easily confused and should stay distinct:

| Projection | Contains | Answers |
| --- | --- | --- |
| Transcript | Messages, model outputs, and tool activity in commit order, whether or not they remain in context | What was said and done? |
| Working context | The path to the selected head | What would the model continue from? |
| Invocation input | A frozen request | What did the model actually receive? |

A harness event such as a model change appears in the transcript only if the client chooses to show it. It appears in the working context only if an entry was added to tell the model about it (4.3).

### 3.5 Reconstruction is pure

Reconstructing state from the journal must never call a model, execute a tool, rerender a template using current data, re-query a catalog, read a settings file, or resend a message.

For example:

- Record the actual skill-listing snapshot that was made available.
- Record whether and where that listing entered context.
- Record the exact listing used in an invocation.
- Record a permission change as current session control state.
- Record any explanatory model-facing notice separately.

These distinctions answer "available," "included," and "actually sent" without conflating them.

### 3.6 What the journal does not hold

- **Stream deltas.** Token-level deltas go to clients over a live channel and are not journaled. The completed output is. Nothing a projection depends on may exist only on the live channel.
- **Secrets.** Authentication credentials and incidental transport secrets are never recorded.
- **Provider-side state.** Provider caches, server-held conversations, and similar conveniences are optimizations. The journal must be sufficient without them.

### 3.7 Physical layout

The requirement in 3.1 is logical: one ordered source of truth per session. It does not require one file for the whole harness. The layout:

~~~text
<harness data>/projects/<project_id>/
  sessions/<session_id>.db    One journal and its projections. One writer.
  objects/                    Immutable content, addressed by digest. Shared by the project's sessions.
  catalog.db                  A derived index of sessions and links, plus the store journals.
~~~

- **A journal per session.** A session has one coordinator and therefore one writer (14.1). With separate files, concurrent sessions and subagents never contend for a write lock, a session can be exported, moved, or discarded as a unit, and damage to one file is contained.
- **A catalog per project.** Linking sessions is the awkward part of per-session files. Each session records its own links as events: `session.continued_from`, a child session's creation cause, messages sent and received. The catalog indexes those events: the sessions, their status and last use, and the links between them. It is a projection, rebuilt by scanning journals, so it is not a second authority. It answers "where is session X," which resolving an `EventRef` needs, and "which sessions reference this one," which retention needs (16.3).
- **A shared object store.** Copies, handoffs, and child sessions reference the same content. Addressing by digest stores it once.
- **Store journals.** Project-level stores that change over time, such as learned rules and their promotions (11.3), are event-sourced in the catalog database. A session records the store version it read.

"The harness-level log" is then the union of the session journals and the store journals. No operation requires a transaction across two sessions: cross-session effects use the message protocol in 14.2, where each side commits its own event.

**Status.** This layout is the starting point. If it goes badly, the fallback is one database per project that holds every session's journal. Section 18.3 lists what to watch for.

**Projects.** A project owns sessions, objects, and stores. It is inferred where possible: a repository identified by its normalized origin URL, falling back to the repository root path, then to the working directory. A project can be declared explicitly for arrangements that inference gets wrong, such as work that spans several repositories. Asking "which project owns this work" at session start is acceptable when inference is ambiguous. The assignment is recorded by an ordinary event, so it can be corrected later.

### 3.8 Session events

The events that describe the session itself are few, and the per-project catalog (3.7) is built from them. Their payloads:

~~~ts
type SessionCreated = {};          // session.created. The envelope's session_id is the identity.
                                   // Nothing else: no configuration and no ambient state (3.1).

type SessionProjectAssigned = {    // session.project_assigned (3.7)
  project_id: string;              // The project ID. Names the data directory (3.7).
  basis: "origin_url" | "repository_root" | "working_directory" | "declared";
  working_directory?: string;      // Absolute path the session works in.
  source?: SourceRef;              // What the inference read, such as the origin URL.
};

type SessionRenamed = {            // session.renamed. The envelope's actor says who chose the title.
  title: string;
};

type SessionResumed = {};          // session.resumed. Changed ambient inputs follow as their own events (3.1).

type SessionSealed = {             // session.sealed. No event follows it in this journal.
  reason: string;                  // "handed_off" | "ended" | "archived"; an open set.
  continued_as?: SessionId;        // The successor, for a handoff to a new session (10.4).
};

type SessionContinuedFrom = {      // session.continued_from, in the successor (10.4).
  predecessor_session_id: SessionId;
  frontier: EventRef;              // The predecessor's last event the successor takes into account.
  handoff_ref: ObjectRef;
};

type SessionChildStarted = {       // session.child_started, in the parent.
  child_session_id: SessionId;
  attempt_id?: AttemptId;          // The detached attempt the child executes (6.3).
};

type SessionChildOf = {            // session.child_of, in the child, directly after session.created.
  parent_session_id: SessionId;
  parent_attempt_id?: AttemptId;
  cause: EventRef;                 // The parent's session.child_started event.
};
~~~

- A session's first event is `session.created`. Its project assignment and its starting configuration follow as ordinary events. A later `session.project_assigned` corrects an earlier one.
- A session's status is derived: it is active from `session.created` or `session.resumed`, and sealed from `session.sealed`. Its last use is the recorded time of its last event.
- Each side of a link records its own event, as with messages (14.2). A parent records `session.child_started` and the child records `session.child_of`. A predecessor records `session.sealed` with `continued_as` and the successor records `session.continued_from`. No link needs a transaction across two journals.
- The two child events are deferred with detached attempts, and `session.continued_from` with the handoff to a new session (18.2). Their shapes are fixed now so that the catalog does not have to change when they arrive.

## 4. Context: entries, epochs, and retention

### 4.1 Entry kinds

~~~ts
type EntryBase = {
  id: EntryId;
  epoch_id: EpochId;
  parent: EntryId | null;          // null: first entry of its epoch.
  retention: Retention;            // 4.6
  derived_from: EntryRef[];        // Empty for an original entry.
  defined_by: EventRef;
};

type ContextEntry = EntryBase & (
  | {
      kind: "content";
      content_ref: ObjectRef;
      source_refs: SourceRef[];
      origin_attempt_id?: AttemptId;
      protocol_group_id?: ProtocolGroupId;
    }
  | {
      kind: "capability";
      action: "add" | "remove";
      capability_ref: ObjectRef;
    }
  | {
      kind: "scope_open";
      attempt_id: AttemptId;
    }
  | {
      kind: "scope_succession";
      from_attempt_id: AttemptId;
      to_attempt_id: AttemptId;
    }
  | {
      kind: "scope_result";
      represented_attempt_id: AttemptId;
      outcome_id: OutcomeId;
      projection_id: ProjectionId;
    }
);
~~~

A content object can contain text, multimodal content, structured tool observations, or a bundle of native provider blocks. Preserve role, source, authority, and native protocol information instead of converting everything to plain strings.

Scope-opening and succession entries are host-controlled structure. They have no model-visible tokens by default. If a scope goal needs to appear in the prompt, add it as explicit content. The model can request a scope operation, but it cannot create valid structural entries by writing text that resembles one.

A scope-result entry shows one projection of an outcome (section 9). It does not automatically expand all notes, evidence, or exports into the model input.

A capability entry adds or removes a tool, manual, skill, or rule (section 11).

Entry identity and payload identity differ. The same immutable content may be referenced by more than one entry. Within one revision, entry IDs are unique.

**Handles.** The model can only target what it can name. Section 4.4 proposes how handles are issued without spending tokens on every turn.

### 4.2 The entry tree

Every entry is created once, by one transition, after one predecessor. Entries therefore form a tree per epoch, and a context is the path from the epoch's root to a selected head entry:

~~~text
entries(head) = entries(parent(head)) + [head]
~~~

This is the same structure as 0.1's prefix-plus-tail definition, stated per entry. A prefix is an ancestor. "Is X a prefix of Y" is an ancestor test. The difference between two contexts starts at their lowest common ancestor. A cut position is an entry reference, where 0.1 used an integer that was meaningful only alongside a revision ID.

Entries never move and are never edited. To show the same content at a different position, add a new entry that references the same content object and lists the original in `derived_from`. Such an entry is a **copy**. The distinction between an original and a copy matters for provider-bound content (4.5).

### 4.3 Epochs and the preamble

~~~ts
type Epoch = {
  id: EpochId;
  session_id: SessionId;
  preamble_ref: ObjectRef;
  reason: "session_start" | "rebuild" | "preamble_change" | "handoff";
                                   // "handoff": the first epoch of a successor session (10.4).
  rebuilt_from?: RevisionId;
  defined_by: EventRef;
};
~~~

The **preamble** is the part of a request that precedes the sequence: system instructions, the capability index, and the declared tool set. It is fixed for the life of an epoch.

Anything the model should learn after the epoch starts is added as an entry: a new instruction, a notice that permissions changed, a capability load, a reminder. There is no separately rendered overlay that floats at the front or the end of the request. Two reasons:

- Provider caches match on a prefix. A change near the front bills everything after it again.
- Some providers bind reasoning blocks to the exact content that preceded them (4.5). Rewriting earlier request content invalidates later reasoning.

A change that cannot be expressed as an entry, such as replacing the system instructions, starts a new epoch.

Request parameters that are not part of the model-visible prefix, such as output limits and effort, are not part of the preamble and can change between invocations. Their cost implications are the adapter's concern. A model change does not by itself require a new epoch, although reasoning bound to the previous model is not replayed.

### 4.4 Boundaries and provider constraints

A sequence entry is not necessarily a provider message. One native response may contain several tool calls, and their required results may span several recorded entries.

The harness therefore recognizes **legal cuts**. A transition must not divide a protocol group in a way that produces an invalid future request. For example, Claude documents tool-call/result matching and adjacency constraints. Other adapters must enforce their own requirements. [2]

Legality is defined on protocol groups, so it does not depend on which adapter is active. It is judged on the sequence a transition produces, not on the cut alone: a cut may fall inside a protocol group when the added entries complete that group. The common case is a scope entered through a tool call, where the scope's result completes the call. While that scope is open, its opening acknowledgment completes the call instead, so the request is valid at every step in between (13.2).

An intermediate context may be inspectable while waiting for tool results, yet not ready for another model call. Record that execution state; do not invent placeholder tool results just to make an arbitrary cut legal.

Scope changes run at scheduler boundaries. If scope control is exposed through a tool, its call/result protocol must be completed, retained as a valid group, or removed together before the next request.

**Legal versus offered.** Two different sets are involved.

- A cut is *legal* at any point that leaves no tool round divided. In practice that is after any completed tool round, after any user message, and at any resume point.
- A cut is *offered* when the harness gives the model a handle for it. Offering every legal cut would be noise.

0.1 asked which legal cuts the adapter can expose. The real choice is the second set: how fine-grained the offered cuts should be. The options run from only the resume points of open attempts, through labeled checkpoints and the start of each user request, to every completed tool round. The harness offers resume points, labeled checkpoints, the start of the current user request, and the point before a failed call that was later corrected.

**Handles on demand.** Keeping a current list of handles in context would cost tokens on every turn. Instead:

- An attempt receives a short handle when it opens, shown once in the content that opens it. The handle lives inside the attempt's region and leaves with it, which is correct: it no longer names anything valid.
- A finish needs no handle, because it applies to the top attempt.
- A raise needs no handle, because the harness resolves the receiver (8.3).
- A rewind or fold takes two steps. The model asks to cut. The harness answers with the few cuts it offers, each with a short description, and the model picks one. The list sits in the region that is about to be removed, so it costs nothing afterward.

Both rules were accepted as drafted. How fine-grained the offered set should be is still worth measuring (17), and the set is a policy, so it can change without a change to the data model.

### 4.5 Provider-bound content

Some content is valid only in the position where it was produced. The current example is signed reasoning: on recent Claude models a reasoning block is bound to the system prompt, the tool set, and every message before it. Replaying the block after any of those has changed is either rejected or causes the block to be dropped. [5] Other providers attach comparable opaque reasoning state. The data model treats this as a general property:

> A provider-bound block is replayed only from its original entry, in its original epoch, to a model that can read it.

Consequences:

- **Extending** a path keeps all bound content valid.
- **Cutting back and extending** keeps bound content on the retained path valid. Bound content in the removed region is no longer sent.
- **A copy** never replays bound content. Its text and tool calls remain.
- **A rebuild** creates only copies, so it replays no bound content from the previous epoch.
- A transition never leaves a tool round divided (4.4), and never replaces an assistant entry whose tool round is still open with a copy.

The adapter applies the rule mechanically from `derived_from` and `epoch_id`. No transition needs provider-specific logic.

This is why 0.1's restriction to prefix-preserving operations is kept, and why there is no operation that edits the middle of a sequence. A change in the middle is expressed as a cut at that point followed by copies of what came after. It costs a cache re-bill from the cut, plus the bound reasoning in everything copied. Those costs are recorded on the transition (section 17), because they are what a relief policy trades against.

### 4.6 Retention classes and carry

~~~ts
type Retention =
  | { class: "region" }                               // Default. Leaves with its region.
  | { class: "anchored"; anchor: "session" | AttemptId }
                                                      // Carried, or given a disposition, while the anchor is open.
  | { class: "rederivable"; trigger_ref: ObjectRef }; // May leave. Added again when its trigger fires.
~~~

Most entries belong to the work around them and leave the context when that region is folded or rewound. Some do not:

- A user message that arrives while a scope is open lands inside that scope's region, because the head is there. A correction such as "do not touch the tests" must outlive the scope.
- A notice that a permission changed, or that a background operation finished, concerns the session and not the attempt that happened to be on top.
- Guidance injected by a trigger, such as rules for files matching a pattern, can safely leave, because the same trigger will add it again.

An entry anchored to the session is the common case, and "session retention" in this document means that. An entry can also be anchored to an open attempt above the one it landed in: a notice about an operation that an ancestor owns (12.2), or a message addressed to an ancestor. It is carried for as long as its anchor is open, and it leaves with the anchor's region.

**Defaults.** Entries that originate outside the session's own model loop are anchored to the session: user messages, messages from other agents (a parent, a child, a broadcast), and notices from the harness. Everything the model loop produces defaults to `region`.

Every transition that removes entries from the live context has a **carry set**: copies of removed entries, appended after the cut. The validator enforces:

> No anchored entry leaves the live context while its anchor is open, unless the transition carries a copy of it or records a disposition for it (answered, incorporated, superseded, or dismissed).

**Who records a disposition.** A disposition removes something the user or another agent said from the model's view, so it is treated like a permission. It is a proposal, decided under the session's approval mode (section 7).

This replaces 0.1's session-level input overlay. A carried user message appears after the result that replaced its region, so its position no longer matches the order of events. Its source reference keeps the original event, and a client can show both.

For rederivable entries, "already present" is tested against the live context, never against session history. Otherwise guidance that had been folded away would be treated as still in effect.

### 4.7 A small stack, derived from the sequence

For the initial model, every scope closure collapses its region. The derived stack is computed by walking the path from the root:

- `scope_open(a)` pushes `a`.
- `scope_succession(a, b)` replaces `a` with `b`. `a` must be on the stack.
- Other entries leave the stack unchanged.

The result must equal the session's open attempts, in order.

Examples of abbreviated sequences:

~~~text
P, open(A), work(A), open(B), work(B)              stack: A, B
P, open(A), work(A), result(B)                     stack: A
P, result(A)                                       stack: empty
P, open(A), work(A), succeed(A, A2), more work     stack: A2
~~~

Here `P` is a retained parent path and may itself include an open root attempt, which the stacks above omit. A completed descendant can remain as a result entry while its ancestor is still open.

The **resume point** of an open attempt is the entry immediately before its opening marker on the live path. An attempt that arrived by succession inherits the resume point of the attempt it replaced. The resume point is derived from where the marker is. It is not a stored checkpoint, so it stays correct when a rebuild emits the marker again in a new epoch (10.3).

When an attempt was entered through a tool call, the call is on the retained side of the resume point and the entry that answers it is on the other side: the opening acknowledgment while the attempt is open, and the result entry once it has closed (13.2).

The harness can cache an `active_frames` array and indexes of marker positions. Those are derived from the sequence and attempt records, not independently mutable sources of truth.

This rule deliberately excludes "close a scope but keep its entire body expanded in the live context." A later version can add explicit closing markers or richer region records if that operation becomes useful. Viewing the archived expanded body remains available immediately.

## 5. Context revisions and checkpoints

### 5.1 Two distinct predecessor relationships

~~~ts
type ContextRevision = {
  id: RevisionId;
  epoch_id: EpochId;
  head: EntryId | null;             // null: the empty sequence of the epoch.
  previous_head: RevisionId | null; // The revision selected immediately before.
  basis: EntryId | null;            // Last retained entry. null: nothing retained.
  added: EntryId[];                 // New entries, in order.
  defined_by: EventRef;
};

type ContextCheckpoint = {
  id: CheckpointId;
  epoch_id: EpochId;
  after: EntryId | null;            // The cut falls after this entry.
  label?: string;
  defined_by: EventRef;
};
~~~

- `previous_head` is the context actually selected immediately before this transition.
- `basis` identifies the retained path used to construct the new context.

They coincide in an ordinary append. During a fold or rewind, the new revision replaces the latest context while retaining an earlier path. The analogy is a version-control reflog versus commit parents: one records where the head has been, the other records what each state was built on.

Both fields are derivable. While a session has one head, `previous_head` follows from event order, and `basis` is the parent of the first added entry (or the head, when nothing is added). They are recorded anyway so that each transition is self-describing, so that the handler can check `previous_head` against the expected head, and so that forks can be added later without a format change. They are checks, not second authorities.

Never use one revision-level field for both meanings.

The following example shows actual transitions with solid arrows and retained-path relationships with dotted arrows. Both relationships are recorded; following the dotted arrow does not erase the intervening work.

```mermaid
flowchart TD
  R0["R0: parent path P"] -->|enter A| R1["R1: P, open A, work a"]
  R1 -->|enter B| R2["R2: R1, open B, work b"]
  R2 -->|finish B| R3["R3: R1, result B"]
  R1 -. retained path .-> R3
  R3 -->|finish A| R4["R4: P, result A"]
  R0 -. retained path .-> R4
```

A checkpoint is a handle to a legal cut, not a timestamp, a message ordinal, or an executable continuation. Models should normally operate on host-issued handles (4.4). A labeled checkpoint with no other obligation attached is the lightest form of scope: a breadcrumb that marks a place it may later make sense to fold back to (6.4).

### 5.2 Three classes of transition

| Class | Basis | Added | Used by | Cost |
| --- | --- | --- | --- | --- |
| Extend | The current head | One or more entries | Append, enter, succeed in place, capability load | None beyond the new content |
| Cut and extend | A legal ancestor of the current head | Zero or more entries | Finish, unwind, rewind, fold, retry, continue fresh | Cache re-bill from the cut. Bound content in copies is not replayed |
| Rebuild | None; a new epoch | The complete new layout | Pressure relief, preamble change, handoff | Full cache re-bill. No bound content from the old epoch is replayed |

Within an epoch only the first two occur, so the entries of an epoch always form a tree and every retained entry keeps the path it was created on.

### 5.3 Logical representation versus physical representation

The entry tree is the semantics. It does not require walking a long parent chain on every query.

An initial implementation can cache a complete array of entry references per revision. Persistent sequences with shared structure give cheap cuts and appends without changing the API.

Materialized context arrays, marker indexes, scope trees, and renderer caches can be replaced or rebuilt. Nondeterministically chosen summaries and results cannot; they belong to canonical recorded content.

### 5.4 No silent reactivation of closed attempts

A historical revision may contain markers for attempts that have since closed. Inspecting it is harmless. Making it the live context under the same attempt IDs would reopen those attempts implicitly.

For rewind and fold, require:

> The stack derived from the retained path is a prefix of the currently live attempt stack.

This permits rewinding within an open attempt and unwinding active descendants. It prevents resurrecting a closed attempt. In particular, a cut may not fall before the succession marker of an attempt that is meant to stay open, since that would bring back the attempt it superseded. To go further back, use unwinding, retry, or continuation, which create new identities.

A future historical fork or continuation operation can create fresh attempt IDs linked to the old ones. It should be distinct from viewing history and from ordinary rewind.

## 6. Scopes, attempts, and goals

### 6.1 Records

~~~ts
type Scope = {
  id: ScopeId;                       // Globally unique.
  goal_ref: ObjectRef;               // Immutable. The full statement, with success criteria.
  goal_brief_ref?: ObjectRef;        // Immutable. The short form shown by default.
  outcome_contract_ref?: ObjectRef;  // Immutable. Opaque to the data model.
  signal_hints?: SignalHint[];       // Signals this scope is well placed to receive (8.3).
  goal_authority: ActorRef;          // Who set the goal: user, model, harness, or command.
  declared: "upfront" | "retroactive";
  revises?: ScopeId;                 // 6.2
  template_ref?: ObjectRef;          // The command or other template, if any (11.4).
  defined_by: EventRef;
};

type ScopeAttempt = {
  id: AttemptId;
  scope_id: ScopeId;
  parent_attempt_id?: AttemptId;
  retry_of?: AttemptId;
  continues?: AttemptId;

  execution: "inline" | "detached";  // 6.3
  opened_by?: EntryRef;              // Opening or succession marker, for an inline attempt.
  covers?: { after: EntryRef; through: EntryRef };   // For a retroactive attempt.
  child_session_id?: SessionId;      // For a detached attempt.
  started_revision_id: RevisionId;
  defined_by: EventRef;
};

type AttemptClosure = {
  attempt_id: AttemptId;
  disposition:
    | "completed" | "failed" | "abandoned" | "unwound"
    | "superseded" | "continued";
  reason_ref?: ObjectRef;
  outcome_id?: OutcomeId;
  operations: OperationDisposition[];  // 12.2
  defined_by: EventRef;
};
~~~

A scope identifies a purpose. An attempt identifies this execution, with this parent, at this insertion point. A retry gets a new attempt ID. It does not overwrite or reopen the old attempt.

**Visibility.** A scope's goal and its success criteria are visible to the model working on it. The working context shows the brief form by default, and the full statement can be loaded when needed. Nothing about what counts as success is withheld from the attempt. Hidden criteria may have uses, but they would complicate every design that touches them, and no benefit has been shown.

0.1 stored a `resume_at` checkpoint on each attempt. That is now the derived resume point (4.7). `started_revision_id` is the context after the marker and initial content were added.

Use `parent_attempt_id` for execution containment. Do not assume the logical scope IDs alone form one permanent tree: the same purpose might be retried under a fresh parent attempt.

Closure disposition describes execution and control flow. Domain result semantics remain separate. A discovery attempt can complete normally with "no sufficient tool found," while its enclosing strategy is unwound and the overall task continues.

Lifecycle, context presence, and execution activity are different projections: an attempt can be closed, represented by a compact result, and still have an attributed background operation running. The selected context identifies which outcome is currently represented; the latest timestamp or highest attempt number does not by itself identify an accepted result.

A transport retry of a model request or a tool call is also separate from retrying a scope. Those use invocation or operation identities and do not automatically create a new scope attempt.

### 6.2 Relations between attempts and between scopes

| Relation | Between | Meaning |
| --- | --- | --- |
| `retry_of` | Attempts of the same scope | A new try from the resume point. The earlier attempt failed or was abandoned |
| `continues` | Attempts of the same scope | The same goal, with work carried forward by a handoff: for one attempt (8.4), for every open attempt in a handoff epoch (10.3), or across sessions (10.4) |
| `revises` | Scopes | The goal changed. The successor scope replaces its predecessor, whose attempt closes as `superseded` |

**Goals do not change.** A scope's goal and contract are immutable objects. When discovery shows that the goal should be different, the harness replaces the scope with a successor that `revises` it, in the manner of a workflow that continues as new [7]: the old execution is closed and remains on record, and a new one starts with a new identity and a link back. "What was this attempt trying to do?" therefore has one answer for the whole life of the attempt. Section 8.4 gives the transitions.

### 6.3 The attempt environment

An open attempt owns more than a region of context.

- **Goal and contract**, through its scope.
- **Capability loads.** Capability entries added inside its region (section 11). They leave with the region.
- **Grants.** Permission grants scoped to the attempt (12.1). They end when the attempt closes. They are control state, not context: a rewind inside the attempt neither restores nor removes them.
- **Operations.** Operations anchored to the attempt (12.2). Closure records a disposition for each.
- **Execution mode.** An inline attempt shares its parent's context and collapses in place. A detached attempt runs its body in a child session that does not see the parent's context (14.2), and is not on the parent's stack. Either way the parent receives a `scope_result` entry backed by an outcome with projections. The parent's data model does not distinguish where the body ran.

The effective environment at any point is the union down the live stack. That stack is also what a reviewing policy sees: a list of goals, each justified by the one beneath it (section 7).

### 6.4 One mechanism, several regimes

Designs for how scopes are used differ along four dials. The data model fixes none of them.

| Dial | Range |
| --- | --- |
| Boundary | Declared up front by an opening marker; marked by a labeled checkpoint; chosen at fold time |
| Obligation | Opening creates an attempt that must be closed; or nothing is owed |
| Contract | None; goal text; goal plus a result template and the meaning of its fields |
| Acceptance | Automatic; a host check; a reviewing model; the user |

Four regimes discussed so far, as settings of those dials:

| Regime | Boundary | Obligation | Contract | Acceptance |
| --- | --- | --- | --- | --- |
| Templated result | Marker | Yes | Goal, template, and field semantics | Check against the template; reviewer optional |
| Hierarchical goals | Marker | Yes | Goal text | A reviewer can accept or push back |
| Breadcrumbs | Labeled checkpoint | No | None | Automatic |
| Spontaneous fold | Chosen at fold time | No | None | Automatic |

The first two use `scope.enter` and `scope.finish`. The last two use `context.fold` (8.6), which creates a retroactive scope and attempt so that the folded work gets an outcome, projections, and an archive like any other. A session records which regime and policies it ran under (section 17).

The working assumption is that hierarchical goals are the default regime. A templated result is a goal whose contract happens to be strict. It belongs mostly in human-authored commands (11.4), where the template has been refined over many runs; a contract that a model writes on the fly is the one most likely to mismatch what it then discovers.

Folding a sub-trajectory into a summary on return has been studied as context folding. [9] What this design adds is attempt identity, non-local unwinding, succession, projections that can be coarsened, and exact invocation records.

## 7. Proposals and verdicts

A change to the scope stack is requested by one party and decided by another, even when the second party is a trivial host rule. Both are recorded.

~~~ts
type Proposal = {
  id: ProposalId;
  kind: "enter" | "finish" | "raise" | "succeed" | "retry" | "rewind" | "fold" | "disposition";
  proposed_by: ActorRef;            // Usually the model, through an invocation.
  surface: "tool_call" | "inline_markup" | "host";
  attempt_id?: AttemptId;
  body_ref: ObjectRef;              // Goal, draft outcome, signal, revised goal, or disposition.
  informed_by?: {                   // What the proposer was shown. See "The finishing decision".
    pressure?: EventRef;
    outstanding_operations: OperationId[];
  };
  defined_by: EventRef;
};

type Verdict = {
  proposal_id: ProposalId;
  mode: "manual" | "accept_all" | "auto";
  decided_by: ActorRef;             // User, host rule, or reviewing model.
  policy_id: PolicyId;
  decision: "accept" | "accept_modified" | "reject" | "escalate";
  reason_ref?: ObjectRef;
  defined_by: EventRef;
};
~~~

- **Accept.** The transition commits (8.1) and references the proposal and verdict.
- **Reject.** No lifecycle change. The reason is appended as content so the model can respond. This is the push-back of a goal mode: "the goal is not met yet, because..."
- **Escalate.** The question goes to the authority above, ultimately the user. The attempt stays open.

When every proposal is accepted by rule, the transition event can embed the proposal and verdict. They are still recorded, so a later change of mode does not change the shape of history.

**Approval modes.** Who decides is a user-controlled setting, the same one that governs tool permissions.

| Mode | Who decides |
| --- | --- |
| Manual | The user, with standing approvals for patterns they have already allowed |
| Accept all | A host rule that accepts every proposal |
| Auto | A reviewing model, which accepts what it can judge and escalates the rest to the user |

The mode can be set separately for each kind of decision: tool permissions, lifecycle proposals, dispositions of anchored entries (4.6), and signal resolution (8.3). How the auto reviewer is built is outside the data model. It may be a model given the narrow task of auditing one decision, possibly advised by a cheaper decision model. A verdict records the mode and policy that produced it.

**How a proposal arrives.** A proposal can come from a tool call, or from markup that the model writes inline in its output and the host parses. For a finish, that markup might hold a free-form narrative and an optional structured part (9.1). The data model records which surface was used and treats them alike. Inline markup has no call waiting for a result, so nothing in the protocol needs resolving when the region is folded. The host accepts inline proposals only from model output, never from tool results or other content the model merely read.

**The finishing decision.** Whether to keep going, prune and keep going, continue as a fresh attempt, or finish is one decision. It is better made with the facts in view: the current pressure tier (10.1) and the operations still outstanding under the attempt (12.2). The harness supplies both when it invites or receives such a proposal, and `informed_by` records what was shown. When to prefer each option is a question for experiments (18.3).

The harness shows these facts in a **scope status message**, and adds a newer one when they change. The message is a `content` entry with the attempt as its `origin_attempt_id`. Its first source is the fixed object that marks it as a status message. Its second is an object with an `informed_by` record, and the outstanding operations follow. That record leaves out `pressure`: the message states only the tier, and the invocation that shows it names the measurement in `included_source_refs` (13.1). A reader recognizes the message by its sources, which a model cannot set, and not by its text.

**Justification.** For enter and succeed, the verdict answers one question: is this goal justified by the goal beneath it? For a tool action under review, the question is the same with the action in place of the goal. Two details matter for a reviewing policy.

- The stack beneath the root is authored by the model. An unjustified goal can make an unjustified action look reasonable. Reviewing pushes, and not only actions, closes that gap: each goal must chain back to a goal the user set.
- The envelope's `caused_by` shows what preceded a proposal. A goal proposed immediately after untrusted content entered the context deserves more scrutiny.

**Goal revision** is a proposal like any other and is decided under the same mode. 0.2 gave it special consent rules. Those are removed.

## 8. Operations and atomic transitions

### 8.1 A small internal primitive

Most context operations can use:

~~~ts
derive_context({
  expected_head,
  class,              // extend | cut_and_extend | rebuild
  basis,
  added,
  carry,              // Copies of removed entries (4.6).
  operation,          // Semantic name.
  attempt_changes,    // Openings, closures, and successions.
  recorded_outcomes,
  proposal, verdict,  // Section 7.
  trigger, focus      // Why now, and what the result should serve (section 10).
}) -> RevisionId
~~~

This is an internal host operation. Arbitrary caller-supplied cuts or lifecycle changes are not accepted without validation.

The command handler:

1. Resolves referenced immutable data and checkpoints.
2. Checks the expected head, legal boundaries, and scope-stack invariants.
3. Checks retention: every removed anchored entry whose anchor is still open is carried or has a disposition.
4. Reconciles relevant current session controls and incoming events (14.3).
5. Commits one transition event with the new revision, outcomes, attempt changes, and any unwind steps (8.3).
6. Updates derived projections transactionally.

The event contains the accepted semantic operation and its actual values. A command idempotency key makes resubmitting the same committed command return the original result.

Do not expose intermediate states such as "attempt closed but its opening marker is still selected." A single committed transition can carry several lifecycle changes.

Validate lifecycle correspondence in both directions. Attempts that leave the derived stack (4.7) correspond exactly to attempts closed by the transition. Attempts that join it correspond exactly to fresh attempts opened, with parent links matching the resulting nesting path. A succession marker corresponds to exactly one closure and one opening. A new epoch emits markers for the live stack and for nothing else: the attempts already open in a selective rebuild, and their successors in a handoff (10.3).

### 8.2 Public operation meanings

| Operation | Class | Effect on context | Effect on attempts |
| --- | --- | --- | --- |
| Append | Extend | Current path plus content entries | None |
| Load capability | Extend | Current path plus a capability entry | None. The top attempt's environment grows |
| Enter | Extend | Current path plus opening marker and initial content | Opens a fresh attempt |
| Finish | Cut and extend | Resume point of the top attempt, or of the attempt named by `through`, plus a result entry and carry | Closes the top attempt; with `through`, every attempt up to and including the one named |
| Raise | Depends on resolution | If unwound: resume point of the receiver's direct child plus a result entry and carry. If resumed: guidance appended | If unwound: closes the raiser and everything up to the receiver's direct child. Otherwise none |
| Succeed in place | Extend | Current path plus a succession marker and the revised goal | Top attempt only. Closes it as superseded; opens its successor in the same place |
| Continue fresh | Cut and extend | Resume point plus a new opening marker and a handoff | Closes the current attempt; opens a successor |
| Retry | Cut and extend | Selected parent point plus fresh opening marker, carry, and initial work | Closes the old attempt if still open; opens a fresh attempt linked by `retry_of` |
| Rewind | Cut and extend | A legal earlier point plus carry | Closes removed descendants; retained attempts remain |
| Fold | Cut and extend | A legal earlier point plus a result entry and carry | Opens and closes a retroactive attempt in one transition |
| Rebuild | Rebuild | A new epoch with a complete layout | Selective: none. Handoff: each open attempt is continued by a successor (10.3) |
| Annotate / export | None | Usually no context change | Adds retrievable records or relationships |
| Inspect | None | No context change | No execution or lifecycle change |

A finish is ordinary local return. A raise is non-local: the raiser says what it found, and the harness decides who receives it. A rewind prunes a line of work inside a still-open attempt. A fold settles finished work into a result. A retry is a new try at the same purpose. A succession replaces the purpose.

### 8.3 Unwinding: signals, handlers, and hooks

0.1 had an escape operation that named its receiver. That remains available as a special case. The general form separates three things: what was found, who should receive it, and what happens to the attempts in between.

The model is loosely targeted unwinding. The raiser names a kind of situation, not a destination. The harness walks up the stack looking for the attempt best placed to receive it, then collapses everything above that attempt, giving each closed attempt a chance to pass state along and clean up. UIKit's unwind segues work this way for navigation stacks [8]; exception handlers and condition systems are the language-level relatives.

~~~ts
type Signal = {
  id: SignalId;
  kind: string;                     // Open vocabulary; see below.
  raised_by: AttemptId;
  payload_ref: ObjectRef;           // What was found, and what a suitable receiver looks like.
  requested_receiver?: AttemptId;   // Optional explicit target.
  defined_by: EventRef;
};

type SignalHint = {
  kinds: string[];                  // Signal kinds this scope is well placed to receive.
  note_ref?: ObjectRef;             // Optional: when and why.
};

type SignalResolution = {
  signal_id: SignalId;
  resolver: ActorRef;               // Host rule, reviewing model, or user.
  policy_id: PolicyId;
  considered: { attempt_id: AttemptId; hint_matched: boolean; chosen: boolean; reason_ref?: ObjectRef }[];
  verdict:
    | { type: "unwind_to"; receiver: AttemptId }
    | { type: "resume"; guidance_ref: ObjectRef }
    | { type: "escalate" };
  defined_by: EventRef;
};
~~~

A starting vocabulary of kinds: `goal_infeasible`, `goal_moot` (the work is no longer needed), `premise_invalid` (an assumption behind an enclosing goal is false), `needs_decision`, and `completed_early` (the work also satisfied an enclosing goal). The vocabulary is policy. The data model stores strings.

**Resolution.** A raise is a proposal (section 7), and its resolution plays the part of the verdict. The resolver considers attempts from the raiser's parent upward and records each one it considered. There are three outcomes.

- **Unwind to a receiver.** The ordinary case.
- **Resume.** The enclosing goals all survive what was found. Because the parent's context is still in view, nothing needs to unwind for that question to be answered. Guidance is appended and the raiser continues, possibly after a succession (8.4).
- **Escalate.** No attempt will receive it. The question goes to the user, who holds the root goal.

**Hints, not exclusive handlers.** Any attempt can receive any signal. A scope may declare hints, and a resolver should treat a matching hint as strong evidence, but the absence of a hint excludes nothing. A stricter model would be premature while the vocabulary of kinds is free-form.

A default resolver needs no model: use `requested_receiver` if given, otherwise the nearest ancestor whose scope hints at the kind, otherwise the direct parent. Judging which attempt is best placed is the step that could be given to a separate model.

**Boundary.** Given active attempts `task → strategy → discovery`, a signal from discovery received by task cuts to **strategy's resume point**. It closes discovery and strategy, preserves task, and preserves task's work before strategy started. Cutting to task's own resume point would discard too much.

**Hooks.** Each attempt closed by an unwind gets an unwind step, run by the host and recorded in the transition:

~~~ts
type UnwindStep = {
  attempt_id: AttemptId;
  carried: EntryRef[];                  // Session-retained entries and flagged notes passed along.
  operations: OperationDisposition[];   // 12.2
  released: { grants: GrantId[]; capabilities: ObjectRef[] };
  contribution_ref?: ObjectRef;         // A model-authored note, if policy asks for one.
};
~~~

Steps run from the raiser outward. By default they involve no model call: one outcome authored by the raiser explains the whole unwind, and intermediate closures simply say "unwound by this transition." A policy may ask for a contribution at a level where the attempt holds state the raiser cannot summarize.

**What the receiver sees.** A `scope_result` entry representing its direct child, whose outcome carries the signal, followed by the carry. The receiver then acts as it would on any result: retry the child, replace the child's scope, raise further, or finish. Authorship, represented work, and closure disposition need not be the same identity: the result can represent the exited strategy while its content was authored by discovery.

**Closing several levels on success** is the same transition with different dispositions. A finish with `through` closes each attempt up to the one named, recording `completed` for those whose goals were met and `unwound` for the rest. The `completed_early` signal covers the case where the raiser does not know which level was satisfied.

### 8.4 Continuation: replacing a scope or an attempt

Two things can be replaced while work continues: the purpose, by a new scope that `revises` the old one, and the execution, by a new attempt that `continues` the old one under the same scope. Each can happen in place or fresh.

| | In place | Fresh |
| --- | --- | --- |
| Revised goal | A succession marker is appended. The body is retained. New scope and attempt | Cut to the resume point; new opening marker and a handoff. New scope and attempt |
| Same goal | Not applicable; nothing changes | Cut to the resume point; new opening marker and a handoff. New attempt that `continues` the old. This is pressure relief inside an attempt (10.2) |

**In place.**

~~~text
P, open(A), work, succeed(A, A2), revised goal, more work
~~~

This is an extend: nothing is billed again, bound reasoning stays valid, and the working context is kept. A closes as `superseded`. A2 takes its place on the derived stack and inherits its resume point. The revised goal is added as content after the marker so the model sees it.

In-place succession applies only to the top attempt, so no open descendant is left working under a goal that has been replaced. To revise a goal lower in the stack, first close what is above it, or unwind to it.

**Fresh.**

~~~text
P, open(A2), handoff(A), ...
~~~

The old body leaves the context and remains in the archive. The handoff is authored while the body is in view, like any outcome (section 9). The old attempt closes as `continued` when the goal is unchanged and as `superseded` when it is revised.

Finishing A2 in either form yields `P, result(A2)`.

### 8.5 Retry placement and accumulated failure notes

For a retry at parent path `P`, prefer:

~~~text
P, open(A2), lesson(A1), new work
~~~

Then finishing A2 produces:

~~~text
P, result(A2)
~~~

Putting the lesson before `open(A2)` instead would leave it outside the region replaced by A2's eventual result. Repeated retries would accumulate failure notes in the parent context.

Carry can intentionally remain parent-visible, but that should be an explicit choice.

`retry_of` is a provenance relationship, not a placement instruction. If the parent has already progressed beyond A1's returned result, retrying at A1's old position is a rewind of that intervening parent work. Require an explicit checkpoint and show that rewind in history. A new attempt later in the context can share the same purpose without deleting anything.

Some entries after the result are not such work: what the retry carries (4.6), the model output that asks for the retry, and a scope status message (7), which the harness writes and not the parent. A retry in place of the result removes the status message, because it describes the parent, and the harness adds one for the new attempt. Any other entry there still needs the rewind, even next to a status message.

### 8.6 Rewind and retroactive fold

Both cut to a legal earlier point inside the current attempt. They differ in what the removed range is taken to be.

- **Rewind** treats it as a line of work to abandon. The carry is typically a lesson. No attempt is created.
- **Fold** treats it as finished work to settle. The transition creates a scope and attempt with `declared: "retroactive"`, records the range the attempt covers, records an outcome with projections, and leaves a `scope_result` entry. From then on the folded work is indistinguishable from a scope that was planned.

Neither may cut before the opening or succession marker of the attempt it runs in (5.4).

The boundary of a fold is one of a small number of cuts the host offers: a labeled checkpoint, the start of the current user request, the point before a failed call. Offering a few legal candidates keeps "where to fold to" an easy choice.

"When to fold" is a harder judgment for a model to make continuously. The data model lets a policy move that judgment to the harness by recording a **trigger** on each transition: a failed call followed by a corrected one, a plan item completed, an attempt finished, context pressure, the session going idle. The harness notices, and the model authors the result when authoring is needed.

~~~ts
type Trigger = {
  kind: string;                    // "corrected_call" | "plan_item_done" | "attempt_finished"
                                   // | "pressure" | "idle" | "manual"; an open set.
  evidence: EventRef[];
};
~~~

### 8.7 What these operations do not roll back

Context transitions do not restore interpreter globals, workspace files, permissions, grants, budgets, messages already sent, or external systems.

A coding agent's main state is the workspace, and a context cut leaves it untouched. After a retry, the context says the failed attempt's work never happened while its half-finished edits are still on disk.

~~~ts
type WorkspaceRef = {
  id: WorkspaceRefId;
  kind: string;                    // For example "git_tree" or "snapshot".
  ref: string;                     // Digest or snapshot ID.
  skipped_ref?: ObjectRef;         // Paths left out for size.
  taken_at: EventRef;
};
~~~

Restoration remains a separate, explicit operation and can stay deferred; its result belongs in the journal. What the references buy immediately is a **drift notice**: when a transition cuts back to a point whose workspace reference differs from the current one, the harness can add an entry describing what changed in between. The notice is content like any other and is recorded with its sources.

**Mechanism.** Existing harnesses take three approaches. [10]

- Track only the files that the harness's own edit tools touched. This is cheap, and it misses changes made by shell commands.
- Commit the whole workspace to a shadow repository after every tool call. This captures everything, at a cost in time and storage that grows with the repository.
- Write a tree object into a separate object database, without touching the project's own repository or index. This captures everything that is not ignored and yields a single hash.

The third fits this design best, because a workspace reference only has to be an identity that can be compared and diffed.

- Keep a separate Git object database per project in the harness's data directory. Build each tree with a temporary index, so the project's index, branches, and object database are never touched.
- Decide what a tree includes by three rules, from highest priority to lowest:
  1. A `.veronaignore` file excludes paths, whatever the other rules say.
  2. A `.worktreeinclude` file includes paths that source control ignores. Files listed there usually matter to a working checkout.
  3. Otherwise, follow the ignore rules of the project's source control system.

  The first rule exists for cases such as a build directory that is listed in `.worktreeinclude` to warm-start new worktrees but is too large or too volatile to snapshot.
- Skip files that source control does not track when they exceed a size limit. The limit is configurable and defaults to 10 MB, which errs on the small side. A reference records the paths it skipped, so a drift notice can say that changes there are not covered.
- The reference is the tree hash. Equal hashes mean no drift, which makes the common check free. A diff of two trees is the drift notice.
- Take references lazily: when an attempt opens or closes and when a checkpoint is defined, and only if an operation that could change files has run since the last reference. Otherwise reuse the last one.
- Treat capture as best effort. A missing reference means drift is unknown, and the notice says so.
- A workspace that is not a Git repository can use the same object database with default ignore rules.

Use distinct verbs:

- **Reconstruct:** read recorded history into a projection.
- **Derive / rewind:** choose a new future context.
- **Reexecute:** run fresh work, potentially with fresh effects.

LangGraph's documented time-travel replay includes rerunning downstream model and API calls, which illustrates why an API should not use "replay" ambiguously for all three. [3]

## 9. Outcomes, projections, and the fold ladder

### 9.1 Records

~~~ts
type Projection = {
  id: ProjectionId;
  rung: string;                     // "trace" | "result" | "headline" | "stub"; an open set.
  content_ref?: ObjectRef;          // Authored or rendered content.
  selected_entries?: EntryRef[];    // Trace rung: entries that really occurred.
  stated_facts?: NoteRef[];         // Trace rung: what did not work, and why.
  elided: { entries: number; failed_operations: number };
  authored_by: ActorRef;
  first_hand: boolean;              // Authored with the full body in view.
  defined_by: EventRef;
};

type Outcome = {
  id: OutcomeId;
  attempt_id: AttemptId;
  narrative_ref?: ObjectRef;        // A free-form account.
  structured_ref?: ObjectRef;       // Structured data, when a contract asks for it or the model offers it.
  projections: Projection[];
  exports: ExportRef[];
  notes: NoteRef[];
  source_refs: SourceRef[];

  signal_id?: SignalId;             // When the outcome reports an unwind (8.3).
  contract_check?: {
    contract_ref: ObjectRef;
    result: "met" | "unmet" | "waived";
    checked_by: ActorRef;
  };
  template_ref?: ObjectRef;
  defined_by: EventRef;
};

type Note = {
  id: NoteId;
  text_ref: ObjectRef;
  source_refs: SourceRef[];
  metadata?: Record<string, unknown>;
  defined_by: EventRef;
};
~~~

An outcome is richer than what is selected into context. It can pair a narrative with structured data and saved renderings. Its notes can describe reusable discoveries, limitations, rejected alternatives, or useful artifacts without imposing a fixed taxonomy.

No field is mandatory. A narrative alone, a structured part alone, or both are all valid outcomes. A contract may require more of a particular scope.

### 9.2 The ladder

A `scope_result` entry shows one projection of its outcome. An outcome can hold several, ordered from detailed to coarse:

| Rung | Shows |
| --- | --- |
| Trace | The path that worked, as it happened, with the dead ends reduced to stated facts (9.3) |
| Result | The result and the decisions the parent needs |
| Headline | One line |
| Stub | That the work exists, and what can be retrieved from its archive |

Three rules.

1. **Author rungs first-hand.** The attempt that did the work writes the rungs at closure, while the body is in view. Projections can be added later, but one written from another projection is marked `first_hand: false`.
2. **Coarsen by selection.** Making a result coarser means showing a different rung, not summarizing the current one. Repeated summarization of summaries is the failure this avoids.
3. **Past the last rung, evict.** The stub must say what is behind it. Rungs are written without knowing what later work will need, and a model does not go looking for something it has no hint of.

No rung is mandatory either. An outcome with a single projection cannot be coarsened by selection. Its only coarser form is a stub, which the host can always produce from the attempt's goal, its disposition, and a handle to its archive.

Because coarsening later is cheap, closure can afford a generous rung now. That answers two concerns together: settled context that reads as "solved the problem; it was X," and a settled prefix that leaves nothing to compact.

Changing the rung of a result that is not at the tail is a change in the middle of the sequence, with the costs in 4.5. In practice it happens during a rebuild (10.3).

### 9.3 Golden-path traces

Part of the purpose of folding is to leave settled context that reads as the path a well-informed agent would have taken. Later work takes its cues from what is in context, and a transcript full of failed calls demonstrates the failures along with the fixes. A trace projection follows three rules.

- **Select, do not synthesize.** `selected_entries` are entries that occurred, which the host can verify. A composite call that never ran would hand the model a fabricated tool result that it would later trust. Selected entries enter the context as copies.
- **Show what worked, state what did not.** The successful call remains as a demonstration. Dead ends and the reasons for the fix become `stated_facts`: "this repository is on the enterprise host; the CLI defaults to the public one." Without the stated fact the model may explore the dead end again, or apply the fix where it does not belong.
- **Leave a visible seam.** `elided` counts what was removed, and the lowered result says so. Otherwise the model's own account of the session would overstate how smoothly it went.

A trace is lowered as native tool-call blocks, so that what worked appears to the model as calls it made. An adapter may also keep a rendered-text form as a cached fallback, for example where a retained call would no longer be valid input (11.1).

Whether leaving failures in context serves the model better than stating them is an empirical question on which practitioners disagree. The journal keeps the full history either way, so both can be tried (section 17).

### 9.4 Forced closure and unmet contracts

- **The host can close an attempt the model did not finish:** budget exhausted, cancellation, an unwind from below. The outcome is then host-authored from what the journal holds (operations run, files touched, notes recorded), and its projections say so in `authored_by`.
- **A draft outcome that does not meet its contract is a rejected proposal** (section 7), not a closure. If the contract cannot be met, the honest exits are a signal (8.3) or a succession (8.4). `contract_check` records the result, including a waiver and who granted it.
- **A contract can be satisfied vacuously.** The check that matters is whether the parent could proceed using only the result. No template can enforce that. The measurements in section 17 are how it shows up.

### 9.5 Notes, exports, and evidence

Exports reference durable artifacts or defined runtime capabilities. A saved script, a tool-set manifest, a dataset, and a live interpreter object have different portability and lifetime properties. An export descriptor must make the relevant dependencies explicit; it cannot pretend that an arbitrary process-local object is durable.

Record the template version, structured inputs, and actual rendering when a result is committed. Jinja is an optional renderer. Rendering a different view later must not rerun the underlying tools. A rendering produced later is a new projection, not a mutation of an old invocation input.

Notes may be emitted during work as well as at closure. An unwind preserves notes already recorded inside abandoned or unwound attempts. Host-generated associations with scripts and executions also survive, even if no model wrote a note.

Index notes and artifacts directly by their original identity, with scope and ancestor metadata for filtering. Do not require recursive expansion through parent summaries, and do not copy every descendant note into each ancestor's result.

Later extraction can add relationships such as `supersedes`, `derived_from`, and `extracted_into`. A "potentially reusable" note remains a candidate until code and evidence have been inspected and the resulting method validated (11.3). Notes added after closure are new linked records; they do not mutate the immutable outcome or its earlier rendered input.

## 10. Context pressure, rebuilds, and handoff

### 10.1 Fit is a constraint on preparing an invocation

A context revision may be larger than the model's window. Only a prepared request must fit. An oversized context is another not-ready state, like a context waiting on tool results (4.4).

~~~ts
type PressureMeasured = {
  revision_id: RevisionId;
  model_config_ref: ObjectRef;
  estimated_tokens: number;
  budget_tokens: number;
  tier: "fits" | "soft" | "hard";
};
~~~

| Tier | Meaning | Typical response |
| --- | --- | --- |
| Soft | Approaching the budget | Tell the model in the open attempt, so it can fold at a natural boundary |
| Hard | The next request cannot be prepared | Relief now, before the next invocation |
| Hard, deferred | Over budget, but nothing is waiting to be sent | Wait. The next input says what the relief should serve |

Deferral is a decision recorded against a hard measurement, not a fourth measurement. It applies, for example, when a returned result tips an otherwise quiescent session over the budget.

Every relief transition records its trigger and its **focus**: the input or goal the result should serve. Relief is a function of the context and of what comes next. Recording the second argument makes results comparable.

An incoming result can be admitted at a coarser rung when that avoids disturbing the existing context. A side session's result has projections like any other outcome (6.3). A user message cannot be coarsened.

### 10.2 Relief options and what each costs

| Option | Class | Removes | Costs |
| --- | --- | --- | --- |
| Fold or rewind at the tail (8.6) | Cut and extend | Recent work in the innermost attempt | Re-bill from the cut. Risk to in-flight work, since the newest content is the most live |
| Continue the attempt fresh (8.4) | Cut and extend | The innermost attempt's whole body, replaced by a handoff | Re-bill from the attempt's resume point. The attempt's bound reasoning is no longer sent |
| New epoch, selective (10.3) | Rebuild | Detail from settled results anywhere, by showing coarser rungs. Guidance can be regrouped | One full re-bill. No bound reasoning carries over |
| New epoch, handoff (10.3) | Rebuild | Everything but an authored handoff | The same, and the working detail of every open attempt |

Semantic risk and cost point in opposite directions. Old settled results are the safest to coarsen and the most expensive to reach. Recent scratch work is the cheapest to reach and the most dangerous to disturb. The working assumption from discussion is to coarsen the settled prefix before disturbing in-flight work, on the grounds that one full re-bill costs less than derailing the task. The order is policy. The data model records which option was taken, what triggered it, and what it cost.

### 10.3 Starting a new epoch

~~~ts
type Rebuild = {
  from_revision: RevisionId;
  to_epoch: EpochId;
  style: "selective" | "handoff";
  layout: EntryId[];               // The complete new sequence.
  derivation: {
    entry: EntryId;
    from: EntryRef[];
    how: "copy" | "coarser_rung" | "merged" | "hoisted" | "authored";
  }[];
  dropped: {
    entry: EntryRef;
    disposition: "archived" | "superseded" | "rederivable";
  }[];
  trigger: Trigger;                // 8.6
  focus_ref?: ObjectRef;
};
~~~

A new epoch replaces the whole sequence within the same session. It is the only way to change the middle of a long sequence in one step, so it should do everything that needs doing while the cost is being paid: show coarser rungs for old results, regroup guidance (11.2), drop what has a disposition, and carry what must be retained.

There are two styles.

- **Selective.** The layout is built entry by entry from copies, coarser rungs, and regrouped guidance. Open attempts keep their identities.
- **Handoff.** The layout is one authored handoff, plus what retention requires. This is automatic compaction with continuity: the session carries on from a clean statement of where things stand, and the user sees the same session. Each open attempt closes as `continued`, and a successor attempt of the same scope opens in its place (8.4).

One rule covers both: an attempt whose body is copied keeps its identity, and an attempt whose body is replaced by a handoff gets a successor.

Validation:

- **The scope stack is preserved.** The new layout contains an opening marker for each level of the live stack, in the same order. In a selective rebuild the markers carry the same attempt IDs, which is the one case where an opening marker does not open a fresh attempt. In a handoff they carry the successors. Each attempt's resume point is wherever its marker now sits (4.7).
- **Retention holds** (4.6).
- **Everything is derived.** Every entry in the new layout lists what it came from, and every entry of the old context is either a source of something or in `dropped`.
- **No bound content is replayed** (4.5). This follows from the entries being copies.

The derivation gives a per-range record of what has already been compacted, and how many times, without a separate structure: follow `derived_from` back through the epochs. A relief policy can use it, for example to prefer in-flight work over a prefix that has already been coarsened once.

New epochs should be rare. Between them the context only extends, or cuts and extends.

### 10.4 Handoff to a new session

An explicit handoff ends one session and starts another, typically because the user asks for one. It is deferred from the MVP. The predecessor is sealed, kept, and remains searchable.

1. The predecessor commits `session.sealed` with a `continued_as` reference. Its open attempts close as `continued`. Outstanding operations are awaited, cancelled, or transferred to the successor (12.2).
2. The successor commits `session.created`, then `session.continued_from` with the predecessor's ID and frontier and the handoff object. The predecessor's effective configuration is applied by ordinary configuration events with `layer: "predecessor"` (3.1).
3. The successor's first epoch lays out the handoff. Each attempt that was open in the predecessor is opened again as a new attempt of the same scope that `continues` the old one. Scope IDs are global so that this works across sessions.
4. Anchored entries are carried or given dispositions, exactly as in a new epoch.

Archive search in the successor covers the chain of predecessors by default.

### 10.5 The three forms compared

All three share a structural primitive: a layout derived from recorded sources, with the scope stack re-established and retention enforced. They are kept distinct because they mean different things.

| | Selective epoch | Handoff epoch | Handoff to a new session |
| --- | --- | --- | --- |
| Intent | Make room and carry on | Compact with continuity | Close a chapter and start another |
| Session the user sees | The same | The same | A successor, linked |
| Attempts | The same identities | Successors that `continue` the originals | Successors that `continue` the originals |
| Content | Entry by entry: copies and coarser rungs | One authored handoff, plus what retention requires | As a handoff epoch |
| Typical trigger | Pressure, when settled results can be coarsened | Pressure that coarsening would not relieve; a natural boundary | The user asks |
| Timing | Design now, implement next | Design now, implement next | Deferred |

A provider's guidance can favor one over another. Anthropic's current guidance on preserved thinking recommends, for client-side compaction, the shape a handoff has: a summary and the next turn, with nothing else replayed. Shapes that keep recent turns verbatim must strip the reasoning from those turns. [5]

## 11. Capabilities and guidance

### 11.1 An index in the preamble, loads in the sequence

Capabilities are tools, tool manuals, skills, rules, and other guidance. Listing all of them in full at the front of every request costs context and attention in proportion to what is installed, not to what the task needs.

- The preamble carries an **index**: one short line per capability or per group, enough to know that it exists and when to load it. A built-in tool can appear in its simple form with a pointer to a manual for the rest.
- A **load** is a `capability` entry in the sequence. It brings in a tool definition, a manual, a skill body, or a rule.
- Because a load is an entry, it has a position and a retention class, and it leaves with its region like anything else. Opening a scope, loading what the task needs, and folding the scope is enough to scope the capabilities. No further mechanism is involved.
- A capability created during the session enters the same way as one installed before it started. Nothing privileges what was available at session start.

For a native tool input, the immutable epoch preamble keeps the canonical
schema, its resource label and bound revision, the selected provider subset,
the projected input and any keywords omitted from that projection. A
mode binding also identifies its tool label, tool package revision and
mode name. A referenced schema can belong to a different package.
This host record does not grant access. The actual invocation request establishes
whether the model had that tool, directly or through a load. Validate calls
and hook edits against the original contract for that request. If the
binding has changed, refuse the call. Older preambles without these inputs
retain their existing schema and repair rules.

The adapter maps capability entries to whatever the provider offers. On the Claude API the tool list sits at the front of the cached prefix, so editing it bills the whole request again. Tools can instead be added and removed by blocks in the message sequence, with full definitions carried inline; this is a beta at the time of writing. [6] Where no such mechanism exists, the fallback is a manual presented as content together with a generic dispatch tool.

One thing to verify per adapter: whether calls retained in a trace remain valid input after the entry that loaded their tool has left the context.

### 11.2 Lifetimes and hoisting

| Lifetime | Retention | Example |
| --- | --- | --- |
| Session | `anchored` to the session | A standing instruction from the user |
| Region | `region` | A skill or tool manual loaded for the task at hand |
| Rederivable | `rederivable` | A rule injected when files matching a pattern are touched |

Promotion is **hoisting**. If the same rederivable guidance keeps being added again in sibling scopes, it can be placed once in the nearest enclosing region that covers the uses. Hoisting changes the middle of the sequence, so it belongs in a rebuild (10.3), where regrouping guidance near the front costs nothing extra.

### 11.3 Learned rules and learned tools

Closure is the natural moment to keep what was learned: the detail is in view, and an outcome is being written anyway.

- A **learned rule** is a stated fact (9.3) given a trigger: "when using the CLI against repositories under this organization, pass the enterprise host." It uses the same mechanism as an authored rule and loads as a rederivable entry.
- A learned rule starts as a **candidate**, linked to the attempt and entries that produced it. It becomes durable, and available to other sessions, only through a recorded promotion: confirmation by repeated use, review, or the user.
- Guidance that a model writes for its future self is where over-generalization and injected content persist. The candidate status is the gate.
- **Learned tools**, meaning scripts or tool definitions prepared from repeated work as a form of task compression, fit the same records: an export (9.5) with candidate status, loaded through a capability entry once promoted. They are out of scope for the MVP.

### 11.4 Commands and harness-initiated scopes

Two applications of the mechanism, described here to check that the data model supports them. Neither is required for the MVP.

- **Commands.** A command is a human-authored scope template: a goal, the capabilities to load, and optionally a result contract. Invoking it enters a scope whose `template_ref` identifies the command. This separates two things that are often merged: a reference, which is content that loads into an environment, and a macro, which constructs a scope.
- **Harness-initiated scopes.** A check that fails, such as a linter run after edits, can open a scope whose goal is to fix the reported problems, with the check itself as the acceptance test (section 7). Its result folds to a line. This makes a good first experiment: the trigger is mechanical, acceptance is objective, and the result is obviously safe to fold. A quiet automatic fix is recorded as an operation plus a notice entry, so the model is not surprised by file changes it did not make.

## 12. Session state outside the rollbackable context

A materialized session state can contain:

~~~ts
type SessionState = {
  head_revision_id: RevisionId;
  epoch_id: EpochId;
  applied_through_seq: number;

  config: EffectiveConfig;          // 3.1
  controls: CurrentControlState;
  grants: GrantIndex;
  inbox: InboxProjection;
  operations: OperationProjection;
  pressure: PressureMeasured | null;

  scopes: ScopeIndex;
  attempts: AttemptIndex;
  policies: PolicySet;              // Section 17.
};
~~~

These are projections of the same journal. Keeping them outside the context sequence does not create another persistence authority.

### 12.1 Current controls and grants

Permissions, cancellation, cumulative budgets, and other live controls reflect the current journal state. An old context checkpoint cannot restore an old permission mode or replenish spent budget.

~~~ts
type Grant = {
  id: GrantId;
  permits_ref: ObjectRef;
  scope: { type: "session" } | { type: "attempt"; attempt_id: AttemptId };
  granted_by: ActorRef;
  defined_by: EventRef;
};
~~~

A grant scoped to an attempt ends when that attempt closes, including by unwind (8.3). A rewind inside the attempt neither restores nor removes it.

A cancellation request is the control event `control.cancellation_requested`. The envelope's actor says who asked. The payload may name a target. Without one, the request covers the session's current work.

~~~ts
type CancellationRequested = {
  target?:
    | { type: "attempt"; attempt_id: AttemptId }
    | { type: "invocation"; invocation_id: InvocationId };
  reason_ref?: ObjectRef;
};
~~~

The event records a request and nothing more. What actually stopped is recorded by the invocation and operation events that follow (12.2, 13.3).

Messages carrying new user requirements need explicit handling. A model may have already seen a user correction inside a region that was later removed. "Previously shown" does not establish that the correction is no longer relevant. Such messages are entries anchored to the session (4.6): they are carried across every fold, rewind, unwind, and new epoch until a disposition is recorded.

Dispositions are decided under the session's approval mode (section 7). Whatever the mode, the initial policy should be conservative about recording them. More selective relevance and retention is a later policy improvement, not a reason to omit the underlying message or its disposition record. This mechanism need not infer a perfect normalized requirements database. It needs a way to preserve original updates, mark explicit dispositions, and prevent context manipulation from silently discarding them.

### 12.2 Operations survive context changes

~~~ts
type OperationRecord = {
  id: OperationId;
  session_id: SessionId;
  origin_attempt_id?: AttemptId;
  origin_invocation_id?: InvocationId;
  anchor: "session" | AttemptId;    // Whose closure must settle this operation.
  request_ref: ObjectRef;
  state: OperationState;            // Derived from operation events.
  result_ref?: ObjectRef;
};

type OperationDisposition = {
  operation_id: OperationId;
  disposition: "retained" | "awaited" | "cancellation_requested" | "transferred";
  new_owner?: AttemptId | SessionId;
};

type OperationState =
  | "requested" | "running" | "cancellation_requested"   // Outstanding.
  | "unknown"                                             // Outstanding. The outcome is not known.
  | "completed" | "failed" | "cancelled"                  // Settled. Final.
  | "transferred";                                        // Handed to another session. See below.
~~~

**Operation events.** An operation's state is derived from its events, so the events must be able to express every state.

| Event | Payload | State afterward |
| --- | --- | --- |
| `operation.requested` | The operation record | `requested` |
| `operation.started` | `operation_id` | `running` |
| `operation.completed` | `operation_id`, `result_ref?` | `completed` |
| `operation.failed` | `operation_id`, `result_ref?` holding the error | `failed` |
| `operation.cancellation_requested` | `operation_id` | `cancellation_requested` |
| `operation.cancelled` | `operation_id`, `result_ref?` | `cancelled` |
| `operation.outcome_unknown` | `operation_id`, `reason_ref?` | `unknown` |
| `operation.transferred` | An `OperationDisposition` | Unchanged. The anchor moves |

- A settled state is final. A second settling event for the same operation is an error.
- A cancellation request for a settled operation changes nothing. A result that arrives after a cancellation request settles the operation as whatever the result says.
- `unknown` is recorded when the harness cannot tell what happened, for example when it finds an operation in flight after a crash. The operation stays outstanding until reconciliation records one of the three settling events.

**Checked native results.** A native tool's terminal result object records the operation, the exact tool label, mode, package revision and bound success contract. These details belong to the existing `result_ref` or the `reason_ref` of an unknown outcome. Older and unstructured results need no native fields. The operation events above still determine settlement. Track what the host observed about execution separately from its certainty about effects. A refused call never started. A process can fail, return a bad value or stop responding after it has written a file. No such outcome authorizes another attempt.

The host validates a successful value before choosing its presentation. It retains that value inline or as a verified complete object in the same project store (3.7). A retention limit, redaction or unavailable object must be reported as such. A prefix cannot stand for the checked value. Source version and scan completeness when known describe the operation independently of retention and omissions in the model view. The frozen request (13.1) preserves the exact presentation. The operation remains the source of evidence across folds. Reading it requires authorization and never rereads the source or executes the call again.

The host applies its secret policy (3.6) before storing any value. A missing or corrupt evidence object leaves its operation receipt intact. If even the receipt or settlement cannot be committed, preserve the last committed state. Recovery cannot infer completion or a safe retry from a missing result.

A checked native result can record its presentation separately from its evidence. The presentation names the selected view and revision when applicable, the byte and baseline token limits, the host's count of selected and omitted records and any fallback. These counts certify only the host's selection. The result's content holds the actual text. Historical inspection requires permission for that operation in its session. It can select a different view compatible with the original result contract and cannot alter that operation, its original presentation or any frozen invocation.

**Anchoring.** Every operation is anchored to an attempt or to the session. The anchor defaults to the attempt that started the operation and can be set higher: a build started inside a discovery attempt may belong to the strategy or the task above it. Closing an attempt requires a disposition only for the operations anchored to it, and attempts below the anchor can close freely while the operation runs. So an operation may outlive the attempt that started it exactly when it is anchored above that attempt.

Closing a scope is separate from stopping its operations. A closure records, for each outstanding operation anchored to the attempt, whether it is retained, awaited, cancellation-requested, or transferred to another owner. Retaining or transferring an operation moves its anchor.

**Transfer to another session.** `new_owner` can name another session, which a handoff to a new session needs (10.4). No transaction spans two sessions (3.7), so each side records its own event.

- The session that gives the operation up records `operation.transferred`. Its record of the operation enters the state `transferred`. The operation is no longer outstanding there, and no closure in that session has to settle it.
- The receiving session records `operation.adopted`, caused by the transfer, with the operation record and an anchor of its own: itself or one of its attempts. From then on the operation's events are recorded in the receiving session.

A `new_owner` that names the current session is not a transfer to another session. It moves the anchor to the session level. Transfer between sessions is deferred with the handoff to a new session (18.2).

Outstanding operations are an input to the decision to finish or continue (section 7). A notice about an operation that arrives while a descendant of its anchor is on top is an entry anchored to the same attempt (4.6).

A late result is recorded against the original operation. It does not reopen its original attempt or append itself to whatever scope now happens to be active. The scheduler can deliver a compact relevant notification into current context.

Requesting cancellation is not proof of cancellation. An unknown external-effect outcome is also different from a known failure. Scope retry does not establish that repeating a side-effecting call is safe; operation-specific reconciliation and idempotency remain necessary.

The MVP may disallow scope closure while required synchronous work remains unresolved, while permitting explicitly detached work. The data model should still distinguish the lifecycles.

### 12.3 Incoming communications

Keep these three facts separate:

1. The message was durably received.
2. The message appeared in a particular invocation input.
3. The message was answered, incorporated, superseded, or explicitly dismissed.

A single `delivered` boolean cannot represent them.

Presentation is derived, not recorded a second time. There is no `message.presented` event. A message was presented when a prepared invocation's input lists it in `included_source_refs` (13.1), and whether the model then received that input is the invocation's own record (13.3). A separate event would state the same fact twice, and the two could disagree.

A received message can identify a target session, optional target attempt, originating event, and an `in_reply_to` message. The target attempt is routing context; its closure is not grounds to erase the message.

When a pending message is selected for the model, commit its entry before starting the next invocation. Session-level notices are entries anchored to the session, not a separately rendered overlay. The invocation record identifies exactly what was included.

## 13. Model input snapshots and lowering

### 13.1 Working context is not a complete API request

The exact request also depends on the preamble, model settings, rendering decisions, and provider protocol.

~~~ts
type WireDialect = "messages" | "responses" | "chat_completions" | "gemini";

type InvocationInput = {
  invocation_id: InvocationId;
  context_revision_id: RevisionId;
  epoch_id: EpochId;
  preamble_ref: ObjectRef;

  observed_through_seq: number;
  included_source_refs: SourceRef[];
  control_revision_ref: EventRef;

  adapter_id: string;
  adapter_version: string;
  wire_dialect?: WireDialect;       // The format the adapter lowered the request in.
  model_config_ref: ObjectRef;      // Model, effort, limits, and other request parameters.

  request_ref: ObjectRef;
  source_map_ref?: ObjectRef;
  omitted_bound_content: EntryRef[];          // 4.5
  cache_marks?: EntryRef[];                   // Where cache breakpoints were placed.
  reported_transformations_ref?: ObjectRef;   // Anything the provider reports dropping or altering.
};
~~~

The frontier says which events were available to the preparation step. It does not claim that every earlier event was selected. The included-source list and frozen request establish the exact content prepared for dispatch.

An adapter ID names an adapter instance, not the wire format it speaks. Several adapters share a format: Claude is served over Messages directly and through Bedrock and Vertex AI, and Azure OpenAI and Open Responses servers speak Responses. The wire dialect is the format the adapter declared for the invocation's model when the input was prepared. Its values are a closed set, one per format:

- `messages`: Anthropic Messages.
- `responses`: OpenAI Responses.
- `chat_completions`: OpenAI-compatible Chat Completions.
- `gemini`: Google Gemini `GenerateContent`.

The format decides some conversation rules: whether a trace can be lowered as native blocks (9.3, 13.2) and when a protocol group is complete (4.4). Work that applies those rules to an earlier invocation, such as rendering a scope result for it or estimating what a cut bills again, takes them from the recorded dialect, never from the adapter ID. An input recorded without a dialect uses the fallback: the adapter ID `openai` means `responses`, and any other ID means `messages`. This was the harness's rule before inputs recorded their dialect.

Store the semantic request body and its content dependencies, not authentication credentials or incidental transport secrets. Preserve opaque native blocks where required. Record outputs against the invocation input that generated them, even if the current head changes before the output is accepted.

Separate invocation events record dispatch intent, any observed dispatch attempt, and acknowledgments or responses. A prepared request is not evidence that a model received it; an attempted dispatch may also have an unknown acceptance outcome. Persist intent before initiating the network operation and retain uncertainty after a crash instead of claiming that transmission or acceptance is known.

When dispatch is confirmed, the promise is exact knowledge of the request the harness sent, not access to a provider's private computation or hidden model state.

### 13.2 Lowering contract

Conceptually:

~~~text
request = lower(
  preamble(epoch),
  materialize(context_revision),
  model_configuration,
  adapter_version
)
~~~

The adapter:

- Removes host-only structural markers.
- Expands the selected projection of each result entry.
- Omits provider-bound content from copies and from other epochs, and records what it omitted (4.5).
- Maps capability entries to the provider's mechanism (11.1).
- Preserves content source, roles, and native protocol data.
- Validates tool-call/result groups and other provider constraints.
- Places system and tool definitions and cache marks. The resume points of open attempts are natural places for cache marks, since folds cut back to them.
- Records truncation or other material input transformations.
- Produces a source map from output blocks to context entries and source records.

Never silently truncate source context in a way that the stored request fails to reveal. When a valid request cannot be produced, return a preparation failure rather than manufacture a misleading history. A context that is over budget is a preparation failure of this kind, and is handled as in section 10.

**What a result entry lowers to** depends on how its scope was entered. When the model entered the scope through a tool call, the result is the natural tool result for that call. A scope that the harness or the user opened has no such call, and its result needs a role chosen by policy. The entry records enough (attempt, goal authority, outcome) for the adapter to decide. A proposal that arrived as inline markup (section 7) has no call to answer, so its result is placed the same way.

**A scope entered through a tool call** needs that call answered in every request sent while the scope is open, not only after it closes. A provider rejects a request in which a tool call has no result. Two entries take the role in turn.

- While the attempt is open, the **opening acknowledgment** answers the call. It is an ordinary content entry, the first of the attempt's region, placed directly after the opening marker. It lowers as the tool result for the entering call, and it carries the attempt's handle (4.4) and the goal brief (6.1).
- When the attempt closes, the acknowledgment leaves with the rest of the region, and the result entry answers the same call.

~~~text
While open:    ..., call(enter), open(A), ack(A), work(A)
After finish:  ..., call(enter), result(A)
After retry:   ..., call(enter), open(A'), ack(A'), work(A')
~~~

The call sits before the opening marker, on the retained side of the resume point (4.7). A finish, an unwind, or a retry removes one answer and adds the other in the same transition, so the call has exactly one result on every live path. This is the case 4.4 describes, in which a cut falls inside a protocol group and the added entries complete it.

Two rules keep the round whole. If the response that entered the scope made other tool calls, their results are recorded before the opening marker, so they stay on the retained side. And one response can enter at most one scope: a second entering call in the same response gets an error result and opens nothing.

**Traces** are lowered as native tool-call blocks (9.3). The adapter may cache a rendered-text form and use it where a native block would not be valid input.

Lowered output can be cached by all relevant inputs, not just the context revision ID. A changed adapter can produce a different request from the same working context.

### 13.3 Two honest "agent views"

- **Current agent preview:** What a new request would contain under a coherent snapshot of the selected head and the epoch's preamble. Return the head ID and `as_of_seq`; this is a preview and may change as inputs arrive.
- **Invocation input:** The frozen request prepared for an invocation, with its observed dispatch status. A response establishes the input used for that inference; a request prepared but never dispatched remains labeled as such.

An archived invocation must not be displayed by rerendering its old context under today's adapter and labeling that output as what the model saw. A fresh rendering can be offered separately.

## 14. Concurrency without a concurrent scope stack

### 14.1 Initial execution constraint

Use one selected context head and at most one active model invocation per session. Serialize that session's context transitions through one coordinator.

External events can still arrive while a model or tool is running. Multiple child sessions can execute independently later. This keeps the initial scope stack comprehensible while preserving an asynchronous world around it.

### 14.2 Cross-session relationships

A child agent is another ordinary session. Record its creation cause and communication links rather than treating its entire transcript as a nested region of the parent sequence. A detached attempt (6.3) and a handoff successor (10.4) are both sessions related in this way.

For communication:

1. Sender commits `message.sent` with a stable message ID.
2. Receiver commits `message.received` referencing that ID and originating event.
3. Receiver deduplicates repeated transport delivery.
4. Receipt, inclusion in input, and disposition remain separate.

A durable outbox can later support crash-safe transport. The model need not require a global event sequence, distributed transaction, or globally synchronized timestamps.

Scope containment, causal origin, routing, and wall-clock timing are separate relationships. This resembles the distinction OpenTelemetry makes between parent relationships, links, and timestamps, but the canonical harness journal should not be replaced by a potentially incomplete telemetry trace. [4]

### 14.3 Expected-head checks are necessary but insufficient

Consider:

1. Invocation I begins with head R17 and event frontier 200.
2. A user correction arrives at event 201.
3. A child result arrives at event 202.
4. Neither is inserted into the context yet; the head remains R17.
5. I proposes a rewind based on R17.

The expected-head comparison succeeds. It cannot prove that I considered the correction or result.

On accepting model output:

- Preserve the output and its original input provenance.
- Validate the expected head.
- Examine relevant current controls and unhandled incoming events.
- Accept, defer, or request fresh evaluation as appropriate.
- Commit the context transition atomically.
- Carry pending relevant inputs into subsequent preparation.

Incoming-event application and transition acceptance must share one serialized session decision boundary, or an equivalent transaction must validate the examined controls and inbox state. Record the frontier and control revision validated by the accepted transition. Events ordered after that boundary remain pending; they are not treated as handled merely because the transition committed.

Do not reject merely because an unrelated telemetry event arrived. A control revision and explicit inbox dispositions let the handler distinguish consequential changes.

Before dispatching external effects, revalidate current controls and record the authorization decision against them. An in-flight model response received after cancellation is still historical evidence, but it does not authorize executing its proposed actions. A cancellation ordered after dispatch authorization may require cancellation or reconciliation of an already-started effect; local serialization cannot undo remote work.

## 15. Worked lifecycle examples

### 15.1 Collapse and unwinding

Let P be a useful parent path with the root task attempt already open. Let A1 attempt the strategy "use installed tools," and D1 search for suitable tools.

| Revision | Annotated sequence | Active stack | Transition |
| --- | --- | --- | --- |
| R0 | P | task | Starting point |
| R1 | P, open(A1), a | task, A1 | Enter strategy; do preliminary work |
| R2 | P, open(A1), a, open(D1), d | task, A1, D1 | Enter discovery; investigate |
| R3 | P, open(A1), a, result(D1) | task, A1 | Discovery finishes |
| R4 | P, open(A1), a, result(D1), w | task, A1 | Try the discovered route |
| R5 | P, result(A1) | task | Strategy ends or is abandoned |

Lowercase symbols denote potentially many content entries. Every row abbreviates several possible append revisions.

R3 replaces R2 but retains the path up to D1's resume point:

~~~text
R3.previous_head = R2
R3.basis = last entry of a
R3.added = [result(D1)]
~~~

R5 replaces R4 while retaining P:

~~~text
R5.previous_head = R4
R5.basis = last entry of P
R5.added = [result(A1)]
~~~

Suppose instead that D1 discovers at R2 that the strategy itself is unsuitable. It raises a signal:

~~~text
signal.kind = goal_infeasible
signal.raised_by = D1
signal.payload = "no installed tool covers this; the strategy cannot work"

resolution.considered = [ A1: direct parent, no hint,
                          task: hints goal_infeasible, chosen ]
resolution.verdict = unwind_to task

R5x.previous_head = R2
R5x.basis = last entry of P             (A1's resume point)
R5x.added = [result(A1, outcome carrying the signal)] + carry

unwind steps = [ D1: closed as unwound, operations settled,
                 A1: closed as unwound, grants and loads released ]
~~~

Task's scope carries a hint for `goal_infeasible`, so the default resolver prefers it to the direct parent. The transition closes D1 and A1 together. The receiver, task, remains open, and its useful path P survives. R3 and R4 are then an alternative illustrative history, not events asserted to have occurred on the unwind path.

### 15.2 Retry at the same position

From a current R5 with no intervening parent work:

~~~text
R6.previous_head = R5
R6.basis = last entry of P
R6.added = [open(A2), lesson(A1), initial_work(A2)]
A2.scope_id = A1.scope_id
A2.retry_of = A1
~~~

Finishing A2 later produces `P, result(A2)`. A1's result, full trace, and notes remain in the journal and indexes. The live parent context does not accumulate every failed attempt's return.

A different strategy can instead use a new scope identity. Reuse of a scope ID should indicate the same intended purpose, not merely proximity in the UI.

### 15.3 Rewind within an open attempt

Suppose a checkpoint inside A2 precedes a bad investigation:

~~~text
before: P, open(A2), useful_work, bad_work
after:  P, open(A2), useful_work, lesson_about_bad_work
~~~

A2 remains the same open attempt. The transition records the removed source head and the selected checkpoint. The abandoned material remains queryable.

If the harness or model wants to classify this as a new attempt at the scope's whole purpose, use retry instead. Pruning a local line of investigation need not inflate the attempt count.

### 15.4 Revising a goal in place

A2's goal was "make the importer handle the new file format." Partway through, it finds that the format is already handled and the real fault is in validation.

~~~text
before: P, open(A2), work
after:  P, open(A2), work, succeed(A2, A3), revised_goal

Scope(A3).revises = Scope(A2)
A2 closes as superseded
derived stack: task, A3
~~~

Nothing is cut, so the work that led to the discovery stays in view and no cache or reasoning is lost. Finishing A3 later produces `P, result(A3)`. A2 is the top attempt, so the succession can happen in place. It is a proposal decided under the session's approval mode, like any other.

### 15.5 Folding a stumble

Inside A3, a call fails because it addressed the wrong host, and the corrected call succeeds.

~~~text
before: P, open(A3), w, call_1 (fails), call_2 (succeeds)
after:  P, open(A3), w, result(F)

F is a retroactive attempt covering call_1 through call_2.
F's trace projection:
  selected_entries = [call_2 and its result]
  stated_facts     = ["this repository is on the enterprise host"]
  elided           = { entries: 2, failed_operations: 1 }

basis   = last entry of w
trigger = corrected_call
~~~

The lowered result shows the call that worked (as a copy, without its bound reasoning), the stated fact, and a note that one failed attempt was elided. Done immediately after call_2, the fold bills only those few entries again.

### 15.6 Rebuilding under a live attempt

A long session reaches hard pressure while A3 is open. The relief policy chooses a selective new epoch.

~~~text
Epoch 1:  u1, result(X), u2, result(Y), open(A3), a, result(B), b
Epoch 2:  u1', result(X)@headline, u2', result(Y)', rules', open(A3), a', result(B)', b'
~~~

A prime marks a copy. `result(X)@headline` shows a coarser rung of X's outcome. `rules'` is guidance hoisted from inside earlier scopes. The derivation records each of these.

A3 is the same attempt. Its resume point is now `rules'`, so finishing it yields `u1', result(X)@headline, u2', result(Y)', rules', result(A3)`. No bound reasoning from epoch 1 is replayed, and the first invocation in epoch 2 bills the whole request.

Had the policy chosen a handoff instead, epoch 2 would read `u1', u2', handoff, open(A4), handoff(A3)`. A4 is a new attempt of A3's scope that `continues` it. The user messages `u1'` and `u2'` are carried because they are anchored to the session and have no disposition yet.

### 15.7 Historical inspection versus continuation

R2 can always be inspected as an immutable context. Its D1 opening marker describes that historical structure even after D1 closes.

Selecting R2 in a client is a read operation. It does not mark D1 live, restart tools, or change permissions. A later implementation that continues from R2 must create fresh attempt identities and explicitly specify runtime and workspace behavior.

## 16. Client projections and queries

| View | Backing data | Meaning |
| --- | --- | --- |
| Event history | Session events ordered by seq | What the harness observed and committed |
| Transcript | Message, output, and operation events | What was said and done, whether or not it is still in context |
| Current working context | Materialized selected revision | Selected content plus structural markers |
| Current agent preview | Preamble plus current context, lowered | Prospective model request |
| Invocation input | Frozen request, source map, and dispatch status | Prepared input, with evidence of whether it was sent or answered |
| Scope / attempt tree | Parent-attempt links, relations, and lifecycle events | Containment, succession, and each try's disposition |
| Decisions | Proposals, verdicts, signals, and resolutions | Who asked for each change and who decided |
| Transition history | Context transitions with previous-head and basis links | Folds, unwinds, retries, rewinds, rebuilds |
| Effective configuration | Configuration and control events | What settings were in force at a given point, and where each came from |
| Archive search | Direct notes, content, artifact, and operation indexes | Relevant work regardless of current visibility |

Suggested read interfaces:

~~~ts
events.read(session, { after_seq, through_seq })
session.read(session, { as_of_seq })
transcript.read(session, { after_seq, through_seq })
context.read(revision, { view: "structured" })
context.preview(session, { adapter })
invocation.read(id, { view: "input" | "output" })
scopes.read(session, { as_of_seq })
scope.read(scope_id, { include_attempts: true })
attempt.read(attempt_id, { view: "outcome" | "projections" | "notes" | "events" })
archive.search({ query, within_attempt?, fields? })
~~~

These are examples of query boundaries, not a final endpoint naming scheme.

Historical queries use an explicit event frontier or a particular immutable object ID. Do not combine an old context with today's scope status and present that combination as the state at the old time. A client can intentionally show current annotations over a historical view, provided it labels them.

Use shared IDs and source maps so a user can click from a displayed message to its event, from an outcome to its original attempt, or from a retry to the retained checkpoint.

A scope's timestamp interval is only an initial filter for its archive. It can contain unrelated inbound messages, and relevant operation results may arrive after the scope closes. Attribution, source references, operation IDs, and child links define useful retrieval.

### 16.1 Storage and indexing

A small initial deployment can use the layout in 3.7, with:

- In each session's database, a transactional append-only event table with a unique `seq`.
- An immutable object store per project.
- Projection tables for epochs, revisions, entries, scopes, attempts, outcomes, projections, notes, operations, and invocations.
- Full-text search over directly indexed content and notes, per session, with a project-wide index in the catalog if cross-session search needs it.
- Cached flattened sequences and lowering outputs.

No graph database is required. The relationships fit ordinary IDs, indexed columns, and join tables.

Update local projections in the same transaction as their defining event when practical. Event sourcing does not require exposing eventual consistency to the local client. A full-text or heavier background index can carry its own `indexed_through_seq` watermark.

A reducer snapshot should include its session frontier and reducer/schema version. Rebuild it by applying recorded facts. Such snapshots accelerate reconstruction; they do not replace the canonical events. [1]

### 16.2 Cheap switching

Switching client views should query or select existing projections, not invoke a model or replay execution.

Cache materialized revisions and exact request objects. A client can lazily fetch large artifacts and expanded trace regions. Stable entry IDs make diffs and selection retention straightforward.

Provider prompt-cache residency is a separate concern from these storage caches. The model permits prefix reuse, but a saved checkpoint does not guarantee a provider cache hit.

### 16.3 Retention and discard

A session is *expired* when it has not been used for a retention window, 30 days by default. An expired session is *discardable* only when no session that is not discardable references it.

References are the recorded links: a successor to its predecessors, a parent to its child sessions and a child to its parent, and any entry or outcome that cites another session's events or objects. The rule is transitive, so a chain of handoffs is kept for as long as its newest member is in use.

In practice this may amount to keeping everything, which is an acceptable place to start. The catalog (3.7) holds the link index that the rule needs. A content object is discardable when no retained session or store references it.

A promoted learned rule (11.3) should copy the evidence it needs at promotion, so that the rule store does not keep whole sessions alive.

## 17. Supporting experiments

The purpose of this layer, for now, is to make it cheap to try different ways of using scopes and to tell which of them work. Three provisions.

**Policy identity.**

~~~ts
type PolicySet = {
  scope_regime: PolicyId;          // 6.4
  approval: PolicyId;              // Modes and reviewers, per kind of decision. Section 7.
  signal_resolution: PolicyId;     // 8.3
  projection: PolicyId;            // Which rung at closure; trace rules. Section 9.
  relief: PolicyId;                // 10.2
  capability: PolicyId;            // Section 11.
};
~~~

A session records its policy set by event, and every verdict, resolution, and relief transition records the policy that produced it. A policy is code or prompt text outside the data model. Its ID includes a version.

**Costs on transitions.** Each cut-and-extend or rebuild records the estimated tokens billed again and the bound content no longer replayed.

**Measurements derivable from the journal.**

| Measure | Definition | Indicates |
| --- | --- | --- |
| Fold miss | After a fold, the model reads that attempt's archive, or repeats an operation equivalent to one inside it | The rung shown was too coarse |
| Re-exploration | An operation repeats a dead end that a stated fact described, or that a rewind removed | Facts not stated, or not heeded |
| Push-back rate | Rejected proposals per accepted proposal, by kind | How well contracts fit; how strict the reviewer is |
| Unwind depth | Attempts closed per signal; share of signals resolved as resume | Whether the nesting matches how the work breaks down |
| Relief cost | Tokens billed again and reasoning dropped, per relief | What a relief policy spends |
| Trivial scopes | Attempts whose body was a handful of entries | Scopes pushed out of obligation |

Comparing policies on the same task means running it again. That is re-execution (8.7), not reconstruction: the two runs are separate sessions with their own journals.

## 18. Invariants and initial scope

### 18.1 Invariants

1. All session state derives from the journal. Ambient inputs enter only as recorded snapshots.
2. Accepted session events have one local commit order; timestamps are not the ordering key.
3. Recorded content, entries, and context revisions are immutable.
4. Within an epoch the preamble is fixed, and every transition either extends the current path or cuts back to a legal ancestor and extends.
5. Every transition records its actual preceding head and its retained basis.
6. Reconstructing any projection performs no external effects or new inference.
7. Every selected entry has an identifiable source or host structural origin. Every copy and every rebuilt entry lists what it derives from.
8. Provider-bound content is replayed only from its original entry in its original epoch.
9. No anchored entry leaves the live context while its anchor is open without a carried copy or a recorded disposition.
10. The stack derived from the live path, after applying successions, equals the open attempts in order.
11. A closed attempt is never reopened under its old ID. A goal is never changed; it is replaced.
12. Attempt closure commits together with the removal or supersession of its marker. Fresh markers and opened attempts correspond exactly. A new epoch emits markers for exactly the live stack.
13. Every lifecycle change has a recorded proposal and verdict.
14. Cuts and assembled requests satisfy the relevant provider protocol.
15. A model output remains attached to the input that produced it; a merely prepared request is not labeled as received by a model.
16. Context changes do not rewind controls, grants, accumulated costs, messages, operations, or the workspace.
17. Message receipt, presentation, and handling are separate facts.
18. Closing an attempt records a disposition for each outstanding operation anchored to it. An operation outlives the attempt that started it only when it is anchored above that attempt.
19. Retry provenance does not authorize an unspecified cut or a repeated external effect.
20. A trace projection selects only entries that occurred, and reports what it elided.
21. Notes and artifacts remain directly discoverable after ancestors collapse.
22. Late results retain their original provenance and do not reactivate old context automatically.
23. A session is discarded only when it is expired and no retained session references it.

### 18.2 MVP defaults

Implement:

- One journal per session in a per-project layout (3.7), with configuration and controls applied by events and a pure reducer.
- One epoch per session to begin with; the entry tree; extend and cut-and-extend transitions.
- Retention classes and carry validation, with messages from outside the model loop anchored to the session, and anchoring to attempts.
- Enter, finish, raise with the default resolver, succeed in place, retry, rewind, and fold, with attempt handles issued at open and cuts offered on request (4.4).
- Separate scope and attempt identities, with immutable goals.
- Proposals and verdicts, with the manual and accept-all approval modes.
- Outcomes with an optional narrative and structured part; result and headline rungs where supplied; a trace rung for folds.
- Exact invocation input capture and one provider adapter, including the bound-content rule.
- Pressure measurement and tiers.
- Session controls, incoming-message records, and operation records with anchors and closure dispositions.
- The policy set and transition costs recorded.
- Basic archive search and the client views in section 16.
- As a first experiment, a harness-initiated scope for a failed check (11.4).

Design now, implement next:

- New epochs, in both the selective and the handoff style (10.3).
- Capability loads through the provider's native mechanism. Start with the index, and manuals as content.
- Workspace references and drift notices (8.7).
- The auto approval mode, for proposals, dispositions, and signal resolution.

Defer:

- Arbitrary middle-of-context rewriting and context merges.
- Multiple simultaneous model writers to one session.
- Continuation from arbitrary closed historical attempts.
- Transactional rollback of workspace or external systems.
- Handoff to a new session (10.4).
- Detached execution of attempts, and hoisting.
- Promotion of learned rules across sessions, and learned tools.
- A comprehensive ontology for reusable knowledge.
- Mandatory coupling to Monty, Starlark, or any other script interpreter.
- A sophisticated distributed scheduler.

Reserve globally unambiguous IDs and cross-session causal references now. They are inexpensive design choices that avoid making future subagents and handoffs fit a strictly nested call stack.

### 18.3 Open questions

Section 0 lists the questions that now have answers. What remains falls into two groups.

To be settled by experiment:

- When should work be pruned in place, and when should it be handed to a new attempt? The finishing decision now has its inputs (section 7). The policy is unknown.
- Do handles on demand work in practice, and is the offered set of cuts the right size (4.4)?
- Do calls retained in a trace stay valid input after their tool's load has left the context (11.1)?
- How short can the default goal brief be before attempts drift from their goals (6.1)?
- What should the auto approval mode accept on its own, and what should it escalate (section 7)?
- Which operations should be anchored above the attempt that starts them by default (12.2)?

To watch during development. Each of these is adopted as a starting point with a fallback:

- **Storage layout (3.7).** Whether per-session files stay simple once sessions link to each other. Signs of trouble are queries that must open many session files, a catalog that is slow to rebuild or drifts from the journals, and link resolution that needs special cases. The fallback is one database per project.
- **Top-only succession (8.4).** How often a goal lower in the stack needs revising while its descendants are still open. If that is common, the rule is too strict and should be revised.
- **Attempt anchoring (4.6, 12.2).** Whether it earns its cost. It is in from the first version, and it can be dropped if it proves of little value or too expensive.
- **Workspace size limit (8.7).** Whether 10 MB is the right default. Other harnesses range from a 2 MiB cap on untracked files to no cap at all. [10]

The proposed representation makes those choices recordable without embedding one answer into the persistence format.

## 19. Rust realization notes

These are suggestions for the first implementation, not part of the data model.

- **A model crate with no I/O.** It holds the types, the reducer (`apply(&mut SessionState, &SessionEvent) -> Result<(), ApplyError>`), and the transition validator. Storage, adapters, and scheduling depend on it, never the reverse.
- **Distinct ID types.** Newtypes over a sortable unique ID, so that an `AttemptId` cannot be passed where a `ScopeId` is expected.
- **Events as a closed enum** for known kinds, with a raw fallback variant so that a journal written by a newer version can still be read and preserved.
- **Cuts only the validator can construct.** A `LegalCut` type with a private constructor means no code path can cut at an unchecked position.
- **Persistent vectors for materialized contexts,** giving cheap cuts and appends with shared structure.
- **One embedded database file per session, and one catalog per project** (3.7). Projections are updated in the same transaction as their event, and content objects are addressed by digest.
- **Workspace references by invoking Git** with a separate object directory and a temporary index, which avoids linking a Git implementation in the first version.
- **The invariants in 18.1 as property tests.** Generate random sequences of operations, apply them, and check every invariant after each step. Most of them are directly checkable on the session state and the entry tree.

## References

These sources support the implementation precedents and protocol constraints cited above. The specific scope and context schema is the proposed design in this document.

1. Microsoft Azure Architecture Center, [Event Sourcing pattern](https://learn.microsoft.com/en-us/azure/architecture/patterns/event-sourcing): authoritative event streams, projections, and reconstructible snapshots.
2. Anthropic, [Handle tool calls](https://platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls): native tool-use/result identity and ordering requirements.
3. LangChain, [Use time-travel](https://docs.langchain.com/oss/python/langgraph/use-time-travel): preserved history, checkpoint forks, and reexecution semantics.
4. OpenTelemetry, [Traces Data Model](https://opentelemetry.io/docs/specs/otel/trace/data-model/): parent relationships, cross-trace links, timing, and asynchronous causal relationships.
5. Anthropic, [Preserved thinking: prefix checks](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks): which edits to earlier turns invalidate later reasoning blocks, and what a failed check does.
6. Anthropic, [Prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching) and [Tool search tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool): prefix order of tools, system, and messages; adding tool definitions without changing the cached prefix. Mid-conversation tool changes are the beta `inline-tools-2026-09-15`.
7. Temporal, [Continue-As-New](https://docs.temporal.io/workflow-execution/continue-as-new): closing an execution and starting a successor with a fresh history and a link back.
8. Apple, [Technical Note TN2298: Using Unwind Segues](https://developer.apple.com/library/content/technotes/tn2298/_index.html): searching up a hierarchy for a willing destination, then unwinding to it.
9. Sun et al., [Scaling Long-Horizon LLM Agent via Context-Folding](https://arxiv.org/abs/2510.11967): folding a sub-trajectory into a summary on return.
10. Workspace snapshots in other harnesses: Claude Code, [Checkpointing](https://code.claude.com/docs/en/checkpointing) (per-file snapshots of files its edit tools touched); Cline, [Checkpoints](https://docs.cline.bot/core-workflows/checkpoints) (a shadow repository, committed after each tool use); Gemini CLI, [Checkpointing](https://geminicli.com/docs/cli/checkpointing) (a shadow repository, snapshotted before a file-changing tool runs); OpenCode, [Snapshots](https://opencode.ai/docs/snapshots/) (a separate object database, with ignore rules and a size cap on untracked files); Codex, [ghost commits](https://docs.rs/codex-utils-git/0.63.0/src/codex_git/ghost_commits.rs.html) (a temporary index and an unreferenced commit in the project's own repository).
