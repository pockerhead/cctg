//! Charge before a reply body enters either mpsc. Only Slots can issue
//! a grant. Its reader consumes it once; a stale/duplicate frame is busy.
use super::*;
use crate::hub::answers::{Binding, Key, pool::Permit};

#[derive(Clone, Default)]
pub(in crate::hub) struct Port(Arc<Mutex<Option<Grant>>>);

pub(in crate::hub) struct Grant {
    pub id: u64,
    pub token: u64,
    pub limit: usize,
    pub binding: Binding,
    pub key: Key,
    pub permit: Permit,
}

impl Port {
    pub fn install(&self, grant: Grant) {
        *self.0.lock().expect("reply grant") = Some(grant);
    }

    pub fn unused(&self) -> bool {
        self.0.lock().expect("reply grant").is_some()
    }

    pub fn revoke(&self) {
        self.0.lock().expect("reply grant").take();
    }

    fn take(&self, id: u64, token: u64, bytes: usize) -> Option<Grant> {
        let mut current = self.0.lock().expect("reply grant");
        let grant = current.as_ref()?;
        if grant.id != id || grant.token != token {
            return None;
        }
        current
            .take()
            .filter(|g| bytes <= g.limit && tokio::time::Instant::now() < g.permit.expires)
    }
}

pub struct ReplyInput(pub(in crate::hub) Request, pub(in crate::hub) ReplyAck);
impl std::fmt::Debug for ReplyInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReplyInput")
    }
}

pub(in crate::hub) enum Request {
    Reserve { id: u64, bytes: usize, port: Port },
    Body { grant: Box<Grant>, text: String },
    Legacy { lease: Lease, text: String },
}

/// Returning early or a full actor channel is a refusal, never an ack.
/// Legacy agents cannot receive new frames; close only that connection.
pub(in crate::hub) struct ReplyAck {
    id: Option<u64>,
    outbound: mpsc::Sender<HubMsg>,
    close: Arc<tokio::sync::Notify>,
    done: bool,
}
impl ReplyAck {
    fn send(&mut self, msg: HubMsg) -> bool {
        self.done = true;
        if self.outbound.try_send(msg).is_err() {
            self.close.notify_one();
            return false;
        }
        true
    }
    pub fn grant(mut self, id: u64, permit: u64) -> bool {
        self.send(HubMsg::ReplyPermit { id, permit })
    }
    pub fn accepted(mut self) {
        self.done = true;
        if let Some(id) = self.id {
            self.send(HubMsg::ReplyResult { id, accepted: true });
        }
    }
}
impl Drop for ReplyAck {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(id) = self.id {
            self.send(HubMsg::ReplyResult {
                id,
                accepted: false,
            });
        } else {
            warn!("legacy agent reply refused: admission unavailable; closing link");
            self.close.notify_one();
        }
    }
}

pub(super) struct Reader {
    pub pool: Pool,
    pub link: Option<u64>,
    pub port: Port,
    pub outbound: mpsc::Sender<HubMsg>,
    pub close: Arc<tokio::sync::Notify>,
    pub last_id: Option<u64>,
}

impl Reader {
    fn ack(&self, id: Option<u64>) -> ReplyAck {
        ReplyAck {
            id,
            outbound: self.outbound.clone(),
            close: self.close.clone(),
            done: false,
        }
    }

    pub(super) fn frame(&mut self, msg: AgentMsg) -> Option<Frame> {
        let input = match msg {
            AgentMsg::ReserveReply { link, id, bytes } if self.link == Some(link) => {
                let ack = self.ack(Some(id));
                if self.last_id.is_some_and(|last| last >= id) {
                    return None;
                }
                self.last_id = Some(id);
                ReplyInput(
                    Request::Reserve {
                        id,
                        bytes,
                        port: self.port.clone(),
                    },
                    ack,
                )
            }
            AgentMsg::SubmitReply {
                link,
                id,
                permit,
                text,
            } if self.link == Some(link) => {
                let ack = self.ack(Some(id));
                let grant = self.port.take(id, permit, text.len())?;
                ReplyInput(
                    Request::Body {
                        grant: Box::new(grant),
                        text: text.into_boxed_str().into_string(),
                    },
                    ack,
                )
            }
            AgentMsg::Reply { text } if self.link.is_none() => {
                let ack = self.ack(None);
                if text.len() > crate::channel::MAX_REPLY {
                    return None;
                }
                let text = text.into_boxed_str().into_string();
                let lease = self.pool.charge(Lane::Admission, text.capacity()).ok()?;
                ReplyInput(Request::Legacy { lease, text }, ack)
            }
            AgentMsg::ReserveReply { .. }
            | AgentMsg::SubmitReply { .. }
            | AgentMsg::Reply { .. } => {
                self.close.notify_one();
                return None;
            }
            other => return Some(Frame::Other(other)),
        };
        Some(Frame::Reply(input))
    }
}
