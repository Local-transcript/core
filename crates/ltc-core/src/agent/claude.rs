//! Claude Code, run headless with every tool off. (Part A.)
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::{Agent, Detection, End, Step, Turn};

pub(crate) struct ClaudeCode;

impl Agent for ClaudeCode {
    fn id(&self) -> &'static str {
        "claude-code"
    }
    fn name(&self) -> &'static str {
        "Claude Code"
    }
    fn help_url(&self) -> &'static str {
        "https://code.claude.com/docs/en/setup"
    }
    fn destination(&self) -> &'static str {
        "api.anthropic.com (via Claude Code)"
    }
    fn notice(&self) -> &'static str {
        "Messages go to Anthropic through your own Claude account. Your meetings are not shared."
    }
    fn detect(&self) -> Detection {
        Detection::default()
    }
    fn run(&self, _turn: Turn, _stop: Arc<AtomicBool>, _on_step: &mut dyn FnMut(Step)) -> End {
        End::Failed("not built yet".into())
    }
    fn forget(&self, _chat_dir: &Path) -> Result<(), String> {
        Err("not built yet".into())
    }
}
