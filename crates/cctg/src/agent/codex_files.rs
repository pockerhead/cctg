//! Native dynamic tool and incoming files on a Codex link. The transfer,
//! path checks, album grouping, storage receipts and delivery deadlines are
//! the same ones used by the Claude channel.

use super::*;
use serde_json::{Value, json};

const NAME: &str = "cctg_send_file";

pub(crate) fn install(params: &mut Value) {
    let mut tool = channel::send_file_tool();
    tool["type"] = json!("function");
    tool["name"] = json!(NAME);
    tool["description"] = json!(format!(
        "Only for files inside this workspace, with separate human approval. {}",
        tool["description"].as_str().unwrap_or_default()
    ));
    if params["dynamicTools"].is_null() {
        params["dynamicTools"] = json!([]);
    }
    if let Some(tools) = params["dynamicTools"].as_array_mut()
        && !tools.iter().any(|t| t["name"] == NAME)
    {
        tools.push(tool);
    }
}

pub(crate) fn ours(params: &Value) -> bool {
    params["namespace"].is_null() && params["tool"] == NAME
}

pub(crate) fn result(text: &str, success: bool) -> Value {
    json!({"success":success,"contentItems":[{"type":"inputText","text":text}]})
}

pub(crate) struct Files {
    guard: Arc<Guard>,
    sender: Sender,
    albums: watch::Sender<bool>,
    offers: bool,
    require_grant: bool,
    inbox: Option<Incoming>,
    grants: Vec<PendingGrant>,
    cancelled: VecDeque<u64>,
}

impl Files {
    pub fn new(work: PathBuf, outbox: mpsc::Sender<AgentMsg>) -> Self {
        // A dynamic tool executes outside Codex's own shell sandbox. Always
        // confine it, even in a project without an explicit cctg folder mark.
        let guard = Arc::new(Guard {
            root: work.clone(),
            active: true,
            marks_file: None,
        });
        let (albums, rx) = watch::channel(false);
        let sender = spawn_sender(outbox, Some(work), Some(guard.clone()), rx);
        Self {
            guard,
            sender,
            albums,
            offers: false,
            require_grant: true,
            inbox: None,
            grants: vec![],
            cancelled: VecDeque::new(),
        }
    }

    pub fn connected(&mut self, files: bool, albums: bool, grant: bool) {
        self.offers = files;
        self.albums.send_replace(albums);
        self.require_grant = grant;
    }

    pub fn lost(&mut self) {
        self.offers = false;
        self.inbox = None;
        self.grants.clear();
        let _ = self.sender.events.send(Upload::Lost);
    }

    pub fn send(&self, call: FileCall) -> Option<(Value, Value)> {
        start_upload(Some(&self.sender), self.offers, call).and_then(|line| answer(&line))
    }

    pub async fn next(&mut self) -> Option<(Value, Value)> {
        answer(&self.sender.answers.recv().await?)
    }

    pub async fn handle(&mut self, msg: HubMsg, outbox: &mpsc::Sender<AgentMsg>) -> Option<HubMsg> {
        self.grants.retain(|(_, until, ..)| *until > Instant::now());
        let complete = match msg {
            HubMsg::FileAnswer {
                transfer_id,
                outcome,
                parts,
                receipt,
            } => {
                let _ = self.sender.events.send(Upload::Answer {
                    transfer_id,
                    outcome,
                    parts,
                    receipt,
                });
                return None;
            }
            HubMsg::FileStart {
                transfer_id,
                name,
                size,
                kind,
                content,
                mut meta,
                front,
            } => {
                self.inbox = None;
                let max = if front {
                    files::MAX_FRONT_FILE
                } else {
                    files::MAX_DOWNLOAD
                };
                if size > max || self.cancelled.contains(&transfer_id) {
                    return None;
                }
                // A sender-supplied path must never become localImage input.
                meta.remove("file_path");
                self.inbox = Some(Incoming {
                    transfer_id,
                    name,
                    kind,
                    content,
                    meta,
                    front,
                    assembly: files::Assembly::new(size),
                });
                if !self.inbox.as_ref()?.assembly.is_complete() {
                    return None;
                }
                self.inbox.take()?
            }
            HubMsg::FileChunk(chunk) => receive(&mut self.inbox, &chunk)?,
            HubMsg::FileCancel { transfer_id } => {
                if self
                    .inbox
                    .as_ref()
                    .is_some_and(|f| f.transfer_id == transfer_id)
                {
                    self.inbox = None;
                }
                self.grants.retain(|(id, ..)| *id != transfer_id);
                if self.cancelled.len() >= 256 {
                    self.cancelled.pop_front();
                }
                self.cancelled.push_back(transfer_id);
                return None;
            }
            HubMsg::FrontFilePublish { transfer_id } => {
                let (msg, receipt) =
                    take_live_grant(&mut self.grants, transfer_id, Instant::now())?;
                outbox.send(receipt).await.ok()?;
                return Some(msg);
            }
            _ => return None,
        };
        let id = complete.transfer_id;
        let (msg, receipt) = deliver(
            complete,
            Some(self.guard.root.clone()),
            None,
            Some(self.guard.clone()),
        )
        .await;
        if let Some(receipt) = receipt {
            if self.require_grant {
                if self.grants.len() >= 16 {
                    return None;
                }
                self.grants
                    .push((id, Instant::now() + FILE_GRANT_FOR, msg, receipt));
                outbox
                    .send(AgentMsg::FrontFileReady { transfer_id: id })
                    .await
                    .ok()?;
                return None;
            }
            outbox.send(receipt).await.ok()?;
        }
        Some(msg)
    }
}

/// Convert the common sender's final tool result into the app-server shape.
fn answer(line: &[u8]) -> Option<(Value, Value)> {
    let response: Value = serde_json::from_slice(line).ok()?;
    let body = &response["result"];
    let text = body["content"][0]["text"].as_str()?;
    Some((
        response["id"].clone(),
        result(text, body["isError"] == false),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registration_preserves_other_tools_and_decisions_keep_typed_ids() {
        let mut params = json!({"dynamicTools":[{"name":"test"}]});
        install(&mut params);
        install(&mut params);
        assert_eq!(params["dynamicTools"].as_array().unwrap().len(), 2);
        assert_eq!(params["dynamicTools"][1]["name"], NAME);
        let (id, reply) = answer(&channel::tool_answer(&json!(14), "denied", true)).unwrap();
        assert_eq!(id, 14);
        assert_eq!(reply["success"], false);
        assert_eq!(reply["contentItems"][0]["text"], "denied");
    }
}
