//! The agent connection: chats with an AI agent installed on this computer
//! (`agent.*`). `service` holds the methods and the chats; one adapter per
//! agent (`claude`) finds it, runs one reply and cleans up after a chat.
//! Nothing outside an adapter assumes which agent it is.
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

mod actions;
pub(crate) mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod look_tools;
pub mod mcp;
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

/// The account of the agent that a chat belongs to. Kept with the chat.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Account {
    /// The settings folder chosen for it; empty = the agent's usual one.
    pub folder: PathBuf,
    /// The name an account switcher gives it. Its folder can change on a switch.
    pub id: Option<String>,
}

impl Account {
    pub fn same(&self, other: &Account) -> bool {
        match (&self.id, &other.id) {
            (Some(a), Some(b)) => a == b,
            _ => self.folder == other.folder,
        }
    }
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
    /// The account checked for this message: the reply must use exactly it.
    pub account: Account,
    /// Offer the look actions (the app can show them). Without it: text only.
    /// The instructions instead of `system_prompt` when the look actions are
    /// offered; `None` = text only.
    pub look: Option<String>,
}

/// An action of this app that the agent asked for. The adapter has checked
/// that the action exists and that its fields have the right names and types.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Call {
    Get,
    List,
    Set { changes: serde_json::Value, partial: bool },
    Use { id: String },
    Save { name: String },
    /// Not an action: the program could not be offered the actions, and why.
    Unavailable { why: &'static str },
}

/// What the core says to a [`Call`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reaction {
    /// Tell the agent and go on. `refused` = nothing was changed.
    Answer { data: serde_json::Value, refused: bool },
    /// Not one of the app's actions: the reply ends and nothing runs.
    NotOurs,
    /// The reply ends, with this sentence.
    Stop(String),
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
    /// Where to get the agent, or what to read about `problem`.
    fn help_url(&self, problem: Option<&str>) -> &'static str;
    /// Blocking. The account a message would go to now, or the sentence that
    /// says why it cannot be told.
    fn account(&self) -> Result<Account, String>;
    /// The account of chats saved before accounts were noted.
    fn earlier_account(&self) -> Account;
    /// For the network log, e.g. `api.anthropic.com (via Claude Code)`.
    fn destination(&self) -> &'static str;
    /// Shown by the app: where messages go.
    fn notice(&self) -> &'static str;
    /// Blocking. Runs only version and help checks.
    fn detect(&self) -> Detection;
    /// Blocking until the reply ended. Sets no state of its own: everything
    /// goes through `on_step`, and every action through `act`, which is not
    /// called once the reply reported its end. Setting `stop` ends it within 2
    /// seconds.
    fn run(&self, turn: Turn, stop: Arc<AtomicBool>, on_step: &mut dyn FnMut(Step), act: &mut dyn FnMut(Call) -> Reaction) -> End;
    /// Blocking. Delete the agent's own copy of the chat that ran in
    /// `chat_dir` (an absolute folder the core made), under `account`.
    fn forget(&self, chat_dir: &Path, account: &Account) -> Result<(), String>;
}

/// Every agent the core can connect.
pub(crate) fn all() -> Vec<Arc<dyn Agent>> {
    vec![
        Arc::new(claude::ClaudeCode),
        Arc::new(antigravity::AntigravityAgent),
        Arc::new(codex::CodexAgent),
    ]
}
