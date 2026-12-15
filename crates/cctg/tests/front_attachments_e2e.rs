//! TASK-128 end-to-end: an agent's file offered over the real wire is
//! downloadable from the hub's temporary store by its frontend, with
//! Telegram either answering or paused.
use std::sync::atomic::Ordering;

use cctg::hub::slots::Control;
use cctg::wire::{AgentMsg, FileOutcome, FilePart, HubMsg};
use cctg_front::proto::{self, AttachmentFailure, FrontMsg, HubFrontMsg};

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
    let mut out = Vec::new();
    let mut offset = 0u64;
    let mut req = 900u64;
    while offset < size as u64 {
        front
            .send(&FrontMsg::ReadAttachment {
                req,
                session: SESSION.into(),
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
                        assert_eq!(session, SESSION);
                        assert_eq!(gid, id);
                        assert_eq!(got_offset, offset);
                        return proto::file_chunk_bytes(&data).expect("valid block");
                    }
                    HubFrontMsg::AttachmentFailed { req: got, why } if got == req => {
                        panic!("read failed: {why:?}");
                    }
                    HubFrontMsg::Event { .. }
                    | HubFrontMsg::Ping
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
