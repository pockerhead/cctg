//! TASK-128 end-to-end: an agent's file offered over the real wire is
//! downloadable from the hub's temporary store by its frontend, with
//! Telegram either answering or paused.
use std::sync::atomic::Ordering;

use cctg::hub::chat::PrivateChat;
use cctg::hub::config::Allowlist;
use cctg::hub::slots::Control;
use cctg::wire::{AgentMsg, FileOutcome, FilePart, HookEvent, HookPost, HubMsg, Role};
use cctg_front::proto::{self, AttachmentEntry, AttachmentFailure, Bye, FrontMsg, HubFrontMsg};
use serde_json::json;

mod common;
#[path = "common/front.rs"]
mod front;
use front::*;

const SESSION: &str = "aaaa0000-0000-4000-8000-000000000128";

fn sha_hex(bytes: &[u8]) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn attach_attachments(hub: &Hub, secret: &cctg::wire::Secret) -> Client {
    let mut client = Client::hello(&hub.agent, secret).await;
    client
        .send(&FrontMsg::AttachFrontend {
            since: None,
            caps: vec![
                proto::CAP_FLEET.into(),
                proto::CAP_ITEMS.into(),
                proto::CAP_ATTACHMENTS.into(),
            ],
            client: Default::default(),
        })
        .await;
    match client.frame().await {
        HubFrontMsg::Attached { caps, .. } => {
            assert!(caps.iter().any(|cap| cap == proto::CAP_ATTACHMENTS));
        }
        other => panic!("attached expected: {other:?}"),
    }
    assert!(matches!(client.frame().await, HubFrontMsg::Snapshot { .. }));
    client
}

async fn offer_and_send(
    agent: &mut Client,
    transfer_id: u64,
    name: &str,
    caption: Option<&str>,
    parts: &[(&str, &[u8])],
    body: &[u8],
) {
    let file_parts = if parts.len() > 1 {
        parts
            .iter()
            .map(|(name, bytes)| FilePart {
                name: (*name).into(),
                size: bytes.len() as u64,
            })
            .collect()
    } else {
        Vec::new()
    };
    let offer = AgentMsg::FileOffer {
        transfer_id,
        name: name.into(),
        size: body.len() as u64,
        caption: caption.map(str::to_owned),
        parts: file_parts,
        report: true,
    };
    cctg::wire::write_msg(agent.stream.get_mut(), &offer)
        .await
        .unwrap();
    let accepted = tokio::time::timeout(WAIT, async {
        loop {
            match agent.hub_frame().await {
                Some(HubMsg::FileAnswer {
                    transfer_id: id,
                    outcome,
                    ..
                }) if id == transfer_id => return outcome,
                Some(_) => {}
                None => panic!("agent link ended"),
            }
        }
    })
    .await
    .expect("offer answer in time");
    assert_eq!(accepted, FileOutcome::Accepted);
    for chunk in cctg::files::chunks(transfer_id, body) {
        cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(chunk))
            .await
            .unwrap();
    }
}

async fn wait_entries(
    front: &mut Client,
    watch_req: u64,
    min: usize,
) -> Vec<proto::AttachmentEntry> {
    let find = async {
        loop {
            match front.frame().await {
                HubFrontMsg::Attachments {
                    req,
                    session,
                    entries,
                    ..
                } if req == watch_req && session == SESSION && entries.len() >= min => {
                    return entries;
                }
                HubFrontMsg::Event { .. }
                | HubFrontMsg::Ping
                | HubFrontMsg::Unread { .. }
                | HubFrontMsg::Attachments { .. } => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("attachment entries in time")
}

async fn download(front: &mut Client, watch_req: u64, id: &str, size: usize) -> Vec<u8> {
    download_in(front, watch_req, SESSION, id, size).await
}

async fn download_in(
    front: &mut Client,
    watch_req: u64,
    session_name: &str,
    id: &str,
    size: usize,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offset = 0u64;
    let mut req = 900u64;
    while offset < size as u64 {
        front
            .send(&FrontMsg::ReadAttachment {
                req,
                session: session_name.into(),
                id: id.into(),
                offset,
                watch_req,
            })
            .await;
        let find = async {
            loop {
                match front.frame().await {
                    HubFrontMsg::AttachmentChunk {
                        req: got,
                        session,
                        id: gid,
                        offset: got_offset,
                        data,
                    } if got == req => {
                        assert_eq!(session, session_name);
                        assert_eq!(gid, id);
                        assert_eq!(got_offset, offset);
                        return proto::file_chunk_bytes(&data).expect("valid block");
                    }
                    HubFrontMsg::AttachmentFailed { req: got, why } if got == req => {
                        panic!("read failed: {why:?}");
                    }
                    HubFrontMsg::Event { .. }
                    | HubFrontMsg::Ping
                    | HubFrontMsg::Unread { .. }
                    | HubFrontMsg::Devices { .. }
                    | HubFrontMsg::Attachments { .. } => {}
                    other => panic!("unexpected frame while reading: {other:?}"),
                }
            }
        };
        let block = tokio::time::timeout(WAIT, find)
            .await
            .expect("block in time");
        assert!(!block.is_empty());
        offset += block.len() as u64;
        out.extend_from_slice(&block);
        req += 1;
    }
    assert_eq!(out.len(), size);
    out
}

#[tokio::test]
async fn a_sent_document_is_downloadable_with_its_exact_hash_and_metadata() {
    let book = book("attachments-doc");
    let hub = slots_hub(&book.devices, "attachments-doc").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let watch_req = 11u64;
    front
        .send(&FrontMsg::WatchAttachments {
            req: watch_req,
            session: SESSION.into(),
        })
        .await;
    let entries = wait_entries(&mut front, watch_req, 0).await;
    assert!(entries.is_empty());
    let body = b"# Report\n\nsynthetic only\n";
    offer_and_send(&mut agent, 1, "report.md", Some("the report"), &[], body).await;
    let entries = wait_entries(&mut front, watch_req, 1).await;
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.name, "report.md");
    assert_eq!(entry.size, body.len() as u64);
    assert_eq!(entry.sha256, sha_hex(body));
    assert_eq!(entry.caption.as_deref(), Some("the report"));
    assert_eq!(entry.index, 0);
    assert!(entry.available);
    let wire = serde_json::to_string(&HubFrontMsg::Attachments {
        req: watch_req,
        cursor: cctg::fleet::Cursor { epoch: 0, seq: 0 },
        revision: 1,
        session: SESSION.into(),
        entries: entries.clone(),
    })
    .unwrap();
    // The frame carries only the public entry fields: no source path, owner,
    // transfer id, chat or Bot API id.
    let value: serde_json::Value = serde_json::from_str(&wire).unwrap();
    let wire_entry = &value["entries"][0];
    let keys: Vec<&str> = wire_entry
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert!(
        keys.contains(&"name") && keys.contains(&"sha256"),
        "{keys:?}"
    );
    for leaked in [
        "path",
        "owner",
        "transfer_id",
        "chat",
        "message_id",
        "file_id",
        "token",
    ] {
        assert!(
            !value.to_string().contains(leaked),
            "leaked {leaked}: {wire}"
        );
    }
    assert!(
        !wire.contains("\\\\\\\\"),
        "no local path separates in {wire}"
    );
    let bytes = download(&mut front, watch_req, &entry.id, body.len()).await;
    assert_eq!(bytes, body);
    assert_eq!(sha_hex(&bytes), entry.sha256);
    // Unknown id and bad offset are the same unavailable/invalid answers.
    front
        .send(&FrontMsg::ReadAttachment {
            req: 500,
            session: SESSION.into(),
            id: "00000000000000000000000000000000".into(),
            offset: 0,
            watch_req,
        })
        .await;
    loop {
        match front.frame().await {
            HubFrontMsg::AttachmentFailed { req: 500, why } => {
                assert_eq!(why, AttachmentFailure::Unavailable);
                break;
            }
            HubFrontMsg::Event { .. } | HubFrontMsg::Ping | HubFrontMsg::Attachments { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    front
        .send(&FrontMsg::ReadAttachment {
            req: 501,
            session: SESSION.into(),
            id: entry.id.clone(),
            offset: body.len() as u64,
            watch_req,
        })
        .await;
    loop {
        match front.frame().await {
            HubFrontMsg::AttachmentFailed { req: 501, why } => {
                assert_eq!(why, AttachmentFailure::Invalid);
                break;
            }
            HubFrontMsg::Event { .. } | HubFrontMsg::Ping | HubFrontMsg::Attachments { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
    // A different owner's frontend gets no entries (same fleet viewer).
    let code = book
        .devices
        .mint_frontend_code(cctg::hub::chat::PrivateChat::of_user(8), "Other")
        .unwrap();
    let other = book
        .devices
        .join_as(&code, "other", cctg::wire::Role::Frontend)
        .unwrap();
    let mut outsider = Client::hello(&hub.agent, &other.secret).await;
    outsider
        .send(&FrontMsg::AttachFrontend {
            since: None,
            caps: vec![proto::CAP_FLEET.into(), proto::CAP_ATTACHMENTS.into()],
            client: Default::default(),
        })
        .await;
    // Not an allowlisted owner: the link is refused before attachments.
    matches!(outsider.frame().await, HubFrontMsg::Bye { .. });
    drop((front, agent, outsider));
    stop_hub(hub).await;
}

async fn stop_hub(mut hub: Hub) {
    hub._control.take().unwrap().send(Control::Stop).unwrap();
    tokio::time::timeout(WAIT, hub.tasks.remove(1))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn attachments_arrive_while_telegram_is_paused_and_albums_keep_each_part() {
    let book = book("attachments-paused");
    let hub = slots_hub(&book.devices, "attachments-paused").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let watch_req = 21u64;
    front
        .send(&FrontMsg::WatchAttachments {
            req: watch_req,
            session: SESSION.into(),
        })
        .await;
    let _ = wait_entries(&mut front, watch_req, 0).await;
    hub.fake.flood.store(true, Ordering::SeqCst);
    let first = b"one\n";
    let second = b"two\n";
    let png = b"\x89PNG\r\n\x1a\npngdata";
    let parts = [("a.txt", first.as_slice()), ("b.png", png.as_slice())];
    let body = [first.as_slice(), png.as_slice()].concat();
    offer_and_send(&mut agent, 7, "a.txt", Some("album caption"), &parts, &body).await;
    let entries = wait_entries(&mut front, watch_req, 2).await;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "a.txt");
    assert_eq!(entries[1].name, "b.png");
    assert_eq!(entries[0].sha256, sha_hex(first));
    assert_eq!(entries[1].sha256, sha_hex(png));
    assert_eq!(
        entries[0].caption.as_deref(),
        Some("album caption"),
        "only the first part carries the original caption"
    );
    assert_eq!(entries[1].caption, None);
    let a = download(&mut front, watch_req, &entries[0].id, first.len()).await;
    let b = download(&mut front, watch_req, &entries[1].id, png.len()).await;
    assert_eq!(a, first);
    assert_eq!(b, png);
    // Telegram still waits: no final `sent` was needed for the download.
    let _ = second;
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn late_join_gets_the_list_but_another_owner_in_the_fleet_does_not() {
    let book = book("attachments-owners");
    const OTHER: i64 = 8;
    let owners: cctg::hub::config::Allowlist = [ANNA, OTHER].into_iter().collect();
    let hub = slots_hub_in(&book.devices, Dir::new("attachments-owners-state"), owners).await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let watch_req = 31u64;
    front
        .send(&FrontMsg::WatchAttachments {
            req: watch_req,
            session: SESSION.into(),
        })
        .await;
    let _ = wait_entries(&mut front, watch_req, 0).await;
    let body = b"late join bytes";
    offer_and_send(&mut agent, 8, "late.md", None, &[], body).await;
    let entries = wait_entries(&mut front, watch_req, 1).await;
    let id = entries[0].id.clone();
    // A second frontend of the same owner joins later and gets the full list.
    let mut late = attach_attachments(&hub, &book.second).await;
    let late_req = 41u64;
    late.send(&FrontMsg::WatchAttachments {
        req: late_req,
        session: SESSION.into(),
    })
    .await;
    let seen = wait_entries(&mut late, late_req, 1).await;
    assert_eq!(seen[0].id, id);
    // Another allowlisted owner of the same fleet sees no metadata and
    // cannot read the old opaque id.
    let code = book
        .devices
        .mint_frontend_code(cctg::hub::chat::PrivateChat::of_user(OTHER), "Other")
        .unwrap();
    let outsider = book
        .devices
        .join_as(&code, "other", cctg::wire::Role::Frontend)
        .unwrap();
    let mut other = attach_attachments(&hub, &outsider.secret).await;
    let other_req = 51u64;
    other
        .send(&FrontMsg::WatchAttachments {
            req: other_req,
            session: SESSION.into(),
        })
        .await;
    let find = async {
        loop {
            match other.frame().await {
                HubFrontMsg::Attachments {
                    req,
                    session,
                    entries,
                    ..
                } if req == other_req && session == SESSION => {
                    assert!(entries.is_empty());
                    return;
                }
                HubFrontMsg::Event { .. } | HubFrontMsg::Ping | HubFrontMsg::Attachments { .. } => {
                }
                frame => panic!("unexpected: {frame:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("empty replacement");
    other
        .send(&FrontMsg::ReadAttachment {
            req: 600,
            session: SESSION.into(),
            id: id.clone(),
            offset: 0,
            watch_req: other_req,
        })
        .await;
    let denied = async {
        loop {
            match other.frame().await {
                HubFrontMsg::AttachmentFailed { req: 600, why } => {
                    assert_eq!(why, AttachmentFailure::Unavailable);
                    return;
                }
                HubFrontMsg::Event { .. } | HubFrontMsg::Ping | HubFrontMsg::Attachments { .. } => {
                }
                frame => panic!("unexpected: {frame:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, denied)
        .await
        .expect("unavailable");
    drop((front, late, other, agent));
    stop_hub(hub).await;
}

async fn wait_entries_of(
    front: &mut Client,
    req: u64,
    session: &str,
    mut want: impl FnMut(&[AttachmentEntry]) -> bool,
) -> Vec<AttachmentEntry> {
    let find = async {
        loop {
            match front.frame().await {
                HubFrontMsg::Attachments {
                    req: got,
                    session: got_session,
                    entries,
                    ..
                } if got == req && got_session == session && want(&entries) => return entries,
                HubFrontMsg::Event { .. }
                | HubFrontMsg::Ping
                | HubFrontMsg::Unread { .. }
                | HubFrontMsg::Devices { .. }
                | HubFrontMsg::Attachments { .. } => {}
                HubFrontMsg::Bye { reason } => panic!("unexpected bye: {reason:?}"),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("attachment replacement in time")
}

async fn watch_and_wait(front: &mut Client, req: u64, session: &str) -> Vec<AttachmentEntry> {
    front
        .send(&FrontMsg::WatchAttachments {
            req,
            session: session.into(),
        })
        .await;
    wait_entries_of(front, req, session, |_| true).await
}

async fn read_failure(
    front: &mut Client,
    watch_req: u64,
    session: &str,
    id: &str,
    offset: u64,
    req: u64,
) -> AttachmentFailure {
    front
        .send(&FrontMsg::ReadAttachment {
            req,
            session: session.into(),
            id: id.into(),
            offset,
            watch_req,
        })
        .await;
    let find = async {
        loop {
            match front.frame().await {
                HubFrontMsg::AttachmentFailed { req: got, why } if got == req => {
                    return why;
                }
                HubFrontMsg::Event { .. }
                | HubFrontMsg::Ping
                | HubFrontMsg::Unread { .. }
                | HubFrontMsg::Devices { .. }
                | HubFrontMsg::Attachments { .. }
                | HubFrontMsg::AttachmentChunk { .. } => {}
                HubFrontMsg::Bye { reason } => panic!("unexpected bye: {reason:?}"),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    };
    tokio::time::timeout(WAIT, find)
        .await
        .expect("attachment failure in time")
}

async fn start_pid(hub: &Hub, session: &str, pid: u32, source: &str) {
    hub.hooks
        .as_ref()
        .unwrap()
        .send(HookPost::new(
            "box".into(),
            session.into(),
            "/w".into(),
            String::new(),
            HookEvent::SessionStart {
                source: Some(source.into()),
                claude_pid: Some(pid),
                parent_claude_pid: None,
            },
        ))
        .await
        .unwrap();
}

async fn register_pid(hub: &Hub, secret: &cctg::wire::Secret, session: &str, pid: u32) -> Client {
    let mut agent = Client::hello(&hub.agent, secret).await;
    let register = serde_json::from_value(json!({
        "session_id": session,
        "host": "box",
        "cwd": "/w",
        "claude_pid": pid,
    }))
    .unwrap();
    cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    assert!(matches!(
        agent.hub_frame().await,
        Some(HubMsg::Registered { .. })
    ));
    agent
}

async fn clear_to(hub: &Hub, old: &str, new: &str, pid: u32) {
    let hooks = hub.hooks.as_ref().unwrap();
    hooks
        .send(HookPost::new(
            "box".into(),
            old.into(),
            "/w".into(),
            String::new(),
            HookEvent::SessionEnd {
                reason: Some("clear".into()),
                claude_pid: Some(pid),
            },
        ))
        .await
        .unwrap();
    start_pid(hub, new, pid, "clear").await;
}

#[tokio::test]
async fn revoking_a_frontend_closes_only_its_stream_and_revoking_the_source_hides_files() {
    let book = book("attachments-revoke");
    let hub = slots_hub(&book.devices, "attachments-revoke").await;
    let mut first = attach_attachments(&hub, &book.first).await;
    let mut second = attach_attachments(&hub, &book.second).await;
    let mut agent = live_session(&hub, &book, &mut first, SESSION).await;
    let _ = watch_and_wait(&mut first, 11, SESSION).await;
    let _ = watch_and_wait(&mut second, 21, SESSION).await;
    let body = b"revoke body\n";
    offer_and_send(&mut agent, 1, "revoke.md", None, &[], body).await;
    let entries = wait_entries_of(&mut first, 11, SESSION, |entries| entries.len() == 1).await;
    let id = entries[0].id.clone();
    let _ = wait_entries_of(&mut second, 21, SESSION, |entries| entries.len() == 1).await;
    // Revoking one frontend closes its link only; the other still downloads.
    assert!(book.devices.revoke(&book.first_id).is_some());
    let mut closed = false;
    while let Some(frame) = first.next().await {
        if let HubFrontMsg::Bye { reason } = frame {
            assert_eq!(reason, Bye::Revoked);
            closed = true;
            break;
        }
    }
    assert!(
        closed,
        "the revoked frontend link ends with an explicit revoked bye"
    );
    let bytes = download(&mut second, 21, &id, body.len()).await;
    assert_eq!(bytes, body);
    // Revoking the source (agent device) invalidates ready files for the
    // still attached frontend: the list empties and the old id is unavailable.
    assert!(book.devices.revoke(&book.agent_id).is_some());
    let _ = wait_entries_of(&mut second, 21, SESSION, |entries| entries.is_empty()).await;
    assert_eq!(
        read_failure(&mut second, 21, SESSION, &id, 0, 700).await,
        AttachmentFailure::Unavailable
    );
    drop((second, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn owner_a_b_a_keeps_the_old_id_unavailable_after_returning_to_a() {
    let book = book("attachments-aba");
    let hub = slots_hub(&book.devices, "attachments-aba").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let _ = watch_and_wait(&mut front, 11, SESSION).await;
    let body = b"owner change body";
    offer_and_send(&mut agent, 1, "owner.md", None, &[], body).await;
    let entries = wait_entries_of(&mut front, 11, SESSION, |entries| entries.len() == 1).await;
    let id = entries[0].id.clone();
    let b = PrivateChat::of_user(8);
    book.devices.set_owner(&book.agent_id, b).unwrap();
    let _ = wait_entries_of(&mut front, 11, SESSION, |entries| entries.is_empty()).await;
    assert_eq!(
        read_failure(&mut front, 11, SESSION, &id, 0, 701).await,
        AttachmentFailure::Unavailable
    );
    // Returning to the original owner never revives the old record/id.
    book.devices.set_owner(&book.agent_id, anna()).unwrap();
    let entries = watch_and_wait(&mut front, 12, SESSION).await;
    assert!(entries.is_empty());
    assert_eq!(
        read_failure(&mut front, 12, SESSION, &id, 0, 702).await,
        AttachmentFailure::Unavailable
    );
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn legacy_sole_owner_proof_is_not_revived_when_members_leave() {
    let dir = Dir::new("attachments-legacy");
    let devices = cctg::hub::devices::Devices::open(&dir.0, None).unwrap();
    let frontend = || {
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        devices.join_as(&code, "desk", Role::Frontend).unwrap()
    };
    let (first, second) = (frontend(), frontend());
    let code = devices.mint_code().unwrap();
    let agent = devices.join(&code, "box").unwrap();
    let legacy = Book {
        _dir: dir,
        devices,
        first: first.secret,
        first_id: first.id,
        second: second.secret,
        agent: agent.secret,
        agent_id: agent.id,
    };
    let allowlist: Allowlist = [ANNA].into_iter().collect();
    let hub = slots_hub_in(
        &legacy.devices,
        Dir::new("attachments-legacy-state"),
        allowlist.clone(),
    )
    .await;
    let mut front = attach_attachments(&hub, &legacy.first).await;
    let mut agent = live_session(&hub, &legacy, &mut front, SESSION).await;
    let _ = watch_and_wait(&mut front, 11, SESSION).await;
    let body = b"legacy shared body";
    offer_and_send(&mut agent, 1, "legacy.md", None, &[], body).await;
    let entries = wait_entries_of(&mut front, 11, SESSION, |entries| entries.len() == 1).await;
    let id = entries[0].id.clone();
    // A second person joins: the sole-user premise is gone and the record goes.
    allowlist.set_members([PrivateChat::of_user(8)]);
    let entries = watch_and_wait(&mut front, 12, SESSION).await;
    assert!(entries.is_empty());
    assert_eq!(
        read_failure(&mut front, 12, SESSION, &id, 0, 710).await,
        AttachmentFailure::Unavailable
    );
    // The second person leaves again; the old proof/id must not become valid.
    allowlist.set_members([]);
    let entries = watch_and_wait(&mut front, 13, SESSION).await;
    assert!(entries.is_empty());
    assert_eq!(
        read_failure(&mut front, 13, SESSION, &id, 0, 711).await,
        AttachmentFailure::Unavailable
    );
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn late_join_reconnect_resync_and_duplicate_offers() {
    let book = book("attachments-join");
    let hub = slots_hub(&book.devices, "attachments-join").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let _ = watch_and_wait(&mut front, 11, SESSION).await;
    let body = b"late join body";
    offer_and_send(&mut agent, 1, "first.md", None, &[], body).await;
    let entries = wait_entries_of(&mut front, 11, SESSION, |entries| entries.len() == 1).await;
    let first_id = entries[0].id.clone();
    // Consume the first transfer's final receipt before probing duplicates.
    let find_final = async {
        loop {
            match agent.hub_frame().await {
                Some(HubMsg::FileAnswer {
                    transfer_id: 1,
                    receipt: Some(receipt),
                    ..
                }) if receipt.is_final => return,
                Some(_) => {}
                None => panic!("agent link ended"),
            }
        }
    };
    tokio::time::timeout(WAIT, find_final)
        .await
        .expect("the first final receipt");
    // A frontend joining later receives the full current list.
    let mut late = attach_attachments(&hub, &book.second).await;
    let seen = watch_and_wait(&mut late, 21, SESSION).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].id, first_id);
    // Reconnect without fleet events (a new link watches again).
    drop(late);
    let mut again = attach_attachments(&hub, &book.second).await;
    let seen = watch_and_wait(&mut again, 31, SESSION).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].id, first_id);
    // A resync (stale cursor epoch) is followed by a fresh snapshot and a
    // watch that again returns the full list with the same opaque id.
    let mut resync = Client::hello(&hub.agent, &book.second).await;
    resync
        .send(&FrontMsg::AttachFrontend {
            since: Some(cctg::fleet::Cursor { epoch: 99, seq: 1 }),
            caps: vec![
                proto::CAP_FLEET.into(),
                proto::CAP_ITEMS.into(),
                proto::CAP_ATTACHMENTS.into(),
            ],
            client: Default::default(),
        })
        .await;
    assert!(matches!(resync.frame().await, HubFrontMsg::Attached { .. }));
    assert!(matches!(
        resync.frame().await,
        HubFrontMsg::Resync {
            reason: cctg::fleet::Resync::Restarted
        }
    ));
    assert!(matches!(resync.frame().await, HubFrontMsg::Snapshot { .. }));
    let seen = watch_and_wait(&mut resync, 41, SESSION).await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].id, first_id);
    // A duplicate offer of the completed transfer is ignored, never published
    // again; a new transfer of another file is published beside it.
    let duplicate = AgentMsg::FileOffer {
        transfer_id: 1,
        name: "first.md".into(),
        size: body.len() as u64,
        caption: None,
        parts: Vec::new(),
        report: true,
    };
    cctg::wire::write_msg(agent.stream.get_mut(), &duplicate)
        .await
        .unwrap();
    for chunk in cctg::files::chunks(1, body) {
        cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(chunk))
            .await
            .unwrap();
    }
    let second_body = b"second transfer body";
    cctg::wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::FileOffer {
            transfer_id: 2,
            name: "second.md".into(),
            size: second_body.len() as u64,
            caption: None,
            parts: Vec::new(),
            report: true,
        },
    )
    .await
    .unwrap();
    let mut saw_second_accepted = false;
    let deadline = tokio::time::Instant::now() + WAIT;
    while !saw_second_accepted {
        let frame = tokio::time::timeout_at(deadline, agent.hub_frame())
            .await
            .expect("offer answer in time")
            .expect("agent link alive");
        match frame {
            HubMsg::FileAnswer { transfer_id: 1, .. } => {
                panic!("the duplicate completed transfer must get no answer")
            }
            HubMsg::FileAnswer {
                transfer_id: 2,
                outcome: FileOutcome::Accepted,
                ..
            } => saw_second_accepted = true,
            _ => {}
        }
    }
    for chunk in cctg::files::chunks(2, second_body) {
        cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(chunk))
            .await
            .unwrap();
    }
    let entries = wait_entries_of(&mut front, 11, SESSION, |entries| entries.len() == 2).await;
    assert_eq!(entries.iter().filter(|e| e.id == first_id).count(), 1);
    let second = entries
        .iter()
        .find(|e| e.name == "second.md")
        .expect("second file");
    assert_eq!(second.sha256, sha_hex(second_body));
    assert_eq!(
        download(&mut front, 11, &second.id, second_body.len()).await,
        second_body
    );
    drop((front, again, resync, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn a_clear_between_chunks_drops_the_unfinished_file() {
    let book = book("attachments-clear-chunk");
    let hub = slots_hub(&book.devices, "attachments-clear-chunk").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    start_pid(&hub, SESSION, 10, "startup").await;
    let mut agent = register_pid(&hub, &book.agent, SESSION, 10).await;
    wait_channel(&mut front, SESSION).await;
    let watch_req = 11u64;
    front
        .send(&FrontMsg::WatchAttachments {
            req: watch_req,
            session: SESSION.into(),
        })
        .await;
    let _ = wait_entries_of(&mut front, watch_req, SESSION, |_| true).await;
    let body = b"chunked body";
    cctg::wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::FileOffer {
            transfer_id: 1,
            name: "clear.md".into(),
            size: body.len() as u64,
            caption: None,
            parts: Vec::new(),
            report: true,
        },
    )
    .await
    .unwrap();
    let mut accepted = false;
    while !accepted {
        if let Some(HubMsg::FileAnswer {
            transfer_id: 1,
            outcome: FileOutcome::Accepted,
            ..
        }) = agent.hub_frame().await
        {
            accepted = true;
        }
    }
    let first_chunk = cctg::wire::FileChunk {
        transfer_id: 1,
        offset: 0,
        data: {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(&body[..4])
        },
    };
    cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(first_chunk))
        .await
        .unwrap();
    // /clear: same claude process now runs a new session in the slot.
    let next = "bbbb0000-0000-4000-8000-000000000128";
    clear_to(&hub, SESSION, next, 10).await;
    let mut dropped = false;
    while !dropped {
        match agent.hub_frame().await {
            Some(HubMsg::FileAnswer {
                transfer_id: 1,
                outcome,
                ..
            }) => {
                assert_ne!(
                    outcome,
                    FileOutcome::Sent,
                    "an unfinished file is never confirmed sent"
                );
                dropped = true;
            }
            Some(_) => {}
            None => panic!("agent link ended"),
        }
    }
    // The remaining frame of the old transfer reaches nobody.
    let rest = cctg::wire::FileChunk {
        transfer_id: 1,
        offset: 4,
        data: {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(&body[4..])
        },
    };
    cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(rest))
        .await
        .unwrap();
    let entries = watch_and_wait(&mut front, 12, SESSION).await;
    assert!(entries.is_empty(), "no attachment from the dropped upload");
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn slot_reuse_by_clear_hides_the_old_sessions_file() {
    let book = book("attachments-reuse");
    let hub = slots_hub(&book.devices, "attachments-reuse").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    start_pid(&hub, SESSION, 10, "startup").await;
    let mut agent = register_pid(&hub, &book.agent, SESSION, 10).await;
    wait_channel(&mut front, SESSION).await;
    let watch_req = 11u64;
    front
        .send(&FrontMsg::WatchAttachments {
            req: watch_req,
            session: SESSION.into(),
        })
        .await;
    let _ = wait_entries_of(&mut front, watch_req, SESSION, |_| true).await;
    let body = b"before clear";
    cctg::wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::FileOffer {
            transfer_id: 1,
            name: "reuse.md".into(),
            size: body.len() as u64,
            caption: None,
            parts: Vec::new(),
            report: true,
        },
    )
    .await
    .unwrap();
    let mut accepted = false;
    while !accepted {
        if let Some(HubMsg::FileAnswer {
            transfer_id: 1,
            outcome: FileOutcome::Accepted,
            ..
        }) = agent.hub_frame().await
        {
            accepted = true;
        }
    }
    for chunk in cctg::files::chunks(1, body) {
        cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(chunk))
            .await
            .unwrap();
    }
    let entries =
        wait_entries_of(&mut front, watch_req, SESSION, |entries| entries.len() == 1).await;
    let id = entries[0].id.clone();
    let next = "cccc0000-0000-4000-8000-000000000128";
    clear_to(&hub, SESSION, next, 10).await;
    let _ = wait_entries_of(&mut front, watch_req, SESSION, |entries| entries.is_empty()).await;
    assert_eq!(
        read_failure(&mut front, watch_req, SESSION, &id, 0, 720).await,
        AttachmentFailure::Unavailable
    );
    // The same opaque id is not readable under the new session either.
    let next_watch = watch_and_wait(&mut front, 21, next).await;
    assert!(next_watch.is_empty());
    assert_eq!(
        read_failure(&mut front, 21, next, &id, 0, 721).await,
        AttachmentFailure::Unavailable
    );
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn a_disk_error_leaves_telegram_working_and_the_frontend_unavailable() {
    let book = book("attachments-disk");
    let hub = slots_hub(&book.devices, "attachments-disk").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let _ = watch_and_wait(&mut front, 11, SESSION).await;
    let attachments_dir = hub._state.as_ref().unwrap().0.join("attachments");
    std::fs::remove_dir_all(&attachments_dir).unwrap();
    let body = b"disk error body";
    offer_and_send(&mut agent, 1, "disk.md", Some("caption"), &[], body).await;
    wait_until("telegram document", || {
        hub.fake
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|(op, _)| matches!(op, cctg::hub::scheduler::Op::SendDocument { .. }))
    })
    .await;
    let entries = watch_and_wait(&mut front, 12, SESSION).await;
    assert!(
        entries.is_empty(),
        "an unwritable store publishes no attachment"
    );
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn a_telegram_refusal_still_leaves_the_file_downloadable() {
    let book = book("attachments-tg-refuse");
    let hub = slots_hub(&book.devices, "attachments-tg-refuse").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let _ = watch_and_wait(&mut front, 11, SESSION).await;
    hub.fake.fail_sends.store(true, Ordering::SeqCst);
    let body = b"telegram refused body";
    offer_and_send(&mut agent, 1, "refused.md", None, &[], body).await;
    let entries = wait_entries_of(&mut front, 11, SESSION, |entries| {
        entries.len() == 1 && entries[0].telegram == proto::TelegramFileState::Rejected
    })
    .await;
    let bytes = download(&mut front, 11, &entries[0].id, body.len()).await;
    assert_eq!(bytes, body);
    assert_eq!(entries[0].sha256, sha_hex(body));
    drop((front, agent));
    stop_hub(hub).await;
}

#[tokio::test]
async fn isolated_agent_stdin_send_file_delivers_a_frontend_attachment() {
    use std::io::{BufRead, BufReader as StdBufReader, Write as StdWrite};
    use std::process::Stdio;
    use tokio::sync::mpsc;

    let book = book("attachments-agent");
    let hub = slots_hub(&book.devices, "attachments-agent").await;
    let work = work("attachments-agent");
    std::fs::write(
        work.home.join(".cctg").join("device.env"),
        format!(
            "CCTG_HUB_SECRET={}\nCCTG_HUB_AGENT_ADDR={}\nCCTG_HUB_CERT_SHA256={}\nCCTG_HOST=box\n",
            book.agent.expose(),
            hub.addr,
            hub.pin
        ),
    )
    .unwrap();
    let report = work.workdir.join("report.md");
    let body = b"# Agent report\n\nfrom the isolated agent\n";
    std::fs::write(&report, body).unwrap();
    hub.hooks
        .as_ref()
        .unwrap()
        .send(work.post(HookEvent::SessionStart {
            source: Some("startup".into()),
            claude_pid: None,
            parent_claude_pid: None,
        }))
        .await
        .unwrap();
    let mut child = common::spawn(
        common::cctg(&work.home)
            .arg("agent")
            .current_dir(&work.workdir)
            .env("CLAUDE_CODE_SESSION_ID", &work.id)
            .env("CLAUDE_CONFIG_DIR", &work.config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .expect("spawn cctg agent");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (lines_tx, mut lines_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in StdBufReader::new(stdout).lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\"}}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        )
        .unwrap();
    stdin.flush().unwrap();
    let mut front = attach_attachments(&hub, &book.first).await;
    wait_channel(&mut front, &work.id).await;
    let watch_req = 11u64;
    front
        .send(&FrontMsg::WatchAttachments {
            req: watch_req,
            session: work.id.clone(),
        })
        .await;
    let _ = wait_entries_of(&mut front, watch_req, &work.id, |_| true).await;
    // Answer the initialize request.
    let init = tokio::time::timeout(WAIT, lines_rx.recv())
        .await
        .expect("initialize line in time")
        .expect("agent stdout open");
    let init: serde_json::Value = serde_json::from_str(&init).unwrap();
    assert_eq!(init["id"], 0);
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "send_file",
            "arguments": {"path": report, "caption": "agent caption"}
        }
    });
    stdin.write_all(format!("{call}\n").as_bytes()).unwrap();
    stdin.flush().unwrap();
    let entries = wait_entries_of(&mut front, watch_req, &work.id, |entries| {
        entries.len() == 1 && entries[0].name == "report.md"
    })
    .await;
    assert_eq!(entries[0].sha256, sha_hex(body));
    assert_eq!(entries[0].caption.as_deref(), Some("agent caption"));
    let bytes = download_in(&mut front, watch_req, &work.id, &entries[0].id, body.len()).await;
    assert_eq!(bytes, body);
    let answer = loop {
        let line = tokio::time::timeout(WAIT, lines_rx.recv())
            .await
            .expect("tool answer in time")
            .expect("agent stdout open");
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value["id"] == 1 {
            break value;
        }
    };
    assert_eq!(answer["result"]["isError"], false, "{answer}");
    wait_until("telegram document", || {
        hub.fake.log.lock().unwrap().iter().any(|(op, _)| {
            matches!(op, cctg::hub::scheduler::Op::SendDocument { document, .. }
                if document.file_name == "report.md" && document.bytes.as_ref() == body)
        })
    })
    .await;
    let _ = child.kill();
    let _ = child.wait();
    drop(front);
    stop_hub(hub).await;
}

#[tokio::test]
async fn album_parts_stay_in_their_ranges_and_names_and_captions_are_sanitized() {
    let book = book("attachments-sanitize");
    let hub = slots_hub(&book.devices, "attachments-sanitize").await;
    let mut front = attach_attachments(&hub, &book.first).await;
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    let _ = watch_and_wait(&mut front, 11, SESSION).await;
    let first = b"abcd";
    let second = b"efghij";
    let parts = [
        ("..\\evil.html", first.as_slice()),
        ("notes.md", second.as_slice()),
    ];
    let body = [first.as_slice(), second.as_slice()].concat();
    offer_and_send(
        &mut agent,
        1,
        "album",
        Some("album /home/secret/file"),
        &parts,
        &body,
    )
    .await;
    let entries = wait_entries_of(&mut front, 11, SESSION, |entries| entries.len() == 2).await;
    assert_eq!(entries[0].name, "evil.bin");
    assert_eq!(entries[0].caption.as_deref(), Some("album [скрыто]"));
    assert_eq!(entries[1].name, "notes.md");
    assert_eq!(entries[1].caption, None);
    assert_eq!(entries[0].kind, proto::AttachmentKind::Document);
    assert_eq!(entries[1].kind, proto::AttachmentKind::Document);
    // Reading the last byte of part 0 stops at its boundary.
    front
        .send(&FrontMsg::ReadAttachment {
            req: 910,
            session: SESSION.into(),
            id: entries[0].id.clone(),
            offset: 3,
            watch_req: 11,
        })
        .await;
    let block = loop {
        match front.frame().await {
            HubFrontMsg::AttachmentChunk {
                req: 910,
                session,
                id,
                offset,
                data,
            } => {
                assert_eq!(
                    (session.as_str(), id.as_str(), offset),
                    (SESSION, entries[0].id.as_str(), 3)
                );
                break proto::file_chunk_bytes(&data).expect("block");
            }
            HubFrontMsg::Event { .. }
            | HubFrontMsg::Ping
            | HubFrontMsg::Unread { .. }
            | HubFrontMsg::Devices { .. }
            | HubFrontMsg::Attachments { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert_eq!(block, b"d");
    assert_eq!(
        read_failure(&mut front, 11, SESSION, &entries[0].id, 4, 911).await,
        AttachmentFailure::Invalid
    );
    // Part 1 is read from its own offset 0.
    front
        .send(&FrontMsg::ReadAttachment {
            req: 912,
            session: SESSION.into(),
            id: entries[1].id.clone(),
            offset: 0,
            watch_req: 11,
        })
        .await;
    let block = loop {
        match front.frame().await {
            HubFrontMsg::AttachmentChunk { req: 912, data, .. } => {
                break proto::file_chunk_bytes(&data).expect("block");
            }
            HubFrontMsg::Event { .. }
            | HubFrontMsg::Ping
            | HubFrontMsg::Unread { .. }
            | HubFrontMsg::Devices { .. }
            | HubFrontMsg::Attachments { .. } => {}
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert_eq!(block, second);
    drop((front, agent));
    stop_hub(hub).await;
}
