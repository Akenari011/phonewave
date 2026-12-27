//! VoLTE. The modem runs IMS itself; dmail gives it a link-local session, the
//! connection manager it looks for, the phone's properties and the bearer it
//! asks for, then follows its registration. See DESIGN.md, VoLTE.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6, UdpSocket};
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use futures_lite::future;

use crate::config::ImsConfig;
use crate::data::{self, Endpoint, Status};
use crate::netlink::{self, Netlink};
use crate::network;
use crate::qmi::{Client, Error, Kind, Message, service};
use crate::qrtr::{self, Addr, Socket};

const TIMEOUT: Duration = Duration::from_secs(10);
/// Starting a session waits for the network.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// After a failed run.
const RESTART: Duration = Duration::from_secs(60);
/// How long an attempt to register gets. From a fresh start the modem asks
/// for the bearer at once; after a refused bearer or a dmail restart it waited
/// 2, 3, then 5 minutes, longer each time (DESIGN.md, VoLTE).
const ATTEMPT: Duration = Duration::from_secs(600);
/// Between attempts, doubling up to the last.
const FIRST_PAUSE: Duration = Duration::from_secs(30);
const LAST_PAUSE: Duration = Duration::from_secs(180);
/// Backoff before rebuilding an IMS session after registration is lost and
/// no IMS bearer remains.
const RECONNECT_BACKOFF: [Duration; 3] = [
    Duration::from_secs(20),
    Duration::from_secs(60),
    Duration::from_secs(180),
];
/// Brief pause after tearing down an IMS session before calling `Ims::open()`.
const REBUILD_SETTLE: Duration = Duration::from_secs(2);
/// Reject causes that stop packet service: 3GPP TS 24.301, 7, 8 and 14.
const PS_REFUSED: [u8; 3] = [7, 8, 14];

const LINK: &str = "rmnet_ims0";
const LINK_LOCAL_MUX: u8 = 4;
const LINK_LOCAL_APN: &str = "linklocal";
const BEARER_MUX: u8 = 3;
/// Candidate mux IDs for concurrent IMS bearers; avoids rmnet_data0 (1), rmnet_data1 (2) and linklocal (4).
const BEARER_MUX_POOL: &[u8] = &[BEARER_MUX, 5, 6, 7, 8, 9, 10, 11, 12];
const BEARER_APN: &str = "ims";
const NO_PROFILE: u8 = 0xff;
const PROFILE_TYPE_3GPP: u8 = 0;
const PDP_TYPE_IPV4: u8 = 0;
const PDP_TYPE_IPV4V6: u8 = 3;
/// WDS's verbose end reason kind "internal" and its profile/IPv6 reasons.
const VERBOSE_INTERNAL: u16 = 2;
const VERBOSE_IPV6_DISABLED: u16 = 231;
const VERBOSE_INVALID_PROFILE_ID: u16 = 235;
const VERBOSE_CALL_ALREADY_PRESENT: u16 = 236;

const SUBSCRIPTION_NONE: u32 = 0xff;
const IMSA_SUBSCRIPTION_PRIMARY: u32 = 0;
const IMSA_SUBSCRIPTION_SECONDARY: u32 = 1;
const IPV4: u8 = 4;
const IPV6: u8 = 6;
const CALL_EMBEDDED: u8 = 1;
/// The technology preference Android starts the link-local session with.
const TECHNOLOGY_LINK_LOCAL: u16 = 0x8888;

const WDS_START_NETWORK: u16 = 0x20;
const WDS_MODIFY_PROFILE_SETTINGS: u16 = 0x28;
const WDS_GET_PROFILE_LIST: u16 = 0x2a;
const WDS_GET_PROFILE_SETTINGS: u16 = 0x2b;
const WDS_GET_CURRENT_SETTINGS: u16 = 0x2d;
const WDS_SET_IP_FAMILY: u16 = 0x4d;
const QOS: u32 = 0x04;
const QOS_BIND_MUX: u16 = 0x2b;
const QOS_BIND_SUBSCRIPTION: u16 = 0x2d;
const IMSA_GET_REGISTRATION_STATUS: u16 = 0x20;
const IMSA_REGISTER_INDICATIONS: u16 = 0x22;
const IMSA_REGISTRATION_CHANGED: u16 = 0x23;
const IMSA_SERVICES_CHANGED: u16 = 0x24;
const IMSA_BIND: u16 = 0x33;

const IMSA_STATUS_REGISTERED: u32 = 2;

/// The connection manager the modem looks for on this side.
const DCM: u32 = 0x302;
const DCM_VERSION: u8 = 1;
const DCM_ACTIVATE: u16 = 0x20;
const DCM_DEACTIVATE: u16 = 0x21;
const DCM_GET_IP_ADDRESS: u16 = 0x22;
const DCM_LINK_ADDRESS: u16 = 0x23;
/// The bearer's id in the connection manager's messages.
const DCM_BEARER: u8 = 0x15;
/// Result TLVs: success; failure with a general error; and the "down" a
/// running bearer's indication carries.
const DCM_OK: [u8; 4] = [0, 0, 0, 0];
const DCM_FAILED: [u8; 4] = [1, 0, 0x0d, 0];
const DCM_DOWN: [u8; 4] = [0, 0, 0x0d, 0];

/// The handshake over UDP: a header of id, kind and length, then the body.
const HELLO: u32 = 1;
const HELLO_REPLY: u32 = 2;
const PROPERTIES: u32 = 3;
const HELLO_SIDE: u32 = 0xad30;
const PROPERTY_SIZE: usize = 512;
const PROBE_PORT: u16 = 9099;
const PROBE_PORT_2: u16 = 9098;
const HELLO_FALLBACK_DELAY: Duration = Duration::from_millis(1500);

fn log(what: impl std::fmt::Display) {
    eprintln!("dmail: VoLTE: {what}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registration {
    Off,
    Registering,
    Registered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    Primary(Registration),
    Secondary(Registration),
    Bearer { subscription: u32, active: bool },
}

impl Registration {
    pub fn as_str(self) -> &'static str {
        match self {
            Registration::Off => "off",
            Registration::Registering => "registering",
            Registration::Registered => "registered",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ImsaRegInfo {
    /// Extended u32 status (0=not_registered, 1=registering, 2=registered, 3=limited).
    status: Option<u32>,
    /// Legacy u8 flag (0=not_registered, 1=registered).
    legacy: Option<u8>,
    err_code: Option<u16>,
    err_msg: Option<String>,
    /// 0=WLAN, 1=WWAN, 2=IWLAN.
    tech: Option<u32>,
}

impl ImsaRegInfo {
    /// Prefers extended u32 status (`== 2`) when present; falls back to legacy u8 (`== 1`).
    fn is_registered(&self) -> Option<bool> {
        if let Some(st) = self.status {
            Some(st == IMSA_STATUS_REGISTERED)
        } else {
            self.legacy.map(|v| v == 1)
        }
    }

    fn summary(&self) -> String {
        let status = match self.status {
            Some(0) => "not_registered(0)".to_owned(),
            Some(1) => "registering(1)".to_owned(),
            Some(2) => "registered(2)".to_owned(),
            Some(3) => "limited(3)".to_owned(),
            Some(v) => format!("status({v})"),
            None => match self.legacy {
                Some(v) => format!("legacy({v})"),
                None => "unknown".to_owned(),
            },
        };
        let tech = match self.tech {
            Some(0) => "WLAN",
            Some(1) => "WWAN",
            Some(2) => "IWLAN",
            Some(_) => "other",
            None => "-",
        };
        let mut s = format!("status={status} tech={tech}");
        if let Some(code) = self.err_code {
            s.push_str(&format!(" err_code={code}"));
        }
        if let Some(ref msg) = self.err_msg {
            s.push_str(&format!(" err_msg={msg:?}"));
        }
        s
    }
}

fn u16_tlv(msg: &Message, tag: u8) -> Option<u16> {
    match msg.tlv(tag) {
        Some(&[a, b]) => Some(u16::from_le_bytes([a, b])),
        _ => None,
    }
}

fn u32_tlv(msg: &Message, tag: u8) -> Option<u32> {
    match msg.tlv(tag) {
        Some(&[a, b, c, d]) => Some(u32::from_le_bytes([a, b, c, d])),
        _ => None,
    }
}

fn str_tlv(msg: &Message, tag: u8) -> Option<String> {
    let raw = msg.tlv(tag)?;
    let text = String::from_utf8_lossy(raw).trim_end_matches('\0').trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Parse IMSA Get Registration Status (0x0020) response:
/// TLV 0x12 status (u32), 0x11 err_code (u16), 0x13 err_msg (string),
/// 0x14 tech (u32), optional legacy 0x01 (u8).
fn parse_registration_status(msg: &Message) -> ImsaRegInfo {
    ImsaRegInfo {
        status: u32_tlv(msg, 0x12),
        legacy: msg.tlv(0x01).and_then(|v| (v.len() == 1).then_some(v[0])),
        err_code: u16_tlv(msg, 0x11),
        err_msg: str_tlv(msg, 0x13),
        tech: u32_tlv(msg, 0x14),
    }
}

/// Parse IMSA Registration Status Changed (0x0023) indication:
/// TLV 0x11 status (u32), 0x10 err_code (u16), 0x12 err_msg (string),
/// 0x13 tech (u32), optional legacy 0x01 (u8).
fn parse_registration_changed(msg: &Message) -> ImsaRegInfo {
    ImsaRegInfo {
        status: u32_tlv(msg, 0x11),
        legacy: msg.tlv(0x01).and_then(|v| (v.len() == 1).then_some(v[0])),
        err_code: u16_tlv(msg, 0x10),
        err_msg: str_tlv(msg, 0x12),
        tech: u32_tlv(msg, 0x13),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImsaServicesInfo {
    /// TLV 0x10: 0=no_service, 1=limited, 2=full.
    sms: Option<u32>,
    /// TLV 0x11: 0=no_service, 1=limited, 2=full.
    voice: Option<u32>,
    sms_tech: Option<u32>,
    voice_tech: Option<u32>,
}

fn service_status_name(v: Option<u32>) -> &'static str {
    match v {
        Some(0) => "no_service",
        Some(1) => "limited",
        Some(2) => "full",
        Some(_) => "other",
        None => "-",
    }
}

fn service_tech_name(v: Option<u32>) -> &'static str {
    match v {
        Some(0) => "WLAN",
        Some(1) => "WWAN",
        Some(2) => "IWLAN",
        Some(_) => "other",
        None => "-",
    }
}

fn parse_services_changed(msg: &Message) -> ImsaServicesInfo {
    ImsaServicesInfo {
        sms: u32_tlv(msg, 0x10),
        voice: u32_tlv(msg, 0x11),
        sms_tech: u32_tlv(msg, 0x13),
        voice_tech: u32_tlv(msg, 0x14),
    }
}

fn format_hex_compact(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Non-sensitive summary for unparseable DCM Link Address (0x23) packets:
/// TLV shapes, optional u32 values for 0x10/0x11, and first 8 bytes of 0x01.
fn link_address_summary(msg: &Message) -> String {
    let mut parts = vec![format!("tlvs={}", tlv_shapes(msg))];
    if let Some(v) = msg.tlv(0x10) {
        if let Some(n) = u32_tlv(msg, 0x10) {
            parts.push(format!("0x10={n:#x}({n})"));
        } else {
            parts.push(format!("0x10_len={}", v.len()));
        }
    }
    if let Some(v) = msg.tlv(0x11) {
        if let Some(n) = u32_tlv(msg, 0x11) {
            parts.push(format!("0x11={n:#x}({n})"));
        } else {
            parts.push(format!("0x11_len={}", v.len()));
        }
    }
    if let Some(v) = msg.tlv(0x01) {
        let head = &v[..v.len().min(8)];
        parts.push(format!("0x01_head={}", format_hex_compact(head)));
    }
    parts.join(" ")
}

fn next_wake(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Compact `(tag:len)` summary of a QMI message's TLVs (omits raw values).
fn tlv_shapes(msg: &Message) -> String {
    let shapes: Vec<String> = msg
        .tlvs()
        .map(|(tag, val)| format!("{tag:#04x}:{}", val.len()))
        .collect();
    if shapes.is_empty() {
        "none".to_owned()
    } else {
        shapes.join(",")
    }
}

/// Runs VoLTE for one life of the modem, from the start again a minute after
/// a failed run. `report` hears every registration and bearer change.
/// `parent` is the data port's netdev, already open and framed.
pub async fn run(
    config: ImsConfig,
    parent: String,
    endpoint: Endpoint,
    wake: async_channel::Receiver<()>,
    report: impl Fn(Report),
) {
    let mut attempt_pause = FIRST_PAUSE;
    let mut reconnect_step = 0usize;
    loop {
        while wake.try_recv().is_ok() {}
        report(Report::Bearer {
            subscription: data::SUBSCRIPTION_PRIMARY,
            active: false,
        });
        report(Report::Bearer {
            subscription: data::SUBSCRIPTION_SECONDARY,
            active: false,
        });
        report(Report::Primary(Registration::Registering));
        report(Report::Secondary(Registration::Registering));
        let result = match Ims::open(&config, &parent, endpoint).await {
            Ok(mut ims) => {
                ims.serve(&wake, &report, &mut attempt_pause, &mut reconnect_step)
                    .await
            }
            Err(e) => Err(e),
        };
        report(Report::Bearer {
            subscription: data::SUBSCRIPTION_PRIMARY,
            active: false,
        });
        report(Report::Bearer {
            subscription: data::SUBSCRIPTION_SECONDARY,
            active: false,
        });
        report(Report::Primary(Registration::Off));
        report(Report::Secondary(Registration::Off));
        match result {
            Ok(ServeOutcome::Reconnect(reason)) => {
                log(format!("{reason}; reopening IMS session"));
                Timer::after(REBUILD_SETTLE).await;
            }
            Err(e) => {
                log(format!("{e}; again in a minute"));
                future::or(
                    async {
                        Timer::after(RESTART).await;
                    },
                    async {
                        match wake.recv().await {
                            Ok(()) => {}
                            Err(_) => future::pending().await,
                        }
                    },
                )
                .await;
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ServeOutcome {
    /// Tear down `Ims` (bearers, DCM, link-local, rmnet_ims0) and reopen.
    Reconnect(String),
}

/// Indices of live bearers eligible for sharing on WDS internal 236.
/// Same-family bearers come first; pass `None` for cross-family fallback
/// after both IP families fail to start a separate bearer.
#[cfg(test)]
fn share_candidate_indices(families: &[u8], wanted_family: Option<u8>) -> Vec<usize> {
    let subs: Vec<(u32, u8)> = families
        .iter()
        .map(|&f| (data::SUBSCRIPTION_PRIMARY, f))
        .collect();
    share_candidate_indices_for_sub(&subs, data::SUBSCRIPTION_PRIMARY, wanted_family)
}

fn share_candidate_indices_for_sub(
    bearers: &[(u32, u8)],
    subscription: u32,
    wanted_family: Option<u8>,
) -> Vec<usize> {
    bearers
        .iter()
        .enumerate()
        .filter(|(_, (sub, fam))| {
            *sub == subscription && wanted_family.is_none_or(|wf| *fam == wf)
        })
        .map(|(i, _)| i)
        .collect()
}

/// Resolves the QMI WDS subscription ID (1 = primary SIM, 2 = secondary SIM)
/// requested by a `DCM_ACTIVATE` message. Qualcomm IMSDCM encodes the 1-based
/// subscription ID in TLV 0x12 / 0x13 and the 0-based slot index in TLV 0x11.
fn activation_subscription(msg: &Message) -> u32 {
    match u32_tlv(msg, 0x12).or_else(|| u32_tlv(msg, 0x13)) {
        Some(2) => data::SUBSCRIPTION_SECONDARY,
        Some(1) => data::SUBSCRIPTION_PRIMARY,
        _ if u32_tlv(msg, 0x11) == Some(1) => data::SUBSCRIPTION_SECONDARY,
        _ => data::SUBSCRIPTION_PRIMARY,
    }
}

/// Tracks post-activity loss of registration and all IMS bearers so dmail
/// reopens link-local/DCM instead of waiting indefinitely on a quiet modem.
struct ReconnectWatch {
    seen_active: bool,
    step: usize,
    reconnect_at: Option<Instant>,
}

impl ReconnectWatch {
    fn new(step: usize) -> Self {
        Self {
            seen_active: false,
            step: step.min(RECONNECT_BACKOFF.len() - 1),
            reconnect_at: None,
        }
    }

    fn delay(&self) -> Duration {
        RECONNECT_BACKOFF[self.step.min(RECONNECT_BACKOFF.len() - 1)]
    }

    fn wake(&self) -> Option<Instant> {
        self.reconnect_at
    }

    fn disarm(&mut self) {
        self.reconnect_at = None;
    }

    fn mark_active(&mut self) {
        self.seen_active = true;
        self.reconnect_at = None;
    }

    fn arm_if_idle(&mut self, registered: bool, bearers_empty: bool, now: Instant) {
        if self.seen_active && !registered && bearers_empty && self.reconnect_at.is_none() {
            let delay = self.delay();
            log(format!(
                "IMS registration lost with no active bearer; reopening in {} s if idle",
                delay.as_secs()
            ));
            self.reconnect_at = Some(now + delay);
        }
    }

    fn on_registered(&mut self, up: bool, bearers_empty: bool, now: Instant) {
        if up {
            self.seen_active = true;
            self.step = 0;
            self.reconnect_at = None;
        } else {
            self.arm_if_idle(false, bearers_empty, now);
        }
    }

    fn on_bearers_changed(&mut self, registered: bool, bearers_empty: bool, now: Instant) {
        if !bearers_empty {
            self.mark_active();
        } else {
            self.arm_if_idle(registered, true, now);
        }
    }

    fn poll_timer(&mut self, now: Instant) -> Option<Duration> {
        if self.reconnect_at.is_some_and(|at| at <= now) {
            let used = self.delay();
            self.reconnect_at = None;
            self.step = (self.step + 1).min(RECONNECT_BACKOFF.len() - 1);
            return Some(used);
        }
        None
    }
}

/// Distinct 1-byte `pdp_id` per physical IMS bearer mux (`mux=3 -> 0x15`,
/// `mux=5 -> 0x17`, ...), keeping primary SIM (`mux=3`) identical to single-SIM
/// `DCM_BEARER` while preventing dual-SIM `pdp_id` collisions in `IMSDCM`.
fn dcm_pdp_id_for_mux(mux: u8) -> u8 {
    DCM_BEARER.wrapping_add(mux.saturating_sub(BEARER_MUX))
}

/// The modem's end of the link-local session, from Link Address.
#[derive(Debug, PartialEq, Eq)]
struct ModemEnd {
    address: Ipv6Addr,
    port: u16,
    id: u32,
}

/// Per-slot UDP probe endpoint announced by `DCM_LINK_ADDRESS` (`0x23`) when
/// `TLV 0x12` (handshake id) is absent: `TLV 0x10` = 0-based slot, `TLV 0x11` = role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbePort {
    address: Ipv6Addr,
    port: u16,
    slot: u32,
    role: u32,
}

/// Link Address: TLV 0x01 holds the port, then at 6 the address's length and
/// the address as text; TLV 0x12 the handshake id.
fn parse_link_address(msg: &Message) -> Option<ModemEnd> {
    let link = msg.tlv(0x01)?;
    let port = u16::from_le_bytes([*link.first()?, *link.get(1)?]);
    let len = usize::from(*link.get(6)?);
    let text = std::str::from_utf8(link.get(7..7 + len)?).ok()?;
    let id = match *msg.tlv(0x12)? {
        [a, b] => u16::from_le_bytes([a, b]).into(),
        [a, b, c, d] => u32::from_le_bytes([a, b, c, d]),
        _ => return None,
    };
    Some(ModemEnd {
        address: text.trim_end_matches('\0').parse().ok()?,
        port,
        id,
    })
}

/// Parses per-slot `DCM_LINK_ADDRESS` probe announcements (no `TLV 0x12`).
fn parse_probe_link_address(msg: &Message) -> Option<ProbePort> {
    if msg.tlv(0x12).is_some() {
        return None;
    }
    let link = msg.tlv(0x01)?;
    let port = u16::from_le_bytes([*link.first()?, *link.get(1)?]);
    if port == 0 {
        return None;
    }
    let len = usize::from(*link.get(6)?);
    let text = std::str::from_utf8(link.get(7..7 + len)?).ok()?;
    let address: Ipv6Addr = text.trim_end_matches('\0').parse().ok()?;
    let slot = u32_tlv(msg, 0x10).unwrap_or(0);
    let role = u32_tlv(msg, 0x11).unwrap_or(0);
    Some(ProbePort {
        address,
        port,
        slot,
        role,
    })
}

/// Activate's APN: a length, then the name.
fn activation_apn(msg: &Message) -> Option<&str> {
    let v = msg.tlv(0x01)?;
    std::str::from_utf8(v.get(1..1 + usize::from(*v.first()?))?).ok()
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn hello(id: u32) -> Vec<u8> {
    words(&[id, HELLO, 20, 1, HELLO_SIDE])
}

/// The properties in the order the modem numbers them, from 1, each in a
/// field of its own size.
fn properties(id: u32, c: &ImsConfig) -> Vec<u8> {
    let values = [&c.manufacturer, &c.model, &c.build, &c.release, &c.sdk];
    let len = 16 + values.len() * (8 + PROPERTY_SIZE);
    let mut out = words(&[id, PROPERTIES, len as u32, values.len() as u32]);
    for (key, value) in (1u32..).zip(values) {
        let value = &value.as_bytes()[..value.len().min(PROPERTY_SIZE)];
        out.extend(words(&[key, value.len() as u32]));
        out.extend_from_slice(value);
        out.resize(out.len() + PROPERTY_SIZE - value.len(), 0);
    }
    out
}

fn probe(c: &ImsConfig) -> Vec<u8> {
    let name = format!("{}_{}_{}\0", c.manufacturer, c.model, c.build);
    let mut out = vec![0x62, 0xdb, 0x14];
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out
}

fn answer(request: &Message, result: [u8; 4]) -> Message {
    let mut reply = Message::request(request.id).with(0x02, result);
    reply.kind = Kind::Response;
    reply.txn = request.txn;
    reply
}

fn encode_dcm_addr_info(address: IpAddr) -> Vec<u8> {
    let text = address.to_string();
    let family: u32 = if address.is_ipv6() { 1 } else { 0 };
    let mut value = family.to_le_bytes().to_vec();
    value.push(text.len() as u8);
    value.extend_from_slice(text.as_bytes());
    value
}

/// The bearer's state for the modem: up with `address`, or down. The address
/// goes as text after its family, 0 for IPv4 and 1 for IPv6, as Android
/// numbers them. Carries the bearer's `pdp_id` (`TLV 0x01`) and 1-based
/// `subscription` (`TLV 0x12`) so secondary SIM IMS instances match the event.
fn bearer_indication(
    txn: u16,
    pdp_id: u8,
    subscription: u32,
    token: &[u8],
    address: Option<IpAddr>,
) -> Message {
    let mut ind = Message::request(DCM_ACTIVATE)
        .with(0x02, if address.is_some() { DCM_OK } else { DCM_DOWN })
        .with(0x01, [pdp_id])
        .with(0x10, token);
    if let Some(address) = address {
        ind = ind.with(0x11, encode_dcm_addr_info(address));
    }
    ind = ind.with(0x12, subscription.to_le_bytes());
    ind.kind = Kind::Indication;
    ind.txn = txn;
    ind
}

/// `QMI_IMS_DCM_GET_IP_ADDRESS_IND_V01` (`0x0022`): `TLV 0x01 = pdp_id (u8)`,
/// `TLV 0x10 = imsdcm_addr_type_v01` (`family u32 LE + len u8 + ascii IP`).
fn get_ip_address_indication(txn: u16, pdp_id: u8, address: IpAddr) -> Message {
    let mut ind = Message::request(DCM_GET_IP_ADDRESS)
        .with(0x01, [pdp_id])
        .with(0x10, encode_dcm_addr_info(address));
    ind.kind = Kind::Indication;
    ind.txn = txn;
    ind
}

/// Compact hex preview of a DCM request's TLVs (up to 16 bytes per TLV) for diagnostics.
fn dcm_tlv_preview(msg: &Message) -> String {
    let parts: Vec<String> = msg
        .tlvs()
        .map(|(tag, val)| {
            let head = &val[..val.len().min(16)];
            let suffix = if val.len() > 16 { ".." } else { "" };
            format!("{tag:#04x}({}B)={}{suffix}", val.len(), format_hex_compact(head))
        })
        .collect();
    if parts.is_empty() {
        "none".to_owned()
    } else {
        parts.join(" ")
    }
}

/// The running session's address: IPv6 in TLV 0x25 with its prefix length.
async fn bearer_settings(wds: &Client, family: u8) -> Result<(IpAddr, Message), Error> {
    let msg = Message::request(WDS_GET_CURRENT_SETTINGS).with(0x10, 0xffffu32.to_le_bytes());
    let reply = wds.call(msg, TIMEOUT).await?;
    let address = parse_bearer_address(&reply, family)?;
    Ok((address, reply))
}

fn parse_bearer_address(reply: &Message, family: u8) -> Result<IpAddr, Error> {
    if family == IPV4 {
        return data::parse_settings(reply).map(|s| s.address.into());
    }
    match reply.tlv(0x25) {
        Some(v) if v.len() >= 16 => {
            let octets: [u8; 16] = v[..16].try_into().unwrap();
            Ok(Ipv6Addr::from(octets).into())
        }
        _ => Err(Error::Malformed("no IPv6 address")),
    }
}

async fn bearer_address(wds: &Client, family: u8) -> Result<IpAddr, Error> {
    bearer_settings(wds, family).await.map(|(address, _)| address)
}

fn format_ipv4_list_tlv(msg: &Message, tag: u8) -> String {
    match msg.tlv(tag) {
        None => "absent".to_owned(),
        Some(&[a, b, c, d]) => {
            format!("present([{}])", Ipv4Addr::from(u32::from_le_bytes([a, b, c, d])))
        }
        Some(v) if !v.is_empty() && v.len() == 1 + usize::from(v[0]) * 4 => {
            let addrs: Vec<String> = v[1..]
                .chunks_exact(4)
                .map(|c| {
                    Ipv4Addr::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])).to_string()
                })
                .collect();
            format!("present([{}])", addrs.join(","))
        }
        Some(v) => format!("present({}B:{})", v.len(), format_hex_compact(v)),
    }
}

fn format_0x29_tlv(msg: &Message) -> String {
    match msg.tlv(0x29) {
        None => "absent".to_owned(),
        Some(&[a, b, c, d]) => {
            format!("present(4B u32={})", u32::from_le_bytes([a, b, c, d]))
        }
        Some(v) if v.len() == 16 => {
            let octets: [u8; 16] = v.try_into().unwrap();
            format!("present([{}])", Ipv6Addr::from(octets))
        }
        Some(v) if !v.is_empty() && v.len() == 1 + usize::from(v[0]) * 16 => {
            let addrs: Vec<String> = v[1..]
                .chunks_exact(16)
                .map(|c| {
                    let octets: [u8; 16] = c.try_into().unwrap();
                    Ipv6Addr::from(octets).to_string()
                })
                .collect();
            format!("present([{}])", addrs.join(","))
        }
        Some(v) => format!("present({}B:{})", v.len(), format_hex_compact(v)),
    }
}

fn format_dns4_tlvs(msg: &Message) -> String {
    let mut parts = Vec::new();
    for tag in [0x15u8, 0x16u8] {
        if let Some(v) = msg.tlv(tag) {
            if let &[a, b, c, d] = v {
                parts.push(Ipv4Addr::from(u32::from_le_bytes([a, b, c, d])).to_string());
            } else {
                parts.push(format!("{tag:#04x}={}B:{}", v.len(), format_hex_compact(v)));
            }
        }
    }
    if parts.is_empty() {
        "absent".to_owned()
    } else {
        format!("present([{}])", parts.join(","))
    }
}

fn format_dns6_tlvs(msg: &Message) -> String {
    let mut parts = Vec::new();
    for tag in [0x27u8, 0x28u8] {
        if let Some(v) = msg.tlv(tag) {
            if v.len() == 16 {
                let octets: [u8; 16] = v.try_into().unwrap();
                parts.push(Ipv6Addr::from(octets).to_string());
            } else {
                parts.push(format!("{tag:#04x}={}B:{}", v.len(), format_hex_compact(v)));
            }
        }
    }
    if parts.is_empty() {
        "absent".to_owned()
    } else {
        format!("present([{}])", parts.join(","))
    }
}

fn bearer_settings_summary(msg: &Message) -> String {
    format!(
        "pcscf4(0x22)={} pcscf4_list(0x23)={} pcscf6/mtu(0x29)={} dns4(0x15/0x16)={} dns6(0x27/0x28)={} tlvs={}",
        format_ipv4_list_tlv(msg, 0x22),
        format_ipv4_list_tlv(msg, 0x23),
        format_0x29_tlv(msg),
        format_dns4_tlvs(msg),
        format_dns6_tlvs(msg),
        tlv_shapes(msg),
    )
}

/// A random link-local address: the link only ever talks to the modem.
fn link_local_address() -> io::Result<Ipv6Addr> {
    let mut bytes = [0u8; 16];
    bytes[0..2].copy_from_slice(&[0xfe, 0x80]);
    // SAFETY: the buffer is writable for the length given.
    let n = unsafe { libc::getrandom(bytes[8..].as_mut_ptr().cast(), 8, 0) };
    if n != 8 {
        return Err(io::Error::last_os_error());
    }
    Ok(Ipv6Addr::from(bytes))
}

async fn client(id: u32, name: &str) -> Result<Client, String> {
    let found = qrtr::find(id).await.map_err(|e| format!("{name}: {e}"))?;
    let s = found.ok_or_else(|| format!("no {name} service"))?;
    Client::new(s.addr).map_err(|e| format!("{name}: {e}"))
}

/// A WDS client for one mux, subscription and IP family.
async fn wds_on(
    endpoint: Endpoint,
    mux: u8,
    subscription: u32,
    family: u8,
) -> Result<Client, String> {
    let wds = client(service::WDS, "WDS").await?;
    let steps = async {
        data::bind_mux(&wds, endpoint, mux).await?;
        data::bind_subscription(&wds, subscription).await?;
        let msg = Message::request(WDS_SET_IP_FAMILY).with(0x01, [family]);
        wds.call(msg, TIMEOUT).await?;
        Ok::<_, Error>(())
    };
    steps.await.map_err(|e| format!("WDS on mux {mux}: {e}"))?;
    Ok(wds)
}

/// Starts a session; its handle.
async fn start(wds: &Client, msg: Message) -> Result<u32, Error> {
    match wds.call(msg, START_TIMEOUT).await?.tlv(0x01) {
        Some(&[a, b, c, d]) => Ok(u32::from_le_bytes([a, b, c, d])),
        _ => Err(Error::Malformed("no session handle")),
    }
}

/// The usual WDS Start: the bearer's modem profile, IPv6 or IPv4.
fn start_profile_msg(profile: u8, family: u8) -> Message {
    Message::request(WDS_START_NETWORK)
        .with(0x19, [family])
        .with(0x31, [profile])
        .with(0x32, [NO_PROFILE])
        .with(0x35, [CALL_EMBEDDED])
}

/// WDS Start by APN: the one retry when the profile id is invalid.
fn start_apn_msg(family: u8) -> Message {
    Message::request(WDS_START_NETWORK)
        .with(0x14, BEARER_APN.as_bytes())
        .with(0x19, [family])
        .with(0x35, [CALL_EMBEDDED])
}

/// Picks the initial WDS Start request: discovered 3GPP IMS profile if found,
/// otherwise APN-only (`ims`) without guessing a hardcoded profile id.
fn initial_start_msg(profile: Option<u8>, family: u8) -> (String, Message) {
    match profile {
        Some(prof) => (format!("profile({prof})"), start_profile_msg(prof, family)),
        None => ("apn".to_owned(), start_apn_msg(family)),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WdsProfileEntry {
    profile_type: u8,
    profile_index: u8,
    name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WdsProfileSettings {
    apn: Option<String>,
    pdp_type: Option<u8>,
}

fn profile_list_request(profile_type: u8) -> Message {
    Message::request(WDS_GET_PROFILE_LIST).with(0x10, [profile_type])
}

fn profile_settings_request(profile_type: u8, profile_index: u8) -> Message {
    Message::request(WDS_GET_PROFILE_SETTINGS).with(0x01, [profile_type, profile_index])
}

/// WDS Modify Profile Settings (0x0028): update `pdp_type` (TLV 0x11) on an
/// existing 3GPP profile (`0 = IPv4`, `3 = IPv4v6`). Secondary standby SIMs
/// without an active carrier MBN often default `IMS` to `pdp=0` (IPv4-only),
/// which makes WDS reject IPv6 IMS bearers with `internal 231` on IPv6-only
/// IMS networks (e.g. China Mobile / Unicom / Telecom).
fn modify_profile_pdp_request(profile_type: u8, profile_index: u8, pdp_type: u8) -> Message {
    Message::request(WDS_MODIFY_PROFILE_SETTINGS)
        .with(0x01, [profile_type, profile_index])
        .with(0x11, [pdp_type])
}

/// Parse WDS Get Profile List (0x002A) response TLV 0x01:
/// `count: u8`, followed by `count` variable-length records of
/// `(profile_type: u8, profile_index: u8, name_len: u8, name: [u8; name_len])`.
fn parse_profile_list(msg: &Message) -> Vec<WdsProfileEntry> {
    let Some(raw) = msg.tlv(0x01) else {
        return Vec::new();
    };
    let Some((&count, mut rest)) = raw.split_first() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        if rest.len() < 3 {
            break;
        }
        let profile_type = rest[0];
        let profile_index = rest[1];
        let name_len = usize::from(rest[2]);
        let Some(name_bytes) = rest.get(3..3 + name_len) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes)
            .trim_matches('\0')
            .trim()
            .to_owned();
        out.push(WdsProfileEntry {
            profile_type,
            profile_index,
            name,
        });
        rest = &rest[3 + name_len..];
    }
    out
}

/// Parse WDS Get Profile Settings (0x002B) response APN (TLV 0x14) and PDP Type (TLV 0x11).
fn parse_profile_settings(msg: &Message) -> WdsProfileSettings {
    let apn = msg.tlv(0x14).and_then(|raw| {
        let text = String::from_utf8_lossy(raw)
            .trim_matches('\0')
            .trim()
            .to_owned();
        (!text.is_empty()).then_some(text)
    });
    let pdp_type = msg.tlv(0x11).and_then(|v| (v.len() == 1).then_some(v[0]));
    WdsProfileSettings { apn, pdp_type }
}

/// Picks the IP family order for an IMS bearer start based on the discovered
/// 3GPP IMS profile's native `pdp_type`:
/// - `Some(0)` (IPv4-only stock profile, e.g. carrier HSS disallowing IPv6 IMS
///   with `internal 210`) tries IPv4 first so it never trips an unnecessary IPv6
///   rejection before bringing up the bearer.
/// - `Some(3)` (IPv4v6), `Some(2)` (IPv6), or unknown keeps IPv6 first.
fn bearer_family_order(pdp_type: Option<u8>) -> [u8; 2] {
    if pdp_type == Some(PDP_TYPE_IPV4) {
        [IPV4, IPV6]
    } else {
        [IPV6, IPV4]
    }
}

/// Discovers the first 3GPP profile whose APN equals `ims` (case-insensitive)
/// on the bound subscription's WDS client, returning `(profile_index, pdp_type)`
/// without mutating carrier-provisioned `pdp_type` upfront.
async fn discover_ims_profile(wds: &Client, subscription: u32) -> Option<(u8, Option<u8>)> {
    let list_reply = match wds.call(profile_list_request(PROFILE_TYPE_3GPP), TIMEOUT).await {
        Ok(reply) => reply,
        Err(e) => {
            log(format!(
                "WDS[sub={subscription}] 3GPP profile list query failed: {e}; falling back to APN"
            ));
            return None;
        }
    };
    let entries = parse_profile_list(&list_reply);
    let mut summary = Vec::new();
    let mut matched = None;
    for entry in entries
        .into_iter()
        .filter(|e| e.profile_type == PROFILE_TYPE_3GPP)
    {
        let settings = wds
            .call(
                profile_settings_request(PROFILE_TYPE_3GPP, entry.profile_index),
                TIMEOUT,
            )
            .await
            .ok()
            .map(|reply| parse_profile_settings(&reply));
        let apn = settings.as_ref().and_then(|s| s.apn.as_deref());
        let pdp = settings.as_ref().and_then(|s| s.pdp_type);
        let is_ims = apn.is_some_and(|a| a.eq_ignore_ascii_case(BEARER_APN));
        let apn_disp = apn.unwrap_or("-");
        match pdp {
            Some(p) => summary.push(format!("{}={apn_disp}(pdp={p})", entry.profile_index)),
            None => summary.push(format!("{}={apn_disp}", entry.profile_index)),
        }
        if matched.is_none() && is_ims {
            matched = Some((entry.profile_index, pdp));
        }
    }
    if summary.is_empty() {
        log(format!("WDS[sub={subscription}] 3GPP profiles: none"));
    } else {
        log(format!(
            "WDS[sub={subscription}] 3GPP profiles: {}",
            summary.join(" ")
        ));
    }
    matched
}

/// Logs the provisioned 3GPP WDS profiles on primary and secondary subscriptions
/// at IMS startup (read-only; preserves carrier-provisioned `pdp_type`).
async fn precheck_dual_sim_ims_profiles() {
    for sub in [data::SUBSCRIPTION_PRIMARY, data::SUBSCRIPTION_SECONDARY] {
        let Ok(wds) = client(service::WDS, "WDS").await else {
            continue;
        };
        if data::bind_subscription(&wds, sub).await.is_ok() {
            let _ = discover_ims_profile(&wds, sub).await;
        }
    }
}

/// Whether a WDS Start reply is the explicit invalid profile id failure
/// (verbose end reason type internal 2, reason 235): only then is the APN
/// retry allowed.
fn invalid_profile_id(reply: &Message) -> bool {
    reply.result().is_err()
        && data::end_reason(reply).verbose == Some((VERBOSE_INTERNAL, VERBOSE_INVALID_PROFILE_ID))
}

/// Whether a WDS Start reply failed because the selected profile has IPv6
/// disabled (`pdp=0`, verbose internal 231).
fn ipv6_disabled_on_profile(reply: &Message) -> bool {
    reply.result().is_err()
        && data::end_reason(reply).verbose == Some((VERBOSE_INTERNAL, VERBOSE_IPV6_DISABLED))
}

/// Whether a WDS Start reply is the explicit call-already-present failure
/// (verbose end reason type internal 2, reason 236).
fn call_already_present(reply: &Message) -> bool {
    reply.result().is_err()
        && data::end_reason(reply).verbose == Some((VERBOSE_INTERNAL, VERBOSE_CALL_ALREADY_PRESENT))
}

/// The modem's req_id token: exactly the four bytes it sends in TLV 0x10.
fn valid_token(token: &[u8]) -> bool {
    token.len() == 4
}

/// Whether two DCM Activate requests have the same complete TLV content. The
/// transaction id is not part of the content and is ignored.
fn same_activation(a: &Message, b: &Message) -> bool {
    a.kind == b.kind && a.id == b.id && a.tlvs().eq(b.tlvs())
}

fn same_activation_except_token(a: &Message, b: &Message) -> bool {
    a.kind == b.kind
        && a.id == b.id
        && a.tlvs()
            .filter(|(tag, _)| *tag != 0x10)
            .eq(b.tlvs().filter(|(tag, _)| *tag != 0x10))
}

/// Whether `msg` repeats the activation that started a bearer: the same valid
/// 4-byte token (TLV 0x10 present) and the same complete request TLV content
/// (ignoring txn).
fn repeats_activation(old: &Message, old_token: &[u8], msg: &Message, token: &[u8]) -> bool {
    valid_token(token)
        && msg.tlv(0x10) == Some(token)
        && old_token == token
        && same_activation(old, msg)
}

/// Whether `msg` repeats either the primary activation or an alias lease on
/// the same live bearer.
fn matches_bearer_lease(
    old_activation: &Message,
    primary: &[u8],
    aliases: &[Vec<u8>],
    msg: &Message,
    token: &[u8],
) -> bool {
    if primary == token {
        return repeats_activation(old_activation, primary, msg, token);
    }
    aliases.iter().any(|t| t.as_slice() == token)
        && valid_token(token)
        && msg.tlv(0x10) == Some(token)
        && same_activation_except_token(old_activation, msg)
}

/// Whether the address WDS reports is still the bearer's own address (and not
/// the unspecified address of a session that went away).
fn still_active_address(original: IpAddr, queried: IpAddr) -> bool {
    if original.is_unspecified() || queried.is_unspecified() {
        return false;
    }
    match (original, queried) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a == b,
        // 3GPP TS 29.061 / RFC 6459 assigns a dedicated /64 prefix to each IMS
        // PDN bearer; Qualcomm WDS 0x002D may synthesize a different lower-64
        // IID across queries on the same live call.
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            !a.is_loopback() && !b.is_loopback() && a.octets()[..8] == b.octets()[..8]
        }
        _ => false,
    }
}

/// rmnet_ims0, removed however the run ends.
struct Link(Netlink);

impl Link {
    fn create(parent: &str) -> io::Result<Self> {
        let netlink = Netlink::new()?;
        if netlink::index(LINK).is_ok() {
            netlink.delete_link(LINK)?;
        }
        netlink.add_rmnet(parent, LINK, LINK_LOCAL_MUX.into(), netlink::RMNET_FLAGS)?;
        Ok(Self(netlink))
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if netlink::index(LINK).is_ok()
            && let Err(e) = self.0.delete_link(LINK)
        {
            log(format!("removing {LINK}: {e}"));
        }
    }
}

/// One physical IMS bearer on its own `mux` and `wds` client, leased to the
/// modem by its primary `token` (`req_id`) plus any `aliases` that WDS
/// reported as internal 236 (call already present) and were allowed to share.
struct Bearer {
    wds: Client,
    handle: u32,
    token: Vec<u8>,
    aliases: Vec<Vec<u8>>,
    mux: u8,
    subscription: u32,
    family: u8,
    address: IpAddr,
    mode: String,
    /// The DCM Activate that started this bearer, to recognise a repeat.
    activation: Message,
}

const SECONDARY_BEARER_MUX: u8 = 5;

/// Optional diagnostic filter `DMAIL_IMS_ONLY_SUB` (`"1"` or `"2"`).
/// When unset, both SIM subscriptions may activate concurrent IMS bearers.
/// When set, only the selected subscription activates IMS and gets the primary
/// `mux=3` (`pdp_id=0x15`) channel for single-SIM parity diagnostics.
fn parse_ims_only_sub(raw: Option<&str>) -> Option<u32> {
    match raw.map(str::trim) {
        Some("1") => Some(data::SUBSCRIPTION_PRIMARY),
        Some("2") => Some(data::SUBSCRIPTION_SECONDARY),
        _ => None,
    }
}

fn ims_only_subscription() -> Option<u32> {
    parse_ims_only_sub(std::env::var("DMAIL_IMS_ONLY_SUB").ok().as_deref())
}

#[cfg(test)]
fn alloc_bearer_mux(used: &[u8]) -> Option<u8> {
    BEARER_MUX_POOL.iter().copied().find(|m| !used.contains(m))
}

#[cfg(test)]
fn alloc_bearer_mux_for_sub(used: &[u8], subscription: u32) -> Option<u8> {
    alloc_bearer_mux_for_sub_with_only(used, subscription, None)
}

/// Allocates a deterministic IMS bearer mux per SIM subscription so boot-time
/// activation ordering never swaps primary (`mux=3, pdp_id=0x15`) and secondary
/// (`mux=5, pdp_id=0x17`) channels. When `only_sub == Some(subscription)`,
/// assigns `BEARER_MUX` (`mux=3, pdp_id=0x15`) directly to match single-SIM layout.
fn alloc_bearer_mux_for_sub_with_only(
    used: &[u8],
    subscription: u32,
    only_sub: Option<u32>,
) -> Option<u8> {
    if only_sub == Some(subscription) {
        return BEARER_MUX_POOL.iter().copied().find(|m| !used.contains(m));
    }
    let preferred = if subscription == data::SUBSCRIPTION_SECONDARY {
        SECONDARY_BEARER_MUX
    } else {
        BEARER_MUX
    };
    let reserved_for_other = if subscription == data::SUBSCRIPTION_SECONDARY {
        BEARER_MUX
    } else {
        SECONDARY_BEARER_MUX
    };
    if !used.contains(&preferred) {
        return Some(preferred);
    }
    BEARER_MUX_POOL
        .iter()
        .copied()
        .find(|&m| m != reserved_for_other && !used.contains(&m))
        .or_else(|| (!used.contains(&reserved_for_other)).then_some(reserved_for_other))
}

fn remove_by_token<T>(items: &mut Vec<T>, token: &[u8], token_of: impl Fn(&T) -> &[u8]) -> Option<T> {
    let idx = items.iter().position(|item| token_of(item) == token)?;
    Some(items.swap_remove(idx))
}

/// Adds req_id `token` as an extra lease on one physical bearer. Idempotent:
/// neither the primary token nor an existing alias is added twice.
fn add_lease(primary: &[u8], aliases: &mut Vec<Vec<u8>>, token: &[u8]) -> bool {
    if token == primary || aliases.iter().any(|t| t.as_slice() == token) {
        return false;
    }
    aliases.push(token.to_vec());
    true
}

/// Releases `token`'s lease from one physical bearer. When the primary token
/// itself leaves while aliases remain, promotes the first alias into
/// `primary`. Returns the remaining lease count, or None when `token` held
/// no lease on this bearer.
fn release_lease(primary: &mut Vec<u8>, aliases: &mut Vec<Vec<u8>>, token: &[u8]) -> Option<usize> {
    if token == primary {
        if aliases.is_empty() {
            return Some(0);
        }
        *primary = aliases.remove(0);
    } else {
        let pos = aliases.iter().position(|t| t.as_slice() == token)?;
        aliases.remove(pos);
    }
    Some(1 + aliases.len())
}

/// Every req_id currently leasing one physical bearer (no duplicates).
fn all_leases(primary: &[u8], aliases: &[Vec<u8>]) -> Vec<Vec<u8>> {
    std::iter::once(primary.to_vec())
        .chain(aliases.iter().cloned())
        .collect()
}

/// When VoLTE is preferred: while IMS is registered, and while an attempt to
/// register lasts. The modem only registers with VoLTE preferred; without
/// IMS, a network may refuse packet service. See DESIGN.md, VoLTE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerAction {
    Report(Registration),
    /// The retry pause elapsed: tear down and reopen the IMS session.
    Reconnect,
}

struct Attempt {
    registered: bool,
    give_up_at: Option<Instant>,
    retry_at: Option<Instant>,
    pause: Duration,
}

impl Attempt {
    #[cfg(test)]
    fn start() -> Self {
        Self::start_with_pause(FIRST_PAUSE)
    }

    fn start_with_pause(pause: Duration) -> Self {
        Self {
            registered: false,
            give_up_at: Some(Instant::now() + ATTEMPT),
            retry_at: None,
            pause,
        }
    }

    fn wake(&self) -> Option<Instant> {
        self.give_up_at.or(self.retry_at)
    }

    /// What to report when registration comes or goes, if anything changed.
    fn registered(&mut self, up: bool) -> Option<Registration> {
        if up == self.registered {
            return None;
        }
        self.registered = up;
        if up {
            log("registered");
            self.give_up_at = None;
            self.retry_at = None;
            self.pause = FIRST_PAUSE;
            Some(Registration::Registered)
        } else {
            log("registration lost");
            self.give_up_at = Some(Instant::now() + ATTEMPT);
            Some(Registration::Registering)
        }
    }

    /// Ends the attempt, if one runs: calls go over 2G/3G until the next.
    fn give_up(&mut self, now: Instant, why: &str) -> Option<Registration> {
        self.give_up_at.take()?;
        let secs = self.pause.as_secs();
        if secs < 60 {
            log(format!("{why}; calls over 2G/3G, trying again in {secs} s"));
        } else {
            log(format!(
                "{why}; calls over 2G/3G, trying again in {} min",
                secs / 60
            ));
        }
        self.retry_at = Some(now + self.pause);
        self.pause = (self.pause * 2).min(LAST_PAUSE);
        Some(Registration::Off)
    }

    fn timer_action(&mut self, now: Instant) -> Option<TimerAction> {
        if self.give_up_at.is_some_and(|at| at <= now) {
            let why = format!("not registered in {} minutes", ATTEMPT.as_secs() / 60);
            return self.give_up(now, &why).map(TimerAction::Report);
        }
        if self.retry_at.is_some_and(|at| at <= now) {
            log("trying again");
            self.retry_at = None;
            self.give_up_at = Some(now + ATTEMPT);
            return Some(TimerAction::Reconnect);
        }
        None
    }
}

async fn open_imsa_client(sub_index: u32, label: &'static str) -> Result<Client, String> {
    let qmi = |what: &'static str| move |e: Error| format!("{what}: {e}");
    let imsa = client(service::IMSA, label).await?;
    imsa.call(
        Message::request(IMSA_BIND).with(0x10, sub_index.to_le_bytes()),
        TIMEOUT,
    )
    .await
    .map_err(qmi("IMSA bind"))?;
    if let Err(e) = imsa
        .call(
            Message::request(IMSA_REGISTER_INDICATIONS)
                .with(0x10, [1])
                .with(0x11, [1]),
            TIMEOUT,
        )
        .await
    {
        log(format!(
            "{label} indications (reg+svc) failed: {e}; retrying reg only"
        ));
        imsa.call(
            Message::request(IMSA_REGISTER_INDICATIONS).with(0x10, [1]),
            TIMEOUT,
        )
        .await
        .map_err(qmi("IMSA indications"))?;
    }
    Ok(imsa)
}

/// One run: everything step 1 to 3 set up, and the bearer while it runs.
struct Ims<'a> {
    config: &'a ImsConfig,
    endpoint: Endpoint,
    imsa: Client,
    imsa_sec: Option<Client>,
    nas: Client,
    _qos: Client,
    link_local: Client,
    link_local_handle: u32,
    _link: Link,
    index: u32,
    udp: Async<UdpSocket>,
    dcm: Socket,
    /// Where the connection manager's indications go.
    modem: Option<Addr>,
    handshake: Option<ModemEnd>,
    probe_ports: Vec<ProbePort>,
    hello_fallback_at: Option<Instant>,
    properties_sent: bool,
    bearers: Vec<Bearer>,
    reported_bearers: [bool; 2],
    txn: u16,
}

enum Turn {
    Dcm(usize, Addr),
    Udp(usize),
    Imsa(Message),
    Imsa2(Result<Message, String>),
    Nas(Message),
    Bearer(Vec<u8>, Message),
    Wake,
    Time,
}

impl<'a> Ims<'a> {
    async fn open(config: &'a ImsConfig, parent: &str, endpoint: Endpoint) -> Result<Self, String> {
        let qmi = |what: &'static str| move |e: Error| format!("{what}: {e}");
        let net = |e: io::Error| format!("{LINK}: {e}");

        let imsa = open_imsa_client(IMSA_SUBSCRIPTION_PRIMARY, "IMSA").await?;
        let imsa_sec = match open_imsa_client(IMSA_SUBSCRIPTION_SECONDARY, "IMSA2").await {
            Ok(c) => Some(c),
            Err(e) => {
                log(format!("secondary IMSA unavailable (bearer-tracked fallback): {e}"));
                None
            }
        };
        let nas = client(service::NAS, "NAS").await?;
        network::report_rejects(&nas)
            .await
            .map_err(qmi("NAS rejects"))?;

        // Step 1: the link-local session and its link.
        let link = Link::create(parent).map_err(net)?;
        link.0.no_ipv6_addresses(LINK).map_err(net)?;
        link.0.set_up(LINK, None).map_err(net)?;
        let address = link_local_address().map_err(net)?;
        link.0.add_address6(LINK, address, 64).map_err(net)?;
        let index = netlink::index(LINK).map_err(net)?;

        let qos = client(QOS, "QoS").await?;
        qos.call(
            Message::request(QOS_BIND_MUX)
                .with(0x10, endpoint.bytes())
                .with(0x11, [LINK_LOCAL_MUX]),
            TIMEOUT,
        )
        .await
        .map_err(qmi("QoS mux"))?;
        qos.call(
            Message::request(QOS_BIND_SUBSCRIPTION).with(0x01, SUBSCRIPTION_NONE.to_le_bytes()),
            TIMEOUT,
        )
        .await
        .map_err(qmi("QoS subscription"))?;
        let link_local = wds_on(endpoint, LINK_LOCAL_MUX, SUBSCRIPTION_NONE, IPV6).await?;
        let msg = Message::request(WDS_START_NETWORK)
            .with(0x14, LINK_LOCAL_APN.as_bytes())
            .with(0x19, [IPV6])
            .with(0x34, TECHNOLOGY_LINK_LOCAL.to_le_bytes())
            .with(0x35, [CALL_EMBEDDED]);
        let link_local_handle = start(&link_local, msg)
            .await
            .map_err(qmi("link-local session"))?;

        let udp = UdpSocket::bind(SocketAddrV6::new(address, 0, 0, index))
            .and_then(Async::new)
            .map_err(net)?;

        // Step 2: the connection manager.
        let dcm = Socket::new().map_err(|e| format!("QRTR: {e}"))?;
        qrtr::offer(&dcm, DCM, DCM_VERSION)
            .await
            .map_err(|e| format!("offering the connection manager: {e}"))?;
        Ok(Self {
            config,
            endpoint,
            imsa,
            imsa_sec,
            nas,
            _qos: qos,
            link_local,
            link_local_handle,
            _link: link,
            index,
            udp,
            dcm,
            modem: None,
            handshake: None,
            probe_ports: Vec::new(),
            hello_fallback_at: None,
            properties_sent: false,
            bearers: Vec::new(),
            reported_bearers: [false, false],
            txn: 0,
        })
    }

    fn sync_bearer_reports(&mut self, report: &impl Fn(Report)) {
        for (idx, sub) in [
            (0usize, data::SUBSCRIPTION_PRIMARY),
            (1usize, data::SUBSCRIPTION_SECONDARY),
        ] {
            let active = self.bearers.iter().any(|b| b.subscription == sub);
            if self.reported_bearers[idx] != active {
                self.reported_bearers[idx] = active;
                report(Report::Bearer {
                    subscription: sub,
                    active,
                });
            }
        }
    }

    async fn stop_all_bearers(&mut self) {
        for b in self.bearers.drain(..) {
            log(format!(
                "stopping bearer on cleanup (handle={:#x} mux={} req_id={} leases={})",
                b.handle,
                b.mux,
                format_hex_compact(&b.token),
                1 + b.aliases.len()
            ));
            if let Err(e) = data::stop(&b.wds, b.handle).await {
                log(format!("stopping IMS bearer mux={}: {e}", b.mux));
            }
        }
    }

    /// Drops `token`'s lease on whichever physical bearer holds it. Stops and
    /// removes that physical bearer only when its last lease goes away.
    /// Returns the bearer's `(pdp_id, subscription)` when `token` held a lease.
    async fn drop_lease(&mut self, token: &[u8]) -> Option<(u8, u32)> {
        let idx = self
            .bearers
            .iter()
            .position(|b| b.token == token || b.aliases.iter().any(|t| t == token))?;
        let pdp_id = dcm_pdp_id_for_mux(self.bearers[idx].mux);
        let subscription = self.bearers[idx].subscription;
        let remaining = {
            let b = &mut self.bearers[idx];
            release_lease(&mut b.token, &mut b.aliases, token)
        };
        if remaining == Some(0) {
            if let Some(b) = remove_by_token(&mut self.bearers, token, |b| b.token.as_slice()) {
                log(format!(
                    "IMS bearer last lease released (req_id={} mux={} sub={} handle={:#x}); stopping",
                    format_hex_compact(token),
                    b.mux,
                    b.subscription,
                    b.handle
                ));
                if let Err(e) = data::stop(&b.wds, b.handle).await {
                    log(format!("stopping the IMS bearer mux={}: {e}", b.mux));
                }
            }
        } else {
            let b = &self.bearers[idx];
            log(format!(
                "IMS bearer lease released (req_id={} mux={} sub={} handle={:#x} remaining={})",
                format_hex_compact(token),
                b.mux,
                b.subscription,
                b.handle,
                remaining.unwrap_or(1)
            ));
        }
        Some((pdp_id, subscription))
    }

    /// Stops and removes a physical bearer matched by its 1-byte `pdp_id`
    /// (`TLV 0x01` in `QMI_IMS_DCM_PDP_DEACTIVATE_REQ_V01`). Returns
    /// `(pdp_id, subscription, all_leases)` when a matching bearer existed.
    async fn drop_bearer_by_pdp_id(&mut self, pdp_id: u8) -> Option<(u8, u32, Vec<Vec<u8>>)> {
        let idx = self
            .bearers
            .iter()
            .position(|b| dcm_pdp_id_for_mux(b.mux) == pdp_id)?;
        let b = self.bearers.remove(idx);
        let leases = all_leases(&b.token, &b.aliases);
        log(format!(
            "IMS bearer deactivated by pdp_id={pdp_id:#04x} (mux={} sub={} handle={:#x} leases={}); stopping",
            b.mux,
            b.subscription,
            b.handle,
            leases.len()
        ));
        if let Err(e) = data::stop(&b.wds, b.handle).await {
            log(format!("stopping the IMS bearer mux={}: {e}", b.mux));
        }
        Some((pdp_id, b.subscription, leases))
    }

    /// Answers the modem and follows registration until something fails.
    async fn serve(
        &mut self,
        wake: &async_channel::Receiver<()>,
        report: &impl Fn(Report),
        attempt_pause: &mut Duration,
        reconnect_step: &mut usize,
    ) -> Result<ServeOutcome, String> {
        let result = self
            .serve_loop(wake, report, attempt_pause, reconnect_step)
            .await;
        self.stop_all_bearers().await;
        let _ = data::stop(&self.link_local, self.link_local_handle).await;
        result
    }

    async fn serve_loop(
        &mut self,
        ext_wake_rx: &async_channel::Receiver<()>,
        report: &impl Fn(Report),
        attempt_pause: &mut Duration,
        reconnect_step: &mut usize,
    ) -> Result<ServeOutcome, String> {
        let mut dcm_buf = vec![0u8; 65536];
        let mut udp_buf = vec![0u8; 4096];
        let mut attempt = Attempt::start_with_pause(*attempt_pause);
        let mut sec_attempt = Attempt::start_with_pause(*attempt_pause);
        let mut reconnect = ReconnectWatch::new(*reconnect_step);
        if let Some(sub) = ims_only_subscription() {
            log(format!(
                "single-SIM IMS filter active: DMAIL_IMS_ONLY_SUB={sub}"
            ));
        }
        precheck_dual_sim_ims_profiles().await;
        match self
            .imsa
            .call(Message::request(IMSA_GET_REGISTRATION_STATUS), TIMEOUT)
            .await
        {
            Ok(reply) => {
                let info = parse_registration_status(&reply);
                log(format!("IMSA[sim1] initial: {}", info.summary()));
                if let Some(up) = info.is_registered() {
                    if let Some(r) = attempt.registered(up) {
                        report(Report::Primary(r));
                    }
                    reconnect.on_registered(up, self.bearers.is_empty(), Instant::now());
                }
            }
            Err(e) => log(format!("IMSA[sim1] initial status query failed: {e}")),
        }
        if let Some(ref imsa2) = self.imsa_sec {
            match imsa2
                .call(Message::request(IMSA_GET_REGISTRATION_STATUS), TIMEOUT)
                .await
            {
                Ok(reply) => {
                    let info = parse_registration_status(&reply);
                    log(format!("IMSA[sim2] initial: {}", info.summary()));
                    if let Some(up) = info.is_registered()
                        && let Some(r) = sec_attempt.registered(up)
                    {
                        report(Report::Secondary(r));
                    }
                }
                Err(e) => {
                    log(format!(
                        "IMSA[sim2] initial query unsupported ({e}); keeping IMSA[sim2] indications + bearer tracking"
                    ));
                }
            }
        }
        let result = 'serve: loop {
            let turn = {
                let dcm = async {
                    self.dcm
                        .recv_from(&mut dcm_buf)
                        .await
                        .map(|(n, from)| Turn::Dcm(n, from))
                        .map_err(|e| format!("connection manager: {e}"))
                };
                let udp = async {
                    self.udp
                        .recv_from(&mut udp_buf)
                        .await
                        .map(|(n, _)| Turn::Udp(n))
                        .map_err(|e| format!("handshake: {e}"))
                };
                let imsa = async {
                    self.imsa
                        .indication()
                        .await
                        .map(Turn::Imsa)
                        .map_err(|e| format!("IMSA: {e}"))
                };
                let imsa2 = async {
                    match &self.imsa_sec {
                        Some(c) => Ok(Turn::Imsa2(
                            c.indication().await.map_err(|e| format!("IMSA2: {e}")),
                        )),
                        None => future::pending().await,
                    }
                };
                let nas = async {
                    self.nas
                        .indication()
                        .await
                        .map(Turn::Nas)
                        .map_err(|e| format!("NAS: {e}"))
                };
                let ext_wake = async {
                    match ext_wake_rx.recv().await {
                        Ok(()) => Ok(Turn::Wake),
                        Err(_) => future::pending().await,
                    }
                };
                let wake = next_wake(
                    next_wake(attempt.wake(), self.hello_fallback_at),
                    reconnect.wake(),
                );
                let time = async {
                    match wake {
                        Some(at) => Timer::at(at).await,
                        None => future::pending().await,
                    };
                    Ok(Turn::Time)
                };
                let mut bearer_futs: Vec<Pin<Box<dyn Future<Output = Result<Turn, String>> + '_>>> =
                    self.bearers
                        .iter()
                        .map(|b| {
                            let fut: Pin<Box<dyn Future<Output = Result<Turn, String>> + '_>> =
                                Box::pin(async move {
                                    b.wds
                                        .indication()
                                        .await
                                        .map(|m| Turn::Bearer(b.token.clone(), m))
                                        .map_err(|e| format!("bearer mux={}: {e}", b.mux))
                                });
                            fut
                        })
                        .collect();
                let bearer = future::poll_fn(|cx| {
                    for f in &mut bearer_futs {
                        if let Poll::Ready(res) = f.as_mut().poll(cx) {
                            return Poll::Ready(res);
                        }
                    }
                    Poll::Pending
                });
                let outcome = future::or(
                    future::or(
                        future::or(dcm, udp),
                        future::or(future::or(imsa, imsa2), nas),
                    ),
                    future::or(future::or(bearer, ext_wake), time),
                )
                .await;
                match outcome {
                    Ok(t) => t,
                    Err(e) => break Err(e),
                }
            };
            match turn {
                Turn::Dcm(n, from) => {
                    if from.port == qrtr::PORT_CTRL {
                        continue;
                    }
                    if let Ok(msg) = Message::decode(&dcm_buf[..n])
                        && msg.kind == Kind::Request
                    {
                        self.modem = Some(from);
                        if let Err(e) = self.on_request(msg, from).await {
                            break Err(e);
                        }
                        self.sync_bearer_reports(report);
                        reconnect.on_bearers_changed(
                            attempt.registered,
                            self.bearers.is_empty(),
                            Instant::now(),
                        );
                    }
                }
                Turn::Udp(n) => {
                    let kind = udp_buf[..n]
                        .get(4..8)
                        .map(|k| u32::from_le_bytes(k.try_into().unwrap()));
                    if kind == Some(HELLO_REPLY) {
                        if let Err(e) = self.send_properties().await {
                            break Err(e);
                        }
                    } else {
                        log(format!("handshake UDP kind={kind:?} ({n} bytes)"));
                    }
                }
                Turn::Imsa(msg) => match msg.id {
                    IMSA_REGISTRATION_CHANGED => {
                        let info = parse_registration_changed(&msg);
                        log(format!("IMSA[sim1] reg ind: {}", info.summary()));
                        if let Some(up) = info.is_registered() {
                            if let Some(r) = attempt.registered(up) {
                                report(Report::Primary(r));
                            }
                            reconnect.on_registered(up, self.bearers.is_empty(), Instant::now());
                        }
                    }
                    IMSA_SERVICES_CHANGED => {
                        let svc = parse_services_changed(&msg);
                        if svc.voice.is_none() && svc.sms.is_none() {
                            log(format!(
                                "IMSA[sim1] svc ind: empty (tlvs={})",
                                tlv_shapes(&msg)
                            ));
                        } else {
                            log(format!(
                                "IMSA[sim1] svc ind: voice={}({}) sms={}({})",
                                service_status_name(svc.voice),
                                service_tech_name(svc.voice_tech),
                                service_status_name(svc.sms),
                                service_tech_name(svc.sms_tech),
                            ));
                        }
                    }
                    other => {
                        log(format!("IMSA[sim1] ind {other:#06x}"));
                    }
                },
                Turn::Imsa2(Ok(msg)) => match msg.id {
                    IMSA_REGISTRATION_CHANGED => {
                        let info = parse_registration_changed(&msg);
                        log(format!("IMSA[sim2] reg ind: {}", info.summary()));
                        if let Some(up) = info.is_registered()
                            && let Some(r) = sec_attempt.registered(up)
                        {
                            report(Report::Secondary(r));
                        }
                    }
                    IMSA_SERVICES_CHANGED => {
                        let svc = parse_services_changed(&msg);
                        if svc.voice.is_none() && svc.sms.is_none() {
                            log(format!(
                                "IMSA[sim2] svc ind: empty (tlvs={})",
                                tlv_shapes(&msg)
                            ));
                        } else {
                            log(format!(
                                "IMSA[sim2] svc ind: voice={}({}) sms={}({})",
                                service_status_name(svc.voice),
                                service_tech_name(svc.voice_tech),
                                service_status_name(svc.sms),
                                service_tech_name(svc.sms_tech),
                            ));
                        }
                    }
                    other => {
                        log(format!("IMSA[sim2] ind {other:#06x}"));
                    }
                },
                Turn::Imsa2(Err(e)) => {
                    log(format!("dropping secondary IMSA watch: {e}"));
                    self.imsa_sec = None;
                }
                Turn::Nas(msg) => {
                    if msg.id == network::NETWORK_REJECT
                        && let Some(r) = network::parse_reject(&msg)
                        && r.domain >= 2
                        && PS_REFUSED.contains(&r.cause)
                        && let Some(r) =
                            attempt.give_up(Instant::now(), "the network refused packet service")
                    {
                        reconnect.disarm();
                        report(Report::Primary(r));
                    }
                }
                Turn::Wake => {
                    if attempt.retry_at.is_some() {
                        attempt.pause = FIRST_PAUSE;
                        break Ok(ServeOutcome::Reconnect("network reattached".to_owned()));
                    }
                }
                Turn::Time => {
                    let now = Instant::now();
                    if self.hello_fallback_at.is_some_and(|at| at <= now) {
                        self.hello_fallback_at = None;
                        if !self.properties_sent && self.handshake.is_some() {
                            log("no HELLO_REPLY in 1.5s, sending properties fallback");
                            if let Err(e) = self.send_properties().await {
                                break Err(e);
                            }
                        }
                    }
                    if let Some(action) = attempt.timer_action(now) {
                        match action {
                            TimerAction::Report(r) => {
                                if r == Registration::Off {
                                    reconnect.disarm();
                                }
                                report(Report::Primary(r));
                            }
                            TimerAction::Reconnect => {
                                break Ok(ServeOutcome::Reconnect("trying again".to_owned()));
                            }
                        }
                    }
                    if let Some(delay) = reconnect.poll_timer(now) {
                        break Ok(ServeOutcome::Reconnect(format!(
                            "registration lost with no IMS bearer for {} s",
                            delay.as_secs()
                        )));
                    }
                }
                Turn::Bearer(token, msg) => {
                    if msg.id == data::WDS_PACKET_SERVICE_STATUS
                        && matches!(data::parse_status(&msg), Some((Status::Disconnected, _)))
                    {
                        let Some(idx) = self
                            .bearers
                            .iter()
                            .position(|b| {
                                b.token == token || b.aliases.iter().any(|t| t.as_slice() == token)
                            })
                        else {
                            continue;
                        };
                        let b = self.bearers.remove(idx);
                        let pdp_id = dcm_pdp_id_for_mux(b.mux);
                        log(format!(
                            "the IMS bearer went down (req_id={} mux={} sub={} pdp_id={pdp_id:#04x} handle={:#x})",
                            format_hex_compact(&b.token),
                            b.mux,
                            b.subscription,
                            b.handle
                        ));
                        for leased in all_leases(&b.token, &b.aliases) {
                            if let Err(e) = self.indicate(pdp_id, b.subscription, &leased, None).await {
                                break 'serve Err(e);
                            }
                        }
                        self.sync_bearer_reports(report);
                        reconnect.on_bearers_changed(
                            attempt.registered,
                            self.bearers.is_empty(),
                            Instant::now(),
                        );
                    }
                }
            }
        };
        *attempt_pause = attempt.pause;
        *reconnect_step = reconnect.step;
        result
    }

    async fn reply(&self, msg: Message, to: Addr) -> Result<(), String> {
        self.dcm
            .send_to(&msg.encode(), to)
            .await
            .map_err(|e| format!("connection manager: {e}"))
    }

    async fn indicate(
        &mut self,
        pdp_id: u8,
        subscription: u32,
        token: &[u8],
        address: Option<IpAddr>,
    ) -> Result<(), String> {
        let Some(to) = self.modem else {
            return Ok(());
        };
        self.txn = self.txn.wrapping_add(1);
        self.reply(
            bearer_indication(self.txn, pdp_id, subscription, token, address),
            to,
        )
        .await
    }

    async fn on_request(&mut self, msg: Message, from: Addr) -> Result<(), String> {
        match msg.id {
            DCM_ACTIVATE => {
                let token = msg.tlv(0x10).unwrap_or(&[0; 4]).to_vec();
                let apn = activation_apn(&msg).unwrap_or_default();
                let req_sub = activation_subscription(&msg);
                let only_sub = ims_only_subscription();
                // A failure after a success reply resets the phone: refuse in
                // the reply itself.
                let started = if !apn.eq_ignore_ascii_case(BEARER_APN) {
                    Err(format!("no bearer for APN {apn:?}"))
                } else if only_sub.is_some_and(|want| want != req_sub) {
                    Err(format!(
                        "skipping sub={req_sub} due to DMAIL_IMS_ONLY_SUB={}",
                        only_sub.unwrap_or(0)
                    ))
                } else {
                    self.start_bearer(&msg, token.clone()).await
                };
                let tok_hex = format_hex_compact(&token);
                log(format!(
                    "DCM activate: txn={} apn={apn:?} req_id={tok_hex} tlvs={} 0x11={:?} 0x12={:?} 0x13={:?}",
                    msg.txn,
                    tlv_shapes(&msg),
                    u32_tlv(&msg, 0x11),
                    u32_tlv(&msg, 0x12),
                    u32_tlv(&msg, 0x13)
                ));
                match started {
                    Ok((handle, mux, subscription, address, mode, reused)) => {
                        let pdp_id = dcm_pdp_id_for_mux(mux);
                        let family = if address.is_ipv6() { "IPv6" } else { "IPv4" };
                        let what = if reused { "reused" } else { "up" };
                        log(format!(
                            "IMS bearer {what} (apn={apn:?} sub={subscription} pdp_id={pdp_id:#04x} family={family} mode={mode} req_id={tok_hex} mux={mux} handle={handle:#x} active={})",
                            self.bearers.len()
                        ));
                        let reply = answer(&msg, DCM_OK)
                            .with(0x10, [pdp_id])
                            .with(0x11, token.clone())
                            .with(0x12, subscription.to_le_bytes());
                        self.reply(reply, from).await?;
                        self.indicate(pdp_id, subscription, &token, Some(address))
                            .await
                    }
                    Err(e) => {
                        log(format!(
                            "refusing a bearer (apn={apn:?} req_id={tok_hex}): {e}"
                        ));
                        self.reply(answer(&msg, DCM_FAILED), from).await
                    }
                }
            }
            DCM_DEACTIVATE => {
                let req_pdp = msg.tlv(0x01).and_then(|v| v.first().copied());
                let raw_tok = msg.tlv(0x10);
                log(format!(
                    "DCM deactivate: txn={} pdp_id={:?} tlvs={} preview=[{}]",
                    msg.txn,
                    req_pdp,
                    tlv_shapes(&msg),
                    dcm_tlv_preview(&msg)
                ));
                let matched_by_tok = raw_tok
                    .filter(|t| valid_token(t))
                    .and_then(|tok| {
                        self.bearers
                            .iter()
                            .find(|b| b.token == tok || b.aliases.iter().any(|a| a == tok))
                            .map(|b| (dcm_pdp_id_for_mux(b.mux), b.subscription, tok.to_vec()))
                    });
                let matched_by_pdp = req_pdp.and_then(|pdp| {
                    self.bearers
                        .iter()
                        .find(|b| dcm_pdp_id_for_mux(b.mux) == pdp)
                        .map(|b| (pdp, b.subscription))
                });
                let reply_pdp = req_pdp
                    .or_else(|| matched_by_tok.as_ref().map(|(p, _, _)| *p))
                    .unwrap_or(DCM_BEARER);
                let mut reply = answer(&msg, DCM_OK).with(0x10, [reply_pdp]);
                if let Some(tok) = raw_tok.filter(|t| valid_token(t)) {
                    reply = reply.with(0x11, tok.to_vec());
                }
                if let Some(sub) = matched_by_tok
                    .as_ref()
                    .map(|(_, s, _)| *s)
                    .or_else(|| matched_by_pdp.map(|(_, s)| s))
                {
                    reply = reply.with(0x12, sub.to_le_bytes());
                }
                self.reply(reply, from).await?;
                if let Some((_, _, tok)) = matched_by_tok {
                    if let Some((pdp_id, subscription)) = self.drop_lease(&tok).await {
                        // Down indication is for the deactivated req_id only;
                        // other leases on the same bearer stay up.
                        self.indicate(pdp_id, subscription, &tok, None).await?;
                    }
                } else if let Some(pdp) = req_pdp
                    && let Some((pdp_id, subscription, leases)) =
                        self.drop_bearer_by_pdp_id(pdp).await
                {
                    for leased in leases {
                        self.indicate(pdp_id, subscription, &leased, None).await?;
                    }
                }
                Ok(())
            }
            DCM_GET_IP_ADDRESS => {
                let req_pdp = msg.tlv(0x01).and_then(|v| v.first().copied());
                log(format!(
                    "DCM get_ip_address: txn={} pdp_id={:?} tlvs={} preview=[{}]",
                    msg.txn,
                    req_pdp,
                    tlv_shapes(&msg),
                    dcm_tlv_preview(&msg)
                ));
                let found = req_pdp.and_then(|pdp| {
                    self.bearers
                        .iter()
                        .position(|b| dcm_pdp_id_for_mux(b.mux) == pdp)
                });
                if let Some(idx) = found {
                    let pdp_id = req_pdp.unwrap();
                    let address = match bearer_address(
                        &self.bearers[idx].wds,
                        self.bearers[idx].family,
                    )
                    .await
                    {
                        Ok(addr) if !addr.is_unspecified() => addr,
                        _ => self.bearers[idx].address,
                    };
                    log(format!(
                        "DCM get_ip_address: pdp_id={pdp_id:#04x} mux={} sub={} family=IPv{}",
                        self.bearers[idx].mux,
                        self.bearers[idx].subscription,
                        self.bearers[idx].family
                    ));
                    self.reply(answer(&msg, DCM_OK), from).await?;
                    self.txn = self.txn.wrapping_add(1);
                    self.reply(get_ip_address_indication(self.txn, pdp_id, address), from)
                        .await
                } else {
                    log(format!(
                        "DCM get_ip_address: no active bearer for pdp_id={req_pdp:?} (active={})",
                        self.bearers.len()
                    ));
                    self.reply(answer(&msg, DCM_FAILED), from).await
                }
            }
            DCM_LINK_ADDRESS => {
                self.reply(answer(&msg, DCM_OK), from).await?;
                if let Some(end) = parse_link_address(&msg) {
                    log(format!(
                        "DCM link address: port={} id={} (sending hello)",
                        end.port, end.id
                    ));
                    // Step 3: the handshake.
                    let to = SocketAddrV6::new(end.address, end.port, 0, self.index);
                    self.udp
                        .send_to(&hello(end.id), to)
                        .await
                        .map_err(|e| format!("handshake: {e}"))?;
                    let is_new = self.handshake.as_ref() != Some(&end);
                    self.handshake = Some(end);
                    if is_new {
                        self.properties_sent = false;
                        self.hello_fallback_at = Some(Instant::now() + HELLO_FALLBACK_DELAY);
                    }
                } else if let Some(p) = parse_probe_link_address(&msg) {
                    log(format!(
                        "DCM probe address: slot={} role={} port={}",
                        p.slot, p.role, p.port
                    ));
                    if !self.probe_ports.contains(&p) {
                        self.probe_ports.push(p);
                    }
                    if self.properties_sent
                        && let Err(e) = self.send_probe_port(p).await
                    {
                        log(format!("DCM probe send failed: {e}"));
                    }
                } else {
                    log(format!(
                        "DCM link address: unparseable TLV ({})",
                        link_address_summary(&msg)
                    ));
                }
                Ok(())
            }
            other => {
                log(format!(
                    "DCM unhandled request {other:#06x}: txn={} tlvs={} preview=[{}]",
                    msg.txn,
                    tlv_shapes(&msg),
                    dcm_tlv_preview(&msg)
                ));
                self.reply(answer(&msg, DCM_OK), from).await
            }
        }
    }

    async fn send_probe_port(&self, p: ProbePort) -> Result<(), String> {
        let to = |port| SocketAddrV6::new(p.address, port, 0, self.index);
        if p.role == 0 {
            self.udp
                .send_to(&probe(self.config), to(p.port))
                .await
                .map_err(|e| format!("probe port {}: {e}", p.port))?;
            if p.port > 1 {
                self.udp
                    .send_to(&[0], to(p.port - 1))
                    .await
                    .map_err(|e| format!("probe companion port {}: {e}", p.port - 1))?;
            }
        } else {
            self.udp
                .send_to(&[0], to(p.port))
                .await
                .map_err(|e| format!("probe aux port {}: {e}", p.port))?;
        }
        Ok(())
    }

    async fn send_properties(&mut self) -> Result<(), String> {
        self.hello_fallback_at = None;
        if self.properties_sent {
            return Ok(());
        }
        let Some(end) = &self.handshake else {
            return Ok(());
        };
        let end_addr = end.address;
        let to = |port| SocketAddrV6::new(end_addr, port, 0, self.index);
        let send = async {
            self.udp
                .send_to(&properties(end.id, self.config), to(end.port))
                .await?;
            self.udp
                .send_to(&probe(self.config), to(PROBE_PORT))
                .await?;
            self.udp.send_to(&[0], to(PROBE_PORT_2)).await
        };
        send.await.map_err(|e| format!("handshake: {e}"))?;
        let extra_ports = self.probe_ports.clone();
        for p in extra_ports {
            if !(p.role == 0 && p.port == PROBE_PORT && p.address == end_addr)
                && let Err(e) = self.send_probe_port(p).await
            {
                log(format!("DCM probe send failed: {e}"));
            }
        }
        self.properties_sent = true;
        log("properties sent");
        Ok(())
    }

    /// Step 4: starts a physical bearer on its own mux ID and WDS client.
    /// Exact repeats of a live primary activation reuse it; an explicit
    /// internal 236 (call already present) on a family with a live bearer
    /// shares that bearer for `token` as an extra lease without stopping any
    /// handle. Respects stock IPv4-only profiles (`pdp=0` -> IPv4 first) while
    /// keeping IPv6 first for dual-stack/IPv6 profiles (Iliad refuses IPv4 on
    /// its IMS profile, nx809j 2026-11-02).
    async fn start_bearer(
        &mut self,
        msg: &Message,
        token: Vec<u8>,
    ) -> Result<(u32, u8, u32, IpAddr, String, bool), String> {
        if let Some((handle, mux, subscription, address, mode)) =
            self.reuse_bearer(msg, &token).await
        {
            return Ok((handle, mux, subscription, address, mode, true));
        }
        let _ = self.drop_lease(&token).await;
        let subscription = activation_subscription(msg);
        let used: Vec<u8> = self.bearers.iter().map(|b| b.mux).collect();
        let mux = alloc_bearer_mux_for_sub_with_only(&used, subscription, ims_only_subscription())
            .ok_or_else(|| "no free IMS bearer mux ID".to_owned())?;
        let discovered = match client(service::WDS, "WDS").await {
            Ok(probe_wds) if data::bind_subscription(&probe_wds, subscription).await.is_ok() => {
                discover_ims_profile(&probe_wds, subscription).await
            }
            _ => None,
        };
        let discovered_profile = discovered.map(|(idx, _)| idx);
        let discovered_pdp = discovered.and_then(|(_, pdp)| pdp);
        let families = bearer_family_order(discovered_pdp);
        let mut refused = Vec::new();
        let mut saw_236 = false;
        for family in families {
            let wds = wds_on(
                self.endpoint,
                mux,
                subscription,
                family,
            )
            .await?;
            let (mut mode, start_msg) = initial_start_msg(discovered_profile, family);
            let mut reply = wds
                .request(start_msg, START_TIMEOUT)
                .await
                .map_err(|e| e.to_string())?;
            if let Some(prof) = discovered_profile
                && family == IPV6
                && ipv6_disabled_on_profile(&reply)
            {
                log(format!(
                    "IMS bearer mux={mux} IPv6 profile {prof} reported internal 231; upgrading pdp_type -> 3 (IPv4v6) on demand"
                ));
                if wds
                    .call(
                        modify_profile_pdp_request(PROFILE_TYPE_3GPP, prof, PDP_TYPE_IPV4V6),
                        TIMEOUT,
                    )
                    .await
                    .is_ok()
                {
                    reply = wds
                        .request(start_profile_msg(prof, IPV6), START_TIMEOUT)
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
            if let Some(prof) = discovered_profile
                && (invalid_profile_id(&reply)
                    || (family == IPV6 && ipv6_disabled_on_profile(&reply)))
            {
                log(format!(
                    "IMS bearer mux={mux} IPv{family} profile {prof} rejected ({}), retrying with APN",
                    data::end_reason(&reply)
                ));
                mode = "apn".to_owned();
                reply = wds
                    .request(start_apn_msg(family), START_TIMEOUT)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let handle = match (reply.result(), reply.tlv(0x01)) {
                (Ok(()), Some(&[a, b, c, d])) => u32::from_le_bytes([a, b, c, d]),
                (result, _) => {
                    let e = result
                        .err()
                        .unwrap_or(Error::Malformed("no session handle"));
                    let why = data::end_reason(&reply);
                    log(format!(
                        "IMS bearer mux={mux} IPv{family} refused (mode={mode}): {e}, {why}"
                    ));
                    if call_already_present(&reply) {
                        saw_236 = true;
                        if let Some(shared) = self
                            .try_share_bearer(&token, subscription, Some(family))
                            .await
                        {
                            return Ok(shared);
                        }
                    }
                    refused.push(format!("IPv{family} ({mode}): {e}, {why}"));
                    continue;
                }
            };
            match bearer_settings(&wds, family).await {
                Ok((address, reply)) => {
                    log(format!(
                        "IMS bearer mux={mux} IPv{family} settings: {}",
                        bearer_settings_summary(&reply)
                    ));
                    self.bearers.push(Bearer {
                        wds,
                        handle,
                        token,
                        aliases: Vec::new(),
                        mux,
                        subscription,
                        family,
                        address,
                        mode: mode.clone(),
                        activation: msg.clone(),
                    });
                    return Ok((handle, mux, subscription, address, mode, false));
                }
                Err(e) => {
                    let _ = data::stop(&wds, handle).await;
                    return Err(format!("bearer address: {e}"));
                }
            }
        }
        if saw_236 {
            if let Some(shared) = self.try_share_bearer(&token, subscription, None).await {
                return Ok(shared);
            }
            log(format!(
                "IMS bearer internal 236 had no matching live bearer to share (active={})",
                self.bearers.len()
            ));
        }
        Err(refused.join("; "))
    }

    async fn try_share_bearer(
        &mut self,
        token: &[u8],
        subscription: u32,
        wanted_family: Option<u8>,
    ) -> Option<(u32, u8, u32, IpAddr, String, bool)> {
        let metas: Vec<(u32, u8)> = self
            .bearers
            .iter()
            .map(|b| (b.subscription, b.family))
            .collect();
        let candidates = share_candidate_indices_for_sub(&metas, subscription, wanted_family);
        let mut shared = None;
        for idx in candidates {
            let b = &self.bearers[idx];
            match bearer_address(&b.wds, b.family).await {
                Ok(address) if still_active_address(b.address, address) => {
                    shared = Some((idx, address));
                    break;
                }
                Ok(address) => {
                    log(format!(
                        "IMS bearer mux={} IPv{} not shareable on internal 236: address changed ({} -> {})",
                        b.mux, b.family, b.address, address
                    ));
                }
                Err(e) => {
                    log(format!(
                        "IMS bearer mux={} IPv{} not shareable on internal 236: query failed ({e})",
                        b.mux, b.family
                    ));
                }
            }
        }
        let (idx, address) = shared?;
        let old = &mut self.bearers[idx];
        add_lease(&old.token, &mut old.aliases, token);
        log(format!(
            "IMS bearer sharing live call on verbose internal 236 (mux={} sub={} handle={:#x} family=IPv{} req_id={} leases={})",
            old.mux,
            old.subscription,
            old.handle,
            old.family,
            format_hex_compact(token),
            1 + old.aliases.len()
        ));
        // Never stop any handle here: both the failed new start (no session
        // handle) and the owner stay up.
        Some((
            old.handle,
            old.mux,
            old.subscription,
            address,
            "shared".to_owned(),
            true,
        ))
    }

    /// A repeat of an activation for a bearer that is still live: the same
    /// valid 4-byte token and the same complete request TLV content (ignoring
    /// txn). The bearer's own WDS client must still report its address; only
    /// then is its original client, handle and mux reused.
    async fn reuse_bearer(
        &self,
        msg: &Message,
        token: &[u8],
    ) -> Option<(u32, u8, u32, IpAddr, String)> {
        let old = self
            .bearers
            .iter()
            .find(|b| b.token == token || b.aliases.iter().any(|t| t == token))?;
        if !matches_bearer_lease(&old.activation, &old.token, &old.aliases, msg, token) {
            return None;
        }
        let address = bearer_address(&old.wds, old.family).await.ok()?;
        if !still_active_address(old.address, address) {
            return None;
        }
        Some((
            old.handle,
            old.mux,
            old.subscription,
            address,
            old.mode.clone(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ImsConfig {
        ImsConfig {
            manufacturer: "nubia".into(),
            model: "NX809J".into(),
            build: "B1".into(),
            release: "16".into(),
            sdk: "36".into(),
            device: "NX809J".into(),
        }
    }

    #[test]
    fn reads_link_address() {
        let mut link = vec![0x90, 0x23, 0, 0, 0, 0];
        let text = b"fe80::2\0";
        link.push(text.len() as u8);
        link.extend_from_slice(text);
        let msg = Message::request(DCM_LINK_ADDRESS)
            .with(0x01, link)
            .with(0x12, [7, 0]);
        assert_eq!(
            parse_link_address(&msg),
            Some(ModemEnd {
                address: "fe80::2".parse().unwrap(),
                port: 0x2390,
                id: 7,
            })
        );
        assert_eq!(
            parse_link_address(&Message::request(DCM_LINK_ADDRESS)),
            None
        );
    }

    #[test]
    fn lays_out_properties() {
        let out = properties(9, &config());
        assert_eq!(out.len(), 16 + 5 * (8 + PROPERTY_SIZE));
        assert_eq!(
            &out[..16],
            &words(&[9, PROPERTIES, out.len() as u32, 5])[..]
        );
        // Model: key 2, length 6, then the text padded.
        let model = 16 + 8 + PROPERTY_SIZE;
        assert_eq!(&out[model..model + 8], &words(&[2, 6])[..]);
        assert_eq!(&out[model + 8..model + 14], b"NX809J");
        assert_eq!(out[model + 14], 0);
    }

    #[test]
    fn attempts_end_and_come_back() {
        let mut a = Attempt::start();
        let start = a.wake().unwrap();
        assert_eq!(a.timer_action(start - Duration::from_secs(1)), None);
        assert_eq!(
            a.timer_action(start),
            Some(TimerAction::Report(Registration::Off))
        );
        let retry = a.wake().unwrap();
        assert_eq!(retry - start, FIRST_PAUSE);
        assert_eq!(a.give_up(retry, "again"), None);
        assert_eq!(a.timer_action(retry), Some(TimerAction::Reconnect));
        assert_eq!(a.registered(true), Some(Registration::Registered));
        assert_eq!(a.registered(true), None);
        assert_eq!(a.wake(), None);
        assert_eq!(a.pause, FIRST_PAUSE);
        assert_eq!(a.registered(false), Some(Registration::Registering));
        assert!(a.wake().is_some());
    }

    #[test]
    fn reconnect_watch_rebuilds_after_loss_with_backoff_and_cancels_on_recovery() {
        let t0 = Instant::now();
        let mut w = ReconnectWatch::new(0);
        // Cold start without ever being registered or having a bearer does not arm.
        w.on_registered(false, true, t0);
        assert_eq!(w.wake(), None);
        assert_eq!(w.poll_timer(t0 + Duration::from_secs(300)), None);

        // Once registered, losing registration while a bearer is still live waits.
        w.on_registered(true, false, t0);
        w.on_registered(false, false, t0 + Duration::from_secs(1));
        assert_eq!(w.wake(), None);

        // Dropping the last bearer arms the 20 s reconnect timer.
        let drop_at = t0 + Duration::from_secs(2);
        w.on_bearers_changed(false, true, drop_at);
        assert_eq!(w.wake(), Some(drop_at + Duration::from_secs(20)));
        assert_eq!(w.poll_timer(drop_at + Duration::from_secs(19)), None);

        // A new bearer arriving before the deadline cancels the timer.
        w.on_bearers_changed(false, false, drop_at + Duration::from_secs(10));
        assert_eq!(w.wake(), None);

        // Dropping again backs off 20 s -> 60 s -> 180 s (capped at 180 s).
        let d1 = t0 + Duration::from_secs(30);
        w.on_bearers_changed(false, true, d1);
        assert_eq!(w.poll_timer(d1 + Duration::from_secs(20)), Some(Duration::from_secs(20)));
        assert_eq!(w.step, 1);

        let mut w2 = ReconnectWatch::new(w.step);
        w2.mark_active();
        let d2 = t0 + Duration::from_secs(60);
        w2.on_bearers_changed(false, true, d2);
        assert_eq!(w2.poll_timer(d2 + Duration::from_secs(59)), None);
        assert_eq!(w2.poll_timer(d2 + Duration::from_secs(60)), Some(Duration::from_secs(60)));
        assert_eq!(w2.step, 2);

        let mut w3 = ReconnectWatch::new(w2.step);
        w3.mark_active();
        let d3 = t0 + Duration::from_secs(150);
        w3.on_bearers_changed(false, true, d3);
        assert_eq!(w3.poll_timer(d3 + Duration::from_secs(180)), Some(Duration::from_secs(180)));
        assert_eq!(w3.step, 2);

        // Successful registration resets backoff back to 20 s.
        w3.on_registered(true, false, d3 + Duration::from_secs(181));
        assert_eq!(w3.step, 0);
        assert_eq!(w3.wake(), None);
    }

    #[test]
    fn reconnect_watch_arms_in_reverse_drop_then_deregister_order_and_disarms() {
        let t0 = Instant::now();
        let mut w = ReconnectWatch::new(0);
        w.mark_active();
        // Bearer drops while still registered -> does not arm yet.
        w.on_bearers_changed(true, true, t0);
        assert_eq!(w.wake(), None);
        // Deregistration follows -> arms immediately.
        w.on_registered(false, true, t0 + Duration::from_secs(1));
        assert_eq!(w.wake(), Some(t0 + Duration::from_secs(21)));
        // Disarm (e.g. PS_REFUSED / give_up) clears the pending reconnect.
        w.disarm();
        assert_eq!(w.wake(), None);
    }

    #[test]
    fn share_candidates_prefer_same_family_then_cross_family_fallback() {
        let families = [IPV4, IPV6, IPV4];
        assert_eq!(share_candidate_indices(&families, Some(IPV4)), vec![0, 2]);
        assert_eq!(share_candidate_indices(&families, Some(IPV6)), vec![1]);
        assert_eq!(share_candidate_indices(&families, None), vec![0, 1, 2]);
        assert_eq!(share_candidate_indices(&[IPV4], Some(IPV6)), Vec::<usize>::new());
        assert_eq!(share_candidate_indices(&[IPV4], None), vec![0]);
    }

    #[test]
    fn reads_activation_apn() {
        let msg = Message::request(DCM_ACTIVATE).with(0x01, [3, b'i', b'm', b's']);
        assert_eq!(activation_apn(&msg), Some("ims"));
    }

    #[test]
    fn indicates_bearer_states() {
        let pdp1 = dcm_pdp_id_for_mux(3);
        let pdp2 = dcm_pdp_id_for_mux(5);
        assert_eq!(pdp1, DCM_BEARER);
        assert_eq!(pdp2, 0x17);

        let up = bearer_indication(
            3,
            pdp2,
            data::SUBSCRIPTION_SECONDARY,
            &[0x64, 0, 0, 0],
            Some(Ipv4Addr::new(10, 0, 0, 1).into()),
        );
        assert_eq!(
            (up.kind, up.txn, up.id),
            (Kind::Indication, 3, DCM_ACTIVATE)
        );
        assert_eq!(up.tlv(0x01), Some(&[0x17][..]));
        assert_eq!(up.tlv(0x02), Some(&DCM_OK[..]));
        assert_eq!(up.tlv(0x11).unwrap()[4..], *b"\x0810.0.0.1");
        assert_eq!(up.tlv(0x12), Some(&2u32.to_le_bytes()[..]));

        let v6 = bearer_indication(
            3,
            pdp1,
            data::SUBSCRIPTION_PRIMARY,
            &[0x65, 0, 0, 0],
            Some("2001:db8::1".parse().unwrap()),
        );
        assert_eq!(v6.tlv(0x01), Some(&[DCM_BEARER][..]));
        assert_eq!(v6.tlv(0x11).unwrap()[..5], [1, 0, 0, 0, 11]);
        assert_eq!(v6.tlv(0x12), Some(&1u32.to_le_bytes()[..]));

        let down = bearer_indication(4, pdp2, data::SUBSCRIPTION_SECONDARY, &[0x64, 0, 0, 0], None);
        assert_eq!(down.tlv(0x01), Some(&[0x17][..]));
        assert_eq!(down.tlv(0x02), Some(&DCM_DOWN[..]));
        assert_eq!(down.tlv(0x11), None);
        assert_eq!(down.tlv(0x12), Some(&2u32.to_le_bytes()[..]));
    }

    #[test]
    fn parses_imsa_registration_extended_and_legacy() {
        // 0x0023 extended TLV 0x11=2 (registered) takes precedence over legacy 0x01=0.
        let ind_reg = Message::request(IMSA_REGISTRATION_CHANGED)
            .with(0x01, [0u8])
            .with(0x11, 2u32.to_le_bytes())
            .with(0x13, 1u32.to_le_bytes());
        let info = parse_registration_changed(&ind_reg);
        assert_eq!(info.is_registered(), Some(true));
        assert!(info.summary().contains("registered(2)"));
        assert!(info.summary().contains("WWAN"));

        // 0x0023 error code + message with status=0 (not registered).
        let ind_err = Message::request(IMSA_REGISTRATION_CHANGED)
            .with(0x11, 0u32.to_le_bytes())
            .with(0x10, 403u16.to_le_bytes())
            .with(0x12, b"Forbidden\0");
        let e = parse_registration_changed(&ind_err);
        assert_eq!(e.is_registered(), Some(false));
        assert!(e.summary().contains("err_code=403"));
        assert!(e.summary().contains("Forbidden"));

        // 0x0023 legacy-only fallback TLV 0x01=1.
        let ind_leg = Message::request(IMSA_REGISTRATION_CHANGED).with(0x01, [1u8]);
        assert_eq!(parse_registration_changed(&ind_leg).is_registered(), Some(true));

        // 0x0020 response uses swapped TLVs: 0x12=status, 0x11=err_code, 0x13=err_msg, 0x14=tech.
        let resp = Message::request(IMSA_GET_REGISTRATION_STATUS)
            .with(0x12, 2u32.to_le_bytes())
            .with(0x11, 0u16.to_le_bytes())
            .with(0x14, 1u32.to_le_bytes());
        let r = parse_registration_status(&resp);
        assert_eq!(r.is_registered(), Some(true));
        assert_eq!(r.tech, Some(1));
    }

    #[test]
    fn parses_imsa_services_changed() {
        let ind = Message::request(IMSA_SERVICES_CHANGED)
            .with(0x10, 2u32.to_le_bytes())
            .with(0x11, 2u32.to_le_bytes())
            .with(0x13, 1u32.to_le_bytes())
            .with(0x14, 1u32.to_le_bytes());
        let svc = parse_services_changed(&ind);
        assert_eq!(service_status_name(svc.voice), "full");
        assert_eq!(service_status_name(svc.sms), "full");
        assert_eq!(service_tech_name(svc.voice_tech), "WWAN");
        assert_eq!(service_status_name(Some(1)), "limited");
        assert_eq!(service_status_name(Some(0)), "no_service");
        assert_eq!(tlv_shapes(&ind), "0x10:4,0x11:4,0x13:4,0x14:4");
        assert_eq!(tlv_shapes(&Message::request(IMSA_SERVICES_CHANGED)), "none");
    }

    #[test]
    fn summarizes_unparseable_link_address_and_picks_earliest_wake() {
        let mut raw_01 = vec![0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        raw_01.extend_from_slice(b"fe80::1234:5678:abcd:ef00");
        raw_01.truncate(32);
        let msg = Message::request(DCM_LINK_ADDRESS)
            .with(0x01, raw_01)
            .with(0x10, 0x2au32.to_le_bytes())
            .with(0x11, 0x07u32.to_le_bytes());
        let s = link_address_summary(&msg);
        assert!(s.contains("tlvs=0x01:32,0x10:4,0x11:4"));
        assert!(s.contains("0x10=0x2a(42)"));
        assert!(s.contains("0x11=0x7(7)"));
        assert!(s.contains("0x01_head=0102030405060708"));
        assert!(!s.contains("fe80::"));

        let t1 = Instant::now();
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(next_wake(Some(t2), Some(t1)), Some(t1));
        assert_eq!(next_wake(None, Some(t1)), Some(t1));
        assert_eq!(next_wake(Some(t2), None), Some(t2));
        assert_eq!(next_wake(None, None), None);
    }

    #[test]
    fn allocates_distinct_bearer_mux_and_removes_by_req_id() {
        assert_eq!(alloc_bearer_mux(&[]), Some(3));
        assert_eq!(alloc_bearer_mux(&[3]), Some(5));
        assert_eq!(alloc_bearer_mux(&[3, 5]), Some(6));
        assert_eq!(alloc_bearer_mux(&[1, 3, 4]), Some(5));
        assert_eq!(alloc_bearer_mux(&[5]), Some(3));
        assert_eq!(alloc_bearer_mux(BEARER_MUX_POOL), None);
        assert!(!BEARER_MUX_POOL.contains(&1));
        assert!(!BEARER_MUX_POOL.contains(&LINK_LOCAL_MUX));

        let mut items = vec![
            (vec![0x65u8, 0, 0, 0], 3u8),
            (vec![0x64u8, 0, 0, 0], 5u8),
        ];
        assert_eq!(
            remove_by_token(&mut items, &[0x99, 0, 0, 0], |(t, _)| t.as_slice()),
            None
        );
        assert_eq!(items.len(), 2);
        let removed = remove_by_token(&mut items, &[0x64, 0, 0, 0], |(t, _)| t.as_slice());
        assert_eq!(removed, Some((vec![0x64u8, 0, 0, 0], 5u8)));
        assert_eq!(items, vec![(vec![0x65u8, 0, 0, 0], 3u8)]);
        // Re-allocating after removing 64000000 reuses mux 5 while 65000000 keeps mux 3.
        let used: Vec<u8> = items.iter().map(|(_, m)| *m).collect();
        assert_eq!(alloc_bearer_mux(&used), Some(5));

        // Regardless of boot activation order, SIM 1 gets mux 3 (pdp_id 0x15)
        // and SIM 2 gets mux 5 (pdp_id 0x17).
        assert_eq!(
            alloc_bearer_mux_for_sub(&[], data::SUBSCRIPTION_SECONDARY),
            Some(5)
        );
        assert_eq!(
            alloc_bearer_mux_for_sub(&[5], data::SUBSCRIPTION_PRIMARY),
            Some(3)
        );
        assert_eq!(
            alloc_bearer_mux_for_sub(&[], data::SUBSCRIPTION_PRIMARY),
            Some(3)
        );
        assert_eq!(
            alloc_bearer_mux_for_sub(&[3], data::SUBSCRIPTION_SECONDARY),
            Some(5)
        );
        assert_eq!(
            alloc_bearer_mux_for_sub(&[3], data::SUBSCRIPTION_PRIMARY),
            Some(6)
        );
        assert_eq!(
            alloc_bearer_mux_for_sub(&[5], data::SUBSCRIPTION_SECONDARY),
            Some(6)
        );
        assert_eq!(dcm_pdp_id_for_mux(3), 0x15);
        assert_eq!(dcm_pdp_id_for_mux(5), 0x17);
    }

    #[test]
    fn retries_with_apn_only_on_explicit_invalid_profile_id() {
        let invalid = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [2, 0, 235, 0]);
        assert!(invalid_profile_id(&invalid));
        assert_eq!(data::end_reason(&invalid).to_string(), "internal 235");

        let other_verbose = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [2, 0, 214, 0]);
        assert!(!invalid_profile_id(&other_verbose));
        let other_kind = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [3, 0, 235, 0]);
        assert!(!invalid_profile_id(&other_kind));

        let successful = Message::request(WDS_START_NETWORK)
            .with(0x02, [0, 0, 0, 0])
            .with(0x11, [2, 0, 235, 0]);
        assert!(!invalid_profile_id(&successful));
        assert!(!invalid_profile_id(&Message::request(WDS_START_NETWORK)));
    }

    #[test]
    fn wds_start_stays_profile_first_and_retries_apn_without_profile_tlvs() {
        let profile = start_profile_msg(3, IPV6);
        assert_eq!(profile.id, WDS_START_NETWORK);
        assert_eq!(profile.tlv(0x19), Some(&[IPV6][..]));
        assert_eq!(profile.tlv(0x31), Some(&[3][..]));
        assert_eq!(profile.tlv(0x32), Some(&[NO_PROFILE][..]));
        assert_eq!(profile.tlv(0x35), Some(&[CALL_EMBEDDED][..]));
        assert_eq!(profile.tlv(0x14), None);

        let apn = start_apn_msg(IPV4);
        assert_eq!(apn.id, WDS_START_NETWORK);
        assert_eq!(apn.tlv(0x14), Some(&b"ims"[..]));
        assert_eq!(apn.tlv(0x19), Some(&[IPV4][..]));
        assert_eq!(apn.tlv(0x35), Some(&[CALL_EMBEDDED][..]));
        assert_eq!(apn.tlv(0x31), None);
        assert_eq!(apn.tlv(0x32), None);
        assert_eq!(apn.tlv(0x34), None);
    }

    #[test]
    fn parses_wds_profile_list_and_settings_and_falls_back_to_apn() {
        let list_req = profile_list_request(PROFILE_TYPE_3GPP);
        assert_eq!(list_req.id, WDS_GET_PROFILE_LIST);
        assert_eq!(list_req.tlv(0x10), Some(&[0u8][..]));

        let settings_req = profile_settings_request(PROFILE_TYPE_3GPP, 3);
        assert_eq!(settings_req.id, WDS_GET_PROFILE_SETTINGS);
        assert_eq!(settings_req.tlv(0x01), Some(&[0u8, 3u8][..]));

        // Variable-length records: (type, index, name_len, name...)
        let mut raw = vec![3u8];
        raw.extend_from_slice(&[0, 1, 5]);
        raw.extend_from_slice(b"3gnet");
        raw.extend_from_slice(&[1, 2, 0]); // 3GPP2 empty name
        raw.extend_from_slice(&[0, 3, 4]);
        raw.extend_from_slice(b"ims\0");
        let list_reply = Message::request(WDS_GET_PROFILE_LIST).with(0x01, raw);
        let entries = parse_profile_list(&list_reply);
        assert_eq!(
            entries,
            vec![
                WdsProfileEntry { profile_type: 0, profile_index: 1, name: "3gnet".into() },
                WdsProfileEntry { profile_type: 1, profile_index: 2, name: "".into() },
                WdsProfileEntry { profile_type: 0, profile_index: 3, name: "ims".into() },
            ]
        );

        // Missing or truncated profile list TLV stops safely.
        assert!(parse_profile_list(&Message::request(WDS_GET_PROFILE_LIST)).is_empty());
        let truncated = Message::request(WDS_GET_PROFILE_LIST).with(0x01, [2u8, 0, 1, 5, b'a', b'b']);
        assert!(parse_profile_list(&truncated).is_empty());

        // Profile settings: APN (0x14) trimmed of NULs + PDP type (0x11).
        let settings_ims = Message::request(WDS_GET_PROFILE_SETTINGS)
            .with(0x14, b"\0IMS\0\0")
            .with(0x11, [3u8]);
        let parsed_ims = parse_profile_settings(&settings_ims);
        assert_eq!(parsed_ims.apn.as_deref(), Some("IMS"));
        assert_eq!(parsed_ims.pdp_type, Some(3));
        assert!(parsed_ims.apn.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(BEARER_APN)));

        let settings_empty = Message::request(WDS_GET_PROFILE_SETTINGS)
            .with(0x14, b"\0\0")
            .with(0x11, [0u8, 1u8]);
        assert_eq!(parse_profile_settings(&settings_empty), WdsProfileSettings { apn: None, pdp_type: None });

        // Discovered profile -> profile(N); no match -> start_apn_msg directly.
        let (mode_prof, msg_prof) = initial_start_msg(Some(3), IPV6);
        assert_eq!(mode_prof, "profile(3)");
        assert_eq!(msg_prof.tlv(0x31), Some(&[3u8][..]));
        assert_eq!(msg_prof.tlv(0x32), Some(&[NO_PROFILE][..]));
        assert_eq!(msg_prof.tlv(0x14), None);

        let (mode_apn, msg_apn) = initial_start_msg(None, IPV6);
        assert_eq!(mode_apn, "apn");
        assert_eq!(msg_apn.tlv(0x14), Some(&b"ims"[..]));
        assert_eq!(msg_apn.tlv(0x19), Some(&[IPV6][..]));
        assert_eq!(msg_apn.tlv(0x31), None);
        assert_eq!(msg_apn.tlv(0x32), None);
    }

    fn activate(txn: u16, token: [u8; 4]) -> Message {
        let mut msg = Message::request(DCM_ACTIVATE)
            .with(0x01, [3, b'i', b'm', b's'])
            .with(0x10, token)
            .with(0x11, [0, 0, 0, 0])
            .with(0x12, [0, 0, 0, 0])
            .with(0x13, [0, 0, 0, 0]);
        msg.txn = txn;
        msg
    }

    #[test]
    fn repeats_only_same_valid_token_and_complete_request_tlvs() {
        let first = activate(8, [0x65, 0, 0, 0]);
        let again = activate(9, [0x65, 0, 0, 0]);
        assert_ne!(first, again); // only the txn differs
        assert!(same_activation(&first, &again));
        assert!(repeats_activation(&first, &[0x65, 0, 0, 0], &again, &[0x65, 0, 0, 0]));

        let other_token = activate(9, [0x64, 0, 0, 0]);
        assert!(!same_activation(&first, &other_token));
        assert!(!repeats_activation(&first, &[0x65, 0, 0, 0], &other_token, &[0x64, 0, 0, 0]));

        let changed = Message::request(DCM_ACTIVATE)
            .with(0x01, [3, b'i', b'm', b's'])
            .with(0x10, [0x65, 0, 0, 0])
            .with(0x11, [1, 0, 0, 0])
            .with(0x12, [0, 0, 0, 0])
            .with(0x13, [0, 0, 0, 0]);
        assert!(!same_activation(&first, &changed));
        let extra = Message::request(DCM_ACTIVATE)
            .with(0x01, [3, b'i', b'm', b's'])
            .with(0x10, [0x65, 0, 0, 0])
            .with(0x11, [0, 0, 0, 0])
            .with(0x12, [0, 0, 0, 0])
            .with(0x13, [0, 0, 0, 0])
            .with(0x14, [0]);
        assert!(!same_activation(&first, &extra));

        assert!(valid_token(&[0x65, 0, 0, 0]));
        assert!(!valid_token(&[0x65, 0, 0]));
        assert!(!valid_token(&[0x65, 0, 0, 0, 0]));
        assert!(!valid_token(&[]));
        assert!(!repeats_activation(&first, &[0x65, 0, 0, 0], &again, &[0x65, 0, 0]));

        // A request without TLV 0x10 falls back to [0; 4] in on_request, but
        // must not be treated as a repeat of a [0; 4] token.
        let no_token = Message::request(DCM_ACTIVATE)
            .with(0x01, [3, b'i', b'm', b's'])
            .with(0x11, [0, 0, 0, 0])
            .with(0x12, [0, 0, 0, 0])
            .with(0x13, [0, 0, 0, 0]);
        assert_eq!(no_token.tlv(0x10), None);
        assert!(!repeats_activation(&no_token, &[0; 4], &no_token, &[0; 4]));
        assert!(!same_activation(&first, &no_token));
    }

    #[test]
    fn reuse_needs_the_same_still_active_address() {
        let address: IpAddr = Ipv4Addr::new(10, 0, 0, 5).into();
        assert!(still_active_address(address, address));
        assert!(!still_active_address(address, Ipv4Addr::new(10, 0, 0, 6).into()));
        let zero: IpAddr = Ipv4Addr::UNSPECIFIED.into();
        assert!(!still_active_address(zero, zero));

        let v6_a: IpAddr = "2408:8557:5440:2e23:b8b2:6649:9174:67e8".parse().unwrap();
        let v6_b: IpAddr = "2408:8557:5440:2e23:6cfe:2eba:904d:b9dd".parse().unwrap();
        let v6_other: IpAddr = "2408:8557:5440:2e24:6cfe:2eba:904d:b9dd".parse().unwrap();
        assert!(still_active_address(v6_a, v6_b));
        assert!(!still_active_address(v6_a, v6_other));

        let sub1 = Message::request(DCM_ACTIVATE)
            .with(0x11, 0u32.to_le_bytes())
            .with(0x12, 1u32.to_le_bytes());
        let sub2 = Message::request(DCM_ACTIVATE)
            .with(0x11, 1u32.to_le_bytes())
            .with(0x12, 2u32.to_le_bytes());
        assert_eq!(activation_subscription(&sub1), data::SUBSCRIPTION_PRIMARY);
        assert_eq!(activation_subscription(&sub2), data::SUBSCRIPTION_SECONDARY);
        let metas = [(1u32, IPV6), (2u32, IPV6)];
        assert_eq!(share_candidate_indices_for_sub(&metas, 1, Some(IPV6)), vec![0]);
        assert_eq!(share_candidate_indices_for_sub(&metas, 2, Some(IPV6)), vec![1]);
    }

    #[test]
    fn shares_only_on_explicit_call_already_present() {
        let present = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [2, 0, 236, 0]);
        assert!(call_already_present(&present));
        assert!(!invalid_profile_id(&present));
        assert_eq!(data::end_reason(&present).to_string(), "internal 236");

        let invalid_profile = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [2, 0, 235, 0]);
        assert!(!call_already_present(&invalid_profile));
        assert!(invalid_profile_id(&invalid_profile));

        let other_kind = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [3, 0, 236, 0]);
        assert!(!call_already_present(&other_kind));

        let ipv6_disallowed = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [2, 0, 210, 0]);
        assert!(!call_already_present(&ipv6_disallowed));

        let successful = Message::request(WDS_START_NETWORK)
            .with(0x02, [0, 0, 0, 0])
            .with(0x11, [2, 0, 236, 0]);
        assert!(!call_already_present(&successful));
        assert!(!call_already_present(&Message::request(WDS_START_NETWORK)));
        assert!(!call_already_present(
            &Message::request(WDS_START_NETWORK)
                .with(0x02, [1, 0, 0x0e, 0])
                .with(0x11, [2, 0])
        ));
    }

    #[test]
    fn shared_leases_are_idempotent_and_deactivate_counts_references() {
        let a = vec![0x65u8, 0, 0, 0];
        let b = vec![0x64u8, 0, 0, 0];
        let c = vec![0x63u8, 0, 0, 0];
        let unknown = vec![0x99u8, 0, 0, 0];
        let mut primary = a.clone();
        let mut aliases: Vec<Vec<u8>> = Vec::new();

        // Adding distinct aliases increases leases; duplicates never do.
        assert!(add_lease(&primary, &mut aliases, &b));
        assert_eq!(1 + aliases.len(), 2);
        assert!(!add_lease(&primary, &mut aliases, &b));
        assert!(!add_lease(&primary, &mut aliases, &a));
        assert_eq!(1 + aliases.len(), 2);

        // Deactivating an unknown token releases nothing.
        assert_eq!(release_lease(&mut primary, &mut aliases, &unknown), None);
        assert_eq!(all_leases(&primary, &aliases), vec![a.clone(), b.clone()]);

        // Deactivating one alias leaves the physical bearer leased (> 0).
        assert_eq!(release_lease(&mut primary, &mut aliases, &b), Some(1));
        assert_eq!(1 + aliases.len(), 1);
        assert_eq!(all_leases(&primary, &aliases), vec![a.clone()]);

        // Deactivating the primary token promotes an alias and keeps the
        // physical bearer alive; only the final release reaches count 0.
        assert!(add_lease(&primary, &mut aliases, &b));
        assert!(add_lease(&primary, &mut aliases, &c));
        assert_eq!(1 + aliases.len(), 3);
        assert_eq!(release_lease(&mut primary, &mut aliases, &a), Some(2));
        assert_eq!(primary, b);
        assert_eq!(all_leases(&primary, &aliases), vec![b.clone(), c.clone()]);
        assert_eq!(release_lease(&mut primary, &mut aliases, &b), Some(1));
        assert_eq!(primary, c);
        assert_eq!(release_lease(&mut primary, &mut aliases, &c), Some(0));
        assert!(aliases.is_empty());
    }

    #[test]
    fn physical_disconnect_broadcasts_to_all_and_only_its_leases() {
        let a = vec![0x65u8, 0, 0, 0];
        let b = vec![0x64u8, 0, 0, 0];
        let other = vec![0x66u8, 0, 0, 0];
        // Simulated Vec<Bearer> physical sessions: (primary, aliases, mux).
        let mut sessions = vec![
            (a.clone(), vec![b.clone()], 3u8),
            (other.clone(), Vec::new(), 5u8),
        ];
        {
            let first = &mut sessions[0];
            assert!(!add_lease(&first.0, &mut first.1, &b));
        }

        // The WDS indication router uses the session's current primary token.
        let router_token = sessions[0].0.clone();
        let idx = sessions
            .iter()
            .position(|(p, al, _)| p == &router_token || al.contains(&router_token))
            .unwrap();
        let (primary, aliases, mux) = sessions.remove(idx);
        assert_eq!(mux, 3);
        let notified = all_leases(&primary, &aliases);
        assert_eq!(notified, vec![a, b]);
        // No duplicates in the down-indication fan-out, and other physical
        // sessions are untouched.
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].0, other);
        assert!(all_leases(&sessions[0].0, &sessions[0].1).contains(&sessions[0].0));
    }

    #[test]
    fn reuse_matches_primary_and_alias_leases() {
        let primary = [0x65u8, 0, 0, 0];
        let alias = [0x64u8, 0, 0, 0];
        let other = [0x63u8, 0, 0, 0];
        let aliases = vec![alias.to_vec()];
        let first = activate(1, primary);
        let primary_repeat = activate(2, primary);
        let alias_repeat = activate(3, alias);
        let other_repeat = activate(4, other);
        let changed_alias = Message::request(DCM_ACTIVATE)
            .with(0x01, [3, b'i', b'm', b's'])
            .with(0x10, alias)
            .with(0x11, [1, 0, 0, 0])
            .with(0x12, [0, 0, 0, 0])
            .with(0x13, [0, 0, 0, 0]);

        assert!(matches_bearer_lease(&first, &primary, &aliases, &primary_repeat, &primary));
        assert!(matches_bearer_lease(&first, &primary, &aliases, &alias_repeat, &alias));
        assert!(!matches_bearer_lease(&first, &primary, &aliases, &other_repeat, &other));
        assert!(!matches_bearer_lease(&first, &primary, &aliases, &changed_alias, &alias));
    }

    #[test]
    fn formats_bearer_settings_pcscf_and_dns_tlvs() {
        let mut pcscf4 = vec![2u8];
        pcscf4.extend_from_slice(&Ipv4Addr::new(10, 0, 0, 5).to_bits().to_le_bytes());
        pcscf4.extend_from_slice(&Ipv4Addr::new(10, 0, 0, 6).to_bits().to_le_bytes());
        let dns6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let msg = Message::request(WDS_GET_CURRENT_SETTINGS)
            .with(0x15, Ipv4Addr::new(10, 0, 0, 1).to_bits().to_le_bytes())
            .with(0x16, Ipv4Addr::new(10, 0, 0, 2).to_bits().to_le_bytes())
            .with(0x22, pcscf4)
            .with(0x27, dns6.octets())
            .with(0x29, 1400u32.to_le_bytes());
        let summary = bearer_settings_summary(&msg);
        assert!(summary.contains("pcscf4(0x22)=present([10.0.0.5,10.0.0.6])"), "{summary}");
        assert!(summary.contains("pcscf6/mtu(0x29)=present(4B u32=1400)"), "{summary}");
        assert!(summary.contains("dns4(0x15/0x16)=present([10.0.0.1,10.0.0.2])"), "{summary}");
        assert!(summary.contains("dns6(0x27/0x28)=present([2001:db8::1])"), "{summary}");

        let empty = Message::request(WDS_GET_CURRENT_SETTINGS);
        let empty_summary = bearer_settings_summary(&empty);
        assert!(empty_summary.contains("pcscf4(0x22)=absent"), "{empty_summary}");
        assert!(empty_summary.contains("pcscf6/mtu(0x29)=absent"), "{empty_summary}");
        assert!(empty_summary.contains("dns4(0x15/0x16)=absent"), "{empty_summary}");
        assert!(empty_summary.contains("dns6(0x27/0x28)=absent"), "{empty_summary}");

        let pcscf6_addr: Ipv6Addr = "fd00::9".parse().unwrap();
        let mut pcscf6_list = vec![1u8];
        pcscf6_list.extend_from_slice(&pcscf6_addr.octets());
        let v6_msg = Message::request(WDS_GET_CURRENT_SETTINGS).with(0x29, pcscf6_list);
        assert!(
            bearer_settings_summary(&v6_msg).contains("pcscf6/mtu(0x29)=present([fd00::9])"),
            "{}",
            bearer_settings_summary(&v6_msg)
        );
    }

    #[test]
    fn modify_profile_pdp_and_ipv6_disabled_detection() {
        let req = modify_profile_pdp_request(PROFILE_TYPE_3GPP, 2, PDP_TYPE_IPV4V6);
        assert_eq!(req.id, WDS_MODIFY_PROFILE_SETTINGS);
        assert_eq!(req.tlv(0x01), Some(&[0u8, 2u8][..]));
        assert_eq!(req.tlv(0x11), Some(&[3u8][..]));

        let mut v6_disabled = Message::request(WDS_START_NETWORK)
            .with(0x02, [1, 0, 0x0e, 0])
            .with(0x11, [2, 0, 231, 0]);
        v6_disabled.kind = Kind::Response;
        assert!(ipv6_disabled_on_profile(&v6_disabled));
        assert!(!invalid_profile_id(&v6_disabled));
    }

    #[test]
    fn parses_per_slot_probe_link_addresses_and_pcscf4_list_0x23() {
        // Real modem payload shape: 0x01_head = 8d23010000001966... -> port 0x238d = 9101, len 0x19 = 25
        let addr_text = b"fe80::1234:5678:abcd:ef01";
        assert_eq!(addr_text.len(), 0x19);
        let mut raw_sim2_r0 = vec![0x8du8, 0x23, 0x01, 0x00, 0x00, 0x00, 0x19];
        raw_sim2_r0.extend_from_slice(addr_text);
        let msg_sim2_r0 = Message::request(DCM_LINK_ADDRESS)
            .with(0x01, raw_sim2_r0.clone())
            .with(0x10, 1u32.to_le_bytes())
            .with(0x11, 0u32.to_le_bytes());
        assert_eq!(parse_link_address(&msg_sim2_r0), None);
        assert_eq!(
            parse_probe_link_address(&msg_sim2_r0),
            Some(ProbePort {
                address: "fe80::1234:5678:abcd:ef01".parse().unwrap(),
                port: 9101,
                slot: 1,
                role: 0,
            })
        );

        let mut raw_sim2_r1 = vec![0x8eu8, 0x23, 0x01, 0x00, 0x00, 0x00, 0x19];
        raw_sim2_r1.extend_from_slice(addr_text);
        let msg_sim2_r1 = Message::request(DCM_LINK_ADDRESS)
            .with(0x01, raw_sim2_r1)
            .with(0x10, 1u32.to_le_bytes())
            .with(0x11, 1u32.to_le_bytes());
        assert_eq!(
            parse_probe_link_address(&msg_sim2_r1),
            Some(ProbePort {
                address: "fe80::1234:5678:abcd:ef01".parse().unwrap(),
                port: 9102,
                slot: 1,
                role: 1,
            })
        );

        // Handshake packets carrying TLV 0x12 are handled by parse_link_address, not probe parser.
        let with_id = msg_sim2_r0.with(0x12, [0x7f, 0xff]);
        assert_eq!(parse_probe_link_address(&with_id), None);
        assert!(parse_link_address(&with_id).is_some());

        // 9-byte TLV 0x23: count=2 + two IPv4 P-CSCF addresses.
        let mut pcscf4_list = vec![2u8];
        pcscf4_list.extend_from_slice(&Ipv4Addr::new(10, 10, 1, 1).to_bits().to_le_bytes());
        pcscf4_list.extend_from_slice(&Ipv4Addr::new(10, 10, 1, 2).to_bits().to_le_bytes());
        let wds_v4 = Message::request(WDS_GET_CURRENT_SETTINGS).with(0x23, pcscf4_list);
        let summary = bearer_settings_summary(&wds_v4);
        assert!(
            summary.contains("pcscf4_list(0x23)=present([10.10.1.1,10.10.1.2])"),
            "{summary}"
        );
    }

    #[test]
    fn encodes_get_ip_address_indication_and_family_order_and_only_sub() {
        let ind4 = get_ip_address_indication(7, 0x17, Ipv4Addr::new(10, 99, 1, 2).into());
        assert_eq!((ind4.kind, ind4.txn, ind4.id), (Kind::Indication, 7, DCM_GET_IP_ADDRESS));
        assert_eq!(ind4.tlv(0x01), Some(&[0x17][..]));
        assert_eq!(ind4.tlv(0x10).unwrap()[..4], 0u32.to_le_bytes());
        assert_eq!(ind4.tlv(0x10).unwrap()[4..], *b"\x0910.99.1.2");

        let ind6 = get_ip_address_indication(8, 0x15, "2001:db8::9".parse().unwrap());
        assert_eq!(ind6.tlv(0x01), Some(&[0x15][..]));
        assert_eq!(ind6.tlv(0x10).unwrap()[..4], 1u32.to_le_bytes());
        assert_eq!(ind6.tlv(0x10).unwrap()[4..], *b"\x0b2001:db8::9");

        // Stock IPv4-only profile tries IPv4 first; dual-stack/IPv6/unknown keeps IPv6 first.
        assert_eq!(bearer_family_order(Some(PDP_TYPE_IPV4)), [IPV4, IPV6]);
        assert_eq!(bearer_family_order(Some(PDP_TYPE_IPV4V6)), [IPV6, IPV4]);
        assert_eq!(bearer_family_order(Some(2)), [IPV6, IPV4]);
        assert_eq!(bearer_family_order(None), [IPV6, IPV4]);

        // DMAIL_IMS_ONLY_SUB parsing and single-SIM mux parity.
        assert_eq!(parse_ims_only_sub(None), None);
        assert_eq!(parse_ims_only_sub(Some("")), None);
        assert_eq!(parse_ims_only_sub(Some("1")), Some(data::SUBSCRIPTION_PRIMARY));
        assert_eq!(parse_ims_only_sub(Some(" 2 ")), Some(data::SUBSCRIPTION_SECONDARY));
        assert_eq!(parse_ims_only_sub(Some("3")), None);
        assert_eq!(
            alloc_bearer_mux_for_sub_with_only(&[], data::SUBSCRIPTION_SECONDARY, Some(2)),
            Some(BEARER_MUX)
        );
        assert_eq!(
            alloc_bearer_mux_for_sub_with_only(&[], data::SUBSCRIPTION_SECONDARY, None),
            Some(SECONDARY_BEARER_MUX)
        );

        let preview = dcm_tlv_preview(
            &Message::request(0x0025)
                .with(0x01, [0x17])
                .with(0x10, [0xaa; 20]),
        );
        assert!(preview.contains("0x01(1B)=17"), "{preview}");
        assert!(preview.contains("0x10(20B)="), "{preview}");
        assert!(preview.contains(".."), "{preview}");
    }
}
