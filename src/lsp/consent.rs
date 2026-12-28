use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The user's saved answers, one per repository, to whether language servers
/// may start there.
#[derive(Debug, Clone, Default)]
pub struct Consent {
    file: PathBuf,
    repository: PathBuf,
}

impl Consent {
    /// The answer for `repository` in the JSON file `file`, which holds each
    /// repository's path with `true` or `false`.
    pub fn new(file: impl Into<PathBuf>, repository: impl Into<PathBuf>) -> Self {
        Self {
            file: file.into(),
            repository: repository.into(),
        }
    }

    pub(super) fn file(&self) -> &Path {
        &self.file
    }

    pub(super) fn repository(&self) -> &Path {
        &self.repository
    }

    pub(super) fn saved(&self) -> Result<Option<bool>, String> {
        Ok(self.all()?.get(&self.key()).copied())
    }

    pub(super) fn save(&self, yes: bool) -> Result<(), String> {
        let mut answers = self.all()?;
        answers.insert(self.key(), yes);
        let text = serde_json::to_string_pretty(&answers).map_err(|e| self.failed(e))?;
        let folder = self.file.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(folder).map_err(|e| self.failed(e))?;
        let new = self
            .file
            .with_extension(format!("json.{}", std::process::id()));
        std::fs::write(&new, format!("{text}\n"))
            .and_then(|()| std::fs::rename(&new, &self.file))
            .map_err(|e| self.failed(e))
    }

    fn all(&self) -> Result<BTreeMap<String, bool>, String> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| self.failed(e)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(self.failed(e)),
        }
    }

    fn key(&self) -> String {
        self.repository.display().to_string()
    }

    fn failed(&self, why: impl std::fmt::Display) -> String {
        format!("{}: {why}", self.file.display())
    }
}
