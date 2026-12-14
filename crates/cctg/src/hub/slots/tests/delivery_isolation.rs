//! TASK-127: drive Slots by hand, but keep its real dispatch_loop, per-chat
//! schedulers and completion channel. Never infer delivery from hand_off.

use super::*;
use tokio::sync::Notify;

mod accepted;
mod interactions;
mod streaming;

struct DispatchProbe {
    fake: Fake,
    hold: Chat,
    release: Notify,
    entered: AtomicBool,
    pause: bool,
}

impl Transport for DispatchProbe {
    async fn execute(&self, op: &Op) -> Delivery {
        // Record even the request that hasn't received an answer. Don't
        // hold the fake's mutex while waiting for the test to answer it.
        if op.chat() == Some(self.hold) && !self.entered.swap(true, Ordering::SeqCst) {
            self.fake.ops.lock().unwrap().push(op.clone());
            if self.pause {
                return Err(ApiError::RetryAfter(Duration::from_secs(33_264)));
            }
            self.release.notified().await;
            return self.fake.answer(op).await;
        }
        self.fake.execute(op).await
    }
}

struct Bench {
    slots: Slots,
    transport: Arc<DispatchProbe>,
    posted: Vec<(Place, i64)>,
}

impl Bench {
    fn new(dir: &TempDir, hold: Chat) -> Self {
        Self::with_pause(dir, hold, false)
    }
    fn with_pause(dir: &TempDir, hold: Chat, pause: bool) -> Self {
        let transport = Arc::new(DispatchProbe {
            fake: Fake {
                stream_ids: true,
                ..Fake::default()
            },
            hold,
            pause,
            release: Notify::new(),
            entered: AtomicBool::new(false),
        });
        let outbox = Outbox::per_chat(transport.clone(), FAST.into(), FAST.into());
        let store = RegistryStore::open(dir.path()).unwrap();
        let options = Options {
            owners: private_only_options().owners,
            ..stream_options()
        };
        let mut slots = Slots::new(Registry::default(), store, outbox, options);
        slots.on_hook(&start_with(A, 10, "synthetic", "startup"));
        slots.on_hook(&start(B, 11));
        let registry = &mut slots.registry;
        registry.join_group(GroupChat::of(B_ID), None, true, true);
        for place in [private_700(), group_topic(), b_200()] {
            Self::published(registry, SlotId(0), place);
        }
        // Same folder, second ordinal, never published.
        registry.topic_created(SlotId(1), private_owner(), 701, "b", None);
        assert_eq!(registry.place(SlotId(0)), Some(private_700()));
        assert_eq!(registry.mirrors(SlotId(0)), [group_topic(), b_200()]);
        assert_eq!(
            registry.place(SlotId(1)),
            Some(Place::topic(private_owner(), 701))
        );
        assert!(registry.mirrors(SlotId(1)).is_empty());
        Self {
            slots,
            transport,
            posted: Vec::new(),
        }
    }

    fn published(registry: &mut Registry, slot: SlotId, place: Place) {
        if !place.chat.is_private() {
            registry.share(slot, place.chat, "already shared".into());
        }
        registry.topic_created(slot, place.chat, place.thread.unwrap(), "ready", None);
        registry.slots[slot.0]
            .view_mut(place.chat)
            .unwrap()
            .pending_separator = None;
    }

    fn calls(&self) -> Vec<Op> {
        self.transport.fake.ops.lock().unwrap().clone()
    }

    fn sends(&self, text: &str) -> Vec<Place> {
        self.calls()
            .iter()
            .filter_map(|op| match op {
                Op::Send { text: got, .. } if got == text => op.posts(),
                _ => None,
            })
            .collect()
    }

    // No periodic pump in this harness. Advance past scheduler debounce on
    // paused time and feed back every actual completion, including edits.
    async fn settle(&mut self) {
        self.settle_for(Duration::from_secs(5)).await;
    }

    async fn settle_for(&mut self, quiet: Duration) {
        let mut rx = self.slots.done_rx.take().unwrap();
        while let Ok(done) = tokio::time::timeout(quiet, rx.recv()).await {
            let done = done.expect("dispatch stopped");
            match event_of(&done) {
                Done::Posted {
                    place,
                    message_id: Some(id),
                    ..
                } => self.posted.push((*place, *id)),
                Done::Twin {
                    place: Some(place),
                    delivery: Some(Ok(Outcome::Sent(message))),
                    ..
                } => {
                    self.posted.push((*place, message.message_id));
                }
                _ => {}
            }
            self.slots.on_done(done);
        }
        self.slots.done_rx = Some(rx);
    }
}

#[tokio::test]
async fn large_charged_command_is_exact_or_explicitly_refused_before_delivery() {
    use crate::hub::{
        answers::pool::Lane,
        handoff::{Sink, channel},
    };
    use crate::reads::PIECE;
    let dir = TempDir::new("charged-transcript");
    let mut b = Bench::new(&dir, private_owner());
    let mut reader = connect_reader(&mut b.slots, 8, A);
    let outbox = Outbox::per_chat(b.transport.clone(), FAST.into(), FAST.into());
    let pool = outbox.pool.clone();
    for (parts, busy) in [(4, false), (9, false), (4, true), (4, false)] {
        let held = busy.then(|| {
            pool.charge(Lane::Background(Chat::GROUP), 640 << 10)
                .unwrap()
        });
        let (tx, rx) = channel(pool.clone());
        let (asks, mut requests) = mpsc::channel(1);
        let worker = tokio::spawn(commands::serve_queued(
            rx,
            outbox.clone(),
            Arc::new(commands::Asks(asks, None)),
            None,
        ));
        let Control::Message(command) = say(Some(100), 1, Some("/full")) else {
            panic!()
        };
        tx.send(command).unwrap();
        drop(tx);
        b.slots.on_transcript_ask(requests.recv().await.unwrap());
        let Ok(HubMsg::SessionRead {
            read_id,
            ask: SessionAsk::Render { .. },
            ..
        }) = reader.try_recv()
        else {
            panic!("expected render")
        };
        for i in 0..parts {
            b.slots.on_session_answer(
                8,
                read_id,
                SessionAnswer::Text {
                    text: char::from(b'a' + i).to_string().repeat(PIECE),
                    more: i + 1 < parts,
                },
            );
        }
        worker.await.unwrap();
        drop(held);
        let ops = std::mem::take(&mut *b.transport.fake.ops.lock().unwrap());
        assert_eq!(ops.len(), 1, "no partial output");
        assert_eq!(ops[0].posts(), Some(group_topic()));
        match &ops[0] {
            Op::SendDocument { document, .. } if !busy && parts == 4 => {
                assert_eq!(document.bytes.len(), 4 * PIECE);
                for (i, chunk) in document.bytes.chunks(PIECE).enumerate() {
                    assert!(chunk.iter().all(|c| *c == b'a' + i as u8));
                }
            }
            Op::Send { text, .. } if busy => {
                assert!(text.contains("очеред"), "not a source size error")
            }
            Op::Send { text, .. } if parts == 9 => assert!(text.contains("слишком большой")),
            _ => panic!("unexpected delivery"),
        }
        assert!(b.slots.reads.is_empty());
        assert_eq!(pool.usage(), (0, 0));
    }
}

// The dedicated blocking Store writer prevents paused-time auto-advance.
#[tokio::test]
async fn shared_high_water_includes_actor_barriers_workers_and_undrained_done() {
    use crate::hub::{
        answers::{
            Store,
            pool::{Lane, SHARED_BYTES},
        },
        flood::BotKey,
        handoff::{Sink, channel},
    };
    let dir = TempDir::new("delivery-shared");
    let mut b = Bench::new(&dir, private_owner());
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let (commands, requests) = channel(pool.clone());
    let (roster, inputs) = channel(pool.clone());
    let Control::Message(mut command) = say(Some(100), 1, Some("/brief")) else {
        panic!()
    };
    command.chat = group_b();
    commands.send(command).unwrap();
    roster
        .send(roster::Input::Join(PrivateChat::of_user(7)))
        .unwrap();
    let staging = pool.charge(Lane::Admission, 32 << 10).unwrap();
    assert_eq!(pool.usage().0, 3);
    let place = Place::topic(private_owner(), 701);
    assert!(
        b.slots
            .send_as(true, vec![message_op(place, "first".into())])
    );
    b.settle_for(Duration::from_millis(150)).await;
    b.slots.dispatch.barrier(place, Some(0));
    for i in 0..MAX_QUEUED_MESSAGES {
        if !b
            .slots
            .send_as(true, vec![message_op(place, format!("queued {i}"))])
        {
            break;
        }
    }
    let held = pool.usage();
    assert!(held.0 > 100 && held.0 < MAX_QUEUED_MESSAGES);
    assert_eq!(b.slots.queued_for(Some(place.chat)), held.0 - 3);
    assert!(
        b.slots
            .send_as(true, vec![message_op(group_topic(), "healthy".into())])
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(b.sends("healthy"), [group_topic()]);
    assert_eq!(pool.usage().0, held.0 + 1, "Done is not yet consumed");
    b.settle_for(Duration::from_millis(150)).await;
    assert_eq!(held, pool.usage());
    let _agent = connect_typing(&mut b.slots, 1);
    b.slots.on_agent(permission(1, "abcde", "test"));
    b.slots.send_prompts();
    b.settle_for(Duration::from_millis(150)).await;
    assert!(b.calls().iter().any(|op| op.posts() == Some(group_topic())
        && matches!(
            op,
            Op::Send {
                permission: true,
                ..
            }
        )));
    let peak = pool.peak();
    assert!(peak.0 < MAX_QUEUED_MESSAGES && peak.1 <= SHARED_BYTES);
    b.slots.dispatch.cancel(place.chat, Some(place));
    b.settle_for(Duration::from_millis(150)).await;
    assert_eq!(
        b.slots.queued_for(Some(place.chat)),
        1,
        "only HTTP still held"
    );
    b.slots.dispatch.barrier(place, None);
    drop((requests, inputs, staging));
    b.transport.release.notify_one();
    b.settle_for(Duration::from_millis(150)).await;
    assert_eq!(pool.usage(), (0, 0));
    assert!(
        !b.calls()
            .iter()
            .any(|op| matches!(op,Op::Send{text,..} if text.starts_with("queued ")))
    );
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn private_reaction_backlog_does_not_suppress_forum_reactions() {
    let dir = TempDir::new("delivery-reactions");
    let mut b = Bench::new(&dir, private_owner());
    for id in 1..=MAX_REACTIONS as i64 + 1 {
        b.slots.react(MessageKey::new(private_owner(), id), "👀");
    }
    b.settle().await;
    assert!(matches!(b.calls().as_slice(), [Op::React { chat, .. }] if *chat == private_owner()));
    for emoji in ["👀", "✍"] {
        b.slots.react(MessageKey::new(Chat::GROUP, 902), emoji);
        b.settle().await;
    }
    let got: Vec<_> = b
        .calls()
        .into_iter()
        .filter_map(|op| match op {
            Op::React {
                chat: Chat::GROUP,
                message_id: 902,
                emoji,
            } => Some(emoji),
            _ => None,
        })
        .collect();
    assert_eq!(got, ["👀", "✍"]);
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(b.calls().len(), MAX_REACTIONS + 2);
    assert!(b.slots.reactions.is_empty());
}

#[tokio::test(start_paused = true)]
async fn pending_links_do_not_starve_a_different_forum() {
    use crate::hub::mirror::MAX_SENDS;
    let dir = TempDir::new("delivery-links");
    let mut b = Bench::new(&dir, group_b());
    b.slots.on_hook(&stop(A, Some("first")));
    b.settle().await;
    assert_eq!(b.sends("first").len(), 3);
    assert_eq!(b.posted.len(), 2);
    for n in 1..MAX_SENDS {
        assert!(
            b.slots
                .mirror
                .send(10_000 + n as u64, b_200(), false, false)
                .is_some()
        );
    }
    assert!(b.slots.mirror.send(9_000, b_200(), false, false).is_none());
    b.slots.on_hook(&stop(A, Some("next")));
    b.settle().await;
    let attempts = b.sends("next");
    assert!(attempts.contains(&private_700()));
    assert!(
        attempts.contains(&group_topic()),
        "healthy mirror lost at link cap"
    );
    assert_eq!(b.posted.len(), 4);
    b.slots.mirror.forget_topic(b_200());
    assert_eq!(b.slots.mirror.waiting(), 0);
    assert!(b.slots.mirror.send(9_000, b_200(), false, false).is_some());
}

#[tokio::test(start_paused = true)]
async fn unshare_cancels_waiting_copies_even_after_republication() {
    let dir = TempDir::new("delivery-unshare");
    let mut b = Bench::new(&dir, group_b());
    b.slots.on_hook(&stop(A, Some("in flight")));
    b.settle().await;
    b.slots.on_hook(&stop(A, Some("cancelled")));
    b.settle().await;
    assert_eq!(b.slots.twin_posts_in(group_b()), 2);
    b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
    b.settle().await;
    // The executing request is still in flight; queued work releases its
    // own credit without waiting for that HTTP response.
    assert_eq!(b.slots.twin_posts_in(group_b()), 1);
    assert_eq!(b.slots.mirror.waiting(), 0);
    Bench::published(&mut b.slots.registry, SlotId(0), b_200());
    b.slots.on_hook(&stop(A, Some("fresh")));
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(b.sends("cancelled").len(), 2);
    assert!(!b.sends("cancelled").contains(&b_200()));
    assert_eq!(b.sends("fresh").len(), 3);
    assert_eq!(b.slots.twin_posts_in(group_b()), 0);
    assert_eq!(b.slots.mirror.waiting(), 0);
}

#[tokio::test(start_paused = true)]
async fn unshare_during_a_long_pause_cancels_the_retry_even_if_the_topic_returns() {
    let dir = TempDir::new("delivery-paused-unshare");
    let mut b = Bench::with_pause(&dir, group_b(), true);
    b.slots.on_hook(&stop(A, Some("before")));
    b.settle().await;
    assert_eq!(b.sends("before").len(), 3);
    assert_eq!(b.posted.len(), 2);
    b.slots.on_hook(&stop(A, Some("queued")));
    b.settle().await;
    b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
    b.settle().await;
    Bench::published(&mut b.slots.registry, SlotId(0), b_200());
    b.slots.on_hook(&stop(A, Some("after")));
    b.settle().await;
    assert_eq!(
        b.calls()
            .iter()
            .filter(|op| op.chat() == Some(group_b()))
            .count(),
        1
    );
    tokio::time::advance(Duration::from_secs(33_264)).await;
    b.settle().await;
    for (text, count) in [("before", 3), ("queued", 2), ("after", 3)] {
        let sends = b.sends(text);
        assert_eq!(sends.len(), count);
        assert!(sends.contains(&private_700()) && sends.contains(&group_topic()));
        assert_eq!(sends.contains(&b_200()), count == 3);
    }
    assert!(b.posted.iter().any(|(place, _)| *place == b_200()));
}

/// Fill through normal admission, not by writing the counters. The only
/// physical request so far is B's first private post.
async fn full_private(dir: &TempDir) -> Bench {
    let mut b = Bench::new(dir, private_owner());
    for i in 0..MAX_QUEUED_MESSAGES {
        b.slots.on_hook(&stop(B, Some(&format!("control {i}"))));
    }
    b.settle().await;
    assert_eq!(
        b.slots.queued_for(Some(private_owner())),
        MAX_QUEUED_MESSAGES
    );
    assert_eq!(b.calls().len(), 1);
    assert_eq!(b.sends("control 0"), [Place::topic(private_owner(), 701)]);
    assert!(b.posted.is_empty());
    b
}

#[tokio::test(start_paused = true)]
async fn a_full_private_queue_still_allows_interactive_forum_prompts() {
    let dir = TempDir::new("delivery-full");
    let mut b = full_private(&dir).await;
    let _agent = connect_typing(&mut b.slots, 1);
    b.slots.on_agent(permission(1, "abcde", "test"));
    b.slots.send_prompts();
    b.settle().await;
    for place in [group_topic(), b_200()] {
        assert!(b.calls().iter().any(|op| op.posts() == Some(place)
            && matches!(
                op,
                Op::Send {
                    permission: true,
                    reply_markup: Some(_),
                    ..
                }
            )));
        assert!(b.posted.iter().any(|&(p, _)| p == place));
    }
    assert_eq!(b.calls().len(), 3);
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(b.slots.queued_for(Some(private_owner())), 0);
    let controls: Vec<_> = b
        .calls()
        .into_iter()
        .filter_map(|op| match op {
            Op::Send {
                text,
                permission: false,
                ..
            } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(
        controls,
        (0..MAX_QUEUED_MESSAGES)
            .map(|i| format!("control {i}"))
            .collect::<Vec<_>>()
    );
}

async fn status_refresh(hold: Chat) {
    let dir = TempDir::new("delivery-status");
    let mut b = Bench::new(&dir, hold);
    let _agent = connect_typing(&mut b.slots, 1);
    b.slots.options.status_every = Some(Duration::from_secs(1));
    b.slots.pump_status();
    b.settle().await;
    let first = b
        .calls()
        .into_iter()
        .find_map(|op| match op {
            Op::Send {
                chat: Chat::GROUP,
                text,
                reply_markup: Some(_),
                permission: false,
                thread_id: Some(100),
                ..
            } => Some(text),
            _ => None,
        })
        .expect("first forum status");
    let &(_, id) = b.posted.iter().find(|(p, _)| *p == group_topic()).unwrap();
    assert!(b.transport.entered.load(Ordering::SeqCst));
    b.slots
        .on_hook(&hook(A, HookEvent::UserPromptSubmit { prompt_id: None }));
    let next = b.slots.status_view(SlotId(0), A, Instant::now()).0;
    assert_ne!(first, next);
    b.slots.pump_status();
    b.settle().await;
    assert!(b.calls().iter().any(|op| matches!(op,
        Op::Edit { chat: Chat::GROUP, message_id, text, .. } if *message_id == id && text == &next)),
        "the delivered forum status must refresh before release");
    let held = if hold == private_owner() {
        private_700()
    } else {
        b_200()
    };
    for p in [private_700(), group_topic(), b_200()] {
        b.slots.sync_mirror_status(SlotId(0));
        let status = b.slots.registry.slots[0].view_mut(p.chat).unwrap().status;
        assert_eq!(status.is_some(), p != held);
        if let Some(status) = status {
            assert!(
                b.calls()
                    .iter()
                    .any(|op| matches!(op, Op::Edit {chat, message_id, text, ..}
                if *chat == p.chat && *message_id == status.message_id && *text == next))
            );
        }
    }
    b.transport.release.notify_one();
    b.settle().await;
    b.slots.pump_status();
    b.settle().await;
    let late = b.slots.registry.slots[0]
        .view_mut(hold)
        .unwrap()
        .status
        .unwrap();
    assert!(
        b.calls()
            .iter()
            .any(|op| matches!(op, Op::Edit {chat, message_id, text, ..}
        if *chat == held.chat && *message_id == late.message_id && *text == next))
    );
    for p in [private_700(), group_topic(), b_200()] {
        assert_eq!(
            b.calls().iter().filter(|op| op.posts() == Some(p)).count(),
            1
        );
        assert_eq!(b.slots.bottoms[&p].posting, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn late_status_and_separator_cannot_confirm_a_republished_view() {
    for separator in [false, true] {
        let dir = TempDir::new("delivery-late-status");
        let mut b = Bench::new(&dir, group_b());
        let slot = SlotId(0);
        if separator {
            b.slots.registry.slots[0]
                .view_mut(group_b())
                .unwrap()
                .pending_separator = Some("same".into());
            let job = b.slots.registry.separator_job(slot, group_b()).unwrap();
            let op = topic_op(&job);
            b.slots.hand_off(Work::Topic(job), op);
        } else {
            b.slots.options.status_every = Some(Duration::from_secs(1));
            b.slots.pump_status();
        }
        b.settle().await;
        assert!(b.transport.entered.load(Ordering::SeqCst));
        b.slots.unshare_slot(slot, GroupChat::of(B_ID));
        Bench::published(&mut b.slots.registry, slot, b_200());
        b.slots.registry.slots[0]
            .view_mut(group_b())
            .unwrap()
            .pending_separator = Some("same".into());
        b.transport.release.notify_one();
        b.settle().await;
        let v = b.slots.registry.slots[0].view_mut(group_b()).unwrap();
        assert_eq!(v.pending_separator.as_deref(), Some("same"));
        assert!(v.status.is_none());
        assert!(b.slots.status_at(slot, b_200()).is_none());
        if !separator {
            let id = b.posted.iter().find(|(p, _)| *p == b_200()).unwrap().1;
            assert!(b.calls().iter().any(|op| matches!(op, Op::Delete { chat, message_id } if *chat == group_b() && *message_id == id)));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn first_private_status_unanswered_does_not_hold_forum_revisions() {
    status_refresh(private_owner()).await;
}

#[tokio::test(start_paused = true)]
async fn first_status_and_refresh_reach_the_main_forum_while_another_forum_waits() {
    status_refresh(group_b()).await;
}

/// A read is answered only if the actor asks for it. The same source can
/// run with a held primary or a held mirror; no synthetic read completions
/// past a barrier. One initial rolling send, or a separator before any read.
#[derive(Clone, Copy)]
enum Barrier {
    Rolling,
    Separator,
    Waiting,
}

async fn stream_progress(held: Place, barrier: Barrier) {
    use crate::wire::StreamItem;
    let dir = TempDir::new("delivery-stream");
    let mut b = Bench::new(&dir, held.chat);
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    let mut lines = Vec::new();
    match barrier {
        Barrier::Rolling => {
            b.slots.options.status_every = Some(Duration::from_secs(60));
            for (end, text) in [(1, "opening"), (2, "continuation")] {
                lines.push(StreamLine {
                    end,
                    items: vec![StreamItem::Note { text: text.into() }],
                });
            }
        }
        Barrier::Separator => {
            for place in [private_700(), group_topic(), b_200()] {
                let slot = SlotId(0);
                b.slots.registry.slots[0]
                    .view_mut(place.chat)
                    .unwrap()
                    .pending_separator = Some("separator".into());
                let job = b.slots.registry.separator_job(slot, place.chat).unwrap();
                let op = topic_op(&job);
                b.slots.hand_off(Work::Topic(job), op);
            }
            b.settle().await;
            assert_eq!(b.sends("separator").len(), 3);
            assert!(b.posted.iter().any(|&(p, _)| p == group_topic()));
            lines.extend(turn_lines("after separator", 1, 2));
        }
        Barrier::Waiting => {
            for n in 0..stream::MAX_WAITING + 2 {
                let from = 2 * n as u64;
                lines.extend(turn_lines(&format!("turn {n}"), from + 1, from + 2));
            }
        }
    }
    for _ in 0..=lines.len() {
        b.slots.pump_streams();
        let Ok(HubMsg::TranscriptRead {
            session_id,
            from: Some(from),
            ..
        }) = agent.try_recv()
        else {
            break;
        };
        assert_eq!(session_id, A);
        // Stay within the real agent's page limit. In particular Waiting
        // must cross the cap via several actual read requests.
        let rest: Vec<_> = lines
            .iter()
            .filter(|l| l.end > from)
            .take(crate::tail::MAX_CHUNK_LINES)
            .cloned()
            .collect();
        if rest.is_empty() {
            break;
        }
        let more = rest.last().unwrap().end < lines.last().unwrap().end;
        let mut chunk = stream_chunk(A, from, rest);
        if let AgentEvent::Message {
            msg: AgentMsg::TranscriptChunk { more: flag, .. },
            ..
        } = &mut chunk
        {
            *flag = more;
        }
        b.slots.on_agent(chunk);
        b.settle().await;
    }
    assert!(b.transport.entered.load(Ordering::SeqCst));
    assert_eq!(
        b.calls()
            .iter()
            .filter(|op| op.chat() == Some(held.chat))
            .count(),
        1
    );
    let mut group = Vec::new();
    for op in b.calls() {
        if let Op::Stream {
            chat: Chat::GROUP,
            thread_id,
            text,
            ..
        } = op
        {
            assert_eq!(thread_id, 100);
            group.push(text);
        }
    }
    match barrier {
        Barrier::Rolling => {
            assert_eq!(group.first().map(String::as_str), Some("opening"));
            assert!(
                group.iter().any(|s| s.contains("continuation")),
                "rolling continuation missing"
            );
        }
        Barrier::Separator => assert_eq!(group, ["> after separator"]),
        Barrier::Waiting => {
            let expected: Vec<_> = (0..stream::MAX_WAITING + 2)
                .map(|n| format!("> turn {n}"))
                .collect();
            assert_eq!(group.join("\n").lines().count(), expected.len());
            assert_eq!(group.join("\n"), expected.join("\n"));
        }
    }
    b.transport.release.notify_one();
    b.settle().await;
}

#[tokio::test(start_paused = true)]
async fn stop_wakes_the_ready_cursor_while_private_separator_is_still_out() {
    let dir = TempDir::new("delivery-selector");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    b.slots.options.stream_every = Duration::from_secs(600);
    let slot = SlotId(0);
    b.slots.registry.slots[0]
        .view_mut(private_owner())
        .unwrap()
        .pending_separator = Some("boundary".into());
    let job = b
        .slots
        .registry
        .separator_job(slot, private_owner())
        .unwrap();
    let op = topic_op(&job);
    b.slots.hand_off(Work::Topic(job), op);
    b.settle().await;
    b.slots.pump_streams();
    assert!(matches!(
        agent.try_recv(),
        Ok(HubMsg::TranscriptRead { from: Some(0), .. })
    ));
    b.slots.on_agent(stream_chunk(A, 0, Vec::new()));
    b.slots.pump_streams();
    assert!(agent.try_recv().is_err());
    b.slots.on_hook(&stop(A, Some("final")));
    b.slots.pump_streams();
    assert!(matches!(
        agent.try_recv(),
        Ok(HubMsg::TranscriptRead { from: Some(0), .. })
    ));
    b.slots.pump_streams();
    assert!(agent.try_recv().is_err(), "one read for both forums");
    b.slots
        .on_agent(stream_chunk(A, 0, turn_lines("question", 1, 2)));
    b.settle().await;
    assert_eq!(b.sends("final").len(), 2);
    assert!(!b.sends("final").contains(&private_700()));
    b.transport.release.notify_one();
    b.settle().await;
}

#[tokio::test(start_paused = true)]
async fn private_separator_does_not_block_forum_reads() {
    stream_progress(private_700(), Barrier::Separator).await;
}

#[tokio::test(start_paused = true)]
async fn a_draining_turn_holds_only_its_own_separator_and_following_answer() {
    for held in [private_700(), group_topic(), b_200()] {
        let dir = TempDir::new("delivery-drain");
        let mut b = Bench::new(&dir, held.chat);
        let mut agent = connect_typing(&mut b.slots, 1);
        b.slots.conns.get_mut(&1).unwrap().reads = true;
        b.slots.pump_streams();
        assert!(matches!(
            agent.try_recv(),
            Ok(HubMsg::TranscriptRead { from: Some(0), .. })
        ));
        b.slots
            .on_agent(stream_chunk(A, 0, turn_lines("old", 1, 2)));
        b.settle().await;
        assert_eq!(b.posted.len(), 2);
        b.slots.on_hook(&session_end(A, 10));
        b.slots.on_hook(&start(C, 12));
        assert_eq!(b.slots.current_slot(C), Some(SlotId(0)));
        b.slots.on_hook(&stop(C, Some("next session")));
        for _ in 0..3 {
            b.slots.pump();
            b.settle().await;
        }
        let places = [private_700(), group_topic(), b_200()];
        for p in places {
            assert_eq!(b.sends("next session").contains(&p), p != held);
        }
        b.transport.release.notify_one();
        for _ in 0..3 {
            b.slots.pump();
            b.settle().await;
        }
        for p in places {
            let calls: Vec<_> = b
                .calls()
                .into_iter()
                .filter(|op| op.posts() == Some(p))
                .filter_map(|op| match op {
                    Op::Send { text, .. } | Op::Stream { text, .. } => Some(text),
                    _ => None,
                })
                .collect();
            assert_eq!(
                calls,
                ["> old", "── session cccccccc · new ──", "next session"]
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn private_rolling_does_not_block_forum_reads() {
    stream_progress(private_700(), Barrier::Rolling).await;
}

#[tokio::test(start_paused = true)]
async fn private_waiting_does_not_block_forum_reads() {
    stream_progress(private_700(), Barrier::Waiting).await;
}

#[tokio::test(start_paused = true)]
async fn a_held_secondary_forum_does_not_stop_the_main_forum_stream() {
    for barrier in [Barrier::Rolling, Barrier::Separator, Barrier::Waiting] {
        stream_progress(b_200(), barrier).await;
    }
}

#[tokio::test(start_paused = true)]
async fn parallel_topics_and_an_unshared_second_dm_keep_their_own_addresses() {
    let dir = TempDir::new("delivery-parallel");
    let mut b = Bench::new(&dir, private_owner());
    let parallel = [Place::topic(Chat::GROUP, 101), Place::topic(group_b(), 201)];
    for place in parallel {
        Bench::published(&mut b.slots.registry, SlotId(1), place);
    }
    // Seed one more owner before its session starts. Intentionally reuse
    // the first private thread number in a different physical chat.
    let second = PrivateChat::of_user(8);
    b.slots.options.owners.as_mut().unwrap().first = second;
    b.slots.on_hook(&start(C, 12));
    let control = Place::topic(Chat::Private(second), 700);
    Bench::published(&mut b.slots.registry, SlotId(2), control);
    assert!(b.slots.registry.mirrors(SlotId(2)).is_empty());
    b.slots.on_hook(&stop(A, Some("first")));
    b.settle().await;
    assert!(b.transport.entered.load(Ordering::SeqCst));
    b.slots.on_hook(&stop(B, Some("parallel")));
    b.slots.on_hook(&stop(C, Some("unshared")));
    b.settle().await;
    let attempts = b.sends("parallel");
    assert_eq!(attempts.len(), 2);
    for place in parallel {
        assert!(attempts.contains(&place));
        assert!(b.posted.iter().any(|&(p, _)| p == place));
    }
    assert_eq!(b.sends("unshared"), [control]);
    assert!(b.posted.iter().any(|&(p, _)| p == control));
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(b.sends("unshared"), [control]);
    assert_eq!(
        b.sends("parallel").last(),
        Some(&Place::topic(private_owner(), 701))
    );
    assert_eq!(b.posted.len(), 7);
}

#[tokio::test(start_paused = true)]
async fn only_published_copies_land_while_one_request_is_open() {
    for held in [private_700(), group_topic(), b_200()] {
        let dir = TempDir::new("delivery-open");
        let mut b = Bench::new(&dir, held.chat);
        b.slots.on_hook(&stop(A, Some("shared")));
        b.settle().await;
        assert!(b.transport.entered.load(Ordering::SeqCst));
        let expected = [private_700(), group_topic(), b_200()];
        let attempts = b.sends("shared");
        assert_eq!(attempts.len(), expected.len());
        assert_eq!(b.posted.len(), 2);
        for place in expected {
            assert!(attempts.contains(&place));
            assert_eq!(
                b.posted.iter().any(|&(p, id)| p == place && id != 0),
                place != held
            );
        }
        b.slots.on_hook(&stop(B, Some("private control")));
        b.settle().await;
        assert_eq!(
            b.sends("private control").len(),
            usize::from(!held.chat.is_private())
        );
        b.transport.release.notify_one();
        b.settle().await;
        assert_eq!(
            b.sends("private control"),
            [Place::topic(private_owner(), 701)]
        );
        assert_eq!(b.sends("shared"), attempts);
        assert_eq!(b.posted.len(), 4);
        assert_eq!(b.slots.queued_for(Some(private_owner())), 0);
        assert!(b.slots.twin_posts.values().all(|count| *count == 0));
    }
}

#[tokio::test(start_paused = true)]
async fn skipped_dispatch_numbers_and_a_full_inbox_cannot_mix_completions() {
    let dir = TempDir::new("delivery-explicit-id");
    let mut b = full_private(&dir).await;
    // Make receive-order numbering observably wrong. The private queue is
    // already beyond the scheduler window; this primary does not use it.
    b.slots.handed += 37;
    let place = group_topic();
    b.slots.count_queued(Some(place.chat), 1);
    let seq = b
        .slots
        .hand_off(Work::Answer, message_op(place, "direct".into()))
        .unwrap();
    let mut rx = b.slots.done_rx.take().unwrap();
    let mut seen = Vec::new();
    while let Ok(Some(done)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        match &done {
            Done::Landed {
                seq: id, place: at, ..
            } if *at == place => seen.push(*id),
            Done::Dispatched { seq: id, .. } => seen.push(*id),
            _ => {}
        }
        b.slots.on_done(done);
    }
    assert_eq!(seen, [seq, seq]);
    assert_eq!(b.sends("direct"), [place]);
    assert!(!b.slots.dispatch.finish(seq));
    assert_eq!(b.slots.queued_for(Some(place.chat)), 0);
    assert_eq!(
        b.slots.queued_for(Some(private_owner())),
        MAX_QUEUED_MESSAGES
    );
    b.slots.done_rx = Some(rx);
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(b.slots.queued_for(Some(private_owner())), 0);
}
