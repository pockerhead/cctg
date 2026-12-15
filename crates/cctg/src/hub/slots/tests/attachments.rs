//! TASK-128 actor-level checks: expiry, byte budgets and source revocation
//! of temporary attachments, driven through the real slots actor.

use super::*;
use crate::hub::chat::PrivateChat;
use crate::hub::config::Allowlist;
use crate::hub::devices::{Devices, Who};
use crate::hub::slots::attachments::store::TTL;
use crate::hub::slots::attachments::{AttachmentAsk, AttachmentChunk};
use crate::wire::{FileStorageState, Role};
use cctg_front::proto::{AttachmentFailure, HubFrontMsg};
use tokio::sync::{mpsc, oneshot, watch};

struct Bench {
    slots: Slots,
    _dir: TempDir,
    who: Who,
    agent_id: String,
    front: watch::Receiver<Arc<HubFrontMsg>>,
    watch_req: u64,
    agent_rx: mpsc::Receiver<HubMsg>,
    work: mpsc::UnboundedReceiver<(Work, Op)>,
    done: mpsc::UnboundedReceiver<Done>,
}

fn bench(name: &str) -> Bench {
    let dir = TempDir::new(name);
    let owner = PrivateChat::of_user(7);
    let devices = Devices::open(&dir.path().join("devices"), None).unwrap();
    let fcode = devices.mint_frontend_code(owner, "Анна").unwrap();
    let front = devices.join_as(&fcode, "desk", Role::Frontend).unwrap();
    let acode = devices.mint_code().unwrap();
    let agent = devices.join(&acode, "box").unwrap();
    devices.set_owner(&agent.id, owner).unwrap();
    let allowlist: Allowlist = [owner.expose()].into_iter().collect();
    let options = Options {
        grace: Duration::ZERO,
        devices: Some(devices.clone()),
        allowlist,
        ..message_options()
    };
    let (_fake, mut slots) = stalled_slots_with_fake(&dir, options);
    let _asks = slots
        .attachment_asks(dir.path().join("state"))
        .expect("store");
    slots.on_hook(&start(A, 10));
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "a", None);
    let work = capture_dispatch(&mut slots);
    let (to_agent, agent_rx) = mpsc::channel(64);
    slots.on_agent(AgentEvent::Registered {
        conn: 1,
        register: Register {
            enrolled: Some(agent.id.clone()),
            ..reads_register(A, Some(10))
        },
        to_agent,
        cancelled_files: Default::default(),
    });
    let done = slots.done_rx.take().unwrap();
    let (reply, mut rx) = oneshot::channel();
    slots.on_attachment_ask(AttachmentAsk::Subscribe {
        conn: 1,
        who: Who::Frontend {
            id: front.id.clone(),
            owner,
        },
        req: 11,
        session: A.into(),
        reply,
    });
    let mut feed = rx.try_recv().expect("subscribe reply").expect("feed");
    let _ = feed.borrow_and_update().clone();
    Bench {
        slots,
        _dir: dir,
        who: Who::Frontend {
            id: front.id,
            owner,
        },
        agent_id: agent.id,
        front: feed,
        watch_req: 11,
        agent_rx,
        work,
        done,
    }
}

impl Bench {
    fn entries(&mut self) -> Vec<cctg_front::proto::AttachmentEntry> {
        match &**self.front.borrow_and_update() {
            HubFrontMsg::Attachments { entries, .. } => entries.clone(),
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    async fn finish_write(&mut self) {
        loop {
            let done = tokio::time::timeout(WAIT, self.done.recv())
                .await
                .expect("attachment write in time")
                .expect("done channel open");
            let write = matches!(done, Done::AttachmentWritten { .. });
            self.slots.on_done(done);
            if write {
                break;
            }
        }
        self.slots.publish_attachments();
    }

    fn send_offer(&mut self, transfer_id: u64, name: &str, size: u64, report: bool) {
        from_agent(
            &mut self.slots,
            1,
            AgentMsg::FileOffer {
                transfer_id,
                name: name.into(),
                size,
                caption: Some("see".into()),
                parts: Vec::new(),
                report,
            },
        );
    }

    fn connect(&mut self, conn: u64) {
        let (to_agent, _rx) = mpsc::channel(64);
        self.slots.on_agent(AgentEvent::Registered {
            conn,
            register: Register {
                enrolled: Some(self.agent_id.clone()),
                ..reads_register(A, Some(10))
            },
            to_agent,
            cancelled_files: Default::default(),
        });
    }

    fn read_request(
        &mut self,
        conn: u64,
        watch_req: u64,
        id: &str,
        offset: u64,
        req: u64,
    ) -> oneshot::Receiver<Result<AttachmentChunk, AttachmentFailure>> {
        let (reply, rx) = oneshot::channel();
        self.slots.on_attachment_ask(AttachmentAsk::Read {
            conn,
            who: self.who.clone(),
            req,
            watch_req,
            session: A.into(),
            id: id.into(),
            offset,
            reply,
        });
        rx
    }

    async fn finish_read(
        &mut self,
        rx: oneshot::Receiver<Result<AttachmentChunk, AttachmentFailure>>,
    ) -> Result<AttachmentChunk, AttachmentFailure> {
        let done = tokio::time::timeout(WAIT, self.done.recv())
            .await
            .expect("attachment read in time")
            .expect("done channel open");
        assert!(matches!(done, Done::AttachmentRead { .. }));
        self.slots.on_done(done);
        rx.await.unwrap_or(Err(AttachmentFailure::Unavailable))
    }
}

#[tokio::test]
async fn ttl_expiry_clears_the_list_and_reports_storage_unavailable() {
    let mut b = bench("attachments-ttl");
    b.send_offer(1, "ttl.md", 5, true);
    send_bytes(&mut b.slots, 1, 1, b"hello");
    b.finish_write().await;
    let entries = b.entries();
    assert_eq!(entries.len(), 1);
    let id = entries[0].id.clone();
    let expires = b.slots.attachments.first_expiry().expect("expiry recorded");
    // Before the deadline the record and its listing stay.
    b.slots
        .prune_attachments(expires - Duration::from_millis(1));
    b.slots.publish_attachments();
    assert_eq!(b.entries().len(), 1);
    // At the exact 15-minute deadline it is gone, without any read needed.
    assert!(expires <= Instant::now() + TTL + Duration::from_secs(1));
    b.slots.prune_attachments(expires);
    b.slots.publish_attachments();
    assert!(b.entries().is_empty());
    assert!(b.slots.attachments.record_count() == 0);
    let (reply, mut rx) = oneshot::channel();
    b.slots.on_attachment_ask(AttachmentAsk::Read {
        conn: 1,
        who: b.who.clone(),
        req: 901,
        watch_req: b.watch_req,
        session: A.into(),
        id,
        offset: 0,
        reply,
    });
    assert!(matches!(
        rx.try_recv().unwrap(),
        Err(AttachmentFailure::Unavailable)
    ));
    let mut answers = Vec::new();
    while let Ok(msg) = b.agent_rx.try_recv() {
        answers.push(msg);
    }
    let final_state = answers.into_iter().rev().find_map(|msg| match msg {
        HubMsg::FileAnswer {
            transfer_id: 1,
            receipt: Some(receipt),
            ..
        } => receipt.parts.first().and_then(|part| part.stored),
        _ => None,
    });
    assert_eq!(final_state, Some(FileStorageState::Unavailable));
}

#[tokio::test]
async fn full_attachment_budget_leaves_telegram_working_and_vice_versa() {
    // The frontend reservation is exhausted: Telegram still takes the file.
    let mut b = bench("attachments-front-full");
    let _held = b
        .slots
        .attachment_budget
        .clone()
        .try_acquire_many_owned(files::MAX_UPLOAD as u32)
        .unwrap();
    b.send_offer(1, "tg.md", 5, false);
    send_bytes(&mut b.slots, 1, 1, b"hello");
    let ops = all_work(&mut b.work);
    assert!(ops.iter().any(|(_, op)| match op {
        Op::SendDocument { document, .. } => {
            document.bytes.as_ref() == b"hello" && document.file_name == "tg.md"
        }
        _ => false,
    }));
    assert!(b.slots.attachments.record_count() == 0);
    b.slots.publish_attachments();
    assert!(b.entries().is_empty());

    // The Telegram reservation is exhausted: the frontend still gets the file.
    let mut b = bench("attachments-tg-full");
    let _held = b
        .slots
        .file_budget
        .clone()
        .try_acquire_many_owned(MAX_FILE_BYTES as u32)
        .unwrap();
    b.send_offer(1, "front.md", 5, false);
    send_bytes(&mut b.slots, 1, 1, b"hello");
    b.finish_write().await;
    let entries = b.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "front.md");
    let id = entries[0].id.clone();
    let rx = b.read_request(1, b.watch_req, &id, 0, 900);
    let chunk = b.finish_read(rx).await.expect("readable block");
    assert_eq!(chunk.offset, 0);
    assert_eq!(chunk.data, b"hello");
    drop(chunk);
    assert!(
        all_work(&mut b.work).is_empty(),
        "no Telegram copy was queued"
    );
}

#[tokio::test]
async fn stale_chunks_of_an_old_transfer_or_old_conn_do_not_cancel_the_new_one() {
    let mut b = bench("attachments-stale");
    // A new offer on the same conn drops the unfinished one; its late chunk
    // is ignored and the new transfer completes intact.
    b.send_offer(1, "old.md", 5, false);
    send_bytes(&mut b.slots, 1, 1, b"ol");
    b.send_offer(2, "new.md", 5, false);
    send_bytes(&mut b.slots, 1, 1, b"xx");
    send_bytes(&mut b.slots, 1, 2, b"hello");
    b.finish_write().await;
    let entries = b.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "new.md");
    assert_eq!(entries[0].sha256, {
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, b"hello");
        digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    });
    // The old connection is gone; its stale frame cannot touch the new
    // connection's transfer.
    b.slots.on_agent(AgentEvent::Disconnected { conn: 1 });
    b.connect(3);
    b.send_offer_on(3, 3, "second.md", 5);
    from_agent(
        &mut b.slots,
        1,
        AgentMsg::FileChunk(crate::files::chunks(3, b"stale").next().unwrap()),
    );
    send_bytes(&mut b.slots, 3, 3, b"again");
    b.finish_write().await;
    let entries = b.entries();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|entry| entry.name == "second.md"));
}

impl Bench {
    fn send_offer_on(&mut self, conn: u64, transfer_id: u64, name: &str, size: u64) {
        from_agent(
            &mut self.slots,
            conn,
            AgentMsg::FileOffer {
                transfer_id,
                name: name.into(),
                size,
                caption: None,
                parts: Vec::new(),
                report: false,
            },
        );
    }
}

#[tokio::test]
async fn an_idle_source_revoke_prunes_without_a_subscriber_and_releases_the_store() {
    let dir = TempDir::new("attachments-idle-revoke");
    let owner = PrivateChat::of_user(7);
    let devices = Devices::open(&dir.path().join("devices"), None).unwrap();
    let acode = devices.mint_code().unwrap();
    let agent = devices.join(&acode, "box").unwrap();
    devices.set_owner(&agent.id, owner).unwrap();
    let allowlist: Allowlist = [owner.expose()].into_iter().collect();
    let options = Options {
        grace: Duration::ZERO,
        devices: Some(devices.clone()),
        allowlist,
        ..message_options()
    };
    let (_fake, mut slots) = stalled_slots_with_fake(&dir, options);
    let _asks = slots
        .attachment_asks(dir.path().join("state"))
        .expect("store");
    let store = slots.attachments.store.clone().expect("store");
    let _work = capture_dispatch(&mut slots);
    slots.on_hook(&start(A, 10));
    slots
        .registry
        .topic_created(SlotId(0), Chat::GROUP, 100, "a", None);
    let (agents_tx, agents_rx) = mpsc::channel(32);
    let (_hooks_tx, hooks_rx) = mpsc::channel(16);
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let actor = tokio::spawn(slots.run(agents_rx, hooks_rx, control_rx));
    let (to_agent, mut agent_rx) = mpsc::channel(64);
    agents_tx
        .send(AgentEvent::Registered {
            conn: 1,
            register: Register {
                enrolled: Some(agent.id.clone()),
                ..reads_register(A, Some(10))
            },
            to_agent,
            cancelled_files: Default::default(),
        })
        .await
        .unwrap();
    agents_tx
        .send(AgentEvent::Message {
            conn: 1,
            received_at: StdInstant::now(),
            msg: AgentMsg::FileOffer {
                transfer_id: 1,
                name: "idle.md".into(),
                size: 5,
                caption: None,
                parts: Vec::new(),
                report: true,
            },
        })
        .await
        .unwrap();
    // Wait for the offer to be accepted before sending the chunks.
    loop {
        if let HubMsg::FileAnswer {
            transfer_id: 1,
            outcome: FileOutcome::Accepted,
            ..
        } = tokio::time::timeout(WAIT, agent_rx.recv())
            .await
            .expect("offer answer")
            .expect("agent alive")
        {
            break;
        }
    }
    for chunk in crate::files::chunks(1, b"hello") {
        agents_tx
            .send(AgentEvent::Message {
                conn: 1,
                received_at: StdInstant::now(),
                msg: AgentMsg::FileChunk(chunk),
            })
            .await
            .unwrap();
    }
    // The write finishes and the closed receipt reports storage available;
    // no frontend is subscribed.
    let stored_available = async {
        loop {
            if let Some(HubMsg::FileAnswer {
                transfer_id: 1,
                receipt: Some(receipt),
                ..
            }) = agent_rx.recv().await
                && receipt.parts.first().and_then(|part| part.stored)
                    == Some(FileStorageState::Available)
            {
                return;
            }
        }
    };
    tokio::time::timeout(WAIT, stored_available)
        .await
        .expect("the stored receipt");
    assert!(store.reserved_bytes().0 >= 5);
    // Revoking the source record with nobody watching still wakes the actor:
    // the record is pruned, the storage reports unavailable and the bytes go.
    assert!(devices.revoke(&agent.id).is_some());
    let stored_unavailable = async {
        loop {
            if let Some(HubMsg::FileAnswer {
                transfer_id: 1,
                receipt: Some(receipt),
                ..
            }) = agent_rx.recv().await
                && receipt.parts.first().and_then(|part| part.stored)
                    == Some(FileStorageState::Unavailable)
            {
                return;
            }
        }
    };
    tokio::time::timeout(WAIT, stored_unavailable)
        .await
        .expect("the revoked receipt");
    assert_eq!(store.reserved_bytes(), (0, 0));
    let _ = control_tx.send(Control::Stop);
    let _ = tokio::time::timeout(WAIT, actor).await;
}
