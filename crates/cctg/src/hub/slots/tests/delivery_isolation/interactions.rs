use super::*;

#[tokio::test(start_paused = true)]
async fn permission_twins_clear_on_ack_without_private_id() {
    for pause in [false, true] {
        let dir = TempDir::new("delivery-permission");
        let mut b = Bench::with_pause(&dir, private_owner(), pause);
        let mut agent = connect_typing(&mut b.slots, 1);
        b.slots.conns.get_mut(&1).unwrap().acks = true;
        b.slots.on_agent(permission(1, "abcde", "test"));
        b.slots.send_prompts();
        b.settle().await;
        assert_eq!(b.posted.len(), 2);
        let messages = [group_topic(), b_200()]
            .map(|place| b.posted.iter().copied().find(|&(p, _)| p == place).unwrap());
        let [(a, first), (other, second)] = messages;
        b.slots
            .on_control(press_in(a.chat, a.thread.unwrap(), first, "allow:abcde"));
        let HubMsg::PermissionVerdict {
            behavior: Behavior::Allow,
            verdict_id: Some(verdict_id),
            ..
        } = agent.try_recv().unwrap()
        else {
            panic!("expected allow")
        };
        b.slots.on_agent(AgentEvent::Message {
            conn: 1,
            received_at: StdInstant::now(),
            msg: AgentMsg::PermissionAck { verdict_id },
        });
        b.slots.send_prompt_edits();
        b.settle().await;
        b.slots.on_control(press_in(
            other.chat,
            other.thread.unwrap(),
            second,
            "deny:abcde",
        ));
        b.settle().await;
        assert!(agent.try_recv().is_err(), "second verdict");
        assert_eq!(
            b.calls()
                .iter()
                .filter(|op| op.chat() == Some(private_owner()))
                .count(),
            1
        );
        let cleared = messages.map(|(place, id)| b.calls().iter().any(|op| matches!(op,
        Op::Edit { chat, message_id, reply_markup: Some(keys), .. } if *chat == place.chat && *message_id == id && keys == &permissions::no_keyboard())));

        assert_eq!(cleared, [true, true]);
        if pause {
            tokio::time::advance(Duration::from_secs(33_265)).await;
            b.settle().await;
            assert_eq!(
                b.calls()
                    .iter()
                    .filter(|op| op.chat() == Some(private_owner()))
                    .count(),
                1,
                "obsolete keyboard retried"
            );
        } else {
            b.transport.release.notify_one();
            b.settle().await;
            b.slots.send_prompt_edits();
            b.settle().await;
            assert!(b.calls().iter().any(|op| matches!(op, Op::Edit {chat,reply_markup:Some(keys),..} if *chat==private_owner() && keys==&permissions::no_keyboard())));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_confirmed_copy_can_decide() {
    for (pressed, thread, sender, valid) in [
        (950, 100, 7, true),
        (951, 100, 7, false),
        (950, 101, 7, false),
        (950, 100, 8, false),
    ] {
        let dir = TempDir::new("delivery-early");
        let mut b = Bench::new(&dir, private_owner());
        b.slots.options.allowlist = [7].into_iter().collect();
        let mut agent = connect_typing(&mut b.slots, 1);
        let mut work = capture_dispatch(&mut b.slots);
        b.slots.on_agent(permission(1, "abcde", "test"));
        b.slots.send_prompts();
        let id = all_work(&mut work)
            .into_iter()
            .find_map(|(job, _)| match job {
                Work::Twin {
                    id, place: Some(p), ..
                } if p == group_topic() => id,
                _ => None,
            })
            .unwrap();
        let Control::Callback(mut input) = press_in(Chat::GROUP, thread, pressed, "allow:abcde")
        else {
            unreachable!()
        };
        input.sender = PrivateChat::of_user(sender);
        b.slots.on_control(Control::Callback(input));
        assert!(agent.try_recv().is_err(), "no decision by five letters");
        b.slots.on_done(Done::Twin {
            id: Some(id),
            place: Some(group_topic()),
            turn: None,
            delivery: Some(Ok(Outcome::Sent(Message {
                message_id: 950,
                ..Message::default()
            }))),
        });
        assert_eq!(agent.try_recv().is_ok(), valid);
        if !valid {
            assert_eq!(b.slots.prompts.get(0).unwrap().state, State::Open);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn forum_question_revisions_and_replies_do_not_wait_for_private() {
    let dir = TempDir::new("delivery-questions");
    let mut b = Bench::with_pause(&dir, private_owner(), true);
    let mut agent = connect_typing(&mut b.slots, 1);
    let (answer, mut rx) = oneshot::channel();
    b.slots.on_question_ask(QuestionAsk {
        post: question_post(A),
        answer,
    });
    b.slots.send_questions();
    b.settle().await;
    let message = b
        .posted
        .iter()
        .find(|(p, _)| *p == group_topic())
        .unwrap()
        .1;
    let id = b.slots.questions.get(0).unwrap().id.clone();
    let data = questions::callback_data(&id, 0, questions::Press::Option(1));
    b.slots
        .on_control(press_in(Chat::GROUP, 100, message, &data));
    b.slots.send_question_edits();
    b.settle().await;
    for (p, msg) in &b.posted {
        assert!(b.calls().iter().any(|op|matches!(op,Op::Edit{chat,message_id,text,..} if *chat==p.chat && *message_id==*msg && text.contains("Which fruits?"))));
    }
    let Control::Message(mut reply) = group_says(301, "fresh fruit") else {
        unreachable!()
    };
    reply.reply_to = Some(message);
    b.slots.on_topic_message(reply.clone());
    b.slots.check_questions();
    assert_eq!(
        rx.try_recv().unwrap().unwrap()[1].text.as_deref(),
        Some("fresh fruit")
    );
    b.slots.send_question_edits();
    b.settle().await;
    b.slots.check_questions();
    b.slots.on_topic_message(reply);
    b.slots.flush_all();
    assert!(inbound_contents(&drained(&mut agent)).is_empty());
    for (p, msg) in &b.posted {
        assert!(b.calls().iter().any(|op|matches!(op,Op::Edit{chat,message_id,reply_markup:Some(k),..} if *chat==p.chat && *message_id==*msg && k==&permissions::no_keyboard())));
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_primary_does_not_revoke_a_forum_or_allow_a_forged_press() {
    let dir = TempDir::new("delivery-primary-failure");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    let mut work = capture_dispatch(&mut b.slots);
    b.slots.on_agent(permission(1, "abcde", "test"));
    let seq = b.slots.handed + 1;
    b.slots.send_prompts();
    let id = all_work(&mut work)
        .into_iter()
        .find_map(|(job, _)| match job {
            Work::Twin {
                id, place: Some(p), ..
            } if p == group_topic() => id,
            _ => None,
        })
        .unwrap();
    b.slots.on_done(Done::Permission {
        key: 0,
        seq,
        delivery: Some(Err(ApiError::Telegram {
            code: 400,
            description: "test failure".into(),
        })),
    });
    b.slots.on_done(Done::Twin {
        id: Some(id),
        place: Some(group_topic()),
        turn: None,
        delivery: Some(Ok(Outcome::Sent(Message {
            message_id: 950,
            ..Message::default()
        }))),
    });
    for (thread, msg, data) in [
        (100, 951, "deny:abcde"),
        (101, 950, "deny:abcde"),
        (100, 950, "deny:abcdf"),
    ] {
        b.slots.on_control(press_in(Chat::GROUP, thread, msg, data));
        assert!(agent.try_recv().is_err());
    }
    b.slots
        .on_control(press_in(Chat::GROUP, 100, 950, "allow:abcde"));
    assert!(matches!(
        agent.try_recv(),
        Ok(HubMsg::PermissionVerdict {
            behavior: Behavior::Allow,
            ..
        })
    ));
    b.slots.send_prompt_edits();
    assert_eq!(
        all_work(&mut work)
            .iter()
            .filter(|(_, op)| matches!(
                op,
                Op::Edit {
                    chat: Chat::GROUP,
                    message_id: 950,
                    ..
                }
            ))
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn early_primary_press_expires_or_loses_to_frontend() {
    for frontend in [false, true] {
        let dir = TempDir::new("delivery-early-vs-frontend");
        let mut b = Bench::new(&dir, Chat::GROUP);
        let mut agent = connect_typing(&mut b.slots, 1);
        let epoch = fleet_epoch(&mut b.slots);
        let _work = capture_dispatch(&mut b.slots);
        b.slots.on_agent(permission(1, "abcde", "test"));
        let key = prompt_key(&b.slots, epoch);
        let seq = b.slots.handed + 1;
        b.slots.send_prompts();
        b.slots
            .on_control(press_in(private_owner(), 700, 900, "deny:abcde"));
        assert!(agent.try_recv().is_err());
        if frontend {
            assert!(matches!(
                b.slots.action_decide("desk", None, &key, allow()),
                Exec::Done(ActionOutcome::Accepted)
            ));
            assert!(matches!(
                agent.try_recv(),
                Ok(HubMsg::PermissionVerdict {
                    behavior: Behavior::Allow,
                    ..
                })
            ));
        } else {
            tokio::time::advance(Duration::from_secs(11)).await;
        }
        b.slots.on_done(Done::Permission {
            key: 0,
            seq,
            delivery: Some(Ok(Outcome::Sent(Message {
                message_id: 900,
                ..Message::default()
            }))),
        });
        assert!(agent.try_recv().is_err());
        if !frontend {
            assert_eq!(b.slots.prompts.get(0).unwrap().state, State::Open);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn question_reply_before_forum_done_waits_only_for_that_forum() {
    let dir = TempDir::new("delivery-early-question");
    let mut b = Bench::new(&dir, private_owner());
    let mut agent = connect_typing(&mut b.slots, 1);
    let mut work = capture_dispatch(&mut b.slots);
    let (answer, mut rx) = oneshot::channel();
    let mut post = question_post(A);
    post.questions.truncate(1);
    b.slots.on_question_ask(QuestionAsk { post, answer });
    b.slots.send_questions();
    let id = all_work(&mut work)
        .into_iter()
        .find_map(|(job, _)| match job {
            Work::Twin {
                id, place: Some(p), ..
            } if p == group_topic() => id,
            _ => None,
        })
        .unwrap();
    let Control::Message(mut reply) = group_says(301, "blue") else {
        unreachable!()
    };
    reply.reply_to = Some(300);
    b.slots.on_topic_message(reply);
    assert!(rx.try_recv().is_err());
    assert_eq!(b.slots.held.len(), 1);
    b.slots.on_done(Done::Twin {
        id: Some(id),
        place: Some(group_topic()),
        turn: None,
        delivery: Some(Ok(Outcome::Sent(Message {
            message_id: 300,
            ..Message::default()
        }))),
    });
    b.slots.check_questions();
    assert_eq!(
        rx.try_recv().unwrap().unwrap()[0].text.as_deref(),
        Some("blue")
    );
    assert!(b.slots.held.is_empty());
    assert!(inbound_contents(&drained(&mut agent)).is_empty());
}
