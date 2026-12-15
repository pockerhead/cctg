//! Personal replacement streams over real loopback TLS and WebSocket links.
//! No UI, external bot or transcript watch participates in these counts.
use std::sync::atomic::Ordering;
use std::time::Duration;

use cctg::fleet::Cursor;
use cctg::hub::chat::PrivateChat;
use cctg::hub::config::Allowlist;
use cctg::hub::fleet::{Feed, FeedStart, FleetAsk, Viewer};
use cctg::hub::slots::Control;
use cctg::wire::{HookEvent, Role};
use cctg_front::proto::{self, AnswerId, Bye, FrontMsg, HubFrontMsg, UnreadState, UnreadTopic};
use tokio::sync::oneshot;

mod common;
#[path = "common/front.rs"]
mod front;
use front::*;

fn opt_in(since: Option<Cursor>) -> FrontMsg {
    FrontMsg::AttachFrontend {
        since,
        caps: vec![
            proto::CAP_FLEET.into(),
            proto::CAP_ITEMS.into(),
            proto::CAP_UNREAD.into(),
        ],
        client: Default::default(),
    }
}

fn negotiated(frame: HubFrontMsg) {
    let HubFrontMsg::Attached { caps, .. } = frame else {
        panic!("expected attached, got {frame:?}")
    };
    assert!(proto::supports_unread(&caps));
}

trait Frames {
    async fn receive(&mut self) -> HubFrontMsg;
}

impl Frames for Client {
    async fn receive(&mut self) -> HubFrontMsg {
        self.frame().await
    }
}

impl Frames for WsClient {
    async fn receive(&mut self) -> HubFrontMsg {
        self.frame().await
    }
}

async fn fresh(
    client: &mut impl Frames,
    a: &Work,
    b: &Work,
    counts: [u64; 2],
) -> (Cursor, [UnreadTopic; 2]) {
    tokio::time::timeout(WAIT, async {
        loop {
            match client.receive().await {
                HubFrontMsg::Unread { cursor, topics, .. } => {
                    if topics.len() != 2 || topics.iter().any(|t| t.state != UnreadState::Fresh) {
                        continue;
                    }
                    let topic = |work: &Work| {
                        topics
                            .iter()
                            .find(|t| t.session == work.id)
                            .unwrap()
                            .clone()
                    };
                    let pair = [topic(a), topic(b)];
                    assert_ne!(pair[0].slot, pair[1].slot);
                    if [pair[0].count, pair[1].count] == counts {
                        return (cursor, pair);
                    }
                }
                HubFrontMsg::Event { .. } | HubFrontMsg::Devices { .. } => {}
                frame => panic!("unexpected frame: {frame:?}"),
            }
        }
    })
    .await
    .expect("fresh replacement for both topics")
}

fn viewed(cursor: Cursor, topic: &UnreadTopic, ids: Vec<AnswerId>) -> FrontMsg {
    FrontMsg::Viewed {
        epoch: cursor.epoch,
        slot: topic.slot,
        session: topic.session.clone(),
        generation: topic.generation,
        ids,
    }
}

async fn desktop(hub: &Hub, secret: &cctg::wire::Secret) -> Client {
    let mut client = Client::hello(&hub.agent, secret).await;
    client.send(&opt_in(None)).await;
    negotiated(client.frame().await);
    assert!(matches!(client.frame().await, HubFrontMsg::Snapshot { .. }));
    client
}

async fn current(hub: &Hub) -> Cursor {
    let (reply, rx) = oneshot::channel();
    hub.front
        .fleet
        .send(FleetAsk { since: None, reply })
        .await
        .unwrap();
    let (FeedStart::Snapshot(snapshot), _) = Feed::start(rx.await.unwrap(), Viewer::Owner) else {
        panic!()
    };
    snapshot.cursor
}

async fn stop_hub(mut hub: Hub) -> Dir {
    hub._control.take().unwrap().send(Control::Stop).unwrap();
    // slots_hub_in stores listener, actor, scheduler in that order. Join the
    // actor (which joins its saver) instead of relying on Hub's abort-on-drop.
    tokio::time::timeout(WAIT, hub.tasks.remove(1))
        .await
        .unwrap()
        .unwrap();
    hub._state.take().unwrap()
}

#[tokio::test]
async fn two_links_reconcile_while_telegram_is_paused_and_restart_in_place() {
    let book = book("unread-both");
    const OTHER: i64 = 8;
    let other = PrivateChat::of_user(OTHER);
    let code = book.devices.mint_frontend_code(other, "Other").unwrap();
    let third = book
        .devices
        .join_as(&code, "other", Role::Frontend)
        .unwrap();
    let owners: Allowlist = [ANNA, OTHER].into_iter().collect();
    let mut hub = slots_hub_in(&book.devices, Dir::new("unread-both-state"), owners.clone()).await;
    let (ws, _cert, listener) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(listener);
    let a = work("unread-a");
    let mut b = work("unread-b");
    b.id = "0a16e2e0-0000-4000-8000-000000000102".into();
    b.transcript.set_file_name(format!("{}.jsonl", b.id));
    std::fs::File::create_new(&b.transcript).unwrap();
    let hooks = hub.hooks.as_ref().unwrap();
    for (work, pid) in [(&a, 4242), (&b, 4343)] {
        work.append(&text_line("previous history", "end_turn"));
        hooks
            .send(work.post(HookEvent::SessionStart {
                source: Some("startup".into()),
                claude_pid: Some(pid),
                parent_claude_pid: None,
            }))
            .await
            .unwrap();
    }
    let agents = [
        start_agent(&hub, &book.agent, &a),
        start_agent(&hub, &book.agent, &b),
    ];
    let mut desk = desktop(&hub, &book.first).await;
    fresh(&mut desk, &a, &b, [0, 0]).await;
    let mut phone = WsClient::hello(&ws, &book.second).await;
    phone.send(&opt_in(None)).await;
    negotiated(phone.frame().await);
    assert!(matches!(phone.frame().await, HubFrontMsg::Snapshot { .. }));
    fresh(&mut phone, &a, &b, [0, 0]).await;
    let mut separate = desktop(&hub, &third.secret).await;
    fresh(&mut separate, &a, &b, [0, 0]).await;
    drop(separate);
    wait_until("both synthetic topics", || {
        hub.fake.created.load(Ordering::SeqCst) >= 2
    })
    .await;
    hub.fake.flood.store(true, Ordering::SeqCst);
    let before = hub.fake.ops.load(Ordering::SeqCst);
    hooks
        .send(a.post(HookEvent::UserPromptSubmit { prompt_id: None }))
        .await
        .unwrap();
    a.append(&prompt("new turn"));
    wait_until("the first refusal", || {
        hub.fake.ops.load(Ordering::SeqCst) > before
    })
    .await;
    let paused = hub.fake.ops.load(Ordering::SeqCst);
    drop((desk, phone));
    wait_until("both links down", || {
        hub.front.links.load(Ordering::SeqCst) == 0
    })
    .await;
    let line = text_line("same text", "end_turn");
    a.append(&line);
    hooks
        .send(a.post(HookEvent::Stop {
            last_assistant_message: Some("not an item".into()),
            prompt_id: None,
            background: None,
        }))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    a.append(&line);
    // No Stop, pulse, or watch for B: even an empty replay must reconcile it.
    b.append(&line.repeat(3));
    let since = current(&hub).await;
    let mut desk = Client::hello(&hub.agent, &book.first).await;
    desk.send(&opt_in(Some(since))).await;
    negotiated(desk.frame().await);
    let mut phone = WsClient::hello(&ws, &book.second).await;
    phone.send(&opt_in(Some(since))).await;
    negotiated(phone.frame().await);
    let (cursor, pair) = fresh(&mut desk, &a, &b, [2, 3]).await;
    assert_eq!(fresh(&mut phone, &a, &b, [2, 3]).await.1, pair);
    let read_a = viewed(
        cursor,
        &pair[0],
        vec![pair[0].first.unwrap(), pair[0].last.unwrap()],
    );
    desk.send(&read_a).await;
    fresh(&mut desk, &a, &b, [0, 3]).await;
    fresh(&mut phone, &a, &b, [0, 3]).await;
    let mut separate = desktop(&hub, &third.secret).await;
    let (_, independent) = fresh(&mut separate, &a, &b, [2, 3]).await;
    assert_eq!(independent[0].first, pair[0].first);
    assert_eq!(independent[1].last, pair[1].last);
    phone.send(&read_a).await;
    let first = viewed(cursor, &pair[1], vec![pair[1].first.unwrap()]);
    let last = viewed(cursor, &pair[1], vec![pair[1].last.unwrap()]);
    tokio::join!(desk.send(&first), phone.send(&last));
    let (_, remaining) = fresh(&mut phone, &a, &b, [0, 1]).await;
    assert_eq!(remaining[1].first, remaining[1].last);
    assert_ne!(remaining[1].first, pair[1].first);
    assert_ne!(remaining[1].first, pair[1].last);
    drop(desk); // Do not wait for the other link's delivery.
    phone.send(&first).await;
    let mut desk = desktop(&hub, &book.first).await;
    assert_eq!(fresh(&mut desk, &a, &b, [0, 1]).await.1, remaining);
    assert_eq!(hub.fake.ops.load(Ordering::SeqCst), paused);
    drop((desk, phone, separate, agents));
    let state = stop_hub(hub).await;
    let hub = slots_hub_in(&book.devices, state, owners).await;
    let agents = [
        start_agent(&hub, &book.agent, &a),
        start_agent(&hub, &book.agent, &b),
    ];
    let mut desk = desktop(&hub, &book.second).await;
    let (after, restored) = fresh(&mut desk, &a, &b, [0, 1]).await;
    assert_ne!(after.epoch, cursor.epoch);
    assert_eq!(restored, remaining);
    let mut separate = desktop(&hub, &third.secret).await;
    assert_eq!(fresh(&mut separate, &a, &b, [2, 3]).await.1, independent);
    drop((desk, separate, agents));
    drop(stop_hub(hub).await);
}

#[tokio::test]
async fn no_personal_frames_without_both_caps_or_owner_access() {
    let book = book("unread-refused");
    let hub = slots_hub(&book.devices, "unread-refused").await;
    let mut client = Client::hello(&hub.agent, &book.first).await;
    let mut attach = opt_in(None);
    if let FrontMsg::AttachFrontend { caps, .. } = &mut attach {
        caps.retain(|c| c != proto::CAP_ITEMS);
    }
    client.send(&attach).await;
    assert!(
        matches!(client.frame().await, HubFrontMsg::Attached { caps, .. } if !caps.iter().any(|c| c == proto::CAP_UNREAD))
    );
    assert!(matches!(client.frame().await, HubFrontMsg::Snapshot { .. }));
    client.send(&FrontMsg::Ping).await;
    assert_eq!(client.frame().await, HubFrontMsg::Pong);
    let code = book
        .devices
        .mint_frontend_code(PrivateChat::of_user(8), "other")
        .unwrap();
    let outsider = book
        .devices
        .join_as(&code, "other", Role::Frontend)
        .unwrap();
    let mut outside = Client::hello(&hub.agent, &outsider.secret).await;
    outside.send(&opt_in(None)).await;
    outside
        .ends_after(HubFrontMsg::Bye {
            reason: Bye::NotOwner,
        })
        .await;
    let mut opt = desktop(&hub, &book.first).await;
    assert!(matches!(opt.frame().await, HubFrontMsg::Unread { topics, .. } if topics.is_empty()));
    book.devices.revoke(&book.first_id).unwrap();
    opt.ends_after(HubFrontMsg::Bye {
        reason: Bye::Revoked,
    })
    .await;
    // A second record of the same owner can resume at the exact fleet head.
    let mut other = Client::hello(&hub.agent, &book.second).await;
    other.send(&opt_in(Some(current(&hub).await))).await;
    negotiated(other.frame().await);
    assert!(
        matches!(other.frame().await, HubFrontMsg::Unread { .. }),
        "no replay events or snapshot"
    );
    drop(stop_hub(hub).await);
}

#[tokio::test]
async fn telegram_delivery_negotiated_separately_and_replayed_over_ws() {
    let book = book("delivery-loopback");
    let mut hub = slots_hub(&book.devices, "delivery-loopback").await;
    let attach = |since| FrontMsg::AttachFrontend {
        since,
        caps: vec!["fleet".into(), "telegram_delivery".into()],
        client: Default::default(),
    };
    let negotiated = |frame| {
        let HubFrontMsg::Attached { caps, .. } = frame else {
            panic!("expected attached")
        };
        assert!(caps.iter().any(|c| c == "telegram_delivery"));
        assert!(!proto::supports_unread(&caps));
    };
    let mut desk = Client::hello(&hub.agent, &book.first).await;
    desk.send(&attach(None)).await;
    negotiated(desk.frame().await);
    assert!(matches!(desk.frame().await, HubFrontMsg::Snapshot { .. }));
    let wire = |frame: HubFrontMsg| {
        serde_json::from_slice::<serde_json::Value>(&proto::encode(&frame)).unwrap()
    };
    let initial = wire(desk.frame().await);
    assert_eq!(initial["type"], "telegram_delivery");
    assert_eq!(initial["destinations"], serde_json::json!([]));
    hub.fake.flood.store(true, Ordering::SeqCst);
    let first = work("delivery-loopback");
    hub.hooks
        .as_ref()
        .unwrap()
        .send(first.post(HookEvent::SessionStart {
            source: Some("startup".into()),
            claude_pid: Some(4321),
            parent_claude_pid: None,
        }))
        .await
        .unwrap();
    let paused = loop {
        let msg = wire(desk.frame().await);
        if msg["type"] == "telegram_delivery" && msg["destinations"][0]["state"] == "telegram" {
            break msg;
        }
    };
    assert!(paused["revision"].as_u64() > initial["revision"].as_u64());
    assert_eq!(paused["destinations"].as_array().unwrap().len(), 1);
    let row = &paused["destinations"][0];
    assert!((590_000..=600_000).contains(&row["remaining_ms"].as_u64().unwrap()));
    assert_eq!(row["key"].as_str().unwrap().len(), 24);
    let cursor = current(&hub).await;
    assert_eq!(paused["epoch"], cursor.epoch);
    drop(desk);
    let (ws, _cert, listener) = ws_listen(hub.front.clone()).await;
    hub.tasks.push(listener);
    let mut phone = WsClient::hello(&ws, &book.second).await;
    phone.send(&attach(Some(cursor))).await;
    negotiated(phone.frame().await);
    let replay = wire(phone.frame().await);
    assert_eq!(replay["type"], "telegram_delivery");
    let resumed = &replay["destinations"][0];
    assert_eq!(resumed["key"], row["key"]);
    assert!(resumed["remaining_ms"].as_u64().unwrap() < row["remaining_ms"].as_u64().unwrap());
    drop(phone);
    drop(stop_hub(hub).await);
}
