//! Server request IDs belong to one app-server connection. Give both local
//! consumers a fresh handle for each occurrence, including when a native ID
//! is reused. Only this book may commit an answer or start a file transfer.

use std::collections::{HashMap, VecDeque};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::MAX_CALLS;

struct Request {
    native: Value,
    thread: String,
    claimed: bool,
    early: Option<Value>,
}

#[derive(Default)]
pub(super) struct Requests {
    next: u64,
    active: HashMap<u64, Request>,
    // A serverRequest/resolved can follow a local or Telegram response.
    answered: VecDeque<(String, Value, u64)>,
}

impl Requests {
    pub fn register(&mut self, thread: &str, msg: &mut Value, early: bool) -> Result<()> {
        ensure!(
            self.active.len() < MAX_CALLS,
            "too many outstanding Codex requests"
        );
        let native = msg["id"].take();
        ensure!(
            native.is_i64() || native.as_str().is_some_and(|s| s.len() <= 256),
            "invalid Codex request id"
        );
        ensure!(
            !self.active.values().any(|r| r.native == native),
            "duplicate active Codex request id"
        );
        self.next += 1;
        msg["id"] = json!(self.next);
        let early = early.then(|| msg.clone());
        self.active.insert(
            self.next,
            Request {
                native,
                thread: thread.to_owned(),
                early,
                claimed: false,
            },
        );
        Ok(())
    }

    pub fn replay(&mut self, thread: &str) -> Vec<Value> {
        let mut frames: Vec<_> = self
            .active
            .values_mut()
            .filter(|r| r.thread == thread)
            .filter_map(|r| r.early.take())
            .collect();
        frames.sort_by_key(|msg| msg["id"].as_u64());
        frames
    }

    /// Native thread of this exact handle, including a subagent. An
    /// answer from a root can only consume a handle owned by it or by
    /// its still-bound child. The native id is never used for lookup.
    pub fn take_authorized(
        &mut self,
        owner: &str,
        children: &HashMap<String, String>,
        id: &Value,
    ) -> Option<Value> {
        let source = &self.active.get(&id.as_u64()?)?.thread;
        if source != owner && children.get(source).is_none_or(|parent| parent != owner) {
            return None;
        }
        let source = source.clone();
        self.take(Some(&source), id).map(|(_, native)| native)
    }

    pub fn claim(&mut self, thread: &str, id: &Value) -> bool {
        let Some(r) = id.as_u64().and_then(|id| self.active.get_mut(&id)) else {
            return false;
        };
        if r.thread != thread || r.claimed {
            return false;
        }
        r.claimed = true;
        true
    }

    pub fn take(&mut self, thread: Option<&str>, id: &Value) -> Option<(String, Value)> {
        let local = id.as_u64()?;
        let r = self.active.get(&local)?;
        if thread.is_some_and(|owner| owner != r.thread) || (r.claimed && thread.is_none()) {
            return None;
        }
        let r = self.active.remove(&local)?;
        if self.answered.len() >= 256 {
            self.answered.pop_front();
        }
        self.answered
            .push_back((r.thread.clone(), r.native.clone(), local));
        Some((r.thread, r.native))
    }

    pub fn resolve(&mut self, thread: &str, native: &Value) -> Option<Value> {
        if let Some((&id, _)) = self
            .active
            .iter()
            .find(|(_, r)| r.thread == thread && r.native == *native)
        {
            self.active.remove(&id);
            return Some(json!(id));
        }
        let i = self
            .answered
            .iter()
            .rposition(|(t, key, _)| t == thread && key == native)?;
        self.answered.remove(i).map(|(_, _, id)| json!(id))
    }

    /// A terminal child event invalidates queued decisions immediately.
    /// Keep the native-to-local mapping for a later serverRequest/resolved.
    pub fn retire(&mut self, thread: &str) {
        let pending: Vec<_> = self
            .active
            .iter()
            .filter(|(_, req)| req.thread == thread)
            .map(|(id, _)| json!(id))
            .collect();
        for id in pending {
            self.take(Some(thread), &id);
        }
    }

    pub fn close(&mut self, thread: &str) {
        self.active.retain(|_, r| r.thread != thread);
        self.answered.retain(|(owner, _, _)| owner != thread);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_id_reuse_does_not_retarget_a_late_terminal_or_telegram_answer() {
        let mut book = Requests::default();
        let mut a = json!({"id":7});
        book.register("a", &mut a, false).unwrap();
        assert_eq!(book.take(Some("a"), &a["id"]), Some(("a".into(), json!(7))));
        let mut b = json!({"id":7});
        book.register("b", &mut b, false).unwrap();
        assert_ne!(a, b);
        assert!(book.take(None, &a["id"]).is_none());
        assert!(book.take(Some("a"), &b["id"]).is_none());
        assert_eq!(book.resolve("a", &json!(7)), Some(a["id"].clone()));
        assert_eq!(book.take(None, &b["id"]), Some(("b".into(), json!(7))));
    }

    #[test]
    fn a_parent_may_answer_only_its_current_child_and_cannot_claim_a_child_upload() {
        let mut book = Requests::default();
        let mut frame = json!({"id":7});
        book.register("child", &mut frame, false).unwrap();
        let mut owners = HashMap::from([("child".to_owned(), "parent".to_owned())]);
        assert!(
            book.take_authorized("other", &owners, &frame["id"])
                .is_none()
        );
        assert!(!book.claim("parent", &frame["id"]));
        assert_eq!(
            book.take_authorized("parent", &owners, &frame["id"]),
            Some(json!(7))
        );
        assert_eq!(book.resolve("child", &json!(7)), Some(frame["id"].clone()));
        book.register("child", &mut frame, false).unwrap();
        owners.clear();
        assert!(
            book.take_authorized("parent", &owners, &frame["id"])
                .is_none()
        );
    }

    #[test]
    fn interrupt_revokes_a_queued_response_before_the_parent_processes_the_event() {
        let mut book = Requests::default();
        let children = HashMap::from([("child".to_owned(), "parent".to_owned())]);
        let mut frame = json!({"id":12});
        book.register("child", &mut frame, false).unwrap();
        book.retire("child");
        assert!(
            book.take_authorized("parent", &children, &frame["id"])
                .is_none()
        );
        assert!(book.take(None, &frame["id"]).is_none());
        assert_eq!(book.resolve("child", &json!(12)), Some(frame["id"].clone()));
    }

    #[test]
    fn a_resolution_already_seen_by_the_router_fences_a_pending_upload() {
        let mut book = Requests::default();
        let mut frame = json!({"id":"native"});
        book.register("a", &mut frame, true).unwrap();
        assert!(book.replay("b").is_empty());
        assert_eq!(book.replay("a"), vec![frame.clone()]);
        assert!(book.replay("a").is_empty());
        book.resolve("a", &json!("native")).unwrap();
        assert!(!book.claim("a", &frame["id"]));
        let mut next = json!({"id":"native"});
        book.register("a", &mut next, false).unwrap();
        assert!(!book.claim("a", &frame["id"]));
        assert!(book.claim("a", &next["id"]));
        assert!(!book.claim("a", &next["id"]));
        assert!(book.take(None, &next["id"]).is_none());
        assert!(book.take(Some("a"), &next["id"]).is_some());
    }
}
