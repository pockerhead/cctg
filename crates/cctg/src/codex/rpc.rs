//! JSON-RPC router. The terminal keeps its own request ids. Private calls
//! use a disjoint namespace, and replies to server requests are serialized
//! here so a local answer and a Telegram button cannot both take effect.

mod requests;

use std::collections::{HashMap, HashSet};
use std::future::pending;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::session::Session;
use super::transport::Peer;
use super::{Device, file_tools};
use crate::wire::is_thread_id;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CALLS: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// An actual JSON-RPC error. Do not retry the same operation.
    Rejected,
    /// Timeout or transport loss. The server may have taken the input.
    Unconfirmed,
}

pub(super) enum Client {
    Terminal(Box<Peer>),
    Attached,
    Headless,
}

#[derive(Clone)]
pub(super) struct Rpc {
    pub headless: bool,
    thread: String,
    tx: mpsc::Sender<Outgoing>,
}

enum Outgoing {
    RestoredChild {
        root: String,
        id: String,
    },
    Call {
        method: &'static str,
        params: Value,
        answer: oneshot::Sender<Option<Value>>,
    },
    Claim {
        thread: String,
        id: Value,
        granted: oneshot::Sender<bool>,
    },
    Answer {
        thread: String,
        id: Value,
        result: Option<Value>,
    },
}

fn response(id: Value, result: Option<Value>) -> Value {
    match result {
        Some(result) => json!({"id":id, "result":result}),
        None => json!({"id":id, "error":{"code":-32601, "message":"Unsupported headless request"}}),
    }
}

impl Rpc {
    pub async fn call(&self, method: &'static str, params: Value) -> Option<Value> {
        self.try_call(method, params).await.ok()
    }

    pub async fn try_call(
        &self,
        method: &'static str,
        mut params: Value,
    ) -> Result<Value, Failure> {
        if method.starts_with("thread/") || method.starts_with("turn/") || method == "review/start"
        {
            params["threadId"] = json!(self.thread);
        }
        self.send_request(method, params).await
    }

    pub async fn children(&self) -> Option<Vec<(String, String)>> {
        let reply = self
            .request(
                "thread/list",
                json!({
                    "parentThreadId":self.thread, "sourceKinds":["subAgentThreadSpawn"],
                    "limit":100, "archived":false
                }),
            )
            .await?;
        let mut active = Vec::new();
        for thread in reply["data"].as_array()? {
            if thread["parentThreadId"] != self.thread || thread["status"]["type"] != "active" {
                continue;
            }
            if let Some(id) = thread["id"].as_str().filter(|s| is_thread_id(s)) {
                let name = thread
                    .pointer("/source/subAgent/thread_spawn/agent_path")
                    .or_else(|| thread.get("agentNickname"))
                    .and_then(Value::as_str)
                    .unwrap_or("Codex");
                active.push((id.into(), super::limit(name, 128)));
            }
        }
        Some(active)
    }

    fn direct_child(&self, thread: &Value) -> bool {
        thread["parentThreadId"] == self.thread
            && thread
                .pointer("/source/subAgent/thread_spawn/parent_thread_id")
                .is_some_and(|parent| parent == &self.thread)
    }

    pub fn is_root(&self, id: &str) -> bool {
        self.thread == id
    }

    pub async fn restore_child(&self, id: &str) {
        let _ = self
            .tx
            .send(Outgoing::RestoredChild {
                root: self.thread.clone(),
                id: id.into(),
            })
            .await;
    }

    pub async fn active_child(&self, id: &str) -> bool {
        if !is_thread_id(id) {
            return false;
        }
        let Some(reply) = self.request("thread/read", json!({"threadId":id})).await else {
            return false;
        };
        let thread = &reply["thread"];
        thread["id"] == id && thread["status"]["type"] == "active" && self.direct_child(thread)
    }

    pub async fn history(&self, thread: &str, cwd: &std::path::Path, child: bool) -> Option<Value> {
        if !is_thread_id(thread) {
            return None;
        }
        let reply = self
            .request("thread/read", json!({"threadId":thread}))
            .await?;
        let known = &reply["thread"];
        let authorized = if child {
            self.direct_child(known)
        } else {
            root(known)
                && std::path::Path::new(&crate::device::canonical_cwd(known["cwd"].as_str()?))
                    == cwd
        };
        if !authorized || known["id"] != thread {
            return None;
        }
        self.request(
            "thread/turns/list",
            json!({
                "threadId":thread,"limit":100,"itemsView":"full","deferImages":true
            }),
        )
        .await
    }

    async fn request(&self, method: &'static str, params: Value) -> Option<Value> {
        self.send_request(method, params).await.ok()
    }

    async fn send_request(&self, method: &'static str, params: Value) -> Result<Value, Failure> {
        let (answer, rx) = oneshot::channel();
        timeout(CALL_TIMEOUT, async {
            self.tx
                .send(Outgoing::Call {
                    method,
                    params,
                    answer,
                })
                .await
                .ok()?;
            rx.await.ok()
        })
        .await
        .ok()
        .flatten()
        .ok_or(Failure::Unconfirmed)?
        .ok_or(Failure::Rejected)
    }

    /// Serialize the irreversible file-send decision with terminal answers
    /// and server cancellations already observed by the router.
    pub async fn claim(&self, id: &Value) -> bool {
        let (granted, rx) = oneshot::channel();
        timeout(CALL_TIMEOUT, async {
            self.tx
                .send(Outgoing::Claim {
                    thread: self.thread.clone(),
                    id: id.clone(),
                    granted,
                })
                .await
                .ok()?;
            rx.await.ok()
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    }

    pub async fn answer(&self, id: Value, result: Value) {
        self.respond(id, Some(result)).await;
    }

    pub async fn respond(&self, id: Value, result: Option<Value>) {
        let _ = self
            .tx
            .send(Outgoing::Answer {
                thread: self.thread.clone(),
                id,
                result,
            })
            .await;
    }
}

pub(super) struct Router {
    server: Peer,
    tui: Option<Box<Peer>>,
    headless: bool,
    device: Device,
    tx: mpsc::Sender<Outgoing>,
    rx: mpsc::Receiver<Outgoing>,
    calls: HashMap<String, oneshot::Sender<Option<Value>>>,
    // Only explicit TUI opens can publish a session. A broadcast
    // thread/started includes title generators and unrelated sessions.
    opening: HashMap<String, &'static str>,
    sessions: HashMap<String, Session>,
    // A child has no slot. Only its consent requests and their resolutions
    // are eligible for delivery to the parent.
    children: HashMap<String, String>,
    waiting: requests::Requests,
    last_thread: Option<String>,
    request: u64,
}

impl Router {
    pub fn new(server: Peer, client: Client, device: Device) -> Self {
        let (tx, rx) = mpsc::channel(MAX_CALLS);
        let headless = matches!(client, Client::Headless);
        let tui = match client {
            Client::Terminal(peer) => Some(peer),
            Client::Attached | Client::Headless => None,
        };
        Self {
            server,
            tui,
            headless,
            device,
            tx,
            rx,
            calls: HashMap::new(),
            opening: HashMap::new(),
            sessions: HashMap::new(),
            children: HashMap::new(),
            waiting: requests::Requests::default(),
            last_thread: None,
            request: 0,
        }
    }

    pub async fn open(&mut self, result: &Value, resume: bool) -> Result<()> {
        let thread = &result["thread"];
        if !root(thread) {
            return Ok(());
        }
        let id = thread["id"].as_str().context("missing Codex thread id")?;
        ensure!(is_thread_id(id), "unexpected Codex thread id");
        self.last_thread = Some(id.to_owned());
        if self.sessions.contains_key(id) {
            return Ok(());
        }
        ensure!(self.sessions.len() < 32, "too many open Codex threads");
        let rpc = Rpc {
            headless: self.headless,
            thread: id.into(),
            tx: self.tx.clone(),
        };
        let session = Session::start(self.device.clone(), rpc, result, resume)?;
        for frame in self.waiting.replay(id) {
            session.event(&frame).await;
        }
        self.sessions.insert(id.to_owned(), session);
        Ok(())
    }

    fn track_child(&mut self, root: &str, id: &str, active: bool) {
        if !active {
            if self.children.get(id).is_some_and(|parent| parent == root) {
                self.children.remove(id);
                self.waiting.retire(id);
            }
        } else if self.sessions.contains_key(root)
            && !self.sessions.contains_key(id)
            && is_thread_id(id)
            && self.children.values().filter(|s| *s == root).count() < 64
        {
            self.children
                .entry(id.to_owned())
                .or_insert_with(|| root.to_owned());
        }
    }

    async fn outgoing(&mut self, msg: Outgoing) -> Result<()> {
        match msg {
            Outgoing::RestoredChild { root, id } => {
                self.track_child(&root, &id, true);
            }
            Outgoing::Call {
                method,
                params,
                answer,
            } => {
                self.calls.retain(|_, response| !response.is_closed());
                if self.calls.len() >= MAX_CALLS || answer.is_closed() {
                    return Ok(());
                }
                self.request += 1;
                let id = format!("cctg-{}", self.request);
                self.server
                    .send(&json!({"id":id, "method":method, "params":params}))
                    .await?;
                self.calls.insert(id, answer);
            }
            Outgoing::Claim {
                thread,
                id,
                granted,
            } => {
                if !granted.is_closed() {
                    let _ = granted.send(self.waiting.claim(&thread, &id));
                }
            }
            Outgoing::Answer { thread, id, result } => {
                if let Some(native) = self.waiting.take_authorized(&thread, &self.children, &id) {
                    self.server.send(&response(native, result)).await?;
                }
            }
        }
        Ok(())
    }

    async fn terminal_frame(&mut self, mut msg: Value) -> Result<()> {
        let id = &msg["id"];
        ensure!(
            !id.as_str().is_some_and(|s| s.starts_with("cctg-")),
            "reserved RPC id"
        );
        let key = id.to_string();
        match msg["method"].as_str() {
            Some("thread/start") if is_interactive(&msg["params"]) => {
                file_tools::install(&mut msg["params"]);
                self.opening.insert(key, "start");
            }
            Some("thread/resume") => {
                self.opening.insert(key, "resume");
            }
            Some("thread/fork") if is_interactive(&msg["params"]) => {
                self.opening.insert(key, "fork");
            }
            None if !id.is_null() => {
                // All server requests, including TUI-only methods, are
                // recorded. Late UI callbacks cannot answer a reused prompt.
                let Some((thread, native)) = self.waiting.take(None, id) else {
                    return Ok(());
                };
                self.resolve(&thread, id).await;
                msg["id"] = native;
            }
            _ => {}
        }
        ensure!(
            self.opening.len() <= MAX_CALLS,
            "too many pending Codex opens"
        );
        self.server.send(&msg).await
    }

    async fn resolve(&self, thread: &str, id: &Value) {
        let owner = self.children.get(thread).map_or(thread, String::as_str);
        if let Some(session) = self.sessions.get(owner) {
            session.event(&json!({"method":"serverRequest/resolved","params":{"threadId":thread,"requestId":id}})).await;
        }
    }

    async fn server_frame(&mut self, mut msg: Value) -> Result<()> {
        let method_name = msg["method"].as_str().map(str::to_owned);
        let method = method_name.as_deref();
        let id = &msg["id"];
        if method.is_none() {
            if let Some(key) = id.as_str().filter(|s| s.starts_with("cctg-")) {
                if let Some(answer) = self.calls.remove(key) {
                    let result = msg.get_mut("result").map(Value::take);
                    let _ = answer.send(result);
                }
                return Ok(());
            }
            if let Some(kind) = self.opening.remove(&id.to_string())
                && let Some(result) = msg.get("result")
                && let Err(error) = self.open(result, kind != "start").await
            {
                eprintln!("cctg: {error}");
            }
        } else {
            let thread = msg["params"]["threadId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            // A child can request approval before the session actor drains
            // the start event. Bind synchronously in the ordered server stream.
            if matches!(method, Some("item/started" | "item/completed"))
                && self.sessions.contains_key(&thread)
            {
                let item = &msg["params"]["item"];
                if item["type"] == "subAgentActivity"
                    && let Some(child) = item["agentThreadId"].as_str()
                {
                    match item["kind"].as_str() {
                        Some("started") => self.track_child(&thread, child, true),
                        Some("completed" | "interrupted") => {
                            self.track_child(&thread, child, false)
                        }
                        _ => {}
                    }
                } else if item["type"] == "collabAgentToolCall" {
                    for child in item["receiverThreadIds"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .take(64)
                    {
                        if super::items::agent_finished(&item["agentsStates"][child]) {
                            self.track_child(&thread, child, false);
                        } else if item["tool"] == "spawnAgent" && item["status"] != "failed" {
                            self.track_child(&thread, child, true);
                        }
                    }
                }
            }
            let direct = self.sessions.contains_key(&thread);
            let approval = !id.is_null();
            let child_end = method == Some("thread/closed")
                || (method == Some("turn/completed")
                    && matches!(
                        msg["params"]["turn"]["status"].as_str(),
                        Some("failed" | "interrupted")
                    ));
            let owner =
                if !direct && (approval || child_end || method == Some("serverRequest/resolved")) {
                    self.children
                        .get(&thread)
                        .cloned()
                        .unwrap_or_else(|| thread.clone())
                } else {
                    thread.clone()
                };
            if child_end && !direct {
                self.track_child(&owner, &thread, false);
            }
            let known = self.sessions.contains_key(&owner);
            if approval {
                if self.tui.is_none() && !known {
                    // Only the standalone server belongs entirely to us.
                    // Never answer for another client on a shared daemon.
                    if self.headless {
                        self.server
                            .send(&response(
                                id.clone(),
                                super::interactions::unavailable(&msg),
                            ))
                            .await?;
                    }
                    return Ok(());
                }
                self.waiting
                    .register(&thread, &mut msg, !known && !self.opening.is_empty())?;
            }
            if method == Some("serverRequest/resolved") {
                let Some(handle) = self.waiting.resolve(&thread, &msg["params"]["requestId"])
                else {
                    return Ok(());
                };
                msg["params"]["requestId"] = handle;
            }
            if method == Some("account/rateLimits/updated") {
                for session in self.sessions.values() {
                    session.event(&msg).await;
                }
            } else if let Some(session) = self.sessions.get(&owner) {
                session.event(&msg).await;
                if method == Some("item/tool/call") && file_tools::ours(&msg["params"]) {
                    return Ok(());
                }
            }
            if method == Some("thread/closed") {
                self.children
                    .retain(|child, root| child != &thread && root != &thread);
                self.sessions.remove(&thread);
                self.waiting.close(&thread);
            }
        }
        if let Some(tui) = &mut self.tui {
            tui.send(&msg).await?;
        }
        Ok(())
    }

    pub async fn run(mut self, queued: Vec<Value>) -> Result<Option<String>> {
        for event in queued {
            self.server_frame(event).await?;
        }
        let result = self.route().await;
        self.calls.clear();
        // Close only our links. An external app-server and its turns are
        // never sent a shutdown, archive or interrupt on detach.
        for (_, session) in self.sessions.drain() {
            session.close().await;
        }
        result.map(|()| self.last_thread)
    }

    async fn route(&mut self) -> Result<()> {
        loop {
            tokio::select! {
                frame = self.server.incoming.recv() => {
                    let Some(msg) = frame else { bail!("Codex app-server disconnected") };
                    self.server_frame(msg).await?;
                }
                frame = async {
                    match self.tui.as_mut() {
                        Some(tui) => tui.incoming.recv().await,
                        None => pending().await,
                    }
                } => {
                    let Some(msg) = frame else { break };
                    self.terminal_frame(msg).await?;
                }
                Some(msg) = self.rx.recv() => self.outgoing(msg).await?,
                _ = tokio::signal::ctrl_c(), if self.tui.is_none() => break,
            }
            if self.tui.is_none() && self.sessions.is_empty() {
                break;
            }
        }
        Ok(())
    }
}

fn is_interactive(thread: &Value) -> bool {
    thread["ephemeral"] != true && matches!(thread["threadSource"].as_str(), None | Some("user"))
}

pub(super) fn root(thread: &Value) -> bool {
    is_interactive(thread)
        && thread["parentThreadId"].is_null()
        && thread["attachedToThreadId"].is_null()
        && thread["source"].get("subAgent").is_none()
}

/// The non-TUI modes are also app-server clients. Keep notifications
/// received between the request and its response (notably approval replay).
pub(super) struct Bootstrap {
    pub server: Peer,
    pub events: Vec<Value>,
    next: u64,
}

impl Bootstrap {
    pub async fn new(server: Peer) -> Result<Self> {
        let mut b = Self {
            server,
            events: vec![],
            next: 0,
        };
        b.call(
            "initialize",
            json!({
                "clientInfo":{"name":"cctg","title":"cctg","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":true,"requiredHumanApproval":true}
            }),
        )
        .await?;
        b.server.send(&json!({"method":"initialized"})).await?;
        Ok(b)
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.server
            .send(&json!({"id":id,"method":method,"params":params}))
            .await?;
        timeout(Duration::from_secs(45), async {
            while let Some(mut msg) = self.server.incoming.recv().await {
                if msg["id"] == id && msg.get("method").is_none() {
                    if method == "thread/resume"
                        && msg["error"]["code"] == -32600
                        && msg["error"]["message"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("no rollout found for thread id "))
                    {
                        return Ok(Value::Null);
                    }
                    return msg
                        .get_mut("result")
                        .map(Value::take)
                        .with_context(|| format!("Codex rejected {method}"));
                }
                if msg["id"].is_null()
                    && msg["method"]
                        .as_str()
                        .is_some_and(|s| s.ends_with("Delta") || s.ends_with("/delta"))
                {
                    continue;
                }
                ensure!(
                    self.events.len() < 512,
                    "Codex sent too many events before attaching"
                );
                self.events.push(msg);
            }
            bail!("Codex app-server disconnected during {method}")
        })
        .await
        .context("Codex initialization timed out")?
    }

    pub async fn loaded(&mut self) -> Result<HashSet<String>> {
        let mut list = HashSet::new();
        let mut cursor = Value::Null;
        for _ in 0..64 {
            let response = self
                .call("thread/loaded/list", json!({"limit":100, "cursor":cursor}))
                .await?;
            for id in response["data"].as_array().context("missing thread list")? {
                if let Some(id) = id.as_str() {
                    list.insert(id.to_owned());
                }
            }
            cursor = response["nextCursor"].clone();
            if cursor.is_null() {
                return Ok(list);
            }
        }
        bail!("incomplete loaded thread list")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn native_rejection_is_distinct_from_a_missing_reply() {
        let (tx, mut rx) = mpsc::channel(2);
        let rpc = Rpc {
            headless: false,
            thread: "thread".into(),
            tx,
        };
        let respond = async {
            let Some(Outgoing::Call { answer, .. }) = rx.recv().await else {
                panic!()
            };
            answer.send(None).unwrap();
            let Some(Outgoing::Call { answer, .. }) = rx.recv().await else {
                panic!()
            };
            tokio::time::sleep(CALL_TIMEOUT + Duration::from_secs(1)).await;
            assert!(answer.send(Some(json!({}))).is_err());
        };
        let check = async {
            assert_eq!(
                rpc.try_call("turn/start", json!({})).await,
                Err(Failure::Rejected)
            );
            assert_eq!(
                rpc.try_call("turn/start", json!({})).await,
                Err(Failure::Unconfirmed)
            );
        };
        tokio::join!(respond, check);
    }

    #[tokio::test]
    async fn subagent_destination_must_be_an_active_direct_child() {
        let (tx, mut rx) = mpsc::channel(2);
        let rpc = Rpc {
            headless: false,
            thread: "parent".into(),
            tx,
        };
        let id = "bbbbbbbb-0000-4000-8000-000000000001";
        for (parent, state, expected) in [
            ("parent", "active", true),
            ("parent", "idle", false),
            ("foreign", "active", false),
        ] {
            let respond = async {
                let Some(Outgoing::Call {
                    method,
                    params,
                    answer,
                }) = rx.recv().await
                else {
                    panic!()
                };
                assert_eq!(method, "thread/read");
                assert_eq!(params["threadId"], id);
                answer
                    .send(Some(json!({"thread":{"id":id,"parentThreadId":parent,
                    "source":{"subAgent":{"thread_spawn":{"parent_thread_id":"parent"}}},
                    "status":{"type":state}}})))
                    .unwrap();
            };
            let (active, ()) = tokio::join!(rpc.active_child(id), respond);
            assert_eq!(active, expected);
        }
    }

    #[test]
    fn only_a_durable_root_can_open_a_topic() {
        assert!(root(&json!({"threadSource":"user","ephemeral":false})));
        for data in [
            json!({"threadSource":"thread_title"}),
            json!({"ephemeral":true}),
            json!({"parentThreadId":"x"}),
            json!({"source":{"subAgent":{"thread_spawn":{}}}}),
            json!({"attachedToThreadId":"x"}),
        ] {
            assert!(!root(&data));
        }
    }
}
