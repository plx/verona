// Copyright 2025 OpenAI. Licensed under Apache-2.0.
// Adapted for Verona from openai/codex. See UPSTREAM.md for the revision and modifications.
use verona_tools_fs::text::{LineEnding, LineEndingCounts};

pub(super) type Replacement = (usize, usize, Vec<String>);

struct SourceLine {
    text: String,
    ending: Option<LineEnding>,
}

pub(super) struct SourceFile {
    lines: Vec<SourceLine>,
    preferred_ending: LineEnding,
}

impl SourceFile {
    /// Splits contents into logical lines while retaining each line ending.
    ///
    /// The file's most common ending becomes the preferred style for inserted
    /// lines, the rule the edit tool uses. Ties go to LF, then CRLF, and files
    /// without an ending default to LF.
    pub(super) fn parse(contents: &str) -> Self {
        let mut lines = Vec::new();
        let mut line_start = 0;
        let mut cursor = 0;

        while cursor < contents.len() {
            let (ending, ending_len) = match contents.as_bytes()[cursor] {
                b'\r' if contents.as_bytes().get(cursor + 1) == Some(&b'\n') => {
                    (LineEnding::CrLf, 2)
                }
                b'\r' => (LineEnding::Cr, 1),
                b'\n' => (LineEnding::Lf, 1),
                _ => {
                    cursor += 1;
                    continue;
                }
            };
            lines.push(SourceLine {
                text: contents[line_start..cursor].to_string(),
                ending: Some(ending),
            });
            cursor += ending_len;
            line_start = cursor;
        }

        if line_start < contents.len() {
            lines.push(SourceLine {
                text: contents[line_start..].to_string(),
                ending: None,
            });
        }

        Self {
            lines,
            preferred_ending: LineEndingCounts::count(contents)
                .dominant()
                .unwrap_or_default(),
        }
    }

    pub(super) fn line_texts(&self) -> Vec<String> {
        self.lines.iter().map(|line| line.text.clone()).collect()
    }

    /// Rebuilds the file from source-ordered, non-overlapping replacements.
    ///
    /// Unchanged lines retain their original endings. Inserted lines, and an
    /// unchanged line that had no ending, use the file's most common ending
    /// (see [`SourceFile::parse`]). Every resulting line receives an ending to
    /// match apply-patch's historical trailing-newline behavior.
    pub(super) fn apply_replacements(&mut self, replacements: &[Replacement]) {
        let mut source_lines = std::mem::take(&mut self.lines).into_iter();
        let mut new_lines = Vec::new();
        let mut source_index = 0;

        for (start_idx, old_len, new_segment) in replacements {
            debug_assert!(*start_idx >= source_index);
            for line in source_lines.by_ref().take(*start_idx - source_index) {
                new_lines.push(line);
            }
            for _ in source_lines.by_ref().take(*old_len) {}
            new_lines.extend(new_segment.iter().map(|text| SourceLine {
                text: text.clone(),
                ending: Some(self.preferred_ending),
            }));
            source_index = start_idx + old_len;
        }
        new_lines.extend(source_lines);
        self.lines = new_lines;

        // Updates have historically added a trailing newline. This also gives
        // an unterminated last line an ending if an insertion moved it inward.
        for line in &mut self.lines {
            line.ending.get_or_insert(self.preferred_ending);
        }
    }

    pub(super) fn into_contents(self) -> String {
        let mut contents = String::new();
        for line in self.lines {
            contents.push_str(&line.text);
            if let Some(ending) = line.ending {
                contents.push_str(ending.as_str());
            }
        }
        contents
    }
}

#[cfg(test)]
mod tests {
    use super::SourceFile;

    /// Inserts the line `x` after the first line of `contents`.
    fn insert_second_line(contents: &str) -> String {
        let mut file = SourceFile::parse(contents);
        file.apply_replacements(&[(1, 0, vec!["x".to_owned()])]);
        file.into_contents()
    }

    #[test]
    fn an_inserted_line_takes_the_most_common_ending() {
        assert_eq!(insert_second_line("a\r\nb\nc\n"), "a\r\nx\nb\nc\n");
        assert_eq!(insert_second_line("a\nb\r\nc\r\n"), "a\nx\r\nb\r\nc\r\n");
    }

    #[test]
    fn a_tie_between_endings_goes_to_lf() {
        assert_eq!(insert_second_line("a\r\nb\n"), "a\r\nx\nb\n");
    }

    #[test]
    fn a_file_with_only_cr_endings_inserts_cr() {
        assert_eq!(insert_second_line("a\rb\r"), "a\rx\rb\r");
    }

    #[test]
    fn a_file_without_line_endings_inserts_lf() {
        assert_eq!(insert_second_line("a"), "a\nx\n");
    }

    #[test]
    fn an_unterminated_last_line_takes_the_most_common_ending() {
        let mut file = SourceFile::parse("a\nb\r\nc\r\nd");
        file.apply_replacements(&[(4, 0, vec!["x".to_owned()])]);
        assert_eq!(file.into_contents(), "a\nb\r\nc\r\nd\r\nx\r\n");
    }
}
