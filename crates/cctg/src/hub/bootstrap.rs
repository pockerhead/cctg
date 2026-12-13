//! Bootstrap probes share the ordinary HTTP admission gate. A deferred
//! probe never means "no private topics" or "the group was left".
use super::{
    ApiError, BotApi, Chat, GroupChat, Icons, START_TRIES, api, check_topic_rights, checked_icons,
    flood, slots, updates,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep_until};
use tracing::warn;

#[derive(Debug)]
pub(super) struct Identity {
    pub me: api::User,
    pub icons: Icons,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Rights {
    pub delete: bool,
    pub pin: bool,
}

#[derive(Debug)]
pub(super) enum Verified {
    Bot(Identity, Arc<BotApi>),
    Group(Rights),
    Title(String),
}

pub(super) fn mentions(me: &api::User) -> Option<slots::MentionBot> {
    me.username.clone().map(|username| slots::MentionBot {
        id: me.id,
        username,
    })
}

// None is a hold (including a storage fault), never an authentication result.
pub(super) async fn identify(api: &BotApi) -> anyhow::Result<Option<Identity>> {
    let api = api.verifier();
    let mut tries = 0;
    let me = loop {
        match api.get_me().await {
            Ok(me) if me.is_bot && api.gate.matches(me.id) => break me,
            Ok(_) => anyhow::bail!("getMe returned a different bot identity"),
            Err(e) if flood::retry_at(&e).is_some() => return Ok(None),
            Err(ApiError::Http(_)) if tries < START_TRIES => {
                tries += 1;
                warn!(tries, "getMe failed; trying again");
                tokio::time::sleep(Duration::from_secs(tries)).await;
            }
            Err(_) => anyhow::bail!("getMe failed; check CCTG_BOT_TOKEN"),
        }
    };
    let lookup = api.get_forum_topic_icon_stickers().await;
    if lookup.as_ref().err().and_then(flood::retry_at).is_some() {
        return Ok(None);
    }
    let icons = checked_icons(lookup)?;
    Ok(Some(Identity { me, icons }))
}

pub(super) async fn rights(
    api: &BotApi,
    group: GroupChat,
    id: i64,
) -> anyhow::Result<Option<Rights>> {
    let member = match api.verifier().get_chat_member(Chat::Group(group), id).await {
        Ok(member) => member,
        Err(e) if flood::retry_at(&e).is_some() => return Ok(None),
        Err(_) => anyhow::bail!(
            "getChatMember for the bot failed; check CCTG_CHAT_ID and that the bot is in the group"
        ),
    };
    check_topic_rights(&member)?;
    let delete = member.status == "creator" || member.can_delete_messages;
    let pin = member.status == "creator" || member.can_pin_messages;
    if !delete {
        warn!("the bot lacks can_delete_messages; forum service messages will stay visible");
    }
    if !pin {
        warn!("the bot lacks can_pin_messages; old undeletable pinned status messages stay pinned");
    }
    Ok(Some(Rights { delete, pin }))
}

pub(super) async fn resume_identity(
    api: Arc<BotApi>,
    actor: &slots::Bootstrap,
) -> anyhow::Result<api::User> {
    loop {
        sleep_until(api.gate.ready(None, Instant::now()).at).await;
        if let Some(identity) = identify(&api).await? {
            let me = identity.me.clone();
            actor.apply(Verified::Bot(identity, api.clone())).await?;
            api.gate.verified(None);
            return Ok(me);
        }
    }
}

/// The default forum's right is mandatory, its name is not. Keep other
/// destinations live even if the deferred rights check fails permanently.
pub(super) async fn resume_group(
    api: &BotApi,
    actor: &slots::Bootstrap,
    group: GroupChat,
    id: i64,
    mut checked: bool,
) {
    let chat = Chat::Group(group);
    while !checked {
        sleep_until(api.gate.ready(Some(chat), Instant::now()).at).await;
        match rights(api, group, id).await {
            Ok(None) => continue,
            Ok(Some(rights)) => {
                if actor.apply(Verified::Group(rights)).await.is_err() {
                    return;
                }
                api.gate.verified(Some(group));
                checked = true;
            }
            Err(_) => {
                warn!("deferred group verification failed; default group delivery remains blocked");
                return;
            }
        }
    }
    loop {
        match api.get_chat(chat).await {
            Err(e) => match flood::retry_at(&e) {
                Some(at) => sleep_until(at).await,
                None => {
                    warn!("getChat failed; keeping the previous group name");
                    return;
                }
            },
            Ok(info) => {
                if let Some(title) = info.title.as_deref().and_then(updates::group_title) {
                    let _ = actor.apply(Verified::Title(title)).await;
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
