//! `look.*`.
use std::sync::Arc;

use ltc_protocol::{codes, RpcError};
use serde_json::{json, Value};

use super::store::{Done, Fail, Looks};
use crate::core::{str_param, Core};

fn invalid(why: &str) -> RpcError {
    RpcError::new(codes::INVALID_PARAMS, why)
}

/// A left-out (or null) yes/no parameter is `otherwise`.
fn flag(params: &Value, name: &str, otherwise: bool) -> Result<bool, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(otherwise),
        Some(v) => v.as_bool().ok_or_else(|| invalid(&format!("{name} must be true or false"))),
    }
}

impl Core {
    pub(crate) fn looks(&self) -> Looks {
        Looks { dir: self.ctx.user_dir.clone(), key: self.engine.config.secret_key }
    }

    /// Run `work` on the looks without holding up anything else.
    pub(crate) async fn on_looks<T: Send + 'static>(
        &self,
        work: impl FnOnce(Looks) -> Result<T, Fail> + Send + 'static,
    ) -> Result<T, RpcError> {
        let looks = self.looks();
        match tokio::task::spawn_blocking(move || work(looks)).await {
            Ok(out) => out.map_err(|e| RpcError::failed(e.sentence())),
            Err(e) => Err(RpcError::failed(format!("Background task failed: {e}"))),
        }
    }

    /// Tell every client, when something was stored.
    pub(crate) fn look_changed(&self, rev: u64) {
        self.emit("look.changed", json!({ "rev": rev }));
    }

    /// The answer of a method that changes the look.
    fn changed(&self, before: u64, done: &Done) -> Value {
        if done.rev != before {
            self.look_changed(done.rev);
        }
        self.agent_lines_changed(&done.touched);
        let mut out = self.looks().get();
        out["changed"] = json!(done.changed);
        out
    }

    pub(crate) async fn look_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "look.get" => self.on_looks(|l| Ok(l.get())).await,
            "look.list" => self.on_looks(|l| Ok(l.list())).await,
            "look.set" => {
                let partial = flag(&params, "partial", true)?;
                let changes = params["changes"].clone();
                let (before, done) = self.on_looks(move |l| Ok((l.rev().unwrap_or(0), l.set(&changes, partial, None)?))).await?;
                Ok(self.changed(before, &done))
            }
            "look.use" => {
                let id = str_param(&params, "id")?;
                let (before, (done, _)) = self.on_looks(move |l| Ok((l.rev().unwrap_or(0), l.use_look(&id, None)?))).await?;
                Ok(self.changed(before, &done))
            }
            "look.undo" => {
                let only = match params.get("change") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| invalid("change must be a whole number"))?),
                };
                let (before, done) = self.on_looks(move |l| Ok((l.rev().unwrap_or(0), l.undo(only)?))).await?;
                Ok(self.changed(before, &done))
            }
            "look.save" => {
                let (name, replace) = (str_param(&params, "name")?, flag(&params, "replace", false)?);
                let out = self.on_looks(move |l| l.save(&name, replace)).await?;
                self.look_changed(out["rev"].as_u64().unwrap_or(0));
                Ok(out)
            }
            "look.rename" => {
                let (id, name) = (str_param(&params, "id")?, str_param(&params, "name")?);
                let out = self.on_looks(move |l| l.rename(&id, &name)).await?;
                self.look_changed(out["rev"].as_u64().unwrap_or(0));
                Ok(out)
            }
            "look.delete" => {
                let id = str_param(&params, "id")?;
                let out = self.on_looks(move |l| l.delete(&id)).await?;
                self.look_changed(out["rev"].as_u64().unwrap_or(0));
                Ok(out)
            }
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("{method} is not implemented yet"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{all_hosts, CoreConfig};

    #[tokio::test]
    async fn changes_are_announced_and_refusals_are_not() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::open(CoreConfig {
            data_dir: root.path().join("data"),
            models_dir: Some(root.path().join("models")),
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.path().join("folders")),
            calendar_allowed_hosts: all_hosts(),
        })
        .unwrap();
        let mut events = core.subscribe();
        let call = |method: &'static str, params: Value| {
            let core = core.clone();
            async move { core.call(method, params, None).await.map(|r| r.0) }
        };
        let set = call("look.set", json!({ "changes": { "base": "dark", "corners": 8 } })).await.unwrap();
        assert_eq!((&set["changed"], &set["look"]["corners"]), (&json!(["dark", "corners"]), &json!(8)));
        assert_eq!(events.try_recv().unwrap(), json!({ "type": "look.changed", "rev": set["rev"] }));
        let bad = call("look.set", json!({ "changes": { "corners": 21 } })).await.unwrap_err();
        assert!(bad.message.contains("corners"), "{}", bad.message);
        assert!(call("look.set", json!({ "changes": {}, "partial": "no" })).await.is_err());
        let same = call("look.set", json!({ "changes": { "corners": 8 } })).await.unwrap();
        assert_eq!((&same["changed"], &same["rev"]), (&json!([]), &set["rev"]));
        assert!(events.try_recv().is_err());
        // partial: false starts from the standard look.
        let whole = call("look.set", json!({ "changes": { "frame": 3 }, "partial": false })).await.unwrap();
        assert_eq!(whole["look"]["corners"], 12);
        let undone = call("look.undo", json!({})).await.unwrap();
        assert_eq!(undone["look"], set["look"]);
        let id = call("look.save", json!({ "name": "Mine" })).await.unwrap()["id"].clone();
        call("look.rename", json!({ "id": id, "name": "Ours" })).await.unwrap();
        assert_eq!(call("look.list", json!({})).await.unwrap()[6]["name"], "Ours");
        assert_eq!(call("look.use", json!({ "id": "night" })).await.unwrap()["name"], "Night");
        call("look.delete", json!({ "id": id })).await.unwrap();
        let mut revs = Vec::new();
        while let Ok(e) = events.try_recv() {
            assert_eq!(e["type"], "look.changed");
            revs.push(e["rev"].as_u64().unwrap());
        }
        assert_eq!(revs.len(), 6);
        assert!(revs.windows(2).all(|w| w[0] < w[1]), "{revs:?}");
        // The look is not a setting: the plain settings call cannot write it.
        call("settings.set", json!({ "key": "look", "value": "x" })).await.unwrap();
        assert_eq!(call("look.get", json!({})).await.unwrap()["name"], "Night");
    }
}
