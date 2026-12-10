//! Decision questions and the agent state they are asked about.
//!
//! Owned by #57: Decision model types and backend trait.
//!
//! A [`DecisionQuestion`] is either a choice among described options or a
//! yes/no question, and always carries instructions that a person could
//! answer from the state alone. A [`DecisionState`] is the agent state
//! rendered as titled text sections under a character cap. Truncation is
//! explicit: every section that lost text says how much and from which end.

use std::fmt;

use serde::{Deserialize, Serialize};

/// The label of the affirmative option of a yes/no question.
pub const YES: &str = "yes";

/// The label of the negative option of a yes/no question.
pub const NO: &str = "no";

/// The default cap on a [`DecisionState`], in characters of section text.
///
/// The `JevAgentHarness` paper (arXiv 2610.21412) caps state at about 12,000
/// characters.
pub const DEFAULT_STATE_CHARS: usize = 12_000;

/// A question for a decision model.
///
/// Construct one with [`DecisionQuestion::choice`] or
/// [`DecisionQuestion::yes_no`]. Both validate their input, and so does
/// deserialization, so every value of this type is well formed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawQuestion")]
pub struct DecisionQuestion {
    instructions: String,
    #[serde(flatten)]
    kind: QuestionKind,
}

/// The shape of a [`DecisionQuestion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuestionKind {
    /// Pick one of several described options.
    Choice {
        /// The options, in the order answers report them.
        options: Vec<DecisionOption>,
    },
    /// Answer yes or no. The options are [`YES`] then [`NO`].
    YesNo,
}

/// One option of a choice question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOption {
    /// The short label answers use to name this option.
    pub label: String,
    /// What choosing this option means.
    pub description: String,
}

impl DecisionOption {
    /// Creates an option from a label and a description.
    #[must_use]
    pub fn new(label: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            description: description.into(),
        }
    }
}

/// Why a [`DecisionQuestion`] could not be built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuestionError {
    /// The instructions were empty or only whitespace.
    #[error("a decision question needs instructions")]
    MissingInstructions,
    /// A choice question had fewer than two options.
    #[error("a choice question needs at least two options, got {count}")]
    TooFewOptions {
        /// How many options were given.
        count: usize,
    },
    /// An option label was empty or only whitespace.
    #[error("option {index} has an empty label")]
    EmptyLabel {
        /// The position of the option.
        index: usize,
    },
    /// Two options shared a label.
    #[error("option label {label:?} appears more than once")]
    DuplicateLabel {
        /// The repeated label.
        label: String,
    },
}

impl DecisionQuestion {
    /// Creates a choice question.
    ///
    /// # Errors
    ///
    /// Returns an error if the instructions are blank, if there are fewer
    /// than two options, or if a label is blank or repeated.
    pub fn choice(
        instructions: impl Into<String>,
        options: impl IntoIterator<Item = DecisionOption>,
    ) -> Result<Self, QuestionError> {
        Self::validated(
            instructions.into(),
            QuestionKind::Choice {
                options: options.into_iter().collect(),
            },
        )
    }

    /// Creates a yes/no question.
    ///
    /// # Errors
    ///
    /// Returns an error if the instructions are blank.
    pub fn yes_no(instructions: impl Into<String>) -> Result<Self, QuestionError> {
        Self::validated(instructions.into(), QuestionKind::YesNo)
    }

    fn validated(instructions: String, kind: QuestionKind) -> Result<Self, QuestionError> {
        if instructions.trim().is_empty() {
            return Err(QuestionError::MissingInstructions);
        }
        if let QuestionKind::Choice { options } = &kind {
            if options.len() < 2 {
                return Err(QuestionError::TooFewOptions {
                    count: options.len(),
                });
            }
            for (index, option) in options.iter().enumerate() {
                if option.label.trim().is_empty() {
                    return Err(QuestionError::EmptyLabel { index });
                }
                if options[..index].iter().any(|o| o.label == option.label) {
                    return Err(QuestionError::DuplicateLabel {
                        label: option.label.clone(),
                    });
                }
            }
        }
        Ok(Self { instructions, kind })
    }

    /// The instructions for whoever answers the question.
    #[must_use]
    pub fn instructions(&self) -> &str {
        &self.instructions
    }

    /// The shape of the question.
    #[must_use]
    pub fn kind(&self) -> &QuestionKind {
        &self.kind
    }

    /// Whether this is a yes/no question.
    #[must_use]
    pub fn is_yes_no(&self) -> bool {
        matches!(self.kind, QuestionKind::YesNo)
    }

    /// The option labels in answer order. A yes/no question has [`YES`] then
    /// [`NO`].
    #[must_use]
    pub fn labels(&self) -> Vec<&str> {
        match &self.kind {
            QuestionKind::Choice { options } => options.iter().map(|o| o.label.as_str()).collect(),
            QuestionKind::YesNo => vec![YES, NO],
        }
    }
}

#[derive(Deserialize)]
struct RawQuestion {
    instructions: String,
    #[serde(flatten)]
    kind: QuestionKind,
}

impl TryFrom<RawQuestion> for DecisionQuestion {
    type Error = QuestionError;

    fn try_from(raw: RawQuestion) -> Result<Self, Self::Error> {
        Self::validated(raw.instructions, raw.kind)
    }
}

/// Which end of a section's text survives truncation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Keep {
    /// Keep the start of the text and cut the end.
    #[default]
    Head,
    /// Keep the end of the text and cut the start. Suits logs and output,
    /// where the latest lines matter most.
    Tail,
}

/// A record that a section lost text to a cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Truncation {
    /// How many characters were cut.
    pub omitted_chars: usize,
    /// Which end of the text was kept.
    pub kept: Keep,
}

/// One titled section of a [`DecisionState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateSection {
    /// The section heading, such as `Task` or `Recent output`.
    pub title: String,
    /// The text that survived the caps.
    pub body: String,
    /// Present when the caps cut text from this section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<Truncation>,
}

/// The agent state a decision model answers questions about.
///
/// Build one with [`DecisionState::builder`]. The state is a list of titled
/// text sections whose bodies together hold at most
/// [`max_chars`](Self::max_chars) characters. Titles and truncation markers
/// are not counted against the cap. Characters are Unicode scalar values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionState {
    max_chars: usize,
    sections: Vec<StateSection>,
}

impl DecisionState {
    /// Starts a builder with the default cap of [`DEFAULT_STATE_CHARS`].
    #[must_use]
    pub fn builder() -> DecisionStateBuilder {
        DecisionStateBuilder::new()
    }

    /// The cap on the total characters of section bodies.
    #[must_use]
    pub fn max_chars(&self) -> usize {
        self.max_chars
    }

    /// The sections in order.
    #[must_use]
    pub fn sections(&self) -> &[StateSection] {
        &self.sections
    }

    /// The total characters of section bodies, which never exceeds
    /// [`max_chars`](Self::max_chars) for a built state.
    #[must_use]
    pub fn body_chars(&self) -> usize {
        self.sections.iter().map(|s| s.body.chars().count()).sum()
    }

    /// Whether any section lost text to a cap.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.sections.iter().any(|s| s.truncation.is_some())
    }

    /// Renders the state as text for a backend to send.
    ///
    /// Each section starts with a `## Title` line. A truncated section has a
    /// marker line on the side that lost text, such as
    /// `[... 1200 characters truncated]`.
    #[must_use]
    pub fn render(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for DecisionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, section) in self.sections.iter().enumerate() {
            if index > 0 {
                f.write_str("\n\n")?;
            }
            write!(f, "## {}", section.title)?;
            let marker = section.truncation.map(|t| {
                (
                    t.kept,
                    format!("[... {} characters truncated]", t.omitted_chars),
                )
            });
            if let Some((Keep::Tail, marker)) = &marker {
                write!(f, "\n{marker}")?;
            }
            if !section.body.is_empty() {
                write!(f, "\n{}", section.body)?;
            }
            if let Some((Keep::Head, marker)) = &marker {
                write!(f, "\n{marker}")?;
            }
        }
        Ok(())
    }
}

/// Builds a [`DecisionState`] under a character cap.
///
/// Add sections in priority order. [`build`](Self::build) first applies each
/// section's own cap, then spends the state's cap on sections in the order
/// they were added: an early section keeps its text, and the section that
/// crosses the cap and every section after it are cut. A cut section keeps
/// its title and records what it lost, so a backend can see that text was
/// there.
#[derive(Debug, Clone)]
pub struct DecisionStateBuilder {
    max_chars: usize,
    sections: Vec<PendingSection>,
}

#[derive(Debug, Clone)]
struct PendingSection {
    title: String,
    body: String,
    max_chars: Option<usize>,
    keep: Keep,
}

impl Default for DecisionStateBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DecisionStateBuilder {
    /// Starts a builder with the default cap of [`DEFAULT_STATE_CHARS`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_chars: DEFAULT_STATE_CHARS,
            sections: Vec::new(),
        }
    }

    /// Sets the cap on the total characters of section bodies.
    #[must_use]
    pub fn max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = max_chars;
        self
    }

    /// Adds a section that keeps its head if the state cap cuts it.
    #[must_use]
    pub fn section(self, title: impl Into<String>, body: impl Into<String>) -> Self {
        self.push(title.into(), body.into(), None, Keep::Head)
    }

    /// Adds a section with its own cap, keeping the given end when either
    /// cap cuts it.
    #[must_use]
    pub fn capped_section(
        self,
        title: impl Into<String>,
        body: impl Into<String>,
        max_chars: usize,
        keep: Keep,
    ) -> Self {
        self.push(title.into(), body.into(), Some(max_chars), keep)
    }

    fn push(mut self, title: String, body: String, max_chars: Option<usize>, keep: Keep) -> Self {
        self.sections.push(PendingSection {
            title,
            body,
            max_chars,
            keep,
        });
        self
    }

    /// Applies the caps and returns the state.
    #[must_use]
    pub fn build(self) -> DecisionState {
        let mut remaining = self.max_chars;
        let sections = self
            .sections
            .into_iter()
            .map(|pending| {
                let total = pending.body.chars().count();
                let allowed = pending.max_chars.unwrap_or(total).min(total).min(remaining);
                remaining -= allowed;
                let (body, truncation) = if allowed < total {
                    (
                        cut(&pending.body, total, allowed, pending.keep),
                        Some(Truncation {
                            omitted_chars: total - allowed,
                            kept: pending.keep,
                        }),
                    )
                } else {
                    (pending.body, None)
                };
                StateSection {
                    title: pending.title,
                    body,
                    truncation,
                }
            })
            .collect();
        DecisionState {
            max_chars: self.max_chars,
            sections,
        }
    }
}

/// Keeps `allowed` of the `total` characters of `text`, from the given end.
fn cut(text: &str, total: usize, allowed: usize, keep: Keep) -> String {
    match keep {
        Keep::Head => text.chars().take(allowed).collect(),
        Keep::Tail => text.chars().skip(total - allowed).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<DecisionOption> {
        vec![
            DecisionOption::new("read", "Read the file first."),
            DecisionOption::new("edit", "Edit the file now."),
        ]
    }

    #[test]
    fn choice_question_keeps_option_order() {
        let q = DecisionQuestion::choice("Which tool next?", options()).unwrap();
        assert_eq!(q.labels(), ["read", "edit"]);
        assert!(!q.is_yes_no());
        assert_eq!(q.instructions(), "Which tool next?");
    }

    #[test]
    fn yes_no_question_has_yes_then_no() {
        let q = DecisionQuestion::yes_no("Is the task complete?").unwrap();
        assert!(q.is_yes_no());
        assert_eq!(q.labels(), [YES, NO]);
    }

    #[test]
    fn questions_reject_bad_input() {
        assert_eq!(
            DecisionQuestion::yes_no("  "),
            Err(QuestionError::MissingInstructions)
        );
        assert_eq!(
            DecisionQuestion::choice("Pick", options().into_iter().take(1)),
            Err(QuestionError::TooFewOptions { count: 1 })
        );
        assert_eq!(
            DecisionQuestion::choice(
                "Pick",
                [DecisionOption::new("a", ""), DecisionOption::new(" ", "")]
            ),
            Err(QuestionError::EmptyLabel { index: 1 })
        );
        assert_eq!(
            DecisionQuestion::choice(
                "Pick",
                [DecisionOption::new("a", ""), DecisionOption::new("a", "")]
            ),
            Err(QuestionError::DuplicateLabel { label: "a".into() })
        );
    }

    #[test]
    fn questions_round_trip_through_json() {
        let choice = DecisionQuestion::choice("Which tool next?", options()).unwrap();
        let json = serde_json::to_value(&choice).unwrap();
        assert_eq!(json["kind"], "choice");
        assert_eq!(json["options"][1]["label"], "edit");
        assert_eq!(
            serde_json::from_value::<DecisionQuestion>(json).unwrap(),
            choice
        );

        let yes_no = DecisionQuestion::yes_no("Done?").unwrap();
        let json = serde_json::to_value(&yes_no).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"instructions": "Done?", "kind": "yes_no"})
        );
        assert_eq!(
            serde_json::from_value::<DecisionQuestion>(json).unwrap(),
            yes_no
        );
    }

    #[test]
    fn deserialization_validates_questions() {
        let json = serde_json::json!({
            "instructions": "Pick",
            "kind": "choice",
            "options": [{"label": "only", "description": ""}],
        });
        let err = serde_json::from_value::<DecisionQuestion>(json).unwrap_err();
        assert!(err.to_string().contains("at least two options"), "{err}");
    }

    #[test]
    fn state_under_cap_is_untouched() {
        let state = DecisionState::builder()
            .section("Task", "Fix the bug.")
            .section("Plan", "Read, then edit.")
            .build();
        assert_eq!(state.max_chars(), DEFAULT_STATE_CHARS);
        assert!(!state.is_truncated());
        assert_eq!(
            state.render(),
            "## Task\nFix the bug.\n\n## Plan\nRead, then edit."
        );
    }

    #[test]
    fn section_cap_keeps_the_chosen_end() {
        let state = DecisionState::builder()
            .capped_section("Head", "abcdefghij", 4, Keep::Head)
            .capped_section("Tail", "abcdefghij", 4, Keep::Tail)
            .build();
        let [head, tail] = state.sections() else {
            panic!("two sections");
        };
        assert_eq!(head.body, "abcd");
        assert_eq!(
            head.truncation,
            Some(Truncation {
                omitted_chars: 6,
                kept: Keep::Head
            })
        );
        assert_eq!(tail.body, "ghij");
        assert_eq!(
            tail.truncation,
            Some(Truncation {
                omitted_chars: 6,
                kept: Keep::Tail
            })
        );
        assert_eq!(
            state.render(),
            "## Head\nabcd\n[... 6 characters truncated]\n\n\
             ## Tail\n[... 6 characters truncated]\nghij"
        );
    }

    #[test]
    fn state_cap_is_spent_in_order() {
        let state = DecisionState::builder()
            .max_chars(10)
            .section("First", "123456")
            .section("Second", "abcdef")
            .section("Third", "xyz")
            .build();
        let bodies: Vec<_> = state.sections().iter().map(|s| s.body.as_str()).collect();
        assert_eq!(bodies, ["123456", "abcd", ""]);
        assert_eq!(state.body_chars(), 10);
        assert_eq!(state.sections()[0].truncation, None);
        assert_eq!(
            state.sections()[1].truncation.map(|t| t.omitted_chars),
            Some(2)
        );
        assert_eq!(
            state.sections()[2].truncation.map(|t| t.omitted_chars),
            Some(3)
        );
        assert!(
            state
                .render()
                .ends_with("## Third\n[... 3 characters truncated]")
        );
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        let state = DecisionState::builder()
            .max_chars(3)
            .section("Unicode", "héllo wörld")
            .build();
        assert_eq!(state.sections()[0].body, "hél");
        assert_eq!(
            state.sections()[0].truncation.map(|t| t.omitted_chars),
            Some(8)
        );
    }

    #[test]
    fn state_round_trips_through_json() {
        let state = DecisionState::builder()
            .max_chars(5)
            .section("Task", "Fix the bug.")
            .section("Empty", "")
            .build();
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["max_chars"], 5);
        assert_eq!(json["sections"][0]["truncation"]["kept"], "head");
        assert!(json["sections"][1].get("truncation").is_none());
        assert_eq!(
            serde_json::from_value::<DecisionState>(json).unwrap(),
            state
        );
    }
}
