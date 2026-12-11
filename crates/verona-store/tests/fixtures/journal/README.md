# Journal compatibility fixtures

Each JSONL line is a complete event envelope. The tests append these bytes as opaque SQLite journal rows, reopen the project and rebuild its projections. Historical fixtures stay frozen when the typed writer changes.

| File | Writer | Recorded behavior |
| --- | --- | --- |
| `early-v1.jsonl` | [7cc3a4b](https://github.com/plx/verona/commit/7cc3a4b) | The original cancellation event has an empty payload and applies to the current work of the whole session. This revision predates typed session lifecycle events. |
| `lifecycle-v1.jsonl` | [e32af5a](https://github.com/plx/verona/commit/e32af5a) | The session starts, gains a title and records a cancellation targeting one invocation, with its reason. This writer still marked the cancellation event as v1. |
| `forward.jsonl` | Synthetic future input | The continuation includes a known kind at a newer schema version and an unknown kind, with extra envelope and payload data. |

The two historical fixtures were serialized through each listed revision's `JournalEvent<Payload>` writer, using fixed IDs and timestamps. Verona had no published releases when these baselines were added. When a released writer introduces a new event shape, add its journal and expected state here.

Event versions belong to each kind. Typed re-encoding upgrades a known event to that kind's current version. Replaying a journal leaves its stored bytes intact. New writers mark `control.cancellation_requested` as v2 so v1 readers preserve a targeted cancellation as raw. At v1, the upcaster accepts both recorded shapes. Other known kinds retain v1.
