//! Owned by #99: Cache breakpoint placement.
//!
//! Provider prompt caches match on a prefix: a change near the front bills
//! everything after it again (spec section 4.6). This module decides where
//! the cache breakpoints of one [`CanonicalRequest`] go, so that the cached
//! prefix survives from turn to turn and moves predictably when a cut
//! changes the sequence.
//!
//! The request is seen as a list of *elements*: the preamble as one element
//! (it is fixed for an epoch, so any change in it is a change at the front),
//! then each item of the sequence. [`place`] compares that list with the
//! [`CachePlan`] of the previous turn and places up to the provider's limit
//! of [`CacheMark`]s, in this order of priority:
//!
//! 1. The end of the preamble.
//! 2. The last stable item, which writes the prefix the next turn reads.
//! 3. The furthest earlier mark still inside the unchanged prefix, which is
//!    where this turn reads from.
//! 4. After a cut, the last element before the cut. The prefix changes at
//!    the cut point, so this is the furthest point that can still be read.
//! 5. Stable structural boundaries the caller names, such as the resume
//!    points of open attempts, since folds cut back to them (spec 13.2).
//!    Boundaries that already carried a mark come first.
//! 6. Other earlier marks still inside the unchanged prefix, earliest first.
//!
//! Marks in groups 5 and 6 are kept earliest first, so when the budget runs
//! out it is the newest marks that give way and the earlier ones stay put.
//! A mark past the point where the sequence changed is never kept.
//!
//! The plan also reports the prefix it expects the provider to read from its
//! cache, and the prefix it asks the provider to write, so that accounting
//! can compare them with the usage the provider reports.
//!
//! ```
//! use verona_content::item::{Item, Role};
//! use verona_context::cache::{CachePolicy, Placement};
//! use verona_provider::request::{CanonicalRequest, RequestItem, SystemBlock};
//!
//! let mut request = CanonicalRequest::new("claude-opus-5-5");
//! request.preamble.system.push(SystemBlock::new("sys", "You are terse."));
//! request.items.push(RequestItem::new("e1", Item::text(Role::User, "Hi.")));
//!
//! let first = Placement::new(&request).place(&CachePolicy::limited(4));
//! first.apply(&mut request);
//! assert!(request.preamble.system[0].cache_breakpoint.is_some());
//! assert!(request.items[0].cache_breakpoint.is_some());
//!
//! // Next turn: two more items. The previous tail is now read from.
//! request.items.push(RequestItem::new("e2", Item::text(Role::Assistant, "Hello.")));
//! request.items.push(RequestItem::new("e3", Item::text(Role::User, "Bye.")));
//! let second = Placement::new(&request)
//!     .with_previous(&first)
//!     .place(&CachePolicy::limited(4));
//! assert_eq!(second.expected_read().items, 1);
//! assert_eq!(second.written().items, 3);
//! ```

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use verona_provider::adapter::Capabilities;
use verona_provider::request::{
    CacheBreakpoint, CacheTtl, CanonicalRequest, Preamble, RequestItem, RequestSourceRef,
};

/// How many breakpoints to place, and how long they should live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CachePolicy {
    /// The most breakpoints one request may carry. `None` means no limit.
    pub max_breakpoints: Option<usize>,
    /// The lifetime every placed breakpoint asks for.
    pub ttl: CacheTtl,
}

impl CachePolicy {
    /// A policy that places at most `max` breakpoints, with the provider's
    /// default lifetime.
    #[must_use]
    pub fn limited(max: usize) -> Self {
        Self {
            max_breakpoints: Some(max),
            ttl: CacheTtl::Default,
        }
    }

    /// A policy with no limit on the number of breakpoints.
    #[must_use]
    pub fn unlimited() -> Self {
        Self::default()
    }

    /// The policy a model's capabilities allow: no breakpoints when prompt
    /// caching has no effect, otherwise up to the model's limit.
    #[must_use]
    pub fn from_capabilities(capabilities: &Capabilities) -> Self {
        let max_breakpoints = if capabilities.prompt_caching {
            capabilities
                .max_cache_breakpoints
                .map(|max| usize::try_from(max).unwrap_or(usize::MAX))
        } else {
            Some(0)
        };
        Self {
            max_breakpoints,
            ttl: CacheTtl::Default,
        }
    }

    /// This policy with every breakpoint asking for `ttl`.
    #[must_use]
    pub fn with_ttl(mut self, ttl: CacheTtl) -> Self {
        self.ttl = ttl;
        self
    }
}

/// Where a mark sits in a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "at", content = "index", rename_all = "snake_case")]
pub enum MarkPosition {
    /// After the preamble: on the last system block, or on the last tool
    /// definition when there are no system blocks.
    Preamble,
    /// After the item at this index of the sequence.
    Item(usize),
}

/// Why a mark was placed. The order of the variants is not a priority; see
/// the [module documentation](self) for that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkReason {
    /// The end of the preamble.
    Preamble,
    /// The last stable item: this request writes the prefix up to here.
    Tail,
    /// The furthest earlier mark inside the unchanged prefix: this request
    /// reads from here.
    Read,
    /// The last element before the point where the sequence changed.
    Cut,
    /// A structural boundary the caller named.
    Boundary,
    /// An earlier mark kept where it was.
    Kept,
}

/// One placed breakpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CacheMark {
    /// Where it sits.
    pub position: MarkPosition,
    /// The source of the element that carries it.
    pub source: RequestSourceRef,
    /// Why it was placed.
    pub reason: MarkReason,
}

/// A prefix of a request: the preamble, if included, and the first `items`
/// items of the sequence.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CachedPrefix {
    /// Whether the prefix includes the preamble.
    pub preamble: bool,
    /// How many items of the sequence it includes.
    pub items: usize,
    /// The source of the last element it includes, if any.
    pub through: Option<RequestSourceRef>,
}

impl CachedPrefix {
    /// Whether the prefix is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.preamble && self.items == 0
    }
}

/// What one element of a request looked like, compared across turns.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ElementPrint {
    /// Where the element came from.
    pub source: RequestSourceRef,
    /// A stable hash of the element's content, ignoring any breakpoint.
    pub fingerprint: u64,
}

/// The placement for one request, kept so the next turn can be compared
/// with it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CachePlan {
    has_preamble: bool,
    prints: Vec<ElementPrint>,
    marks: Vec<CacheMark>,
    ttl: CacheTtl,
    divergence: Option<MarkPosition>,
    expected_read: CachedPrefix,
    written: CachedPrefix,
}

impl CachePlan {
    /// The placed marks, in request order.
    #[must_use]
    pub fn marks(&self) -> &[CacheMark] {
        &self.marks
    }

    /// The sources of the elements that carry a mark, in request order:
    /// the invocation input's `cache_marks` (spec 13.1).
    #[must_use]
    pub fn cache_marks(&self) -> Vec<RequestSourceRef> {
        self.marks.iter().map(|mark| mark.source.clone()).collect()
    }

    /// The first element that differs from the previous turn's request,
    /// when something the previous request contained changed or went away.
    /// `None` when there was no previous plan or this request only extends
    /// it.
    #[must_use]
    pub fn divergence(&self) -> Option<MarkPosition> {
        self.divergence
    }

    /// The prefix this request should read from the provider's cache: up to
    /// the furthest mark of the previous turn that the change left intact.
    /// Empty on the first turn, after a change in the preamble, or when
    /// caching is off.
    #[must_use]
    pub fn expected_read(&self) -> &CachedPrefix {
        &self.expected_read
    }

    /// The prefix this request asks the provider to cache: up to its last
    /// mark.
    #[must_use]
    pub fn written(&self) -> &CachedPrefix {
        &self.written
    }

    /// The element prints of the request this plan was made for.
    #[must_use]
    pub fn prints(&self) -> &[ElementPrint] {
        &self.prints
    }

    /// Set the breakpoints of `request` to this plan: a breakpoint on every
    /// marked element and none elsewhere. `request` should be the request
    /// the plan was placed for; a mark that no longer fits it is skipped.
    pub fn apply(&self, request: &mut CanonicalRequest) {
        clear_breakpoints(request);
        let breakpoint = Some(CacheBreakpoint { ttl: self.ttl });
        for mark in &self.marks {
            match mark.position {
                MarkPosition::Preamble => {
                    if let Some(block) = request.preamble.system.last_mut() {
                        block.cache_breakpoint = breakpoint;
                    } else if let Some(tool) = request.preamble.tools.last_mut() {
                        tool.cache_breakpoint = breakpoint;
                    }
                }
                MarkPosition::Item(index) => {
                    if let Some(item) = request.items.get_mut(index) {
                        item.cache_breakpoint = breakpoint;
                    }
                }
            }
        }
    }
}

/// The inputs to one placement.
#[derive(Debug, Clone, Copy)]
pub struct Placement<'a> {
    request: &'a CanonicalRequest,
    previous: Option<&'a CachePlan>,
    boundaries: &'a [RequestSourceRef],
    volatile_tail: usize,
}

impl<'a> Placement<'a> {
    /// A placement for `request`, with no previous turn, no boundaries, and
    /// every item stable.
    #[must_use]
    pub fn new(request: &'a CanonicalRequest) -> Self {
        Self {
            request,
            previous: None,
            boundaries: &[],
            volatile_tail: 0,
        }
    }

    /// Compare with the plan of the previous turn.
    #[must_use]
    pub fn with_previous(mut self, previous: &'a CachePlan) -> Self {
        self.previous = Some(previous);
        self
    }

    /// Stable structural boundaries, by item source: places a later cut is
    /// likely to fall right after, such as the resume points of open
    /// attempts. Sources not in the request are ignored.
    #[must_use]
    pub fn with_boundaries(mut self, boundaries: &'a [RequestSourceRef]) -> Self {
        self.boundaries = boundaries;
        self
    }

    /// The last `count` items change from turn to turn, such as a notice
    /// that is replaced each time, so no mark goes on or after them.
    #[must_use]
    pub fn with_volatile_tail(mut self, count: usize) -> Self {
        self.volatile_tail = count;
        self
    }

    /// Place the marks under `policy`. See the [module
    /// documentation](self) for the order of priority.
    #[must_use]
    pub fn place(&self, policy: &CachePolicy) -> CachePlan {
        let request = self.request;
        let has_preamble =
            !request.preamble.system.is_empty() || !request.preamble.tools.is_empty();
        let offset = usize::from(has_preamble);
        let prints = element_prints(request, has_preamble);

        let elements = Elements {
            has_preamble,
            prints: &prints,
        };

        let (common, divergence, surviving) = compare(self.previous, &prints);

        let limit = policy.max_breakpoints.unwrap_or(usize::MAX);
        let stable_items = request.items.len().saturating_sub(self.volatile_tail);
        let stable_end = offset + stable_items;

        let mut chosen: Vec<(usize, MarkReason)> = Vec::new();
        let mut taken = BTreeSet::new();
        let mut take = |element: usize, reason: MarkReason, chosen: &mut Vec<_>| {
            if chosen.len() < limit && element < stable_end && taken.insert(element) {
                chosen.push((element, reason));
            }
        };

        // 1. The end of the preamble.
        if has_preamble {
            take(0, MarkReason::Preamble, &mut chosen);
        }
        // 2. The last stable item.
        if stable_items > 0 {
            take(stable_end - 1, MarkReason::Tail, &mut chosen);
        }
        // 3. Where this request reads from.
        let read_from = surviving.iter().map(|(element, _)| *element).max();
        if let Some(element) = read_from {
            take(element, MarkReason::Read, &mut chosen);
        }
        // 4. The last element before a cut.
        if let Some(element) = divergence.map(|_| common).and_then(|c| c.checked_sub(1)) {
            take(element, MarkReason::Cut, &mut chosen);
        }
        // 5. Structural boundaries, already-marked ones first, earliest first.
        let mut boundaries: Vec<usize> = self
            .boundaries
            .iter()
            .filter_map(|source| request.items.iter().position(|item| &item.source == source))
            .map(|index| index + offset)
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        let was_marked = |element: &usize| surviving.iter().any(|(e, _)| e == element);
        for &element in boundaries.iter().filter(|e| was_marked(e)) {
            take(element, MarkReason::Boundary, &mut chosen);
        }
        for &element in boundaries.iter().filter(|e| !was_marked(e)) {
            take(element, MarkReason::Boundary, &mut chosen);
        }
        // 6. Other earlier marks, earliest first.
        let mut kept: Vec<usize> = surviving.iter().map(|(element, _)| *element).collect();
        kept.sort_unstable();
        for element in kept {
            take(element, MarkReason::Kept, &mut chosen);
        }

        chosen.sort_unstable_by_key(|(element, _)| *element);
        let marks = chosen
            .into_iter()
            .map(|(element, reason)| CacheMark {
                position: elements.position_of(element),
                source: prints[element].source.clone(),
                reason,
            })
            .collect::<Vec<_>>();

        // Only a mark this request carries can be read through, and only
        // where the previous request wrote: the furthest selected mark that
        // the previous plan also marked.
        let expected_read = marks
            .iter()
            .map(|mark| elements.element_of(mark.position))
            .filter(|element| surviving.iter().any(|(e, _)| e == element))
            .max()
            .map_or_default(|element| elements.prefix_through(element));
        let written = marks
            .last()
            .map_or_default(|mark| elements.prefix_through(elements.element_of(mark.position)));

        CachePlan {
            has_preamble,
            prints,
            marks,
            ttl: policy.ttl,
            divergence,
            expected_read,
            written,
        }
    }
}

/// Place the marks for `request` under `policy`, comparing with `previous`.
/// A shorthand for [`Placement`] with no boundaries and no volatile tail.
#[must_use]
pub fn place(
    request: &CanonicalRequest,
    previous: Option<&CachePlan>,
    policy: &CachePolicy,
) -> CachePlan {
    let placement = Placement::new(request);
    match previous {
        Some(previous) => placement.with_previous(previous).place(policy),
        None => placement.place(policy),
    }
}

impl CachePlan {
    fn position_of(&self, element: usize) -> MarkPosition {
        Elements {
            has_preamble: self.has_preamble,
            prints: &self.prints,
        }
        .position_of(element)
    }

    fn element_of(&self, position: MarkPosition) -> usize {
        Elements {
            has_preamble: self.has_preamble,
            prints: &self.prints,
        }
        .element_of(position)
    }
}

/// How far `prints` matches the previous request: the length of the common
/// prefix in elements, where the previous request first changed (if it did),
/// and the earlier marks inside the common prefix, by element index.
fn compare(
    previous: Option<&CachePlan>,
    prints: &[ElementPrint],
) -> (usize, Option<MarkPosition>, Vec<(usize, MarkReason)>) {
    let Some(previous) = previous else {
        return (0, None, Vec::new());
    };
    let common = previous
        .prints
        .iter()
        .zip(prints)
        .take_while(|(old, new)| old == new)
        .count();
    let divergence = (common < previous.prints.len()).then(|| previous.position_of(common));
    let surviving = previous
        .marks
        .iter()
        .map(|mark| (previous.element_of(mark.position), mark.reason))
        .filter(|(element, _)| *element < common)
        .collect();
    (common, divergence, surviving)
}

/// Maps between element indexes and positions in a request.
struct Elements<'a> {
    has_preamble: bool,
    prints: &'a [ElementPrint],
}

impl Elements<'_> {
    fn position_of(&self, element: usize) -> MarkPosition {
        match (self.has_preamble, element) {
            (true, 0) => MarkPosition::Preamble,
            (true, n) => MarkPosition::Item(n - 1),
            (false, n) => MarkPosition::Item(n),
        }
    }

    fn element_of(&self, position: MarkPosition) -> usize {
        match position {
            MarkPosition::Preamble => 0,
            MarkPosition::Item(index) => index + usize::from(self.has_preamble),
        }
    }

    fn prefix_through(&self, element: usize) -> CachedPrefix {
        let offset = usize::from(self.has_preamble);
        CachedPrefix {
            preamble: self.has_preamble,
            items: (element + 1).saturating_sub(offset),
            through: self.prints.get(element).map(|print| print.source.clone()),
        }
    }
}

fn clear_breakpoints(request: &mut CanonicalRequest) {
    for block in &mut request.preamble.system {
        block.cache_breakpoint = None;
    }
    for tool in &mut request.preamble.tools {
        tool.cache_breakpoint = None;
    }
    for item in &mut request.items {
        item.cache_breakpoint = None;
    }
}

fn element_prints(request: &CanonicalRequest, has_preamble: bool) -> Vec<ElementPrint> {
    let mut prints = Vec::with_capacity(request.items.len() + 1);
    if has_preamble {
        let mut preamble: Preamble = request.preamble.clone();
        for block in &mut preamble.system {
            block.cache_breakpoint = None;
        }
        for tool in &mut preamble.tools {
            tool.cache_breakpoint = None;
        }
        let source = preamble
            .system
            .last()
            .map(|block| block.source.clone())
            .or_else(|| preamble.tools.last().map(|tool| tool.source.clone()))
            .unwrap_or_else(|| RequestSourceRef::new(""));
        prints.push(ElementPrint {
            source,
            fingerprint: fingerprint(&preamble),
        });
    }
    for item in &request.items {
        let unmarked = RequestItem {
            cache_breakpoint: None,
            ..item.clone()
        };
        prints.push(ElementPrint {
            source: item.source.clone(),
            fingerprint: fingerprint(&unmarked),
        });
    }
    prints
}

/// FNV-1a over the element's JSON form: stable across runs and builds, so a
/// stored plan can be compared with a later request.
fn fingerprint(value: &impl Serialize) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    bytes.iter().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

#[cfg(test)]
mod tests {
    use verona_content::item::{Item, Role};
    use verona_provider::request::{SystemBlock, ToolDefinition};

    use super::*;

    fn request(items: &[&str]) -> CanonicalRequest {
        let mut request = CanonicalRequest::new("claude-opus-5-5");
        request.preamble.tools.push(ToolDefinition::function(
            "tool",
            "read",
            "Read a file.",
            serde_json::json!({}),
        ));
        request
            .preamble
            .system
            .push(SystemBlock::new("sys", "Be terse."));
        for (n, source) in items.iter().enumerate() {
            let role = if n % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            request.items.push(RequestItem::new(
                *source,
                Item::text(role, format!("text of {source}")),
            ));
        }
        request
    }

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("e{i}")).collect()
    }

    fn request_of(names: &[String]) -> CanonicalRequest {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        request(&refs)
    }

    fn sources(plan: &CachePlan) -> Vec<String> {
        plan.cache_marks()
            .iter()
            .map(|s| s.as_str().to_owned())
            .collect()
    }

    #[test]
    fn first_turn_marks_preamble_and_tail() {
        let plan = place(&request(&["a", "b", "c"]), None, &CachePolicy::limited(4));
        assert_eq!(sources(&plan), ["sys", "c"]);
        assert_eq!(plan.marks()[0].reason, MarkReason::Preamble);
        assert_eq!(plan.marks()[1].reason, MarkReason::Tail);
        assert!(plan.expected_read().is_empty());
        assert_eq!(
            plan.written(),
            &CachedPrefix {
                preamble: true,
                items: 3,
                through: Some("c".into()),
            }
        );
        assert_eq!(plan.divergence(), None);
    }

    #[test]
    fn apply_sets_exactly_the_marked_breakpoints() {
        let mut req = request(&["a", "b", "c"]);
        req.items[0].cache_breakpoint = Some(CacheBreakpoint::default());
        let plan = place(
            &req,
            None,
            &CachePolicy::limited(4).with_ttl(CacheTtl::Extended),
        );
        plan.apply(&mut req);
        let extended = Some(CacheBreakpoint {
            ttl: CacheTtl::Extended,
        });
        assert_eq!(req.preamble.system[0].cache_breakpoint, extended);
        assert_eq!(req.preamble.tools[0].cache_breakpoint, None);
        assert_eq!(req.items[0].cache_breakpoint, None);
        assert_eq!(req.items[1].cache_breakpoint, None);
        assert_eq!(req.items[2].cache_breakpoint, extended);
    }

    #[test]
    fn preamble_without_system_blocks_marks_the_last_tool() {
        let mut req = request(&["a"]);
        req.preamble.system.clear();
        let plan = place(&req, None, &CachePolicy::limited(4));
        assert_eq!(sources(&plan), ["tool", "a"]);
        plan.apply(&mut req);
        assert!(req.preamble.tools[0].cache_breakpoint.is_some());
    }

    #[test]
    fn breakpoints_on_the_request_do_not_change_its_prints() {
        let mut req = request(&["a", "b"]);
        let plan = place(&req, None, &CachePolicy::limited(4));
        plan.apply(&mut req);
        assert_eq!(
            place(&req, None, &CachePolicy::limited(4)).prints(),
            plan.prints()
        );
    }

    #[test]
    fn simulated_turns_keep_earlier_breakpoints_stable() {
        let policy = CachePolicy::limited(4);
        let mut previous: Option<CachePlan> = None;
        for turn in 1..=8 {
            let req = request_of(&names(turn * 2));
            let plan = place(&req, previous.as_ref(), &policy);
            assert!(plan.marks().len() <= 4);
            assert_eq!(plan.divergence(), None);
            if let Some(previous) = &previous {
                // The previous tail is where this turn reads from.
                assert_eq!(plan.expected_read(), previous.written());
                // Every earlier mark except the one read from survives.
                let now = sources(&plan);
                for mark in previous.marks() {
                    if !matches!(mark.reason, MarkReason::Read | MarkReason::Tail) {
                        assert!(
                            now.contains(&mark.source.as_str().to_owned()),
                            "turn {turn} dropped {}",
                            mark.source
                        );
                    }
                }
            }
            // The first item mark ever placed stays put.
            if turn > 2 {
                assert_eq!(sources(&plan)[1], "e1");
            }
            previous = Some(plan);
        }
    }

    #[test]
    fn unlimited_budget_keeps_every_earlier_mark() {
        let policy = CachePolicy::unlimited();
        let mut previous: Option<CachePlan> = None;
        for turn in 1..=5 {
            let plan = place(&request_of(&names(turn)), previous.as_ref(), &policy);
            assert_eq!(plan.marks().len(), turn + 1);
            previous = Some(plan);
        }
    }

    #[test]
    fn caching_off_places_nothing() {
        let capabilities = Capabilities {
            prompt_caching: false,
            max_cache_breakpoints: Some(4),
            ..Capabilities::default()
        };
        let policy = CachePolicy::from_capabilities(&capabilities);
        let first = place(&request(&["a"]), None, &policy);
        let second = place(&request(&["a", "b"]), Some(&first), &policy);
        assert_eq!(second.marks(), []);
        assert!(second.expected_read().is_empty());
        assert!(second.written().is_empty());
    }

    #[test]
    fn capabilities_limit_the_count() {
        let capabilities = Capabilities {
            prompt_caching: true,
            max_cache_breakpoints: Some(2),
            ..Capabilities::default()
        };
        assert_eq!(
            CachePolicy::from_capabilities(&capabilities),
            CachePolicy::limited(2)
        );
    }

    #[test]
    fn after_a_fold_the_new_breakpoint_sits_at_or_before_the_cut() {
        // The model entered scope A with `call`; `ack` and the work follow.
        let resume: Vec<RequestSourceRef> = vec!["call".into()];
        let open = ["u1", "a1", "call", "ack", "w1", "w2", "w3", "w4"];
        let policy = CachePolicy::limited(4);
        let mut previous = Placement::new(&request(&open[..4]))
            .with_boundaries(&resume)
            .place(&policy);
        for end in 5..=open.len() {
            previous = Placement::new(&request(&open[..end]))
                .with_previous(&previous)
                .with_boundaries(&resume)
                .place(&policy);
        }
        assert!(sources(&previous).contains(&"call".to_owned()));

        // Fold A: cut back to the resume point and add the result.
        let folded = request(&["u1", "a1", "call", "result"]);
        let plan = Placement::new(&folded)
            .with_previous(&previous)
            .place(&policy);
        let cut = 2; // "call", the last retained item.
        assert_eq!(plan.divergence(), Some(MarkPosition::Item(cut + 1)));
        let read = plan
            .marks()
            .iter()
            .find(|mark| mark.reason == MarkReason::Read)
            .expect("a mark to read from");
        assert_eq!(read.position, MarkPosition::Item(cut));
        for mark in plan.marks() {
            if mark.reason != MarkReason::Tail {
                assert!(mark.position <= MarkPosition::Item(cut), "{mark:?}");
            }
        }
        assert_eq!(plan.expected_read().items, cut + 1);
        assert_eq!(plan.written().through, Some("result".into()));
    }

    #[test]
    fn a_cut_without_a_boundary_marks_the_last_retained_item() {
        let policy = CachePolicy::limited(4);
        let first = place(&request(&["a", "b", "c", "d", "e"]), None, &policy);
        let cut = place(&request(&["a", "b", "c", "x"]), Some(&first), &policy);
        assert_eq!(cut.divergence(), Some(MarkPosition::Item(3)));
        assert_eq!(sources(&cut), ["sys", "c", "x"]);
        assert_eq!(cut.marks()[1].reason, MarkReason::Cut);
        // The old tail is gone, so nothing is expected from the cache past
        // the preamble.
        assert_eq!(
            cut.expected_read(),
            &CachedPrefix {
                preamble: true,
                items: 0,
                through: Some("sys".into()),
            }
        );
    }

    #[test]
    fn a_changed_item_is_a_cut_even_with_the_same_source() {
        let policy = CachePolicy::limited(4);
        let first = place(&request(&["a", "b", "c"]), None, &policy);
        let mut changed = request(&["a", "b", "c"]);
        changed.items[1] = RequestItem::copy("b", changed.items[1].item.clone());
        let plan = place(&changed, Some(&first), &policy);
        assert_eq!(plan.divergence(), Some(MarkPosition::Item(1)));
        assert_eq!(sources(&plan), ["sys", "a", "c"]);
    }

    #[test]
    fn a_preamble_change_rebills_everything() {
        let policy = CachePolicy::limited(4);
        let first = place(&request(&["a", "b"]), None, &policy);
        let mut rebuilt = request(&["a", "b", "c"]);
        rebuilt.preamble.system[0].text = "Be verbose.".into();
        let plan = place(&rebuilt, Some(&first), &policy);
        assert_eq!(plan.divergence(), Some(MarkPosition::Preamble));
        assert!(plan.expected_read().is_empty());
        assert_eq!(sources(&plan), ["sys", "c"]);
    }

    #[test]
    fn volatile_tail_items_get_no_mark() {
        let plan = Placement::new(&request(&["a", "b", "notice"]))
            .with_volatile_tail(1)
            .place(&CachePolicy::limited(4));
        assert_eq!(sources(&plan), ["sys", "b"]);
    }

    #[test]
    fn boundaries_fill_spare_slots_earliest_first() {
        let boundaries: Vec<RequestSourceRef> = vec!["d".into(), "b".into(), "missing".into()];
        let plan = Placement::new(&request(&["a", "b", "c", "d", "e"]))
            .with_boundaries(&boundaries)
            .place(&CachePolicy::limited(3));
        assert_eq!(sources(&plan), ["sys", "b", "e"]);
        assert_eq!(plan.marks()[1].reason, MarkReason::Boundary);
    }

    #[test]
    fn a_budget_of_one_marks_only_the_preamble() {
        let plan = place(&request(&["a", "b"]), None, &CachePolicy::limited(1));
        assert_eq!(sources(&plan), ["sys"]);
    }

    #[test]
    fn expected_read_stays_within_the_placed_marks() {
        let req = request(&["a", "b", "c"]);
        let first = place(&req, None, &CachePolicy::limited(4));
        let smaller = place(&req, Some(&first), &CachePolicy::limited(1));
        assert_eq!(sources(&smaller), ["sys"]);
        assert_eq!(smaller.expected_read(), smaller.written());
        assert_eq!(smaller.expected_read().items, 0);

        let volatile = Placement::new(&req)
            .with_previous(&first)
            .with_volatile_tail(1)
            .place(&CachePolicy::limited(4));
        assert_eq!(sources(&volatile), ["sys", "b"]);
        assert_eq!(volatile.expected_read().items, 0);
    }

    #[test]
    fn plans_round_trip_through_json() {
        let plan = place(&request(&["a", "b"]), None, &CachePolicy::limited(4));
        let json = serde_json::to_string(&plan).expect("serialize");
        let back: CachePlan = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, plan);
    }
}
