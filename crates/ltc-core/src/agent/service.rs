//! Methods, chats and events of `agent.*`.
//!
//! A chat is `<data>/agent/chats/<id>/chat.json`; the agent runs in the empty
//! folder `files/` beside it. One reply runs at a time, on its own thread, so
//! nothing else in the core ever waits for the agent.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use ltc_protocol::{codes, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::watch;

use super::actions::{Action, Gate};
use super::{Account, Agent, Call, Detection, End, Step, Turn};
use crate::core::{blocking, str_param, Core};
use crate::look::store::{Line, Looks};
use crate::recording::{new_id, now_ms};
use crate::util::{lock, write_atomic};

/// The built-in instruction texts, one file per skill.
const SKILLS: &[&str] = &[include_str!("skills/about-this-app.md")];
/// Instead of [`SKILLS`] when the look actions are offered.
const LOOK_SKILLS: &[&str] = &[include_str!("skills/about-this-app-look.md")];

/// Setting holding the connected agent's id (null = none).
const SETTING: &str = "agent-connected";
const DEFAULT_AGENT: &str = "claude-code";
/// Setting holding the look switch: `{on, notice}`. Absent = never decided.
const LOOK_SWITCH: &str = "agent-look";
/// Raised when the notice about look changes says something new: an older
/// acceptance then no longer counts.
const LOOK_NOTICE: u64 = 1;
const SWITCH_NOT_SAVED: &str = "The switch for look changes could not be saved. Check that the disk has free space, then try again.";
const SAVE_EVERY: Duration = Duration::from_secs(1);
/// How long stop, delete, disconnect and shutdown wait for the reply to end.
const STOP_WAIT: Duration = Duration::from_secs(3);
const TITLE_CHARS: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Agent,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum MessageState {
    Streaming,
    Done,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Message {
    id: String,
    role: Role,
    text: String,
    at: u64,
    state: MessageState,
    error: Option<String>,
    /// What the agent did in the app during this reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    actions: Vec<Action>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chat {
    id: String,
    title: String,
    /// Which agent this chat talks to (its session id means nothing to another).
    agent: String,
    session: Option<String>,
    /// The agent's account the chat was started with; none in older chats.
    #[serde(default)]
    account: Option<Account>,
    created_at: u64,
    updated_at: u64,
    messages: Vec<Message>,
    #[serde(skip)]
    unsaved: bool,
    /// Deleted: a late reply must not write it back.
    #[serde(skip)]
    deleted: bool,
}

impl Chat {
    fn summary(&self, running: bool) -> Value {
        json!({ "id": self.id, "title": self.title, "createdAt": self.created_at, "updatedAt": self.updated_at, "running": running })
    }

    /// With every action line as it stands now.
    fn full(mut self, running: bool, looks: &Looks) -> Value {
        if self.messages.iter().flat_map(|m| &m.actions).any(Action::is_change) {
            let marks = looks.marks();
            self.messages.iter_mut().flat_map(|m| &mut m.actions).for_each(|a| *a = a.now(&marks));
        }
        let mut v = self.summary(running);
        v["messages"] = json!(self.messages);
        v
    }
}

/// The one reply in progress (or about to be).
struct Running {
    chat_id: String,
    stop: Arc<AtomicBool>,
    /// The live chat, once the message is accepted.
    chat: Option<Arc<Mutex<Chat>>>,
    /// Closed when the reply has ended.
    done: watch::Receiver<()>,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    deleting: HashSet<String>,
    /// The core is stopping: no new replies.
    closing: bool,
}

pub(crate) struct Agents {
    list: Vec<Arc<dyn Agent>>,
    state: Arc<Mutex<State>>,
}

impl Default for Agents {
    fn default() -> Self {
        Self { list: super::all(), state: Default::default() }
    }
}

/// Holds the one reply slot; dropping it frees the slot and wakes who waits.
struct Slot {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    _done: watch::Sender<()>,
}

impl Slot {
    fn release(&self, state: &mut State) {
        if state.running.as_ref().is_some_and(|r| Arc::ptr_eq(&r.stop, &self.stop)) {
            state.running = None;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.release(&mut lock(&self.state));
    }
}

// --- files -------------------------------------------------------------------

fn chats_dir(data: &Path) -> PathBuf {
    data.join("agent").join("chats")
}

fn chat_file(data: &Path, id: &str) -> PathBuf {
    chats_dir(data).join(id).join("chat.json")
}

/// Chat ids are the core's own UUIDs; anything else never becomes a path.
fn valid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

fn unknown_chat(id: &str) -> RpcError {
    RpcError::failed(format!("No chat with id {id}"))
}

fn load(data: &Path, id: &str) -> Option<Chat> {
    if !valid_id(id) {
        return None;
    }
    let chat: Chat = serde_json::from_slice(&std::fs::read(chat_file(data, id)).ok()?).ok()?;
    (chat.id == id).then_some(chat)
}

fn load_all(data: &Path) -> Vec<Chat> {
    let Ok(entries) = std::fs::read_dir(chats_dir(data)) else { return Vec::new() };
    entries.flatten().filter_map(|e| load(data, e.file_name().to_str()?)).collect()
}

fn save(data: &Path, chat: &mut Chat) -> Result<(), String> {
    if chat.deleted {
        return Ok(());
    }
    let bytes = serde_json::to_vec(chat).map_err(|e| format!("Could not encode the chat: {e}"))?;
    write_atomic(&chat_file(data, &chat.id), &bytes, Some(0o600))?;
    chat.unsaved = false;
    Ok(())
}

/// The chat's own folder for the agent to run in: made by the core, private,
/// and checked to be really inside the chats folder (no links).
fn files_dir(data: &Path, id: &str) -> Result<PathBuf, String> {
    let fail = |e: std::io::Error| format!("Could not prepare the chat's folder: {e}");
    if !valid_id(id) {
        return Err("Invalid chat id".into());
    }
    let root = chats_dir(data);
    let chat = root.join(id);
    let files = chat.join("files");
    std::fs::create_dir_all(&files).map_err(fail)?;
    for dir in [root.parent().unwrap_or(data), &root, &chat, &files] {
        if !std::fs::symlink_metadata(dir).map_err(fail)?.is_dir() {
            return Err("The chat's folder is not a plain folder.".into());
        }
        crate::paths::restrict(dir);
    }
    let (real_root, real) = (root.canonicalize().map_err(fail)?, files.canonicalize().map_err(fail)?);
    if !real.starts_with(&real_root) {
        return Err("The chat's folder is outside the chats folder.".into());
    }
    // The same spelling for the run and for `forget`. Windows' canonical
    // `\\?\` form is not accepted by every program, so keep it absolute there.
    if cfg!(windows) {
        std::path::absolute(&files).map_err(fail)
    } else {
        Ok(real)
    }
}

/// Replies the last core did not finish (a crash) are `stopped`.
pub(crate) fn recover(data: &Path) {
    for mut chat in load_all(data) {
        let mut changed = false;
        for m in chat.messages.iter_mut().filter(|m| m.state == MessageState::Streaming) {
            m.state = MessageState::Stopped;
            changed = true;
        }
        if changed {
            if let Err(e) = save(data, &mut chat) {
                eprintln!("ltcd: {e}");
            }
        }
    }
}

fn title_of(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    match line.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_string(),
    }
}

// --- the switches ------------------------------------------------------------

/// `None` = the user has not been asked yet (or accepted an older notice).
fn look_switch(data: &Path, key: &[u8; 32]) -> Option<bool> {
    let settings = crate::settings::load(data, key);
    let stored = settings.get(LOOK_SWITCH)?;
    match stored["on"].as_bool()? {
        true => (stored["notice"] == LOOK_NOTICE).then_some(true),
        false => Some(false),
    }
}

// --- one reply ---------------------------------------------------------------

struct Reply {
    core: Arc<Core>,
    agent: Arc<dyn Agent>,
    chat: Arc<Mutex<Chat>>,
    chat_id: String,
    message_id: String,
    turn: Turn,
    slot: Slot,
}

impl Reply {
    /// Blocking, on its own thread.
    fn run(self) {
        let Reply { core, agent, chat, chat_id, message_id, turn, slot } = self;
        let data = core.ctx.user_dir.clone();

        // Text received so far survives a crash, also when the agent pauses.
        let (finished, ticks) = mpsc::channel::<()>();
        let saver = {
            let (chat, data) = (chat.clone(), data.clone());
            std::thread::spawn(move || {
                while ticks.recv_timeout(SAVE_EVERY) == Err(mpsc::RecvTimeoutError::Timeout) {
                    let mut chat = lock(&chat);
                    if chat.unsaved {
                        let _ = save(&data, &mut chat);
                    }
                }
            })
        };

        // Offsets are in UTF-16 code units, like JavaScript string indexes.
        let mut offset = 0usize;
        let mut on_step = |step: Step| {
            let mut chat = lock(&chat);
            match step {
                Step::Session(id) => chat.session = Some(id),
                Step::Delta(text) if !text.is_empty() => {
                    let Some(m) = chat.messages.iter_mut().find(|m| m.id == message_id) else { return };
                    m.text.push_str(&text);
                    core.emit("agent.delta", json!({ "chatId": chat_id, "messageId": message_id, "text": text, "offset": offset }));
                    offset += text.encode_utf16().count();
                }
                Step::Delta(_) => return,
            }
            chat.unsaved = true;
        };
        let (looks, mut gate) = (core.looks(), Gate::default());
        let mut act = |call: Call| {
            let line = Line { chat_id: chat_id.clone(), message_id: message_id.clone(), action_id: new_id() };
            let action_id = line.action_id.clone();
            // Asked at every call: the user can turn it off during a reply.
            let allowed = look_switch(&data, &core.engine.config.secret_key) == Some(true);
            let out = gate.run(&looks, call, allowed, line);
            if let Some(rev) = out.rev {
                core.look_changed(rev);
            }
            if let Some(note) = out.note {
                let action = Action::new(action_id.clone(), now_ms(), note);
                let marks = looks.marks();
                let mut chat = lock(&chat);
                if let Some(m) = chat.messages.iter_mut().find(|m| m.id == message_id) {
                    m.actions.push(action.clone());
                    // At once: what was done stays on record however the reply ends.
                    if let Err(e) = save(&data, &mut chat) {
                        eprintln!("ltcd: {e}");
                    }
                    core.emit("agent.action", json!({ "chatId": chat_id, "messageId": message_id, "action": action.now(&marks) }));
                }
            }
            core.agent_lines_changed(&out.touched.into_iter().filter(|l| l.action_id != action_id).collect::<Vec<_>>());
            out.reaction
        };
        let stop = slot.stop.clone();
        let end = if stop.load(Ordering::SeqCst) {
            End::Stopped
        } else {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| agent.run(turn, stop, &mut on_step, &mut act)))
                .unwrap_or_else(|_| End::Failed("The reply could not be read.".into()))
        };

        drop(finished);
        let _ = saver.join();
        {
            // The final text and "not running" appear together.
            let mut state = lock(&slot.state);
            let mut chat = lock(&chat);
            if let Some(m) = chat.messages.iter_mut().find(|m| m.id == message_id) {
                (m.state, m.error) = match end {
                    End::Done => (MessageState::Done, None),
                    End::Stopped => (MessageState::Stopped, None),
                    End::Failed(why) => (MessageState::Failed, Some(why)),
                };
            }
            chat.updated_at = now_ms();
            if let Err(e) = save(&data, &mut chat) {
                eprintln!("ltcd: {e}");
            }
            slot.release(&mut state);
        }
        core.emit("agent.changed", json!({ "chatId": chat_id, "change": "updated" }));
    }
}

/// Wait (bounded) until the reply's slot is gone; false when it is still there.
async fn ended(mut done: watch::Receiver<()>) -> bool {
    tokio::time::timeout(STOP_WAIT, async { while done.changed().await.is_ok() {} }).await.is_ok()
}

// --- methods -----------------------------------------------------------------

impl Core {
    pub(crate) async fn agent_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "agent.status" => self.agent_status().await,
            "agent.connect" => self.agent_connect(&params).await,
            "agent.disconnect" => {
                // First forget the connection, so no new reply can start.
                self.set_connected(Value::Null).await?;
                self.stop_reply(None).await;
                let status = self.agent_status().await?;
                self.emit("agent.state", status.clone());
                Ok(status)
            }
            "agent.setSwitch" => self.agent_set_switch(&params).await,
            "agent.chats" => self.agent_chats().await,
            "agent.chat" => self.agent_chat(str_param(&params, "chatId")?).await,
            "agent.send" => self.agent_send(&params).await,
            "agent.stop" => {
                let id = str_param(&params, "chatId")?;
                let stopped = self.stop_reply(Some(&id)).await;
                if !stopped && load(&self.ctx.user_dir, &id).is_none() {
                    return Err(unknown_chat(&id));
                }
                Ok(json!({ "stopped": stopped }))
            }
            "agent.delete" => self.agent_delete(str_param(&params, "chatId")?).await,
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("{method} is not implemented yet"))),
        }
    }

    /// End the running reply (kept as `stopped`) and take no new ones. Called
    /// when the core stops.
    pub async fn agent_shutdown(&self) {
        lock(&self.agent.state).closing = true;
        self.stop_reply(None).await;
    }

    /// Stop the reply of `chat_id` (or whichever runs) and wait for its end.
    async fn stop_reply(&self, chat_id: Option<&str>) -> bool {
        let done = {
            let state = lock(&self.agent.state);
            let Some(r) = state.running.as_ref().filter(|r| chat_id.is_none_or(|id| id == r.chat_id)) else { return false };
            r.stop.store(true, Ordering::SeqCst);
            r.done.clone()
        };
        ended(done).await;
        true
    }

    fn agent_by_id(&self, id: &str) -> Option<Arc<dyn Agent>> {
        self.agent.list.iter().find(|a| a.id() == id).cloned()
    }

    async fn connected(&self) -> Result<Option<Arc<dyn Agent>>, RpcError> {
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        let id = blocking(move || Ok(crate::settings::load(&dir, &key).get(SETTING).and_then(Value::as_str).map(str::to_string))).await?;
        Ok(id.and_then(|id| self.agent_by_id(&id)))
    }

    async fn set_connected(&self, value: Value) -> Result<(), RpcError> {
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        blocking(move || crate::settings::set(&dir, &key, SETTING, value)).await
    }

    async fn detect(agent: &Arc<dyn Agent>) -> Result<Detection, RpcError> {
        let agent = agent.clone();
        blocking(move || Ok(agent.detect())).await
    }

    async fn agent_status(&self) -> Result<Value, RpcError> {
        let connected = self.connected().await?.map(|a| a.id());
        let mut agents = Vec::new();
        for a in &self.agent.list {
            let d = Self::detect(a).await?;
            agents.push(json!({
                "id": a.id(), "name": a.name(), "found": d.found, "version": d.version, "usable": d.usable,
                "problem": d.problem, "help": d.help, "helpUrl": a.help_url(d.problem),
                "destination": a.destination(), "notice": a.notice(),
            }));
        }
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        let look = blocking(move || Ok(look_switch(&dir, &key))).await?;
        Ok(json!({ "connected": connected, "agents": agents, "actions": ["look"], "switches": { "look": look } }))
    }

    async fn agent_set_switch(&self, params: &Value) -> Result<Value, RpcError> {
        if str_param(params, "group")? != "look" {
            return Err(RpcError::new(codes::INVALID_PARAMS, "There is no such switch. This version has: look."));
        }
        let on = params["on"].as_bool().ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "on must be true or false"))?;
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        let value = json!({ "on": on, "notice": LOOK_NOTICE });
        blocking(move || {
            crate::settings::set(&dir, &key, LOOK_SWITCH, value).map_err(|e| {
                eprintln!("ltcd: {e}");
                if e == crate::settings::CANNOT_READ { e } else { SWITCH_NOT_SAVED.into() }
            })
        })
        .await?;
        let status = self.agent_status().await?;
        self.emit("agent.state", status.clone());
        Ok(status)
    }

    /// Found and with every restriction option, or the sentence that says why not.
    async fn require_usable(agent: &Arc<dyn Agent>) -> Result<(), RpcError> {
        let d = Self::detect(agent).await?;
        if d.found && d.usable {
            return Ok(());
        }
        Err(RpcError::failed(d.help.unwrap_or_else(|| format!("{} cannot be used on this computer.", agent.name()))))
    }

    async fn agent_connect(&self, params: &Value) -> Result<Value, RpcError> {
        let id = match params.get("agent") {
            None | Some(Value::Null) => DEFAULT_AGENT.to_string(),
            Some(_) => str_param(params, "agent")?,
        };
        let agent = self.agent_by_id(&id).ok_or_else(|| RpcError::failed(format!("Unknown agent: {id}")))?;
        Self::require_usable(&agent).await?;
        self.set_connected(Value::from(agent.id())).await?;
        let status = self.agent_status().await?;
        self.emit("agent.state", status.clone());
        Ok(status)
    }

    async fn agent_chats(&self) -> Result<Value, RpcError> {
        let (data, state) = (self.ctx.user_dir.clone(), self.agent.state.clone());
        blocking(move || {
            let mut chats = load_all(&data);
            let state = lock(&state);
            let running = state.running.as_ref().and_then(|r| r.chat.as_ref()).map(|c| lock(c).clone());
            if let Some(live) = &running {
                chats.retain(|c| c.id != live.id);
                chats.push(live.clone());
            }
            chats.retain(|c| !state.deleting.contains(&c.id));
            chats.sort_by_key(|c| std::cmp::Reverse((c.updated_at, c.created_at)));
            let running = running.map(|c| c.id);
            Ok(Value::Array(chats.iter().map(|c| c.summary(running.as_ref() == Some(&c.id))).collect()))
        })
        .await
    }

    /// Send these lines again: their Undo may have moved.
    pub(crate) fn agent_lines_changed(&self, lines: &[Line]) {
        if lines.is_empty() {
            return;
        }
        let marks = self.looks().marks();
        for line in lines {
            let live = {
                let state = lock(&self.agent.state);
                state.running.as_ref().filter(|r| r.chat_id == line.chat_id).and_then(|r| r.chat.clone())
            };
            let chat = live.map(|c| lock(&c).clone()).or_else(|| load(&self.ctx.user_dir, &line.chat_id));
            let message = chat.as_ref().and_then(|c| c.messages.iter().find(|m| m.id == line.message_id));
            if let Some(action) = message.and_then(|m| m.actions.iter().find(|a| a.id() == line.action_id)) {
                let action = action.now(&marks);
                self.emit("agent.action", json!({ "chatId": line.chat_id, "messageId": line.message_id, "action": action }));
            }
        }
    }

    async fn agent_chat(&self, id: String) -> Result<Value, RpcError> {
        let (data, state) = (self.ctx.user_dir.clone(), self.agent.state.clone());
        let looks = self.looks();
        let wanted = id.clone();
        let found = blocking(move || {
            let live = {
                let state = lock(&state);
                let running = state.running.as_ref().filter(|r| r.chat_id == wanted);
                running.and_then(|r| r.chat.as_ref()).map(|c| lock(c).clone())
            };
            Ok(match live {
                Some(chat) => Some(chat.full(true, &looks)),
                None => load(&data, &wanted).map(|c| c.full(false, &looks)),
            })
        })
        .await?;
        found.ok_or_else(|| unknown_chat(&id))
    }

    /// Take the one reply slot, or say why not.
    fn reserve(&self, chat_id: &str) -> Result<Slot, RpcError> {
        let mut state = lock(&self.agent.state);
        if state.closing {
            return Err(RpcError::failed("The core is stopping."));
        }
        if state.deleting.contains(chat_id) {
            return Err(unknown_chat(chat_id));
        }
        if state.running.is_some() {
            return Err(RpcError::new(codes::BUSY, "The agent is busy with another reply. Wait for it to finish, or stop it."));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (done, waiting) = watch::channel(());
        state.running = Some(Running { chat_id: chat_id.to_string(), stop: stop.clone(), chat: None, done: waiting });
        Ok(Slot { state: self.agent.state.clone(), stop, _done: done })
    }

    async fn agent_send(self: &Arc<Self>, params: &Value) -> Result<Value, RpcError> {
        let text = str_param(params, "text")?;
        if text.trim().is_empty() {
            return Err(RpcError::failed("Write a message first."));
        }
        let existing = match params.get("chatId") {
            None | Some(Value::Null) => None,
            Some(_) => Some(str_param(params, "chatId")?),
        };
        if let Some(id) = existing.as_deref().filter(|id| !valid_id(id)) {
            return Err(unknown_chat(id));
        }
        // The action groups this app can show. Without any: text only.
        let can: Vec<String> = match params.get("can") {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|_| RpcError::new(codes::INVALID_PARAMS, "can must be a list of words"))?,
        };
        let look = can.iter().any(|group| group == "look");
        let new = existing.is_none();
        let chat_id = existing.unwrap_or_else(new_id);
        let slot = self.reserve(&chat_id)?;

        let data = std::path::absolute(&self.ctx.user_dir).map_err(|e| RpcError::failed(format!("Could not find the data folder: {e}")))?;
        let old = if new { None } else { Some(load(&data, &chat_id).ok_or_else(|| unknown_chat(&chat_id))?) };
        let agent = self.connected().await?.ok_or_else(|| RpcError::failed("No agent is connected. Connect one first (agent.connect)."))?;
        Self::require_usable(&agent).await?;

        let asked = agent.clone();
        let account = blocking(move || Ok(asked.account())).await?.map_err(RpcError::failed)?;

        let now = now_ms();
        let mut chat = old.unwrap_or_else(|| Chat {
            id: chat_id.clone(),
            title: title_of(&text),
            agent: agent.id().to_string(),
            session: None,
            account: Some(account.clone()),
            created_at: now,
            updated_at: now,
            messages: Vec::new(),
            unsaved: false,
            deleted: false,
        });
        if chat.agent != agent.id() {
            return Err(RpcError::failed("This chat belongs to another agent. Start a new chat."));
        }
        if !chat.account.clone().unwrap_or_else(|| agent.earlier_account()).same(&account) {
            return Err(RpcError::failed(format!(
                "This chat was started with another {} account, so nothing was sent. Switch back to that \
                 account to continue it, or start a new chat.",
                agent.name()
            )));
        }
        // The folder of an account can change; the newest one is kept.
        chat.account = Some(account.clone());
        let message = |role, text: String, state| Message { id: new_id(), role, text, at: now, state, error: None, actions: Vec::new() };
        let question = message(Role::User, text.clone(), MessageState::Done);
        let answer = message(Role::Agent, String::new(), MessageState::Streaming);
        let (message_id, reply_id) = (question.id.clone(), answer.id.clone());
        chat.messages.extend([question, answer]);
        chat.updated_at = now;

        // Noted before anything else happens: no entry, no message.
        let sent = match look {
            false => "the message you wrote in the chat",
            true => "the message you wrote in the chat; if you allow look changes and the agent asks, also the current look and the names of saved looks",
        };
        self.record_network(agent.destination(), &format!("Agent chat ({})", agent.name()), sent)
            .await
            .map_err(|e| RpcError::failed(format!("The message was not sent: it could not be noted in the network log. {e}")))?;
        let stopped = || RpcError::failed("The message was not sent: it was stopped.");
        if slot.stop.load(Ordering::SeqCst) {
            return Err(stopped());
        }
        let chat_dir = files_dir(&data, &chat_id).map_err(RpcError::failed)?;
        save(&data, &mut chat).map_err(RpcError::failed)?;
        let look = look.then(|| LOOK_SKILLS.join("\n\n"));
        let turn = Turn { chat_dir, text, system_prompt: SKILLS.join("\n\n"), session: chat.session.clone(), account, look };
        let chat = Arc::new(Mutex::new(chat));
        if let Some(r) = lock(&self.agent.state).running.as_mut() {
            r.chat = Some(chat.clone());
        }
        self.emit("agent.changed", json!({ "chatId": chat_id, "change": if new { "created" } else { "updated" } }));

        let reply = Reply { core: self.clone(), agent, chat, chat_id: chat_id.clone(), message_id: reply_id.clone(), turn, slot };
        std::thread::Builder::new()
            .name("agent-reply".into())
            .spawn(move || reply.run())
            .map_err(|e| RpcError::failed(format!("Could not start the reply: {e}")))?;
        Ok(json!({ "chatId": chat_id, "messageId": message_id, "replyId": reply_id }))
    }

    async fn agent_delete(&self, id: String) -> Result<Value, RpcError> {
        if !valid_id(&id) || !lock(&self.agent.state).deleting.insert(id.clone()) {
            return Err(unknown_chat(&id));
        }
        let out = self.delete_chat(&id).await;
        lock(&self.agent.state).deleting.remove(&id);
        if out.is_ok() {
            self.emit("agent.changed", json!({ "chatId": id, "change": "deleted" }));
        }
        out
    }

    /// `id` is valid and marked as being deleted (no new reply can take it).
    async fn delete_chat(&self, id: &str) -> Result<Value, RpcError> {
        self.stop_reply(Some(id)).await;
        let data = std::path::absolute(&self.ctx.user_dir).map_err(|e| RpcError::failed(format!("Could not find the data folder: {e}")))?;
        let chat = load(&data, id).ok_or_else(|| unknown_chat(id))?;
        // A reply that did not end in time must not write the chat back.
        let late = lock(&self.agent.state).running.as_ref().filter(|r| r.chat_id == id).and_then(|r| r.chat.clone());
        if let Some(live) = &late {
            lock(live).deleted = true;
        }
        let agent = self.agent_by_id(&chat.agent);
        let chat_id = id.to_string();
        let (copy_deleted, note) = blocking(move || {
            let forgotten = match &agent {
                _ if late.is_some() => Err("The reply did not stop in time.".to_string()),
                Some(a) => files_dir(&data, &chat_id)
                    .and_then(|dir| a.forget(&dir, &chat.account.clone().unwrap_or_else(|| a.earlier_account()))),
                None => Err("Its agent is not known any more.".to_string()),
            };
            std::fs::remove_dir_all(chats_dir(&data).join(&chat_id)).map_err(|e| format!("Could not delete the chat: {e}"))?;
            Ok(match forgotten {
                Ok(()) => (true, None),
                Err(why) => {
                    let name = agent.as_ref().map_or("the agent", |a| a.name());
                    (false, Some(format!("The chat was deleted here, but {name} may still keep its own copy of it. {why}")))
                }
            })
        })
        .await?;
        Ok(json!({ "deleted": true, "agentCopyDeleted": copy_deleted, "note": note }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::agent::Reaction;
    use crate::core::{all_hosts, CoreConfig};

    /// Replies "Hi 👋" + " there"; a message "wait" then runs until stopped.
    #[derive(Default)]
    struct Fake {
        runs: AtomicUsize,
        turns: Mutex<Vec<Turn>>,
        unusable: AtomicBool,
        keeps_copy: AtomicBool,
        /// The account in use, empty = the usual one.
        account: Mutex<String>,
        forgotten: Mutex<Vec<Account>>,
        /// What the next replies ask of the app.
        calls: Mutex<Vec<Call>>,
        reactions: Mutex<Vec<Reaction>>,
        /// The chat file to read after each call, and the lines found in it:
        /// what a core killed at that moment would leave.
        stored: Mutex<Option<PathBuf>>,
        lines_stored: Mutex<Vec<usize>>,
    }

    fn account(folder: &str) -> Account {
        Account { folder: folder.into(), id: None }
    }

    impl Agent for Fake {
        fn id(&self) -> &'static str {
            DEFAULT_AGENT
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn help_url(&self, _: Option<&str>) -> &'static str {
            "https://example.invalid"
        }
        fn account(&self) -> Result<Account, String> {
            Ok(account(&lock(&self.account)))
        }
        fn earlier_account(&self) -> Account {
            account("")
        }
        fn destination(&self) -> &'static str {
            "example.invalid (fake)"
        }
        fn notice(&self) -> &'static str {
            "Nowhere."
        }
        fn detect(&self) -> Detection {
            let usable = !self.unusable.load(Ordering::SeqCst);
            Detection { found: true, version: Some("1".into()), usable, problem: (!usable).then_some("too-old"), help: (!usable).then(|| "Update it.".into()) }
        }
        fn run(&self, turn: Turn, stop: Arc<AtomicBool>, on_step: &mut dyn FnMut(Step), act: &mut dyn FnMut(Call) -> Reaction) -> End {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let wait = turn.text == "wait";
            lock(&self.turns).push(turn);
            on_step(Step::Session("session-1".into()));
            on_step(Step::Delta("Hi 👋".into()));
            on_step(Step::Delta(" there".into()));
            for call in std::mem::take(&mut *lock(&self.calls)) {
                let reaction = act(call);
                lock(&self.reactions).push(reaction.clone());
                if let Some(data) = lock(&self.stored).as_ref() {
                    let lines = load_all(data).iter().flat_map(|c| &c.messages).map(|m| m.actions.len()).sum();
                    lock(&self.lines_stored).push(lines);
                }
                match reaction {
                    Reaction::Answer { .. } => {}
                    Reaction::NotOurs => return End::Failed("not ours".into()),
                    Reaction::Stop(why) => return End::Failed(why),
                }
            }
            while wait && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            if wait {
                End::Stopped
            } else {
                End::Done
            }
        }
        fn forget(&self, chat_dir: &Path, account: &Account) -> Result<(), String> {
            lock(&self.forgotten).push(account.clone());
            assert!(chat_dir.is_absolute() && chat_dir.is_dir());
            if self.keeps_copy.load(Ordering::SeqCst) {
                Err("No cleanup.".into())
            } else {
                Ok(())
            }
        }
    }

    fn open(root: &Path) -> Arc<Core> {
        Core::open(CoreConfig {
            data_dir: root.join("data"),
            models_dir: Some(root.join("models")),
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("folders")),
            calendar_allowed_hosts: all_hosts(),
        })
        .unwrap()
    }

    fn with_fake(root: &Path) -> (Arc<Core>, Arc<Fake>) {
        let mut core = open(root);
        let fake = Arc::new(Fake::default());
        Arc::get_mut(&mut core).unwrap().agent.list = vec![fake.clone()];
        (core, fake)
    }

    async fn call(core: &Arc<Core>, method: &str, params: Value) -> Result<Value, RpcError> {
        core.call(method, params, None).await.map(|r| r.0)
    }

    async fn finished(core: &Arc<Core>, id: &Value) -> Value {
        for _ in 0..600 {
            let chat = call(core, "agent.chat", json!({ "chatId": id })).await.unwrap();
            if chat["running"] == false {
                return chat;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the reply did not end");
    }

    #[test]
    fn the_look_instructions_name_every_colour_and_no_field_that_does_not_exist() {
        let text = LOOK_SKILLS.join("\n\n");
        let (colours, _) = text.split_once("## Where each colour shows").unwrap().1.split_once("\n## ").unwrap();
        for (name, _) in crate::look::COLOURS {
            assert!(colours.contains(&format!("`{name}`")), "{name} is not explained");
        }
        // Everything in code marks, anywhere in the text, is a field, a tool or a value of theirs.
        let mut known: Vec<String> = crate::look::fields().iter().flat_map(|(path, ..)| path.split('.').map(str::to_string).collect::<Vec<_>>()).collect();
        known.extend(["look_get", "look_list", "look_set", "look_use", "look_save", "partial", "false", "off"].map(str::to_string));
        for word in text.split('`').skip(1).step_by(2) {
            assert!(known.iter().any(|k| k == word), "`{word}` is not a real name");
        }
    }

    #[tokio::test]
    async fn look_actions_are_offered_only_to_an_app_that_can_show_them() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        for can in [None, Some(json!(null)), Some(json!([])), Some(json!(["recordings"]))] {
            let mut params = json!({ "text": "hi" });
            if let Some(can) = can {
                params["can"] = can;
            }
            let sent = call(&core, "agent.send", params).await.unwrap();
            finished(&core, &sent["chatId"]).await;
        }
        assert!(lock(&fake.turns).iter().all(|t| t.look.is_none() && t.system_prompt == SKILLS.join("\n\n")));
        for bad in [json!("look"), json!([1])] {
            let error = call(&core, "agent.send", json!({ "text": "hi", "can": bad })).await.unwrap_err();
            assert_eq!(error.code, codes::INVALID_PARAMS);
        }

        allow(&core).await;
        lock(&fake.calls).push(Call::Set { changes: json!({ "corners": 8 }), partial: true });
        let mut events = core.subscribe();
        let sent = call(&core, "agent.send", json!({ "text": "rounder", "can": ["look"] })).await.unwrap();
        finished(&core, &sent["chatId"]).await;
        assert_eq!(lock(&fake.turns).last().unwrap().look, Some(LOOK_SKILLS.join("\n\n")));
        assert_eq!(call(&core, "look.get", json!({})).await.unwrap()["look"]["corners"], 8);
        let mut changed = false;
        while let Ok(e) = events.try_recv() {
            changed |= e["type"] == "look.changed";
        }
        assert!(changed);
    }

    async fn allow(core: &Arc<Core>) {
        call(core, "agent.setSwitch", json!({ "group": "look", "on": true })).await.unwrap();
    }

    #[tokio::test]
    async fn look_changes_need_the_users_permission_once() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        let status = call(&core, "agent.connect", json!({})).await.unwrap();
        // Connecting allows nothing: an older app cannot have shown the notice.
        assert_eq!((&status["actions"], &status["switches"]), (&json!(["look"]), &json!({ "look": null })));
        for bad in [json!({ "group": "recordings", "on": true }), json!({ "group": "look", "on": "yes" }), json!({ "group": "look" })] {
            assert_eq!(call(&core, "agent.setSwitch", bad).await.unwrap_err().code, codes::INVALID_PARAMS);
        }
        let ask = |core: Arc<Core>, fake: Arc<Fake>| async move {
            lock(&fake.calls).push(Call::Set { changes: json!({ "corners": 8 }), partial: true });
            let sent = call(&core, "agent.send", json!({ "text": "rounder", "can": ["look"] })).await.unwrap();
            finished(&core, &sent["chatId"]).await;
            let reaction = lock(&fake.reactions).pop().unwrap();
            let corners = call(&core, "look.get", json!({})).await.unwrap()["look"]["corners"].clone();
            (matches!(reaction, Reaction::Answer { refused: true, .. }), corners)
        };
        assert_eq!(ask(core.clone(), fake.clone()).await, (true, json!(12)));
        let mut events = core.subscribe();
        // A late event of the reply before, as on a busy computer.
        core.emit("agent.changed", json!({ "change": "updated" }));
        let off = call(&core, "agent.setSwitch", json!({ "group": "look", "on": false })).await.unwrap();
        assert_eq!(off["switches"]["look"], false);
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|e| e["type"] == "agent.state"));
        assert_eq!(ask(core.clone(), fake.clone()).await, (true, json!(12)));
        allow(&core).await;
        assert_eq!(call(&core, "agent.status", json!({})).await.unwrap()["switches"]["look"], true);
        assert_eq!(ask(core.clone(), fake.clone()).await, (false, json!(8)));
        // An acceptance of an older notice does not count.
        call(&core, "settings.set", json!({ "key": LOOK_SWITCH, "value": { "on": true, "notice": 0 } })).await.unwrap();
        assert!(call(&core, "agent.status", json!({})).await.unwrap()["switches"]["look"].is_null());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_switch_that_cannot_be_saved_says_so_without_a_path() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let (core, _) = with_fake(root.path());
        allow(&core).await;
        let mode = |m| std::fs::set_permissions(&core.ctx.user_dir, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let error = call(&core, "agent.setSwitch", json!({ "group": "look", "on": false })).await;
        mode(0o700);
        assert_eq!(error.unwrap_err().message, SWITCH_NOT_SAVED);
    }

    #[tokio::test]
    async fn a_line_is_stored_at_once_so_a_killed_core_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        allow(&core).await;
        *lock(&fake.stored) = Some(core.ctx.user_dir.clone());
        let set = |corners: u64| Call::Set { changes: json!({ "corners": corners }), partial: true };
        lock(&fake.calls).extend([set(8), set(9)]);
        let sent = call(&core, "agent.send", json!({ "text": "rounder", "can": ["look"] })).await.unwrap();
        finished(&core, &sent["chatId"]).await;
        assert_eq!(*lock(&fake.lines_stored), [1, 2]);
    }

    #[tokio::test]
    async fn what_was_done_is_a_line_of_the_reply_and_undo_moves_with_the_changes() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        allow(&core).await;
        let mut events = core.subscribe();
        let set = |corners: u64| Call::Set { changes: json!({ "corners": corners }), partial: true };
        // Two changes, a refusal, then a shape the app does not know: the reply
        // fails and the two changes stay.
        lock(&fake.calls).extend([set(8), set(9), set(99), Call::Set { changes: json!({ "cursor": 1 }), partial: true }, set(3)]);
        let sent = call(&core, "agent.send", json!({ "text": "rounder", "can": ["look"] })).await.unwrap();
        let chat_id = sent["chatId"].clone();
        let lines = |chat: Value| {
            let lines = chat["messages"][1]["actions"].as_array().unwrap().clone();
            lines.iter().map(|a| (a["status"].as_str().unwrap().to_string(), a["undoable"] == true, a["text"].as_str().unwrap().to_string())).collect::<Vec<_>>()
        };
        let line = |status: &str, undoable, text: &str| (status.to_string(), undoable, text.to_string());
        let chat = finished(&core, &chat_id).await;
        assert_eq!(chat["messages"][1]["state"], "failed");
        assert_eq!(
            lines(chat.clone()),
            [
                line("done", false, "Look changed: corners"),
                line("done", true, "Look changed: corners"),
                line("refused", false, "Look not changed: corners can be 0 to 20."),
            ]
        );
        assert_eq!(call(&core, "look.get", json!({})).await.unwrap()["look"]["corners"], 9);

        // (id, status, undoable) of every agent.action since the last look.
        let mut seen = move || {
            let mut out = Vec::new();
            while let Ok(e) = events.try_recv() {
                if e["type"] == "agent.action" {
                    assert_eq!((&e["chatId"], &e["messageId"]), (&chat_id, &sent["replyId"]));
                    out.push((e["action"]["id"].clone(), e["action"]["status"].clone(), e["action"]["undoable"].clone()));
                }
            }
            out
        };
        let ids: Vec<Value> = chat["messages"][1]["actions"].as_array().unwrap().iter().map(|a| a["id"].clone()).collect();
        let event = |i: usize, status: &str, undoable: bool| (ids[i].clone(), json!(status), json!(undoable));
        assert_eq!(seen(), [event(0, "done", true), event(1, "done", true), event(0, "done", false), event(2, "refused", false)]);

        // Undo from the app: the newest is undone, the one before can be again.
        let change = chat["messages"][1]["actions"][1]["change"].clone();
        call(&core, "look.undo", json!({ "change": change })).await.unwrap();
        assert_eq!(seen(), [event(1, "undone", false), event(0, "done", true)]);
        let chat_id = chat["id"].clone();
        let after = lines(call(&core, "agent.chat", json!({ "chatId": chat_id })).await.unwrap());
        assert_eq!(after[0], line("done", true, "Look changed: corners"));
        assert_eq!(after[1], line("undone", false, "Look changed: corners. Undone."));
        // A change by hand takes Undo off the lines.
        call(&core, "look.set", json!({ "changes": { "corners": 3 } })).await.unwrap();
        assert_eq!(seen(), [event(0, "done", false)]);
        assert!(!lines(call(&core, "agent.chat", json!({ "chatId": chat_id })).await.unwrap()).iter().any(|l| l.1));
    }

    #[tokio::test]
    async fn refuses_without_starting_the_agent() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        let send = |params| call(&core, "agent.send", params);
        assert!(send(json!({ "text": "hello" })).await.unwrap_err().message.contains("No agent is connected"));
        fake.unusable.store(true, Ordering::SeqCst);
        assert_eq!(call(&core, "agent.connect", json!({})).await.unwrap_err().message, "Update it.");
        fake.unusable.store(false, Ordering::SeqCst);
        assert!(call(&core, "agent.connect", json!({ "agent": "other" })).await.is_err());
        assert_eq!(call(&core, "agent.connect", json!({})).await.unwrap()["connected"], DEFAULT_AGENT);
        assert!(send(json!({ "text": "  \n" })).await.is_err());
        for id in ["../../x", "00000000-0000-4000-8000-000000000000"] {
            assert!(send(json!({ "text": "hello", "chatId": id })).await.unwrap_err().message.contains("No chat"));
            for method in ["agent.chat", "agent.stop", "agent.delete"] {
                assert!(call(&core, method, json!({ "chatId": id })).await.is_err(), "{method} {id}");
            }
        }
        fake.unusable.store(true, Ordering::SeqCst);
        assert!(send(json!({ "text": "hello" })).await.is_err());
        assert_eq!(fake.runs.load(Ordering::SeqCst), 0);
        assert_eq!(call(&core, "agent.chats", json!({})).await.unwrap(), json!([]));
        // A refused send does not keep the reply slot.
        assert!(lock(&core.agent.state).running.is_none());
    }

    #[tokio::test]
    async fn chats_stream_continue_and_are_deleted() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        let mut events = core.subscribe();
        let sent = call(&core, "agent.send", json!({ "text": "a secret question\nmore" })).await.unwrap();
        let id = sent["chatId"].clone();
        let chat = finished(&core, &id).await;
        assert_eq!(chat["title"], "a secret question");
        assert_eq!(chat["messages"][0]["id"], sent["messageId"]);
        assert_eq!(chat["messages"][1]["id"], sent["replyId"]);
        assert_eq!(chat["messages"][1]["text"], "Hi 👋 there");
        assert_eq!(chat["messages"][1]["state"], "done");
        assert_eq!(chat["messages"][1]["error"], Value::Null);

        let mut offsets = Vec::new();
        let mut logged = Vec::new();
        while let Ok(e) = events.try_recv() {
            match e["type"].as_str().unwrap() {
                "agent.delta" => offsets.push(e["offset"].as_u64().unwrap()),
                "network.request" => logged.push(e.to_string()),
                _ => {}
            }
        }
        // UTF-16: the emoji is two units.
        assert_eq!(offsets, [0, 5]);
        assert_eq!(logged.len(), 1);
        assert!(!logged[0].contains("secret"));

        call(&core, "agent.send", json!({ "text": "again", "chatId": id })).await.unwrap();
        assert_eq!(finished(&core, &id).await["messages"].as_array().unwrap().len(), 4);
        let turns = lock(&fake.turns).clone();
        assert_eq!(turns[0].session, None);
        assert_eq!(turns[1].session.as_deref(), Some("session-1"));
        assert_eq!(turns[0].chat_dir, turns[1].chat_dir);
        assert_eq!(std::fs::read_dir(&turns[0].chat_dir).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&turns[0].chat_dir), 0o700);
            assert_eq!(mode(&chat_file(core.data_dir(), id.as_str().unwrap())), 0o600);
        }

        let gone = call(&core, "agent.delete", json!({ "chatId": id })).await.unwrap();
        assert_eq!(gone, json!({ "deleted": true, "agentCopyDeleted": true, "note": null }));
        assert!(!turns[0].chat_dir.exists());
        assert_eq!(call(&core, "agent.chats", json!({})).await.unwrap(), json!([]));
    }

    #[tokio::test]
    async fn one_reply_at_a_time_and_stopping() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        let (a, b) = tokio::join!(call(&core, "agent.send", json!({ "text": "wait" })), call(&core, "agent.send", json!({ "text": "wait" })));
        let (sent, busy) = match (a, b) {
            (Ok(s), Err(e)) | (Err(e), Ok(s)) => (s, e),
            other => panic!("{other:?}"),
        };
        assert_eq!(busy.code, codes::BUSY);
        // contract.md 1.1: the desktop shell only passes the text on.
        assert!(busy.message.contains("busy"), "{}", busy.message);
        let id = sent["chatId"].clone();
        assert!(!core.is_busy());
        assert_eq!(call(&core, "agent.chats", json!({})).await.unwrap()[0]["running"], true);
        assert_eq!(call(&core, "agent.stop", json!({ "chatId": id })).await.unwrap()["stopped"], true);
        let chat = call(&core, "agent.chat", json!({ "chatId": id })).await.unwrap();
        assert_eq!((&chat["running"], &chat["messages"][1]["state"]), (&json!(false), &json!("stopped")));
        assert_eq!(call(&core, "agent.stop", json!({ "chatId": id })).await.unwrap()["stopped"], false);

        // Disconnect stops the reply and keeps the chat.
        call(&core, "agent.send", json!({ "text": "wait", "chatId": id })).await.unwrap();
        assert_eq!(call(&core, "agent.disconnect", json!({})).await.unwrap()["connected"], Value::Null);
        assert_eq!(finished(&core, &id).await["messages"][3]["state"], "stopped");
        assert!(call(&core, "agent.send", json!({ "text": "hello", "chatId": id })).await.is_err());

        // Delete while running; the agent's copy stays.
        call(&core, "agent.connect", json!({})).await.unwrap();
        fake.keeps_copy.store(true, Ordering::SeqCst);
        call(&core, "agent.send", json!({ "text": "wait", "chatId": id })).await.unwrap();
        let gone = call(&core, "agent.delete", json!({ "chatId": id })).await.unwrap();
        assert_eq!(gone["agentCopyDeleted"], false);
        assert!(gone["note"].as_str().unwrap().contains("own copy"));
        assert_eq!(call(&core, "agent.chats", json!({})).await.unwrap(), json!([]));

        // Shutdown keeps the reply as stopped, and nothing new starts.
        let id = call(&core, "agent.send", json!({ "text": "wait" })).await.unwrap()["chatId"].clone();
        while call(&core, "agent.chat", json!({ "chatId": id })).await.unwrap()["messages"][1]["text"] != "Hi 👋 there" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        core.agent_shutdown().await;
        let saved = load(core.data_dir(), id.as_str().unwrap()).unwrap();
        assert_eq!(saved.messages[1].state, MessageState::Stopped);
        assert_eq!(saved.messages[1].text, "Hi 👋 there");
        assert!(call(&core, "agent.send", json!({ "text": "hello" })).await.is_err());
    }

    /// Read up to the last event of the reply, sent just after it reads as ended.
    async fn ended_event(events: &mut tokio::sync::broadcast::Receiver<Value>) {
        let ended = async {
            loop {
                let event = events.recv().await.unwrap();
                if event["type"] == "agent.changed" && event["change"] == "updated" {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), ended).await.expect("the reply never ended");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nothing_is_sent_without_a_network_entry() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        let mut events = core.subscribe();
        let id = call(&core, "agent.send", json!({ "text": "hello" })).await.unwrap()["chatId"].clone();
        ended_event(&mut events).await;
        let before = finished(&core, &id).await;
        let chats = call(&core, "agent.chats", json!({})).await.unwrap();
        // The settings file (the log) cannot be replaced; the chats still can.
        let mode = |m| std::fs::set_permissions(core.data_dir(), std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let again = call(&core, "agent.send", json!({ "text": "again", "chatId": id })).await;
        let new = call(&core, "agent.send", json!({ "text": "new" })).await;
        mode(0o700);
        for refused in [again, new] {
            assert!(refused.unwrap_err().message.contains("network log"));
        }
        assert_eq!(fake.runs.load(Ordering::SeqCst), 1);
        assert_eq!(call(&core, "agent.chat", json!({ "chatId": id })).await.unwrap(), before);
        assert_eq!(call(&core, "agent.chats", json!({})).await.unwrap(), chats);
        assert!(events.try_recv().is_err(), "no event for a message that was not sent");
        assert!(lock(&core.agent.state).running.is_none());
    }

    #[tokio::test]
    async fn entries_made_at_the_same_moment_all_stay() {
        let root = tempfile::tempdir().unwrap();
        let core = open(root.path());
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..30 {
            let core = core.clone();
            tasks.spawn(async move { core.record_network("example.invalid", "why", "sent").await });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap().unwrap();
        }
        let settings = crate::settings::load(core.data_dir(), &core.engine.config.secret_key);
        let log: Vec<Value> = serde_json::from_str(settings["network-log"].as_str().unwrap()).unwrap();
        assert_eq!(log.len(), 30);
    }

    #[tokio::test]
    async fn a_chat_belongs_to_the_account_it_was_started_with() {
        let root = tempfile::tempdir().unwrap();
        let (core, fake) = with_fake(root.path());
        call(&core, "agent.connect", json!({})).await.unwrap();
        *lock(&fake.account) = "/accounts/second".into();
        let mut events = core.subscribe();
        let id = call(&core, "agent.send", json!({ "text": "hello" })).await.unwrap()["chatId"].clone();
        ended_event(&mut events).await;
        let before = finished(&core, &id).await;
        let saved = std::fs::read(chat_file(core.data_dir(), id.as_str().unwrap())).unwrap();

        *lock(&fake.account) = String::new();
        let refused = call(&core, "agent.send", json!({ "text": "again", "chatId": id })).await.unwrap_err();
        assert!(refused.message.contains("another Fake account"), "{}", refused.message);
        assert_eq!(fake.runs.load(Ordering::SeqCst), 1);
        assert!(events.try_recv().is_err(), "nothing logged, no event");
        assert_eq!(std::fs::read(chat_file(core.data_dir(), id.as_str().unwrap())).unwrap(), saved);
        assert_eq!(call(&core, "agent.chat", json!({ "chatId": id })).await.unwrap(), before);
        assert!(lock(&core.agent.state).running.is_none());

        // A chat from before accounts were noted belongs to the usual one.
        let mut old = load(core.data_dir(), id.as_str().unwrap()).unwrap();
        old.account = None;
        save(core.data_dir(), &mut old).unwrap();
        *lock(&fake.account) = "/accounts/second".into();
        assert!(call(&core, "agent.send", json!({ "text": "again", "chatId": id })).await.is_err());
        *lock(&fake.account) = String::new();
        call(&core, "agent.send", json!({ "text": "again", "chatId": id })).await.unwrap();
        finished(&core, &id).await;
        assert_eq!(load(core.data_dir(), id.as_str().unwrap()).unwrap().account, Some(account("")));

        // Delete goes to the chat's account, whichever is in use.
        *lock(&fake.account) = "/accounts/second".into();
        let other = call(&core, "agent.send", json!({ "text": "hello" })).await.unwrap()["chatId"].clone();
        finished(&core, &other).await;
        *lock(&fake.account) = String::new();
        call(&core, "agent.delete", json!({ "chatId": other })).await.unwrap();
        call(&core, "agent.delete", json!({ "chatId": id })).await.unwrap();
        assert_eq!(*lock(&fake.forgotten), [account("/accounts/second"), account("")]);
    }

    #[test]
    fn a_crashed_reply_is_stopped_at_start() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let id = new_id();
        let mut chat = Chat {
            id: id.clone(),
            title: "t".into(),
            agent: DEFAULT_AGENT.into(),
            session: None,
            account: None,
            created_at: 1,
            updated_at: 1,
            messages: vec![Message { id: new_id(), role: Role::Agent, text: "half".into(), at: 1, state: MessageState::Streaming, error: None, actions: Vec::new() }],
            unsaved: false,
            deleted: false,
        };
        save(&data, &mut chat).unwrap();
        let core = open(root.path());
        let chat = load(core.data_dir(), &id).unwrap();
        assert_eq!((chat.messages[0].state, chat.messages[0].text.as_str()), (MessageState::Stopped, "half"));
    }

    #[test]
    fn titles() {
        assert_eq!(title_of("\n  Hello  \nworld"), "Hello");
        assert_eq!(title_of(&"ä".repeat(70)), format!("{}…", "ä".repeat(TITLE_CHARS)));
    }
}
