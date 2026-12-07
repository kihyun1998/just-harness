use serde_json::{Value, json};

use super::{
    FileKind, FileSeen, Tool, ToolContext, ToolFuture, ToolOutput, existing_text, file_kind,
    modified_since_seen, path_and_target, path_key, push_lines, str_arg, write_whole,
};
use crate::api;

/// Creates a file, or overwrites one whole, with the content given.
pub struct WriteFile;

impl Tool for WriteFile {
    fn definition(&self) -> api::Tool {
        api::Tool {
            name: "write_file".into(),
            description: "Create a file in the working folder, with the folders above it, or \
                          overwrite an existing file whole with `content`. It does not append or \
                          merge. For a change to part of a file, use edit_file."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the working folder" },
                    "content": { "type": "string", "description": "The whole content of the file" }
                },
                "required": ["path", "content"]
            }),
            cache_control: None,
        }
    }

    fn call<'a>(&'a self, input: &'a Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move { write(input, ctx).unwrap_or_else(ToolOutput::error) })
    }

    fn needs_approval(&self) -> bool {
        true
    }

    /// The path, and the file it resolves to when that differs, then whether
    /// the file is new or how many bytes it holds now, then the new content as
    /// `+ ` lines.
    fn approval_preview(&self, input: &Value, ctx: &ToolContext) -> String {
        let path = input.get("path").and_then(Value::as_str).unwrap_or("");
        let mut out = path_and_target(input, ctx);
        if let Ok(resolved) = ctx.resolve(path) {
            match std::fs::metadata(&resolved) {
                Ok(meta) if meta.is_file() => {
                    out.push_str(&format!("\n(overwrites the file's {} bytes)", meta.len()));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    out.push_str("\n(new file)");
                }
                Err(_) => {}
            }
        }
        push_lines(
            &mut out,
            "+",
            input.get("content").and_then(Value::as_str).unwrap_or(""),
        );
        out
    }

    fn approval_key(&self, input: &Value) -> String {
        path_key(input)
    }
}

fn write(input: &Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = ctx.resolve_file(str_arg(input, "path")?)?;
    let content = str_arg(input, "content")?;
    let shown = ctx.display(&path);

    let existing = existing_text(&path, &shown, "write_file")?;
    if let Some(existing) = &existing {
        if ctx.last_seen(&path).is_none() && file_kind(&path) == FileKind::Notebook {
            return Err(format!(
                "{shown}: a notebook that has not been read yet. Read it first before writing \
                 to it."
            ));
        }
        if ctx.changed_since_seen(&path, existing.as_bytes()) {
            return Err(modified_since_seen(&shown));
        }
    }
    write_whole(&path, content, &shown)?;
    Ok(ToolOutput::ok(format!(
        "{} {shown} ({} lines)",
        if existing.is_some() {
            "Overwrote"
        } else {
            "Created"
        },
        content.lines().count()
    ))
    .with_seen(FileSeen::now(&path, Some(content.as_bytes()))))
}
