//! Frontend enrollment over TLS (TASK-097): a hub with TLS on both
//! listeners and a pinned client, in this process. Two frontend codes of one
//! person are traded at `POST /v1/join`, an agent device of the same person
//! registers on the agent link; revoking one frontend leaves the other
//! frontend, the agent's link and its hooks alone, and a frontend secret is
//! refused on the agent link. The frontend link itself is TASK-101. Its own
//! test binary, apart from `join_e2e` (that one installs a global log
//! subscriber).

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use cctg::hub::chat::PrivateChat;
use cctg::hub::devices::{Devices, Who};
use cctg::hub::ingress::{self, AgentEvent, Listener};
use cctg::tls::{CertPin, HubAddr};
use cctg::wire::{self, AgentMsg, HubMsg, JOIN_PATH, JoinAnswer, JoinPost, Rejection, Role};
use rustls::pki_types::pem::PemObject;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(10);

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("cctg-frontend-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pinned(addr: SocketAddr, pin: CertPin) -> HubAddr {
    HubAddr::pinned(&addr.to_string(), pin).unwrap()
}

/// `POST /v1/join` of a frontend code over the pinned TLS connection.
async fn join(hook: &HubAddr, code: &str) -> (u16, Vec<u8>) {
    let body = serde_json::to_vec(&JoinPost {
        v: wire::VERSION,
        code: code.to_owned(),
        name: "desk".into(),
        role: Role::Frontend,
    })
    .unwrap();
    let mut stream = tokio::time::timeout(WAIT, hook.connect())
        .await
        .unwrap()
        .unwrap();
    let head = format!(
        "POST {JOIN_PATH} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&body).await.unwrap();
    let mut response = Vec::new();
    let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut response)).await;
    let end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a complete answer");
    let status = std::str::from_utf8(&response[9..12])
        .unwrap()
        .parse()
        .unwrap();
    (status, response[end + 4..].to_vec())
}

/// `hello` and `register` on the pinned agent link: the hub's first answer
/// and the open link.
async fn link(agent: &HubAddr, secret: &wire::Secret) -> (HubMsg, BufReader<cctg::tls::Stream>) {
    let stream = tokio::time::timeout(WAIT, agent.connect())
        .await
        .unwrap()
        .unwrap();
    let mut stream = BufReader::new(stream);
    wire::write_msg(
        stream.get_mut(),
        &AgentMsg::Hello {
            secret: secret.clone(),
        },
    )
    .await
    .unwrap();
    let register = serde_json::from_value(serde_json::json!({
        "session_id": "5e551017-0000-4000-8000-000000000097",
        "host": "box",
        "cwd": "/w",
    }))
    .unwrap();
    wire::write_msg(stream.get_mut(), &AgentMsg::Register(register))
        .await
        .unwrap();
    let mut line = Vec::new();
    tokio::time::timeout(WAIT, wire::read_line(&mut stream, &mut line))
        .await
        .unwrap()
        .unwrap();
    (wire::decode(&line).unwrap(), stream)
}

#[tokio::test]
async fn two_frontends_of_one_person_are_revoked_one_by_one_over_tls() {
    let root = Dir::new("hub");
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let key =
        rustls::pki_types::PrivateKeyDer::from_pem_slice(signing_key.serialize_pem().as_bytes())
            .unwrap();
    let (acceptor, pin) = cctg::tls::Acceptor::new(vec![cert.der().clone()], key).unwrap();
    let devices = Devices::open(&root.0, None).unwrap();
    let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let agents = ingress::bind(loopback).await.unwrap();
    let hooks = ingress::bind(loopback).await.unwrap();
    let (agent_addr, hook_addr) = (agents.local_addr().unwrap(), hooks.local_addr().unwrap());
    let (agents_tx, mut agents_rx) = mpsc::channel(16);
    let (hooks_tx, mut hooks_rx) = mpsc::channel(16);
    tokio::spawn(ingress::serve_agents(
        Listener::tls(agents, acceptor.clone()),
        devices.clone(),
        agents_tx,
    ));
    tokio::spawn(ingress::serve_hooks(
        Listener::tls(hooks, acceptor),
        devices.clone(),
        hooks_tx,
    ));
    tokio::spawn(async move { while hooks_rx.recv().await.is_some() {} });
    let (agent, hook) = (pinned(agent_addr, pin), pinned(hook_addr, pin));

    let anna = PrivateChat::of_user(7_319_402_518);
    let mut frontends = Vec::new();
    for _ in 0..2 {
        let code = devices.mint_frontend_code(anna, "Анна").unwrap();
        let (status, body) = join(&hook, &code).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert!(!String::from_utf8_lossy(&body).contains("7319402518"));
        let answer: JoinAnswer = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer.role, Role::Frontend);
        assert_eq!(answer.display_name.as_deref(), Some("Анна"));
        assert!(answer.secret.expose().starts_with("cctgf_"));
        frontends.push(answer);
    }
    let code = devices.mint_code().unwrap();
    let device = devices.join(&code, "box").unwrap();
    devices.set_owner(&device.id, anna).unwrap();
    let (first, second) = (&frontends[0], &frontends[1]);
    let first_who = devices.check(first.secret.expose().as_bytes()).unwrap();

    let (answer, _agent_link) = link(&agent, &device.secret).await;
    assert!(matches!(answer, HubMsg::Registered { .. }), "{answer:?}");
    assert!(matches!(
        tokio::time::timeout(WAIT, agents_rx.recv()).await.unwrap(),
        Some(AgentEvent::Registered { .. })
    ));

    assert!(devices.revoke(&first.device_id).is_some());
    assert!(!devices.is_active(&first_who));
    assert_eq!(devices.check(first.secret.expose().as_bytes()), None);
    assert_eq!(
        devices.check(second.secret.expose().as_bytes()),
        Some(Who::Frontend {
            id: second.device_id.clone(),
            owner: anna
        })
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(agents_rx.try_recv().is_err(), "the agent link stays");
    assert_eq!(cctg::hook::ping(&hook, &device.secret, WAIT).await, Ok(()));

    // A frontend secret is no agent.
    let (answer, _) = link(&agent, &second.secret).await;
    assert_eq!(
        answer,
        HubMsg::Rejected {
            reason: Rejection::Auth
        }
    );
}
