//! A conversation kept on disk as JSONL, and read back to resume it.
//!
//! The first line is `{"type":"session", ...SessionMeta}`. Each later line is
//! `{"type":"message","message":<MessageParam>}` or
//! `{"type":"drop","keep":<n>}`, which cuts the history back to its first `n`
//! messages, or `{"type":"clear","before":<n>}`, which clears the tool results
//! before message `n` as [`clear_before`] does, or
//! `{"type":"compact","summary":<text>}`, which replaces the history with
//! [`compacted`]`(summary)`, or `{"type":"prompt",...Prompt}`, the system
//! prompt and tool definitions the requests carry from there on, or
//! `{"type":"cwd","cwd":<folder>}`, the working folder it runs in from there on,
//! or `{"type":"context","files":[<ContextFile>]}`, the files the project
//! context carries from there on, or `{"type":"block_removed",...RemovedBlock}`,
//! a block taken out as [`replace_block`] does, or
//! `{"type":"seen","path":<file>,"modified":<nanoseconds since the Unix epoch>,"hash":<n>,"cut":true}`,
//! a file a tool saw ([`FileSeen`]), `hash` only when it saw all of it and
//! `cut` only when `read_file` cut it short.

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{BlockKind, ContentBlock, MessageParam, Role};
use crate::clearing::{RemovedBlock, clear_before, replace_block};
use crate::compaction::{TouchedFiles, compacted};
use crate::memory::ContextFile;
use crate::tools::FileSeen;

/// The format version written to new files; files with a higher one are refused.
pub const FORMAT_VERSION: u32 = 8;

/// The first line of a session file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub version: u32,
    pub id: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
    /// The working folder the session ran in.
    pub cwd: String,
    pub model: String,
}

/// The system prompt and tool definitions a session's requests carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub system: Vec<ContentBlock>,
    pub tools: Vec<crate::api::Tool>,
}

/// An open session file that messages are appended to. It holds a lock on
/// the file until it is dropped, so no other `SessionLog` opens the file.
pub struct SessionLog {
    path: PathBuf,
    file: File,
}

impl SessionLog {
    /// Creates `<dir>/<id>.jsonl`, and `dir` if needed, and writes `meta` as
    /// its first line. Folders it creates are mode 0700 and the file 0600. An
    /// existing file is not overwritten.
    pub fn create(dir: &Path, meta: &SessionMeta) -> std::io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let path = dir.join(format!("{}.jsonl", meta.id));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        lock(&file, &path)?;
        let mut log = Self { path, file };
        let mut line = serde_json::to_value(meta)?;
        line["type"] = json!("session");
        log.write_line(&line)?;
        Ok(log)
    }

    /// Opens an existing session file to append to it. A file whose last
    /// line has no line end gets one first. A file another `SessionLog`
    /// holds is refused with [`ErrorKind::WouldBlock`], and nothing is
    /// written to it.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let mut log = Self {
            path: path.to_path_buf(),
            file: open_locked(path)?,
        };
        log.end_last_line()?;
        Ok(log)
    }

    /// Opens a session file to continue it: locks it, reads it as [`load`]
    /// does, and only then gives a cut last line its line end, as
    /// [`open`](Self::open) does, and records the cut and the repair it found.
    /// A file another `SessionLog` holds is refused before it is read, and a
    /// file [`load`] refuses is left as it was.
    pub fn resume(path: &Path) -> std::io::Result<(Self, Loaded)> {
        let file = open_locked(path)?;
        let loaded = read_session(path, &file)?;
        let mut log = Self {
            path: path.to_path_buf(),
            file,
        };
        log.end_last_line()?;
        if let Some(at) = loaded.cut_at {
            log.drop_to(at)?;
        }
        if let Some(repair) = &loaded.repair {
            log.append(repair)?;
        }
        Ok((log, loaded))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn end_last_line(&mut self) -> std::io::Result<()> {
        let mut last = [0u8; 1];
        let cut = self.file.seek(SeekFrom::End(-1)).is_ok()
            && self.file.read_exact(&mut last).is_ok()
            && last[0] != b'\n';
        if cut {
            self.file.write_all(b"\n")?;
        }
        Ok(())
    }

    /// Appends one message.
    pub fn append(&mut self, message: &MessageParam) -> std::io::Result<()> {
        self.write_line(&json!({ "type": "message", "message": message }))
    }

    /// Records that the history was cut back to its first `keep` messages.
    pub fn drop_to(&mut self, keep: usize) -> std::io::Result<()> {
        self.write_line(&json!({ "type": "drop", "keep": keep }))
    }

    /// Records that the history's tool results before message `before`
    /// were cleared ([`clear_before`]).
    pub fn record_clear(&mut self, before: usize) -> std::io::Result<()> {
        self.write_line(&json!({ "type": "clear", "before": before }))
    }

    /// Records that the history was compacted into `summary` ([`compacted`]).
    pub fn record_compact(&mut self, summary: &str) -> std::io::Result<()> {
        self.write_line(&json!({ "type": "compact", "summary": summary }))
    }

    /// Records that the session runs in the working folder `cwd` from here on.
    pub fn record_cwd(&mut self, cwd: &str) -> std::io::Result<()> {
        self.write_line(&json!({ "type": "cwd", "cwd": cwd }))
    }

    /// Records the prompt the session's requests carry from here on.
    pub fn record_prompt(&mut self, prompt: &Prompt) -> std::io::Result<()> {
        let mut line = serde_json::to_value(prompt)?;
        line["type"] = json!("prompt");
        self.write_line(&line)
    }

    /// Records the files the project context carries from here on.
    pub fn record_context(&mut self, files: &[ContextFile]) -> std::io::Result<()> {
        self.write_line(&json!({ "type": "context", "files": files }))
    }

    /// Records that a block was taken out of the history ([`replace_block`]).
    pub fn record_block_removed(&mut self, removed: &RemovedBlock) -> std::io::Result<()> {
        let mut line = serde_json::to_value(removed)?;
        line["type"] = json!("block_removed");
        self.write_line(&line)
    }

    /// Records that a tool saw a file ([`FileSeen`]). A path that is not
    /// UTF-8, and a time more than about 292 years from 1970, are not
    /// recorded.
    pub fn record_seen(&mut self, seen: &FileSeen) -> std::io::Result<()> {
        let (Some(path), Some(modified)) = (seen.path.to_str(), nanos_since_epoch(seen.modified))
        else {
            return Ok(());
        };
        let mut line = json!({ "type": "seen", "path": path, "modified": modified });
        if let Some(hash) = seen.hash {
            line["hash"] = json!(hash);
        }
        if seen.cut {
            line["cut"] = json!(true);
        }
        self.write_line(&line)
    }

    /// Writes one line and syncs it to the disk.
    fn write_line(&mut self, line: &Value) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        self.file.write_all(&bytes)?;
        self.file.sync_data()
    }
}

fn nanos_since_epoch(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).ok(),
        Err(before) => i64::try_from(before.duration().as_nanos()).ok().map(|n| -n),
    }
}

fn time_of(nanos: i64) -> SystemTime {
    let span = Duration::from_nanos(nanos.unsigned_abs());
    if nanos < 0 {
        UNIX_EPOCH - span
    } else {
        UNIX_EPOCH + span
    }
}

fn open_locked(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new().read(true).append(true).open(path)?;
    lock(&file, path)?;
    Ok(file)
}

fn lock(file: &File, path: &Path) -> std::io::Result<()> {
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => std::io::Error::new(
            ErrorKind::WouldBlock,
            format!("{}: another REPL is running this session", path.display()),
        ),
        TryLockError::Error(e) => e,
    })
}

/// A session file read back.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub meta: SessionMeta,
    /// The history to continue from, `repair` included.
    pub history: Vec<MessageParam>,
    /// Lines that did not parse and were left out.
    pub skipped: usize,
    /// Where the history was cut because a tool call inside it has no result
    /// in the message after it; to record as a drop when the session continues.
    pub cut_at: Option<usize>,
    /// Results added for the tool calls of a history that ends on them, to
    /// append to the log when the session continues.
    pub repair: Option<MessageParam>,
    /// The last prompt recorded; `None` for a file that records none.
    pub prompt: Option<Prompt>,
    /// The working folder the session last ran in: the last one recorded,
    /// else the meta's.
    pub cwd: String,
    /// The files touched in every message written, those a compaction or a
    /// drop took out of the history included.
    pub touched: TouchedFiles,
    /// The files the project context last carried; `None` when none were
    /// recorded since the session began or was last compacted, or a drop or a
    /// cut took out messages from before the record.
    pub context: Option<Vec<ContextFile>>,
    /// The files the tools saw, from every `seen` record, oldest first; a
    /// drop or a compaction takes none out.
    pub seen: Vec<FileSeen>,
}

/// Reads a session file. The first line must be the session's meta, of this
/// format version or older; a later line that does not parse is skipped and
/// counted.
pub fn load(path: &Path) -> std::io::Result<Loaded> {
    read_session(path, File::open(path)?)
}

fn read_session(path: &Path, file: impl Read) -> std::io::Result<Loaded> {
    let mut lines = BufReader::new(file).lines();
    let meta = read_meta(path, lines.next().transpose()?)?;

    let mut history: Vec<MessageParam> = Vec::new();
    let mut prompt = None;
    let mut cwd = None;
    let mut skipped = 0;
    let mut touched = TouchedFiles::default();
    let mut context = None;
    let mut context_at = 0;
    let mut seen = Vec::new();
    for line in lines {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            skipped += 1;
            continue;
        };
        match record["type"].as_str() {
            Some("message") => match serde_json::from_value(record["message"].clone()) {
                Ok(message) => {
                    let folder = cwd.as_ref().unwrap_or(&meta.cwd);
                    touched.observe(&message, Path::new(folder));
                    history.push(message);
                }
                Err(_) => skipped += 1,
            },
            Some("drop") => match record["keep"].as_u64() {
                Some(keep) => {
                    history.truncate(keep as usize);
                    if history.len() < context_at {
                        context = None;
                    }
                }
                None => skipped += 1,
            },
            Some("cwd") => match record["cwd"].as_str() {
                Some(moved) => cwd = Some(moved.to_string()),
                None => skipped += 1,
            },
            Some("prompt") => match serde_json::from_value(record.clone()) {
                Ok(recorded) => prompt = Some(recorded),
                Err(_) => skipped += 1,
            },
            Some("compact") => match record["summary"].as_str() {
                Some(summary) => {
                    history = compacted(summary);
                    context = None;
                    seen.retain(|file: &FileSeen| !file.cut);
                }
                None => skipped += 1,
            },
            Some("context") => match serde_json::from_value(record["files"].clone()) {
                Ok(files) => {
                    context = Some(files);
                    context_at = history.len();
                }
                Err(_) => skipped += 1,
            },
            Some("block_removed") => match serde_json::from_value(record.clone()) {
                Ok(removed) => {
                    if let Some(old) = replace_block(&mut history, &removed) {
                        touched.refuse(&old);
                    }
                }
                Err(_) => skipped += 1,
            },
            Some("clear") => match record["before"].as_u64() {
                Some(before) => {
                    clear_before(&mut history, before as usize);
                }
                None => skipped += 1,
            },
            Some("seen") => match (record["path"].as_str(), record["modified"].as_i64()) {
                (Some(path), Some(modified)) => seen.push(FileSeen {
                    path: PathBuf::from(path),
                    modified: time_of(modified),
                    hash: record["hash"].as_u64(),
                    cut: record["cut"] == true,
                }),
                _ => skipped += 1,
            },
            _ => skipped += 1,
        }
    }
    let cut_at = first_unanswered(&history);
    if let Some(at) = cut_at {
        history.truncate(at);
        if at < context_at {
            context = None;
        }
    }
    let repair = results_for_trailing_calls(&history);
    if let Some(repair) = &repair {
        history.push(repair.clone());
    }
    Ok(Loaded {
        history,
        skipped,
        cut_at,
        repair,
        prompt,
        cwd: cwd.unwrap_or_else(|| meta.cwd.clone()),
        touched,
        context,
        seen,
        meta,
    })
}

fn read_meta(path: &Path, first: Option<String>) -> std::io::Result<SessionMeta> {
    let first = first.ok_or_else(|| invalid(path, "empty file"))?;
    let first: Value = serde_json::from_str(&first).map_err(|e| invalid(path, &e.to_string()))?;
    if first["type"] != "session" {
        return Err(invalid(path, "the first line is not session meta"));
    }
    let meta: SessionMeta =
        serde_json::from_value(first).map_err(|e| invalid(path, &e.to_string()))?;
    if meta.version > FORMAT_VERSION {
        return Err(invalid(
            path,
            &format!(
                "written in format {}, newer than this build's {FORMAT_VERSION}",
                meta.version
            ),
        ));
    }
    Ok(meta)
}

/// The index of the first assistant message, before the last, whose tool
/// calls are not all answered in the message right after it.
fn first_unanswered(history: &[MessageParam]) -> Option<usize> {
    history
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| pair[0].role == Role::Assistant)
        .find(|(_, pair)| {
            let answered: Vec<&str> = pair[1]
                .content
                .iter()
                .filter(|b| b.block_type() == "tool_result")
                .filter_map(|b| b.0.get("tool_use_id").and_then(Value::as_str))
                .collect();
            pair[0].content.iter().any(|b| match b.kind() {
                BlockKind::ToolUse { id, .. } => {
                    pair[1].role != Role::User || !answered.contains(&id)
                }
                _ => false,
            })
        })
        .map(|(i, _)| i)
}

/// Results for the tool calls of a history whose last message holds them.
fn results_for_trailing_calls(history: &[MessageParam]) -> Option<MessageParam> {
    let last = history.last().filter(|m| m.role == Role::Assistant)?;
    let results: Vec<ContentBlock> = last
        .content
        .iter()
        .filter_map(|block| match block.kind() {
            BlockKind::ToolUse { id, .. } => Some(ContentBlock::tool_result(
                id,
                "No result: the session ended before this call's result was recorded, so it may or may not have run.",
                true,
            )),
            _ => None,
        })
        .collect();
    (!results.is_empty()).then_some(MessageParam {
        role: Role::User,
        content: results,
    })
}

fn invalid(path: &Path, why: &str) -> std::io::Error {
    std::io::Error::new(
        ErrorKind::InvalidData,
        format!("{}: not a session file: {why}", path.display()),
    )
}

/// The folder holding the sessions of working folder `cwd`, under `home`:
/// `<home>/.just-harness/sessions/<cwd with each / as ->`.
pub fn sessions_dir(home: &Path, cwd: &Path) -> PathBuf {
    sessions_root(home).join(folder_slug(cwd))
}

/// The folder that holds every working folder's session folder.
pub fn sessions_root(home: &Path) -> PathBuf {
    home.join(".just-harness").join("sessions")
}

/// `cwd` as one folder name: each `/` as `-`.
pub fn folder_slug(cwd: &Path) -> String {
    cwd.to_string_lossy().replace('/', "-")
}

/// The session file of `id`: in the session folder `here` when a session
/// with messages is there, else in the one other folder under `root` that
/// holds one.
pub fn find_by_id(root: &Path, here: &Path, id: &str) -> Result<PathBuf, String> {
    let name = format!("{id}.jsonl");
    if has_messages(&here.join(&name)) {
        return Ok(here.join(name));
    }
    let found: Vec<PathBuf> = session_folders(root)
        .unwrap_or_default()
        .into_iter()
        .map(|dir| dir.join(&name))
        .filter(|path| has_messages(path))
        .collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!("no session {id} under {}", root.display())),
        many => Err(format!(
            "{} sessions named {id} under {}; resume one by its path",
            many.len(),
            root.display()
        )),
    }
}

/// The most recently modified session file under `root` whose session last
/// ran in `cwd` ([`Loaded::cwd`]). Files that cannot be read or loaded, and
/// files that are not sessions, are skipped; a `root` that cannot be read
/// is an error, one that does not exist means none.
pub fn latest(root: &Path, cwd: &str) -> std::io::Result<Option<PathBuf>> {
    let folders = match session_folders(root) {
        Ok(folders) => folders,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut files: Vec<(SystemTime, PathBuf)> = folders
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|entry| entry.path().extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    files.sort_by(|a, b| b.cmp(a));
    Ok(files
        .into_iter()
        .map(|(_, path)| path)
        .find(|path| load(path).is_ok_and(|loaded| loaded.cwd == cwd)))
}

/// The entries directly under `root`; files among them hold no sessions.
fn session_folders(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    Ok(std::fs::read_dir(root)?
        .flatten()
        .map(|e| e.path())
        .collect())
}

/// Whether `path` is a session file with at least one message.
fn has_messages(path: &Path) -> bool {
    path.is_file() && load(path).is_ok_and(|loaded| !loaded.history.is_empty())
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A new session id: the creation time in seconds and 8 random hex digits.
pub fn new_id() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    format!("{}-{:08x}", now_secs(), hasher.finish() as u32)
}
