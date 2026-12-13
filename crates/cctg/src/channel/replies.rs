//! One outstanding MCP reply on a negotiated link. Never wait in the
//! stdio loop, never retry a body whose admission outcome is unknown.
use super::*;
use tokio::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Replies {
    pub(super) require_registration: bool,
    pub(super) link: Option<u64>,
    next: u64,
    pending: Option<Call>,
}

struct Call {
    rpc: Value,
    id: u64,
    text: Option<String>,
    until: Instant,
}

const BUSY: &str = "The cctg hub is busy or unavailable; the reply was not accepted.";

impl Server {
    pub(crate) fn require_registration(&mut self) {
        self.replies.require_registration = true;
    }

    pub(super) fn reserve_reply(&mut self, rpc: &Value, text: String) -> Option<Vec<u8>> {
        let busy = || Some(tool_answer(rpc, BUSY, true));
        let (Some(link), Hub::Link(outbox)) = (self.replies.link, &self.hub) else {
            return busy();
        };
        if !self.hub_up || self.replies.pending.is_some() {
            return busy();
        }
        self.replies.next = self.replies.next.wrapping_add(1);
        let id = self.replies.next;
        if outbox
            .try_send(AgentMsg::ReserveReply {
                link,
                id,
                bytes: text.len(),
            })
            .is_err()
        {
            return busy();
        }
        self.replies.pending = Some(Call {
            rpc: rpc.clone(),
            id,
            text: Some(text.into_boxed_str().into_string()),
            until: Instant::now() + Duration::from_secs(15),
        });
        None
    }

    pub(super) fn granted(&mut self, id: u64, permit: u64) -> Vec<Vec<u8>> {
        let (Some(call), Some(link), Hub::Link(outbox)) =
            (&mut self.replies.pending, self.replies.link, &self.hub)
        else {
            return Vec::new();
        };
        if call.id != id {
            return Vec::new();
        }
        if Instant::now() >= call.until {
            return self.cancel_reply();
        }
        let Some(text) = call.text.take() else {
            return Vec::new();
        };
        if outbox
            .try_send(AgentMsg::SubmitReply {
                link,
                id,
                permit,
                text,
            })
            .is_err()
        {
            return self.reply_result(id, false);
        }
        Vec::new()
    }

    pub(super) fn reply_result(&mut self, id: u64, accepted: bool) -> Vec<Vec<u8>> {
        let Some(call) = self.replies.pending.as_ref() else {
            return Vec::new();
        };
        if call.id != id || (accepted && call.text.is_some()) {
            return Vec::new();
        }
        let rpc = self.replies.pending.take().expect("pending").rpc;
        let message = if accepted {
            "Reply accepted by the cctg hub."
        } else {
            BUSY
        };
        vec![tool_answer(&rpc, message, !accepted)]
    }

    pub(crate) fn reply_deadline(&self) -> Option<Instant> {
        self.replies.pending.as_ref().map(|p| p.until)
    }

    pub(crate) fn cancel_reply(&mut self) -> Vec<Vec<u8>> {
        let Some(call) = self.replies.pending.take() else {
            return Vec::new();
        };
        let message = if call.text.is_some() {
            BUSY
        } else {
            "Reply admission is unknown; do not resend automatically."
        };
        vec![tool_answer(&call.rpc, message, true)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reply_admission_tool_waits_for_result_and_never_resends() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut server = Server::new(Hub::Link(tx));
        server.require_registration();
        let call=br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"reply","arguments":{"text":"hello"}}}"#;
        let failed = |lines: Vec<Vec<u8>>| {
            assert_eq!(lines.len(), 1);
            let msg: Value = serde_json::from_slice(&lines[0]).unwrap();
            assert_eq!(msg["id"], 7);
            msg["result"]["isError"].as_bool().unwrap()
        };
        assert!(failed(server.on_line(call)));
        server.on_link(LinkEvent::Up {
            reply_permits: Some(12),
            files: false,
            albums: false,
            file_grant: false,
        });
        assert!(server.on_line(call).is_empty());
        assert_eq!(
            rx.try_recv().unwrap(),
            AgentMsg::ReserveReply {
                link: 12,
                id: 1,
                bytes: 5
            }
        );
        assert_eq!(
            server
                .on_line(br#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#)
                .len(),
            1
        );
        assert!(failed(server.on_link(LinkEvent::Message(
            HubMsg::ReplyResult {
                id: 1,
                accepted: false
            }
        ))));
        assert!(rx.try_recv().is_err());
        for id in 2..=3 {
            assert!(server.on_line(call).is_empty());
            assert_eq!(
                rx.try_recv().unwrap(),
                AgentMsg::ReserveReply {
                    link: 12,
                    id,
                    bytes: 5
                }
            );
            let granted = LinkEvent::Message(HubMsg::ReplyPermit { id, permit: 4 });
            assert!(server.on_link(granted.clone()).is_empty());
            assert!(server.on_link(granted).is_empty());
            assert_eq!(
                rx.try_recv().unwrap(),
                AgentMsg::SubmitReply {
                    link: 12,
                    id,
                    permit: 4,
                    text: "hello".into()
                }
            );
            assert!(rx.try_recv().is_err());
            if id == 2 {
                assert!(!failed(server.on_link(LinkEvent::Message(
                    HubMsg::ReplyResult { id, accepted: true }
                ))));
            } else {
                assert!(failed(server.on_link(LinkEvent::Down)));
            }
        }
    }
}
