use serde_json::{Value, json};

use super::{
    FileSeen, Tool, ToolContext, ToolFuture, ToolOutput, bool_arg, existing_text,
    modified_since_seen, path_and_target, path_key, push_lines, str_arg, write_whole,
};
use crate::api;

/// Replaces one exact occurrence of a string in a file, or every one.
pub struct EditFile;

impl Tool for EditFile {
    fn definition(&self) -> api::Tool {
        api::Tool {
            name: "edit_file".into(),
            description: "Replace `old_string` with `new_string` in a file in the working folder. \
                          `old_string` must match the file exactly, whitespace included, and must \
                          occur exactly once; include surrounding lines to make it unique, or set \
                          `replace_all` to replace every occurrence. To create a file, or fill an \
                          empty one, give an empty `old_string`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the working folder" },
                    "old_string": { "type": "string", "description": "Exact text to replace" },
                    "new_string": { "type": "string", "description": "Text to put in its place" },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence of `old_string`, not just one (default false)" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
            cache_control: None,
        }
    }

    fn call<'a>(&'a self, input: &'a Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move { edit(input, ctx).unwrap_or_else(ToolOutput::error) })
    }

    fn needs_approval(&self) -> bool {
        true
    }

    /// The path, and the file it resolves to when that differs, then the old
    /// text as `- ` lines and the new as `+ ` lines.
    fn approval_preview(&self, input: &Value, ctx: &ToolContext) -> String {
        let field = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("");
        let mut out = path_and_target(input, ctx);
        if field("old_string").is_empty() {
            out.push_str("\n(new or empty file)");
        }
        if input.get("replace_all") == Some(&Value::Bool(true)) {
            out.push_str("\n(every occurrence)");
        }
        push_lines(&mut out, "-", field("old_string"));
        push_lines(&mut out, "+", field("new_string"));
        out
    }

    fn approval_key(&self, input: &Value) -> String {
        path_key(input)
    }
}

const CHANGED_NOTE: &str = " (note: the file had been modified on disk since you last read it \
     \u{2014} the edit applied cleanly, but the file contains other changes not in your context. \
     Read it before edits that depend on surrounding content.)";

fn edit(input: &Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = ctx.resolve_file(str_arg(input, "path")?)?;
    let old = str_arg(input, "old_string")?;
    let new = str_arg(input, "new_string")?;
    let replace_all = bool_arg(input, "replace_all")?.unwrap_or(false);
    let shown = ctx.display(&path);

    if old == new {
        return Err(format!(
            "{shown}: no changes to make: `old_string` and `new_string` are exactly the same"
        ));
    }
    let content = existing_text(&path, &shown, "edit_file")?;
    if old.is_empty() {
        if content.as_deref().is_some_and(|c| !c.trim().is_empty()) {
            return Err(format!(
                "{shown}: exists and is not empty; give the text to replace in `old_string`"
            ));
        }
        write_whole(&path, new, &shown)?;
        return Ok(
            ToolOutput::ok(format!("Wrote {shown} ({} lines)", new.lines().count()))
                .with_seen(FileSeen::now(&path, Some(new.as_bytes()))),
        );
    }
    let Some(content) = content else {
        return Err(format!(
            "{shown}: no such file; an empty `old_string` creates it"
        ));
    };

    let found = find(&content, old, new);
    let starts: Vec<usize> = match &found {
        Some((actual, _)) => content
            .match_indices(actual.as_str())
            .map(|(i, _)| i)
            .collect(),
        None => Vec::new(),
    };
    let applies = starts.len() == 1 || (replace_all && !starts.is_empty());
    let changed = ctx.changed_since_seen(&path, content.as_bytes());
    if changed && !applies {
        return Err(modified_since_seen(&shown));
    }
    let Some((old, new)) = found else {
        return Err(format!("{shown}: `old_string` not found"));
    };
    let (updated, summary) = match starts.len() {
        1 => (
            content.replacen(&old, &new, 1),
            format!(
                "Edited {shown} ({} lines -> {} lines)",
                old.lines().count(),
                new.lines().count()
            ),
        ),
        n if replace_all => (
            content.replace(&old, &new),
            format!(
                "Edited {shown}: all {n} occurrences ({} lines -> {} lines each)",
                old.lines().count(),
                new.lines().count()
            ),
        ),
        n => {
            let lines: Vec<String> = starts
                .iter()
                .take(2)
                .map(|&i| format!("line {}", content[..i].matches('\n').count() + 1))
                .collect();
            return Err(format!(
                "{shown}: `old_string` has {n} matches (at {}{}); add surrounding lines to make \
                 it unique, or set `replace_all` to replace every occurrence",
                lines.join(", "),
                if n > 2 { ", ..." } else { "" }
            ));
        }
    };
    std::fs::write(&path, &updated).map_err(|e| format!("{shown}: {e}"))?;
    let note = if changed { CHANGED_NOTE } else { "" };
    Ok(ToolOutput::ok(format!("{summary}{note}"))
        .with_seen(FileSeen::now(&path, Some(updated.as_bytes()))))
}

fn find(content: &str, old: &str, new: &str) -> Option<(String, String)> {
    let crlf = |text: &str| text.replace("\r\n", "\n").replace('\n', "\r\n");
    let mut candidates = vec![(old.to_string(), new.to_string())];
    if old.contains('\n') {
        candidates.push((crlf(old), crlf(new)));
    }
    candidates.iter().find_map(|(old, new)| {
        let actual = find_quoted(content, old)?;
        let new = with_quotes_of(old, &actual, new);
        Some((actual, new))
    })
}

fn find_quoted(content: &str, old: &str) -> Option<String> {
    if content.contains(old) {
        return Some(old.to_string());
    }
    let straight = straight_quotes(content);
    let at = straight.find(&straight_quotes(old))?;
    let skip = straight[..at].chars().count();
    Some(
        content
            .chars()
            .skip(skip)
            .take(old.chars().count())
            .collect(),
    )
}

fn straight_quotes(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            c => c,
        })
        .collect()
}

fn with_quotes_of(old: &str, actual: &str, new: &str) -> String {
    if old == actual {
        return new.to_string();
    }
    let doubles = actual.contains(['\u{201C}', '\u{201D}']);
    let singles = actual.contains(['\u{2018}', '\u{2019}']);
    let mut before = None;
    new.chars()
        .map(|c| {
            let opens = before.is_none_or(|b| {
                matches!(
                    b,
                    ' ' | '\t' | '\n' | '\r' | '(' | '[' | '{' | '\u{2014}' | '\u{2013}'
                )
            });
            before = Some(c);
            match c {
                '"' if doubles && opens => '\u{201C}',
                '"' if doubles => '\u{201D}',
                '\'' if singles && opens => '\u{2018}',
                '\'' if singles => '\u{2019}',
                c => c,
            }
        })
        .collect()
}
