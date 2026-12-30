//! The optional, per-call literal window selection for the built-in reader (#1594).

use tokio_util::sync::CancellationToken;
use verona_tools::result::{EffectCertainty, ExecutionStatus, SourceCompleteness};
use verona_tools::tool::{NativeMode, NativeTool};

use super::{
    Arc, BuiltinTool, ByteSize, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, Deserialize, EnvError,
    Environment, FileKind, FileSnapshot, LineNumber, Metadata, Open, ReadLimits, ReadRange,
    ReadTool, ResolvedPath, ToolContext, ToolError, ToolResult, Value, async_trait, documents,
    env_error_result, image, json, not_found, text,
};

// Bound CPU on files made of short lines, independently of the source byte
// limit. The selection limits below also bound the size of the checked JSON.
const MAX_SCAN_LINES: usize = 65_536;
const MAX_PATTERNS: usize = 32;
const MAX_PATTERN_CHARS: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    path: String,
    patterns: Vec<String>,
    #[serde(default)]
    before: usize,
    #[serde(default)]
    after: usize,
}

impl Selection {
    fn parse(args: Value) -> Result<Self, ToolError> {
        let selection: Self = serde_json::from_value(args)
            // Serde errors can quote private input. Only expose the argument shape.
            .map_err(|_error| ToolError::invalid_arguments("Invalid read.matches arguments."))?;
        if selection.patterns.is_empty()
            || selection.patterns.len() > MAX_PATTERNS
            || selection
                .patterns
                .iter()
                .any(|p| p.is_empty() || p.chars().nth(MAX_PATTERN_CHARS).is_some())
        {
            return Err(ToolError::invalid_arguments(format!(
                "Provide 1 to {MAX_PATTERNS} nonempty literal patterns of up to {MAX_PATTERN_CHARS} characters each."
            )));
        }
        Ok(selection)
    }
}

#[async_trait]
impl NativeTool for ReadTool {
    fn meta(&self) -> super::ToolMeta {
        super::Tool::meta(self)
    }

    async fn call(
        &self,
        mode: &NativeMode,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let label = mode.label();
        if !label.package.root.is_builtin()
            || label.package.path.as_str() != BuiltinTool::Read.name()
            || label.name.as_str() != "tool"
            || mode.alias().as_str() != BuiltinTool::Read.name()
            || mode.mode().as_str() != "matches"
            || mode.qualified().as_str() != "read.matches"
        {
            return Err(ToolError::invalid_arguments("Unknown reader mode."));
        }
        self.matches(ctx, args).await
    }
}

impl ReadTool {
    pub(super) async fn matches(
        &self,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let selection = Selection::parse(args)?;
        let shown = &selection.path;
        let env = ctx.environment_as::<Arc<dyn Environment>>()?.as_ref();
        let (path, metadata) = match self.open(ctx, env, shown).await? {
            Open::File(path, metadata) => (path, metadata),
            Open::Response(result) => return Ok(failure(result)),
        };
        let limits = self.limits;
        if let Err(error) = limits.file.check(ByteSize::new(metadata.len)) {
            return Ok(failure(ToolResult::error(format!(
                "{shown} cannot be read: {error}."
            ))));
        }
        let observed = self.tracker.get(&path);
        // A growing file cannot turn this into an unbounded read. Backends
        // without a bounded read report that limitation to the caller.
        let cap = limits.file.max_text_bytes.to_usize().unwrap_or(usize::MAX);
        let bytes = match env.read_prefix(&path, cap.saturating_add(1)).await {
            Ok(bytes) => bytes,
            Err(EnvError::NotFound { .. }) => {
                return Ok(failure(
                    not_found(ctx, env, &self.visibility, shown, &path).await,
                ));
            }
            Err(error) => return Ok(failure(env_error_result(env.roots(), shown, error))),
        };
        if let Err(error) = limits.file.check(ByteSize::from_len(bytes.len())) {
            return Ok(failure(ToolResult::error(format!(
                "{shown} cannot be read: {error}."
            ))));
        }
        if image::image_extension(&path)
            || image::recognized(&bytes)
            || documents::Kind::identify(&path, &bytes).is_some()
        {
            return Ok(unsupported());
        }
        let cancel = ctx.cancellation().clone();
        let modified = metadata.modified;
        let scan = tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let Ok(decoded) = text::decode(&bytes) else {
                return Ok(None); // All unsupported formats have the same text-only diagnostic.
            };
            if decoded.lossy || !decoded.format.encoding.is_utf8() || decoded.text.contains('\0') {
                return Ok(None);
            }
            let snapshot = FileSnapshot::new(&bytes, modified);
            let scan = Scan::run(&decoded.text, &selection, limits, &cancel)?;
            Ok(Some((snapshot, scan)))
        })
        .await
        .map_err(|error| ToolError::failed(format!("The matching scan failed: {error}")))??;
        ctx.check_cancelled()?;
        let Some((snapshot, scan)) = scan else {
            return Ok(unsupported());
        };
        let current = match env.metadata(&path).await {
            Ok(current) => Some(current),
            Err(EnvError::NotFound { .. }) => None,
            Err(error) => {
                return Ok(failure(env_error_result(
                    env.roots(),
                    &env.roots().display(&path),
                    error,
                )));
            }
        };
        ctx.check_cancelled()?;
        Ok(self.finish_scan(
            &path,
            &env.roots().display(&path),
            snapshot,
            &scan,
            (&metadata, current.as_ref()),
            observed.map(|r| r.snapshot),
        ))
    }

    fn finish_scan(
        &self,
        path: &ResolvedPath,
        display: &str,
        snapshot: FileSnapshot,
        scan: &Scan,
        (before, after): (&Metadata, Option<&Metadata>),
        observed: Option<FileSnapshot>,
    ) -> ToolResult {
        let stable = before.len == snapshot.len
            && after.is_some_and(|now| {
                now.kind == FileKind::File && snapshot.metadata_matches(now.modified, now.len)
            });
        let version = snapshot.digest;
        if stable && !scan.windows.is_empty() {
            self.tracker
                .record_read(path, snapshot, ReadRange::MatchWindows);
        } else if let Some(previous) = observed
            && (!stable || !previous.same_contents(&snapshot))
        {
            // Never grant an edit on an empty result or invalidate a newer
            // record installed by a concurrent default read.
            self.tracker.mark_stale(path, &previous);
        }
        let complete = stable && scan.complete;
        let coverage = if complete {
            SourceCompleteness::Complete
        } else {
            SourceCompleteness::Incomplete
        };
        ToolResult::new(Vec::new())
            .with_structured(json!({
                "path": display,
                "source_version": version,
                "scan_complete": complete,
                "source_stable": stable,
                "scanned_lines": scan.lines,
                "windows": scan.windows,
            }))
            .with_execution(ExecutionStatus::Success, EffectCertainty::Known)
            .with_source(Some(version), coverage)
    }
}

fn failure(result: ToolResult) -> ToolResult {
    result.with_execution(ExecutionStatus::DomainFailure, EffectCertainty::Known)
}

fn unsupported() -> ToolResult {
    failure(ToolResult::error(
        "read.matches requires a UTF-8 text file. Use read for documents and images.",
    ))
}

struct Scan {
    lines: usize,
    complete: bool,
    windows: Vec<Value>,
}

// Half-open indices into the captured line offsets. Only the last selection
// can overlap the next one, since every hit asks for the same context.
struct Window {
    start: usize,
    end: usize,
    hits: Vec<LineNumber>,
}

impl Scan {
    fn run(
        source: &str,
        selection: &Selection,
        limits: ReadLimits,
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        let mut offsets = vec![0];
        let mut windows: Vec<Window> = Vec::new();
        let mut remaining_lines = limits.max_lines.min(DEFAULT_MAX_LINES);
        let mut remaining_bytes = limits.max_bytes.min(DEFAULT_MAX_BYTES).get();
        let mut context = 0;
        let mut after_long_line = 0;
        let mut pos = 0;
        while pos < source.len() && offsets.len() <= MAX_SCAN_LINES {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let index = offsets.len() - 1;
            let (line, next) = take_line(&source[pos..]);
            let end = pos + next;
            let hit = selection.patterns.iter().any(|p| line.contains(p));
            if line.chars().nth(limits.max_line_chars).is_some() {
                after_long_line = index + 1;
            }
            if hit || context > 0 {
                let first = if hit {
                    index.saturating_sub(selection.before)
                } else {
                    index
                };
                let extending = windows.last_mut().filter(|w| first < w.end || context > 0);
                let added = extending.as_ref().map_or(first, |w| w.end);
                let count = index + 1 - added;
                let bytes = ByteSize::from_len(end - offsets[added]).get();
                // Stop before this line. Every reported match then has its
                // exact window, clamped to the prefix the scan completed.
                if count > remaining_lines || bytes > remaining_bytes || added < after_long_line {
                    break;
                }
                remaining_lines -= count;
                remaining_bytes -= bytes;
                let number = LineNumber::FIRST.saturating_add(index as u64);
                if let Some(last) = extending {
                    last.end = index + 1;
                    if hit {
                        last.hits.push(number);
                    }
                } else {
                    windows.push(Window {
                        start: first,
                        end: index + 1,
                        hits: vec![number],
                    });
                }
                context = if hit { selection.after } else { context - 1 };
            }
            pos = end;
            offsets.push(pos);
        }
        let windows = windows
            .into_iter()
            .map(|w| {
                json!({
                    "start_line": LineNumber::FIRST.saturating_add(w.start as u64),
                    "end_line": LineNumber::FIRST.saturating_add((w.end - 1) as u64),
                    "match_lines": w.hits,
                    "text": &source[offsets[w.start]..offsets[w.end]],
                })
            })
            .collect();
        Ok(Self {
            lines: offsets.len() - 1,
            complete: pos == source.len(),
            windows,
        })
    }
}

/// Match the reader's LF, CRLF and lone CR line numbering. The length keeps
/// the original terminator in the selected source, outside the search text.
fn take_line(source: &str) -> (&str, usize) {
    let Some(end) = source.find(['\r', '\n']) else {
        return (source, source.len());
    };
    let next = end
        + if source[end..].starts_with("\r\n") {
            2
        } else {
            1
        };
    (&source[..end], next)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use verona_exec::local::LocalEnvironment;

    use super::*;
    use crate::state::FileStateTracker;

    #[tokio::test]
    async fn a_changed_source_is_incomplete_and_cannot_supersede_a_later_read() {
        let directory = tempfile::tempdir().unwrap();
        let env = LocalEnvironment::new(directory.path()).unwrap();
        let path = env.resolve(Path::new("file")).unwrap();
        fs::write(&path, b"hit").unwrap();
        let before = env.metadata(&path).await.unwrap();
        let tracker = Arc::new(FileStateTracker::new());
        let reader = ReadTool::new(Arc::clone(&tracker));
        let original = FileSnapshot::new(b"hit", before.modified);
        tracker.record_read(&path, original.clone(), ReadRange::Full);
        let selection = Selection::parse(json!({"path":"file","patterns":["hit"]})).unwrap();
        let scan = Scan::run(
            "hit",
            &selection,
            ReadLimits::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        fs::write(&path, b"changed").unwrap();
        let after = env.metadata(&path).await.unwrap();
        let result = reader.finish_scan(
            &path,
            "file",
            original.clone(),
            &scan,
            (&before, Some(&after)),
            Some(original.clone()),
        );
        let facts = result.observation();
        assert_eq!(facts.version, Some(original.digest));
        assert_eq!(facts.completeness, SourceCompleteness::Incomplete);
        let value = result.structured.unwrap();
        assert_eq!(value["scan_complete"], false);
        assert_eq!(value["source_stable"], false);
        assert_eq!(value["windows"][0]["text"], "hit");
        assert!(tracker.get(&path).unwrap().stale);

        let newer = FileSnapshot::new(b"changed", after.modified);
        tracker.record_read(&path, newer.clone(), ReadRange::Full);
        let _ = reader.finish_scan(
            &path,
            "file",
            original.clone(),
            &scan,
            (&before, None),
            Some(original),
        );
        let record = tracker.get(&path).unwrap();
        assert!(!record.stale);
        assert_eq!(record.snapshot, newer);
        assert!(record.range.is_full());
    }

    #[test]
    fn every_small_hit_set_agrees_with_independent_inclusive_ranges() {
        let token = CancellationToken::new();
        for mask in 0..64 {
            let hits: Vec<usize> = (1..=6).filter(|n| mask & (1 << (n - 1)) != 0).collect();
            let source: String = (1..=6)
                .map(|n| if hits.contains(&n) { "x\n" } else { ".\n" })
                .collect();
            for before in 0..=4 {
                for after in 0..=4 {
                    let selection = Selection {
                        path: "file".into(),
                        patterns: vec!["x".into()],
                        before,
                        after,
                    };
                    let scan =
                        Scan::run(&source, &selection, ReadLimits::default(), &token).unwrap();
                    let mut expected: Vec<(usize, usize, Vec<usize>)> = Vec::new();
                    for &hit in &hits {
                        let start = hit.saturating_sub(before).max(1);
                        let end = (hit + after).min(6);
                        if let Some(last) = expected.last_mut().filter(|w| w.1 >= start) {
                            last.1 = end;
                            last.2.push(hit);
                        } else {
                            expected.push((start, end, vec![hit]));
                        }
                    }
                    assert!(scan.complete);
                    assert_eq!(scan.lines, 6);
                    assert_eq!(scan.windows.len(), expected.len());
                    for (window, (start, end, lines)) in scan.windows.iter().zip(expected) {
                        assert_eq!(
                            window,
                            &json!({
                                "start_line":start,
                                "end_line":end,
                                "match_lines":lines,
                                "text":&source[2*(start-1)..2*end]
                            })
                        );
                    }
                }
            }
        }
    }
}
