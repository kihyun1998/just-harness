//! Tools the model can call, and the folder they work in.

use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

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
    /// The file the call read or wrote, as it was then; [`ToolSet::call`]
    /// records it in the [`ToolContext`].
    pub seen: Option<FileSeen>,
    /// The file the call wrote.
    pub written: Option<FileWritten>,
}

/// A file as a tool wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWritten {
    /// The file, resolved.
    pub path: PathBuf,
    /// Its whole content.
    pub text: String,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            blocks: Vec::new(),
            after: None,
            is_error: false,
            seen: None,
            written: None,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            blocks: Vec::new(),
            after: None,
            is_error: true,
            seen: None,
            written: None,
        }
    }

    /// This output, saying it read or wrote the file `seen`.
    pub fn with_seen(self, seen: Option<FileSeen>) -> Self {
        Self { seen, ..self }
    }

    /// This output, saying it wrote the file at `path` with `text`, its whole
    /// content now.
    pub fn with_written(self, path: &Path, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            seen: FileSeen::written(path, text.as_bytes()),
            written: Some(FileWritten {
                path: path.to_path_buf(),
                text,
            }),
            ..self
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

/// A file as a tool last saw it: read by `read_file`, or written by
/// `edit_file` or `write_file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSeen {
    /// The file, resolved.
    pub path: PathBuf,
    /// Its modification time then.
    pub modified: SystemTime,
    /// The [`content_hash`] of the whole file, when the tool saw all of it.
    pub hash: Option<u64>,
    /// Whether `read_file` stopped at its own line or byte limit; a
    /// compaction forgets such a record.
    pub cut: bool,
}

impl FileSeen {
    /// The file at `path` as written with `content`, its whole content now;
    /// `None` when its modification time cannot be read.
    pub fn written(path: &Path, content: &[u8]) -> Option<Self> {
        Some(Self {
            path: path.to_path_buf(),
            modified: modified(path)?,
            hash: Some(content_hash(content)),
            cut: false,
        })
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The 64-bit FNV-1a hash of `bytes` with each `\r\n` taken as `\n`, the
/// same in every build.
pub fn content_hash(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .enumerate()
        .filter(|&(i, &byte)| !(byte == b'\r' && bytes.get(i + 1) == Some(&b'\n')))
        .fold(0xcbf2_9ce4_8422_2325, |hash, (_, &byte)| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The working folder. Paths given to file tools resolve against it and may
/// not leave it, except into a folder [`allow`](Self::allow)ed besides it.
/// It also holds the files the tools have seen ([`FileSeen`]), which its
/// clones share.
#[derive(Debug, Clone)]
pub struct ToolContext {
    root: PathBuf,
    allowed: Vec<PathBuf>,
    seen: Arc<Mutex<HashMap<PathBuf, FileSeen>>>,
}

impl ToolContext {
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self {
            root: root.as_ref().canonicalize()?,
            allowed: Vec::new(),
            seen: Arc::default(),
        })
    }

    /// Records that a tool saw `seen.path` as it was at `seen.modified`.
    pub fn record_seen(&self, seen: &FileSeen) {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(seen.path.clone(), seen.clone());
    }

    /// How a tool last saw the file `path` resolves to, if one has.
    pub fn last_seen(&self, path: &Path) -> Option<FileSeen> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .cloned()
    }

    /// Forgets the records of reads `read_file` cut short, as a compaction
    /// does.
    pub fn forget_cut(&self) {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, seen| !seen.cut);
    }

    fn changed_since_seen(&self, path: &Path, content: &[u8]) -> bool {
        self.last_seen(path).is_some_and(|seen| match seen.hash {
            Some(hash) => hash != content_hash(content),
            None => modified(path).is_some_and(|now| now > seen.modified),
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

    /// Runs the tool called `name`, and records in `ctx` the file it says it
    /// saw. An unknown name, and a tool that panics, give an error result.
    pub async fn call(&self, name: &str, input: &Value, ctx: &ToolContext) -> ToolOutput {
        match self.tools.iter().find(|(n, _)| n == name) {
            Some((_, tool)) => match AssertUnwindSafe(tool.call(input, ctx)).catch_unwind().await {
                Ok(output) => {
                    if let Some(seen) = &output.seen {
                        ctx.record_seen(seen);
                    }
                    output
                }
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

fn whole_file_note(input: &Value, ctx: &ToolContext) -> String {
    let path = input.get("path").and_then(Value::as_str).unwrap_or("");
    let Ok(resolved) = ctx.resolve(path) else {
        return String::new();
    };
    match std::fs::metadata(resolved) {
        Ok(meta) if meta.is_file() => format!("\n(overwrites the file's {} bytes)", meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "\n(new file)".into(),
        _ => String::new(),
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

fn existing_text(path: &Path, shown: &str, tool: &str) -> Result<Option<String>, String> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(format!(
                "{shown}: not a regular file, so nothing was written"
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{shown}: {e}")),
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{shown}: {e}"))?;
    String::from_utf8(bytes).map(Some).map_err(|_| {
        format!(
            "{shown}: not UTF-8 text, so nothing was written. {tool} writes UTF-8 and does not \
             convert a file's encoding: change the file with `shell` in its own encoding, or \
             delete it first to replace it with UTF-8 text"
        )
    })
}

fn modified_since_seen(shown: &str) -> String {
    format!(
        "{shown}: modified since it was read, either by the user or by a linter. Read it again \
         before attempting to write it."
    )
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

fn bool_arg(input: &Value, key: &str) -> Result<Option<bool>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("argument `{key}` must be true or false")),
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
