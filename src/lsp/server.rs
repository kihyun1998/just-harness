use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use url::Url;

use super::Shared;
use super::config::ServerConfig;
use super::diagnostics::Diagnostic;
use crate::process::{KillGroupOnDrop, spawn_in_group};

/// How often a server that stopped by itself is started again in one run.
pub const MAX_RESTARTS: u32 = 3;

const MAX_HEADER_BYTES: u64 = 64 * 1024;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const EXIT_WAIT: Duration = Duration::from_millis(500);

const INITIALIZE: u64 = 1;
const SHUTDOWN: u64 = 2;
const METHOD_NOT_FOUND: i64 = -32601;

pub(super) enum Order {
    /// The model wrote this file, whole.
    Written(Written),
    ShutDown,
}

pub(super) struct Written {
    pub(super) path: PathBuf,
    pub(super) text: String,
    /// The number the board gave the change.
    pub(super) change: u64,
}

/// Runs the server from the first file it is told of until it is shut down,
/// or has stopped by itself once more than it is started again. A program that
/// cannot be started is tried again at the next file.
pub(super) async fn run(
    config: ServerConfig,
    root: PathBuf,
    mut orders: UnboundedReceiver<Order>,
    shared: Arc<Shared>,
) {
    let mut untold = Vec::new();
    let mut starts = 0;
    let mut said_missing = false;
    loop {
        if untold.is_empty() {
            match orders.recv().await {
                Some(Order::Written(file)) => untold.push(file),
                Some(Order::ShutDown) | None => return,
            }
        }
        let server = match Server::start(&config, &root) {
            Ok(server) => server,
            Err(why) => {
                if !said_missing {
                    shared.notice(format!(
                        "language server {} could not be started: {why}; it is tried again after each edit of its files, and this is said once",
                        config.name
                    ));
                }
                said_missing = true;
                for file in untold.drain(..) {
                    shared.board().settled(&config.name, &file);
                }
                continue;
            }
        };
        starts += 1;
        let Err(why) = server.serve(&mut untold, &mut orders, &shared).await else {
            return;
        };
        if starts > MAX_RESTARTS {
            shared.notice(format!(
                "language server {} stopped: {why}; it is not started again in this run",
                config.name
            ));
            return;
        }
        shared.notice(format!("language server {} stopped: {why}", config.name));
    }
}

struct Server<'a> {
    config: &'a ServerConfig,
    root: &'a Path,
    child: Child,
    _group: KillGroupOnDrop,
    stdin: ChildStdin,
    messages: UnboundedReceiver<Result<Value, String>>,
    /// The version last sent of each file it was told of.
    versions: HashMap<PathBuf, i64>,
}

impl<'a> Server<'a> {
    fn start(config: &'a ServerConfig, root: &'a Path) -> Result<Self, String> {
        let (mut child, _group) = spawn_in_group(
            Command::new(&config.command)
                .args(&config.args)
                .envs(&config.env)
                .current_dir(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .map_err(|e| format!("{}: {e}", config.command))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("its pipes are missing".into());
        };
        let (sender, messages) = unbounded_channel();
        tokio::spawn(read_messages(BufReader::new(stdout), sender));
        Ok(Self {
            config,
            root,
            child,
            _group,
            stdin,
            messages,
            versions: HashMap::new(),
        })
    }

    /// Runs until the server is told to shut down, or why it stopped.
    async fn serve(
        mut self,
        untold: &mut Vec<Written>,
        orders: &mut UnboundedReceiver<Order>,
        shared: &Shared,
    ) -> Result<(), String> {
        let Err(why) = self.converse(untold, orders, shared).await else {
            return Ok(());
        };
        let status = tokio::time::timeout(EXIT_WAIT, self.child.wait()).await;
        Err(match status {
            Ok(Ok(status)) => format!("{why} ({status})"),
            _ => why,
        })
    }

    /// Talks to the server until it is told to shut down, or why it cannot go
    /// on. A file leaves `untold` once it is sent.
    async fn converse(
        &mut self,
        untold: &mut Vec<Written>,
        orders: &mut UnboundedReceiver<Order>,
        shared: &Shared,
    ) -> Result<(), String> {
        let initialize = self.initialize_params()?;
        self.send(json!({ "id": INITIALIZE, "method": "initialize", "params": initialize }))
            .await?;
        let mut ready = false;
        loop {
            while ready && let Some(file) = untold.first() {
                self.tell(file).await?;
                shared.board().settled(&self.config.name, file);
                untold.remove(0);
            }
            tokio::select! {
                message = self.messages.recv() => {
                    let message = message.unwrap_or_else(|| Err(CLOSED.into()))?;
                    if message["id"] == INITIALIZE && message.get("method").is_none() {
                        if let Some(error) = message.get("error") {
                            return Err(format!("it refused to initialize: {}", error["message"]));
                        }
                        self.notify("initialized", json!({})).await?;
                        ready = true;
                    } else {
                        self.answer(&message, shared).await?;
                    }
                }
                order = orders.recv() => match order {
                    Some(Order::Written(file)) => {
                        untold.retain(|earlier| earlier.path != file.path);
                        untold.push(file);
                    }
                    Some(Order::ShutDown) | None => {
                        if ready {
                            let _ = self.shut_down().await;
                        }
                        return Ok(());
                    }
                },
            }
        }
    }

    fn initialize_params(&self) -> Result<Value, String> {
        let root = file_url(self.root)?;
        let mut params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root,
            "workspaceFolders": [{
                "uri": root,
                "name": self.root.file_name().unwrap_or_default().to_string_lossy(),
            }],
            "capabilities": {
                "general": { "positionEncodings": ["utf-16"] },
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "publishDiagnostics": { "versionSupport": true },
                },
            },
        });
        if let Some(options) = &self.config.initialization_options {
            params["initializationOptions"] = options.clone();
        }
        Ok(params)
    }

    async fn tell(&mut self, file: &Written) -> Result<(), String> {
        let uri = file_url(&file.path)?;
        let version = self
            .versions
            .get(&file.path)
            .map_or(1, |version| version + 1);
        if version == 1 {
            let language = self.config.language_of(&file.path).unwrap_or_default();
            self.notify(
                "textDocument/didOpen",
                json!({ "textDocument": {
                    "uri": uri, "languageId": language, "version": version, "text": file.text,
                }}),
            )
            .await?;
        } else {
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": file.text }],
                }),
            )
            .await?;
        }
        self.versions.insert(file.path.clone(), version);
        self.notify(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await
    }

    /// Takes in a message: records published diagnostics, and answers a
    /// request, since a server may wait for the answer.
    async fn answer(&mut self, message: &Value, shared: &Shared) -> Result<(), String> {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return Ok(());
        };
        let params = &message["params"];
        if let Some(id) = message.get("id") {
            let mut reply = json!({ "id": id });
            match method {
                "workspace/configuration" => {
                    let items = params["items"].as_array().map_or(0, Vec::len);
                    reply["result"] = json!(vec![Value::Null; items]);
                }
                "client/registerCapability"
                | "client/unregisterCapability"
                | "window/showMessageRequest"
                | "window/workDoneProgress/create" => reply["result"] = Value::Null,
                _ => {
                    reply["error"] = json!({
                        "code": METHOD_NOT_FOUND,
                        "message": format!("{method} is not supported"),
                    });
                }
            }
            return self.send(reply).await;
        }
        if method == "textDocument/publishDiagnostics"
            && let Some(path) = params["uri"].as_str().and_then(file_path)
            && let Some(diagnostics) = params["diagnostics"].as_array()
        {
            let outdated = params["version"]
                .as_i64()
                .zip(self.versions.get(&path))
                .is_some_and(|(about, now)| about < *now);
            if !outdated {
                shared.board().published(
                    &self.config.name,
                    &path,
                    diagnostics.iter().map(Diagnostic::parse).collect(),
                );
            }
        }
        Ok(())
    }

    async fn shut_down(&mut self) -> Result<(), String> {
        self.send(json!({ "id": SHUTDOWN, "method": "shutdown" }))
            .await?;
        while let Some(message) = self.messages.recv().await {
            let message = message?;
            if message["id"] == SHUTDOWN && message.get("method").is_none() {
                break;
            }
        }
        self.send(json!({ "method": "exit" })).await?;
        let _ = self.child.wait().await;
        Ok(())
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.send(json!({ "method": method, "params": params }))
            .await
    }

    async fn send(&mut self, mut message: Value) -> Result<(), String> {
        message["jsonrpc"] = json!("2.0");
        let body = message.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        self.stdin
            .write_all(frame.as_bytes())
            .await
            .map_err(|e| format!("it takes no more messages: {e}"))
    }
}

const CLOSED: &str = "it closed its output";

async fn read_messages(
    mut output: impl AsyncBufRead + Unpin,
    messages: UnboundedSender<Result<Value, String>>,
) {
    loop {
        let message = read_message(&mut output).await;
        let last = message.is_err();
        if messages.send(message).is_err() || last {
            return;
        }
    }
}

async fn read_message(output: &mut (impl AsyncBufRead + Unpin)) -> Result<Value, String> {
    let mut header = output.take(MAX_HEADER_BYTES);
    let mut length = None;
    loop {
        let mut line = Vec::new();
        header
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if line.is_empty() && header.limit() > 0 {
            return Err(CLOSED.into());
        }
        if line == b"\r\n" {
            break;
        }
        let line = String::from_utf8_lossy(&line);
        let Some((name, value)) = line.split_once(':').filter(|_| line.ends_with('\n')) else {
            return Err("it wrote something other than protocol messages to its output".into());
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let length = length
        .filter(|&length| length <= MAX_BODY_BYTES)
        .ok_or("it sent a message with no usable length")?;
    let mut body = vec![0; length];
    output
        .read_exact(&mut body)
        .await
        .map_err(|_| CLOSED.to_string())?;
    serde_json::from_slice(&body).map_err(|e| format!("it sent a message that is not JSON: {e}"))
}

fn file_url(path: &Path) -> Result<String, String> {
    Url::from_file_path(path)
        .map(String::from)
        .map_err(|()| format!("{} has no file URL", path.display()))
}

fn file_path(uri: &str) -> Option<PathBuf> {
    Url::parse(uri).ok()?.to_file_path().ok()
}
