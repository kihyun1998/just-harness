use std::path::{Path, PathBuf};

use serde_json::Value;

use super::server::Written;

/// The most diagnostics sent for one file at a time, the most severe first.
pub const MAX_PER_FILE: usize = 10;
/// The most diagnostics in one entry.
pub const MAX_PER_ENTRY: usize = 30;
/// The most characters of one diagnostic's message.
pub const MAX_MESSAGE_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Diagnostic {
    severity: u64,
    line: u64,
    column: u64,
    message: String,
    code: Option<String>,
    source: Option<String>,
}

impl Diagnostic {
    pub(super) fn parse(diagnostic: &Value) -> Self {
        let start = &diagnostic["range"]["start"];
        let code = match &diagnostic["code"] {
            Value::String(code) => Some(code.clone()),
            Value::Number(code) => Some(code.to_string()),
            _ => None,
        };
        Self {
            severity: diagnostic["severity"].as_u64().unwrap_or(1),
            line: start["line"].as_u64().unwrap_or(0) + 1,
            column: start["character"].as_u64().unwrap_or(0) + 1,
            message: diagnostic["message"].as_str().unwrap_or("").to_string(),
            code,
            source: diagnostic["source"].as_str().map(String::from),
        }
    }

    fn render(&self) -> String {
        let mark = match self.severity {
            1 => '✘',
            2 => '⚠',
            3 => 'ℹ',
            _ => '★',
        };
        let message = match self.message.char_indices().nth(MAX_MESSAGE_CHARS) {
            Some((end, _)) => format!("{}…[truncated]", &self.message[..end]),
            None => self.message.clone(),
        };
        let mut text = format!("  {mark} [Line {}:{}] {message}", self.line, self.column);
        if let Some(code) = &self.code {
            text += &format!(" [{code}]");
        }
        if let Some(source) = &self.source {
            text += &format!(" ({source})");
        }
        text
    }
}

/// What the servers last said about each file, and what of it the model has
/// been sent.
#[derive(Debug)]
pub(super) struct Board {
    files: Vec<File>,
    publishes: u64,
    /// How many diagnostics of files the model did not change may still be
    /// sent before its next change.
    elsewhere_room: usize,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            publishes: 0,
            elsewhere_room: MAX_PER_ENTRY,
        }
    }
}

#[derive(Debug)]
struct File {
    server: String,
    path: PathBuf,
    /// Whether the model changed it in this run.
    edited: bool,
    /// How often the model changed it, and which of those changes the server
    /// was last told of, or never will be.
    changes: u64,
    settled: u64,
    latest: Vec<Diagnostic>,
    /// Whether nothing of `latest` is sent until the server says it again.
    waits: bool,
    /// Sent since the last change, in turns that were kept.
    sent: Vec<Diagnostic>,
    /// Sent since the last change, in the turn under way.
    in_turn: Vec<Diagnostic>,
    /// When something of it became due, counted in publishes.
    due_since: u64,
}

impl File {
    fn due(&self) -> Vec<&Diagnostic> {
        if self.waits {
            return Vec::new();
        }
        self.latest
            .iter()
            .filter(|d| !self.sent.contains(d) && !self.in_turn.contains(d))
            .collect()
    }
}

impl Board {
    fn file(&mut self, server: &str, path: &Path) -> &mut File {
        let at = self
            .files
            .iter()
            .position(|f| f.server == server && f.path == path)
            .unwrap_or_else(|| {
                self.files.push(File {
                    server: server.to_string(),
                    path: path.to_path_buf(),
                    edited: false,
                    changes: 0,
                    settled: 0,
                    latest: Vec::new(),
                    waits: false,
                    sent: Vec::new(),
                    in_turn: Vec::new(),
                    due_since: 0,
                });
                self.files.len() - 1
            });
        &mut self.files[at]
    }

    /// The model changed the file: what was said of it no longer holds, and
    /// whatever is said once the change is [`settled`](Self::settled) is sent
    /// whole. Returns the change's number.
    pub(super) fn changed(&mut self, server: &str, path: &Path) -> u64 {
        self.elsewhere_room = MAX_PER_ENTRY;
        let file = self.file(server, path);
        file.edited = true;
        file.waits = true;
        file.sent.clear();
        file.in_turn.clear();
        file.changes += 1;
        file.changes
    }

    /// The server was told of the change, or could not be started for it.
    pub(super) fn settled(&mut self, server: &str, file: &Written) {
        self.file(server, &file.path).settled = file.change;
    }

    pub(super) fn published(&mut self, server: &str, path: &Path, mut latest: Vec<Diagnostic>) {
        let file = self.file(server, path);
        if file.settled < file.changes {
            return;
        }
        latest.sort_by_key(|d| (d.severity, d.line, d.column));
        self.publishes += 1;
        let now = self.publishes;
        let no_room = self.elsewhere_room == 0;
        let file = self.file(server, path);
        let waiting = !file.due().is_empty();
        file.latest = latest;
        file.waits = no_room && !file.edited;
        if !waiting {
            file.due_since = now;
        }
    }

    /// The entry with what is due. The files the model changed go first, the
    /// longest due before the others, and one that does not fit whole waits
    /// for the next entry. Other files take the room left, those with errors
    /// first; what does not fit waits until the server says it again after the
    /// model's next change.
    pub(super) fn take(&mut self) -> Option<String> {
        self.files.sort_by_key(|file| {
            let errors = file.due().iter().any(|d| d.severity == 1);
            (!file.edited, !file.edited && !errors, file.due_since)
        });
        let mut parts = Vec::new();
        let mut elsewhere = false;
        let mut room = MAX_PER_ENTRY;
        for file in &mut self.files {
            let due: Vec<Diagnostic> = file.due().into_iter().cloned().collect();
            if due.is_empty() {
                continue;
            }
            let shown = &due[..due.len().min(MAX_PER_FILE)];
            if file.edited {
                if shown.len() > room {
                    room = 0;
                    continue;
                }
            } else {
                if shown.len() > room.min(self.elsewhere_room) {
                    self.elsewhere_room = 0;
                    file.waits = true;
                    continue;
                }
                self.elsewhere_room -= shown.len();
                elsewhere = true;
            }
            room -= shown.len();
            let mut part = format!(
                "{}{}:",
                file.path.display(),
                if file.edited { "" } else { " (elsewhere)" }
            );
            for diagnostic in shown {
                part.push('\n');
                part += &diagnostic.render();
            }
            parts.push(part);
            file.in_turn.extend(due);
        }
        if parts.is_empty() {
            return None;
        }
        let head = if elsewhere {
            "The following diagnostic issues were detected. They are new, except that those in a \
             file marked (elsewhere) may have been there before your edits, or your edits may have \
             caused them:"
        } else {
            "The following new diagnostic issues were detected:"
        };
        Some(format!(
            "<new-diagnostics>{head}\n\n{}</new-diagnostics>",
            parts.join("\n\n")
        ))
    }

    pub(super) fn turn_kept(&mut self) {
        for file in &mut self.files {
            file.sent.append(&mut file.in_turn);
        }
    }

    pub(super) fn turn_dropped(&mut self) {
        for file in &mut self.files {
            if !file.edited && !file.in_turn.is_empty() {
                file.waits = false;
                self.elsewhere_room = MAX_PER_ENTRY;
            }
            file.in_turn.clear();
        }
    }
}
