//! Single-pass rendering of Claude command argument placeholders (#238).

#[derive(Debug, Clone)]
pub(crate) struct Arguments {
    pub body: String,
    pub names: Vec<String>,
}

enum Placeholder {
    All,
    Index(Option<usize>),
    Named(usize),
}

impl Arguments {
    fn placeholder(&self, after: &str) -> Option<(usize, Placeholder)> {
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        let count = digits(after);
        if count > 0 {
            return Some((count, Placeholder::Index(after[..count].parse().ok())));
        }
        let count = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let word = &after[..count];
        if word == "ARGUMENTS" {
            if let Some(subscript) = after[count..].strip_prefix('[') {
                let end = digits(subscript);
                if end > 0 && subscript[end..].starts_with(']') {
                    return Some((
                        count + end + 2,
                        Placeholder::Index(subscript[..end].parse().ok()),
                    ));
                }
            }
            Some((count, Placeholder::All))
        } else {
            self.names
                .iter()
                .position(|name| name == word)
                .map(|position| (count, Placeholder::Named(position)))
        }
    }

    pub(crate) fn render(&self, args: &[String], input: &str) -> String {
        let mut result = String::with_capacity(self.body.len());
        let mut rest = self.body.as_str();
        let mut used = false;
        while let Some((before, after)) = rest.split_once('$') {
            let Some((size, placeholder)) = self.placeholder(after) else {
                result.push_str(before);
                result.push('$');
                rest = after;
                continue;
            };
            let escaped = before.ends_with('\\') && !before.ends_with("\\\\");
            if escaped {
                result.push_str(&before[..before.len() - 1]);
            } else {
                result.push_str(before);
            }
            let value = if escaped {
                None
            } else {
                match placeholder {
                    Placeholder::All => Some(input),
                    Placeholder::Index(index) => {
                        index.and_then(|i| args.get(i)).map(String::as_str)
                    }
                    Placeholder::Named(i) => Some(args.get(i).map_or("", String::as_str)),
                }
            };
            if let Some(value) = value {
                result.push_str(value);
                used = true;
            } else {
                result.push('$');
                result.push_str(&after[..size]);
            }
            rest = &after[size..];
        }
        result.push_str(rest);
        if !used && !input.is_empty() {
            result.push_str("\n\nARGUMENTS: ");
            result.push_str(input);
        }
        result
    }
}
