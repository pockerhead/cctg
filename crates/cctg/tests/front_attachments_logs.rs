//! TASK-128 log and snapshot hygiene: an agent's file name, caption, body
//! and SHA-256 never reach the hub logs, a fleet snapshot or `Debug`; the
//! positive control events prove the subscriber captured the flow.
//! Its own test binary with a global subscriber, like `files_e2e.rs`.

use std::io;
use std::sync::{Arc, Mutex};

use cctg::hub::slots::Control;
use cctg::wire::{AgentMsg, FileOutcome, HubMsg};
use cctg_front::proto::{self, FrontMsg, HubFrontMsg};

mod common;
#[path = "common/front.rs"]
mod front;
use front::*;

const SESSION: &str = "aaaa0000-0000-4000-8000-000000000129";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut out) = self.0.lock() {
            out.extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn sha_hex(bytes: &[u8]) -> String {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn stop_hub(mut hub: Hub) {
    hub._control.take().unwrap().send(Control::Stop).unwrap();
    tokio::time::timeout(WAIT, hub.tasks.remove(1))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_metadata_never_reaches_logs_snapshots_or_debug() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("first subscriber");

    let pid = std::process::id();
    let name_marker = format!("secret-file-{pid}.md");
    let caption_marker = format!("caption-marker-{pid}");
    let path_marker = format!("C:\\Users\\private-{pid}\\hidden");
    let body_marker = format!("body-marker-{pid}");
    let body = format!("# Report\n\n{body_marker}\n").into_bytes();
    let digest = sha_hex(&body);

    let book = book("attachments-logs");
    let hub = slots_hub(&book.devices, "attachments-logs").await;
    let mut front = Client::hello(&hub.agent, &book.first).await;
    front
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
    assert!(matches!(front.frame().await, HubFrontMsg::Attached { .. }));
    assert!(matches!(front.frame().await, HubFrontMsg::Snapshot { .. }));
    let mut agent = live_session(&hub, &book, &mut front, SESSION).await;
    front
        .send(&FrontMsg::WatchAttachments {
            req: 11,
            session: SESSION.into(),
        })
        .await;
    // The initial empty replacement.
    loop {
        match front.frame().await {
            HubFrontMsg::Attachments {
                req: 11,
                session,
                entries,
                ..
            } if session == SESSION && entries.is_empty() => break,
            HubFrontMsg::Event { .. }
            | HubFrontMsg::Ping
            | HubFrontMsg::Unread { .. }
            | HubFrontMsg::Devices { .. }
            | HubFrontMsg::Attachments { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    let caption = format!("{caption_marker} {path_marker}");
    cctg::wire::write_msg(
        agent.stream.get_mut(),
        &AgentMsg::FileOffer {
            transfer_id: 1,
            name: name_marker.clone(),
            size: body.len() as u64,
            caption: Some(caption),
            parts: Vec::new(),
            report: true,
        },
    )
    .await
    .unwrap();
    loop {
        match agent.hub_frame().await {
            Some(HubMsg::FileAnswer {
                transfer_id: 1,
                outcome: FileOutcome::Accepted,
                ..
            }) => break,
            Some(_) => {}
            None => panic!("agent link ended"),
        }
    }
    for chunk in cctg::files::chunks(1, &body) {
        cctg::wire::write_msg(agent.stream.get_mut(), &AgentMsg::FileChunk(chunk))
            .await
            .unwrap();
    }
    let entry = loop {
        match front.frame().await {
            HubFrontMsg::Attachments {
                req: 11,
                session,
                entries,
                ..
            } if session == SESSION && entries.len() == 1 => break entries[0].clone(),
            HubFrontMsg::Event { .. }
            | HubFrontMsg::Ping
            | HubFrontMsg::Unread { .. }
            | HubFrontMsg::Devices { .. }
            | HubFrontMsg::Attachments { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    };
    assert_eq!(entry.name, name_marker);
    assert_eq!(entry.sha256, digest);
    // `Debug` of the public entry carries no name, caption or hash.
    let debug = format!("{entry:?}");
    for forbidden in [
        &name_marker,
        &caption_marker,
        &path_marker,
        &body_marker,
        &digest,
    ] {
        assert!(
            !debug.contains(forbidden),
            "Debug leaked {forbidden}: {debug}"
        );
    }
    // A fresh snapshot after the file exists carries no file metadata.
    let mut late = Client::hello(&hub.agent, &book.second).await;
    late.send(&FrontMsg::AttachFrontend {
        since: None,
        caps: vec![proto::CAP_FLEET.into(), proto::CAP_ATTACHMENTS.into()],
        client: Default::default(),
    })
    .await;
    assert!(matches!(late.frame().await, HubFrontMsg::Attached { .. }));
    let snapshot = late.frame().await;
    let wire = String::from_utf8(proto::encode(&snapshot)).unwrap();
    for forbidden in [
        &name_marker,
        &caption_marker,
        &path_marker,
        &body_marker,
        &digest,
    ] {
        assert!(
            !wire.contains(forbidden),
            "snapshot leaked {forbidden}: {wire}"
        );
    }
    // Positive control events from the real flow.
    let logs = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(logs.contains("frontend attached"), "{logs}");
    assert!(logs.contains("agent bound to its session"), "{logs}");
    assert!(logs.contains("file offered by an agent"), "{logs}");
    assert!(
        logs.contains("file from the session queued for its topic"),
        "{logs}"
    );
    for forbidden in [
        &name_marker,
        &caption_marker,
        &path_marker,
        &body_marker,
        &digest,
        book.agent.expose(),
        book.first.expose(),
        book.second.expose(),
    ] {
        assert!(
            !logs.contains(forbidden),
            "logs leaked {forbidden}:\n{logs}"
        );
    }
    drop((front, late, agent));
    stop_hub(hub).await;
}
