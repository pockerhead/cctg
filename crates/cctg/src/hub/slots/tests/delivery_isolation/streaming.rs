use super::*;
use crate::wire::StreamItem;

fn visible(b: &Bench, at: Place) -> Vec<String> {
    b.calls()
        .into_iter()
        .filter(|op| op.posts() == Some(at))
        .filter_map(|op| match op {
            Op::Stream { text, .. } | Op::Send { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn consecutive_legacy_stops_keep_their_own_end_while_the_primary_is_behind() {
    for late in [false, true] {
        let dir = TempDir::new("stream-consecutive");
        let mut b = Bench::new(&dir, private_owner());
        let mut agent = connect_typing(&mut b.slots, 1);
        b.slots.conns.get_mut(&1).unwrap().reads = true;
        b.slots.options.status_every = Some(Duration::from_secs(60));
        b.slots.options.hold_answer = Duration::from_secs(300);
        b.slots.pump_streams();
        let mut lines = Vec::new();
        for (start, name, answer) in [(0, "first", "one"), (2, "second", "two")] {
            if !late {
                b.slots.on_hook(&stop(A, Some(answer)));
            }
            lines.push(note(start + 1, name));
            lines.push(StreamLine {
                end: start + 2,
                items: vec![StreamItem::TurnEnd],
            });
            assert_eq!(read(&mut b.slots, &mut agent), start);
            b.slots
                .on_agent(stream_chunk(A, start, lines[lines.len() - 2..].to_vec()));
            if late {
                b.slots.on_hook(&stop(A, Some(answer)));
            }
            b.settle().await;
        }
        let expected = ["first", "one", "second", "two"];
        assert_eq!(visible(&b, private_700()), ["first"]);
        for place in [group_topic(), b_200()] {
            assert_eq!(visible(&b, place), expected, "before catch-up, late={late}");
        }
        b.transport.release.notify_one();
        b.settle().await;
        for _ in 0..6 {
            if confirmed(&b.slots, private_700()) == Some(4) {
                break;
            }
            let at = read(&mut b.slots, &mut agent);
            b.slots.on_agent(stream_chunk(
                A,
                at,
                lines.iter().filter(|l| l.end > at).cloned().collect(),
            ));
            b.settle().await;
        }
        for place in [private_700(), group_topic(), b_200()] {
            assert_eq!(confirmed(&b.slots, place), Some(4));
            assert_eq!(visible(&b, place), expected, "after catch-up, late={late}");
        }
        assert!(b.slots.streams[A].held.is_empty());
        assert!(b.slots.streams[A].ends_unclaimed.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn pending_call_payload_is_shared_across_readers_barriers_and_registry_snapshots() {
    let dir = TempDir::new("stream-call-snapshots");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    let calls = (0..stream::MAX_CALLS)
        .map(|i| StreamItem::Call {
            id: format!("tool-{i}"),
            line: "x".repeat(1024),
        })
        .collect();
    b.slots.on_agent(stream_chunk(
        A,
        0,
        vec![
            note(1, "initial"),
            StreamLine {
                end: 2,
                items: calls,
            },
        ],
    ));
    b.settle().await;
    let live = &b.slots.streams[A];
    let ptr = live.calls[0].line.as_ptr();
    let saved = b.slots.registry.sessions[A]
        .stream
        .as_ref()
        .unwrap()
        .clone();
    for c in &saved.mirrors {
        assert_eq!(c.offset, Some(2));
        assert_eq!(c.calls.len(), stream::MAX_CALLS);
        assert_eq!(ptr, c.calls[0].line.as_ptr());
        assert_eq!(
            ptr,
            b.slots.stream_views[A].tracks[&c.place].calls[0]
                .line
                .as_ptr()
        );
    }
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(
        ptr,
        b.slots.registry.sessions[A].stream.as_ref().unwrap().calls[0]
            .line
            .as_ptr()
    );
    assert_eq!(read(&mut b.slots, &mut agent), 2);
    b.slots.on_agent(stream_chunk(
        A,
        2,
        vec![StreamLine {
            end: 3,
            items: vec![StreamItem::Result {
                id: "tool-1".into(),
                error: Some("failed".into()),
            }],
        }],
    ));
    let updated = b.slots.registry.sessions[A].stream.as_ref().unwrap();
    assert!(updated.calls[1].done);
    assert_eq!(updated.calls[1].error.as_deref(), Some("failed"));
    assert!(
        !saved.mirrors[0].calls[1].done,
        "older snapshots are immutable"
    );
    assert_eq!(ptr, updated.calls[0].line.as_ptr());
}

fn confirmed(slots: &Slots, at: Place) -> Option<u64> {
    let stream = slots.registry.sessions[A].stream.as_ref().unwrap();
    if stream.primary == Some(at) {
        return stream.offset;
    }
    stream.mirrors.iter().find(|c| c.place == at)?.offset
}

fn read(slots: &mut Slots, agent: &mut mpsc::Receiver<HubMsg>) -> u64 {
    slots.pump_streams();
    let Ok(HubMsg::TranscriptRead {
        session_id,
        from: Some(at),
        ..
    }) = agent.try_recv()
    else {
        panic!("expected one read")
    };
    assert_eq!(session_id, A);
    slots.pump_streams();
    assert!(agent.try_recv().is_err(), "parallel transcript reads");
    at
}

fn note(end: u64, text: &str) -> StreamLine {
    StreamLine {
        end,
        items: vec![StreamItem::Note { text: text.into() }],
    }
}

#[tokio::test]
async fn growing_forum_turn_drains_a_full_codex_read_without_replaying_edits() {
    use crate::hub::{answers::Store, flood::BotKey};
    let dir = TempDir::new("growing-forum-turn");
    let mut b = Bench::new(&dir, private_owner());
    b.slots.registry.slots[0]
        .views
        .retain(|v| v.chat == Chat::GROUP);
    b.slots.options.status_every = Some(STATUS_EVERY);
    b.slots.options.status_forum_only = true;
    b.slots.options.stream_retry = Duration::ZERO;
    let pool = b
        .slots
        .stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    let lines: Vec<_> = (1..=42)
        .map(|i| note(i, &format!("line {i:02} {}", "x".repeat(72))))
        .collect();
    let mut reads = Vec::new();
    for _ in 0..6 {
        let from = read(&mut b.slots, &mut agent);
        reads.push(from);
        b.slots.on_agent(stream_chunk(
            A,
            from,
            lines.iter().filter(|l| l.end > from).cloned().collect(),
        ));
        b.settle_for(Duration::from_millis(100)).await;
        if confirmed(&b.slots, group_topic()) == Some(42) {
            break;
        }
    }
    let writes: Vec<_> = b
        .calls()
        .into_iter()
        .filter_map(|op| match op {
            Op::Stream { text, into, .. } => Some((text, into)),
            _ => None,
        })
        .collect();
    let lengths: Vec<_> = writes.iter().map(|(text, _)| text.len()).collect();
    assert_eq!(
        confirmed(&b.slots, group_topic()),
        Some(42),
        "reads={reads:?}, writes={lengths:?}, pool peak={:?}",
        pool.peak()
    );
    assert_eq!(writes.iter().filter(|(_, into)| into.is_none()).count(), 1);
    assert_eq!(
        lengths.len(),
        2,
        "one post and one cumulative edit: {lengths:?}"
    );
    let last = &writes.last().unwrap().0;
    for i in 1..=42 {
        assert_eq!(last.matches(&format!("line {i:02} ")).count(), 1);
    }
    let worker = b.slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn partial_forum_read_keeps_the_accepted_edit_and_its_calls() {
    use crate::hub::{
        answers::{Store, pool::Lane},
        flood::BotKey,
    };
    let dir = TempDir::new("partial-forum-edit");
    let mut slots = asked_slots(&dir);
    slots.options.status_every = Some(STATUS_EVERY);
    slots.options.status_forum_only = true;
    let mut calls = capture_dispatch(&mut slots);
    let pool = slots.stop_admission(Store::open(dir.path(), BotKey(1)).unwrap());
    slots.on_agent(stream_chunk(A, 0, vec![note(1, "start")]));
    let opened = accept_streams(&mut slots, &all_work(&mut calls));
    assert_eq!(opened.len(), 1);
    let held = pool
        .charge(Lane::Background(Chat::GROUP), (1 << 20) - 20000)
        .unwrap();
    let mut edit = note(2, "continued");
    edit.items.push(StreamItem::Call {
        id: "tool".into(),
        line: "checking".into(),
    });
    let large = note(3, &"z".repeat(4096));
    mock_stream_read(&mut slots);
    slots.on_agent(stream_chunk(A, 1, vec![edit, large.clone()]));
    let accepted = accept_streams(&mut slots, &all_work(&mut calls));
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].into, Some(opened[0].id));
    assert_eq!(stream_offset(&slots), Some(2));
    assert_eq!(
        slots.registry.sessions[A]
            .stream
            .as_ref()
            .unwrap()
            .calls
            .len(),
        1
    );
    drop(held);
    tokio::time::advance(slots.options.stream_retry).await;
    let (tx, mut agent) = mpsc::channel(8);
    slots.conns.get_mut(&1).unwrap().to_agent = tx;
    assert_eq!(read(&mut slots, &mut agent), 2);
    slots.on_agent(stream_chunk(A, 2, vec![large]));
    let retry = accept_streams(&mut slots, &all_work(&mut calls));
    assert!(!retry.is_empty());
    assert!(retry.iter().all(|op| !op.text.contains("continued")));
    assert_eq!(stream_offset(&slots), Some(3));
    let worker = slots.stops.take().unwrap().worker;
    worker.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn lagging_primary_catches_up_without_repeating_a_receipt_or_claiming_another_stop() {
    let dir = TempDir::new("stream-catch-up");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    b.slots.options.status_every = Some(Duration::from_secs(60));
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    let stream = b
        .slots
        .registry
        .sessions
        .get_mut(A)
        .unwrap()
        .stream
        .as_mut()
        .unwrap();
    for place in [group_topic(), b_200()] {
        stream::receipt_at(stream, MessageKey::new(place.chat, 802), place);
    }
    let channel = |end, thread_id| StreamLine {
        end,
        items: vec![StreamItem::Channel {
            private: false,
            thread_id,
            message_id: 802,
            prompt_id: None,
        }],
    };
    let lines = vec![
        channel(2, None),
        channel(3, Some(200)),
        note(4, "second"),
        StreamLine {
            end: 5,
            items: vec![StreamItem::TurnEnd],
        },
    ];
    let mut all = vec![note(1, "first")];
    all.extend(lines.clone());
    b.slots.on_agent(stream_chunk(A, 0, all));
    b.settle().await;
    assert_eq!(confirmed(&b.slots, private_700()), Some(0));
    for place in [group_topic(), b_200()] {
        assert_eq!(confirmed(&b.slots, place), Some(5));
    }
    assert_eq!(b.slots.streams[A].ends_unclaimed.len(), 1);
    assert_eq!(
        b.slots
            .streams
            .get_mut(A)
            .unwrap()
            .claim_end(Instant::now()),
        Some(5)
    );
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(confirmed(&b.slots, private_700()), Some(1));
    // Round-robin can choose a healthy poll first, but not indefinitely.
    let mut positions = Vec::new();
    for _ in 0..3 {
        let at = read(&mut b.slots, &mut agent);
        positions.push(at);
        if at == 1 {
            b.slots.on_agent(stream_chunk(A, at, lines.clone()));
            break;
        }
        assert_eq!(at, 5);
        b.slots.on_agent(stream_chunk(A, at, vec![]));
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    assert_eq!(positions.last(), Some(&1));
    b.settle().await;
    assert_eq!(confirmed(&b.slots, private_700()), Some(5));
    assert!(b.slots.streams[A].ends_unclaimed.is_empty());
    let reactions: Vec<_> = b
        .calls()
        .into_iter()
        .filter_map(|op| match op {
            Op::React {
                chat,
                message_id: 802,
                emoji,
            } if emoji == stream::WORKING => Some(chat),
            _ => None,
        })
        .collect();
    assert_eq!(reactions, [group_b()]);
    let calls = b.calls();
    for place in [private_700(), group_topic(), b_200()] {
        assert_eq!(calls.iter().filter(|op| matches!(op, Op::Stream { chat, text, .. } if *chat == place.chat && text.contains("second"))).count(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn mirror_growth_waits_for_the_actual_write_and_rewinds_just_that_view() {
    let dir = TempDir::new("stream-mirror-write");
    let (mut slots, mut work) = shared_streaming(&dir, private_brief(), false);
    next_line(&mut slots, 0, 10, finished_call("one", "one"));
    let initial = group_turn(&all_work(&mut work));
    next_line(&mut slots, 10, 20, finished_call("two", "two"));
    assert!(group_turn(&all_work(&mut work)).is_empty());
    assert_eq!(stream_offset(&slots), Some(20));
    assert_eq!(confirmed(&slots, group_topic()), Some(0));
    group_took(&mut slots, initial[0].0, &initial[0].1, 880);
    let owed = group_turn(&all_work(&mut work));
    assert_eq!(confirmed(&slots, group_topic()), Some(10));
    assert_eq!(owed.len(), 1);
    slots.on_done(Done::Twin {
        id: None,
        place: None,
        turn: Some((group_topic(), owed[0].0)),
        delivery: bad_gateway(),
    });
    let (tx, mut agent) = mpsc::channel(8);
    slots.conns.get_mut(&1).unwrap().to_agent = tx;
    slots.streams.get_mut(A).unwrap().next_read = Some(Instant::now() + Duration::from_secs(3600));
    slots.pump_streams();
    assert!(agent.try_recv().is_err());
    tokio::time::advance(slots.options.stream_retry).await;
    assert_eq!(read(&mut slots, &mut agent), 10);
    slots.on_agent(stream_chunk(
        A,
        10,
        vec![StreamLine {
            end: 20,
            items: finished_call("two", "two"),
        }],
    ));
    let retry = group_turn(&all_work(&mut work));
    assert_eq!(retry.len(), 1);
    assert_eq!(stream_text(&retry[0].1), ("two ✓", None));
    group_took(&mut slots, retry[0].0, &retry[0].1, 881);
    assert_eq!(confirmed(&slots, group_topic()), Some(20));
    assert_eq!(stream_offset(&slots), Some(20));
}

#[tokio::test(start_paused = true)]
async fn a_republished_topic_cannot_consume_a_previous_request_or_its_pending_call() {
    let dir = TempDir::new("stream-subscription");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
    Bench::published(&mut b.slots.registry, SlotId(0), b_200());
    b.slots.pump_streams();
    assert!(agent.try_recv().is_err());
    b.slots.on_agent(stream_chunk(
        A,
        0,
        vec![
            note(1, "before"),
            StreamLine {
                end: 2,
                items: vec![StreamItem::Call {
                    id: "past".into(),
                    line: "old tool".into(),
                }],
            },
        ],
    ));
    b.settle().await;
    assert_eq!(confirmed(&b.slots, b_200()), Some(2));
    assert_eq!(read(&mut b.slots, &mut agent), 2);
    b.slots.on_agent(stream_chunk(
        A,
        2,
        vec![
            StreamLine {
                end: 3,
                items: vec![StreamItem::Result {
                    id: "past".into(),
                    error: None,
                }],
            },
            note(4, "after"),
        ],
    ));
    b.settle().await;
    b.transport.release.notify_one();
    b.settle().await;
    let sent: Vec<_> = b
        .calls()
        .into_iter()
        .filter_map(|op| match op {
            Op::Stream { chat, text, .. } if chat == group_b() => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(sent, ["after"]);
    assert_eq!(confirmed(&b.slots, b_200()), Some(4));
    assert!(
        b.calls().iter().any(
            |op| matches!(op,Op::Stream{chat:Chat::GROUP,text,..} if text.contains("old tool"))
        )
    );
}

#[tokio::test(start_paused = true)]
async fn restart_uses_each_confirmed_prefix_and_only_its_pending_calls() {
    let dir = TempDir::new("stream-restart");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    b.slots.on_agent(stream_chunk(
        A,
        0,
        vec![
            note(1, "posted"),
            StreamLine {
                end: 2,
                items: vec![StreamItem::Call {
                    id: "waiting".into(),
                    line: "tool".into(),
                }],
            },
        ],
    ));
    b.settle().await;
    let snapshot = serde_json::to_vec(&b.slots.registry.sessions[A].stream).unwrap();
    b.transport.release.notify_one();
    b.settle().await;
    b.slots.registry.sessions.get_mut(A).unwrap().stream =
        serde_json::from_slice(&snapshot).unwrap();
    b.slots.streams.clear();
    b.slots.stream_views.clear();
    b.slots.mirror_turns.clear();
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    assert_eq!(
        b.slots.stream_views[A].asked.as_ref().unwrap().places,
        [private_700()]
    );
    assert!(b.slots.streams[A].calls.is_empty());
    b.slots
        .on_agent(stream_chunk(A, 0, vec![note(1, "posted")]));
    assert_eq!(read(&mut b.slots, &mut agent), 2);
    assert_eq!(
        b.slots.stream_views[A].asked.as_ref().unwrap().places,
        [group_topic(), b_200()]
    );
    b.slots.on_agent(stream_chunk(
        A,
        2,
        vec![StreamLine {
            end: 3,
            items: vec![StreamItem::Result {
                id: "waiting".into(),
                error: None,
            }],
        }],
    ));
    b.settle().await;
    for place in [group_topic(), b_200()] {
        assert_eq!(confirmed(&b.slots, place), Some(3));
        let texts: Vec<_> = b
            .calls()
            .into_iter()
            .filter_map(|op| match op {
                Op::Stream { chat, text, .. } if chat == place.chat => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["posted", "tool ✓"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_waiting_mirror_retains_only_one_call_set_and_replays_the_remaining_lines() {
    let dir = TempDir::new("stream-bounded-mirror");
    let mut b = Bench::new(&dir, group_b());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    let mut lines = vec![note(1, "start")];
    for i in 0..8 {
        lines.push(StreamLine {
            end: 2 + i,
            items: vec![StreamItem::Call {
                id: format!("tool-{i}"),
                line: "x".repeat(8192),
            }],
        });
    }
    b.slots.on_agent(stream_chunk(A, 0, lines.clone()));
    b.settle().await;
    // Both mirrors paused at their first nonempty call snapshot. Only
    // the forum that acknowledged its write can resume from that byte.
    assert_eq!(confirmed(&b.slots, group_topic()), Some(2));
    assert_eq!(read(&mut b.slots, &mut agent), 2);
    assert_eq!(
        b.slots.stream_views[A].asked.as_ref().unwrap().places,
        [group_topic()]
    );
    b.slots.on_agent(stream_chunk(A, 2, lines[2..].to_vec()));
    let track = &b.slots.stream_views[A].tracks[&b_200()];
    assert_eq!(track.at, Some(2));
    assert_eq!(track.calls.len(), 1);
    assert!(!track.ready());
    assert_eq!(confirmed(&b.slots, b_200()), Some(0));
    assert_eq!(confirmed(&b.slots, group_topic()), Some(9));
    assert_eq!(confirmed(&b.slots, private_700()), Some(9));
    b.transport.release.notify_one();
    b.settle().await;
    assert_eq!(confirmed(&b.slots, b_200()), Some(2));
    for _ in 0..3 {
        let at = read(&mut b.slots, &mut agent);
        b.slots.on_agent(stream_chunk(
            A,
            at,
            lines.iter().filter(|l| l.end > at).cloned().collect(),
        ));
        if at == 2 {
            break;
        }
    }
    assert_eq!(confirmed(&b.slots, b_200()), Some(9));
    assert_eq!(b.slots.stream_views[A].tracks[&b_200()].calls.len(), 8);
    assert_eq!(visible(&b, b_200()), ["start"]);
}

#[tokio::test(start_paused = true)]
async fn legacy_stop_does_not_follow_a_republished_view_during_the_read() {
    let dir = TempDir::new("stream-stop-publication");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    b.slots.conns.get_mut(&1).unwrap().reads = true;
    assert_eq!(read(&mut b.slots, &mut agent), 0);
    b.slots.on_hook(&stop(A, Some("previous")));
    b.slots.unshare_slot(SlotId(0), GroupChat::of(B_ID));
    Bench::published(&mut b.slots.registry, SlotId(0), b_200());
    b.slots.pump_streams();
    b.slots
        .on_agent(stream_chunk(A, 0, turn_lines("before", 1, 2)));
    b.settle().await;
    b.transport.release.notify_one();
    b.settle().await;
    for at in [private_700(), group_topic()] {
        assert_eq!(visible(&b, at), ["> before", "previous"]);
    }
    assert!(
        visible(&b, b_200())
            .iter()
            .all(|text| !text.contains("previous"))
    );
}
