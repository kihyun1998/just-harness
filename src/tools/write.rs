use serde_json::{Value, json};

use super::{
    Tool, ToolContext, ToolFuture, ToolOutput, path_and_target, path_key, push_lines, str_arg,
    write_whole,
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

    let existed = match std::fs::metadata(&path) {
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "{shown}: not a regular file, so nothing was written"
            ));
        }
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("{shown}: {e}")),
    };
    if existed {
        let bytes = std::fs::read(&path).map_err(|e| format!("{shown}: {e}"))?;
        if std::str::from_utf8(&bytes).is_err() {
            return Err(format!(
                "{shown}: not UTF-8 text, so nothing was written. write_file writes UTF-8 and \
                 does not convert a file's encoding: change the file with `shell` in its own \
                 encoding, or delete it first to replace it with UTF-8 text"
            ));
        }
    }
    write_whole(&path, content, &shown)?;
    Ok(ToolOutput::ok(format!(
        "{} {shown} ({} lines)",
        if existed { "Overwrote" } else { "Created" },
        content.lines().count()
    )))
}
