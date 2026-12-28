use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

/// One language server of the user's settings, under the field names of
/// Claude Code's `lspServers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// The key it has in `lspServers`.
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// The language id of each file extension it serves: lower case, with its dot.
    pub extension_to_language: BTreeMap<String, String>,
    /// Variables added to the environment the server inherits.
    pub env: BTreeMap<String, String>,
    /// `initializationOptions`, sent as it is in the initialize request.
    pub initialization_options: Option<Value>,
}

const FIELDS: [&str; 5] = [
    "command",
    "args",
    "extensionToLanguage",
    "env",
    "initializationOptions",
];

impl ServerConfig {
    /// The servers of a settings file's `lspServers` value, or what is wrong
    /// with it: a field this harness does not support, a wrong type, or an
    /// extension two servers claim.
    pub fn parse_all(servers: &Value) -> Result<Vec<Self>, String> {
        let servers = servers
            .as_object()
            .ok_or("lspServers must be an object of server names and their configs")?;
        let mut parsed: Vec<Self> = Vec::new();
        for (name, config) in servers {
            let server =
                Self::parse(name, config).map_err(|why| format!("lspServers.{name}: {why}"))?;
            for extension in server.extension_to_language.keys() {
                if let Some(other) = parsed
                    .iter()
                    .find(|other| other.extension_to_language.contains_key(extension))
                {
                    return Err(format!(
                        "lspServers.{name}: {extension} files already have the server {}",
                        other.name
                    ));
                }
            }
            parsed.push(server);
        }
        Ok(parsed)
    }

    fn parse(name: &str, config: &Value) -> Result<Self, String> {
        let config = config.as_object().ok_or("must be an object")?;
        if let Some(field) = config.keys().find(|key| !FIELDS.contains(&key.as_str())) {
            return Err(format!(
                "{field} is not supported; the fields are {}",
                FIELDS.join(", ")
            ));
        }
        let command = config
            .get("command")
            .and_then(Value::as_str)
            .filter(|command| !command.is_empty())
            .ok_or("command must be the server's program")?;
        if command.contains(' ') && !command.starts_with('/') {
            return Err("command must not contain spaces; put arguments in args".into());
        }
        let args = match config.get("args") {
            None => Vec::new(),
            Some(args) => args
                .as_array()
                .and_then(|args| args.iter().map(|a| a.as_str().map(String::from)).collect())
                .ok_or("args must be an array of strings")?,
        };
        let env = match config.get("env") {
            None => BTreeMap::new(),
            Some(env) => env
                .as_object()
                .and_then(strings)
                .ok_or("env must be an object of strings")?,
        };
        Ok(Self {
            name: name.to_string(),
            command: command.to_string(),
            args,
            extension_to_language: extensions(config)?,
            env,
            initialization_options: config.get("initializationOptions").cloned(),
        })
    }

    /// The language id of the file at `path`, when this server serves it.
    pub fn language_of(&self, path: &Path) -> Option<&str> {
        let extension = path.extension()?.to_str()?.to_lowercase();
        self.extension_to_language
            .get(&format!(".{extension}"))
            .map(String::as_str)
    }
}

fn strings(map: &Map<String, Value>) -> Option<BTreeMap<String, String>> {
    map.iter()
        .map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
        .collect()
}

fn extensions(config: &Map<String, Value>) -> Result<BTreeMap<String, String>, String> {
    let given = config
        .get("extensionToLanguage")
        .and_then(Value::as_object)
        .and_then(strings)
        .filter(|map| !map.is_empty())
        .ok_or("extensionToLanguage must map at least one extension to a language id")?;
    let mut extensions = BTreeMap::new();
    for (extension, language) in given {
        let plain = extension
            .strip_prefix('.')
            .is_some_and(|rest| !rest.is_empty() && !rest.contains(['.', '/']));
        if !plain {
            return Err(format!(
                "extensionToLanguage: {extension:?} must be one dot and an extension, such as \".rs\""
            ));
        }
        if extensions
            .insert(extension.to_lowercase(), language)
            .is_some()
        {
            return Err(format!("extensionToLanguage: {extension} is given twice"));
        }
    }
    Ok(extensions)
}
