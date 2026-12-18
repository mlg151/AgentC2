//! Authorization against the deployed `remote-access.json` format.
//! Invitation export is opt-in and never writes the copied access state.

mod invitation;
pub use invitation::{Invitation, InvitationLink};
pub(crate) use invitation::{PendingInvitation, hash, new_token};

use http::{HeaderMap, header};
use serde::{Deserialize, de::IgnoredAny};
use subtle::ConstantTimeEq;
use url::{Host, Position, Url};

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Transport {
    #[default]
    Https,
    TailnetHttp,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    pub expires_at: u64,
    pub(crate) secret_hash: String,
}

#[derive(Deserialize)]
struct Saved {
    enabled: bool,
    port: u16,
    url: String,
    #[serde(default)]
    transport: Transport,
    devices: Vec<Device>,
    // The v1 request ledger is not interpreted or changed by authorization.
    #[serde(rename = "requests")]
    _requests: Vec<IgnoredAny>,
}

#[derive(Clone)]
pub struct AccessState {
    origin: Option<(Url, String)>,
    port: u16,
    transport: Transport,
    devices: Vec<Device>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError {
    InvalidConfig,
    InvalidOrigin,
    NotPaired,
}

impl AccessState {
    pub fn parse(json: &[u8]) -> Result<Self, AccessError> {
        let saved: Saved = serde_json::from_slice(json).map_err(|_| AccessError::InvalidConfig)?;
        if saved.port < 1024 {
            return Err(AccessError::InvalidConfig);
        }
        let origin = if saved.url.is_empty() {
            None
        } else {
            Some((
                parse_origin(&saved.url, saved.transport).ok_or(AccessError::InvalidConfig)?,
                saved.url,
            ))
        };
        Ok(Self {
            origin: origin.filter(|_| saved.enabled),
            port: saved.port,
            transport: saved.transport,
            devices: saved.devices,
        })
    }

    pub fn enabled(&self) -> bool {
        self.origin.is_some()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn cookie_name(&self) -> &'static str {
        match self.transport {
            Transport::Https => "__Host-agenthq",
            Transport::TailnetHttp => "agenthq-tailnet",
        }
    }

    pub(crate) fn configured_origin(&self) -> Option<String> {
        self.origin
            .as_ref()
            .map(|(url, _)| url.origin().ascii_serialization())
    }

    pub(crate) fn restore_preview_device(&mut self, device: Device) -> Result<(), AccessError> {
        if self
            .devices
            .iter()
            .any(|saved| saved.id == device.id || saved.secret_hash == device.secret_hash)
        {
            return Err(AccessError::InvalidConfig);
        }
        self.devices.push(device);
        Ok(())
    }

    /// Record a device paired during this run so it authorizes and counts
    /// toward the limit like any stored device. A repeat identity is kept
    /// once; the persisted set stays the source of truth across restarts.
    pub(crate) fn add_device(&mut self, device: Device) {
        if !self.devices.iter().any(|known| known.id == device.id) {
            self.devices.push(device);
        }
    }

    pub(crate) fn devices(&self) -> &[Device] {
        &self.devices
    }

    pub(crate) fn device_ids(&self) -> impl Iterator<Item = &str> {
        self.devices.iter().map(|device| device.id.as_str())
    }

    pub(crate) fn active_devices(&self, now_ms: u64) -> impl Iterator<Item = &str> {
        self.devices
            .iter()
            .filter(move |device| device.expires_at > now_ms)
            .map(|device| device.id.as_str())
    }

    pub(crate) fn clear_cookie(&self) -> &'static str {
        match self.transport {
            Transport::Https => {
                "__Host-agenthq=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure"
            }
            Transport::TailnetHttp => {
                "agenthq-tailnet=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
            }
        }
    }

    /// Call for all routes, including assets. Require Origin for mutations
    /// and WebSocket upgrades. The effective Host must match the public URL.
    pub fn check_origin(
        &self,
        headers: &HeaderMap,
        require_origin: bool,
    ) -> Result<(), AccessError> {
        let (origin, _) = self.origin.as_ref().ok_or(AccessError::InvalidOrigin)?;
        let mut hosts = headers.get_all(header::HOST).iter();
        let mut origins = headers.get_all(header::ORIGIN).iter();
        let expected_host = &origin[Position::BeforeHost..Position::AfterPort];
        if headers.contains_key("tailscale-funnel-request")
            || hosts.next().is_none_or(|host| host != expected_host)
            || hosts.next().is_some()
            || origins.next().map_or(require_origin, |value| {
                value != origin.origin().ascii_serialization().as_str()
            })
            || origins.next().is_some()
        {
            return Err(AccessError::InvalidOrigin);
        }
        Ok(())
    }

    /// Authenticate only after validating the request origin. The cookie is
    /// hashed as its ASCII text, not as decoded base64url bytes.
    pub fn authorize(
        &self,
        headers: &HeaderMap,
        require_origin: bool,
        now_ms: u64,
    ) -> Result<&Device, AccessError> {
        self.check_origin(headers, require_origin)?;
        let mut matches = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|part| part.trim().split_once('='))
            .filter_map(|(name, secret)| (name == self.cookie_name()).then_some(secret));
        let secret = matches.next().ok_or(AccessError::NotPaired)?;
        if matches.next().is_some() || !valid_token(secret) {
            return Err(AccessError::NotPaired);
        }
        let hash = hash(secret);
        self.devices
            .iter()
            .find(|device| {
                device.expires_at > now_ms
                    && bool::from(device.secret_hash.as_bytes().ct_eq(hash.as_bytes()))
            })
            .ok_or(AccessError::NotPaired)
    }
}

pub(crate) fn valid_token(secret: &str) -> bool {
    secret.len() == 43
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn parse_origin(text: &str, transport: Transport) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    match (transport, url.scheme(), url.host()) {
        (Transport::Https, "https", Some(Host::Domain(host))) if host.ends_with(".ts.net") => {
            Some(url)
        }
        (Transport::TailnetHttp, "http", Some(Host::Ipv4(host)))
            if matches!(host.octets(), [100, 64..=127, _, _]) =>
        {
            Some(url)
        }
        _ => None,
    }
}
