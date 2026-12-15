use super::*;
use crate::attachments::{AttachmentFailureKind, AttachmentOutcome, DOWNLOAD_TIMEOUT_MS};
use crate::proto::{
    AttachmentEntry, AttachmentFailure, AttachmentKind, MAX_FRONT_FILE, TelegramFileState,
};
use crate::protocol_fleet::SlotPhase;
use sha2::{Digest, Sha256};

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn slot_view(session: Option<&str>) -> SlotView {
    SlotView {
        slot: 2,
        host: "box".into(),
        folder: "w".into(),
        ordinal: 1,
        current_session: session.map(str::to_owned),
        state: SlotPhase::Alive,
        domain: None,
    }
}

fn root_snapshot(core: &mut Core, id: &str, epoch: u64, seq: u64) {
    frame(
        core,
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: Cursor { epoch, seq },
                slots: vec![slot_view(Some(id))],
                sessions: vec![session(id)],
                interactions: vec![],
            },
            devices: vec![],
        },
    );
}

fn online_attachments() -> (Core, FakeTransport) {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["attachments".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    root_snapshot(&mut core, ID, 3, 7);
    wire.drain();
    (core, wire)
}

fn entry(id: &str, name: &str, size: u64, data: &[u8]) -> AttachmentEntry {
    AttachmentEntry {
        id: id.into(),
        index: 0,
        group: None,
        name: name.into(),
        size,
        caption: Some("report /home/secret".into()),
        kind: AttachmentKind::Document,
        sha256: sha(data),
        available: true,
        remaining_ms: 600_000,
        telegram: TelegramFileState::Confirmed,
    }
}

fn watch(core: &mut Core, wire: &FakeTransport, session: &str) -> u64 {
    core.command(
        Command::WatchAttachments {
            session: session.into(),
        },
        0,
        1,
    );
    let sent = frames(wire);
    let [FrontMsg::WatchAttachments { req, session: got }] = sent.as_slice() else {
        panic!("watch frame expected: {sent:?}");
    };
    assert_eq!(got, session);
    *req
}

fn push_entries(core: &mut Core, req: u64, revision: u64, seq: u64, entries: Vec<AttachmentEntry>) {
    frame(
        core,
        HubFrontMsg::Attachments {
            req,
            cursor: Cursor { epoch: 3, seq },
            revision,
            session: ID.into(),
            entries,
        },
    );
}

fn start_download(core: &mut Core, wire: &FakeTransport, id: &str, offset: u64) -> u64 {
    core.command(
        Command::DownloadAttachment {
            session: ID.into(),
            id: id.into(),
        },
        0,
        1,
    );
    let sent = frames(wire);
    let [
        FrontMsg::ReadAttachment {
            req,
            offset: got_offset,
            watch_req,
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("read frame expected: {sent:?}");
    };
    assert_eq!(*got_offset, offset);
    assert!(*watch_req > 0);
    *req
}

#[test]
fn an_old_hub_has_no_attachment_requests() {
    let (mut core, wire) = client(MemStore::with_saved(saved(tcp())));
    core.on_link(LinkEvent::Up, 0);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["items".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    root_snapshot(&mut core, ID, 3, 7);
    wire.drain();
    core.command(Command::WatchAttachments { session: ID.into() }, 0, 1);
    assert!(!core.attachments_capable());
    assert!(core.attachment_views().is_empty());
    assert!(frames(&wire).is_empty());
}

#[test]
fn watch_applies_only_matching_revision_session_root_and_cursor() {
    let (mut core, wire) = online_attachments();
    assert!(core.attachments_capable());
    let req = watch(&mut core, &wire, ID);
    assert_eq!(core.selected_attachment_session(), Some(ID));
    let body = b"hello";
    let good = entry("id1", "report.md", 5, body);
    push_entries(&mut core, req, 1, 7, vec![good.clone()]);
    assert_eq!(core.attachment_views().len(), 1);
    assert_eq!(core.attachment_views()[0].name, "report.md");
    assert_eq!(
        core.attachment_views()[0].caption.as_deref(),
        Some("report [скрыто]")
    );
    // Same or older revision is ignored.
    push_entries(&mut core, req, 1, 7, vec![entry("id2", "x.md", 5, body)]);
    assert_eq!(core.attachment_views()[0].id, "id1");
    // Another session or request does not apply.
    frame(
        &mut core,
        HubFrontMsg::Attachments {
            req,
            cursor: Cursor { epoch: 3, seq: 7 },
            revision: 2,
            session: "bbbbbbbb-0000-4000-8000-000000000002".into(),
            entries: vec![],
        },
    );
    frame(
        &mut core,
        HubFrontMsg::Attachments {
            req: req + 99,
            cursor: Cursor { epoch: 3, seq: 7 },
            revision: 2,
            session: ID.into(),
            entries: vec![],
        },
    );
    assert_eq!(core.attachment_views().len(), 1);
    // A replacement without the id leaves a fixed unavailable marker with
    // no stale metadata.
    push_entries(&mut core, req, 2, 7, vec![]);
    assert!(core.attachment_views().is_empty());
    assert_eq!(core.missing_attachments(), ["id1"]);
    // Wrong epoch is ignored; a future cursor is held until the fleet
    // reaches it.
    frame(
        &mut core,
        HubFrontMsg::Attachments {
            req,
            cursor: Cursor { epoch: 2, seq: 7 },
            revision: 3,
            session: ID.into(),
            entries: vec![entry("id3", "a.md", 5, body)],
        },
    );
    assert!(core.attachment_views().is_empty());
    push_entries(&mut core, req, 3, 9, vec![entry("id3", "a.md", 5, body)]);
    assert!(
        core.attachment_views().is_empty(),
        "held ahead of the fleet"
    );
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 8,
            event: Event::SlotUpsert(slot_view(Some(ID))),
        },
    );
    assert!(core.attachment_views().is_empty());
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 9,
            event: Event::SlotUpsert(slot_view(Some(ID))),
        },
    );
    assert_eq!(core.attachment_views().len(), 1);
    assert_eq!(core.attachment_views()[0].id, "id3");
}

#[test]
fn download_checks_blocks_hashes_cancels_and_timeouts() {
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    let body = b"hello";
    push_entries(
        &mut core,
        req,
        1,
        7,
        vec![entry("id1", "report.md", 5, body)],
    );
    let req1 = start_download(&mut core, &wire, "id1", 0);
    let progress = core.attachment_progress().expect("download active");
    assert_eq!((progress.id.as_str(), progress.received), ("id1", 0));
    frame(
        &mut core,
        proto::attachment_chunk_frame(req1, ID, "id1", 0, b"hel"),
    );
    let sent = frames(&wire);
    let [
        FrontMsg::ReadAttachment {
            req: req2,
            offset: 3,
            ..
        },
    ] = sent.as_slice()
    else {
        panic!("next read expected: {sent:?}");
    };
    assert_ne!(*req2, req1);
    // A stale block is ignored, not appended.
    frame(
        &mut core,
        proto::attachment_chunk_frame(req1, ID, "id1", 0, b"hel"),
    );
    assert_eq!(core.attachment_progress().unwrap().received, 3);
    // Wrong offset of the current request fails the download.
    frame(
        &mut core,
        proto::attachment_chunk_frame(*req2, ID, "id1", 4, b"lo"),
    );
    assert!(matches!(
        core.take_attachment_result("id1"),
        Some(AttachmentOutcome::Failed {
            why: AttachmentFailureKind::Invalid,
            ..
        })
    ));
    assert!(core.take_attachment_result("id1").is_none());

    // A good download yields the exact bytes once.
    let req = start_download(&mut core, &wire, "id1", 0);
    frame(
        &mut core,
        proto::attachment_chunk_frame(req, ID, "id1", 0, b"he"),
    );
    let sent = frames(&wire);
    let [FrontMsg::ReadAttachment { req: req2, .. }] = sent.as_slice() else {
        panic!("next read expected");
    };
    frame(
        &mut core,
        proto::attachment_chunk_frame(*req2, ID, "id1", 2, b"llo"),
    );
    assert_eq!(
        core.take_attachment_result("id1"),
        Some(AttachmentOutcome::Ready {
            id: "id1".into(),
            name: "report.md".into(),
            bytes: b"hello".to_vec()
        })
    );

    // Hash mismatch is reported, not delivered.
    let req2 = req_watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req2,
        4,
        7,
        vec![entry("id2", "bad.md", 5, b"world")],
    );
    let req = start_download(&mut core, &wire, "id2", 0);
    frame(&mut core, format_chunk(req, "id2", 0, b"hello"));
    assert!(matches!(
        core.take_attachment_result("id2"),
        Some(AttachmentOutcome::Failed {
            why: AttachmentFailureKind::HashMismatch,
            ..
        })
    ));

    // Cancellation drops the pending buffer and ignores late blocks.
    let req = start_download(&mut core, &wire, "id2", 0);
    core.command(Command::CancelAttachmentDownload, 0, 1);
    let _ = core.take_attachment_result("id2");
    assert!(core.attachment_progress().is_none());
    frame(&mut core, format_chunk(req, "id2", 0, b"hello"));
    assert!(core.take_attachment_result("id2").is_none());

    // A slow block times out at the deadline.
    let _ = start_download(&mut core, &wire, "id2", 0);
    assert!(core.next_wake().is_some());
    let mut t = 0;
    while t < DOWNLOAD_TIMEOUT_MS {
        t += 50;
        frame_at(&mut core, HubFrontMsg::Pong, t);
        core.on_tick(t, 0);
    }
    assert!(matches!(
        core.take_attachment_result("id2"),
        Some(AttachmentOutcome::Failed {
            why: AttachmentFailureKind::Timeout,
            ..
        })
    ));

    // Hub failure with the current request fails the download.
    let req = start_download(&mut core, &wire, "id2", 0);
    frame(
        &mut core,
        HubFrontMsg::AttachmentFailed {
            req,
            why: AttachmentFailure::Busy,
        },
    );
    assert!(matches!(
        core.take_attachment_result("id2"),
        Some(AttachmentOutcome::Failed {
            why: AttachmentFailureKind::Busy,
            ..
        })
    ));
    let _ = req;
}

fn req_watch(core: &mut Core, wire: &FakeTransport, session: &str) -> u64 {
    watch(core, wire, session)
}

fn format_chunk(req: u64, id: &str, offset: u64, data: &[u8]) -> HubFrontMsg {
    proto::attachment_chunk_frame(req, ID, id, offset, data)
}

#[test]
fn resync_down_and_root_changes_clear_private_data_and_resume_the_list() {
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req,
        1,
        7,
        vec![entry("id1", "a.md", 5, b"hello")],
    );
    let _ = start_download(&mut core, &wire, "id1", 0);
    assert_eq!(core.attachment_views().len(), 1);
    // Resync clears entries, downloads and buffers; snapshot resumes watch.
    frame(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Overflow,
        },
    );
    assert!(core.attachment_views().is_empty());
    assert!(core.attachment_progress().is_none());
    wire.drain();
    root_snapshot(&mut core, ID, 3, 10);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::WatchAttachments { session, .. }] if session == ID
    ));
    // Down keeps the selection but clears private data; attached resumes it.
    let req = watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req,
        1,
        10,
        vec![entry("id1", "a.md", 5, b"hello")],
    );
    core.on_link(LinkEvent::Down { why: Down::Closed }, 1);
    assert!(core.attachment_views().is_empty());
    assert_eq!(core.selected_attachment_session(), Some(ID));
    core.command(Command::Reconnect, 2, 0);
    core.on_link(LinkEvent::Up, 2);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["attachments".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    assert!(
        frames(&wire).iter().any(
            |frame| matches!(frame, FrontMsg::WatchAttachments { session, .. } if session == ID)
        )
    );
    // A root change clears the selection and cards.
    root_snapshot(&mut core, ID, 3, 11);
    let _ = frames(&wire);
    let req = watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req,
        1,
        11,
        vec![entry("id1", "a.md", 5, b"hello")],
    );
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 12,
            event: Event::SlotUpsert(slot_view(None)),
        },
    );
    assert!(core.attachment_views().is_empty());
    assert_eq!(core.selected_attachment_session(), None);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::UnwatchAttachments { .. }]
    ));
    // Account forget clears everything.
    root_snapshot(&mut core, ID, 3, 12);
    let _ = watch(&mut core, &wire, ID);
    core.command(Command::Forget, 0, 1);
    assert_eq!(core.selected_attachment_session(), None);
}

#[test]
fn names_and_captions_are_sanitized_again_and_bad_entries_dropped() {
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    let good = entry("id1", "..\\evil<svg>.html", 5, b"hello");
    let bad_sha = AttachmentEntry {
        sha256: "zz".into(),
        ..entry("badsha", "x.md", 5, b"hello")
    };
    let too_big = AttachmentEntry {
        size: MAX_FRONT_FILE + 1,
        ..entry("big", "big.md", 5, b"hello")
    };
    let gone = AttachmentEntry {
        available: false,
        ..entry("gone", "gone.md", 5, b"hello")
    };
    push_entries(&mut core, req, 1, 7, vec![good, bad_sha, too_big, gone]);
    assert_eq!(core.attachment_views().len(), 1);
    assert_eq!(core.attachment_views()[0].name, "evil_svg_.bin");
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req,
        1,
        7,
        vec![entry("md", "notes.md", 5, b"hello")],
    );
    assert_eq!(core.attachment_views()[0].name, "notes.md");
    assert_eq!(crate::attachments::safe_name("COM¹.txt"), "_COM¹.txt");
    assert_eq!(crate::attachments::safe_name("lpt0.md"), "_lpt0.md");
}

#[test]
fn unwatch_uses_the_active_watch_id_and_clears_the_selection_while_down() {
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    let _ = frames(&wire);
    core.command(Command::UnwatchAttachments, 0, 1);
    assert_eq!(core.selected_attachment_session(), None);
    assert!(
        matches!(
            frames(&wire).as_slice(),
            [FrontMsg::UnwatchAttachments { req: got }] if *got == req
        ),
        "the hub only drops the subscription of the watch it got"
    );
    // A root change unwatch uses the active watch id too.
    let req = watch(&mut core, &wire, ID);
    let _ = frames(&wire);
    frame(
        &mut core,
        HubFrontMsg::Event {
            seq: 8,
            event: Event::SlotUpsert(slot_view(None)),
        },
    );
    assert!(
        matches!(
            frames(&wire).as_slice(),
            [FrontMsg::UnwatchAttachments { req: got }] if *got == req
        ),
        "a departed root cancels its own watch"
    );
    // While the link is down, an explicit unwatch still forgets the
    // selection so a later attach does not resume the old watch.
    root_snapshot(&mut core, ID, 3, 9);
    let _ = frames(&wire);
    let _ = watch(&mut core, &wire, ID);
    let _ = frames(&wire);
    core.on_link(LinkEvent::Down { why: Down::Closed }, 1);
    assert_eq!(core.selected_attachment_session(), Some(ID));
    core.command(Command::UnwatchAttachments, 2, 0);
    assert_eq!(core.selected_attachment_session(), None);
    assert!(frames(&wire).is_empty());
    core.command(Command::Reconnect, 3, 0);
    core.on_link(LinkEvent::Up, 3);
    frame(
        &mut core,
        HubFrontMsg::Attached {
            caps: vec!["attachments".into()],
            frontend_id: "0123abcd".into(),
            display_name: "Tester".into(),
        },
    );
    assert!(!frames(&wire).iter().any(|frame| matches!(
        frame,
        FrontMsg::WatchAttachments { .. } | FrontMsg::UnwatchAttachments { .. }
    )));
}

#[test]
fn selecting_a_non_root_clears_the_old_list_and_cancels_its_watch() {
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req,
        1,
        7,
        vec![entry("id1", "a.md", 5, b"hello")],
    );
    assert_eq!(core.attachment_views().len(), 1);
    let _ = frames(&wire);
    core.command(
        Command::WatchAttachments {
            session: "cccccccc-0000-4000-8000-000000000003".into(),
        },
        0,
        1,
    );
    assert!(core.attachment_views().is_empty());
    assert_eq!(core.selected_attachment_session(), None);
    assert!(matches!(
        frames(&wire).as_slice(),
        [FrontMsg::UnwatchAttachments { req: old }] if *old == req
    ));
}

#[test]
fn finished_results_evict_oldest_by_total_bytes_and_count() {
    use crate::attachments::{AttachmentOutcome, push_bounded};
    use crate::proto::MAX_FRONT_FILE;

    let half = (MAX_FRONT_FILE as usize) / 2 + 1;
    let ready = |id: &str, size: usize| AttachmentOutcome::Ready {
        id: id.into(),
        name: format!("{id}.md"),
        bytes: vec![0u8; size],
    };
    let mut results = Vec::new();
    push_bounded(&mut results, ready("a", half));
    push_bounded(
        &mut results,
        AttachmentOutcome::Failed {
            id: "f".into(),
            why: AttachmentFailureKind::Unavailable,
        },
    );
    push_bounded(&mut results, ready("b", half));
    // The incoming result plus the failed one fit; the old Ready went.
    assert_eq!(results.len(), 2);
    assert!(matches!(&results[0], AttachmentOutcome::Failed { id, .. } if id == "f"));
    assert!(matches!(&results[1], AttachmentOutcome::Ready { id, .. } if id == "b"));
    let max = crate::proto::MAX_FRONT_FILE as usize;
    assert!(
        results
            .iter()
            .map(|result| match result {
                AttachmentOutcome::Ready { bytes, .. } => bytes.len(),
                AttachmentOutcome::Failed { .. } => 0,
            })
            .sum::<usize>()
            <= max
    );
    // The count cap still holds for small and failed results.
    let mut many = Vec::new();
    for n in 0..40 {
        push_bounded(
            &mut many,
            AttachmentOutcome::Failed {
                id: format!("{n}"),
                why: AttachmentFailureKind::Busy,
            },
        );
    }
    assert_eq!(many.len(), 32);
    assert!(matches!(&many[0], AttachmentOutcome::Failed { id, .. } if id == "8"));
}

#[test]
fn a_block_before_the_deadline_extends_the_download_timeout() {
    let (mut core, wire) = online_attachments();
    let req = watch(&mut core, &wire, ID);
    push_entries(
        &mut core,
        req,
        1,
        7,
        vec![entry("id1", "report.md", 5, b"hello")],
    );
    let first = start_download(&mut core, &wire, "id1", 0);
    frame_at(&mut core, format_chunk(first, "id1", 0, b"he"), 20_000);
    assert_eq!(core.attachment_progress().map(|p| p.received), Some(2));
    let sent = frames(&wire);
    let [FrontMsg::ReadAttachment { req: next, .. }] = sent.as_slice() else {
        panic!("next read expected: {sent:?}");
    };
    // Keep the link alive so only the download deadline is under test.
    let tick = |core: &mut Core, t: u64| {
        frame_at(core, HubFrontMsg::Pong, t);
        core.on_tick(t, 0);
    };
    for t in (20_050..=40_000).step_by(50) {
        tick(&mut core, t);
    }
    // Past the original deadline, but within 30 s of the block: still alive.
    assert!(core.attachment_progress().is_some());
    frame_at(&mut core, format_chunk(*next, "id1", 2, b"llo"), 40_000);
    assert_eq!(
        core.take_attachment_result("id1"),
        Some(AttachmentOutcome::Ready {
            id: "id1".into(),
            name: "report.md".into(),
            bytes: b"hello".to_vec()
        })
    );
    // Without a block the extended deadline still expires.
    let _ = start_download(&mut core, &wire, "id1", 0);
    let mut t = 40_000;
    for _ in 0..620 {
        t += 50;
        tick(&mut core, t);
    }
    assert!(matches!(
        core.take_attachment_result("id1"),
        Some(AttachmentOutcome::Failed {
            why: AttachmentFailureKind::Timeout,
            ..
        })
    ));
}
