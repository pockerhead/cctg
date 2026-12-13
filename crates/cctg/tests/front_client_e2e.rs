//! The shipping client core against the real hub (TASK-112 A1, TASK-126):
//! `files` and `unread` are negotiated by the actual hello/attached exchange,
//! not by a hand-written `attached` frame. Before the fix the client never
//! declared `files`, the hub's two-way handshake never answered with it,
//! and `files_capable()` was false on every real connection.

use std::time::Duration;

use cctg_client_core::test_support::MemStore;
use cctg_client_core::{Client, ClientConfig, LinkEvent, Phase, Saved, Target, TcpTarget};
use cctg_client_net::NetTransport;

mod common;
#[path = "common/front.rs"]
mod front;
use front::*;

#[tokio::test]
async fn the_real_exchange_negotiates_the_files_capability() {
    let book = book("client-files-cap");
    // Exercise the real capability set, including opt-in services backed by Slots.
    let hub = slots_hub(&book.devices, "client-files-cap").await;
    let (_legacy, _, cursor) = front::Client::attached(&hub.agent, &book.second).await;
    let saved = Saved::from_redeemed(
        Target::Tcp(TcpTarget {
            agent: hub.addr.to_string(),
            hook: hub.addr.to_string(),
            pin: Some(hub.pin.to_string()),
        }),
        book.first_id.clone(),
        book.first.expose().to_owned(),
        "Desk".into(),
    )
    .unwrap();
    let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let transport = NetTransport::new(move |event| {
        let _ = events.send(event);
    })
    .unwrap();
    let mut client = Client::new(
        transport,
        MemStore::with_saved(saved),
        ClientConfig::default(),
        "e2e",
        "test".into(),
        1,
        0,
    );
    let mut now = 0;
    let attached = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let event: LinkEvent = incoming.recv().await.expect("the link lives");
            now += 1;
            client.on_link(event, now);
            if matches!(client.phase(), Phase::Attached { .. }) {
                break;
            }
        }
    })
    .await;
    assert!(attached.is_ok(), "attached in time: {:?}", client.phase());
    assert!(
        client.files_capable(),
        "the hub answered the client's own declaration with `files`"
    );
    assert!(client.interrupt_capable());
    assert!(client.unread().supported());
    // The production client's own opt-in must also reach the private actor
    // stream. An empty fleet still has an explicit initial replacement.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !client.unread().synced() {
            now += 1;
            client.on_link(incoming.recv().await.expect("the link lives"), now);
        }
    })
    .await
    .expect("an unread replacement paired with fleet");
    assert_eq!(client.fleet().cursor(), Some(cursor));

    // No fleet changes and no zero-link transition. The client must still
    // receive and accept the same revision again on the replacement link.
    client.command(cctg_client_core::Command::Reconnect, now, 0);
    assert!(!client.unread().synced());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !client.unread().synced() {
            let event = incoming.recv().await.expect("the replacement link lives");
            if let LinkEvent::Frame(bytes) = &event {
                assert!(!matches!(
                    cctg_client_core::proto::decode_hub(bytes),
                    Ok(cctg_client_core::proto::HubFrontMsg::Snapshot { .. })
                ));
            }
            now += 1;
            client.on_link(event, now);
        }
    })
    .await
    .expect("a private replacement even on an empty replay");
    assert_eq!(client.fleet().cursor(), Some(cursor));
}
