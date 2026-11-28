use core::net::IpAddr;
use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq)]
pub struct JoinLink {
    pub agent: Option<String>,
    pub hook: Option<String>,
    pub pin: Option<String>,
    pub ws: Option<String>,
    pub code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    BadLink,
    Version,
    NoPin,
    InsecureWs,
}

pub fn parse_link(text: &str) -> Result<JoinLink, LinkError> {
    let pairs = text
        .trim()
        .strip_prefix("cctg://join?")
        .ok_or(LinkError::BadLink)?;
    let mut link = JoinLink {
        agent: None,
        hook: None,
        pin: None,
        ws: None,
        code: String::new(),
    };
    let mut version = None;
    for pair in pairs.split('&') {
        let (key, value) = pair.split_once('=').ok_or(LinkError::BadLink)?;
        let value = percent_decode(value)?;
        match percent_decode(key)?.as_str() {
            "v" => version = Some(value),
            "agent" => link.agent = Some(value),
            "hook" => link.hook = Some(value),
            "pin" => link.pin = Some(value),
            "ws" => link.ws = Some(value),
            "code" => link.code = value,
            _ => {}
        }
    }
    if version.as_deref() != Some("1") {
        return Err(LinkError::Version);
    }
    if link.code.is_empty() {
        return Err(LinkError::BadLink);
    }
    Ok(link)
}

fn percent_decode(value: &str) -> Result<String, LinkError> {
    let mut input = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = input.next() {
        let byte = if byte == b'%' {
            let hi = input.next().and_then(hex_digit).ok_or(LinkError::BadLink)?;
            let lo = input.next().and_then(hex_digit).ok_or(LinkError::BadLink)?;
            hi * 16 + lo
        } else {
            byte
        };
        decoded.push(byte);
    }
    String::from_utf8(decoded).map_err(|_| LinkError::BadLink)
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|n| n as u8)
}

/// The host of `host:port` or `[v6]:port`, as in the hub's TLS configuration.
pub fn host_of(addr: &str) -> Option<&str> {
    let (host, port) = match addr.strip_prefix('[') {
        Some(rest) => rest.split_once("]:")?,
        None => addr.rsplit_once(':')?,
    };
    (!host.is_empty() && !port.is_empty() && port.parse::<u16>().is_ok()).then_some(host)
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn is_loopback_addr(addr: &str) -> bool {
    host_of(addr).is_some_and(loopback)
}

impl JoinLink {
    pub fn for_desktop(&self) -> Result<TcpTarget, LinkError> {
        let agent = self
            .agent
            .as_ref()
            .filter(|addr| host_of(addr).is_some())
            .ok_or(LinkError::BadLink)?;
        let hook = self
            .hook
            .as_ref()
            .filter(|addr| host_of(addr).is_some())
            .ok_or(LinkError::BadLink)?;
        if self.pin.is_none() && !(is_loopback_addr(agent) && is_loopback_addr(hook)) {
            return Err(LinkError::NoPin);
        }
        Ok(TcpTarget {
            agent: agent.clone(),
            hook: hook.clone(),
            pin: self.pin.clone(),
        })
    }

    pub fn ws_default(&self, page: Option<&str>) -> Option<String> {
        self.ws.clone().or_else(|| page.map(str::to_owned))
    }
}

pub fn check_ws(url: &str) -> Result<(), LinkError> {
    let (scheme, rest) = url.split_once("://").ok_or(LinkError::InsecureWs)?;
    if !matches!(scheme, "ws" | "wss")
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
        || url.contains(['\\', '#'])
    {
        return Err(LinkError::InsecureWs);
    }
    let (authority, _) = rest.split_once('/').ok_or(LinkError::BadLink)?;
    if authority.is_empty() || authority.contains(['@', '%', '?']) {
        return Err(LinkError::BadLink);
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let (ip, port) = rest.split_once(']').ok_or(LinkError::BadLink)?;
        if ip.parse::<core::net::Ipv6Addr>().is_err()
            || (!port.is_empty() && host_of(authority).is_none())
        {
            return Err(LinkError::BadLink);
        }
        ip
    } else if authority.contains(':') {
        host_of(authority)
            .filter(|host| !host.contains(':'))
            .ok_or(LinkError::BadLink)?
    } else {
        authority
    };
    if scheme == "ws" && !loopback(host) {
        return Err(LinkError::InsecureWs);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpTarget {
    pub agent: String,
    pub hook: String,
    pub pin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Tcp(TcpTarget),
    Ws { url: String },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub target: Target,
    pub frontend_id: String,
    pub display_name: String,
    secret: String,
}

impl fmt::Debug for Saved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Saved")
            .field("frontend_id", &self.frontend_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinError {
    Refused,
    OldHub,
    Unavailable,
    NotFrontend,
    Status(u16),
    Io,
    Timeout,
    BadAnswer,
}

impl Saved {
    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn from_join_answer(target: Target, body: &[u8]) -> Result<Self, JoinError> {
        #[derive(Deserialize)]
        struct Answer {
            device_id: String,
            secret: String,
            #[serde(default)]
            role: String,
            #[serde(default)]
            display_name: Option<String>,
        }
        let answer: Answer = serde_json::from_slice(body).map_err(|_| JoinError::BadAnswer)?;
        if answer.role != "frontend" {
            return Err(JoinError::NotFrontend);
        }
        Self::from_redeemed(
            target,
            answer.device_id,
            answer.secret,
            answer.display_name.unwrap_or_default(),
        )
    }

    pub fn from_redeemed(
        target: Target,
        frontend_id: String,
        secret: String,
        display_name: String,
    ) -> Result<Self, JoinError> {
        let is_hex = |s: &str, len| {
            s.len() == len
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let suffix = secret
            .strip_prefix("cctgf_")
            .and_then(|rest| rest.split_once('_'));
        if !suffix.is_some_and(|(id, tail)| id == frontend_id && is_hex(id, 8) && is_hex(tail, 64))
        {
            return Err(JoinError::BadAnswer);
        }
        Ok(Self {
            target,
            frontend_id,
            display_name,
            secret,
        })
    }
}
