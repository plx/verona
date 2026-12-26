//! Format 1 presentation boundary. Only explicitly named public fields survive decode (#144).

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt, fs,
    ops::Deref,
    path::Path,
};

use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::value::RawValue;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoadError {
    #[error("cannot read {0}")]
    Read(&'static str, #[source] std::io::Error),
    #[error("invalid {0} at line {1}, column {2}")]
    Syntax(&'static str, usize, usize),
    #[error("invalid inspector bundle: {0}")]
    Invalid(&'static str),
}

pub fn load<T: DeserializeOwned>(path: &Path, kind: &'static str) -> Result<T, LoadError> {
    let bytes = fs::read(path).map_err(|cause| LoadError::Read(kind, cause))?;
    decode(&bytes, kind)
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8], kind: &'static str) -> Result<T, LoadError> {
    // Decoder messages can quote arbitrary rejected values, including a private field.
    serde_json::from_slice(bytes).map_err(|e| LoadError::Syntax(kind, e.line(), e.column()))
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if (c.is_control() && c != '\n')
            || matches!(c,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
        {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Every public string uses the same escape policy, before indexing or layout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label(String);

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(|s| Self(escape(&s)))
    }
}

impl Deref for Label {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

#[derive(Debug, Deserialize)]
pub struct Bundle {
    format: u32,
    pub checkout: Checkout,
    pub session: Option<Session>,
}

#[derive(Debug, Deserialize)]
pub struct Checkout {
    pub profile: Option<Label>,
    pub trusted: bool,
    pub sections: Vec<Section>,
    pub settings: Vec<Setting>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Deserialize)]
pub struct Section {
    pub id: Label,
    pub owner: Label,
    pub scope: Label,
    #[serde(skip)]
    pub keys: Vec<usize>,
}

#[derive(Debug, Deserialize)]
pub struct Setting {
    pub id: Label,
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
}

impl Setting {
    /// A display path only. Never parse or evaluate actual checkout configuration here.
    pub fn section(&self) -> &str {
        let mut quote = None;
        let mut escaped = false;
        for (i, c) in self.key.char_indices() {
            if escaped {
                escaped = false;
            } else if quote == Some('"') && c == '\\' {
                escaped = true;
            } else if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                match c {
                    '"' | '\'' => quote = Some(c),
                    '.' => return &self.key[..i],
                    _ => {}
                }
            }
        }
        &self.key
    }

    pub fn merged_value(&self) -> &str {
        match &*self.usage {
            "redacted" => "redacted",
            _ => self.merged.as_deref().unwrap_or("absent"),
        }
    }

    pub fn applied_value(&self) -> &str {
        if &*self.usage == "redacted" {
            return "redacted";
        }
        self.applied.as_deref().unwrap_or(match &*self.usage {
            "unknown key" | "unknown section" => "unknown",
            "untrusted checkout" | "host only" | "disallowed" => "disallowed",
            _ => "absent",
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct Diagnostic {
    pub id: Label,
    target: Label,
    pub message: Label,
    #[serde(skip)]
    pub setting: usize,
}

#[derive(Debug, Deserialize)]
pub struct Session {
    pub id: Label,
    pub title: Label,
    pub head: usize,
    pub journal: Vec<Record>,
    pub cards: Vec<Card>,
    states: Vec<Snapshot>,
}

#[derive(Debug)]
pub struct Record {
    pub seq: usize,
    pub kind: Label,
    pub version: u64,
    pub at: Label,
    pub summary: Label,
    pub client: Option<Label>,
    pub detail: Option<Label>,
}

impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Envelope<'a> {
            seq: usize,
            kind: Label,
            version: u64,
            at: Label,
            summary: Label,
            #[serde(borrow)]
            client: Option<&'a RawValue>,
            #[serde(borrow)]
            detail: Option<&'a RawValue>,
        }
        let e = Envelope::deserialize(d)?;
        // Unknown versions keep envelope metadata only, even when payload shape changes.
        let field = |v: Option<&RawValue>| {
            v.filter(|_| e.version == 1)
                .map(|raw| serde_json::from_str(raw.get()))
                .transpose()
                .map_err(serde::de::Error::custom)
        };
        Ok(Self {
            seq: e.seq,
            kind: e.kind,
            version: e.version,
            at: e.at,
            summary: e.summary,
            client: field(e.client)?,
            detail: field(e.detail)?,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct Card {
    pub id: Label,
    pub role: Label,
    pub title: Label,
    pub body: Label,
    pub sources: Vec<usize>,
}

#[derive(Debug, Deserialize)]
pub struct Snapshot {
    pub from: usize,
    pub error: Option<Label>,
    pub revision: Option<Label>,
    #[serde(default)]
    pub scope: Vec<Label>,
    pub recorded: Option<Recorded>,
    #[serde(default)]
    items: Vec<Label>,
    #[serde(skip)]
    pub active: Vec<usize>,
}

#[derive(Debug, Deserialize)]
pub struct Recorded {
    pub role: Option<Label>,
    pub mode: Option<Label>,
    pub model_override: Option<Label>,
    pub layers: Vec<usize>,
}

impl Bundle {
    pub fn read(path: &Path) -> Result<Self, LoadError> {
        let bundle: Self = load(path, "data")?;
        bundle.prepare()
    }

    pub fn prepare(mut self) -> Result<Self, LoadError> {
        use LoadError::Invalid;
        if self.format != 1 {
            return Err(Invalid("expected format 1"));
        }
        let c = &mut self.checkout;
        let extra: BTreeSet<_> = c
            .settings
            .iter()
            .map(Setting::section)
            .filter(|name| !c.sections.iter().any(|s| &*s.id == *name))
            .collect();
        for name in extra {
            c.sections.push(Section {
                id: Label(name.into()),
                owner: Label("Unregistered".into()),
                scope: Label("Unknown".into()),
                keys: Vec::new(),
            });
        }
        unique(c.sections.iter().map(|s| &s.id))?;
        unique(c.diagnostics.iter().map(|d| &d.id))?;
        let keys = unique(c.settings.iter().map(|s| &s.id))?;
        for (i, setting) in c.settings.iter().enumerate() {
            let section = c
                .sections
                .iter_mut()
                .find(|s| &*s.id == setting.section())
                .ok_or(Invalid("missing section"))?;
            section.keys.push(i);
        }
        for d in &mut c.diagnostics {
            d.setting = *keys
                .get(&d.target)
                .ok_or(Invalid("missing diagnostic target"))?;
        }
        if let Some(s) = &mut self.session {
            s.prepare()?;
        }
        Ok(self)
    }
}

fn unique<'a>(
    ids: impl Iterator<Item = &'a Label>,
) -> Result<HashMap<&'a Label, usize>, LoadError> {
    let mut map = HashMap::new();
    for (i, id) in ids.enumerate() {
        if id.is_empty() || map.insert(id, i).is_some() {
            return Err(LoadError::Invalid("empty or duplicate identifier"));
        }
    }
    Ok(map)
}

impl Session {
    fn prepare(&mut self) -> Result<(), LoadError> {
        use LoadError::Invalid;
        if self.head == 0
            || self.journal.len() != self.head
            || self.journal.iter().enumerate().any(|(i, e)| e.seq != i + 1)
        {
            return Err(Invalid("journal is not contiguous through head"));
        }
        if self.states.first().map(|s| s.from) != Some(1) {
            return Err(Invalid("missing initial snapshot"));
        }
        let indices = unique(self.cards.iter().map(|c| &c.id))?;
        let mut previous = 0;
        for s in &mut self.states {
            if s.from <= previous || s.from > self.head {
                return Err(Invalid("snapshot order"));
            }
            previous = s.from;
            if s.error.is_some() {
                s.items.clear();
                s.scope.clear();
                s.revision = None;
                s.recorded = None;
                continue;
            }
            let recorded = s
                .recorded
                .as_ref()
                .ok_or(Invalid("missing recorded settings"))?;
            if recorded.layers.iter().any(|n| !(1..=s.from).contains(n)) {
                return Err(Invalid("layer outside snapshot"));
            }
            let mut seen = HashSet::with_capacity(s.items.len());
            for id in std::mem::take(&mut s.items) {
                let &i = indices.get(&id).ok_or(Invalid("missing card"))?;
                if !seen.insert(i)
                    || self.cards[i]
                        .sources
                        .iter()
                        .any(|n| !(1..=s.from).contains(n))
                {
                    return Err(Invalid("duplicate card or source outside snapshot"));
                }
                s.active.push(i);
            }
        }
        Ok(())
    }

    pub fn resolve(&self, n: usize) -> usize {
        self.states.partition_point(|s| s.from <= n) - 1
    }

    pub fn snapshot(&self, index: usize) -> &Snapshot {
        &self.states[index]
    }
}
