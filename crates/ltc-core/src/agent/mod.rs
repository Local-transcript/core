//! The agent connection: chats with an AI agent installed on this computer
//! (`agent.*`). `service` holds the methods and the chats; one adapter per
//! agent (`claude`) finds it, runs one reply and cleans up after a chat.
//! Nothing outside an adapter assumes which agent it is.
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub(crate) mod claude;
pub(crate) mod service;

/// What an adapter found on this computer. Finding sends nothing anywhere.
#[derive(Debug, Clone, Default)]
pub(crate) struct Detection {
    pub found: bool,
    pub version: Option<String>,
    /// Found, it has every restriction option the core needs, and nothing in
    /// the agent's own files would go past them.
    pub usable: bool,
    /// `not-found` | `too-old` | `error` | `blocked-settings` | `blocked-company`
    pub problem: Option<&'static str>,
    /// The sentence for people that goes with `problem`.
    pub help: Option<String>,
}

/// One reply to make.
#[derive(Debug, Clone)]
pub(crate) struct Turn {
    /// The chat's own private folder (exists, empty of user files): the
    /// process runs here and nowhere else.
    pub chat_dir: PathBuf,
    /// What the user wrote. Goes in on stdin, never as an argument.
    pub text: String,
    pub system_prompt: String,
    /// The agent's own session id from this chat's earlier reply.
    pub session: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Step {
    /// The agent's session id, to continue the chat later.
    Session(String),
    /// The next piece of the reply.
    Delta(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum End {
    Done,
    /// `stop` was set; the whole process tree is gone.
    Stopped,
    /// A sentence for people (never contains the user's text).
    Failed(String),
}

pub(crate) trait Agent: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    /// Where to get the agent.
    fn help_url(&self) -> &'static str;
    /// For the network log, e.g. `api.anthropic.com (via Claude Code)`.
    fn destination(&self) -> &'static str;
    /// Shown by the app: where messages go.
    fn notice(&self) -> &'static str;
    /// Blocking. Runs only version and help checks.
    fn detect(&self) -> Detection;
    /// Blocking until the reply ended. Sets no state of its own: everything
    /// goes through `on_step`. Setting `stop` ends it within 2 seconds.
    fn run(&self, turn: Turn, stop: Arc<AtomicBool>, on_step: &mut dyn FnMut(Step)) -> End;
    /// Blocking. Delete the agent's own copy of the chat that ran in
    /// `chat_dir` (an absolute folder the core made).
    fn forget(&self, chat_dir: &Path) -> Result<(), String>;
}

/// Every agent the core can connect.
pub(crate) fn all() -> Vec<Arc<dyn Agent>> {
    vec![Arc::new(claude::ClaudeCode)]
}
