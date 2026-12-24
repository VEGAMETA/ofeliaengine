//! Lossless locations for table editing. The same Fluent parser owns the grammar.
use fluent_syntax::{ast, parser};

/// One top-level message or term, including all its attributes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    /// Fluent id, with the leading minus for terms.
    pub key: String,
    /// Byte range of the right-hand side, including indented continuation lines.
    pub value: std::ops::Range<usize>,
}

/// Index a valid Fluent file without reserializing its comments or spacing.
///
/// # Errors
/// A syntax error, with the offending byte offset.
///
/// ```
/// let text = "hello = Hello!\n";
/// let entries = engine_loc::source_entries(text)?;
/// assert_eq!(&text[entries[0].value.clone()], "Hello!");
/// # Ok::<(), String>(())
/// ```
pub fn source_entries(text: &str) -> Result<Vec<SourceEntry>, String> {
    let raw = text.strip_prefix('\u{feff}').unwrap_or(text);
    let parsed = parser::parse(raw).map_err(|(_, errors)| {
        errors.first().map_or_else(
            || String::from("Invalid Fluent source"),
            |e| format!("{} at byte {}", e.kind, e.pos.start),
        )
    })?;
    let mut entries = Vec::new();
    for entry in parsed.body {
        let (id, term) = match entry {
            ast::Entry::Message(m) => (m.id.name, false),
            ast::Entry::Term(t) => (t.id.name, true),
            _ => continue,
        };
        // Identifiers borrow the input, including when a message has no main value.
        let at = id.as_ptr() as usize - text.as_ptr() as usize + id.len();
        let eq = text[at..].find('=').ok_or("Missing assignment")? + at + 1;
        let mut end = eq;
        for (i, line) in text[eq..].split_inclusive('\n').enumerate() {
            if i > 0 && !line.starts_with([' ', '\t', '\r', '\n', '}']) {
                break;
            }
            end += line.len();
        }
        let value = &text[eq..end];
        let start = eq + value.len() - value.trim_start_matches([' ', '\t']).len();
        let end = eq + value.trim_end_matches(['\r', '\n', ' ', '\t']).len();
        entries.push(SourceEntry {
            key: if term { format!("-{id}") } else { id.into() },
            value: start..end.max(start),
        });
    }
    Ok(entries)
}

#[test]
fn spans_preserve_utf8_bom_comments_crlf_terms_attributes_and_selectors() -> Result<(), String> {
    let text = "\u{feff}# Title\r\nhi = Привет\r\n    .hint = Мир\r\n\r\n# Count\r\ncount = { $n ->\r\n    [one] One\r\n   *[other] Many\r\n}\r\n-brand = Ofelia\r\n";
    let rows = source_entries(text)?;
    assert_eq!(&text[rows[0].value.clone()], "Привет\r\n    .hint = Мир");
    assert!(text[rows[1].value.clone()].ends_with('}'));
    assert_eq!(rows[2].key, "-brand");
    assert!(source_entries("broken = {").is_err());
    Ok(())
}
