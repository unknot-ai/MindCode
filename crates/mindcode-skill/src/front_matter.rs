//! The YAML front matter of a `SKILL.md`, read as far as skills use it:
//! top-level keys with text values.

use std::collections::HashMap;

fn indented(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

/// A quoted or plain one-line value.
fn scalar(value: &str) -> String {
    if let Some(inner) = value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        let mut text = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some('n') => text.push('\n'),
                    Some('t') => text.push('\t'),
                    Some(other) => text.push(other),
                    None => {}
                },
                other => text.push(other),
            }
        }
        return text;
    }
    if let Some(inner) = value
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
    {
        return inner.replace("''", "'");
    }
    // A plain value ends where a comment starts.
    match value.find(" #") {
        Some(comment) => value[..comment].trim_end().to_string(),
        None => value.to_string(),
    }
}

/// The lines of a block (`|`) or folded (`>`) value put together.
fn block(lines: &[&str], literal: bool) -> String {
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.get(indent..).unwrap_or("").trim_end())
        .collect();
    let text = if literal {
        lines.join("\n")
    } else {
        // Folding joins lines with a space; an empty line is a line break.
        let mut text = String::new();
        for line in lines {
            match (line.is_empty(), text.is_empty() || text.ends_with('\n')) {
                (true, _) => text.push('\n'),
                (false, true) => text.push_str(line),
                (false, false) => {
                    text.push(' ');
                    text.push_str(line);
                }
            }
        }
        text
    };
    text.trim().to_string()
}

/// The text values of the top-level keys. Nested structures are skipped.
pub(crate) fn parse(text: &str) -> Result<HashMap<String, String>, String> {
    let mut lines = text.lines().map(|line| line.trim_end_matches('\r'));
    if lines.next() != Some("---") {
        return Err("the file does not start with front matter".into());
    }
    let mut body = Vec::new();
    loop {
        match lines.next() {
            Some("---") => break,
            Some(line) => body.push(line),
            None => return Err("the front matter is not closed".into()),
        }
    }

    let mut fields = HashMap::new();
    let mut index = 0;
    while index < body.len() {
        let line = body[index];
        index += 1;
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let entry = line.split_once(':').filter(|(key, rest)| {
            !indented(line) && !key.trim().is_empty() && (rest.is_empty() || rest.starts_with(' '))
        });
        let Some((key, rest)) = entry else {
            return Err(format!("front matter line `{line}` is not `key: value`"));
        };
        // Everything indented below belongs to this key.
        let start = index;
        while index < body.len() && (indented(body[index]) || body[index].trim().is_empty()) {
            index += 1;
        }
        let below = &body[start..index];
        let rest = rest.trim();
        let value = match rest.chars().next() {
            Some(style @ ('|' | '>')) => block(below, style == '|'),
            // A plain value may go on over indented lines.
            _ => {
                let more = below.iter().map(|line| line.trim());
                let parts: Vec<String> = std::iter::once(scalar(rest))
                    .chain(more.map(str::to_string))
                    .filter(|part| !part.is_empty())
                    .collect();
                parts.join(" ")
            }
        };
        fields.insert(key.trim().to_string(), value);
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_value_styles_skills_use() {
        let fields = parse(concat!(
            "---\r\n",
            "name: code-review   # the short name\r\n",
            "# a comment\n",
            "description: \"Review: a \\\"change\\\"\"\n",
            "single: 'it''s'\n",
            "folded: >-\n",
            "  Use when the user\n",
            "  asks for a review.\n",
            "\n",
            "  Second paragraph.\n",
            "literal: |\n",
            "    line one\n",
            "      line two\n",
            "plain: goes on\n",
            "  over two lines\n",
            "metadata:\n",
            "  author: someone\n",
            "license: MIT\n",
            "---\n",
            "body: not part of it\n",
        ))
        .unwrap();
        let field = |key: &str| fields.get(key).map(String::as_str);
        assert_eq!(field("name"), Some("code-review"));
        assert_eq!(field("description"), Some("Review: a \"change\""));
        assert_eq!(field("single"), Some("it's"));
        assert_eq!(
            field("folded"),
            Some("Use when the user asks for a review.\nSecond paragraph.")
        );
        assert_eq!(field("literal"), Some("line one\n  line two"));
        assert_eq!(field("plain"), Some("goes on over two lines"));
        assert_eq!(field("license"), Some("MIT"));
        assert_eq!(field("body"), None);
    }

    #[test]
    fn rejects_what_is_not_front_matter() {
        for (text, problem) in [
            ("# Title\n", "does not start with front matter"),
            ("", "does not start with front matter"),
            ("---\ndescription: x\n", "is not closed"),
            ("---\njust words\n---\n", "is not `key: value`"),
            ("---\n  indented: x\n---\n", "is not `key: value`"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(problem), "{text:?}: {error}");
        }
        assert!(parse("---\n---\n").unwrap().is_empty());
    }
}
