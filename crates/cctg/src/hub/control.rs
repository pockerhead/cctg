//! An optional, separately authenticated Telegram client. It has no group
//! membership, session input path or access to the primary bot's poll offset.
use super::config::Allowlist;
use super::flood::{self, Class};
use super::handoff::Sink;
use super::{
    BotApi, Config, Control, Devices, Limits, OffsetStore, Outbox, Routed, Slots, groups, handoff,
    roster, updates,
};
use anyhow::Context;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

pub(super) struct Bot {
    api: Arc<BotApi>,
    offsets: OffsetStore,
    outbox: Outbox,
}

pub(super) struct Running {
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    pub(super) async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

impl Bot {
    pub(super) async fn open(
        config: &Config,
        groups: Limits,
        private: Limits,
    ) -> anyhow::Result<Option<Self>> {
        let Some(token) = &config.control_token else {
            return Ok(None);
        };
        let api = Arc::new(
            BotApi::configured(
                &config.api_url,
                token,
                config.proxy.as_ref(),
                config.flood_scope,
                groups,
                private,
            )?
            .restrict(Class::Private),
        );
        let path = config
            .state_dir
            .join("control")
            .join(api.gate.bot_key().0.to_string());
        let offsets =
            OffsetStore::open(&path).context("cannot open the control bot offset store")?;
        api.gate.load(&path).await;
        let outbox = Outbox::per_chat(api.clone(), groups, private);
        Ok(Some(Self {
            api,
            offsets,
            outbox,
        }))
    }

    pub(super) fn id(&self) -> u64 {
        self.api.gate.bot_key().0
    }

    pub(super) fn start(
        self,
        actor: &mut Slots,
        control: mpsc::UnboundedSender<Control>,
        allowlist: Allowlist,
        devices: Devices,
        join: roster::JoinInfo,
    ) -> Running {
        let (stop, mut shutdown) = oneshot::channel();
        let (tx, rx) = handoff::channel(self.outbox.pool.clone());
        actor.control_panel(self.outbox.clone(), tx.clone());
        let task = tokio::spawn(async move {
            let client = self.api.as_ref();
            // The work bot may be waiting in resume_identity for hours.
            // Likewise a blocked control bot must never stall group work.
            let user = loop {
                let retry = tokio::select! {
                    _ = &mut shutdown => break None,
                    result = client.get_me() => match result {
                        Ok(me) if me.is_bot && client.gate.matches(me.id) => break Some(me),
                        Ok(_) => {
                            tracing::error!("control bot identity mismatch, polling disabled");
                            break None;
                        }
                        Err(error) => {
                            tracing::warn!("control bot verification deferred");
                            flood::retry_at(&error).unwrap_or_else(|| Instant::now()+Duration::from_secs(30))
                        }
                    }
                };
                tokio::select! {
                    _ = &mut shutdown => break None,
                    () = sleep_until(retry) => {}
                }
            };
            if let Some(user) = user {
                let _ = control.send(Control::PanelReady(user.username.clone()));
                let worker = tokio::spawn(roster::serve_queued(
                    rx,
                    self.outbox,
                    devices,
                    join,
                    user.username,
                    allowlist.clone(),
                ));
                let handle = |item: Routed| match item {
                    Routed::Input(input)
                        if input.thread_id.is_none()
                            && input.chat == super::Chat::Private(input.sender)
                            && !input.forwarded
                            && input.media.is_none() =>
                    {
                        if roster::is_command(&input) {
                            let _ = tx.send(roster::Input::Command(input));
                        } else {
                            let _ = control.send(Control::Message(input));
                        }
                    }
                    Routed::Callback(input)
                        if input.thread_id.is_none()
                            && input.chat == Some(super::Chat::Private(input.sender))
                            && input.message_id.is_some() =>
                    {
                        if roster::is_callback(&input) {
                            let _ = tx.send(roster::Input::Press(input));
                        } else {
                            let _ = control.send(Control::Callback(input));
                        }
                    }
                    Routed::Forward(input) => {
                        let _ = control.send(Control::Forward(input));
                    }
                    Routed::Invite(input) => {
                        let _ = control.send(Control::Invite(input));
                    }
                    _ => {}
                };
                tracing::info!("control bot ready, serving private management commands");
                updates::poll_until(
                    client,
                    &groups::KnownGroups::default(),
                    &allowlist,
                    true,
                    &self.offsets,
                    handle,
                    async {
                        let _ = shutdown.await;
                    },
                )
                .await;
                worker.abort();
                let _ = worker.await;
            }
            client.gate.flush().await;
        });
        Running { stop, task }
    }
}
