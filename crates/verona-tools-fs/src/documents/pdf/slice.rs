//! Export selected page artwork into a new PDF, resolving resource names at each drawing site (#227).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lopdf::{Dictionary, Document, Object, ObjectId, Stream, content::Content, dictionary};
use verona_tools::result::ToolError;
use verona_types::ByteSize;

use super::{MAX_DECODED_STREAM_BYTES, MAX_INPUT_BYTES};

type Names = BTreeSet<(&'static [u8], Vec<u8>)>;
type Result<T> = std::result::Result<T, ToolError>;

fn invalid(error: impl std::fmt::Display) -> ToolError {
    ToolError::failed(format!("Cannot isolate PDF page artwork: {error}"))
}

fn inherited<'a>(doc: &'a Document, mut id: ObjectId, key: &[u8]) -> Result<Option<&'a Object>> {
    // load() checked the parent chain before export.
    loop {
        let node = doc.get_dictionary(id).map_err(invalid)?;
        if let Ok(value) = node.get(key) {
            return Ok(Some(value));
        }
        let Ok(parent) = node.get(b"Parent") else {
            return Ok(None);
        };
        id = parent.as_reference().map_err(invalid)?;
    }
}

#[derive(Clone, Copy)]
struct Scope<'a> {
    dictionary: &'a Dictionary,
    id: usize,
}

struct Export<'a> {
    source: &'a Document,
    output: Document,
    copied: BTreeMap<(ObjectId, usize), ObjectId>,
    scope_ids: HashMap<*const Dictionary, usize>,
    bytes_left: usize,
}

impl<'a> Export<'a> {
    fn scope(&mut self, dict: &'a Dictionary) -> Scope<'a> {
        // Pages inheriting the same dictionary can share exported fonts and images.
        // The source document and its dictionaries remain in place throughout export.
        let next = self.scope_ids.len();
        Scope {
            dictionary: dict,
            id: *self
                .scope_ids
                .entry(std::ptr::from_ref(dict))
                .or_insert(next),
        }
    }

    fn charge(&mut self, len: usize) -> Result<()> {
        self.bytes_left = self
            .bytes_left
            .checked_sub(len)
            .ok_or_else(|| invalid("resource size limit"))?;
        Ok(())
    }

    fn drawing_names(&mut self, program: &[u8], used: &mut Names) -> Result<()> {
        self.charge(program.len())?;
        let content = Content::decode_strict(program).map_err(invalid)?;
        for op in content.operations {
            let (group, operand): (&'static [u8], _) = match op.operator.as_str() {
                "Do" => (b"XObject", op.operands.first()),
                "Tf" => (b"Font", op.operands.first()),
                "gs" => (b"ExtGState", op.operands.first()),
                "sh" => (b"Shading", op.operands.first()),
                "cs" | "CS" => (b"ColorSpace", op.operands.first()),
                "scn" | "SCN" => (b"Pattern", op.operands.last()),
                "BDC" | "DP" => (b"Properties", op.operands.get(1)),
                "BI" => (
                    b"ColorSpace",
                    op.operands
                        .first()
                        .and_then(|o| o.as_stream().ok())
                        .and_then(|s| {
                            s.dict
                                .get(b"CS")
                                .or_else(|_| s.dict.get(b"ColorSpace"))
                                .ok()
                        }),
                ),
                _ => continue,
            };
            if let Some(Object::Name(name)) = operand {
                used.insert((group, name.clone()));
            }
        }
        Ok(())
    }

    fn resources(&mut self, mut used: Names, scope: Scope<'a>, depth: usize) -> Result<Dictionary> {
        // Device colour operators can use an implicit default colour space.
        for name in [b"DefaultGray".as_slice(), b"DefaultRGB", b"DefaultCMYK"] {
            used.insert((b"ColorSpace", name.to_vec()));
        }
        let mut groups: BTreeMap<&[u8], Dictionary> = BTreeMap::new();
        for (group, name) in used {
            let Ok(value) = scope.dictionary.get(group) else {
                continue;
            };
            let entries = self
                .source
                .dereference(value)
                .and_then(|(_, v)| v.as_dict())
                .map_err(invalid)?;
            if let Ok(value) = entries.get(&name) {
                let copied = if group == b"ColorSpace" {
                    self.color_space(value, scope, depth + 1)?
                } else {
                    self.copy(value, scope, depth + 1)?
                };
                groups.entry(group).or_default().set(name, copied);
            }
        }
        let mut result = Dictionary::new();
        for (key, group) in groups {
            result.set(key, group);
        }
        Ok(result)
    }

    /// Inline dependent named colour spaces so an image or mask does not rely
    /// on an entry removed from its caller's resource dictionary.
    fn color_space(&mut self, value: &'a Object, scope: Scope<'a>, depth: usize) -> Result<Object> {
        if depth > 64 {
            return Err(invalid("colour space nesting limit"));
        }
        let (_, actual) = self.source.dereference(value).map_err(invalid)?;
        match actual {
            Object::Name(name)
                if !matches!(
                    name.as_slice(),
                    b"DeviceRGB"
                        | b"DeviceCMYK"
                        | b"DeviceGray"
                        | b"Pattern"
                        | b"RGB"
                        | b"CMYK"
                        | b"G"
                ) =>
            {
                let definition = scope
                    .dictionary
                    .get_deref(b"ColorSpace", self.source)
                    .and_then(Object::as_dict)
                    .and_then(|d| d.get(name))
                    .map_err(invalid)?;
                self.color_space(definition, scope, depth + 1)
            }
            Object::Array(items) => {
                let base = match items.first().and_then(|v| v.as_name().ok()) {
                    Some(b"Indexed" | b"I" | b"Pattern") => Some(1),
                    Some(b"DeviceN" | b"Separation") => Some(2),
                    _ => None,
                };
                let items = items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        if Some(i) == base {
                            self.color_space(item, scope, depth + 1)
                        } else {
                            self.copy(item, scope, depth + 1)
                        }
                    })
                    .collect::<Result<_>>()?;
                Ok(Object::Array(items))
            }
            _ => self.copy(value, scope, depth + 1),
        }
    }

    fn copy(&mut self, value: &'a Object, scope: Scope<'a>, depth: usize) -> Result<Object> {
        if depth > 64 || self.copied.len() > 65_536 {
            return Err(invalid("resource graph limit"));
        }
        Ok(match value {
            Object::Reference(id) => {
                let key = (*id, scope.id);
                if let Some(new_id) = self.copied.get(&key) {
                    return Ok(Object::Reference(*new_id));
                }
                let target = self.source.get_object(*id).map_err(invalid)?;
                let new_id = self.output.new_object_id();
                self.copied.insert(key, new_id);
                let copied = self.copy(target, scope, depth + 1)?;
                self.output.set_object(new_id, copied);
                Object::Reference(new_id)
            }
            Object::Array(items) => Object::Array(
                items
                    .iter()
                    .map(|item| self.copy(item, scope, depth + 1))
                    .collect::<Result<_>>()?,
            ),
            Object::Dictionary(dict) => {
                Object::Dictionary(self.dictionary(dict, None, scope, depth)?)
            }
            Object::Stream(stream) => {
                self.charge(stream.content.len())?;
                let dict = self.dictionary(&stream.dict, Some(stream), scope, depth)?;
                Object::Stream(Stream::new(dict, stream.content.clone()))
            }
            Object::String(bytes, _) | Object::Name(bytes) => {
                self.charge(bytes.len())?;
                value.clone()
            }
            other => other.clone(),
        })
    }

    fn dictionary(
        &mut self,
        dict: &'a Dictionary,
        stream: Option<&Stream>,
        caller: Scope<'a>,
        depth: usize,
    ) -> Result<Dictionary> {
        if matches!(
            dict.get(b"Type").and_then(Object::as_name).ok(),
            Some(b"Page" | b"Pages" | b"Catalog" | b"Filespec" | b"EmbeddedFile")
        ) {
            return Err(invalid(
                "drawing resource links to a page, document or attachment",
            ));
        }
        let mut result = Dictionary::new();
        for (key, value) in dict {
            match key.as_slice() {
                b"Resources" | b"Metadata" | b"PieceInfo" | b"LastModified" | b"AF" | b"OPI"
                | b"Alternates" | b"StructParent" | b"StructParents" | b"OC" | b"Ref" => (),
                b"Length" if stream.is_some() => (),
                b"ColorSpace" | b"CS" => {
                    result.set(key.clone(), self.color_space(value, caller, depth + 1)?);
                }
                b"Alternate" if stream.is_some() && dict.has(b"N") => {
                    result.set(key.clone(), self.color_space(value, caller, depth + 1)?);
                }
                _ => result.set(key.clone(), self.copy(value, caller, depth + 1)?),
            }
        }
        let form = dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Form");
        let tiling = dict.get(b"PatternType").and_then(Object::as_i64).ok() == Some(1);
        let type3 = dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Type3");
        if form || tiling || type3 {
            let scope = if let Ok(resources) = dict.get(b"Resources") {
                self.scope(
                    self.source
                        .dereference(resources)
                        .and_then(|(_, o)| o.as_dict())
                        .map_err(invalid)?,
                )
            } else {
                caller
            };
            let mut names = Names::new();
            if type3 {
                // Glyph programs share the font's resource dictionary.
                let char_procs = dict
                    .get_deref(b"CharProcs", self.source)
                    .and_then(Object::as_dict)
                    .map_err(invalid)?;
                for (_, proc) in char_procs {
                    let stream = self
                        .source
                        .dereference(proc)
                        .and_then(|(_, o)| o.as_stream())
                        .map_err(invalid)?;
                    self.drawing_names(&decode(stream, self.bytes_left)?, &mut names)?;
                }
            } else {
                let stream = stream.ok_or_else(|| invalid("missing drawing stream"))?;
                self.drawing_names(&decode(stream, self.bytes_left)?, &mut names)?;
            }
            result.set("Resources", self.resources(names, scope, depth)?);
        } else if dict.has(b"Resources") {
            return Err(invalid("unrecognized nested resource dictionary"));
        }
        Ok(result)
    }
}

fn decode(stream: &Stream, remaining: usize) -> Result<Vec<u8>> {
    let limit = MAX_DECODED_STREAM_BYTES.min(remaining);
    if stream.dict.has(b"Filter") {
        stream
            .decompressed_content_with_limit(limit)
            .map_err(invalid)
    } else if stream.content.len() <= limit {
        Ok(stream.content.clone())
    } else {
        Err(invalid("drawing stream size limit"))
    }
}

pub(super) fn pages(source: &Document, selected: &[ObjectId]) -> Result<Vec<u8>> {
    let mut export = Export {
        source,
        output: Document::with_version(source.version.clone()),
        copied: BTreeMap::new(),
        scope_ids: HashMap::new(),
        bytes_left: MAX_INPUT_BYTES * 2,
    };
    let parent = export.output.new_object_id();
    let mut kids = Vec::new();
    let empty = Dictionary::new();
    for &id in selected {
        let resources = inherited(source, id, b"Resources")?
            .map(|o| source.dereference(o).and_then(|(_, v)| v.as_dict()))
            .transpose()
            .map_err(invalid)?
            .unwrap_or(&empty);
        let scope = export.scope(resources);
        let program = source
            .get_page_content_with_limit(id, MAX_DECODED_STREAM_BYTES.min(export.bytes_left))
            .map_err(invalid)?;
        let mut names = Names::new();
        export.drawing_names(&program, &mut names)?;
        let resources = export.resources(names, scope, 0)?;
        let mut stream = Stream::new(Dictionary::new(), program);
        stream.compress().map_err(invalid)?;
        let content = export.output.add_object(stream);
        let mut page = dictionary! {"Type" => "Page", "Parent" => parent, "Contents" => content, "Resources" => resources};
        for key in [
            b"MediaBox".as_slice(),
            b"CropBox",
            b"Rotate",
            b"UserUnit",
            b"Group",
        ] {
            if let Some(value) = inherited(source, id, key)? {
                page.set(key, export.copy(value, scope, 0)?);
            }
        }
        kids.push(Object::Reference(export.output.add_object(page)));
    }
    let count = i64::try_from(kids.len()).map_err(invalid)?;
    export.output.set_object(
        parent,
        dictionary! {"Type"=>"Pages", "Count"=>count, "Kids"=>kids},
    );
    let catalog = export
        .output
        .add_object(dictionary! {"Type"=>"Catalog", "Pages"=>parent});
    export.output.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    export.output.save_to(&mut bytes).map_err(invalid)?;
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(invalid(format_args!(
            "{} output limit",
            ByteSize::from_len(MAX_INPUT_BYTES)
        )));
    }
    Ok(bytes)
}
