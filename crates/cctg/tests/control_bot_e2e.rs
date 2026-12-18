//! Two Telegram identities against the shipping hub. Hold one bot for longer
//! than the entire test and require an actual send through the other one.
use std::net::Ipv4Addr;
use std::process::{Child, Stdio};
use std::time::Duration;

use cctg::hub::{commands, offset::OffsetStore, registry};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

mod common;

const WORK: &str = "123456:work-fixture";
const PANEL: &str = "987654:panel-fixture";
const GROUP: i64 = -1000000000001;
const OWNER: i64 = 1001;

struct Hub(Child);

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn request(stream: &mut TcpStream) -> (String, String, Value) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let path = line.split_whitespace().nth(1).unwrap();
    let (token, method) = path.strip_prefix("/bot").unwrap().split_once('/').unwrap();
    let (token, method) = (token.to_owned(), method.to_owned());
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.split_once(':').unwrap();
        if key.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await.unwrap();
    (token, method, serde_json::from_slice(&bytes).unwrap())
}

async fn reply(stream: TcpStream, result: Value) {
    let (status, body) = if result.is_null() {
        (
            "429 Too Many Requests",
            json!({"ok":false,"error_code":429,"description":"Too Many Requests",
                   "parameters":{"retry_after":120}}),
        )
    } else {
        ("200 OK", json!({"ok":true,"result":result}))
    };
    respond(stream, status, body).await;
}

async fn respond(mut stream: TcpStream, status: &str, body: Value) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.to_string().len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

fn message(id: i64, chat: i64, text: &str) -> Value {
    let (sender, kind) = if chat == GROUP {
        (OWNER, "supergroup")
    } else {
        (chat, "private")
    };
    json!({"update_id":id,"message":{
        "message_id":id,"date":1,"text":text,
        "from":{"id":sender,"is_bot":false,"first_name":"User"},
        "chat":{"id":chat,"type":kind}
    }})
}

fn panel_user() -> Value {
    json!({"id":987654,"is_bot":true,"username":"PanelBot",
                                      "first_name":"Panel"})
}

fn start_hub(state: &std::path::Path, api: &TcpListener) -> Hub {
    let mut command = common::cctg(state);
    command
        .arg("hub")
        .current_dir(state)
        .env("NO_PROXY", "127.0.0.1")
        .env(
            "CCTG_BOT_API_URL",
            format!("http://{}", api.local_addr().unwrap()),
        )
        .env("CCTG_BOT_TOKEN", WORK)
        .env("CCTG_CONTROL_BOT_TOKEN", PANEL)
        .env("CCTG_ALLOWED_USER_IDS", OWNER.to_string())
        .env("CCTG_CHAT_ID", GROUP.to_string())
        .env("CCTG_HUB_SECRET", "fixture-hub-secret-0123456789")
        .env("CCTG_STATE_DIR", state)
        .env("CCTG_AGENT_LISTEN", "127.0.0.1:0")
        .env("CCTG_HOOK_LISTEN", "127.0.0.1:0")
        .env("CCTG_TELEGRAM_429_SCOPE", "bot")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    Hub(common::spawn(&mut command).unwrap())
}

async fn exercise(blocked: &str) {
    let home = tempfile::tempdir().unwrap();
    let state = home.path();
    let panel_state = state.join("control/987654");
    let work_offset = OffsetStore::open(state).unwrap();
    work_offset.save(9000).unwrap();
    let api = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut hub = start_hub(state, &api);

    let mut paused = false;
    let mut work_poll = None;
    let mut panel_ack = None;
    let mut work_ack = None;
    let mut menu = false;
    let mut group_reply = false;
    loop {
        // Keep long polls open until there is something to deliver. In
        // particular the group command must not race ahead of the panel 429.
        if paused && let Some(stream) = work_poll.take() {
            reply(
                stream,
                json!([
                    message(9000, OWNER, "/start"),
                    message(9001, OWNER, "/brief 0"),
                    message(9002, GROUP, "/brief 0"),
                ]),
            )
            .await;
        }
        if paused
            && menu
            && (if blocked == WORK {
                panel_ack.is_some()
            } else {
                group_reply && work_ack.is_some()
            })
        {
            break;
        }
        let (mut stream, _) = api.accept().await.unwrap();
        let (token, method, body) = request(&mut stream).await;
        let bot = token.as_str();
        assert!(matches!(bot, WORK | PANEL));
        if let Some(chat) = body.get("chat_id") {
            assert_eq!(chat, if bot == WORK { GROUP } else { OWNER }, "{method}");
        }
        assert!(!body.to_string().contains("private-canary"));
        let result = match (bot, method.as_str()) {
            (WORK, "getMe") if blocked == WORK => {
                assert!(!paused);
                paused = true;
                Value::Null
            }
            (WORK, _) if blocked == WORK => panic!("work bot resumed early: {method}"),
            (WORK, "getMe") => json!({"id":123456,"is_bot":true,"username":"WorkBot",
                                    "first_name":"Work","has_topics_enabled":true}),
            (PANEL, "getMe") => panel_user(),
            (WORK, "getForumTopicIconStickers") => json!(
                [
                    registry::ICON_ALIVE,
                    registry::ICON_DEAD,
                    registry::ICON_WAITING,
                    registry::ICON_NO_CHANNEL,
                ]
                .map(|id| json!({"custom_emoji_id":id,"emoji":"x"}))
            ),
            (WORK, "getChatMember") => json!({"status":"administrator","can_manage_topics":true,
                                              "can_delete_messages":true,"can_pin_messages":true}),
            (WORK, "getChat") => json!({"type":"supergroup","title":"Test","is_forum":true}),
            (PANEL, "getUpdates") if body["offset"].is_null() => json!([
                message(10, OWNER + 1, "/start"),
                message(11, OWNER, "private-canary"),
                message(12, GROUP, "/brief 0"),
                message(13, OWNER, "/brief 0"),
                message(14, OWNER, if blocked == WORK { "/start" } else { "/menu" }),
            ]),
            (PANEL, "getUpdates") => {
                assert_eq!(body["offset"], 15);
                panel_ack = Some(stream);
                continue;
            }
            (WORK, "getUpdates") => {
                if body["offset"] == 9000 {
                    work_poll = Some(stream);
                } else {
                    assert_eq!(body["offset"], 9003);
                    work_ack = Some(stream);
                }
                continue;
            }
            (PANEL, "sendMessage") => {
                assert!(!menu);
                assert_eq!(body["chat_id"], OWNER);
                assert!(body["message_thread_id"].is_null());
                assert!(body["reply_markup"]["inline_keyboard"][0][0].is_object());
                assert!(body["text"].as_str().unwrap().contains("Сессии"));
                menu = true;
                if blocked == PANEL {
                    reply(stream, Value::Null).await;
                    // Wait for the durable pause, not just a successful TCP write.
                    loop {
                        if let Ok(bytes) = std::fs::read(panel_state.join("flood.json"))
                            && let Ok(snapshot) = serde_json::from_slice::<Value>(&bytes)
                            && snapshot["entries"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|e| e["gap"] == false)
                        {
                            break;
                        }
                        sleep(Duration::from_millis(20)).await;
                    }
                    paused = true;
                    continue;
                }
                menu_message(100)
            }
            (PANEL, "deleteMessage") => {
                assert_eq!(body["message_id"], 14);
                json!(true)
            }
            (PANEL, "pinChatMessage") => json!(true),
            (WORK, "sendMessage") => {
                assert!(paused && !group_reply);
                assert_eq!(body["chat_id"], GROUP);
                assert_eq!(body["text"], commands::USAGE);
                group_reply = true;
                json!({"message_id":101,"date":1,"chat":{"id":GROUP,"type":"supergroup"}})
            }
            _ => panic!("unexpected {bot} {method}: {body}"),
        };
        reply(stream, result).await;
    }
    assert_eq!(
        work_offset.load(),
        Some(if blocked == WORK { 9000 } else { 9003 })
    );
    assert_eq!(OffsetStore::open(&panel_state).unwrap().load(), Some(15));
    assert!(hub.0.try_wait().unwrap().is_none());
    drop(hub); // Stop the pollers before closing their HTTP connections.
}

#[tokio::test]
async fn start_works_while_work_get_me_is_rate_limited() {
    timeout(Duration::from_secs(20), exercise(WORK))
        .await
        .expect("no owner menu while work getMe is paused");
}

#[tokio::test]
async fn independent_offsets_and_group_reply_while_panel_send_is_rate_limited() {
    timeout(Duration::from_secs(20), exercise(PANEL))
        .await
        .expect("no group reply while panel sendMessage is paused");
}

/// Keep getUpdates pending while a command is processed. A pin confirms the
/// actor accepted the send before we delete the menu or restart the hub.
struct Panel {
    _hub: Hub,
    api: TcpListener,
    poll: Option<(TcpStream, Value)>,
}

impl Panel {
    async fn start(state: &std::path::Path) -> Self {
        let api = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        Self {
            _hub: start_hub(state, &api),
            api,
            poll: None,
        }
    }

    async fn expect(&mut self, expected: &str) -> (TcpStream, Value) {
        timeout(Duration::from_secs(16), async {
            loop {
                if expected == "getUpdates"
                    && let Some(poll) = self.poll.take()
                {
                    return poll;
                }
                let (mut stream, _) = self.api.accept().await.unwrap();
                let (bot, method, body) = request(&mut stream).await;
                if bot == WORK {
                    // Keep the work bot idle across both runs.
                    assert_eq!(method, "getMe");
                    reply(stream, Value::Null).await;
                    continue;
                }
                assert_eq!(bot, PANEL);
                if let Some(chat) = body.get("chat_id") {
                    assert_eq!(chat, OWNER);
                    assert!(body["message_thread_id"].is_null());
                }
                match method.as_str() {
                    "getMe" => reply(stream, panel_user()).await,
                    "getUpdates" => self.poll = Some((stream, body)),
                    "deleteMessage" => {
                        assert!(matches!(body["message_id"].as_i64(), Some(1..=5)));
                        reply(stream, json!(true)).await;
                    }
                    _ => {
                        assert_eq!(method, expected, "{body}");
                        return (stream, body);
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing panel {expected}"))
    }

    async fn update(&mut self, update: Value) {
        let (stream, body) = self.expect("getUpdates").await;
        let id = update["update_id"].as_i64().unwrap();
        assert_eq!(body["offset"].as_i64(), (id > 1).then_some(id));
        reply(stream, json!([update])).await;
    }

    async fn sent_menu(&mut self, id: i64) -> String {
        let (stream, body) = self.expect("sendMessage").await;
        let key = body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap()
            .to_owned();
        reply(stream, menu_message(id)).await;
        let (stream, pin) = self.expect("pinChatMessage").await;
        assert_eq!(pin["message_id"], id);
        reply(stream, json!(true)).await;
        key
    }

    async fn edited_menu(&mut self, id: i64) {
        let (stream, body) = self.expect("editMessageText").await;
        assert_eq!(body["message_id"], id);
        assert!(body["text"].as_str().unwrap().contains("Сессии"));
        reply(stream, menu_message(id)).await;
    }
}

fn menu_message(id: i64) -> Value {
    json!({"message_id":id,"date":1,"chat":{"id":OWNER,"type":"private"}})
}

#[tokio::test]
async fn one_menu_replaces_a_deleted_panel_and_survives_restart() {
    let home = tempfile::tempdir().unwrap();
    let mut panel = Panel::start(home.path()).await;
    panel.update(message(1, OWNER, "/start")).await;
    let old_key = panel.sent_menu(100).await;

    panel.update(message(2, OWNER, "/menu")).await;
    let (stream, edit) = panel.expect("editMessageText").await;
    assert_eq!(edit["message_id"], 100);
    respond(
        stream,
        "400 Bad Request",
        json!({
            "ok":false, "error_code":400, "description":"Bad Request: message to edit not found"
        }),
    )
    .await;
    // Do not feed another update until that same /menu has restored the panel.
    panel.sent_menu(101).await;

    panel
        .update(json!({"update_id":3,"callback_query":{
            "id":"old","chat_instance":"private","data":old_key,"message":menu_message(100),
            "from":{"id":OWNER,"is_bot":false,"first_name":"User"}
        }}))
        .await;
    let (stream, answer) = panel.expect("answerCallbackQuery").await;
    assert_eq!(answer["callback_query_id"], "old");
    assert_eq!(answer["text"], cctg::hub::menu::ANSWER_STALE_MENU);
    reply(stream, json!(true)).await;

    panel.update(message(4, OWNER, "/menu")).await;
    panel.edited_menu(101).await;
    drop(panel);

    // Rebuild the keyboard for the persisted message, then refresh it on demand.
    let mut panel = Panel::start(home.path()).await;
    panel.edited_menu(101).await;
    panel.update(message(5, OWNER, "/menu")).await;
    panel.edited_menu(101).await;
}
