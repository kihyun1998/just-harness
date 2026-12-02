//! Tools the model can call, and the folder they work in.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;

use futures_util::FutureExt;
use serde_json::Value;

use crate::api;

mod edit;
mod read;
mod search;
mod shell;
mod write;

pub use edit::EditFile;
pub use read::{FileKind, ReadFile, file_kind, render_notebook};
pub use search::Search;
pub use shell::Shell;
pub use write::WriteFile;

/// What a tool call returns: what it says, and whether it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// The result for the model and the terminal. With [`blocks`](Self::blocks)
    /// it is for the terminal alone.
    pub content: String,
    /// When not empty, the result for the model in place of `content`.
    pub blocks: Vec<api::ContentBlock>,
    /// Text for the model that follows every result of the reply.
    pub after: Option<String>,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            blocks: Vec::new(),
            after: None,
            is_error: false,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            blocks: Vec::new(),
            after: None,
            is_error: true,
        }
    }

    /// This output as the `tool_result` answering the call `tool_use_id`.
    pub fn to_result(&self, tool_use_id: &str) -> api::ContentBlock {
        if self.blocks.is_empty() {
            api::ContentBlock::tool_result(tool_use_id, self.content.clone(), self.is_error)
        } else {
            api::ContentBlock::tool_result_blocks(tool_use_id, self.blocks.clone(), self.is_error)
        }
    }
}

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = ToolOutput> + Send + 'a>>;

pub trait Tool: Send + Sync {
    /// The definition sent to the API in `tools`.
    fn definition(&self) -> api::Tool;

    fn call<'a>(&'a self, input: &'a Value, ctx: &'a ToolContext) -> ToolFuture<'a>;

    /// Whether a call must be approved before it runs: true for tools that
    /// change something. It has no default.
    fn needs_approval(&self) -> bool;

    /// What the user sees before approving a call: by default the whole input.
    fn approval_preview(&self, input: &Value, _ctx: &ToolContext) -> String {
        serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string())
    }

    /// What an allow-for-the-session answer covers: by default this exact input.
    fn approval_key(&self, input: &Value) -> String {
        input.to_string()
    }
}

/// Whether the last part of `path` is `.env` or `.env.*` other than
/// `.env.example`, in any case of its letters. A name that is not UTF-8 is
/// compared byte for byte. Another name for the same file, such as an 8.3
/// short name on a Windows drive, is not caught.
pub fn is_secret_file(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.as_encoded_bytes().to_ascii_lowercase();
    (name == b".env" || name.starts_with(b".env.")) && name != b".env.example"
}

/// The working folder. Paths given to file tools resolve against it and may
/// not leave it, except into a folder [`allow`](Self::allow)ed besides it.
#[derive(Debug, Clone)]
pub struct ToolContext {
    root: PathBuf,
    allowed: Vec<PathBuf>,
}

impl ToolContext {
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self {
            root: root.as_ref().canonicalize()?,
            allowed: Vec::new(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Also allows `dir`, which must exist, and everything under it.
    pub fn allow(mut self, dir: impl AsRef<Path>) -> std::io::Result<Self> {
        self.allowed.push(dir.as_ref().canonicalize()?);
        Ok(self)
    }

    /// The folders allowed besides the working folder.
    pub fn allowed(&self) -> &[PathBuf] {
        &self.allowed
    }

    /// `path` as an absolute path inside the working folder or a folder
    /// allowed beside it, or the reason it is refused. Symlinks are followed for the part of the path that exists.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        let mut folded = PathBuf::new();
        for component in self.root.join(path).components() {
            match component {
                Component::ParentDir => {
                    folded.pop();
                }
                Component::CurDir => {}
                other => folded.push(other),
            }
        }
        let mut existing = folded.as_path();
        let mut rest = Vec::new();
        while existing.symlink_metadata().is_err() {
            match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_owned());
                    existing = parent;
                }
                _ => return Err(format!("{path}: cannot be resolved")),
            }
        }
        let mut resolved = existing
            .canonicalize()
            .map_err(|e| format!("{path}: {e}"))?;
        for name in rest.iter().rev() {
            resolved.push(name);
        }
        if !resolved.starts_with(&self.root)
            && !self.allowed.iter().any(|dir| resolved.starts_with(dir))
        {
            return Err(format!(
                "{path}: outside the working folder {}{}",
                self.root.display(),
                if self.allowed.is_empty() {
                    ""
                } else {
                    " and the folders allowed beside it"
                }
            ));
        }
        Ok(resolved)
    }

    /// [`resolve`](Self::resolve) for a file tool that reads or writes the
    /// file's contents: also refuses what [`is_secret_file`] names.
    pub fn resolve_file(&self, path: &str) -> Result<PathBuf, String> {
        let resolved = self.resolve(path)?;
        if is_secret_file(&resolved) {
            return Err(format!("{path}: refused, `.env` files may hold secrets"));
        }
        Ok(resolved)
    }

    /// `path` relative to the working folder, for messages to the model.
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

/// The tools of one agent, looked up by name.
#[derive(Default)]
pub struct ToolSet {
    tools: Vec<(String, Box<dyn Tool>)>,
}

impl ToolSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.push((tool.definition().name, Box::new(tool)));
        self
    }

    pub fn definitions(&self) -> Vec<api::Tool> {
        self.tools.iter().map(|(_, t)| t.definition()).collect()
    }

    /// Whether the tool called `name` needs approval; false for an unknown name.
    pub fn needs_approval(&self, name: &str) -> bool {
        self.tools
            .iter()
            .any(|(n, tool)| n == name && tool.needs_approval())
    }

    /// The preview and session key for a call to `name`; for an unknown name,
    /// the input itself.
    pub fn approval_view(&self, name: &str, input: &Value, ctx: &ToolContext) -> (String, String) {
        match self.tools.iter().find(|(n, _)| n == name) {
            Some((_, tool)) => (tool.approval_preview(input, ctx), tool.approval_key(input)),
            None => (input.to_string(), input.to_string()),
        }
    }

    /// Runs the tool called `name`. An unknown name, and a tool that
    /// panics, give an error result.
    pub async fn call(&self, name: &str, input: &Value, ctx: &ToolContext) -> ToolOutput {
        match self.tools.iter().find(|(n, _)| n == name) {
            Some((_, tool)) => match AssertUnwindSafe(tool.call(input, ctx)).catch_unwind().await {
                Ok(output) => output,
                Err(panic) => {
                    let reason = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown cause".into());
                    ToolOutput::error(format!("Error: tool '{name}' panicked: {reason}"))
                }
            },
            None => ToolOutput::error(format!("Error: Tool '{name}' not found")),
        }
    }
}

/// The five built-in tools.
pub fn builtin() -> ToolSet {
    ToolSet::new()
        .with(ReadFile)
        .with(EditFile)
        .with(WriteFile)
        .with(Shell)
        .with(Search)
}

fn path_and_target(input: &Value, ctx: &ToolContext) -> String {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    match ctx.resolve(path) {
        Ok(resolved) if ctx.display(&resolved) != path => {
            format!("{path} -> {}", ctx.display(&resolved))
        }
        _ => path.to_string(),
    }
}

fn path_key(input: &Value) -> String {
    input
        .get("path")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| input.to_string())
}

fn push_lines(out: &mut String, prefix: &str, text: &str) {
    for line in text.lines() {
        out.push_str(&format!("\n{prefix} {line}"));
    }
}

fn write_whole(path: &Path, content: &str, shown: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{shown}: {e}"))?;
    }
    std::fs::write(path, content).map_err(|e| format!("{shown}: {e}"))
}

/// The string argument `key`, or why it is missing.
fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

/// The optional string argument `key`.
fn opt_str_arg<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("argument `{key}` must be a string")),
    }
}

/// The optional non-negative integer argument `key`.
fn u64_arg(input: &Value, key: &str) -> Result<Option<u64>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("argument `{key}` must be a non-negative integer")),
    }
}
