//! Presentation bundle v1 (#144). Unknown fields (including private) never enter the model.

use serde::{Deserialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt, fs,
    num::NonZeroUsize,
    path::Path,
};

#[derive(Debug, thiserror::Error)]
pub enum Problem {
    #[error("cannot read {0}")]
    Read(&'static str, #[source] std::io::Error),
    #[error("invalid {what} at line {line}, column {column}")]
    Decode {
        what: &'static str,
        line: usize,
        column: usize,
    },
    #[error("invalid fixture: {0}")]
    Invalid(&'static str),
    #[error("expected inspector --data PATH --themes PATH --theme dark|light")]
    Arguments,
}

pub fn load<T: DeserializeOwned>(what: &'static str, path: &Path) -> Result<T, Problem> {
    decode(what, &fs::read(path).map_err(|e| Problem::Read(what, e))?)
}

pub fn decode<T: DeserializeOwned>(what: &'static str, bytes: &[u8]) -> Result<T, Problem> {
    // A serde message can quote arbitrary input including values from a malformed private field.
    serde_json::from_slice(bytes).map_err(|e| Problem::Decode {
        what,
        line: e.line(),
        column: e.column(),
    })
}

/// Preserve LF as a structural break. No ANSI or directional formatting reaches a widget.
pub fn safe(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => out.push(c),
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}' => out.extend(c.escape_unicode()),
            c if c.is_control() => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[serde(from = "String")]
pub struct Label(String);

impl From<String> for Label {
    fn from(s: String) -> Self {
        Self(safe(&s))
    }
}
impl Label {
    pub fn text(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

// These opaque IDs address presentation rows, not Verona's persistent model.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
#[serde(transparent)]
pub struct Id(Label);

impl Id {
    pub fn text(&self) -> &str {
        self.0.text()
    }
}

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize,
)]
#[serde(transparent)]
pub struct Seq(NonZeroUsize);

impl Seq {
    pub fn new(value: usize) -> Option<Self> {
        NonZeroUsize::new(value).map(Self)
    }
    pub fn get(self) -> usize {
        self.0.get()
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Deserialize)]
pub struct Bundle {
    format: usize,
    pub checkout: Checkout,
    pub session: Option<Session>,
}

#[derive(Deserialize)]
pub struct Checkout {
    pub profile: Option<Label>,
    pub trusted: bool,
    pub sections: Vec<Section>,
    pub settings: Vec<Setting>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Deserialize)]
pub struct Section {
    pub id: Label,
    pub owner: Label,
    pub scope: Label,
    #[serde(skip)]
    pub keys: Vec<usize>,
}

#[derive(Deserialize)]
pub struct Setting {
    pub id: Id,
    pub key: Label,
    #[serde(rename = "type")]
    pub kind: Label,
    pub merged: Option<Label>,
    pub source: Option<Label>,
    pub overridden: Vec<Label>,
    #[serde(rename = "use")]
    pub usage: Label,
    pub applied: Option<Label>,
    pub applied_source: Option<Label>,
    #[serde(skip)]
    pub section: usize,
}

#[derive(Deserialize)]
pub struct Diagnostic {
    pub id: Id,
    pub target: Id,
    pub message: Label,
    #[serde(skip)]
    pub key: usize,
}

#[derive(Deserialize)]
pub struct Session {
    pub id: Id,
    pub title: Label,
    pub head: Seq,
    pub journal: Vec<Envelope>,
    pub cards: Vec<Card>,
    pub states: Vec<Snapshot>,
}

pub struct Envelope {
    pub seq: Seq,
    pub at: Label,
    pub version: u64,
    pub kind: Label,
    pub summary: Label,
    pub client: Option<Label>,
    pub detail: Option<Label>,
}

impl<'de> Deserialize<'de> for Envelope {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        use serde_json::value::RawValue;
        // The version may follow the payload on the wire. Borrow its JSON span so
        // that an unsupported schema cannot cause us to parse a speculative body.
        #[derive(Deserialize)]
        struct Wire<'a> {
            seq: Seq,
            at: Label,
            version: u64,
            kind: Label,
            summary: Label,
            #[serde(borrow)]
            client: Option<&'a RawValue>,
            #[serde(borrow)]
            detail: Option<&'a RawValue>,
        }
        let wire = Wire::deserialize(d)?;
        let public = |raw: Option<&RawValue>| {
            if wire.version != 1 {
                return Ok(None);
            }
            raw.map(|value| serde_json::from_str(value.get()))
                .transpose()
                .map_err(D::Error::custom)
        };
        Ok(Self {
            seq: wire.seq,
            at: wire.at,
            version: wire.version,
            kind: wire.kind,
            summary: wire.summary,
            client: public(wire.client)?,
            detail: public(wire.detail)?,
        })
    }
}

#[derive(Deserialize)]
pub struct Card {
    pub id: Id,
    pub role: Label,
    pub title: Label,
    pub body: Label,
    pub sources: Vec<Seq>,
    pub status: Option<Label>,
}

#[derive(Deserialize)]
pub struct Snapshot {
    pub from: Seq,
    pub error: Option<Label>,
    pub revision: Option<Label>,
    #[serde(default)]
    items: Vec<Id>,
    #[serde(skip)]
    pub active: Vec<usize>,
    #[serde(default)]
    pub scope: Vec<Label>,
    pub recorded: Option<Recorded>,
}

#[derive(Deserialize)]
pub struct Recorded {
    pub role: Option<Label>,
    pub mode: Option<Label>,
    pub model_override: Option<Label>,
    pub layers: Vec<Seq>,
}

impl Bundle {
    pub fn prepare(mut self) -> Result<Self, Problem> {
        if self.format != 1 {
            return Err(Problem::Invalid("unsupported format"));
        }
        self.checkout.group()?;
        if let Some(session) = &mut self.session {
            session.index()?
        }
        Ok(self)
    }
}

/// Split only on the first period outside a quoted segment.
fn section_name(key: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (at, c) in key.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '.' => return &key[..at],
            _ => {}
        }
    }
    key
}

impl Checkout {
    fn group(&mut self) -> Result<(), Problem> {
        let mut names = HashSet::new();
        if !self.sections.iter().all(|s| names.insert(s.id.text())) {
            return Err(Problem::Invalid("duplicate section"));
        }
        let mut extra = BTreeSet::new();
        for key in &self.settings {
            let name = section_name(key.key.text());
            if !names.contains(name) {
                extra.insert(name.to_owned());
            }
        }
        self.sections.extend(extra.into_iter().map(|name| Section {
            id: name.into(),
            owner: "Unregistered".to_string().into(),
            scope: "Custom".to_string().into(),
            keys: vec![],
        }));
        let mut ids = HashMap::new();
        for (index, key) in self.settings.iter_mut().enumerate() {
            if ids.insert(&key.id, index).is_some() {
                return Err(Problem::Invalid("duplicate key ID"));
            }
            if key.usage.text() == "redacted" {
                key.merged = None;
                key.applied = None;
            }
            let name = section_name(key.key.text());
            let Some((group, section)) = self
                .sections
                .iter_mut()
                .enumerate()
                .find(|(_, s)| s.id.text() == name)
            else {
                return Err(Problem::Invalid("missing section"));
            };
            key.section = group;
            section.keys.push(index);
        }
        for d in &mut self.diagnostics {
            d.key = *ids
                .get(&d.target)
                .ok_or(Problem::Invalid("unknown diagnostic target"))?;
        }
        Ok(())
    }
}

impl Session {
    fn index(&mut self) -> Result<(), Problem> {
        if self.journal.len() != self.head.get()
            || self.states.first().map(|s| s.from.get()) != Some(1)
        {
            return Err(Problem::Invalid("incomplete journal or states"));
        }
        for (i, e) in self.journal.iter().enumerate() {
            if e.seq.get() != i + 1 {
                return Err(Problem::Invalid("non-consecutive journal"));
            }
        }
        let mut indexes = HashMap::new();
        for (i, c) in self.cards.iter().enumerate() {
            if indexes.insert(&c.id, i).is_some() {
                return Err(Problem::Invalid("duplicate card ID"));
            }
        }
        let mut previous = None;
        for s in &mut self.states {
            if Some(s.from) <= previous || s.from > self.head {
                return Err(Problem::Invalid("invalid snapshot order"));
            }
            previous = Some(s.from);
            if s.error.is_some() {
                s.items.clear();
                s.recorded = None;
                s.scope.clear();
                s.revision = None;
                continue;
            }
            let recorded = s
                .recorded
                .as_ref()
                .ok_or(Problem::Invalid("missing recorded settings"))?;
            if recorded.layers.iter().any(|&layer| layer > s.from) {
                return Err(Problem::Invalid("future layer"));
            }
            let mut seen = HashSet::new();
            for id in std::mem::take(&mut s.items) {
                let i = *indexes.get(&id).ok_or(Problem::Invalid("unknown card"))?;
                if !seen.insert(i) || self.cards[i].sources.iter().any(|&seq| seq > s.from) {
                    return Err(Problem::Invalid("duplicate or future card"));
                }
                s.active.push(i);
            }
        }
        Ok(())
    }

    pub fn event(&self, at: Seq) -> &Envelope {
        &self.journal[at.get() - 1]
    }

    /// Complete snapshots persist until the next change, including an error.
    pub fn read(&self, at: Seq) -> usize {
        self.states.partition_point(|state| state.from <= at) - 1
    }
}
