//! Compare the cacheable portion of successive Messages requests with reported usage (#244).
//!
//! Inputs are the actual lowered bodies. Reports contain positions and counts,
//! so they can be shared without including prompt text or tool arguments.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use verona_catalog::anthropic;
use verona_model::id::ObjectRef;
use verona_provider::{event::Usage, request::CacheTtl};
use verona_types::{BilledTokens, ReasoningEffort, time::Timestamp};

/// Parse a configured Messages cache lifetime.
#[must_use]
pub fn ttl(value: &str) -> Option<CacheTtl> {
    match value {
        "5m" => Some(CacheTtl::Default),
        "1h" => Some(CacheTtl::Extended),
        _ => None,
    }
}

/// One comparison from a successful Messages invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheReport {
    /// Last compatible cached position the current request could reuse.
    pub expected_through: Option<String>,
    /// First differing prefix block compared with the preceding request for this model.
    pub first_difference: Option<String>,
    /// Input tokens read from a cached prefix, if the provider reported them.
    pub read_tokens: Option<BilledTokens>,
    /// Input tokens written to a new entry, if reported.
    pub creation_tokens: Option<BilledTokens>,
    /// Classification based on the available measurements.
    pub status: CacheStatus,
    /// Consecutive zero-read responses with an apparently reusable prefix.
    pub consecutive_misses: u32,
    /// At least two consecutive responses missed despite a reusable prefix.
    pub possible_silent_invalidator: bool,
}

/// What the request and provider counters establish about the prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheStatus {
    /// The provider reported reading cache tokens.
    Hit,
    /// The current request did not ask for caching.
    Unmarked,
    /// The provider did not report a cache read count.
    Unreported,
    /// No earlier cache entry can be identified for this request.
    NoKnownPrefix,
    /// A previously cached prefix changed before its marked position.
    PrefixChanged,
    /// A previously recorded and still live prefix appears reusable, but no read was reported.
    ExpectedMiss,
}

#[derive(Debug)]
struct Block {
    pointer: String,
    digest: ObjectRef,
    position: usize,
    lifetime: Option<Duration>,
    eligible: bool,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    expires: Timestamp,
    lifetime: Duration,
}

#[derive(Debug, Default)]
struct Previous {
    blocks: Vec<Block>,
    // Only entries from the preceding observation with positive cache evidence.
    live_until: BTreeMap<usize, Entry>,
    settings: Settings,
    consecutive_misses: u32,
}

/// In-session comparisons, isolated per provider configuration and model.
#[derive(Debug, Default)]
pub struct CacheHistory {
    models: BTreeMap<(String, String), Previous>,
}

impl CacheHistory {
    /// Observe one successfully answered Messages request in dispatch order.
    /// `namespace` identifies the configured transport, including its cache-relevant headers.
    /// `at` is when the request was sent. Entries that expired by then cannot
    /// explain a later miss.
    pub fn observe(
        &mut self,
        namespace: &str,
        body: &Value,
        usage: &Usage,
        at: Timestamp,
    ) -> CacheReport {
        let previous = self
            .models
            .entry((
                namespace.to_owned(),
                body["model"].as_str().unwrap_or_default().to_owned(),
            ))
            .or_default();
        let blocks = blocks(body);
        let settings = Settings::read(body);
        let (common, first_difference) = previous.common(&blocks, &settings);
        let marks = blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.lifetime.is_some())
            .collect::<Vec<_>>();
        let live = |i: &usize| {
            previous
                .live_until
                .get(i)
                .is_some_and(|expires| at < expires.expires)
        };
        let expected = previous
            .live_until
            .keys()
            .copied()
            .filter(|i| *i < common && live(i))
            .filter(|i| {
                marks
                    .iter()
                    .any(|(j, b)| *j >= *i && b.position.saturating_sub(blocks[*i].position) < 20)
            })
            .max();
        let changed_cache = previous.live_until.keys().any(|i| *i >= common && live(i))
            && first_difference.is_some();
        let status = match usage.cache_read_tokens {
            Some(n) if n > BilledTokens::ZERO => CacheStatus::Hit,
            _ if marks.is_empty() => CacheStatus::Unmarked,
            None => CacheStatus::Unreported,
            Some(_) if expected.is_some() => CacheStatus::ExpectedMiss,
            Some(_) if changed_cache => CacheStatus::PrefixChanged,
            Some(_) => CacheStatus::NoKnownPrefix,
        };
        let consecutive_misses = if status == CacheStatus::ExpectedMiss {
            previous.consecutive_misses.saturating_add(1)
        } else {
            0
        };
        let report = CacheReport {
            expected_through: expected.map(|i| blocks[i].pointer.clone()),
            first_difference,
            read_tokens: usage.cache_read_tokens,
            creation_tokens: usage.cache_write_tokens,
            status,
            consecutive_misses,
            possible_silent_invalidator: consecutive_misses >= 2,
        };
        let mut entries: BTreeMap<_, _> = previous
            .live_until
            .iter()
            .filter(|(i, _)| **i < common && live(i))
            .map(|(i, at)| (*i, *at))
            .collect();
        // Counters cover the entire request. Treat marked positions as candidates,
        // without attributing a token count to any individual breakpoint.
        if status == CacheStatus::Hit
            && let Some(entry) = expected.and_then(|i| entries.get_mut(&i))
        {
            entry.expires = at.saturating_add(entry.lifetime);
        }
        // A first hit (or one after local expiry) may have read a cache
        // populated outside this history. The actual endpoint is unknown;
        // keep the current marks as candidates until they expire.
        if usage
            .cache_write_tokens
            .is_some_and(|n| n > BilledTokens::ZERO)
            || (status == CacheStatus::Hit && expected.is_none())
        {
            for (i, b) in marks {
                if let Some(lifetime) = b.lifetime {
                    entries.insert(
                        i,
                        Entry {
                            expires: at.saturating_add(lifetime),
                            lifetime,
                        },
                    );
                }
            }
        }
        *previous = Previous {
            blocks,
            settings,
            live_until: entries,
            consecutive_misses,
        };
        report
    }
}

/// Cache keys include provider-generated content that is absent from the visible blocks.
#[derive(Debug, Default)]
struct Settings {
    fast: bool,
    citations: bool,
    images: bool,
    tool_choice: Value,
    thinking: Value,
    effort: Value,
}

impl Settings {
    fn read(body: &Value) -> Self {
        fn media(block: &Value, settings: &mut Settings) {
            match block["type"].as_str() {
                Some("image") => settings.images = true,
                Some("document") if block["citations"]["enabled"] == true => {
                    settings.citations = true;
                }
                Some("tool_result") => {
                    for child in block["content"].as_array().into_iter().flatten() {
                        media(child, settings);
                    }
                }
                _ => (),
            }
        }
        let choice = &body["tool_choice"];
        // An unset effort is the model's default, so naming the default
        // changes nothing.
        let default_effort = anthropic::default_effort(body["model"].as_str().unwrap_or_default())
            .map(ReasoningEffort::as_str);
        let effort = body["output_config"]["effort"].as_str().or(default_effort);
        let mut thinking = body["thinking"].clone();
        if let Some(settings) = thinking.as_object_mut() {
            settings.remove("display");
        }
        let mut settings = Self {
            fast: body["speed"] == "fast",
            tool_choice: if choice.is_null() || *choice == serde_json::json!({"type":"auto"}) {
                Value::Null
            } else {
                choice.clone()
            },
            thinking,
            effort: serde_json::json!(effort),
            ..Self::default()
        };
        for msg in body["messages"].as_array().into_iter().flatten() {
            for block in msg["content"].as_array().into_iter().flatten() {
                media(block, &mut settings);
            }
        }
        settings
    }
}

impl Previous {
    fn common(&self, blocks: &[Block], settings: &Settings) -> (usize, Option<String>) {
        let mut common = blocks
            .iter()
            .zip(&self.blocks)
            .take_while(|(a, b)| a.digest == b.digest)
            .count();
        let mut difference = self
            .blocks
            .get(common)
            .map(|old| blocks.get(common).unwrap_or(old).pointer.clone());
        let old = &self.settings;
        // Thinking/effort may render ahead of tools on some models. We only
        // predict reuse when no such setting could have changed the prefix.
        for (changed, first, pointer) in [
            (old.thinking != settings.thinking, "", "/thinking"),
            (old.effort != settings.effort, "", "/output_config/effort"),
            (old.fast != settings.fast, "/system", "/speed"),
            (old.citations != settings.citations, "/system", "/messages"),
            (
                old.tool_choice != settings.tool_choice,
                "/messages",
                "/tool_choice",
            ),
            (old.images != settings.images, "/messages", "/messages"),
        ] {
            if !changed {
                continue;
            }
            let index = self.blocks.iter().position(|b| {
                b.pointer.starts_with(first)
                    || (first == "/system" && b.pointer.starts_with("/messages"))
            });
            if let Some(i) = index
                && i <= common
            {
                common = i;
                difference = Some(pointer.to_owned());
            }
        }
        (common, difference)
    }
}

fn lifetime(control: &Value) -> Option<Duration> {
    if control["type"] != "ephemeral" {
        return None;
    }
    match control.get("ttl").and_then(Value::as_str) {
        None | Some("5m") => Some(Duration::from_secs(300)),
        Some("1h") => Some(Duration::from_secs(3_600)),
        _ => None,
    }
}

fn blocks(body: &Value) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut position = 0;
    let mut previous_group = None;
    let mut append = |pointer: String, kind: &str, value: &Value, group: Option<(usize, bool)>| {
        if group.is_none() || previous_group != group {
            position += 1;
        }
        previous_group = group;
        let ttl = value.get("cache_control").and_then(lifetime);
        let bytes = if let Some(object) = value.as_object() {
            let fields: BTreeMap<_, _> = object
                .iter()
                .filter(|(k, _)| k.as_str() != "cache_control")
                .collect();
            serde_json::to_vec(&(kind, fields))
        } else {
            serde_json::to_vec(&(kind, value))
        };
        #[expect(
            clippy::expect_used,
            reason = "a JSON value, or a string-keyed map of them, always serializes"
        )]
        let digest = ObjectRef::of(&bytes.expect("JSON value is serializable"));
        let eligible = kind == "tools"
            || value.as_str().is_some_and(|v| !v.is_empty())
            || match value.get("type").and_then(Value::as_str) {
                Some("text") => value["text"].as_str().is_some_and(|s| !s.is_empty()),
                Some("image" | "document" | "tool_use" | "tool_result" | "server_tool_use") => true,
                _ => false,
            };
        blocks.push(Block {
            pointer,
            digest,
            position,
            lifetime: ttl,
            eligible,
        });
    };
    for field in ["tools", "system"] {
        if let Some(items) = body[field].as_array() {
            for (i, v) in items.iter().enumerate() {
                append(format!("/{field}/{i}"), field, v, None);
            }
        } else if body[field].is_string() {
            append(format!("/{field}"), field, &body[field], None);
        }
    }
    if let Some(messages) = body["messages"].as_array() {
        for (i, m) in messages.iter().enumerate() {
            let role = m["role"].as_str().unwrap_or_default();
            if let Some(content) = m["content"].as_array() {
                for (j, v) in content.iter().enumerate() {
                    let group = match v["type"].as_str() {
                        Some("tool_use") => Some((i, true)),
                        Some("tool_result") => Some((i, false)),
                        _ => None,
                    };
                    append(format!("/messages/{i}/content/{j}"), role, v, group);
                }
            } else {
                append(format!("/messages/{i}/content"), role, &m["content"], None);
            }
        }
    }
    if let Some(ttl) = lifetime(&body["cache_control"])
        && let Some(last) = blocks.iter_mut().rev().find(|b| b.eligible)
    {
        last.lifetime.get_or_insert(ttl);
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn ms(millis: i64) -> Timestamp {
        Timestamp::from_millis(millis)
    }

    fn usage(read: Option<u64>, write: Option<u64>) -> Usage {
        Usage {
            cache_read_tokens: read.map(BilledTokens::new),
            cache_write_tokens: write.map(BilledTokens::new),
            ..Usage::default()
        }
    }

    fn body(text: &str, ttl: &str) -> Value {
        json!({"model":"claude-test","system":[{"type":"text","text":text,"cache_control":{"type":"ephemeral","ttl":ttl}}],"messages":[{"role":"user","content":[{"type":"text","text":"question"}]}]})
    }

    #[test]
    fn changed_prefix_hit_repeated_misses_and_absent_reports_are_distinct() {
        let mut history = CacheHistory::default();
        let first = body("before", "5m");
        let second = body("after", "5m");
        assert_eq!(
            history
                .observe("p", &first, &usage(Some(0), Some(5500)), ms(0))
                .status,
            CacheStatus::NoKnownPrefix
        );
        let changed = history.observe("p", &second, &usage(Some(0), Some(5600)), ms(1));
        assert_eq!(changed.first_difference.as_deref(), Some("/system/0"));
        assert_eq!(changed.status, CacheStatus::PrefixChanged);
        assert_eq!(changed.expected_through, None);
        let miss = history.observe("p", &second, &usage(Some(0), Some(5600)), ms(2));
        assert_eq!(miss.status, CacheStatus::ExpectedMiss);
        assert_eq!(miss.expected_through.as_deref(), Some("/system/0"));
        assert!(!miss.possible_silent_invalidator);
        assert!(
            history
                .observe("p", &second, &usage(Some(0), Some(5600)), ms(3))
                .possible_silent_invalidator
        );
        let hit = history.observe("p", &second, &usage(Some(5595), Some(5)), ms(4));
        assert_eq!(hit.status, CacheStatus::Hit);
        assert_eq!(hit.consecutive_misses, 0);
        assert_eq!(
            history
                .observe("p", &second, &usage(None, None), ms(5))
                .status,
            CacheStatus::Unreported
        );
        assert_eq!(
            history
                .observe("different", &second, &usage(Some(0), Some(5600)), ms(6))
                .status,
            CacheStatus::NoKnownPrefix
        );
    }

    #[test]
    fn read_only_hits_establish_or_renew_evidence_after_local_expiry() {
        let mut history = CacheHistory::default();
        let body = body("externally cached", "5m");
        for at in [0, 300_000] {
            let hit = history.observe("p", &body, &usage(Some(4096), Some(0)), ms(at));
            assert_eq!(hit.status, CacheStatus::Hit);
            assert_eq!(hit.expected_through, None);
            let first = history.observe("p", &body, &usage(Some(0), Some(0)), ms(at + 1));
            assert_eq!(first.expected_through.as_deref(), Some("/system/0"));
            assert_eq!(first.consecutive_misses, 1);
            assert!(
                history
                    .observe("p", &body, &usage(Some(0), Some(0)), ms(at + 2))
                    .possible_silent_invalidator
            );
        }
    }

    #[test]
    fn lifetimes_hold_before_the_epoch_and_saturate_at_the_end_of_time() {
        for start in [ms(-400_000), ms(i64::MAX - 1_000)] {
            let mut history = CacheHistory::default();
            let body = body("edge", "5m");
            history.observe("p", &body, &usage(Some(0), Some(4096)), start);
            let later = start.saturating_add(Duration::from_millis(500));
            let next = history.observe("p", &body, &usage(Some(0), Some(0)), later);
            assert_eq!(next.status, CacheStatus::ExpectedMiss, "{start:?}");
        }
    }

    #[test]
    fn a_short_uncached_request_does_not_establish_a_known_entry() {
        let mut history = CacheHistory::default();
        let body = body("tiny", "5m");
        for at in 0..4 {
            let report = history.observe("p", &body, &usage(Some(0), Some(0)), ms(at));
            assert_eq!(report.expected_through, None);
            assert_eq!(report.status, CacheStatus::NoKnownPrefix);
        }
    }

    #[test]
    fn explicit_default_effort_and_summary_display_preserve_the_cached_prefix() {
        let mut history = CacheHistory::default();
        let mut body = body("static", "1h");
        body["model"] = serde_json::json!("claude-opus-5-5");
        body["thinking"] = serde_json::json!({"type":"adaptive","display":"omitted"});
        history.observe("p", &body, &usage(Some(0), Some(4096)), ms(0));
        body["thinking"]["display"] = serde_json::json!("summarized");
        body["output_config"] = serde_json::json!({"effort":"medium"});
        let next = history.observe("p", &body, &usage(Some(4096), Some(0)), ms(1));
        assert_eq!(next.expected_through.as_deref(), Some("/system/0"));
        assert_eq!(next.first_difference, None);
    }

    #[test]
    fn tool_choice_only_invalidates_message_prefixes() {
        let mut history = CacheHistory::default();
        let mut initial = body("static", "1h");
        initial["cache_control"] = serde_json::json!({"type":"ephemeral"});
        history.observe("p", &initial, &usage(Some(0), Some(4500)), ms(1));
        initial["tool_choice"] = serde_json::json!({"type":"any"});
        let report = history.observe("p", &initial, &usage(Some(4200), Some(200)), ms(2));
        assert_eq!(report.first_difference.as_deref(), Some("/tool_choice"));
        assert_eq!(report.expected_through.as_deref(), Some("/system/0"));
    }

    #[test]
    fn automatic_breakpoint_walks_back_and_a_hit_refreshes_the_previous_entry() {
        let mut initial = serde_json::json!({"model":"claude-test","cache_control":{"type":"ephemeral"},
            "messages":[{"role":"user","content":"stable"},{"role":"assistant","content":[{"type":"thinking","thinking":"private"},{"type":"text","text":""}]}]});
        let mut history = CacheHistory::default();
        history.observe("p", &initial, &usage(Some(0), Some(4096)), ms(0));
        initial["messages"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"role":"user","content":"new"}));
        let hit = history.observe("p", &initial, &usage(Some(4096), Some(0)), ms(290_000));
        assert_eq!(hit.expected_through.as_deref(), Some("/messages/0/content"));
        let later = history.observe("p", &initial, &usage(Some(0), Some(0)), ms(500_000));
        assert_eq!(later.expected_through, hit.expected_through);
    }

    #[test]
    fn lookback_counts_twenty_positions_including_the_breakpoint_and_groups_parallel_calls() {
        for (count, expect) in [(18, true), (19, false)] {
            let initial = serde_json::json!({"model":"claude-test","cache_control":{"type":"ephemeral"},
                "messages":[{"role":"user","content":"start"}]});
            let mut history = CacheHistory::default();
            history.observe("p", &initial, &usage(Some(0), Some(4096)), ms(0));
            let mut growing = initial;
            let mut parallel = (0..40).map(|n| serde_json::json!({"type":"tool_use","id":n.to_string(),"name":"count","input":{}})).collect::<Vec<_>>();
            parallel.extend((0..count).map(|_| serde_json::json!({"type":"text","text":"next"})));
            growing["messages"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"role":"assistant","content":parallel}));
            let report = history.observe("p", &growing, &usage(Some(0), Some(4096)), ms(1));
            assert_eq!(report.expected_through.is_some(), expect);
        }
    }

    proptest! {
        #[test]
        fn expiry_and_positive_reads_do_not_invent_a_miss(
            source in "[a-z]{1,50}", delta in 0i64..4_000_000, extended in any::<bool>(), read in 0u64..4
        ) {
            let lifetime=if extended {3_600_000} else {300_000};
            let original=body(&source,if extended {"1h"} else {"5m"});
            let mut history=CacheHistory::default();
            history.observe("p",&original,&usage(Some(0),Some(4096)), ms(0));
            let next=history.observe("p",&original,&usage(Some(read),Some(0)), ms(delta));
            prop_assert_eq!(next.expected_through.is_some(),delta<lifetime);
            prop_assert_eq!(next.status,if read>0 {CacheStatus::Hit} else if delta<lifetime {CacheStatus::ExpectedMiss} else {CacheStatus::NoKnownPrefix});
        }
    }
}
