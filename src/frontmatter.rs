//! Minimal markdown frontmatter parser used for commands, agents and skills.
//!
//! A file that starts with a `---` line, has `key: value` lines, and a closing
//! `---` line gets those fields; the rest is the body. Nested `key: value`
//! lines are flattened (first occurrence of a key wins), and `- item` lines
//! are appended to the previous key. No frontmatter means the whole file is
//! the body.

use std::collections::BTreeMap;

/// Result of parsing a markdown document with optional frontmatter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    /// Frontmatter fields in sorted order.
    pub fields: BTreeMap<String, String>,
    /// Everything after the frontmatter, leading newlines trimmed.
    pub body: String,
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return trimmed[1..trimmed.len() - 1].to_string();
        }
    }
    trimmed.to_string()
}

/// Parse a markdown document.
pub fn parse(text: &str) -> Parsed {
    let text = text.replace("\r\n", "\n");
    let mut lines = text.lines().peekable();
    let opens = lines.peek().map(|line| line.trim() == "---").unwrap_or(false);
    if !opens {
        return Parsed {
            fields: BTreeMap::new(),
            body: text.trim_start().to_string(),
        };
    }
    lines.next();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut last_key: Option<String> = None;
    let mut closed = false;
    for line in lines.by_ref() {
        let trimmed = line.trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(key) = &last_key {
                let entry = fields.entry(key.clone()).or_default();
                if !entry.is_empty() {
                    entry.push_str(", ");
                }
                entry.push_str(item.trim());
            }
            continue;
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = unquote(value);
            if key.is_empty() {
                continue;
            }
            if key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                fields.entry(key.clone()).or_insert(value);
                last_key = Some(key);
            } else {
                last_key = None;
            }
        }
    }
    let body: String = lines.collect::<Vec<_>>().join("\n");
    if !closed {
        // An unterminated block is not frontmatter: treat the whole file as body.
        return Parsed {
            fields: BTreeMap::new(),
            body: text.trim_start().to_string(),
        };
    }
    Parsed {
        fields,
        body: body.trim_start().trim_end_matches('\n').to_string(),
    }
}

/// Split a comma (or whitespace) separated list value into trimmed items.
pub fn split_list(value: &str) -> Vec<String> {
    let parts: Vec<&str> = if value.contains(',') {
        value.split(',').collect()
    } else {
        value.split_whitespace().collect()
    };
    parts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fields_and_body() {
        let doc =
            "---\ndescription: \"Do the thing\"\nallowed-tools: Bash(git:*), Read\n---\nBody line one\nBody line two\n";
        let parsed = parse(doc);
        assert_eq!(parsed.fields["description"], "Do the thing");
        assert_eq!(parsed.fields["allowed-tools"], "Bash(git:*), Read");
        assert_eq!(parsed.body, "Body line one\nBody line two");
    }

    #[test]
    fn nested_and_list_values() {
        let doc = "---\nname: x\nmetadata:\n  source: claude-code\n  tags:\n    - a\n    - b\n---\nbody";
        let parsed = parse(doc);
        assert_eq!(parsed.fields["source"], "claude-code");
        assert_eq!(parsed.fields["tags"], "a, b");
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn no_frontmatter_and_unclosed_are_body() {
        let parsed = parse("# Title\ntext");
        assert!(parsed.fields.is_empty());
        assert_eq!(parsed.body, "# Title\ntext");
        let unclosed = parse("---\nkey: v\nstill body");
        assert!(unclosed.fields.is_empty());
        assert!(unclosed.body.starts_with("---"));
    }

    #[test]
    fn list_splitting() {
        assert_eq!(split_list("Bash(git:*), Read"), vec!["Bash(git:*)", "Read"]);
        assert_eq!(split_list("Read Write"), vec!["Read", "Write"]);
        assert!(split_list("  ").is_empty());
    }
}
