//! Language servers: the programs the user names in `settings.json` that
//! report what is wrong in a file after the model changed it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

mod config;
mod consent;
mod diagnostics;
mod server;

pub use config::ServerConfig;
pub use consent::Consent;
pub use diagnostics::{MAX_MESSAGE_CHARS, MAX_PER_ENTRY, MAX_PER_FILE};
pub use server::MAX_RESTARTS;

use diagnostics::Board;
use server::{Order, Written};

/// How long [`LanguageServers::shut_down`] waits before it kills.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// A question for the user: whether language servers may start in a
/// repository. The answer holds for every server of the settings there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartQuestion {
    /// The server that would start now, by its name in the settings.
    pub server: String,
    /// Its program and arguments.
    pub command: String,
    pub repository: PathBuf,
    /// The file the answer is saved in.
    pub saved_in: PathBuf,
}

/// The language servers of one run: started when a file they serve is first
/// written, and told of each write after it. Without servers in the settings,
/// which is the default, every method does nothing.
#[derive(Default)]
pub struct LanguageServers {
    configs: Vec<ServerConfig>,
    root: PathBuf,
    consent: Consent,
    /// The user's answer, once it is known in this run.
    allowed: Mutex<Option<bool>>,
    running: Mutex<HashMap<String, Running>>,
    shared: Arc<Shared>,
}

struct Running {
    orders: UnboundedSender<Order>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Shared {
    board: Mutex<Board>,
    notices: Mutex<Vec<String>>,
}

impl Shared {
    fn board(&self) -> MutexGuard<'_, Board> {
        lock(&self.board)
    }

    fn notice(&self, text: String) {
        lock(&self.notices).push(text);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl LanguageServers {
    /// The servers of `configs`, to run in the folder `root` once `consent`
    /// holds a yes.
    pub fn new(configs: Vec<ServerConfig>, root: impl Into<PathBuf>, consent: Consent) -> Self {
        Self {
            configs,
            root: root.into(),
            consent,
            ..Self::default()
        }
    }

    fn server_of(&self, path: &Path) -> Option<&ServerConfig> {
        self.configs
            .iter()
            .find(|config| config.language_of(path).is_some())
    }

    /// What to ask the user before the file at `path` is reported as
    /// [`written`](Self::written): `None` when no server serves it, or when
    /// the repository has an answer.
    pub fn question(&self, path: &Path) -> Option<StartQuestion> {
        let config = self.server_of(path)?;
        let mut allowed = lock(&self.allowed);
        if allowed.is_none() {
            *allowed = self.consent.saved().unwrap_or_else(|why| {
                self.shared.notice(format!(
                    "the answers about language servers cannot be read, so none is started: {why}"
                ));
                Some(false)
            });
        }
        allowed.is_none().then(|| StartQuestion {
            server: config.name.clone(),
            command: [
                std::slice::from_ref(&config.command),
                config.args.as_slice(),
            ]
            .concat()
            .join(" "),
            repository: self.consent.repository().to_path_buf(),
            saved_in: self.consent.file().to_path_buf(),
        })
    }

    /// Takes the user's answer to a [`question`](Self::question) and saves it.
    pub fn answer(&self, yes: bool) {
        *lock(&self.allowed) = Some(yes);
        if let Err(why) = self.consent.save(yes) {
            self.shared.notice(format!(
                "the answer holds for this run only, since it could not be saved: {why}"
            ));
        }
    }

    /// Tells the server of the file at `path`, if one may run, that the model
    /// wrote it with the content `text`. It does not wait for the server.
    pub fn written(&self, path: PathBuf, text: String) {
        let Some(config) = self.server_of(&path) else {
            return;
        };
        if *lock(&self.allowed) != Some(true) {
            return;
        }
        let change = self.shared.board().changed(&config.name, &path);
        let mut running = lock(&self.running);
        let server = running.entry(config.name.clone()).or_insert_with(|| {
            let (orders, inbox) = unbounded_channel();
            Running {
                orders,
                task: tokio::spawn(server::run(
                    config.clone(),
                    self.root.clone(),
                    inbox,
                    self.shared.clone(),
                )),
            }
        });
        let _ = server
            .orders
            .send(Order::Written(Written { path, text, change }));
    }

    /// The text for the model with the diagnostics published and not sent yet;
    /// `None` when there are none. What it holds counts as sent once
    /// [`turn_kept`](Self::turn_kept) is called.
    pub fn take_diagnostics(&self) -> Option<String> {
        self.shared.board().take()
    }

    /// The turn that carried the diagnostics taken stays in the conversation.
    pub fn turn_kept(&self) {
        self.shared.board().turn_kept();
    }

    /// The turn was dropped: the diagnostics it carried are due again.
    pub fn turn_dropped(&self) {
        self.shared.board().turn_dropped();
    }

    /// What the user should know of the servers since the last call: one that
    /// could not start, stopped, or is not started again.
    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.shared.notices))
    }

    /// Ends every server, and kills those that have not ended after
    /// [`SHUTDOWN_WAIT`].
    pub async fn shut_down(&self) {
        let mut running: Vec<Running> = lock(&self.running).drain().map(|(_, r)| r).collect();
        for server in &running {
            let _ = server.orders.send(Order::ShutDown);
        }
        let deadline = tokio::time::Instant::now() + SHUTDOWN_WAIT;
        for server in &mut running {
            if tokio::time::timeout_at(deadline, &mut server.task)
                .await
                .is_err()
            {
                server.task.abort();
                let _ = (&mut server.task).await;
            }
        }
    }
}
