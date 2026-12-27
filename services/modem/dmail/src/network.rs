//! Registration, network type, operator and signal (NAS).

use std::time::Duration;

use crate::qmi::{Client, Error, INFORMATION_UNAVAILABLE, Message};

const REGISTER_INDICATIONS: u16 = 0x03;
pub const SERVING_SYSTEM: u16 = 0x24;
const GET_HOME_NETWORK: u16 = 0x25;
const SET_SELECTION_PREFERENCE: u16 = 0x33;
pub const SELECTION_PREFERENCE: u16 = 0x34;
/// QMI NAS Bind Subscription (0x0045): TLV 0x01 is a 1-byte enum
/// (0 primary, 1 secondary, 2 tertiary) per Qualcomm `network_access_service_v01`.
const BIND_SUBSCRIPTION: u16 = 0x45;
pub const SUBSCRIPTION_PRIMARY: u8 = 0;
pub const SUBSCRIPTION_SECONDARY: u8 = 1;
const SYSTEM_INFO: u16 = 0x4d;
pub const SYSTEM_INFO_IND: u16 = 0x4e;
pub const SIGNAL_INFO: u16 = 0x4f;
const CONFIG_SIGNAL_INFO: u16 = 0x50;
pub const SIGNAL_INFO_IND: u16 = 0x51;
pub const NETWORK_REJECT: u16 = 0x68;
/// QMI NAS Get ARFCN List (0x00D2): TLV 0x1C is the serving NR5G ARFCN
/// list, a u8 count followed by count little-endian u32 values.
pub const GET_ARFCN_LIST: u16 = 0x00d2;
/// QMI NAS Get RF Band Info (0x0031): active carriers with their bandwidth.
pub const GET_RF_BAND_INFO: u16 = 0x31;
const TIMEOUT: Duration = Duration::from_secs(10);

const RADIO_GSM: u8 = 4;
const RADIO_UMTS: u8 = 5;
const RADIO_LTE: u8 = 8;
const RADIO_TD_SCDMA: u8 = 9;
const RADIO_5GNR: u8 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Technology {
    None,
    G2,
    G3,
    G4,
    G5,
}

impl Technology {
    pub fn as_str(self) -> &'static str {
        match self {
            Technology::None => "none",
            Technology::G2 => "2g",
            Technology::G3 => "3g",
            Technology::G4 => "4g",
            Technology::G5 => "5g",
        }
    }
}

/// Builds a NAS Bind Subscription (0x0045) request.
pub fn bind_subscription_request(subscription: u8) -> Message {
    Message::request(BIND_SUBSCRIPTION).with(0x01, [subscription])
}

/// Binds this NAS client to `subscription` (0 primary, 1 secondary).
pub async fn bind_subscription(nas: &Client, subscription: u8) -> Result<(), Error> {
    nas.call(bind_subscription_request(subscription), TIMEOUT)
        .await
        .map(drop)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Serving {
    /// 0 not registered, 1 registered, 2 searching, 3 denied, 4 unknown.
    pub registration: u8,
    /// 0 unknown, 1 attached, 2 detached.
    pub packet: u8,
    pub radios: Vec<u8>,
    pub roaming: Option<bool>,
    /// MCC, MNC and the network's name.
    pub plmn: Option<(u16, u16, String)>,
}

impl Serving {
    pub fn registered(&self) -> bool {
        self.registration == 1
    }

    pub fn packet_attached(&self) -> bool {
        self.packet == 1
    }

    pub fn technology(&self) -> Technology {
        if !self.registered() {
            return Technology::None;
        }
        self.radios
            .iter()
            .map(|&r| radio_technology(r))
            .max()
            .unwrap_or(Technology::None)
    }
}

/// The network type of one QMI radio interface.
pub fn radio_technology(radio: u8) -> Technology {
    match radio {
        RADIO_5GNR => Technology::G5,
        RADIO_LTE => Technology::G4,
        RADIO_UMTS | RADIO_TD_SCDMA => Technology::G3,
        RADIO_GSM => Technology::G2,
        _ => Technology::None,
    }
}

/// The name of one QMI radio interface, for logs.
pub fn radio_name(radio: u8) -> &'static str {
    match radio {
        RADIO_GSM => "GSM",
        RADIO_UMTS => "UMTS",
        RADIO_LTE => "LTE",
        RADIO_TD_SCDMA => "TD-SCDMA",
        RADIO_5GNR => "NR5G",
        _ => "unknown",
    }
}

/// The serving system's radio interfaces as log text, e.g. "LTE, NR5G".
pub fn radio_names(radios: &[u8]) -> String {
    if radios.is_empty() {
        return "none".to_owned();
    }
    radios
        .iter()
        .map(|&r| match r {
            RADIO_GSM | RADIO_UMTS | RADIO_LTE | RADIO_TD_SCDMA | RADIO_5GNR => {
                radio_name(r).to_owned()
            }
            other => format!("radio {other}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn decode_plmn_name(mcc: u16, mnc: u16, raw: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(raw)
        && !text.is_empty()
        && !text.chars().any(|c| c.is_control() || c == '\u{fffd}')
    {
        return text.to_owned();
    }
    if mcc == 460 {
        return match mnc {
            0 | 2 | 4 | 7 | 8 => "中国移动",
            1 | 6 | 9 => "中国联通",
            3 | 5 | 11 => "中国电信",
            15 => "中国广电",
            _ => "China",
        }
        .to_owned();
    }
    if raw.len() >= 2 && raw.len().is_multiple_of(2) {
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        if let Ok(text) = String::from_utf16(&units)
            && !text.is_empty()
            && !text.chars().any(|c| c.is_control())
        {
            return text;
        }
    }
    format!("{mcc}-{mnc:02}")
}

/// Serving System, from the response or the indication of the same id.
pub fn parse_serving(msg: &Message) -> Result<Serving, Error> {
    let v = msg.tlv(0x01).ok_or(Error::Malformed("no serving system"))?;
    let n = *v.get(4).ok_or(Error::Malformed("serving system"))? as usize;
    let radios = v
        .get(5..5 + n)
        .ok_or(Error::Malformed("serving system"))?
        .to_vec();
    // Roaming indicator: 0 roaming, 1 home.
    let roaming = match msg.tlv(0x10) {
        Some(&[r]) if r <= 1 => Some(r == 0),
        _ => None,
    };
    let plmn = msg.tlv(0x12).and_then(|p| {
        let mcc = u16::from_le_bytes([*p.first()?, *p.get(1)?]);
        let mnc = u16::from_le_bytes([*p.get(2)?, *p.get(3)?]);
        let len = *p.get(4)? as usize;
        let name = decode_plmn_name(mcc, mnc, p.get(5..5 + len)?);
        Some((mcc, mnc, name))
    });
    Ok(Serving {
        registration: v[0],
        packet: v[2],
        radios,
        roaming,
        plmn,
    })
}

pub async fn serving(nas: &Client) -> Result<Serving, Error> {
    parse_serving(&nas.call(Message::request(SERVING_SYSTEM), TIMEOUT).await?)
}

/// Signal strength, 0 to 100: RSRP on LTE, RSSI on 2G and 3G.
pub fn parse_signal(msg: &Message) -> Option<u8> {
    let percent =
        |value: i32, low: i32, high: i32| ((value - low) * 100 / (high - low)).clamp(0, 100) as u8;
    if let Some(nr) = msg.tlv(0x17).filter(|v| v.len() >= 2) {
        let rsrp = i16::from_le_bytes([nr[0], nr[1]]);
        if (-156..=-30).contains(&rsrp) {
            return Some(percent(rsrp.into(), -140, -98));
        }
    }
    if let Some(lte) = msg.tlv(0x14).filter(|v| v.len() >= 4) {
        let rsrp = i16::from_le_bytes([lte[2], lte[3]]);
        if (-156..=-30).contains(&rsrp) {
            return Some(percent(rsrp.into(), -140, -98));
        }
    }
    [0x13, 0x12]
        .iter()
        .find_map(|&t| msg.tlv(t).and_then(|v| v.first()))
        .map(|&rssi| percent((rssi as i8).into(), -113, -51))
}

/// How NR5G relates to the current registration. Keeps a real fallback (the
/// serving radios no longer include NR5G, or an LTE cell stops offering the
/// NR5G leg) apart from DCNR restriction and from a failed System Info query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nr5g {
    /// Serving System lists NR5G itself: SA, or an active NR5G leg.
    Serving,
    /// LTE cell offers an NR5G leg (NSA) and reports DCNR unrestricted.
    Offered,
    /// LTE cell offers an NR5G leg, but the DCNR restriction TLV is missing
    /// or malformed. Shown as 5g as before; the log says the state is unknown.
    DcnrUnknown,
    /// LTE cell offers an NR5G leg, but DCNR is restricted.
    Restricted,
    /// LTE cell explicitly reports no NR5G leg (TLV 0x4e is 0).
    NotOffered,
    /// System Info could not be read, or TLV 0x4e is missing or malformed:
    /// the LTE cell's NR5G state is unknown.
    Unknown,
}

/// What Modem1.Technology shows, and what the serving system actually says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    /// What Modem1.Technology shows.
    pub technology: Technology,
    /// Radio technology from the Serving System, before the NSA rule.
    pub serving: Technology,
    /// NR5G detail: from the serving radios on NR5G, from System Info on LTE.
    pub nr5g: Option<Nr5g>,
}

impl Shown {
    /// Why the network type shows as it does, for logs.
    pub fn detail(&self) -> &'static str {
        match (self.serving, self.nr5g) {
            (Technology::None, _) => "not registered",
            (Technology::G5, _) => "NR5G in serving radios",
            (Technology::G4, Some(Nr5g::Offered)) => "NR5G NSA offered, DCNR unrestricted",
            (Technology::G4, Some(Nr5g::DcnrUnknown)) => "NR5G NSA offered, DCNR unknown",
            (Technology::G4, Some(Nr5g::Restricted)) => "NR5G NSA offered, DCNR restricted",
            (Technology::G4, Some(Nr5g::NotOffered)) => "no NR5G offered",
            (Technology::G4, Some(Nr5g::Unknown)) => "NR5G state unknown",
            _ => "no NR5G",
        }
    }
}

/// The NR5G state of an LTE cell, from the Get System Info response TLVs:
/// 0x4e EUTRA with NR5G availability, 0x4f DCNR restriction. (The System Info
/// indication carries the same pair as 0x50 and 0x51.) A missing or malformed
/// 0x4e is unknown, not an explicit "no NR5G"; a missing or malformed 0x4f is
/// unknown DCNR, not "unrestricted".
pub fn parse_nr5g(msg: &Message) -> Nr5g {
    match msg.tlv(0x4e) {
        Some(&[0]) => Nr5g::NotOffered,
        Some(&[1]) => match msg.tlv(0x4f) {
            Some(&[1]) => Nr5g::Restricted,
            Some(&[0]) => Nr5g::Offered,
            _ => Nr5g::DcnrUnknown,
        },
        _ => Nr5g::Unknown,
    }
}

/// Whether the LTE cell offers an NR5G leg (NSA) and does not keep this phone
/// from it, from System Info. Android shows 5G then, with or without the leg.
/// Keeps the original display rule: only an explicit DCNR restriction hides
/// the leg; an unknown DCNR state still shows 5G.
pub fn parse_offers_nr5g(msg: &Message) -> bool {
    matches!(parse_nr5g(msg), Nr5g::Offered | Nr5g::DcnrUnknown)
}

/// The network type to show and its basis, from the serving system and the
/// Get System Info reply; `info` is None when that request failed.
pub fn shown_from(s: &Serving, info: Option<&Message>) -> Shown {
    let serving = s.technology();
    let nr5g = match serving {
        Technology::G5 => Some(Nr5g::Serving),
        Technology::G4 => Some(info.map_or(Nr5g::Unknown, parse_nr5g)),
        _ => None,
    };
    let technology = match nr5g {
        Some(Nr5g::Serving | Nr5g::Offered | Nr5g::DcnrUnknown) => Technology::G5,
        _ => serving,
    };
    Shown {
        technology,
        serving,
        nr5g,
    }
}

/// The network type to show and its basis: serving radios and NR5G state.
/// Queries System Info only for LTE, as before.
pub async fn shown_network(nas: &Client, s: &Serving) -> Result<Shown, Error> {
    if s.technology() != Technology::G4 {
        return Ok(shown_from(s, None));
    }
    let reply = nas.call(Message::request(SYSTEM_INFO), TIMEOUT).await?;
    Ok(shown_from(s, Some(&reply)))
}

/// The network type to show: LTE on a cell that offers an NR5G leg is 5G.
pub async fn shown_technology(nas: &Client, s: &Serving) -> Result<Technology, Error> {
    Ok(shown_network(nas, s).await?.technology)
}

/// One active carrier from a Get RF Band Info (0x0031) reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RfBand {
    pub radio: u8,
    pub channel: u32,
    /// TLV 0x12 QmiNasDLBandwidth enum, e.g. 17 = NR 100 MHz.
    pub bandwidth: Option<u32>,
}

/// Downlink bandwidth in MHz for a QmiNasDLBandwidth enum value.
fn dl_bandwidth_mhz(bw: u32) -> Option<f32> {
    Some(match bw {
        0 => 1.4,
        1 => 3.0,
        2 => 5.0,
        3 => 10.0,
        4 => 15.0,
        5 => 20.0,
        6 => 5.0,
        7 => 10.0,
        8 => 15.0,
        9 => 20.0,
        10 => 25.0,
        11 => 30.0,
        12 => 40.0,
        13 => 50.0,
        14 => 60.0,
        15 => 80.0,
        16 => 90.0,
        17 => 100.0,
        18 => 200.0,
        19 => 400.0,
        20 => 0.2,
        21 => 1.6,
        22 => 5.0,
        23 => 10.0,
        24 => 70.0,
        _ => return None,
    })
}

fn assign_bandwidths(entries: &mut [RfBand], bw_list: &[(u8, u32)]) {
    let exact_order = bw_list.len() == entries.len()
        && bw_list
            .iter()
            .zip(entries.iter())
            .all(|((r, _), e)| *r == e.radio);
    if exact_order {
        for (entry, (_, bw)) in entries.iter_mut().zip(bw_list.iter()) {
            entry.bandwidth = Some(*bw);
        }
        return;
    }
    let mut used = vec![false; bw_list.len()];
    for entry in entries.iter_mut() {
        if let Some((idx, (_, bw))) = bw_list
            .iter()
            .enumerate()
            .find(|(i, (r, _))| !used[*i] && *r == entry.radio)
        {
            used[idx] = true;
            entry.bandwidth = Some(*bw);
        }
    }
}

/// The active carriers of a Get RF Band Info (0x0031) reply. TLV 0x11 is the
/// extended list (radio u8, band u16, channel u32), 0x01 the short list
/// (radio u8, band u16, channel u16); TLV 0x12 is the matching bandwidth
/// list (radio u8, QmiNasDLBandwidth u32) in the same order.
pub fn parse_rf_band_info(msg: &Message) -> Vec<RfBand> {
    let mut bw_list: Vec<(u8, u32)> = Vec::new();
    if let Some(bwl) = msg.tlv(0x12) {
        if !bwl.is_empty() {
            let count = bwl[0] as usize;
            if bwl.len() >= 1 + count * 5 {
                for i in 0..count {
                    let off = 1 + i * 5;
                    bw_list.push((
                        bwl[off],
                        u32::from_le_bytes([
                            bwl[off + 1],
                            bwl[off + 2],
                            bwl[off + 3],
                            bwl[off + 4],
                        ]),
                    ));
                }
            }
        }
    }
    let mut entries: Vec<RfBand> = Vec::new();
    if let Some(ext) = msg.tlv(0x11) {
        if !ext.is_empty() {
            let count = ext[0] as usize;
            if ext.len() >= 1 + count * 7 {
                for i in 0..count {
                    let off = 1 + i * 7;
                    entries.push(RfBand {
                        radio: ext[off],
                        channel: u32::from_le_bytes([
                            ext[off + 3],
                            ext[off + 4],
                            ext[off + 5],
                            ext[off + 6],
                        ]),
                        bandwidth: None,
                    });
                }
            }
        }
    } else if let Some(list) = msg.tlv(0x01) {
        if !list.is_empty() {
            let count = list[0] as usize;
            if list.len() >= 1 + count * 5 {
                for i in 0..count {
                    let off = 1 + i * 5;
                    entries.push(RfBand {
                        radio: list[off],
                        channel: u16::from_le_bytes([list[off + 3], list[off + 4]]) as u32,
                        bandwidth: None,
                    });
                }
            }
        }
    }
    assign_bandwidths(&mut entries, &bw_list);
    entries
}

/// Parses Get ARFCN List (0x00D2) TLV 0x1C: a u8 count then count
/// little-endian u32 serving NR5G ARFCNs. Missing or truncated is empty.
pub fn parse_nr_serving_arfcn(msg: &Message) -> Vec<u32> {
    let Some(list) = msg.tlv(0x1c) else {
        return Vec::new();
    };
    let Some(&count) = list.first() else {
        return Vec::new();
    };
    let count = count as usize;
    if list.len() < 1 + count * 4 {
        return Vec::new();
    }
    (0..count)
        .map(|i| {
            let off = 1 + i * 4;
            u32::from_le_bytes([list[off], list[off + 1], list[off + 2], list[off + 3]])
        })
        .collect()
}

/// High-bandwidth TDD NR bands for the 2-carrier 5G-A gate: n78
/// (620000..=653333), n41 (499200..=537999), n79 (693334..=733333).
pub fn nr_arfcn_high_band_tdd(arfcn: u32) -> bool {
    (620_000..=653_333).contains(&arfcn)
        || (499_200..=537_999).contains(&arfcn)
        || (693_334..=733_333).contains(&arfcn)
}

/// The 2-carrier 5G-A gate. True only when the Get RF Band Info (0x0031) NR
/// bandwidth total is >= 140 MHz; or when it reports only the primary NR
/// carrier at >= 100 MHz and both serving NR-ARFCNs are in a high-bandwidth
/// TDD band. Ordinary 2CC (FDD n1+n28, n78 100 + n1 20, ...) stays 5g.
pub fn is_5ga_2cc(serving: &[u32], bands: &[RfBand]) -> bool {
    let nr: Vec<&RfBand> = bands.iter().filter(|b| b.radio == RADIO_5GNR).collect();
    let total: f32 = nr
        .iter()
        .filter_map(|b| b.bandwidth.and_then(dl_bandwidth_mhz))
        .sum();
    if total >= 140.0 {
        return true;
    }
    nr.len() == 1
        && nr[0]
            .bandwidth
            .and_then(dl_bandwidth_mhz)
            .is_some_and(|bw| bw >= 100.0)
        && serving.iter().all(|&a| nr_arfcn_high_band_tdd(a))
}

/// Whether the serving NR5G ARFCNs and Get RF Band Info (0x0031) qualify as
/// 5G-A: three or more carriers always, exactly two only through the
/// high-bandwidth gate, anything else no.
pub fn is_5ga_from(serving: &[u32], bands: &[RfBand]) -> bool {
    serving.len() >= 3 || (serving.len() == 2 && is_5ga_2cc(serving, bands))
}

/// Whether this registered 5g network qualifies as 5G-A. Read-only: Get
/// ARFCN List (0x00D2) TLV 0x1C for the serving NR5G ARFCNs, and for exactly
/// two carriers Get RF Band Info (0x0031) for the bandwidth gate. Any error
/// reads as false (plain 5G).
pub async fn is_5ga_active(nas: &Client) -> bool {
    let reply = match nas.call(Message::request(GET_ARFCN_LIST), TIMEOUT).await {
        Ok(reply) => reply,
        Err(_) => return false,
    };
    let serving = parse_nr_serving_arfcn(&reply);
    if serving.len() >= 3 {
        return true;
    }
    if serving.len() != 2 {
        return false;
    }
    match nas.call(Message::request(GET_RF_BAND_INFO), TIMEOUT).await {
        Ok(reply) => is_5ga_2cc(&serving, &parse_rf_band_info(&reply)),
        Err(_) => false,
    }
}

/// The network line for the journal: state, shown type, packet service, and
/// the serving radios and NR5G state behind it, so a real fallback reads
/// differently from a restriction or an unknown state.
pub fn log_line(state: &str, attached: bool, s: &Serving, shown: Shown) -> String {
    format!(
        "network: {state}, {}, packet service {} (radios: {}; {})",
        shown.technology.as_str(),
        if attached { "attached" } else { "detached" },
        radio_names(&s.radios),
        shown.detail(),
    )
}

pub async fn signal(nas: &Client) -> Result<Option<u8>, Error> {
    match nas.call(Message::request(SIGNAL_INFO), TIMEOUT).await {
        Ok(reply) => Ok(parse_signal(&reply)),
        Err(Error::Qmi(INFORMATION_UNAVAILABLE)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub const VOICE_CENTRIC: u32 = 1;
pub const DATA_CENTRIC: u32 = 2;
pub const VOICE_CS_ONLY: u32 = 0;
pub const VOICE_PS_ONLY: u32 = 1;
pub const VOICE_CS_PREFERRED: u32 = 2;
pub const VOICE_PS_PREFERRED: u32 = 3;
/// Service domain preference, TLV 0x18 of Get and Set System Selection
/// Preference: a u32.
pub const SERVICE_DOMAIN_CS_ONLY: u32 = 0;
pub const SERVICE_DOMAIN_PS_ONLY: u32 = 1;
pub const SERVICE_DOMAIN_CS_PS: u32 = 2;
pub const SERVICE_DOMAIN_PS_ATTACH: u32 = 3;
pub const SERVICE_DOMAIN_PS_DETACH: u32 = 4;
/// Settings changed with this last until the modem restarts.
const UNTIL_POWER_CYCLE: u8 = 0;

/// The System Selection Preference fields dmail reads and sets: usage
/// setting, voice domain preference and service domain preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoicePreference {
    /// Get TLV 0x1f, Set TLV 0x21.
    pub usage: Option<u32>,
    /// Get TLV 0x20, Set TLV 0x23.
    pub voice: Option<u32>,
    /// Get and Set TLV 0x18.
    pub service_domain: Option<u32>,
}

/// The preference dmail keeps: data-centric while IMS is off or registering,
/// voice-centric once IMS is registered. Voice over PS is preferred and the
/// service domain is PS only either way: CS preferred makes the modem leave
/// 5G SA/NSA for a circuit-switched voice domain (bixi, 2026-12-22); service
/// domain PS only stops NR5G SA/NSA falling back to LTE (bixi, 2026-12-23).
pub fn wanted_voice_preference(ims_active: bool) -> VoicePreference {
    VoicePreference {
        usage: Some(if ims_active {
            VOICE_CENTRIC
        } else {
            DATA_CENTRIC
        }),
        voice: Some(VOICE_PS_PREFERRED),
        service_domain: Some(SERVICE_DOMAIN_PS_ONLY),
    }
}

pub fn usage_name(usage: Option<u32>) -> &'static str {
    match usage {
        Some(VOICE_CENTRIC) => "voice centric",
        Some(DATA_CENTRIC) => "data centric",
        Some(_) => "unknown",
        None => "unset",
    }
}

pub fn voice_domain_name(voice: Option<u32>) -> &'static str {
    match voice {
        Some(VOICE_CS_ONLY) => "CS only",
        Some(VOICE_PS_ONLY) => "PS only",
        Some(VOICE_CS_PREFERRED) => "CS preferred",
        Some(VOICE_PS_PREFERRED) => "PS preferred",
        Some(_) => "unknown",
        None => "unset",
    }
}

pub fn service_domain_name(service: Option<u32>) -> &'static str {
    match service {
        Some(SERVICE_DOMAIN_CS_ONLY) => "CS only",
        Some(SERVICE_DOMAIN_PS_ONLY) => "PS only",
        Some(SERVICE_DOMAIN_CS_PS) => "CS + PS",
        Some(SERVICE_DOMAIN_PS_ATTACH) => "PS attach",
        Some(SERVICE_DOMAIN_PS_DETACH) => "PS detach",
        Some(_) => "unknown",
        None => "unset",
    }
}

/// The preference as log text, e.g. "data centric, PS preferred, service
/// domain: PS only".
pub fn voice_preference_text(preference: &VoicePreference) -> String {
    format!(
        "{}, {}, service domain: {}",
        usage_name(preference.usage),
        voice_domain_name(preference.voice),
        service_domain_name(preference.service_domain),
    )
}

/// Reads usage (voice or data centric), voice domain preference and service
/// domain preference from a Get System Selection Preference reply.
pub fn parse_voice_preference(msg: &Message) -> VoicePreference {
    let word = |t| match msg.tlv(t) {
        Some(&[a, b, c, d]) => Some(u32::from_le_bytes([a, b, c, d])),
        _ => None,
    };
    VoicePreference {
        usage: word(0x1f),
        voice: word(0x20),
        service_domain: word(0x18),
    }
}

/// Usage, voice domain and service domain preference.
pub async fn voice_preference(nas: &Client) -> Result<VoicePreference, Error> {
    let reply = nas
        .call(Message::request(SELECTION_PREFERENCE), TIMEOUT)
        .await?;
    Ok(parse_voice_preference(&reply))
}

/// The Set System Selection Preference request for usage, voice domain and
/// service domain preference, until the modem restarts. Unset service domain
/// defaults to PS only (TLV 0x18, a u32): it keeps NR5G SA/NSA from falling
/// back to LTE.
pub fn voice_preference_request(preference: &VoicePreference) -> Message {
    let mut msg = Message::request(SET_SELECTION_PREFERENCE)
        .with(0x17, [UNTIL_POWER_CYCLE])
        .with(
            0x18,
            preference
                .service_domain
                .unwrap_or(SERVICE_DOMAIN_PS_ONLY)
                .to_le_bytes(),
        );
    if let Some(usage) = preference.usage {
        msg = msg.with(0x21, usage.to_le_bytes());
    }
    if let Some(voice) = preference.voice {
        msg = msg.with(0x23, voice.to_le_bytes());
    }
    msg
}

/// Request updating only usage (voice/data centric) and voice domain without
/// forcing `TLV 0x18` (`service_domain = PS_ONLY`), for secondary DSDS standby
/// subscriptions where Qualcomm NAS rejects `PS_ONLY` with `QMI_ERR_INTERNAL` (0x0003).
pub fn voice_preference_usage_only_request(
    preference: &VoicePreference,
    include_voice_domain: bool,
) -> Message {
    let mut msg = Message::request(SET_SELECTION_PREFERENCE).with(0x17, [UNTIL_POWER_CYCLE]);
    if let Some(usage) = preference.usage {
        msg = msg.with(0x21, usage.to_le_bytes());
    }
    if include_voice_domain
        && let Some(voice) = preference.voice
    {
        msg = msg.with(0x23, voice.to_le_bytes());
    }
    msg
}

/// Sets usage, voice domain and service domain preference until the modem
/// restarts.
pub async fn set_voice_preference(nas: &Client, preference: &VoicePreference) -> Result<(), Error> {
    nas.call(voice_preference_request(preference), TIMEOUT)
        .await
        .map(drop)
}

/// Sets usage and voice domain preference on the secondary DSDS subscription,
/// falling back from full preference -> usage+voice -> usage-only when the
/// modem rejects `PS_ONLY` service domain on the non-DDS standby stack.
pub async fn set_secondary_voice_preference(
    nas: &Client,
    preference: &VoicePreference,
) -> Result<(), Error> {
    if nas
        .call(voice_preference_usage_only_request(preference, true), TIMEOUT)
        .await
        .is_ok()
    {
        return Ok(());
    }
    nas.call(voice_preference_usage_only_request(preference, false), TIMEOUT)
        .await
        .map(drop)
}

/// A registration the network refused, as 3GPP TS 24.008 and 24.301 number
/// the causes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reject {
    pub radio: u8,
    /// 1 CS, 2 PS, 3 both.
    pub domain: u8,
    pub cause: u8,
}

impl std::fmt::Display for Reject {
    /// "4G data: PS services not allowed (cause 7)".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let domain = match self.domain {
            1 => "calls and SMS",
            2 => "data",
            _ => "calls, SMS and data",
        };
        let technology = match radio_technology(self.radio) {
            Technology::None => String::new(),
            t => t.as_str().to_uppercase() + " ",
        };
        write!(
            f,
            "{technology}{domain}: {} (cause {})",
            self.cause_name(),
            self.cause
        )
    }
}

impl Reject {
    pub fn cause_name(&self) -> &'static str {
        match self.cause {
            2 => "IMSI unknown in HLR",
            3 => "illegal UE",
            5 => "IMEI not accepted",
            6 => "illegal ME",
            7 => "PS services not allowed",
            8 => "PS and non-PS services not allowed",
            9 => "UE identity cannot be derived",
            10 => "implicitly detached",
            11 => "PLMN not allowed",
            12 => "location area not allowed",
            13 => "roaming not allowed in this location area",
            14 => "PS services not allowed in this PLMN",
            15 => "no suitable cells in location area",
            17 => "network failure",
            22 => "congestion",
            _ => "other",
        }
    }
}

pub fn parse_reject(msg: &Message) -> Option<Reject> {
    let byte = |t| match msg.tlv(t) {
        Some(&[b]) => Some(b),
        _ => None,
    };
    Some(Reject {
        radio: byte(0x01)?,
        domain: byte(0x02)?,
        cause: byte(0x03)?,
    })
}

/// Asks for a Network Reject indication on every refusal; system info
/// indications are not suppressed.
pub async fn report_rejects(nas: &Client) -> Result<(), Error> {
    let msg = Message::request(REGISTER_INDICATIONS).with(0x21, [1, 0]);
    nas.call(msg, TIMEOUT).await.map(drop)
}

/// The Register Indications request for System Info events: NR5G availability
/// and DCNR restriction can change while the serving system stays the same LTE
/// cell.
pub fn register_system_info_request() -> Message {
    Message::request(REGISTER_INDICATIONS).with(0x18, [1])
}

/// Asks for System Info indications.
pub async fn report_system_info(nas: &Client) -> Result<(), Error> {
    nas.call(register_system_info_request(), TIMEOUT)
        .await
        .map(drop)
}

/// The Register Indications request dmail sends: selection preference,
/// serving system, system info, signal and network rejects.
pub fn register_changes_request() -> Message {
    Message::request(REGISTER_INDICATIONS)
        .with(0x10, [1])
        .with(0x13, [1])
        .with(0x18, [1])
        .with(0x19, [1])
        .with(0x21, [1, 0])
}

/// Asks for indications on selection preference changes, registration
/// changes, system info, signal crossing a threshold and network rejects.
pub async fn report_changes(nas: &Client) -> Result<(), Error> {
    nas.call(register_changes_request(), TIMEOUT).await?;
    // Signal indications come only when one of these levels is crossed: RSSI
    // in dBm for 2G and 3G, RSRP in dBm for LTE.
    let mut rssi = vec![4];
    rssi.extend([-105i8, -95, -85, -75].map(|t| t as u8));
    let mut rsrp = vec![4];
    for t in [-130i16, -119, -108, -98] {
        rsrp.extend(t.to_le_bytes());
    }
    let msg = Message::request(CONFIG_SIGNAL_INFO)
        .with(0x10, rssi)
        .with(0x16, rsrp);
    nas.call(msg, TIMEOUT).await.map(drop)
}

/// The SIM's home network, MCC and MNC.
pub async fn home_network(nas: &Client) -> Result<Option<(u16, u16)>, Error> {
    let reply = nas
        .call(Message::request(GET_HOME_NETWORK), TIMEOUT)
        .await?;
    Ok(reply.tlv(0x01).and_then(|v| {
        let mcc = u16::from_le_bytes([*v.first()?, *v.get(1)?]);
        let mnc = u16::from_le_bytes([*v.get(2)?, *v.get(3)?]);
        Some((mcc, mnc))
    }))
}

/// The SIM's reject state: 0 unavailable, 1 available, 2 CS invalid, 3 PS
/// invalid, 4 both invalid. The modem stops trying an invalid domain until the
/// radio goes off and on.
pub async fn sim_reject_state(nas: &Client) -> Result<Option<u32>, Error> {
    let reply = nas.call(Message::request(SYSTEM_INFO), TIMEOUT).await?;
    Ok(match reply.tlv(0x27) {
        Some(&[a, b, c, d]) => Some(u32::from_le_bytes([a, b, c, d])),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indication(tlvs: &[(u8, &[u8])]) -> Message {
        tlvs.iter()
            .fold(Message::request(SERVING_SYSTEM), |m, &(t, v)| m.with(t, v))
    }

    fn serving_with(radios: &[u8], registration: u8) -> Serving {
        let mut system = vec![registration, 1, 1, 1, radios.len() as u8];
        system.extend_from_slice(radios);
        parse_serving(&indication(&[(0x01, &system)])).unwrap()
    }

    fn system_info(tlvs: &[(u8, &[u8])]) -> Message {
        tlvs.iter()
            .fold(Message::request(SYSTEM_INFO), |m, &(t, v)| m.with(t, v))
    }

    #[test]
    fn reads_lte_registration() {
        let mut plmn = vec![222, 0, 50, 0, 5];
        plmn.extend_from_slice(b"iliad");
        let msg = indication(&[
            (0x01, &[1, 1, 1, 1, 1, RADIO_LTE]),
            (0x10, &[1]),
            (0x12, &plmn),
        ]);
        let s = parse_serving(&msg).unwrap();
        assert!(s.registered() && s.packet_attached());
        assert_eq!(s.technology(), Technology::G4);
        assert_eq!(s.roaming, Some(false));
        assert_eq!(s.plmn, Some((222, 50, "iliad".into())));
    }

    #[test]
    fn unregistered_has_no_technology() {
        let s = parse_serving(&indication(&[(0x01, &[2, 0, 0, 0, 1, RADIO_GSM])])).unwrap();
        assert_eq!(s.technology(), Technology::None);
    }

    #[test]
    fn signal_prefers_lte_rsrp() {
        // RSRP -119 dBm, halfway between -140 and -98.
        let lte = Message::request(SIGNAL_INFO).with(0x14, [0xc0, 0xf6, 0x89, 0xff, 0, 0]);
        assert_eq!(parse_signal(&lte), Some(50));
        let gsm = Message::request(SIGNAL_INFO).with(0x12, [(-82i8) as u8]);
        assert_eq!(parse_signal(&gsm), Some(50));
        assert_eq!(parse_signal(&Message::request(SIGNAL_INFO)), None);
    }

    #[test]
    fn signal_prefers_nr5g_rsrp_when_the_leg_reports_one() {
        // NR5G RSRP -119 dBm.
        let nr = Message::request(SIGNAL_INFO).with(0x17, [0x89, 0xff, 0, 0]);
        assert_eq!(parse_signal(&nr), Some(50));
        // EN-DC with no NR leg reports -32768 (0x8000): fall back to LTE RSRP.
        let no_leg = Message::request(SIGNAL_INFO)
            .with(0x17, [0x00, 0x80, 0, 0])
            .with(0x14, [0xc0, 0xf6, 0x89, 0xff, 0, 0]);
        assert_eq!(parse_signal(&no_leg), Some(50));
        // An invalid LTE RSRP falls through to RSSI.
        let bad_lte = Message::request(SIGNAL_INFO)
            .with(0x14, [0, 0, 0x00, 0x80, 0, 0])
            .with(0x12, [(-82i8) as u8]);
        assert_eq!(parse_signal(&bad_lte), Some(50));
    }

    #[test]
    fn lte_offering_nr5g() {
        let info = |tlvs: &[(u8, &[u8])]| {
            tlvs.iter()
                .fold(Message::request(SYSTEM_INFO), |m, &(t, v)| m.with(t, v))
        };
        assert!(parse_offers_nr5g(&info(&[(0x4e, &[1]), (0x4f, &[0])])));
        assert!(parse_offers_nr5g(&info(&[(0x4e, &[1])])));
        assert!(!parse_offers_nr5g(&info(&[(0x4e, &[1]), (0x4f, &[1])])));
        assert!(!parse_offers_nr5g(&info(&[(0x4e, &[0]), (0x4f, &[0])])));
        assert!(!parse_offers_nr5g(&info(&[])));
    }

    #[test]
    fn missing_or_malformed_nr5g_tlvs_are_unknown() {
        // Missing or malformed 0x4e is not an explicit "no NR5G": the display
        // stays 4g as before, but the state is logged as unknown.
        let no_nr: &[&[(u8, &[u8])]] = &[&[], &[(0x4f, &[0])], &[(0x4e, &[0, 1])], &[(0x4e, &[2])]];
        for tlvs in no_nr {
            let msg = system_info(tlvs);
            assert_eq!(parse_nr5g(&msg), Nr5g::Unknown, "{tlvs:?}");
            assert!(!parse_offers_nr5g(&msg), "{tlvs:?}");
            let shown = shown_from(&serving_with(&[RADIO_LTE], 1), Some(&msg));
            assert_eq!(shown.technology, Technology::G4);
            assert_eq!(shown.nr5g, Some(Nr5g::Unknown));
            assert_eq!(shown.detail(), "NR5G state unknown");
        }

        // 0x4e says NR5G is offered, but 0x4f is missing or malformed: the
        // original display rule still shows 5g, while the log says DCNR
        // unknown instead of claiming it is unrestricted.
        let unknown_dcnr: &[&[(u8, &[u8])]] = &[
            &[(0x4e, &[1])],
            &[(0x4e, &[1]), (0x4f, &[0, 1])],
            &[(0x4e, &[1]), (0x4f, &[2])],
        ];
        for tlvs in unknown_dcnr {
            let msg = system_info(tlvs);
            assert_eq!(parse_nr5g(&msg), Nr5g::DcnrUnknown, "{tlvs:?}");
            assert!(parse_offers_nr5g(&msg), "{tlvs:?}");
            let shown = shown_from(&serving_with(&[RADIO_LTE], 1), Some(&msg));
            assert_eq!(shown.technology, Technology::G5);
            assert_eq!(shown.nr5g, Some(Nr5g::DcnrUnknown));
            assert_eq!(shown.detail(), "NR5G NSA offered, DCNR unknown");
        }

        // Explicit values keep their meaning.
        assert_eq!(parse_nr5g(&system_info(&[(0x4e, &[0])])), Nr5g::NotOffered);
        assert_eq!(
            parse_nr5g(&system_info(&[(0x4e, &[1]), (0x4f, &[0])])),
            Nr5g::Offered
        );
        assert_eq!(
            parse_nr5g(&system_info(&[(0x4e, &[1]), (0x4f, &[1])])),
            Nr5g::Restricted
        );

        // A failed System Info is unknown too, and still shows 4g.
        let failed = shown_from(&serving_with(&[RADIO_LTE], 1), None);
        assert_eq!(
            (failed.technology, failed.nr5g),
            (Technology::G4, Some(Nr5g::Unknown))
        );
        assert_eq!(failed.detail(), "NR5G state unknown");
    }

    #[test]
    fn shown_network_tells_sa_nsa_restriction_and_failure_apart() {
        // NR5G in the serving radios: SA, or an active NR5G leg.
        let sa = shown_from(&serving_with(&[RADIO_5GNR], 1), None);
        assert_eq!(sa.technology, Technology::G5);
        assert_eq!(sa.serving, Technology::G5);
        assert_eq!(sa.nr5g, Some(Nr5g::Serving));
        assert_eq!(sa.detail(), "NR5G in serving radios");

        // LTE and NR5G together in the serving radios is NR5G too.
        let endc = shown_from(&serving_with(&[RADIO_LTE, RADIO_5GNR], 1), None);
        assert_eq!(
            (endc.technology, endc.serving, endc.nr5g),
            (Technology::G5, Technology::G5, Some(Nr5g::Serving))
        );

        // LTE offering the NR5G leg: shown 5g (NSA), as Android does.
        let nsa = shown_from(
            &serving_with(&[RADIO_LTE], 1),
            Some(&system_info(&[(0x4e, &[1]), (0x4f, &[0])])),
        );
        assert_eq!(nsa.technology, Technology::G5);
        assert_eq!(nsa.serving, Technology::G4);
        assert_eq!(nsa.nr5g, Some(Nr5g::Offered));
        assert_eq!(nsa.detail(), "NR5G NSA offered, DCNR unrestricted");

        // DCNR restricted: shown 4g though the cell still offers the leg.
        let restricted = shown_from(
            &serving_with(&[RADIO_LTE], 1),
            Some(&system_info(&[(0x4e, &[1]), (0x4f, &[1])])),
        );
        assert_eq!(restricted.technology, Technology::G4);
        assert_eq!(restricted.nr5g, Some(Nr5g::Restricted));
        assert_eq!(restricted.detail(), "NR5G NSA offered, DCNR restricted");

        // LTE without the leg, and a failed System Info, read differently.
        let lte = shown_from(
            &serving_with(&[RADIO_LTE], 1),
            Some(&system_info(&[(0x4e, &[0])])),
        );
        assert_eq!(lte.technology, Technology::G4);
        assert_eq!(lte.nr5g, Some(Nr5g::NotOffered));
        let unknown = shown_from(&serving_with(&[RADIO_LTE], 1), None);
        assert_eq!(unknown.technology, Technology::G4);
        assert_eq!(unknown.nr5g, Some(Nr5g::Unknown));
        assert_ne!(lte.detail(), unknown.detail());

        // 3G and unregistered need no System Info.
        let umts = shown_from(&serving_with(&[RADIO_UMTS], 1), None);
        assert_eq!((umts.technology, umts.nr5g), (Technology::G3, None));
        let off = shown_from(&serving_with(&[RADIO_LTE], 0), None);
        assert_eq!((off.technology, off.nr5g), (Technology::None, None));
        assert_eq!(off.detail(), "not registered");
    }

    #[test]
    fn radio_names_are_readable() {
        assert_eq!(radio_names(&[]), "none");
        assert_eq!(radio_names(&[RADIO_LTE]), "LTE");
        assert_eq!(radio_names(&[RADIO_LTE, RADIO_5GNR]), "LTE, NR5G");
        assert_eq!(radio_names(&[42]), "radio 42");
    }

    #[test]
    fn log_lines_tell_real_fallback_from_restriction_and_unknown() {
        let line = |radios: &[u8], info: Option<&Message>| {
            let s = serving_with(radios, 1);
            let shown = shown_from(&s, info);
            log_line("registered", true, &s, shown)
        };
        assert_eq!(
            line(&[RADIO_5GNR], None),
            "network: registered, 5g, packet service attached (radios: NR5G; NR5G in serving radios)"
        );
        assert_eq!(
            line(
                &[RADIO_LTE],
                Some(&system_info(&[(0x4e, &[1]), (0x4f, &[0])]))
            ),
            "network: registered, 5g, packet service attached (radios: LTE; NR5G NSA offered, DCNR unrestricted)"
        );
        assert_eq!(
            line(
                &[RADIO_LTE],
                Some(&system_info(&[(0x4e, &[1]), (0x4f, &[1])]))
            ),
            "network: registered, 4g, packet service attached (radios: LTE; NR5G NSA offered, DCNR restricted)"
        );
        assert_eq!(
            line(&[RADIO_LTE], Some(&system_info(&[(0x4e, &[0])]))),
            "network: registered, 4g, packet service attached (radios: LTE; no NR5G offered)"
        );
        assert_eq!(
            line(&[RADIO_LTE], Some(&system_info(&[(0x4e, &[1])]))),
            "network: registered, 5g, packet service attached (radios: LTE; NR5G NSA offered, DCNR unknown)"
        );
        assert_eq!(
            line(&[RADIO_LTE], None),
            "network: registered, 4g, packet service attached (radios: LTE; NR5G state unknown)"
        );
        // A real fallback (NR5G in the serving radios -> LTE) changes the
        // radios; restriction and unknown keep them and change the reason.
        assert_ne!(line(&[RADIO_5GNR], None), line(&[RADIO_LTE], None));
    }

    #[test]
    fn registers_system_info_indications() {
        let msg = register_changes_request();
        assert_eq!(msg.tlv(0x10), Some(&[1u8][..]));
        assert_eq!(msg.tlv(0x13), Some(&[1u8][..]));
        assert_eq!(msg.tlv(0x18), Some(&[1u8][..]));
        assert_eq!(msg.tlv(0x19), Some(&[1u8][..]));
        assert_eq!(msg.tlv(0x21), Some(&[1u8, 0][..]));
        assert_eq!(register_system_info_request().tlv(0x18), Some(&[1u8][..]));
    }

    #[test]
    fn voice_preference_keeps_ps_preferred_and_ps_only() {
        let off = wanted_voice_preference(false);
        assert_eq!(
            (off.usage, off.voice, off.service_domain),
            (
                Some(DATA_CENTRIC),
                Some(VOICE_PS_PREFERRED),
                Some(SERVICE_DOMAIN_PS_ONLY)
            )
        );
        let on = wanted_voice_preference(true);
        assert_eq!(
            (on.usage, on.voice, on.service_domain),
            (
                Some(VOICE_CENTRIC),
                Some(VOICE_PS_PREFERRED),
                Some(SERVICE_DOMAIN_PS_ONLY)
            )
        );
        // QMI NAS enum values: data centric 2, PS preferred 3, service
        // domain PS only 1.
        assert_eq!((DATA_CENTRIC, VOICE_PS_PREFERRED), (2, 3));
        assert_eq!(SERVICE_DOMAIN_PS_ONLY, 1);

        let request = voice_preference_request(&off);
        assert_eq!(request.tlv(0x17), Some(&[0u8][..])); // until power cycle
        assert_eq!(request.tlv(0x18), Some(&[1u8, 0, 0, 0][..]));
        assert_eq!(request.tlv(0x21), Some(&[2u8, 0, 0, 0][..]));
        assert_eq!(request.tlv(0x23), Some(&[3u8, 0, 0, 0][..]));
        // Mode preference is left alone: no NR5G-only lock.
        assert_eq!(request.tlv(0x11), None);

        let reply = Message::request(SELECTION_PREFERENCE)
            .with(0x1f, DATA_CENTRIC.to_le_bytes())
            .with(0x20, VOICE_PS_PREFERRED.to_le_bytes())
            .with(0x18, SERVICE_DOMAIN_PS_ONLY.to_le_bytes());
        let got = parse_voice_preference(&reply);
        assert_eq!(
            (got.usage, got.voice, got.service_domain),
            (Some(2), Some(3), Some(1))
        );
        assert_eq!(usage_name(got.usage), "data centric");
        assert_eq!(voice_domain_name(got.voice), "PS preferred");
        assert_eq!(service_domain_name(got.service_domain), "PS only");
        assert_eq!(
            voice_preference_text(&got),
            "data centric, PS preferred, service domain: PS only"
        );
    }

    #[test]
    fn voice_preference_reads_missing_service_domain_as_unset() {
        let reply = Message::request(SELECTION_PREFERENCE)
            .with(0x1f, DATA_CENTRIC.to_le_bytes())
            .with(0x20, VOICE_PS_PREFERRED.to_le_bytes());
        let got = parse_voice_preference(&reply);
        assert_eq!(got.service_domain, None);
        assert_eq!(service_domain_name(got.service_domain), "unset");
        assert_ne!(got, wanted_voice_preference(false));
        assert_eq!(service_domain_name(Some(SERVICE_DOMAIN_CS_PS)), "CS + PS");
        // When unset, voice_preference_request defaults TLV 0x18 to PS only.
        assert_eq!(
            voice_preference_request(&got).tlv(0x18),
            Some(&SERVICE_DOMAIN_PS_ONLY.to_le_bytes()[..])
        );
        // When explicitly set, voice_preference_request preserves the input.
        let cs_ps = VoicePreference {
            service_domain: Some(SERVICE_DOMAIN_CS_PS),
            ..got
        };
        assert_eq!(
            voice_preference_request(&cs_ps).tlv(0x18),
            Some(&SERVICE_DOMAIN_CS_PS.to_le_bytes()[..])
        );
    }

    #[test]
    fn reads_a_reject() {
        let msg = Message::request(NETWORK_REJECT)
            .with(0x01, [RADIO_LTE])
            .with(0x02, [2])
            .with(0x03, [7]);
        let r = parse_reject(&msg).unwrap();
        assert_eq!((r.domain, r.cause_name()), (2, "PS services not allowed"));
        assert_eq!(r.to_string(), "4G data: PS services not allowed (cause 7)");
    }

    #[test]
    fn encodes_nas_bind_subscription() {
        let p = bind_subscription_request(SUBSCRIPTION_PRIMARY);
        let s = bind_subscription_request(SUBSCRIPTION_SECONDARY);
        assert_eq!(p.id, 0x45);
        assert_eq!(p.tlv(0x01), Some(&[0u8][..]));
        assert_eq!(s.id, 0x45);
        assert_eq!(s.tlv(0x01), Some(&[1u8][..]));
    }

    fn nr_arfcn_reply(arfcns: &[u32]) -> Message {
        let mut list = vec![arfcns.len() as u8];
        for a in arfcns {
            list.extend_from_slice(&a.to_le_bytes());
        }
        Message::request(GET_ARFCN_LIST).with(0x1c, list)
    }

    fn rf_band_reply(bands: &[(u32, u32)]) -> Message {
        let mut ext = vec![bands.len() as u8];
        let mut bwl = vec![bands.len() as u8];
        for &(arfcn, bw) in bands {
            ext.push(RADIO_5GNR);
            ext.extend_from_slice(&0u16.to_le_bytes());
            ext.extend_from_slice(&arfcn.to_le_bytes());
            bwl.push(RADIO_5GNR);
            bwl.extend_from_slice(&bw.to_le_bytes());
        }
        Message::request(GET_RF_BAND_INFO)
            .with(0x11, ext)
            .with(0x12, bwl)
    }

    fn is5ga(arfcns: &[u32], bands: &[(u32, u32)]) -> bool {
        is_5ga_from(arfcns, &parse_rf_band_info(&rf_band_reply(bands)))
    }

    #[test]
    fn is_5ga_active_rules_for_1cc_2cc_and_3cc() {
        assert_eq!(GET_ARFCN_LIST, 0x00d2);
        assert_eq!(GET_RF_BAND_INFO, 0x31);
        assert_eq!(
            parse_nr_serving_arfcn(&nr_arfcn_reply(&[633984])),
            vec![633984]
        );
        assert!(parse_nr_serving_arfcn(&Message::request(GET_ARFCN_LIST)).is_empty());
        assert!(
            parse_nr_serving_arfcn(&Message::request(GET_ARFCN_LIST).with(0x1c, [2u8, 1, 2, 3]))
                .is_empty()
        );

        // 1CC never 5G-A, whatever its bandwidth.
        assert!(!is5ga(&[633984], &[(633984, 17)]));

        // Ordinary 2CC: FDD n1+n28, and n78 100 MHz + n1 20 MHz: not 5G-A.
        assert!(!is5ga(&[422000, 155570], &[(422000, 9), (155570, 9)]));
        assert!(!is5ga(&[633984, 422000], &[(633984, 17), (422000, 9)]));

        // Two n78 carriers at 100 MHz each: total 200 MHz -> 5G-A.
        assert!(is5ga(&[633984, 627264], &[(633984, 17), (627264, 17)]));
        // 0x0031 may report only the primary carrier: 100 MHz + both ARFCNs
        // in a high-bandwidth TDD band also qualifies.
        assert!(is5ga(&[633984, 627264], &[(633984, 17)]));
        // ...but only when both ARFCNs are in n78/n41/n79.
        assert!(!is5ga(&[633984, 422000], &[(633984, 17)]));
        assert!(!is5ga(&[633984, 155570], &[(633984, 17)]));
        // High-band TDD carriers at low bandwidth are still plain 5G.
        assert!(!is5ga(&[633984, 627264], &[(633984, 9), (627264, 9)]));

        // 3CC or more is 5G-A without a bandwidth query.
        assert!(is_5ga_from(&[633984, 627264, 633984], &[]));
        assert!(is_5ga_from(&[633984, 627264, 633984, 627264], &[]));
    }
}
