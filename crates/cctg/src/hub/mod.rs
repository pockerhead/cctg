//! `cctg hub`: Telegram side of the bridge.

// Independent dispatch follows in A.5.
#[allow(dead_code)]
mod answers;
pub mod api;
mod bootstrap;
pub mod buffer;
pub mod chat;
pub mod commands;
pub mod config;
pub mod console;
mod control;
pub mod devices;
pub mod fetch;
pub mod fleet;
mod flood;
pub mod front;
pub mod frontws;
pub mod groups;
mod handoff;
pub mod ingress;
pub mod items;
pub mod mention;
pub mod menu;
pub mod mirror;
pub mod offset;
mod origin;
pub mod people;
pub mod permissions;
pub mod pulse;
pub mod qr;
pub mod questions;
pub mod registry;
pub mod roster;
pub mod scheduler;
pub mod slots;
pub mod status;
pub mod stream;
pub mod subagents;
#[cfg(test)]
pub(crate) mod testdir;
pub mod unread;
pub mod updates;
pub mod voice;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tracing::{info, warn};

use api::{ApiError, BotApi, ChatMember, Sticker};
use chat::{Chat, GroupChat, PrivateChat};
use config::{
    AGENT_LISTEN_VAR, API_URL_VAR, Config, FRONT_WS_CERT_VAR, FRONT_WS_KEY_VAR,
    FRONT_WS_LISTEN_VAR, HOOK_LISTEN_VAR, SECRET_VAR, SHARED_VAR, STATE_VAR, WEB_DIR_VAR, WsCert,
};
use devices::Devices;
use ingress::Listener;
use offset::OffsetStore;
use registry::{Icons, RegistryStore};
use scheduler::{Limits, Outbox};
use slots::{Control, Slots};
use updates::{Inbound, Routed, ServiceKind};

use crate::webroot::{self, WebRoot};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RightsError {
    #[error(
        "the bot is not an administrator of the configured chat (status: {0}); \
         promote it and grant the \"Manage Topics\" right"
    )]
    NotAdmin(String),
    #[error(
        "the bot is an administrator without the \"Manage Topics\" right \
         (can_manage_topics); grant it in the group admin settings"
    )]
    NoManageTopics,
}

/// Startup check: the hub cannot create topics without `can_manage_topics`.
pub fn check_topic_rights(member: &ChatMember) -> Result<(), RightsError> {
    match member.status.as_str() {
        "creator" => Ok(()),
        "administrator" if member.can_manage_topics => Ok(()),
        "administrator" => Err(RightsError::NoManageTopics),
        other => Err(RightsError::NotAdmin(other.to_owned())),
    }
}

/// The poll callback: commands go to the command worker's queue, `/devices`
/// in General and its buttons to the device list's; other messages, button
/// presses and topic edit notices go to the slot actor. Nothing here waits,
/// so a slow command or a slow Telegram never holds up polling. A pin notice
/// goes to the slot actor only when this bot (`bot_id`) pinned: a person's
/// pin, even of a status message, is theirs to keep. `/join` and `/devices`
/// are the device list's only in a private chat and in the default group
/// (TASK-069: in another group a join code would be read by people outside
/// the allowlist); group membership changes and `/connect` go to the slot
/// actor.
fn route_inbound<'a>(
    commands: &'a impl handoff::Sink<Inbound>,
    roster: &'a impl handoff::Sink<roster::Input>,
    control: &'a mpsc::UnboundedSender<Control>,
    bot_id: i64,
    default_group: GroupChat,
) -> impl FnMut(Routed) + 'a {
    let roster_chat = move |chat: Chat| chat.is_private() || chat == Chat::Group(default_group);
    move |routed| match routed {
        Routed::Input(input) if input.control_text().is_some() && commands::is_command(&input) => {
            if commands.send(input).is_err() {
                warn!("command worker full or stopped; command dropped");
            }
        }
        Routed::Input(input)
            if input.control_text().is_some()
                && roster_chat(input.chat)
                && roster::is_command(&input) =>
        {
            if roster.send(roster::Input::Command(input)).is_err() {
                warn!("device list worker full or stopped; command dropped");
            }
        }
        Routed::Callback(input) if roster::is_callback(&input) => {
            if roster.send(roster::Input::Press(input)).is_err() {
                warn!("device list worker full or stopped; button press dropped");
            }
        }
        Routed::Input(input) => {
            if control.send(Control::Message(input)).is_err() {
                warn!("slot actor stopped; message dropped");
            }
        }
        Routed::Callback(input) => {
            if control.send(Control::Callback(input)).is_err() {
                warn!("slot actor stopped; button press dropped");
            }
        }
        Routed::Service(service) if service.kind == ServiceKind::TopicEdited => {
            let edited = Control::TopicEdited {
                chat: service.chat,
                thread_id: service.thread_id,
                message_id: service.message_id,
            };
            if control.send(edited).is_err() {
                warn!("slot actor stopped; service message kept");
            }
        }
        Routed::Service(updates::ServiceMessage {
            chat,
            kind: ServiceKind::Pinned(pinned),
            message_id,
            from: Some(from),
            ..
        }) if from == bot_id => {
            if control
                .send(Control::Pinned {
                    chat,
                    message_id,
                    pinned,
                })
                .is_err()
            {
                warn!("slot actor stopped; service message kept");
            }
        }
        Routed::Member(update) => {
            if control.send(Control::Member(update)).is_err() {
                warn!("slot actor stopped; group membership change dropped");
            }
        }
        Routed::Connect(input) => {
            if control.send(Control::Connect(input)).is_err() {
                warn!("slot actor stopped; /connect dropped");
            }
        }
        Routed::Forward(input) => {
            if control.send(Control::Forward(input)).is_err() {
                warn!("slot actor stopped; forward dropped");
            }
        }
        Routed::Invite(input) => {
            if control.send(Control::Invite(input)).is_err() {
                warn!("slot actor stopped; invite dropped");
            }
        }
        Routed::Service(_) | Routed::Ignored(_) => {}
    }
}

/// Topic icons from `getForumTopicIconStickers`. A failed lookup stops the
/// start: an icon id Telegram did not offer is never sent. A preferred icon
/// that is not offered is replaced from the offered set with a warning.
fn checked_icons(lookup: Result<Vec<Sticker>, ApiError>) -> anyhow::Result<Icons> {
    let stickers =
        lookup.context("getForumTopicIconStickers failed; topic icons must come from it")?;
    let (icons, substituted) = Icons::from_offered(
        stickers
            .into_iter()
            .filter_map(|sticker| sticker.custom_emoji_id),
    )?;
    for state in substituted {
        warn!(
            state,
            "preferred topic icon is not offered by Telegram; another offered icon stands in"
        );
    }
    Ok(icons)
}

/// How long `cctg health` waits for each listener.
const HEALTH_WAIT: Duration = Duration::from_secs(3);

/// `cctg health` (the Docker healthcheck, TASK-035): both listeners of the
/// hub on this machine take a TCP connection, and the frontend WebSocket
/// listener too when `CCTG_FRONT_WS_LISTEN` is set (TASK-101; its TCP
/// accept answers also before a certificate is there, and the ACME port is
/// not probed: a failed issue must not restart the hub). Reads only these
/// variables of the process environment ([`health_targets`]), so it needs
/// neither the token nor the env file. It closes without sending a byte,
/// which the hub logs at debug level only, TLS or not.
pub async fn healthy() -> bool {
    for addr in health_targets(|name| std::env::var(name).ok()) {
        let connect = tokio::net::TcpStream::connect(probe_target(addr));
        if !matches!(tokio::time::timeout(HEALTH_WAIT, connect).await, Ok(Ok(_))) {
            return false;
        }
    }
    true
}

/// The listeners `cctg health` probes: agent and hook (their defaults when
/// unset), and the frontend WebSocket when its variable is set and parses.
fn health_targets(env: impl Fn(&str) -> Option<String>) -> Vec<SocketAddr> {
    let parsed = |name: &str| env(name).and_then(|value| value.trim().parse().ok());
    let mut targets = vec![
        parsed(AGENT_LISTEN_VAR).unwrap_or(config::DEFAULT_AGENT_LISTEN),
        parsed(HOOK_LISTEN_VAR).unwrap_or(config::DEFAULT_HOOK_LISTEN),
    ];
    targets.extend(parsed(FRONT_WS_LISTEN_VAR));
    targets
}

/// A listener on every address (`0.0.0.0`, `[::]`) is probed on loopback.
fn probe_target(listen: SocketAddr) -> SocketAddr {
    let ip = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, listen.port())
}

/// `cctg hub code` (TASK-045): prints a new join code for one device. It
/// needs only the hub's state directory ([`STATE_VAR`] of the process
/// environment or `env_file`), so it runs next to a running hub, e.g.
/// `docker compose exec hub cctg hub code`; the hub takes the code from
/// there. Only the code goes to stdout. A directory no hub has started
/// with (no `join/` in it) is refused, not filled with a dead code.
pub fn mint_code(env_file: Option<&Path>) -> anyhow::Result<String> {
    let state_dir = config::state_dir(env_file)?;
    match devices::mint_code(&state_dir, std::time::SystemTime::now()) {
        Ok(code) => Ok(code),
        // The hub would never see a code minted here: say where we looked.
        Err(devices::MintError::NoHub) => {
            let shown = std::path::absolute(&state_dir).unwrap_or(state_dir);
            anyhow::bail!(
                "no join code: no hub has started with the state directory {} \
                 (run cctg hub code where the hub runs, with its {STATE_VAR} or --env-file)",
                shown.display()
            )
        }
        Err(error) => Err(error).with_context(|| format!("no join code; check {STATE_VAR}")),
    }
}

/// The WebSocket listener of browser frontends (TASK-101): binds `ws.listen`
/// (a failure stops the start, as for the agent listener), loads its
/// certificate files or starts keeping a Let's Encrypt certificate, and
/// serves.
async fn serve_front_ws(
    ws: &config::FrontWs,
    state_dir: &Path,
    front: front::Front,
    web: Option<WebRoot>,
) -> anyhow::Result<()> {
    let tcp = ingress::bind(ws.listen)
        .await
        .with_context(|| format!("cannot listen for frontends; check {FRONT_WS_LISTEN_VAR}"))?;
    let cert = crate::tls::Reloadable::default();
    match &ws.cert {
        WsCert::Files { cert: file, key } => {
            // The error names the variables, never the file contents.
            let pin = cert.set_from_files(file, key).map_err(|_| {
                anyhow::anyhow!(
                    "{FRONT_WS_CERT_VAR} and {FRONT_WS_KEY_VAR} do not make a usable TLS certificate (contents are not shown)"
                )
            })?;
            info!(sha256 = %pin, "frontend WebSocket certificate loaded");
        }
        WsCert::Acme(acme) => {
            tokio::spawn(crate::acme::keep_certificate(
                acme.clone(),
                state_dir.to_owned(),
                cert.clone(),
            ));
        }
    }
    if let Ok(local) = tcp.local_addr() {
        info!(%local, "frontend WebSocket listening");
    }
    tokio::spawn(frontws::serve_frontends_ws(
        tcp,
        cert.acceptor(),
        front,
        web,
    ));
    Ok(())
}

/// How long a stopping hub waits for the slot actor to write the registry.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the hub asks getMe again after a network error at start.
const START_TRIES: u64 = 3;

/// Completes on Ctrl+C (Ctrl+Break on Windows, SIGTERM on Unix), or when
/// stdin closes if `watch_stdin` (how `cctg supervise` stops its hub: it
/// closes the pipe, also when it dies itself).
async fn stop_requested(watch_stdin: bool) {
    let stdin_closed = async {
        if !watch_stdin {
            return std::future::pending().await;
        }
        let (closed, closed_rx) = oneshot::channel();
        // A plain thread: it never holds up the runtime's shutdown.
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            let _ = closed.send(());
        });
        let _ = closed_rx.await;
    };
    tokio::select! {
        () = stdin_closed => info!("stdin closed; hub stopping"),
        signal = crate::supervise::stop_signal() => info!(signal, "hub stopping"),
    }
}

/// Runs the hub until [`stop_requested`]; then stops polling between
/// batches and lets the slot actor write the registry before returning.
pub async fn run(env_file: Option<&Path>, stop_on_stdin: bool) -> anyhow::Result<()> {
    let config = Config::load(env_file)?;
    let web = config
        .front_web
        .as_deref()
        .map(webroot::load)
        .transpose()
        .with_context(|| format!("cannot load the frontend web page; check {WEB_DIR_VAR}"))?;
    if let Some(root) = &web {
        info!(
            files = root.len(),
            bytes = root.bytes(),
            "frontend web page loaded"
        );
    }
    let offsets = OffsetStore::open(&config.state_dir)
        .with_context(|| format!("cannot create the hub state directory; check {STATE_VAR}"))?;
    let registry_store = RegistryStore::open(&config.state_dir)
        .with_context(|| format!("cannot create the hub state directory; check {STATE_VAR}"))?;
    // The group of CCTG_CHAT_ID is the default one (TASK-069).
    let default_group = GroupChat::of(config.chat_id);
    let group_limits = Limits::for_group(config.group_rate);
    let private_limits = Limits::for_private(config.private_rate);
    let panel = control::Bot::open(&config, group_limits, private_limits).await?;
    let separated = panel.is_some();
    let mut registry = registry_store
        .load_for_bot(default_group, panel.as_ref().map(control::Bot::id))
        .with_context(|| format!("cannot load the slot registry from {STATE_VAR}"))?;
    let shared = if config.shared_secret {
        Some(config.hub_secret.clone().with_context(|| {
            format!(
                "{SECRET_VAR} is not set; agents and hooks authenticate with it (16+ visible ASCII characters), \
                 or with their own secrets once {SHARED_VAR}=off"
            )
        })?)
    } else {
        info!("{SHARED_VAR}=off: only devices with their own secret get in");
        None
    };
    let devices = Devices::open(&config.state_dir, shared)
        .with_context(|| format!("cannot load the device list from {STATE_VAR}"))?;
    let agent_listener = ingress::bind(config.agent_listen)
        .await
        .with_context(|| format!("cannot listen for agents; check {AGENT_LISTEN_VAR}"))?;
    let hook_listener = ingress::bind(config.hook_listen)
        .await
        .with_context(|| format!("cannot listen for hooks; check {HOOK_LISTEN_VAR}"))?;
    // The error names the variable, never the file contents.
    let (acceptor, pin) = match &config.tls {
        Some(files) => {
            let (acceptor, pin) = crate::tls::Acceptor::from_files(&files.cert, &files.key)?;
            // Not a secret: devices put it in CCTG_HUB_CERT_SHA256.
            info!(sha256 = %pin, "TLS certificate loaded");
            (Some(acceptor), Some(pin))
        }
        None => (None, None),
    };
    // What `/join` puts in a device's install line (TASK-046).
    let join = roster::JoinInfo {
        release: crate::client::release().map(str::to_owned),
        public: config.public.clone(),
        agent_listen: config.agent_listen,
        hook_listen: config.hook_listen,
        pin,
        ws: config.front_ws.as_ref().and_then(|ws| match &ws.cert {
            WsCert::Acme(acme) => Some(format!(
                "wss://{}:{}{}",
                acme.name,
                ws.listen.port(),
                frontws::WS_PATH
            )),
            WsCert::Files { .. } => None,
        }),
    };
    let agent_listener = Listener::new(agent_listener, acceptor.clone());
    let hook_listener = Listener::new(hook_listener, acceptor);
    if config.proxy.is_some() {
        // Never the value: a proxy URL can carry a user and a password.
        info!("Bot API requests go through HTTPS_PROXY of the env file");
    } else if config::proxy_in_env() {
        info!("Bot API requests go through the proxy of the environment");
    }
    if config.api_url != api::TELEGRAM_API {
        // Never the URL: it is the base of every request URL.
        warn!("{API_URL_VAR} is set: the hub talks to another Bot API server (test only)");
    }
    let api = BotApi::configured(
        &config.api_url,
        &config.token,
        config.proxy.as_ref(),
        config.flood_scope,
        group_limits,
        private_limits,
    )?;
    let api = Arc::new(if separated {
        api.restrict(flood::Class::Group)
    } else {
        api
    });

    // Restore before the first probe. Distinguish a deferred check from a
    // real startup error (notably a missing Manage Topics right).
    api.gate.load(&config.state_dir).await;
    api.gate.begin_bootstrap(default_group);
    api.gate
        .fence_restored_groups(registry.groups.iter().filter(|g| !g.left).map(|g| g.chat));
    let identity = bootstrap::identify(&api).await?;
    let rights = if let Some(identity) = &identity {
        bootstrap::rights(&api, default_group, identity.me.id).await?
    } else {
        None
    };
    let can_delete = rights.is_some_and(|r| r.delete);
    let can_pin = rights.is_some_and(|r| r.pin);
    if rights.is_some() {
        registry.join_group(default_group, None, true, can_delete);
        api.gate.verified(Some(default_group));
    }
    if identity.is_some() {
        api.gate.verified(None);
    } else {
        warn!("Telegram verification deferred; local hub and frontend remain available");
    }
    let icons = identity
        .as_ref()
        .map(|id| id.icons.clone())
        .unwrap_or_default();
    // Agents running another build are shown as outdated (TASK-040); a
    // build is its git commit when it has one (TASK-035).
    let build = tokio::task::spawn_blocking(crate::client::own_build)
        .await
        .ok()
        .flatten();
    if build.is_none() {
        warn!("cannot read this executable; agents are not checked for updates");
    }
    let running_build = build.clone();
    // While verification is pending keep the persisted private views
    // usable locally. No new fallback or topic until the actor has getMe.
    let private = separated || identity.as_ref().is_none_or(|id| id.me.has_topics_enabled);
    let state_dir = config.state_dir.clone();
    let bot = api.gate.bot_key();
    let answers = tokio::task::spawn_blocking(move || answers::Store::open(&state_dir, bot))
        .await
        .context("answer store worker stopped")?
        .map_err(|_| anyhow::anyhow!("cannot open pending answer store"))?;
    let mut outbox = Outbox::per_chat(api.clone(), group_limits, private_limits);
    outbox.pool = answers.pool();
    let owners = config
        .allowlist
        .first()
        .filter(|_| private)
        .map(|first| slots::Owners {
            first: PrivateChat::of_user(first),
            devices: (separated || config.allowlist.owners_len() > 1).then(|| devices.clone()),
            share_new: false,
        });
    // A shared slot's group topic answers mentions of the bot (TASK-077).
    let mentions = identity.as_ref().and_then(|id| bootstrap::mentions(&id.me));
    let groups = groups::KnownGroups::default();
    // Before the actor: the menu's «➕ Добавить устройство» asks the roster
    // worker too (TASK-074).
    let (roster_tx, roster_rx) = handoff::channel(outbox.pool.clone());
    let options = slots::Options {
        icons,
        can_delete,
        can_pin,
        status_every: config.telegram_status.then_some(slots::STATUS_EVERY),
        status_forum_only: config.telegram_status_forum_only,
        build,
        release: crate::client::release().map(str::to_owned),
        gather_quiet: slots::GATHER_QUIET,
        gather_max: slots::GATHER_MAX,
        inbound_settle: slots::INBOUND_SETTLE,
        channel_wait: slots::CHANNEL_WAIT,
        owners,
        menu: true,
        mentions,
        groups: groups.clone(),
        // TASK-081: the members added from the menu, and the devices of a
        // removed one to revoke.
        allowlist: config.allowlist.clone(),
        devices: Some(devices.clone()),
        // TASK-074: the devices tab's join line and the hub tab's 429s.
        roster: Some(roster_tx.clone()),
        floods: Some(api.floods()),
        ..slots::Options::default()
    };
    let mut slots = Slots::new(registry, registry_store, outbox.clone(), options);
    let answer_pool = slots.stop_admission(answers);
    let permission_asks = slots.permission_asks();
    // TASK-128: only a usable private state directory turns attachments on.
    let attachment_asks = slots.attachment_asks(config.state_dir.clone());
    let question_asks = slots.question_asks();
    let transcript_asks = slots.transcript_asks();
    // TASK-101: the frontend links of both listeners. `links` counts the
    // attached ones; the slots actor reads working sessions while any is.
    let names = front::Names::default();
    let front = front::Front {
        uploads: Arc::default(),
        fleet: slots.fleet_asks(),
        devices: devices.clone(),
        allowlist: config.allowlist.clone(),
        names: names.clone(),
        links: slots.front_links(),
        cap: Arc::new(Semaphore::new(front::MAX_FRONT_LINKS)),
        heartbeat: crate::wire::Heartbeat::default(),
        // TASK-102: transcript reads and watches.
        items: slots.item_asks(),
        unread: Some(slots.unread_asks()),
        watches: slots.watches(),
        live: slots.live_pages(),
        counters: slots.item_counters(),
        // TASK-107: prompts, permission decisions and question answers.
        actions: slots.action_asks(),
        // TASK-128: private downloadable attachments of a selected session.
        attachments: attachment_asks,
    };
    slots.fetch_files(api.clone());
    // TASK-085: voice messages to text, when the helper and its model are
    // here (the hub image has them). Paths are never logged.
    match &config.voice {
        Some(files) if files.present() => {
            slots.recognize_voices(
                api.clone(),
                Arc::new(voice::Helper::new(
                    files.helper.clone(),
                    files.model.clone(),
                    voice::VOICE_TIMEOUT,
                )),
            );
            info!("voice recognition on");
        }
        Some(_) => warn!("voice recognition off: helper or model missing"),
        None => info!("voice recognition off"),
    }
    let startup = slots.bootstrap(identity.is_none(), api.gate.clone());
    if let Some(id) = &identity {
        slots.look_up_groups(Arc::new(groups::BotLookup::new(api.clone(), id.me.id)));
    }
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = handoff::channel(outbox.pool.clone());
    let (agents_tx, agents_rx) = mpsc::channel(256);
    let (hooks_tx, hooks_rx) = mpsc::channel(256);
    tokio::spawn(ingress::serve_reply_agents(
        agent_listener,
        devices.clone(),
        agents_tx,
        Some(front.clone()),
        answer_pool.clone(),
        crate::wire::Heartbeat::default(),
    ));
    tokio::spawn(ingress::serve_admitted(
        hook_listener,
        devices.clone(),
        hooks_tx,
        answer_pool,
        Some((permission_asks, question_asks)),
    ));
    if let Some(ws) = &config.front_ws {
        serve_front_ws(ws, &config.state_dir, front, web).await?;
    }
    let panel = panel.map(|bot| {
        bot.start(
            &mut slots,
            control_tx.clone(),
            config.allowlist.clone(),
            devices.clone(),
            join.clone(),
        )
    });
    let actor = tokio::spawn(slots.run_admitted(agents_rx, hooks_rx, control_rx));

    let mut stop = std::pin::pin!(stop_requested(stop_on_stdin));
    let serve = async {
        let me = match identity {
            Some(identity) => identity.me,
            None => tokio::select! {
                () = &mut stop => return Ok(()),
                result = bootstrap::resume_identity(api.clone(), &startup) => result?,
            },
        };
        info!(
            build = running_build
                .as_deref()
                .map_or_else(|| "?".to_owned(), crate::client::short),
            release = crate::client::release().unwrap_or("-"),
            "hub started, polling"
        );

        // Topics in private chats (TASK-063): Threaded Mode of the bot in
        // @BotFather. Each chat is paced on its own, each group too (TASK-069).
        let private = !separated && me.has_topics_enabled;
        if separated {
            info!("work bot is group-only, no private session topics");
        } else if private {
            info!(
                "the bot has topics in private chats: sessions show in their owner's private chat too"
            );
            if me.allows_users_to_create_topics {
                warn!(
                    "users may create and delete topics in their private chat with the bot; turn that off in @BotFather (Threaded Mode)"
                );
            }
            if config.allowlist.owners_len() > 1 {
                info!(
                    "several allowed users: a device shows in the private chat of who ran its /join, else of the first allowed user"
                );
            }
        } else {
            warn!(
                "the bot has no topics in private chats (Threaded Mode in @BotFather); sessions show in the group only"
            );
        }
        tokio::spawn(commands::serve_queued(
            commands_rx,
            outbox.clone(),
            Arc::new(commands::Asks(transcript_asks, Some(control_tx.clone()))),
            me.username.clone(),
        ));
        tokio::spawn(roster::serve_queued(
            roster_rx,
            outbox,
            devices.clone(),
            join,
            me.username.clone(),
            config.allowlist.clone(),
        ));
        // Owners' display names for their frontend links (TASK-101).
        let mut route = route_inbound(&commands_tx, &roster_tx, &control_tx, me.id, default_group);
        let allowlist = config.allowlist.clone();
        let handle = move |routed: Routed| {
            if separated && match &routed {
                Routed::Input(input) => roster::is_command(input),
                Routed::Callback(input) => roster::is_callback(input),
                _ => false,
            } {
                // In panel mode enrollment codes only belong in the owner's
                // management chat. Never forward a /join token to a session.
                return;
            }
            front::note_name(&names, &allowlist, &routed);
            route(routed)
        };
        let group_check = bootstrap::resume_group(&api, &startup, default_group, me.id, rights.is_some());
        let polling = updates::poll_until(
            api.as_ref(),
            &groups,
            &config.allowlist,
            private,
            &offsets,
            handle,
            &mut stop,
        );
        tokio::pin!(polling);
        tokio::select! {
            () = &mut polling => {},
            () = group_check => polling.await,
        }
        Ok::<_,anyhow::Error>(())
    }.await;
    if let Some(panel) = panel {
        panel.stop().await;
    }
    // Behind every message the poll already handed over.
    let _ = control_tx.send(Control::Stop);
    match tokio::time::timeout(STOP_TIMEOUT, actor).await {
        Ok(Ok(())) => info!("hub stopped"),
        Ok(Err(_)) => warn!("slot actor failed; the registry may miss the last changes"),
        Err(_) => warn!("slot actor did not stop in time; the registry may miss the last changes"),
    }
    api.gate.flush().await;
    serve
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::sync::Notify;

    use super::*;
    use api::Message;
    use commands::{Prepared, TranscriptCommand, TranscriptSource};
    use scheduler::{BucketConfig, Delivery, Op, Outcome, Scheduler, Transport};
    use testdir::TempDir;
    use updates::UpdateSource;

    const CHAT: i64 = -1000000000001;
    const GROUP: Chat = Chat::Group(GroupChat::of(CHAT));
    const ALLOWED: i64 = 1001;
    /// The bot's own user id (`getMe`).
    const BOT: i64 = 4242;
    const SESSION: &str = "5e551017-0000-4000-8000-000000000001";

    /// One command per call, then an idle long poll; counts calls.
    struct Batches {
        calls: AtomicUsize,
        polled_twice: Notify,
    }

    impl UpdateSource for Batches {
        async fn get_updates(&self, _: Option<i64>, _: Duration) -> Result<Vec<Value>, ApiError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let text = match call {
                0 => "/brief",
                1 => "/full",
                _ => {
                    self.polled_twice.notify_one();
                    return std::future::pending().await;
                }
            };
            Ok(vec![json!({ "update_id": call + 1, "message": {
                "message_id": call + 10, "date": 1, "text": text,
                "from": { "id": ALLOWED, "is_bot": false, "first_name": "x" },
                "chat": { "id": CHAT, "type": "supergroup", "is_forum": true },
            }})])
        }
    }

    /// Holds each command until the test lets it through, like an agent
    /// that takes its time; then renders `jsonl`.
    struct Gated {
        gate: tokio::sync::Mutex<mpsc::UnboundedReceiver<()>>,
        jsonl: String,
    }

    impl TranscriptSource for Gated {
        async fn prepare(&self, _: chat::Place, command: TranscriptCommand) -> Prepared {
            let _ = self.gate.lock().await.recv().await;
            let turns = transcript::parse(&self.jsonl);
            let body = match command.view {
                commands::View::Brief => transcript::render_brief(&turns),
                commands::View::Full => transcript::render_full(&turns),
            };
            commands::transcript_reply(&command, SESSION, body)
        }
    }

    #[derive(Default)]
    struct Sent(Mutex<Vec<String>>);

    impl Transport for Sent {
        async fn execute(&self, op: &Op) -> Delivery {
            if let Op::Send { text, .. } = op {
                self.0.lock().unwrap().push(text.clone());
            }
            Ok(Outcome::Sent(Message::default()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_command_does_not_hold_up_polling() {
        let dir = TempDir::new("hub-slow-command");
        let jsonl = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";
        let (open_gate, gate) = mpsc::unbounded_channel();
        let sent = Arc::new(Sent::default());
        let (scheduler, outbox) = Scheduler::new(sent.clone(), BucketConfig::default());
        tokio::spawn(scheduler.run());
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let source = Arc::new(Gated {
            gate: tokio::sync::Mutex::new(gate),
            jsonl: jsonl.to_owned(),
        });
        tokio::spawn(commands::serve(commands_rx, outbox, source, None));

        let source = Arc::new(Batches {
            calls: AtomicUsize::new(0),
            polled_twice: Notify::new(),
        });
        let store = Arc::new(OffsetStore::open(dir.path()).unwrap());
        let polling = {
            let (source, store) = (source.clone(), store.clone());
            tokio::spawn(async move {
                let allowlist: config::Allowlist = [ALLOWED].into_iter().collect();
                let groups = groups::KnownGroups::of([GroupChat::of(CHAT)]);
                let (control_tx, _control_rx) = mpsc::unbounded_channel();
                let (roster_tx, _roster_rx) = mpsc::unbounded_channel();
                updates::poll(
                    source.as_ref(),
                    &groups,
                    &allowlist,
                    &store,
                    route_inbound(
                        &commands_tx,
                        &roster_tx,
                        &control_tx,
                        BOT,
                        GroupChat::of(CHAT),
                    ),
                )
                .await;
            })
        };

        // The first command is stuck in its source, yet both batches were
        // fetched and the offset saved past them.
        tokio::time::timeout(Duration::from_secs(10), source.polled_twice.notified())
            .await
            .expect("poll kept going while a command was stuck");
        assert_eq!(store.load(), Some(3));
        assert!(sent.0.lock().unwrap().is_empty());

        open_gate.send(()).unwrap();
        open_gate.send(()).unwrap();
        let answered = async {
            while sent.0.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), answered)
            .await
            .expect("both commands answered");
        let turns = transcript::parse(jsonl);
        let want = [
            transcript::render_brief(&turns),
            transcript::render_full(&turns),
        ];
        assert_eq!(*sent.0.lock().unwrap(), want);
        polling.abort();
    }

    #[test]
    fn messages_go_to_the_slot_actor_and_commands_do_not() {
        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        let (roster_tx, mut roster_rx) = mpsc::unbounded_channel();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let input = |text: &str| Inbound {
            display_name: None,
            chat: GROUP,
            sender: crate::hub::chat::PrivateChat::of_user(1001),
            message_id: 5,
            thread_id: Some(100),
            text: Some(text.to_owned()),
            reply_to: None,
            quote: None,
            forwarded: false,
            media: None,
            from_name: None,
            from_username: false,
            author: None,
            reply_from: None,
        };
        let mut route = route_inbound(
            &commands_tx,
            &roster_tx,
            &control_tx,
            BOT,
            GroupChat::of(CHAT),
        );
        route(Routed::Input(input("hello")));
        route(Routed::Input(input("/brief 2")));
        // `/devices` is the device list's in General, the session's in a
        // topic; so are its buttons, wherever they are.
        route(Routed::Input(Inbound {
            thread_id: None,
            ..input("/devices")
        }));
        route(Routed::Input(input("/devices")));
        route(Routed::Input(Inbound {
            thread_id: None,
            ..input("/join")
        }));
        route(Routed::Callback(updates::CallbackInput {
            chat: Some(GROUP),
            query_id: "d".to_owned(),
            data: Some("dev:n".to_owned()),
            message_id: Some(8),
            thread_id: None,
            from_name: None,
            display_name: None,
            sender: PrivateChat::of_user(ALLOWED),
        }));
        route(Routed::Input(Inbound {
            text: None,
            ..input("")
        }));
        let press = updates::CallbackInput {
            chat: Some(GROUP),
            query_id: "q".to_owned(),
            data: Some("allow:abcde".to_owned()),
            message_id: Some(9),
            thread_id: None,
            from_name: None,
            display_name: None,
            sender: PrivateChat::of_user(ALLOWED),
        };
        route(Routed::Callback(press.clone()));
        // TASK-081: a forward in a private General and an invite are the
        // slot actor's.
        let forward = updates::ForwardInput {
            chat: PrivateChat::of_user(ALLOWED),
            message_id: 12,
            origin: updates::Origin::Hidden,
        };
        route(Routed::Forward(forward.clone()));
        let start = json!({ "update_id": 1, "message": {
            "message_id": 13, "date": 1, "text": "/start inv_AbCdEfGhIjKlMnOpQr-_09",
            "from": { "id": 5005, "is_bot": false, "first_name": "x" },
            "chat": { "id": 5005, "type": "private" },
        }});
        let (_, mut routed) = updates::route_batch_with(
            vec![start],
            None,
            &groups::KnownGroups::default(),
            &config::Allowlist::default(),
            true,
        );
        let Routed::Invite(invite) = routed.remove(0) else {
            panic!("an invite");
        };
        route(Routed::Invite(invite.clone()));
        for kind in [ServiceKind::TopicCreated, ServiceKind::TopicClosed] {
            route(Routed::Service(updates::ServiceMessage {
                chat: GROUP,
                kind,
                message_id: 9,
                thread_id: Some(100),
                from: Some(BOT),
            }));
        }
        // Pins of the status message by a person (allowlisted or not) or
        // by nobody known stay; only the bot's own pin notice goes on.
        for from in [Some(ALLOWED), Some(BOT + 1), None, Some(BOT)] {
            route(Routed::Service(updates::ServiceMessage {
                chat: GROUP,
                kind: ServiceKind::Pinned(1000),
                message_id: 11,
                thread_id: Some(100),
                from,
            }));
        }
        drop(route);
        assert_eq!(
            commands_rx.try_recv().unwrap().text.as_deref(),
            Some("/brief 2")
        );
        assert!(commands_rx.try_recv().is_err());
        assert!(matches!(
            roster_rx.try_recv().unwrap(),
            roster::Input::Command(Inbound {
                thread_id: None,
                ..
            })
        ));
        assert!(matches!(
            roster_rx.try_recv().unwrap(),
            roster::Input::Command(Inbound { text: Some(text), thread_id: None, .. }) if text == "/join"
        ));
        assert!(matches!(
            roster_rx.try_recv().unwrap(),
            roster::Input::Press(updates::CallbackInput {
                message_id: Some(8),
                ..
            })
        ));
        assert!(roster_rx.try_recv().is_err());
        assert_eq!(
            control_rx.try_recv().unwrap(),
            Control::Message(input("hello"))
        );
        assert_eq!(
            control_rx.try_recv().unwrap(),
            Control::Message(input("/devices"))
        );
        assert!(matches!(
            control_rx.try_recv().unwrap(),
            Control::Message(Inbound { text: None, .. })
        ));
        assert_eq!(control_rx.try_recv().unwrap(), Control::Callback(press));
        assert_eq!(control_rx.try_recv().unwrap(), Control::Forward(forward));
        assert_eq!(control_rx.try_recv().unwrap(), Control::Invite(invite));
        assert_eq!(
            control_rx.try_recv().unwrap(),
            Control::Pinned {
                chat: GROUP,
                message_id: 11,
                pinned: 1000
            }
        );
        assert!(
            control_rx.try_recv().is_err(),
            "other service messages are not input"
        );
    }

    /// TASK-069: `/join` and `/devices` in General are the device list's
    /// only in a private chat and the default group; in another group they
    /// go to the slot actor (which answers nothing in General). Membership
    /// changes and `/connect` go to the slot actor.
    #[test]
    fn the_device_list_answers_only_in_private_chats_and_the_default_group() {
        let (commands_tx, _commands_rx) = mpsc::unbounded_channel();
        let (roster_tx, mut roster_rx) = mpsc::unbounded_channel();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let other = Chat::Group(GroupChat::of(CHAT - 1));
        let private = Chat::Private(PrivateChat::of_user(ALLOWED));
        let join = |chat: Chat| Inbound {
            display_name: None,
            chat,
            sender: PrivateChat::of_user(ALLOWED),
            message_id: 5,
            thread_id: None,
            text: Some("/join".to_owned()),
            reply_to: None,
            quote: None,
            forwarded: false,
            media: None,
            from_name: None,
            from_username: false,
            author: None,
            reply_from: None,
        };
        let member = updates::MemberUpdate {
            chat: GroupChat::of(CHAT - 1),
            supergroup: true,
            title: None,
            is_forum: true,
            member: ChatMember::default(),
            by_allowed: true,
            by: Some(PrivateChat::of_user(ALLOWED)),
        };
        let connect = updates::ConnectInput {
            chat: GroupChat::of(CHAT - 1),
            supergroup: true,
            title: None,
            is_forum: true,
            thread_id: None,
            target: None,
            sender: PrivateChat::of_user(ALLOWED),
        };
        let mut route = route_inbound(
            &commands_tx,
            &roster_tx,
            &control_tx,
            BOT,
            GroupChat::of(CHAT),
        );
        route(Routed::Input(join(other)));
        route(Routed::Input(join(GROUP)));
        route(Routed::Input(join(private)));
        route(Routed::Member(member.clone()));
        route(Routed::Connect(connect.clone()));
        drop(route);
        for chat in [GROUP, private] {
            assert!(matches!(
                roster_rx.try_recv().unwrap(),
                roster::Input::Command(Inbound { chat: to, .. }) if to == chat
            ));
        }
        assert!(roster_rx.try_recv().is_err());
        assert_eq!(
            control_rx.try_recv().unwrap(),
            Control::Message(join(other))
        );
        assert_eq!(control_rx.try_recv().unwrap(), Control::Member(member));
        assert_eq!(control_rx.try_recv().unwrap(), Control::Connect(connect));
        assert!(control_rx.try_recv().is_err());
    }

    fn member(status: &str, topics: bool) -> ChatMember {
        ChatMember {
            status: status.to_owned(),
            can_manage_topics: topics,
            can_delete_messages: true,
            can_pin_messages: true,
            is_member: false,
        }
    }

    #[test]
    fn icons_come_only_from_a_successful_lookup() {
        let failed = checked_icons(Err(ApiError::Telegram {
            code: 500,
            description: "Internal Server Error".to_owned(),
        }));
        assert!(failed.is_err());
        let sticker = |id: &str| Sticker {
            custom_emoji_id: Some(id.to_owned()),
            ..Sticker::default()
        };
        let offered = vec![sticker("4"), sticker("3"), sticker("2"), sticker("1")];
        let icons = checked_icons(Ok(offered)).unwrap();
        assert_eq!(icons.alive.as_deref(), Some("1"));
        assert_eq!(icons.no_channel.as_deref(), Some("4"));
        assert!(checked_icons(Ok(vec![sticker("1")])).is_err());
    }

    #[test]
    fn health_probes_a_wildcard_listener_on_loopback() {
        let probe = |addr: &str| probe_target(addr.parse().unwrap()).to_string();
        assert_eq!(probe("0.0.0.0:47292"), "127.0.0.1:47292");
        assert_eq!(probe("[::]:47291"), "[::1]:47291");
        assert_eq!(probe("100.64.0.7:5"), "100.64.0.7:5");
        assert_eq!(probe("127.0.0.1:47292"), "127.0.0.1:47292");
    }

    /// TASK-101 Q6: the frontend WebSocket is probed only when it is set.
    #[test]
    fn health_probes_the_frontend_websocket_only_when_set() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let defaults = vec![config::DEFAULT_AGENT_LISTEN, config::DEFAULT_HOOK_LISTEN];
        assert_eq!(health_targets(env(&[])), defaults);
        assert_eq!(
            health_targets(env(&[(FRONT_WS_LISTEN_VAR, "not an address")])),
            defaults
        );
        assert_eq!(
            health_targets(env(&[
                (AGENT_LISTEN_VAR, "0.0.0.0:5000"),
                (FRONT_WS_LISTEN_VAR, " 0.0.0.0:8443 "),
            ])),
            vec![
                "0.0.0.0:5000".parse().unwrap(),
                config::DEFAULT_HOOK_LISTEN,
                "0.0.0.0:8443".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn missing_manage_topics_is_a_startup_error() {
        assert_eq!(check_topic_rights(&member("administrator", true)), Ok(()));
        assert_eq!(check_topic_rights(&member("creator", false)), Ok(()));
        assert_eq!(
            check_topic_rights(&member("administrator", false)),
            Err(RightsError::NoManageTopics)
        );
        for status in ["member", "restricted", "left", "kicked", ""] {
            assert_eq!(
                check_topic_rights(&member(status, false)),
                Err(RightsError::NotAdmin(status.to_owned()))
            );
        }
        let message = RightsError::NoManageTopics.to_string();
        assert!(message.contains("can_manage_topics"));
    }
}
