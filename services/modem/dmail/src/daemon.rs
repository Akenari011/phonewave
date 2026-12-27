//! The core: brings the modem up, follows it through its indications, holds
//! the data session and handles SMS. It runs on one thread; the D-Bus
//! interfaces reach it through `Command`s. See DESIGN.md, Boot.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use async_executor::{LocalExecutor, Task};
use async_io::Timer;
use async_signal::Signals;
use futures_lite::{StreamExt, future};

use crate::bus::{self, Bus, Command, Error, LocationProps, ModemProps, Reply, now};
use crate::config::{self, Device, Settings};
use crate::ims::{self, Registration, Report as ImsReport};
use crate::netlink::{self, Netlink, RouteWatch};
use crate::qmi::{self, Client, Message, service};
use crate::qrtr::{self, Addr, Event as QrtrEvent, Lookup, Service};
use crate::sim::{self, Pin};
use crate::sms::store::Store;
use crate::sms::{pdu, wms};
use crate::{apn, data, location, modem, network, nmea, resolved, voice, xtra};

const SETUP: &str = "/usr/lib/dmail/modem-setup";
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const SERVICES_TIMEOUT: Duration = Duration::from_secs(30);
const NEEDED: [u32; 8] = [
    service::DMS,
    service::UIM,
    service::NAS,
    service::WDS,
    service::WMS,
    service::DPM,
    service::WDA,
    service::VOICE,
];
/// Right after its services appear the modem answers some requests with
/// "not ready" for a moment: dmail asks again this often, for this long.
const READY_POLL: Duration = Duration::from_millis(500);
const READY_WAIT: Duration = Duration::from_secs(20);
/// This many modem crashes within `CRASH_WINDOW` and dmail gives up.
const CRASH_LIMIT: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(600);
/// Where the kernel lists remote processors.
const REMOTEPROC: &str = "/sys/class/remoteproc";
const ROUTE_METRIC: u32 = 10000;
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// How long the radio stays off when it restarts.
const RADIO_OFF: Duration = Duration::from_secs(2);
/// The modem's message format for GSM/UMTS point-to-point SMS.
const FORMAT_GW_PP: u8 = 6;
/// Reject causes after which the modem stops asking for packet service until
/// the radio cycles: 3GPP TS 24.301, 7, 8 and 14.
const PS_REFUSED: [u8; 3] = [7, 8, 14];
/// dmail's one GNSS session id.
const GNSS_SESSION: u8 = 1;
/// After a failed XTRA download or injection, the next try waits this long.
const XTRA_RETRY: Duration = Duration::from_secs(600);
/// Minimum interval between identical SetSystemSelectionPreference writes.
const VOICE_PREF_DEBOUNCE: Duration = Duration::from_secs(2);
/// Minimum interval between proactive secondary network refreshes triggered by
/// primary network or secondary signal indications.
const SECONDARY_REFRESH_DEBOUNCE: Duration = Duration::from_secs(5);
const FIVEGA_REFRESH_DEBOUNCE: Duration = Duration::from_secs(5);
const FIVEGA_HOLD_WINDOW: Duration = Duration::from_secs(25);
/// Hold VOICE_CENTRIC across the full 10-minute IMS registration attempt
/// (matching `ims::ATTEMPT` and DESIGN.md, VoLTE: after a dmail restart or a
/// refused bearer the modem waits 2, 3, then 5 minutes before sending
/// `DCM_ACTIVATE`, and only does so while kept `VOICE_CENTRIC`).
const IMS_VOICE_WAKE_WINDOW: Duration = Duration::from_secs(600);

#[cfg(test)]
fn voice_preference_for_ims(ims: Registration) -> network::VoicePreference {
    network::wanted_voice_preference(ims == Registration::Registered)
}

#[cfg(test)]
fn voice_preference_for_ims_at(
    ims: Registration,
    wake_until: Option<Instant>,
    now: Instant,
) -> network::VoicePreference {
    voice_preference_for_slot_at(ims, false, wake_until, now)
}

fn effective_slot_ims(ims: Registration, has_bearer: bool) -> Registration {
    if ims == Registration::Registered || has_bearer {
        Registration::Registered
    } else {
        ims
    }
}

fn voice_preference_for_slot_at(
    ims: Registration,
    has_bearer: bool,
    wake_until: Option<Instant>,
    now: Instant,
) -> network::VoicePreference {
    let wake_active = ims == Registration::Registering
        && wake_until.is_some_and(|until| now < until);
    network::wanted_voice_preference(
        ims == Registration::Registered || has_bearer || wake_active,
    )
}

fn should_send_voice_preference(
    last: Option<(Instant, network::VoicePreference)>,
    want: network::VoicePreference,
    now: Instant,
) -> bool {
    match last {
        Some((at, prev))
            if prev == want && now.saturating_duration_since(at) < VOICE_PREF_DEBOUNCE =>
        {
            false
        }
        _ => true,
    }
}

pub(crate) fn log(what: impl std::fmt::Display) {
    eprintln!("dmail: {what}");
}

fn qmi_error(what: &str) -> impl FnOnce(qmi::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

pub struct Daemon<'a> {
    pub ex: &'a LocalExecutor<'static>,
    pub bus: Bus,
    pub device: Device,
    pub store: Arc<Mutex<Store>>,
    pub state_dir: PathBuf,
    pub commands: Receiver<Command>,
    pub signals: Signals,
    pub settings: Settings,
    /// The bus names that want location, and NMEA readers as `nmea:N`.
    pub location: BTreeSet<String>,
    pub nmea: nmea::Feed,
}

enum Event {
    Uim(Message),
    Nas(Message),
    Nas2(Message),
    Wds(Message),
    Wds2(Message),
    Wms(Message),
    Wms2(Message),
    Voice(Message),
    Voice2(Message),
    PrimaryVoiceFlush,
    Gnss(Message),
    Ims(ImsReport),
    ImsWakeTimeout,
    SecImsWakeTimeout,
    /// The IPv4 routing table changed.
    Routes,
    Command(Command),
    ModemGone,
    Retry,
    Stop,
}

/// How one life of the modem ended.
pub(crate) enum End {
    Stop,
    ModemGone,
    /// Asked to start over.
    Restart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sim {
    Missing,
    Locked,
    Ready,
}

impl Daemon<'_> {
    /// Brings the modem up and follows it. A failure leaves State `failed`
    /// until the modem's services register anew, then dmail starts over.
    pub async fn run(mut self) -> Result<(), String> {
        if self.device.at.is_some() {
            return crate::at_daemon::run(self).await;
        }
        let mut crashes = VecDeque::new();
        loop {
            let reason = match self.life().await {
                Ok(End::Stop) => return Ok(()),
                Ok(End::Restart) => {
                    log("starting the modem over, as asked");
                    crashes.clear();
                    continue;
                }
                Ok(End::ModemGone) => {
                    log("the modem went away");
                    let now = Instant::now();
                    crashes.push_back(now);
                    crashes.retain(|&t| now.duration_since(t) < CRASH_WINDOW);
                    if crashes.len() < CRASH_LIMIT {
                        continue;
                    }
                    format!("the modem went away {CRASH_LIMIT} times in 10 minutes")
                }
                Err(e) => e,
            };
            log(format!("failed: {reason}"));
            let props = ModemProps {
                state: "failed".into(),
                last_reject: self.bus.last_reject(),
                ..ModemProps::starting(self.settings.sim_slot)
            };
            self.publish_modem(&props);
            self.publish_data("failed");
            self.bus
                .update_location(|p| *p = LocationProps::with_state("unavailable"));
            if !self.idle().await {
                return Ok(());
            }
            crashes.clear();
        }
    }

    /// After a failure: answers what it can until the modem's services
    /// register anew (true) or dmail is told to stop (false).
    async fn idle(&mut self) -> bool {
        enum Idle {
            Command(Command),
            Restarted,
            Stop,
        }
        let sit_port = self.device.sit.as_ref().map(|s| s.port.clone());
        let mut restarted = pin!(async move {
            match sit_port {
                Some(port) => crate::sit::life::port_appeared(&port).await,
                None => modem_restarted().await,
            }
        });
        loop {
            let commands = &self.commands;
            let signals = &mut self.signals;
            let next = future::or(
                future::or(
                    async { commands.recv().await.map_or(Idle::Stop, Idle::Command) },
                    async {
                        signals.next().await;
                        Idle::Stop
                    },
                ),
                async {
                    restarted.as_mut().await;
                    Idle::Restarted
                },
            );
            let command = match next.await {
                Idle::Command(command) => command,
                Idle::Restarted => {
                    log("the modem's services registered again: starting over");
                    return true;
                }
                Idle::Stop => return false,
            };
            match command {
                Command::UnlockPin(_, reply) => {
                    let _ = reply.try_send(Err(Error::NotReady("the modem failed".into())));
                }
                Command::SetData(enabled, reply) => {
                    self.settings.data_enabled = enabled;
                    self.save(config::DATA_ENABLED, enabled.into());
                    let _ = reply.try_send(Ok(()));
                    self.publish_data(if enabled { "failed" } else { "off" });
                }
                Command::SetRadioPower(powered, reply) => {
                    self.settings.radio_enabled = powered;
                    self.save(config::RADIO_ENABLED, powered.into());
                    let _ = reply.try_send(Ok(()));
                    let props = ModemProps {
                        state: if powered { "failed" } else { "off" }.into(),
                        radio_powered: powered,
                        ..ModemProps::starting(self.settings.sim_slot)
                    };
                    self.publish_modem(&props);
                }
                Command::Restart(reply) => {
                    let _ = reply.try_send(Ok(()));
                    log("starting the modem over, as asked");
                    return true;
                }
                Command::Reconnect(reply) | Command::RestartRadio(reply) => {
                    let _ = reply.try_send(Err(Error::NotReady("the modem failed".into())));
                }
                Command::SetSimSlot(slot, reply) => {
                    self.set_sim_slot(slot);
                    let _ = reply.try_send(Ok(()));
                    let props = ModemProps {
                        state: "failed".into(),
                        ..ModemProps::starting(slot)
                    };
                    self.publish_modem(&props);
                }
                Command::SetDeliveryReports(enabled, reply) => {
                    self.set_delivery_reports(enabled, reply).await;
                }
                Command::Send(peer, text, reply) => {
                    let id = match self.store.lock().unwrap().add_outgoing_on_slot(
                        &peer,
                        &text,
                        now(),
                        self.settings.sim_slot,
                    ) {
                        Ok(id) => id,
                        Err(e) => {
                            let _ =
                                reply.try_send(Err(Error::Failed(format!("message store: {e}"))));
                            continue;
                        }
                    };
                    let _ = reply.try_send(Ok(id));
                    fail_send(&self.bus, &self.store, id).await;
                }
                Command::SendOnSlot(_, _, _, reply) => {
                    let _ = reply.try_send(Err(Error::NotReady("the modem failed".into())));
                }
                Command::Dial(_, reply) | Command::DialOnSlot(_, _, reply) => {
                    let _ = reply.try_send(Err(Error::NotReady("the modem failed".into())));
                }
                Command::Answer(_, reply)
                | Command::Hangup(_, reply)
                | Command::SendDtmf(_, _, reply)
                | Command::Hold(_, _, reply)
                | Command::LocationStart(_, reply) => {
                    let _ = reply.try_send(Err(Error::NotReady("the modem failed".into())));
                }
                Command::LocationStop(name, reply) => {
                    self.location.remove(&name);
                    let _ = reply.try_send(Ok(()));
                }
                Command::NameLost(name) => {
                    self.location.remove(&name);
                }
            }
        }
    }

    pub(crate) fn save(&self, name: &str, value: u8) {
        if let Err(e) = config::save(&self.state_dir, name, value) {
            log(format!("saving {name}: {e}"));
        }
    }

    pub(crate) fn set_sim_slot(&mut self, slot: u8) {
        self.settings.sim_slot = slot;
        self.save(config::SIM_SLOT, slot);
    }

    pub(crate) async fn set_delivery_reports(&mut self, enabled: bool, reply: Reply) {
        self.settings.delivery_reports = enabled;
        self.save(config::DELIVERY_REPORTS, enabled.into());
        let _ = reply.try_send(Ok(()));
        self.bus.publish_delivery_reports(enabled);
    }

    /// Publishes Data1's state, with the switch; any state but `connected`
    /// clears the session's details. Off and failed wait for no retry.
    pub(crate) fn publish_data(&self, state: &str) {
        self.update_data(|p| {
            p.state = state.into();
            if state != "connected" {
                p.end_session();
            }
            if state == "off" || state == "failed" {
                p.retry_at = 0;
            }
        });
    }

    pub(crate) fn update_data(&self, change: impl FnOnce(&mut bus::DataProps)) {
        let enabled = self.settings.data_enabled;
        self.bus.update_data(|p| {
            p.enabled = enabled;
            change(p);
        });
    }

    pub(crate) fn publish_modem(&self, props: &ModemProps) {
        self.bus.publish_modem(props);
    }

    /// One life of the modem, from bringing it up to it going away or dmail
    /// stopping.
    async fn life(&mut self) -> Result<End, String> {
        match self.device.sit.clone() {
            Some(sit) => self.life_sit(sit).await,
            None => self.life_qmi().await,
        }
    }

    /// One life of a QMI modem.
    async fn life_qmi(&mut self) -> Result<End, String> {
        let mut props = ModemProps {
            last_reject: self.bus.last_reject(),
            radio_powered: self.settings.radio_enabled,
            state: if self.settings.radio_enabled {
                "starting"
            } else {
                "off"
            }
            .into(),
            ..ModemProps::starting(self.settings.sim_slot)
        };
        self.publish_modem(&props);
        run_setup().await?;
        let (lookup, found) = wait_services().await?;
        let client = |id: u32| -> Result<Rc<Client>, String> {
            Client::new(found[&id])
                .map(Rc::new)
                .map_err(|e| format!("QMI client: {e}"))
        };
        let m = Modem {
            dms: client(service::DMS)?,
            uim: client(service::UIM)?,
            nas: client(service::NAS)?,
            wds: client(service::WDS)?,
            wms: client(service::WMS)?,
            dpm: client(service::DPM)?,
            wda: client(service::WDA)?,
            voice: client(service::VOICE)?,
        };
        let addrs = ServiceAddrs {
            nas: found[&service::NAS],
            wds: found[&service::WDS],
            wms: found[&service::WMS],
            voice: found[&service::VOICE],
        };
        // Watched from here on: the modem can go away while it comes up.
        let (tx, rx) = async_channel::unbounded();
        let watch = watch_services(self.ex, lookup, found, tx.clone());
        let crash = watch_crash(self.ex, tx.clone());
        let gone = async {
            let _ = rx.recv().await;
            Ok(false)
        };
        let radio_enabled = self.settings.radio_enabled;
        let up = async {
            when_ready(|| configure(&m, radio_enabled))
                .await
                .map(|()| true)
                .map_err(|(step, e)| format!("{step}: {e}"))
        };
        if !future::or(up, gone).await? {
            return Ok(End::ModemGone);
        }

        let mut tasks = vec![
            forward(self.ex, m.uim.clone(), Event::Uim, tx.clone()),
            forward(self.ex, m.nas.clone(), Event::Nas, tx.clone()),
            forward(self.ex, m.wds.clone(), Event::Wds, tx.clone()),
            forward(self.ex, m.wms.clone(), Event::Wms, tx.clone()),
            forward(self.ex, m.voice.clone(), Event::Voice, tx.clone()),
            watch,
            crash,
        ];
        let ims_tx = tx.clone();
        let events = tx.clone();
        match RouteWatch::new() {
            Ok(routes) => tasks.push(watch_routes(self.ex, routes, tx)),
            Err(e) => log(format!("following routes: {e}")),
        }
        let mut life = Life {
            m,
            addrs,
            netlink: Netlink::new().map_err(|e| format!("rtnetlink: {e}"))?,
            endpoint: self.device.endpoint()?,
            primary_slot: self.settings.sim_slot,
            sim: Sim::Missing,
            primary_net: SlotNet::default(),
            secondary: None,
            secondary_calls: Vec::new(),
            pending_primary_voice: None,
            _pending_primary_voice_task: None,
            recent_secondary_ended: Vec::new(),
            secondary_refresh_at: None,
            fivega_refresh_at: None,
            wds2: None,
            attached: false,
            port_ready: false,
            apn: None,
            session: None,
            retry: FIRST_RETRY,
            retry_at: None,
            refused: false,
            dns: Vec::new(),
            dns_default: None,
            calls: Vec::new(),
            ims: Registration::Off,
            ims_has_bearer: false,
            ims_wake_until: None,
            _ims_wake_task: None,
            voice_pref_sent: None,
            sec_ims: Registration::Off,
            sec_ims_has_bearer: false,
            sec_ims_wake_until: None,
            _sec_ims_wake_task: None,
            sec_voice_pref_sent: None,
            ims_wake_tx: None,
            shown: None,
            gnss: None,
            events,
            _tasks: tasks,
        };
        life.find_gnss(self).await;

        // A SIM that cannot be opened yet is tried again on its next status
        // indication.
        if let Err(e) = life.open_sim(self, &mut props).await {
            log(e);
        }
        if life.sim == Sim::Ready {
            life.read_number(&mut props).await;
        }
        life.refresh_network(self, &mut props).await;
        life.refresh_secondary_network(self, &mut props).await;
        if life.sim == Sim::Ready {
            let slot = life.primary_slot;
            let wms = life.m.wms.clone();
            life.import_stored(self, &wms, slot).await;
        }
        life.connect(self).await;
        if let Some(task) = life.start_ims(self, ims_tx).await {
            life._tasks.push(task);
        }
        // Calls already running when dmail started.
        match voice::calls(&life.m.voice).await {
            Ok(calls) => life.update_calls(self, calls).await,
            Err(e) => log(format!("calls: {e}")),
        }

        let end = loop {
            let commands = &self.commands;
            let signals = &mut self.signals;
            let retry_at = life.retry_at;
            let event = future::or(
                future::or(
                    async { rx.recv().await.unwrap_or(Event::ModemGone) },
                    async { commands.recv().await.map_or(Event::Stop, Event::Command) },
                ),
                future::or(
                    async {
                        signals.next().await;
                        Event::Stop
                    },
                    async {
                        match retry_at {
                            Some(at) => Timer::at(at).await,
                            None => future::pending::<Instant>().await,
                        };
                        Event::Retry
                    },
                ),
            );
            match event.await {
                Event::Uim(msg) => life.on_uim(self, &mut props, msg).await,
                Event::Nas(msg) => life.on_nas(self, &mut props, msg).await,
                Event::Nas2(msg) => life.on_nas_secondary(self, &mut props, msg).await,
                Event::Wds(msg) => life.on_wds(self, msg).await,
                Event::Wds2(msg) => life.on_wds_secondary(self, msg).await,
                Event::Wms(msg) => life.on_wms(self, msg).await,
                Event::Wms2(msg) => life.on_wms_secondary(self, msg).await,
                Event::Voice(msg) => life.on_voice(self, msg).await,
                Event::Voice2(msg) => life.on_voice_secondary(self, msg).await,
                Event::PrimaryVoiceFlush => life.flush_pending_primary_voice(self).await,
                Event::Gnss(msg) => life.on_gnss(self, msg).await,
                Event::Ims(rep) => life.on_ims_report(self, &mut props, rep).await,
                Event::ImsWakeTimeout => life.hold_voice_preference().await,
                Event::SecImsWakeTimeout => {
                    life.hold_secondary_voice_preference().await;
                    life.sync_modem_props(self, &mut props);
                }
                Event::Routes => life.follow_routes(self).await,
                Event::Command(Command::Restart(reply)) => {
                    if !life.calls.is_empty() || !life.secondary_calls.is_empty() {
                        let _ = reply.try_send(Err(Error::NotReady("a call is on".into())));
                        continue;
                    }
                    let _ = reply.try_send(Ok(()));
                    break End::Restart;
                }
                Event::Command(c) => life.on_command(self, &mut props, c).await,
                Event::Retry => {
                    life.retry_at = None;
                    life.connect(self).await;
                }
                Event::ModemGone => break End::ModemGone,
                Event::Stop => break End::Stop,
            }
        };
        // A modem that went away took the session, and leaves nothing to lock.
        if !matches!(end, End::ModemGone) {
            life.stop_gnss().await;
        }
        self.bus
            .update_location(|p| *p = LocationProps::with_state("unavailable"));
        life.end_session().await;
        // The modem's calls went with it.
        life.clear_all_calls(self).await;
        self.publish_data(if self.settings.data_enabled {
            "connecting"
        } else {
            "off"
        });
        Ok(end)
    }
}

/// The usim on the SIM in `slot` (1-based) among `cards`, if there is one.
fn slot_usim(cards: &[sim::Card], slot: u8) -> Option<sim::App> {
    cards
        .get(usize::from(slot).wrapping_sub(1))
        .filter(|card| card.state == sim::CARD_PRESENT)
        .and_then(|card| card.usim().cloned())
}

/// Which physical slots should occupy the primary and secondary GW sessions.
/// Preserves an existing valid dual-SIM mapping so switching the default data
/// slot never tears down either standby subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SimPlan {
    primary_slot: u8,
    secondary_slot: Option<u8>,
}

fn plan_sim_sessions(
    cards: &[sim::Card],
    current_primary: Option<u8>,
    current_secondary: Option<u8>,
    preferred_slot: u8,
) -> Option<SimPlan> {
    let present: Vec<u8> = cards
        .iter()
        .enumerate()
        .filter(|(_, c)| c.state == sim::CARD_PRESENT && c.usim().is_some())
        .map(|(i, _)| (i + 1) as u8)
        .collect();
    match present.as_slice() {
        [] => None,
        [only] => Some(SimPlan {
            primary_slot: *only,
            secondary_slot: None,
        }),
        _ => {
            if let (Some(p), Some(s)) = (current_primary, current_secondary)
                && p != s
                && present.contains(&p)
                && present.contains(&s)
            {
                return Some(SimPlan {
                    primary_slot: p,
                    secondary_slot: Some(s),
                });
            }
            let primary_slot = if present.contains(&preferred_slot) {
                preferred_slot
            } else {
                present[0]
            };
            let secondary_slot = present.iter().copied().find(|&s| s != primary_slot);
            Some(SimPlan {
                primary_slot,
                secondary_slot,
            })
        }
    }
}

/// Runs `attempt` until the modem is ready for it. While the modem answers
/// that it is not ready yet, dmail asks again every `READY_POLL` for at most
/// `READY_WAIT`; any other error ends it. Errors carry the step that failed.
async fn when_ready<T, F>(mut attempt: impl FnMut() -> F) -> Result<T, (&'static str, qmi::Error)>
where
    F: Future<Output = Result<T, (&'static str, qmi::Error)>>,
{
    let start = Instant::now();
    let mut last = None;
    loop {
        match attempt().await {
            Err((step, e)) if e.not_ready() && start.elapsed() < READY_WAIT => {
                let seen = Some((step, e.to_string()));
                if seen != last {
                    log(format!("{step}: {e}, the modem is not ready yet"));
                    last = seen;
                }
                Timer::after(READY_POLL).await;
            }
            Ok(value) => {
                if let Some((step, _)) = last {
                    let waited = start.elapsed().as_secs_f32();
                    log(format!("{step}: ready after {waited:.1} s"));
                }
                return Ok(value);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Puts the modem online (or low power when radio is disabled) and asks for
/// the indications dmail follows. Every step is safe to repeat.
async fn configure(m: &Modem, radio_enabled: bool) -> Result<(), (&'static str, qmi::Error)> {
    let mode = modem::operating_mode(&m.dms)
        .await
        .map_err(|e| ("operating mode", e))?;
    if radio_enabled && mode != modem::ONLINE {
        modem::set_online(&m.dms)
            .await
            .map_err(|e| ("going online", e))?;
    } else if !radio_enabled && mode == modem::ONLINE {
        modem::set_low_power(&m.dms)
            .await
            .map_err(|e| ("going low power", e))?;
    }
    // Until IMS registers: see DESIGN.md, Boot, step 4.
    let want = network::wanted_voice_preference(false);
    network::set_voice_preference(&m.nas, &want)
        .await
        .map_err(|e| ("voice preference", e))?;
    log(format!(
        "voice preference: {} (until power cycle)",
        network::voice_preference_text(&want),
    ));
    network::report_changes(&m.nas)
        .await
        .map_err(|e| ("NAS indications", e))?;
    voice::report_calls(&m.voice)
        .await
        .map_err(|e| ("call events", e))?;
    wms::report_new_messages(&m.wms)
        .await
        .map_err(|e| ("SMS events", e))?;
    sim::report_status(&m.uim)
        .await
        .map_err(|e| ("SIM events", e))
}

/// What the usim's PIN1 state means; None while it settles.
fn sim_state(usim: &sim::App) -> Option<Sim> {
    match usim.pin1 {
        Pin::NotInitialized => None,
        Pin::Required | Pin::Blocked | Pin::PermanentlyBlocked => Some(Sim::Locked),
        _ => Some(Sim::Ready),
    }
}

/// A call the modem lists, as dmail follows it.
#[derive(Clone)]
pub(crate) struct Tracked {
    pub(crate) call: voice::Call,
    /// Unix times it first showed and connected (0 until then).
    pub(crate) started: i64,
    pub(crate) connected: i64,
    /// Turned down here, with Hangup while it rang.
    pub(crate) declined: bool,
}

/// High bit reserved in exposed D-Bus call IDs for the secondary QMI voice
/// subscription so primary and secondary 1-based modem call IDs never collide.
pub(crate) const SECONDARY_CALL_ID_BIT: u8 = 0x80;

fn try_exposed_call_id(raw_id: u8, is_secondary: bool) -> Option<u8> {
    if raw_id == 0 || raw_id >= SECONDARY_CALL_ID_BIT {
        return None;
    }
    Some(if is_secondary {
        raw_id | SECONDARY_CALL_ID_BIT
    } else {
        raw_id
    })
}

pub(crate) fn encode_call_id(raw_id: u8, is_secondary: bool) -> Result<u8, Error> {
    try_exposed_call_id(raw_id, is_secondary)
        .ok_or_else(|| Error::Failed(format!("unsupported modem call id {raw_id}")))
}

pub(crate) fn decode_call_id(exposed_id: u8) -> (bool, u8) {
    if exposed_id & SECONDARY_CALL_ID_BIT != 0 {
        (true, exposed_id & !SECONDARY_CALL_ID_BIT)
    } else {
        (false, exposed_id)
    }
}

fn resolve_call_target(
    primary_calls: &[Tracked],
    secondary_calls: &[Tracked],
    has_secondary: bool,
    exposed_id: u8,
    allow_fallback: bool,
) -> Result<(bool, u8), Error> {
    if let Some(t) = primary_calls
        .iter()
        .find(|t| try_exposed_call_id(t.call.id, false) == Some(exposed_id))
    {
        return Ok((false, t.call.id));
    }
    if has_secondary
        && let Some(t) = secondary_calls
            .iter()
            .find(|t| try_exposed_call_id(t.call.id, true) == Some(exposed_id))
    {
        return Ok((true, t.call.id));
    }
    if !allow_fallback {
        return Err(Error::InvalidArgs(format!("no call {exposed_id}")));
    }
    // Right after Dial returns, the call may not have appeared in
    // ALL_CALL_STATUS_IND yet: fall back only for Hangup.
    let (is_secondary, raw_id) = decode_call_id(exposed_id);
    if raw_id == 0 || (is_secondary && !has_secondary) {
        return Err(Error::InvalidArgs(format!("no call {exposed_id}")));
    }
    Ok((is_secondary, raw_id))
}

fn resolve_default_send_target(
    default_slot: u8,
    primary_slot: u8,
    secondary_slot: Option<u8>,
) -> (bool, u8) {
    if let Some(sec_slot) = secondary_slot
        && sec_slot == default_slot
    {
        (true, sec_slot)
    } else {
        (false, primary_slot)
    }
}

struct PrimaryChangePlan {
    primary_calls: Vec<Tracked>,
    secondary_calls: Vec<Tracked>,
    ended_primary: Vec<Tracked>,
    ended_secondary: Vec<Tracked>,
    swapped_net: bool,
}

fn reconcile_primary_slot_change(
    old_primary_slot: u8,
    old_secondary_slot: Option<u8>,
    new_primary_slot: u8,
    new_secondary_slot: Option<u8>,
    primary_calls: Vec<Tracked>,
    secondary_calls: Vec<Tracked>,
) -> PrimaryChangePlan {
    if old_primary_slot == new_primary_slot {
        return PrimaryChangePlan {
            primary_calls,
            secondary_calls,
            ended_primary: Vec::new(),
            ended_secondary: Vec::new(),
            swapped_net: false,
        };
    }
    if old_secondary_slot == Some(new_primary_slot) {
        if new_secondary_slot == Some(old_primary_slot) {
            // Pure physical swap between active primary and secondary slots.
            return PrimaryChangePlan {
                primary_calls: secondary_calls,
                secondary_calls: primary_calls,
                ended_primary: Vec::new(),
                ended_secondary: Vec::new(),
                swapped_net: true,
            };
        }
        // Old primary disappeared; former secondary is promoted to primary.
        return PrimaryChangePlan {
            primary_calls: secondary_calls,
            secondary_calls: Vec::new(),
            ended_primary: primary_calls,
            ended_secondary: Vec::new(),
            swapped_net: true,
        };
    }
    // Unrelated re-initialization: end stale calls on both old slots.
    PrimaryChangePlan {
        primary_calls: Vec::new(),
        secondary_calls: Vec::new(),
        ended_primary: primary_calls,
        ended_secondary: secondary_calls,
        swapped_net: false,
    }
}

fn has_active_call(calls: &[Tracked]) -> bool {
    calls.iter().any(|t| t.call.state != voice::State::Ended)
}

fn is_emergency_number(number: &str) -> bool {
    matches!(
        number,
        "112" | "911" | "110" | "119" | "120" | "122" | "999" | "000"
    )
}

fn check_slot_for_action(
    radio_enabled: bool,
    target_slot: u8,
    primary_slot: u8,
    primary_sim: Sim,
    primary_state: &str,
    secondary: Option<(u8, Sim, &str)>,
    allow_emergency: bool,
) -> Result<bool, Error> {
    bus::validate_sim_slot(target_slot)?;
    if !radio_enabled {
        return Err(Error::NotReady("the radio is off".into()));
    }
    let (is_secondary, sim, state) = if target_slot == primary_slot {
        (false, primary_sim, primary_state)
    } else if let Some((sec_slot, sec_sim, sec_state)) = secondary
        && sec_slot == target_slot
    {
        (true, sec_sim, sec_state)
    } else {
        return Err(Error::NotReady(format!("SIM {target_slot} is not present")));
    };
    match sim {
        Sim::Missing => return Err(Error::NotReady(format!("SIM {target_slot} is not present"))),
        Sim::Locked if !allow_emergency => {
            return Err(Error::NotReady(format!("SIM {target_slot} is locked")));
        }
        Sim::Locked | Sim::Ready => {}
    }
    if !allow_emergency && state != "registered" {
        return Err(Error::NotReady(format!(
            "SIM {target_slot} is not registered"
        )));
    }
    Ok(is_secondary)
}

fn check_dial_dsds_conflict(
    is_secondary: bool,
    primary_slot: u8,
    primary_calls: &[Tracked],
    secondary_slot: Option<u8>,
    secondary_calls: &[Tracked],
) -> Result<(), Error> {
    if is_secondary {
        if has_active_call(primary_calls) {
            return Err(Error::NotReady(format!(
                "SIM {primary_slot} already has an active call"
            )));
        }
    } else if has_active_call(secondary_calls) {
        let other = secondary_slot.unwrap_or(2);
        return Err(Error::NotReady(format!(
            "SIM {other} already has an active call"
        )));
    }
    Ok(())
}

fn try_bus_call_exposed(t: &Tracked, is_secondary: bool) -> Option<bus::Call> {
    let id = try_exposed_call_id(t.call.id, is_secondary)?;
    let direction = if t.call.incoming { "in" } else { "out" };
    Some((
        id,
        t.call.number.clone(),
        direction.into(),
        t.call.state.as_str().into(),
        t.connected,
    ))
}

fn build_calls_snapshot(
    primary: &[Tracked],
    primary_slot: u8,
    secondary: &[Tracked],
    secondary_slot: u8,
) -> (Vec<bus::Call>, Vec<(u8, u8)>) {
    let mut calls = Vec::with_capacity(primary.len() + secondary.len());
    let mut slots = Vec::with_capacity(primary.len() + secondary.len());
    for t in primary {
        if let Some(c) = try_bus_call_exposed(t, false) {
            slots.push((c.0, primary_slot));
            calls.push(c);
        }
    }
    for t in secondary {
        if let Some(c) = try_bus_call_exposed(t, true) {
            slots.push((c.0, secondary_slot));
            calls.push(c);
        }
    }
    (calls, slots)
}

fn call_error(e: qmi::Error) -> Error {
    Error::Failed(format!("the modem refused: {e}"))
}

/// Puts a call that ended in the log, and announces it.
fn log_call_on_slot(d: &Daemon<'_>, t: &Tracked, slot: u8) {
    let outcome = match (t.call.incoming, t.connected != 0, t.declined) {
        (_, true, _) => "answered",
        (true, false, true) => "declined",
        (true, false, false) => "missed",
        (false, false, _) => "unanswered",
    };
    let times = (t.started, t.connected, now());
    let logged = d
        .store
        .lock()
        .unwrap()
        .log_call_on_slot(&t.call.number, t.call.incoming, outcome, times, slot);
    match logged {
        Ok(id) => d.bus.call_logged(id),
        Err(e) => log(format!("logging call {}: {e}", t.call.id)),
    }
}

const MIRROR_GUARD_WINDOW: Duration = Duration::from_secs(3);
/// Brief hold for brand-new calls arriving on the unbound primary `VOICE`
/// socket while DSDS secondary standby is active: secondary-SIM calls are
/// broadcast to both sockets within a few milliseconds, so holding 80 ms lets
/// `Event::Voice2` claim the call first without ever flashing a fake SIM 1
/// banner or duplicate call-log entry.
const PRIMARY_VOICE_DEBOUNCE: Duration = Duration::from_millis(80);

/// Whether a call reported on the primary `VOICE` socket is a duplicate
/// broadcast of a call owned by the explicitly-bound secondary `VOICE` socket.
/// Matches by modem call ID and compatible number (tolerating the brief
/// VoLTE `Dialing` -> `Incoming` direction flip during setup).
fn is_mirrored_secondary_call(pri: &voice::Call, sec: &voice::Call) -> bool {
    pri.id == sec.id
        && (pri.number == sec.number || pri.number.is_empty() || sec.number.is_empty())
        && (pri.incoming == sec.incoming
            || matches!(pri.state, voice::State::Dialing | voice::State::Incoming)
                && matches!(sec.state, voice::State::Dialing | voice::State::Incoming))
}

fn filter_primary_mirrored_calls(
    listed: Vec<voice::Call>,
    secondary_calls: &[Tracked],
    recent_secondary_ended: &[(Instant, voice::Call)],
    at: Instant,
) -> Vec<voice::Call> {
    if secondary_calls.is_empty() && recent_secondary_ended.is_empty() {
        return listed;
    }
    listed
        .into_iter()
        .filter(|c| {
            let live_mirror = secondary_calls
                .iter()
                .any(|sec| is_mirrored_secondary_call(c, &sec.call));
            let ended_mirror = recent_secondary_ended.iter().any(|(ended_at, sec)| {
                at.saturating_duration_since(*ended_at) <= MIRROR_GUARD_WINDOW
                    && is_mirrored_secondary_call(c, sec)
            });
            !live_mirror && !ended_mirror
        })
        .collect()
}

/// Whether a primary `ALL_CALL_STATUS_IND` should be held for
/// `PRIMARY_VOICE_DEBOUNCE` so an immediately-following `Event::Voice2` can
/// claim a secondary-SIM call before anything is published on D-Bus.
fn should_debounce_primary_voice(
    has_secondary: bool,
    primary_calls: &[Tracked],
    filtered: &[voice::Call],
) -> bool {
    has_secondary
        && primary_calls.is_empty()
        && filtered.iter().any(|c| c.state != voice::State::Ended)
}

fn strip_pending_primary_mirrors(
    pending: &mut Option<Vec<voice::Call>>,
    secondary_listed: &[voice::Call],
) -> bool {
    let active_sec: Vec<&voice::Call> = secondary_listed
        .iter()
        .filter(|c| c.state != voice::State::Ended)
        .collect();
    let Some(list) = pending.as_mut() else {
        return false;
    };
    if active_sec.is_empty() {
        return false;
    }
    let before = list.len();
    list.retain(|pri| !active_sec.iter().any(|sec| is_mirrored_secondary_call(pri, sec)));
    let removed = list.len() != before;
    if list.is_empty() {
        *pending = None;
    }
    removed
}

fn strip_tracked_primary_mirrors(
    primary_calls: &mut Vec<Tracked>,
    secondary_listed: &[voice::Call],
    now_unix: i64,
) -> bool {
    let active_sec: Vec<&voice::Call> = secondary_listed
        .iter()
        .filter(|c| c.state != voice::State::Ended)
        .collect();
    if active_sec.is_empty() || primary_calls.is_empty() {
        return false;
    }
    let before = primary_calls.len();
    primary_calls.retain(|pri| {
        !(pri.started.abs_diff(now_unix) <= 5
            && active_sec
                .iter()
                .any(|sec| is_mirrored_secondary_call(&pri.call, sec)))
    });
    primary_calls.len() != before
}

/// Takes the modem's list of calls: publishes Voice1.Calls, and logs each
/// call that ended or left the list, with CallEnded.
pub(crate) fn update_calls(d: &Daemon<'_>, calls: &mut Vec<Tracked>, listed: Vec<voice::Call>) {
    let _ = update_calls_list(d, calls, listed, false, 1, &[], 2);
}

fn update_calls_list(
    d: &Daemon<'_>,
    calls: &mut Vec<Tracked>,
    listed: Vec<voice::Call>,
    is_secondary: bool,
    slot: u8,
    other_calls: &[Tracked],
    other_slot: u8,
) -> Vec<Tracked> {
    let mut kept = Vec::new();
    let mut ended = Vec::new();
    for mut call in listed {
        let Some(exposed) = try_exposed_call_id(call.id, is_secondary) else {
            log(format!(
                "sim {slot} call {}: ignored out-of-range id",
                call.id
            ));
            continue;
        };
        let was = calls.iter().find(|t| t.call.id == call.id);
        if call.number.is_empty() {
            call.number = was.map(|t| t.call.number.clone()).unwrap_or_default();
        }
        let mut connected = was.map_or(0, |t| t.connected);
        if connected == 0 && call.state == voice::State::Active {
            connected = now();
        }
        if was.map(|t| t.call.state) != Some(call.state) {
            log(format!("sim {slot} call {exposed}: {}", call.state.as_str()));
        }
        let tracked = Tracked {
            started: was.map_or_else(now, |t| t.started),
            connected,
            declined: was.is_some_and(|t| t.declined),
            call,
        };
        match tracked.call.state {
            voice::State::Ended if was.is_some() => ended.push(tracked),
            voice::State::Ended => {}
            _ => kept.push(tracked),
        }
    }
    for t in calls.iter() {
        let gone = |list: &[Tracked]| list.iter().all(|k| k.call.id != t.call.id);
        if gone(&kept) && gone(&ended) {
            if let Some(exposed) = try_exposed_call_id(t.call.id, is_secondary) {
                log(format!("sim {slot} call {exposed}: ended"));
            }
            ended.push(t.clone());
        }
    }
    *calls = kept;
    let (all, slots) = if is_secondary {
        build_calls_snapshot(other_calls, other_slot, calls, slot)
    } else {
        build_calls_snapshot(calls, slot, other_calls, other_slot)
    };
    d.bus.publish_calls_with_slots(all, slots);
    for t in &ended {
        if let Some(call) = try_bus_call_exposed(t, is_secondary) {
            d.bus.call_ended(&call);
        }
        log_call_on_slot(d, t, slot);
    }
    ended
}

pub(crate) async fn fail_send(bus: &Bus, store: &Mutex<Store>, id: u64) {
    if let Err(e) = store.lock().unwrap().set_state(id, "failed") {
        log(format!("SMS {id}: {e}"));
    }
    bus.message_changed(id, "failed");
}

/// Runs the device's `modem-setup`, if it has one.
pub(crate) async fn run_setup() -> Result<(), String> {
    if !Path::new(SETUP).exists() {
        return Ok(());
    }
    let mut child = std::process::Command::new(SETUP)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("{SETUP}: {e}"))?;
    let pid = child.id() as libc::pid_t;
    let wait = blocking::unblock(move || child.wait());
    let timeout = async {
        Timer::after(SETUP_TIMEOUT).await;
        None
    };
    match future::or(async { Some(wait.await) }, timeout).await {
        Some(Ok(status)) if status.success() => Ok(()),
        Some(Ok(status)) => Err(format!("modem-setup: {status}")),
        Some(Err(e)) => Err(format!("modem-setup: {e}")),
        None => {
            // SAFETY: plain kill(2). The waiting thread still holds the child,
            // so the pid cannot have been reused.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            Err(format!(
                "modem-setup still running after {} s",
                SETUP_TIMEOUT.as_secs()
            ))
        }
    }
}

/// Waits until every service dmail uses is up. Returns the lookup, which keeps
/// reporting, and the services found, the lowest instance of each.
async fn wait_services() -> Result<(Lookup, HashMap<u32, Addr>), String> {
    let lookup = Lookup::new(0)
        .await
        .map_err(|e| format!("QRTR lookup: {e}"))?;
    let deadline = Instant::now() + SERVICES_TIMEOUT;
    let mut found: HashMap<u32, Service> = HashMap::new();
    while found.len() < NEEDED.len() {
        let timeout = async {
            Timer::at(deadline).await;
            None
        };
        match future::or(async { Some(lookup.next().await) }, timeout).await {
            Some(Ok(QrtrEvent::Up(s))) if NEEDED.contains(&s.id) => {
                if found.get(&s.id).is_none_or(|old| s.instance < old.instance) {
                    found.insert(s.id, s);
                }
            }
            Some(Ok(QrtrEvent::Down(s))) => found.retain(|_, old| old.addr != s.addr),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(format!("QRTR lookup: {e}")),
            None => {
                let missing: Vec<_> = NEEDED
                    .iter()
                    .filter(|id| !found.contains_key(id))
                    .map(|&id| service::name(id).unwrap_or("?"))
                    .collect();
                return Err(format!(
                    "modem services missing after {} s: {}",
                    SERVICES_TIMEOUT.as_secs(),
                    missing.join(", ")
                ));
            }
        }
    }
    let found = found.into_iter().map(|(id, s)| (id, s.addr)).collect();
    Ok((lookup, found))
}

/// Resolves when a service dmail uses registers after the first listing:
/// the modem started again, by kernel recovery or by hand. Never resolves if
/// the name service cannot be followed.
async fn modem_restarted() {
    let lookup = match Lookup::new(0).await {
        Ok(lookup) => lookup,
        Err(e) => {
            log(format!("QRTR lookup: {e}"));
            return future::pending().await;
        }
    };
    let mut listed = false;
    loop {
        match lookup.next().await {
            Ok(QrtrEvent::Listed) => listed = true,
            Ok(QrtrEvent::Up(s)) if listed && NEEDED.contains(&s.id) => return,
            Ok(_) => {}
            Err(e) => {
                log(format!("QRTR lookup: {e}"));
                return future::pending().await;
            }
        }
    }
}

/// Passes a client's indications on as events.
fn forward(
    ex: &LocalExecutor<'static>,
    client: Rc<Client>,
    wrap: fn(Message) -> Event,
    tx: Sender<Event>,
) -> Task<()> {
    ex.spawn(async move {
        loop {
            let event = match client.indication().await {
                Ok(msg) => wrap(msg),
                Err(e) => {
                    log(format!("QMI socket: {e}"));
                    Event::ModemGone
                }
            };
            let gone = matches!(event, Event::ModemGone);
            if tx.send(event).await.is_err() || gone {
                return;
            }
        }
    })
}

/// Passes a secondary subscription client's indications on; socket errors
/// are logged without tearing down the primary modem life.
fn forward_secondary(
    ex: &LocalExecutor<'static>,
    client: Rc<Client>,
    wrap: fn(Message) -> Event,
    tx: Sender<Event>,
) -> Task<()> {
    ex.spawn(async move {
        loop {
            let event = match client.indication().await {
                Ok(msg) => wrap(msg),
                Err(e) => {
                    log(format!("DSDS secondary QMI socket: {e}"));
                    return;
                }
            };
            if tx.send(event).await.is_err() {
                return;
            }
        }
    })
}

/// Reports the modem going away: any service dmail uses leaving.
fn watch_services(
    ex: &LocalExecutor<'static>,
    lookup: Lookup,
    found: HashMap<u32, Addr>,
    tx: Sender<Event>,
) -> Task<()> {
    ex.spawn(async move {
        loop {
            match lookup.next().await {
                Ok(QrtrEvent::Down(s)) if found.get(&s.id) == Some(&s.addr) => break,
                Ok(_) => {}
                Err(e) => {
                    log(format!("QRTR lookup: {e}"));
                    break;
                }
            }
        }
        let _ = tx.send(Event::ModemGone).await;
    })
}

/// The remote processor named `modem` under `class`, if there is one.
fn modem_remoteproc(class: &Path) -> Option<PathBuf> {
    std::fs::read_dir(class)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|p| std::fs::read_to_string(p.join("name")).is_ok_and(|n| n.trim() == "modem"))
}

/// Reports the modem crashing. modem-setup turns kernel recovery off, and
/// the kernel then leaves a crashed modem's services registered: QRTR never
/// reports them leaving, so watch_services alone would wait forever. The
/// remoteproc's state says `crashed` instead, and the kernel notifies the
/// attribute when it changes, so a thread sleeps in poll() on it until then.
/// A modem without a remoteproc is followed through QRTR only.
fn watch_crash(ex: &LocalExecutor<'static>, tx: Sender<Event>) -> Task<()> {
    ex.spawn(async move {
        let Some(rproc) = modem_remoteproc(Path::new(REMOTEPROC)) else {
            return;
        };
        // Dropped with this task, when the modem's life ends another way:
        // it wakes the thread, which then returns.
        let cancel = match Cancel::new() {
            Ok(cancel) => cancel,
            Err(e) => {
                log(format!("following the modem's state: {e}"));
                return;
            }
        };
        let fd = cancel.0.clone();
        let state = rproc.join("state");
        match blocking::unblock(move || wait_crashed(&state, &fd)).await {
            Ok(true) => {
                log("the modem crashed");
                let _ = tx.send(Event::ModemGone).await;
            }
            Ok(false) => {}
            Err(e) => log(format!("following the modem's state: {e}")),
        }
        drop(cancel);
    })
}

/// An eventfd that wakes wait_crashed when it is dropped.
struct Cancel(Arc<std::os::fd::OwnedFd>);

impl Cancel {
    fn new() -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: eventfd() returns a new descriptor, or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fd is a new descriptor that nothing else owns.
        Ok(Self(Arc::new(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(fd)
        })))
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let one = 1u64.to_ne_bytes();
        // SAFETY: writes 8 bytes from a live buffer to an owned eventfd.
        unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }
}

/// Returns true once `state` reads `crashed`, false once `cancel` is
/// signalled. Each read rearms the sysfs notification; poll() then wakes on
/// the next change (POLLPRI) or on `cancel` (POLLIN).
fn wait_crashed(state: &Path, cancel: &std::os::fd::OwnedFd) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    let file = std::fs::File::open(state)?;
    let mut buf = [0u8; 32];
    loop {
        let n = file.read_at(&mut buf, 0)?;
        if buf[..n].trim_ascii() == b"crashed" {
            return Ok(true);
        }
        let mut fds = [
            libc::pollfd {
                fd: file.as_raw_fd(),
                events: libc::POLLPRI,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: fds is a live array of two pollfd.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents != 0 {
            return Ok(false);
        }
    }
}

/// Reports changes to the routing table, for cellular DNS.
fn watch_routes(ex: &LocalExecutor<'static>, routes: RouteWatch, tx: Sender<Event>) -> Task<()> {
    ex.spawn(async move {
        loop {
            if let Err(e) = routes.changed().await {
                log(format!("following routes: {e}"));
                return;
            }
            if tx.send(Event::Routes).await.is_err() {
                return;
            }
        }
    })
}

struct Modem {
    dms: Rc<Client>,
    uim: Rc<Client>,
    nas: Rc<Client>,
    wds: Rc<Client>,
    wms: Rc<Client>,
    dpm: Rc<Client>,
    wda: Rc<Client>,
    voice: Rc<Client>,
}

struct ServiceAddrs {
    nas: Addr,
    wds: Addr,
    wms: Addr,
    voice: Addr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SlotNet {
    state: String,
    technology: String,
    signal: u8,
    operator: String,
    roaming: bool,
    attached: bool,
    pin_retries: u32,
    shown: Option<network::Shown>,
    fivega_seen_at: Option<Instant>,
}

impl Default for SlotNet {
    fn default() -> Self {
        Self {
            state: "starting".into(),
            technology: "none".into(),
            signal: 0,
            operator: String::new(),
            roaming: false,
            attached: false,
            pin_retries: 0,
            shown: None,
            fivega_seen_at: None,
        }
    }
}

impl SlotNet {
    fn as_bus_status(&self, slot: u8) -> bus::SimStatus {
        (
            slot,
            self.state.clone(),
            self.technology.clone(),
            self.signal,
            self.operator.clone(),
            self.roaming,
            self.attached,
        )
    }
}

struct Secondary {
    slot: u8,
    session: u8,
    nas: Rc<Client>,
    wms: Rc<Client>,
    voice: Rc<Client>,
    sim: Sim,
    net: SlotNet,
    _tasks: Vec<Task<()>>,
}

/// What dmail holds for one life of the modem.
struct Life {
    m: Modem,
    addrs: ServiceAddrs,
    netlink: Netlink,
    endpoint: data::Endpoint,
    /// Physical slot (1-based) currently bound to `SESSION_PRIMARY_GW`.
    primary_slot: u8,
    sim: Sim,
    primary_net: SlotNet,
    /// Secondary standby subscription (DSDS), opened when a second SIM is present.
    secondary: Option<Secondary>,
    secondary_calls: Vec<Tracked>,
    /// Brand-new calls from the unbound primary `VOICE` socket held for
    /// `PRIMARY_VOICE_DEBOUNCE` so `Event::Voice2` can claim secondary calls first.
    pending_primary_voice: Option<Vec<voice::Call>>,
    _pending_primary_voice_task: Option<Task<()>>,
    /// Recently ended secondary calls kept briefly so trailing duplicate
    /// broadcasts on the primary `VOICE` socket never resurrect a phantom call.
    recent_secondary_ended: Vec<(Instant, voice::Call)>,
    /// When the last proactive secondary network refresh was triggered, to
    /// throttle the refreshes driven by signal indications.
    secondary_refresh_at: Option<Instant>,
    fivega_refresh_at: Option<Instant>,
    /// Dedicated WDS client for the secondary subscription (slot 2 / mux 2).
    wds2: Option<Rc<Client>>,
    /// Registered with packet service attached.
    attached: bool,
    /// The data port is open and framed; once per modem life.
    port_ready: bool,
    apn: Option<String>,
    /// The packet data handle, owning slot, and netdev of the running session.
    session: Option<(u32, u8, &'static str)>,
    retry: Duration,
    retry_at: Option<Instant>,
    /// The network refused packet service: no retries until it attaches again.
    refused: bool,
    /// The session's DNS servers, and whether resolved sends every lookup to
    /// them (None until it was told).
    dns: Vec<std::net::Ipv4Addr>,
    dns_default: Option<bool>,
    /// The modem's calls.
    calls: Vec<Tracked>,
    ims: Registration,
    ims_has_bearer: bool,
    ims_wake_until: Option<Instant>,
    _ims_wake_task: Option<Task<()>>,
    /// Last voice preference written by `hold_voice_preference`, to debounce
    /// repeated identical updates during indication storms.
    voice_pref_sent: Option<(Instant, network::VoicePreference)>,
    sec_ims: Registration,
    sec_ims_has_bearer: bool,
    sec_ims_wake_until: Option<Instant>,
    _sec_ims_wake_task: Option<Task<()>>,
    sec_voice_pref_sent: Option<(Instant, network::VoicePreference)>,
    ims_wake_tx: Option<Sender<()>>,
    /// The network type last published, to log changes in the serving radios
    /// or NR5G state even when Modem1.Technology stays the same.
    shown: Option<network::Shown>,
    /// The modem's GNSS engine, if it has one.
    gnss: Option<Gnss>,
    events: Sender<Event>,
    _tasks: Vec<Task<()>>,
}

/// The modem's GNSS engine, and dmail's session on it while anyone wants
/// location.
struct Gnss {
    addr: Addr,
    /// The session's client, and the task that passes its reports on.
    session: Option<(Rc<Client>, Task<()>)>,
    /// The last report's status, to log changes only.
    status: Option<u32>,
    /// The session's last satellite report, and the signals its last fix used.
    satellites: Vec<location::Satellite>,
    used: Vec<(u16, u64)>,
    /// The running XTRA refresh, and when the last one failed.
    xtra: Option<Task<()>>,
    xtra_failed: Rc<Cell<Option<Instant>>>,
}

impl Gnss {
    /// Gives the engine fresh predicted orbits unless it has them, a refresh
    /// runs, or the last one failed less than `XTRA_RETRY` ago.
    fn refresh_xtra(&mut self, d: &Daemon<'_>) {
        if self.xtra.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        if self
            .xtra_failed
            .get()
            .is_some_and(|at| at.elapsed() < XTRA_RETRY)
        {
            return;
        }
        let (addr, dir, failed) = (self.addr, d.state_dir.clone(), self.xtra_failed.clone());
        self.xtra = Some(d.ex.spawn(async move {
            match refresh_xtra(addr, dir).await {
                Ok(Some(done)) => log(format!("location: predicted orbits {done}")),
                Ok(None) => {}
                Err(e) => {
                    log(format!("location: predicted orbits: {e}"));
                    failed.set(Some(Instant::now()));
                }
            }
        }));
    }
}

/// What a refresh did, or None when the engine's orbits were current.
async fn refresh_xtra(addr: Addr, dir: PathBuf) -> Result<Option<String>, String> {
    let ctl = Client::new(addr).map_err(|e| format!("QMI client: {e}"))?;
    let validity = location::xtra_validity(&ctl)
        .await
        .map_err(qmi_error("validity"))?;
    let now = now().max(0) as u64;
    if let Some((start, hours)) = validity
        && now.saturating_sub(start) < xtra::MAX_AGE.as_secs()
        && start + u64::from(hours) * 3600 > now
    {
        return Ok(None);
    }
    let (data, source) = match xtra::fresh(&dir) {
        Some(data) => (data, "kept"),
        None => {
            let downloaded = blocking::unblock(move || xtra::download(&dir)).await?;
            (downloaded, "downloaded")
        }
    };
    location::inject_xtra(&ctl, &data)
        .await
        .map_err(qmi_error("injecting"))?;
    let covered = match location::xtra_validity(&ctl).await {
        Ok(Some((start, hours))) => format!(
            ", {hours} h from {} h ago",
            now.saturating_sub(start) / 3600
        ),
        Ok(None) => ", but the engine reports none".into(),
        Err(e) => format!(", validity: {e}"),
    };
    Ok(Some(format!(
        "{source}, {} KiB{covered}",
        data.len() / 1024
    )))
}

/// Whether the shown network type differs from the Modem1.Technology last
/// published, so the signal is read again. It compares with the published
/// technology, not with the last `shown` snapshot: the radio-off path sets
/// Modem1.Technology to "none" (signal 0) without clearing that snapshot.
fn radio_changed(technology: &str, published: &str) -> bool {
    technology != published
}

/// The technology to publish for a registered slot: a 5g network whose NR
/// carrier aggregation qualifies as 5G-A (network::is_5ga_active) shows as
/// "5ga", the way HyperOS reports 5G-A.
async fn reported_technology(
    nas: &Client,
    s: &network::Serving,
    shown: network::Shown,
    fivega_seen_at: &mut Option<Instant>,
) -> &'static str {
    if s.registered() && shown.technology == network::Technology::G5 {
        if network::is_5ga_active(nas).await {
            *fivega_seen_at = Some(Instant::now());
            "5ga"
        } else if fivega_seen_at.is_some_and(|at| at.elapsed() < FIVEGA_HOLD_WINDOW) {
            "5ga"
        } else {
            *fivega_seen_at = None;
            "5g"
        }
    } else {
        *fivega_seen_at = None;
        shown.technology.as_str()
    }
}

impl Life {
    /// Opens provisioning sessions for all present SIMs so dual-SIM standby
    /// keeps both cards alive simultaneously. Never deactivates an active
    /// secondary session whose SIM is still present.
    async fn open_sim(&mut self, d: &Daemon<'_>, props: &mut ModemProps) -> Result<(), String> {
        let slot = d.settings.sim_slot;
        let status = sim::card_status(&self.m.uim)
            .await
            .map_err(qmi_error("SIM status"))?;
        let Some(plan) = plan_sim_sessions(&status.cards, status.primary, status.secondary, slot)
        else {
            self.sim = Sim::Missing;
            self.clear_secondary(d).await;
            self.sync_modem_props(d, props);
            return Ok(());
        };
        let prev_sec_slot = self.secondary.as_ref().map(|s| s.slot);
        if plan.primary_slot != self.primary_slot {
            self.rebind_primary_slot(d, plan.primary_slot, plan.secondary_slot);
        }
        let mut usim = slot_usim(&status.cards, plan.primary_slot)
            .ok_or_else(|| format!("SIM {} vanished", plan.primary_slot))?;
        if status.primary != Some(plan.primary_slot) {
            sim::activate_session(&self.m.uim, sim::SESSION_PRIMARY_GW, plan.primary_slot, &usim.aid)
                .await
                .map_err(qmi_error("SIM session"))?;
        }
        // The PIN state settles a moment after the session opens.
        for _ in 0..10 {
            if sim_state(&usim).is_some() {
                break;
            }
            Timer::after(Duration::from_secs(1)).await;
            usim = self.usim(plan.primary_slot).await?.unwrap_or(usim);
        }
        self.primary_net.pin_retries = usim.pin1_retries.into();
        self.sim = sim_state(&usim).unwrap_or(Sim::Ready);
        // Keep the secondary SIM provisioned and registered for DSDS standby.
        if let Some(sec_slot) = plan.secondary_slot {
            if let Some(mut sec_usim) = slot_usim(&status.cards, sec_slot) {
                if status.secondary != Some(sec_slot) {
                    if let Err(e) = sim::activate_session(
                        &self.m.uim,
                        sim::SESSION_SECONDARY_GW,
                        sec_slot,
                        &sec_usim.aid,
                    )
                    .await
                    {
                        log(format!("DSDS: secondary SIM {sec_slot} session: {e}"));
                    }
                }
                for _ in 0..10 {
                    if sim_state(&sec_usim).is_some() {
                        break;
                    }
                    Timer::after(Duration::from_secs(1)).await;
                    sec_usim = self.usim(sec_slot).await?.unwrap_or(sec_usim);
                }
                let sec_sim = sim_state(&sec_usim).unwrap_or(Sim::Ready);
                let sec_retries = sec_usim.pin1_retries.into();
                self.ensure_secondary(d, sec_slot, sec_sim, sec_retries).await;
                if self.secondary.is_none() && !self.secondary_calls.is_empty() {
                    self.clear_secondary_on_slot(d, sec_slot).await;
                }
            } else {
                self.clear_secondary_on_slot(d, sec_slot).await;
            }
        } else {
            self.clear_secondary_on_slot(d, prev_sec_slot.unwrap_or(2))
                .await;
        }
        self.sync_modem_props(d, props);
        Ok(())
    }

    async fn ensure_secondary(
        &mut self,
        d: &Daemon<'_>,
        slot: u8,
        sec_sim: Sim,
        pin_retries: u32,
    ) {
        if let Some(sec) = self.secondary.as_mut()
            && sec.slot == slot
        {
            sec.sim = sec_sim;
            sec.net.pin_retries = pin_retries;
            return;
        }
        if self.secondary.is_some() {
            self.clear_secondary(d).await;
        }
        let open = async {
            let nas = Client::new(self.addrs.nas).map(Rc::new).map_err(|e| format!("NAS: {e}"))?;
            let wms = Client::new(self.addrs.wms).map(Rc::new).map_err(|e| format!("WMS: {e}"))?;
            let voice = Client::new(self.addrs.voice).map(Rc::new).map_err(|e| format!("VOICE: {e}"))?;
            network::bind_subscription(&nas, network::SUBSCRIPTION_SECONDARY)
                .await
                .map_err(|e| format!("NAS bind secondary: {e}"))?;
            wms::bind_subscription(&wms, wms::SUBSCRIPTION_SECONDARY)
                .await
                .map_err(|e| format!("WMS bind secondary: {e}"))?;
            voice::bind_subscription(&voice, voice::SUBSCRIPTION_SECONDARY)
                .await
                .map_err(|e| format!("VOICE bind secondary: {e}"))?;
            network::report_changes(&nas)
                .await
                .map_err(|e| format!("NAS2 indications: {e}"))?;
            wms::report_new_messages(&wms)
                .await
                .map_err(|e| format!("WMS2 indications: {e}"))?;
            voice::report_calls(&voice)
                .await
                .map_err(|e| format!("VOICE2 indications: {e}"))?;
            Ok::<_, String>((nas, wms, voice))
        };
        let (nas, wms, voice) = match open.await {
            Ok(clients) => clients,
            Err(e) => {
                log(format!("DSDS: secondary SIM {slot} standby unavailable: {e}"));
                return;
            }
        };
        if d.device.ims.is_none() {
            let want = network::wanted_voice_preference(false);
            if let Err(e) = network::set_secondary_voice_preference(&nas, &want).await {
                log(format!("DSDS: secondary voice preference: {e}"));
            }
        }
        let tasks = vec![
            forward_secondary(d.ex, nas.clone(), Event::Nas2, self.events.clone()),
            forward_secondary(d.ex, wms.clone(), Event::Wms2, self.events.clone()),
            forward_secondary(d.ex, voice.clone(), Event::Voice2, self.events.clone()),
        ];
        let mut net = SlotNet::default();
        net.pin_retries = pin_retries;
        self.secondary = Some(Secondary {
            slot,
            session: sim::SESSION_SECONDARY_GW,
            nas,
            wms,
            voice,
            sim: sec_sim,
            net,
            _tasks: tasks,
        });
        log(format!("DSDS: secondary SIM {slot} bound for standby"));
        if d.device.ims.is_some() {
            self.sec_voice_pref_sent = None;
            if self.sec_ims == Registration::Off {
                self.sec_ims = Registration::Registering;
            }
            self.arm_secondary_ims_wake(d);
            self.hold_secondary_voice_preference().await;
            self.nudge_ims_wake();
        }
        if sec_sim == Sim::Ready {
            if let Some(ref sec) = self.secondary {
                let wms = sec.wms.clone();
                let sec_slot = sec.slot;
                self.import_stored(d, &wms, sec_slot).await;
                if let Ok(calls) = voice::calls(&sec.voice).await {
                    self.update_calls_secondary(d, calls).await;
                }
            }
        }
    }

    /// Returns whether `d.settings.sim_slot` currently targets the secondary
    /// standby subscription.
    fn selected_is_secondary(&self, d: &Daemon<'_>) -> bool {
        self
            .secondary
            .as_ref()
            .is_some_and(|sec| sec.slot == d.settings.sim_slot)
    }

    fn selected_ready(&self, d: &Daemon<'_>) -> bool {
        if self.selected_is_secondary(d) {
            self.secondary.as_ref().is_some_and(|s| s.sim == Sim::Ready)
        } else {
            self.sim == Sim::Ready
        }
    }

    fn selected_attached(&self, d: &Daemon<'_>) -> bool {
        if self.selected_is_secondary(d) {
            self.secondary.as_ref().is_some_and(|s| s.net.attached)
        } else {
            self.attached
        }
    }

    /// Mirrors the selected slot onto the legacy scalar `Modem1` fields while
    /// publishing all active slots in `Modem1.SimStates`.
    fn sync_modem_props(&self, d: &Daemon<'_>, props: &mut ModemProps) {
        props.radio_powered = d.settings.radio_enabled;
        props.sim_slot = d.settings.sim_slot;
        let mut states = vec![self.primary_net.as_bus_status(self.primary_slot)];
        if let Some(ref sec) = self.secondary {
            states.push(sec.net.as_bus_status(sec.slot));
        }
        states.sort_by_key(|s| s.0);
        props.sim_states = states;
        let active_ims = if !d.settings.radio_enabled {
            Registration::Off
        } else if self.selected_is_secondary(d) {
            effective_slot_ims(self.sec_ims, self.sec_ims_has_bearer)
        } else {
            effective_slot_ims(self.ims, self.ims_has_bearer)
        };
        props.ims = active_ims.as_str().into();
        let active = if self.selected_is_secondary(d) {
            self.secondary.as_ref().map(|s| &s.net)
        } else {
            Some(&self.primary_net)
        };
        if let Some(net) = active {
            props.state = net.state.clone();
            props.technology = net.technology.clone();
            props.signal = net.signal;
            props.operator = net.operator.clone();
            props.roaming = net.roaming;
            props.attached = net.attached;
            props.pin_retries = net.pin_retries;
        }
        d.publish_modem(props);
    }

    /// The usim on the SIM in `slot` (1-based), if there is one.
    async fn usim(&self, slot: u8) -> Result<Option<sim::App>, String> {
        let status = sim::card_status(&self.m.uim)
            .await
            .map_err(qmi_error("SIM status"))?;
        Ok(slot_usim(&status.cards, slot))
    }

    /// Follows the modem's card status: a PIN entered elsewhere, a SIM taken
    /// out or put in.
    async fn on_uim(&mut self, d: &Daemon<'_>, props: &mut ModemProps, msg: Message) {
        if msg.id != sim::CARD_STATUS_IND {
            return;
        }
        let status = match sim::parse_status_indication(&msg) {
            Ok(status) => status,
            Err(e) => return log(format!("SIM status: {e}")),
        };
        let usim = slot_usim(&status.cards, self.primary_slot);
        let was = self.sim;
        let now = match &usim {
            None => Sim::Missing,
            // A SIM just put in needs its session opened first.
            Some(_) if was == Sim::Missing => {
                if let Err(e) = self.open_sim(d, props).await {
                    log(e);
                }
                self.sim
            }
            Some(usim) => {
                self.primary_net.pin_retries = usim.pin1_retries.into();
                sim_state(usim).unwrap_or(was)
            }
        };
        self.sim = now;
        // Also update secondary slot state without tearing down primary.
        if let Some(sec_slot) = self.secondary.as_ref().map(|s| s.slot) {
            match slot_usim(&status.cards, sec_slot) {
                None => {
                    self.clear_secondary(d).await;
                    if self.session.is_some_and(|(_, slot, _)| slot == sec_slot) {
                        self.end_session().await;
                    }
                }
                Some(sec_usim) => {
                    if let Some(sec) = self.secondary.as_mut() {
                        sec.net.pin_retries = sec_usim.pin1_retries.into();
                        let sec_was = sec.sim;
                        sec.sim = sim_state(&sec_usim).unwrap_or(sec_was);
                        if sec.sim == Sim::Ready && sec_was != Sim::Ready {
                            let wms = sec.wms.clone();
                            self.import_stored(d, &wms, sec_slot).await;
                            self.refresh_secondary_network(d, props).await;
                        }
                    }
                }
            }
        } else if plan_sim_sessions(&status.cards, status.primary, status.secondary, d.settings.sim_slot)
            .and_then(|p| p.secondary_slot)
            .is_some()
        {
            if let Err(e) = self.open_sim(d, props).await {
                log(e);
            }
            self.refresh_secondary_network(d, props).await;
        }
        if now == was {
            self.sync_modem_props(d, props);
            return;
        }
        if now == Sim::Ready {
            self.sim_ready(d, props).await;
        } else {
            props.number.clear();
            if !self.selected_is_secondary(d) {
                self.end_session().await;
            }
            self.refresh_network(d, props).await;
            self.connect(d).await;
        }
    }

    /// What follows the SIM becoming usable.
    async fn sim_ready(&mut self, d: &Daemon<'_>, props: &mut ModemProps) {
        self.read_number(props).await;
        self.refresh_network(d, props).await;
        let slot = self.primary_slot;
        let wms = self.m.wms.clone();
        self.import_stored(d, &wms, slot).await;
        self.connect(d).await;
    }

    /// The open SIM's own number, for Modem1.Number.
    async fn read_number(&self, props: &mut ModemProps) {
        props.number = match modem::msisdn(&self.m.dms).await {
            Ok(number) => number.unwrap_or_default(),
            Err(e) => {
                log(format!("own number: {e}"));
                String::new()
            }
        };
    }

    /// Reads registration, and the signal when the radio changed; publishes
    /// Modem1.
    async fn refresh_network(&mut self, d: &Daemon<'_>, props: &mut ModemProps) {
        props.radio_powered = d.settings.radio_enabled;
        if !d.settings.radio_enabled {
            self.primary_net.state = "off".into();
            self.primary_net.technology = "none".into();
            self.primary_net.signal = 0;
            self.primary_net.operator.clear();
            self.primary_net.roaming = false;
            self.primary_net.attached = false;
            self.primary_net.shown = None;
            self.attached = false;
            self.shown = None;
            self.sync_modem_props(d, props);
            return;
        }
        match network::serving(&self.m.nas).await {
            Ok(s) => {
                let shown = match network::shown_network(&self.m.nas, &s).await {
                    Ok(shown) => shown,
                    Err(e) => {
                        log(format!("system info: {e}"));
                        network::shown_from(&s, None)
                    }
                };
                let technology = reported_technology(&self.m.nas, &s, shown, &mut self.primary_net.fivega_seen_at).await;
                let was = (
                    self.primary_net.state.clone(),
                    self.primary_net.technology.clone(),
                    self.attached,
                );
                let radio_changed = radio_changed(technology, &self.primary_net.technology);
                self.primary_net.technology = technology.into();
                self.primary_net.operator = match &s.plmn {
                    Some((_, _, name)) if s.registered() => name.clone(),
                    _ => String::new(),
                };
                self.primary_net.roaming = s.registered() && s.roaming.unwrap_or(false);
                self.primary_net.state = match self.sim {
                    Sim::Missing => "no-sim",
                    Sim::Locked => "locked",
                    Sim::Ready if s.registered() => "registered",
                    Sim::Ready => "searching",
                }
                .into();
                let attached = s.registered() && s.packet_attached();
                let pri_newly_attached = attached && !self.attached;
                if pri_newly_attached {
                    // Attached again: retry at once, with fresh backoff.
                    self.refused = false;
                    self.retry = FIRST_RETRY;
                    self.retry_at = Some(Instant::now());
                }
                self.attached = attached;
                self.primary_net.attached = attached;
                if was != (self.primary_net.state.clone(), technology.into(), attached)
                    || self.shown.is_some_and(|old| old != shown)
                {
                    log(format!(
                        "sim {}: {}",
                        self.primary_slot,
                        network::log_line(&self.primary_net.state, attached, &s, shown)
                    ));
                }
                self.shown = Some(shown);
                self.primary_net.shown = Some(shown);
                if radio_changed {
                    self.primary_net.signal = match network::signal(&self.m.nas).await {
                        Ok(signal) => signal.unwrap_or(0),
                        Err(e) => {
                            log(format!("signal: {e}"));
                            0
                        }
                    };
                }
                if pri_newly_attached
                    && d.device.ims.is_some()
                    && effective_slot_ims(self.ims, self.ims_has_bearer) != Registration::Registered
                {
                    if self.ims == Registration::Off {
                        self.ims = Registration::Registering;
                    }
                    self.arm_primary_ims_wake(d);
                    self.hold_voice_preference().await;
                    self.nudge_ims_wake();
                }
            }
            Err(e) => log(format!("serving system: {e}")),
        }
        self.sync_modem_props(d, props);
    }

    async fn refresh_secondary_network(&mut self, d: &Daemon<'_>, props: &mut ModemProps) {
        if self.secondary.is_none() {
            return;
        }
        let is_selected = self.selected_is_secondary(d);
        let mut newly_attached = false;
        let mut sec_newly_attached = false;
        if !d.settings.radio_enabled {
            if let Some(ref mut sec) = self.secondary {
                sec.net.state = "off".into();
                sec.net.technology = "none".into();
                sec.net.signal = 0;
                sec.net.operator.clear();
                sec.net.roaming = false;
                sec.net.attached = false;
                sec.net.shown = None;
            }
            self.sync_modem_props(d, props);
            return;
        }
        let (nas, slot, sec_sim) = {
            let sec = self.secondary.as_ref().unwrap();
            (sec.nas.clone(), sec.slot, sec.sim)
        };
        match network::serving(&nas).await {
            Ok(s) => {
                let shown = match network::shown_network(&nas, &s).await {
                    Ok(shown) => shown,
                    Err(e) => {
                        log(format!("DSDS sim {slot} system info: {e}"));
                        network::shown_from(&s, None)
                    }
                };
                let mut sec_fivega = self.secondary.as_ref().and_then(|sec| sec.net.fivega_seen_at);
                let technology = reported_technology(&nas, &s, shown, &mut sec_fivega).await;
                if let Some(sec) = self.secondary.as_mut() {
                    sec.net.fivega_seen_at = sec_fivega;
                }
                let (radio_changed, was) = {
                    let sec = self.secondary.as_ref().unwrap();
                    (
                        radio_changed(technology, &sec.net.technology),
                        (sec.net.state.clone(), sec.net.technology.clone(), sec.net.attached),
                    )
                };
                let signal_missing = self
                    .secondary
                    .as_ref()
                    .is_some_and(|sec| sec.net.signal == 0);
                let next_signal = if radio_changed || (s.registered() && signal_missing) {
                    Some(match network::signal(&nas).await {
                        Ok(signal) => signal.unwrap_or(0),
                        Err(e) => {
                            log(format!("DSDS sim {slot} signal: {e}"));
                            0
                        }
                    })
                } else {
                    None
                };
                let sec = self.secondary.as_mut().unwrap();
                sec.net.technology = technology.into();
                sec.net.operator = match &s.plmn {
                    Some((_, _, name)) if s.registered() => name.clone(),
                    _ => String::new(),
                };
                sec.net.roaming = s.registered() && s.roaming.unwrap_or(false);
                sec.net.state = match sec_sim {
                    Sim::Missing => "no-sim",
                    Sim::Locked => "locked",
                    Sim::Ready if s.registered() => "registered",
                    Sim::Ready => "searching",
                }
                .into();
                let attached = s.registered() && s.packet_attached();
                if attached && !sec.net.attached {
                    sec_newly_attached = true;
                    if is_selected {
                        newly_attached = true;
                    }
                }
                sec.net.attached = attached;
                if was != (sec.net.state.clone(), technology.into(), attached)
                    || sec.net.shown.is_some_and(|old| old != shown)
                {
                    log(format!(
                        "sim {}: {}",
                        slot,
                        network::log_line(&sec.net.state, attached, &s, shown)
                    ));
                }
                sec.net.shown = Some(shown);
                if let Some(signal) = next_signal {
                    sec.net.signal = signal;
                }
                if !s.registered() {
                    sec.net.signal = 0;
                }
            }
            Err(e) => log(format!("DSDS sim {slot} serving system: {e}")),
        }
        if newly_attached {
            self.refused = false;
            self.retry = FIRST_RETRY;
            self.retry_at = Some(Instant::now());
        }
        if sec_newly_attached
            && d.device.ims.is_some()
            && effective_slot_ims(self.sec_ims, self.sec_ims_has_bearer) != Registration::Registered
        {
            if self.sec_ims == Registration::Off {
                self.sec_ims = Registration::Registering;
            }
            self.arm_secondary_ims_wake(d);
            self.hold_secondary_voice_preference().await;
            self.nudge_ims_wake();
        }
        self.sync_modem_props(d, props);
    }

    /// Refreshes the secondary subscription's network state when an
    /// indication suggests it may have changed, throttled to avoid turning
    /// indication storms into a QMI request loop.
    async fn nudge_secondary_network(&mut self, d: &Daemon<'_>, props: &mut ModemProps) {
        if !d.settings.radio_enabled
            || !self
                .secondary
                .as_ref()
                .is_some_and(|s| s.net.state != "registered")
        {
            return;
        }
        if self
            .secondary_refresh_at
            .is_some_and(|at| at.elapsed() < SECONDARY_REFRESH_DEBOUNCE)
        {
            return;
        }
        self.secondary_refresh_at = Some(Instant::now());
        self.refresh_secondary_network(d, props).await;
    }

    async fn on_nas(&mut self, d: &Daemon<'_>, props: &mut ModemProps, msg: Message) {
        match msg.id {
            network::NETWORK_REJECT => {
                let Some(r) = network::parse_reject(&msg) else {
                    return;
                };
                log(format!(
                    "network reject: radio {} domain {} cause {} ({})",
                    r.radio,
                    r.domain,
                    r.cause,
                    r.cause_name()
                ));
                props.last_reject = (r.to_string(), now());
                d.publish_modem(props);
                // See DESIGN.md, Open: the modem will not ask again until the
                // radio cycles.
                if r.domain >= 2 && PS_REFUSED.contains(&r.cause) {
                    self.refused = true;
                    self.retry_at = None;
                    if d.settings.data_enabled && self.session.is_none() {
                        d.publish_data("failed");
                    }
                }
            }
            network::SIGNAL_INFO_IND => {
                if !d.settings.radio_enabled {
                    return;
                }
                let mut changed = false;
                if let Some(signal) = network::parse_signal(&msg).filter(|&s| s != self.primary_net.signal) {
                    self.primary_net.signal = signal;
                    changed = true;
                }
                if self.primary_net.state == "registered"
                    && matches!(self.primary_net.technology.as_str(), "5g" | "5ga")
                    && self.fivega_refresh_at.is_none_or(|at| at.elapsed() >= FIVEGA_REFRESH_DEBOUNCE)
                {
                    self.fivega_refresh_at = Some(Instant::now());
                    let next = if network::is_5ga_active(&self.m.nas).await {
                        self.primary_net.fivega_seen_at = Some(Instant::now());
                        "5ga"
                    } else if self.primary_net.fivega_seen_at.is_some_and(|at| at.elapsed() < FIVEGA_HOLD_WINDOW) {
                        "5ga"
                    } else {
                        self.primary_net.fivega_seen_at = None;
                        "5g"
                    };
                    if next != self.primary_net.technology {
                        self.primary_net.technology = next.into();
                        changed = true;
                    }
                }
                if changed {
                    self.sync_modem_props(d, props);
                }
            }
            network::SERVING_SYSTEM | network::SYSTEM_INFO_IND => {
                self.refresh_network(d, props).await;
                if self
                    .secondary
                    .as_ref()
                    .is_some_and(|s| s.net.state != "registered")
                {
                    self.nudge_secondary_network(d, props).await;
                }
            }
            network::SELECTION_PREFERENCE => self.hold_voice_preference().await,
            _ => {}
        }
    }

    async fn on_nas_secondary(&mut self, d: &Daemon<'_>, props: &mut ModemProps, msg: Message) {
        match msg.id {
            network::NETWORK_REJECT => {
                let Some(r) = network::parse_reject(&msg) else {
                    return;
                };
                let slot = self.secondary.as_ref().map_or(2, |s| s.slot);
                log(format!(
                    "sim {slot} network reject: radio {} domain {} cause {} ({})",
                    r.radio,
                    r.domain,
                    r.cause,
                    r.cause_name()
                ));
                if self.selected_is_secondary(d) {
                    props.last_reject = (r.to_string(), now());
                    d.publish_modem(props);
                    if r.domain >= 2 && PS_REFUSED.contains(&r.cause) {
                        self.refused = true;
                        self.retry_at = None;
                        if d.settings.data_enabled && self.session.is_none() {
                            d.publish_data("failed");
                        }
                    }
                }
            }
            network::SIGNAL_INFO_IND => {
                if !d.settings.radio_enabled {
                    return;
                }
                if let Some(signal) = network::parse_signal(&msg) {
                    let mut changed = false;
                    if let Some(ref mut sec) = self.secondary
                        && signal != sec.net.signal
                    {
                        sec.net.signal = signal;
                        changed = true;
                    }
                    if changed {
                        self.sync_modem_props(d, props);
                    }
                    if signal > 0
                        && self
                            .secondary
                            .as_ref()
                            .is_some_and(|s| s.net.state != "registered")
                    {
                        self.nudge_secondary_network(d, props).await;
                    }
                }
            }
            network::SERVING_SYSTEM | network::SYSTEM_INFO_IND => {
                self.refresh_secondary_network(d, props).await;
            }
            network::SELECTION_PREFERENCE => {
                if d.device.ims.is_some() {
                    self.hold_secondary_voice_preference().await;
                }
            }
            _ => {}
        }
    }

    fn nudge_ims_wake(&self) {
        if let Some(ref tx) = self.ims_wake_tx {
            let _ = tx.try_send(());
        }
    }

    fn arm_primary_ims_wake(&mut self, d: &Daemon<'_>) {
        let until = Instant::now() + IMS_VOICE_WAKE_WINDOW;
        self.ims_wake_until = Some(until);
        let tx = self.events.clone();
        self._ims_wake_task = Some(d.ex.spawn(async move {
            Timer::at(until).await;
            let _ = tx.try_send(Event::ImsWakeTimeout);
        }));
    }

    fn arm_secondary_ims_wake(&mut self, d: &Daemon<'_>) {
        let until = Instant::now() + IMS_VOICE_WAKE_WINDOW;
        self.sec_ims_wake_until = Some(until);
        let tx = self.events.clone();
        self._sec_ims_wake_task = Some(d.ex.spawn(async move {
            Timer::at(until).await;
            let _ = tx.try_send(Event::SecImsWakeTimeout);
        }));
    }

    /// VoLTE preferred while IMS is registered or an `ims` bearer / wake window
    /// is active; data-centric otherwise, with PS voice preferred and service
    /// domain PS only either way so the modem does not leave 5G SA/NSA for a
    /// circuit-switched voice domain (bixi, 2026-12-22) or fall back to LTE
    /// while IMS retries (bixi, 2026-12-23, 2026-12-25). The carrier profile
    /// loads once the SIM opens and sets its own preference; dmail follows
    /// selection preference indications and puts this back, debounced for 2 s
    /// against indication storms. See DESIGN.md, Boot, step 4, and VoLTE.
    async fn hold_voice_preference(&mut self) {
        let now = Instant::now();
        let want = voice_preference_for_slot_at(
            self.ims,
            self.ims_has_bearer,
            self.ims_wake_until,
            now,
        );
        if !should_send_voice_preference(self.voice_pref_sent, want, now) {
            return;
        }
        let nas = &self.m.nas;
        match network::voice_preference(nas).await {
            Ok(got) if got == want => {}
            Ok(got) => {
                log(format!(
                    "sim {} voice preference was {}; setting {}",
                    self.primary_slot,
                    network::voice_preference_text(&got),
                    network::voice_preference_text(&want),
                ));
                match network::set_voice_preference(nas, &want).await {
                    Ok(()) => self.voice_pref_sent = Some((Instant::now(), want)),
                    Err(e) => log(format!("sim {} voice preference: {e}", self.primary_slot)),
                }
            }
            Err(e) => log(format!("sim {} voice preference: {e}", self.primary_slot)),
        }
    }

    async fn hold_secondary_voice_preference(&mut self) {
        let Some((nas, slot)) = self.secondary.as_ref().map(|s| (s.nas.clone(), s.slot)) else {
            return;
        };
        let now = Instant::now();
        let want = voice_preference_for_slot_at(
            self.sec_ims,
            self.sec_ims_has_bearer,
            self.sec_ims_wake_until,
            now,
        );
        if !should_send_voice_preference(self.sec_voice_pref_sent, want, now) {
            return;
        }
        match network::voice_preference(&nas).await {
            Ok(got)
                if got.usage == want.usage
                    && (want.voice.is_none() || got.voice == want.voice) =>
            {
                self.sec_voice_pref_sent = Some((now, want));
            }
            Ok(got) => {
                log(format!(
                    "sim {slot} voice preference was {}; setting {} (preserving service domain)",
                    network::voice_preference_text(&got),
                    network::voice_preference_text(&want),
                ));
                match network::set_secondary_voice_preference(&nas, &want).await {
                    Ok(()) => self.sec_voice_pref_sent = Some((Instant::now(), want)),
                    Err(e) => log(format!("sim {slot} voice preference: {e}")),
                }
            }
            Err(e) => log(format!("sim {slot} voice preference: {e}")),
        }
    }

    /// Starts VoLTE if the device has it: see DESIGN.md, VoLTE.
    async fn start_ims(&mut self, d: &Daemon<'_>, tx: Sender<Event>) -> Option<Task<()>> {
        let config = d.device.ims.clone()?;
        if let Err(e) = self.open_port(d).await {
            log(format!("VoLTE: {e}"));
            return None;
        }
        let parent = d.device.data.ipa_netdev.clone();
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        self.ims_wake_tx = Some(wake_tx);
        let report = move |rep| {
            let _ = tx.try_send(Event::Ims(rep));
        };
        Some(d.ex.spawn(ims::run(config, parent, self.endpoint, wake_rx, report)))
    }

    async fn on_ims_report(&mut self, d: &Daemon<'_>, props: &mut ModemProps, rep: ImsReport) {
        match rep {
            ImsReport::Primary(r) => {
                if r == self.ims {
                    return;
                }
                self.ims = r;
                if r == Registration::Registering {
                    self.arm_primary_ims_wake(d);
                } else {
                    self.ims_wake_until = None;
                    self._ims_wake_task = None;
                }
                self.sync_modem_props(d, props);
                self.hold_voice_preference().await;
            }
            ImsReport::Secondary(r) => {
                if r == self.sec_ims {
                    return;
                }
                self.sec_ims = r;
                if r == Registration::Registering {
                    self.arm_secondary_ims_wake(d);
                } else {
                    self.sec_ims_wake_until = None;
                    self._sec_ims_wake_task = None;
                }
                self.sync_modem_props(d, props);
                self.hold_secondary_voice_preference().await;
            }
            ImsReport::Bearer {
                subscription,
                active,
            } => {
                if subscription == data::SUBSCRIPTION_SECONDARY {
                    if self.sec_ims_has_bearer == active {
                        return;
                    }
                    self.sec_ims_has_bearer = active;
                    if !active && self.sec_ims == Registration::Registering {
                        self.arm_secondary_ims_wake(d);
                    }
                    self.sync_modem_props(d, props);
                    self.hold_secondary_voice_preference().await;
                } else {
                    if self.ims_has_bearer == active {
                        return;
                    }
                    self.ims_has_bearer = active;
                    if !active && self.ims == Registration::Registering {
                        self.arm_primary_ims_wake(d);
                    }
                    self.sync_modem_props(d, props);
                    self.hold_voice_preference().await;
                }
            }
        }
    }

    async fn on_voice(&mut self, d: &Daemon<'_>, msg: Message) {
        if msg.id == voice::ALL_CALL_STATUS_IND {
            let summary = voice::summarize_status_ind(&msg);
            if !summary.is_empty() {
                eprintln!("dmail: sim {} voice raw: {summary}", self.primary_slot);
            }
            self.handle_primary_voice_listed(d, voice::parse_status(&msg))
                .await;
        }
    }

    async fn on_voice_secondary(&mut self, d: &Daemon<'_>, msg: Message) {
        if msg.id == voice::ALL_CALL_STATUS_IND {
            let sec_slot = self.secondary.as_ref().map_or(2, |s| s.slot);
            let summary = voice::summarize_status_ind(&msg);
            if !summary.is_empty() {
                eprintln!("dmail: sim {sec_slot} voice raw: {summary}");
            }
            self.update_calls_secondary(d, voice::parse_status(&msg)).await;
        }
    }

    async fn handle_primary_voice_listed(&mut self, d: &Daemon<'_>, listed: Vec<voice::Call>) {
        let now_inst = Instant::now();
        self.recent_secondary_ended
            .retain(|(t, _)| now_inst.saturating_duration_since(*t) <= MIRROR_GUARD_WINDOW);
        let filtered = filter_primary_mirrored_calls(
            listed,
            &self.secondary_calls,
            &self.recent_secondary_ended,
            now_inst,
        );
        if should_debounce_primary_voice(self.secondary.is_some(), &self.calls, &filtered) {
            self.pending_primary_voice = Some(filtered);
            if self._pending_primary_voice_task.is_none() {
                let tx = self.events.clone();
                self._pending_primary_voice_task = Some(d.ex.spawn(async move {
                    Timer::after(PRIMARY_VOICE_DEBOUNCE).await;
                    let _ = tx.try_send(Event::PrimaryVoiceFlush);
                }));
            }
            return;
        }
        if self.pending_primary_voice.is_some()
            && !filtered.iter().any(|c| c.state != voice::State::Ended)
        {
            self.pending_primary_voice = None;
            self._pending_primary_voice_task = None;
            return;
        }
        self.pending_primary_voice = None;
        self._pending_primary_voice_task = None;
        let sec_slot = self.secondary.as_ref().map_or(2, |s| s.slot);
        update_calls_list(
            d,
            &mut self.calls,
            filtered,
            false,
            self.primary_slot,
            &self.secondary_calls,
            sec_slot,
        );
    }

    async fn flush_pending_primary_voice(&mut self, d: &Daemon<'_>) {
        self._pending_primary_voice_task = None;
        let Some(pending) = self.pending_primary_voice.take() else {
            return;
        };
        self.update_calls(d, pending).await;
    }

    async fn update_calls(&mut self, d: &Daemon<'_>, listed: Vec<voice::Call>) {
        let now_inst = Instant::now();
        self.recent_secondary_ended
            .retain(|(t, _)| now_inst.saturating_duration_since(*t) <= MIRROR_GUARD_WINDOW);
        let filtered = filter_primary_mirrored_calls(
            listed,
            &self.secondary_calls,
            &self.recent_secondary_ended,
            now_inst,
        );
        let sec_slot = self.secondary.as_ref().map_or(2, |s| s.slot);
        update_calls_list(
            d,
            &mut self.calls,
            filtered,
            false,
            self.primary_slot,
            &self.secondary_calls,
            sec_slot,
        );
    }

    async fn update_calls_secondary(&mut self, d: &Daemon<'_>, listed: Vec<voice::Call>) {
        if strip_pending_primary_mirrors(&mut self.pending_primary_voice, &listed) {
            if self.pending_primary_voice.is_none() {
                self._pending_primary_voice_task = None;
            }
            log("suppressed mirrored secondary call before primary publish");
        }
        if strip_tracked_primary_mirrors(&mut self.calls, &listed, now()) {
            log("dropped mirrored secondary call from primary voice list");
        }
        let slot = self.secondary.as_ref().map_or(2, |s| s.slot);
        let ended = update_calls_list(
            d,
            &mut self.secondary_calls,
            listed,
            true,
            slot,
            &self.calls,
            self.primary_slot,
        );
        if !ended.is_empty() {
            let now_inst = Instant::now();
            self.recent_secondary_ended
                .retain(|(t, _)| now_inst.saturating_duration_since(*t) <= MIRROR_GUARD_WINDOW);
            for t in ended {
                self.recent_secondary_ended.push((now_inst, t.call));
            }
        }
    }

    async fn clear_secondary(&mut self, d: &Daemon<'_>) {
        let slot = self.secondary.as_ref().map_or(2, |s| s.slot);
        self.clear_secondary_on_slot(d, slot).await;
    }

    async fn clear_secondary_on_slot(&mut self, d: &Daemon<'_>, slot: u8) {
        if !self.secondary_calls.is_empty() {
            update_calls_list(
                d,
                &mut self.secondary_calls,
                Vec::new(),
                true,
                slot,
                &self.calls,
                self.primary_slot,
            );
        }
        self.secondary = None;
        self.sec_voice_pref_sent = None;
    }

    async fn clear_all_calls(&mut self, d: &Daemon<'_>) {
        self.pending_primary_voice = None;
        self._pending_primary_voice_task = None;
        self.update_calls_secondary(d, Vec::new()).await;
        self.update_calls(d, Vec::new()).await;
    }

    fn rebind_primary_slot(
        &mut self,
        d: &Daemon<'_>,
        new_primary_slot: u8,
        new_secondary_slot: Option<u8>,
    ) {
        self.pending_primary_voice = None;
        self._pending_primary_voice_task = None;
        let old_primary_slot = self.primary_slot;
        let old_secondary_slot = self.secondary.as_ref().map(|s| s.slot);
        let plan = reconcile_primary_slot_change(
            old_primary_slot,
            old_secondary_slot,
            new_primary_slot,
            new_secondary_slot,
            std::mem::take(&mut self.calls),
            std::mem::take(&mut self.secondary_calls),
        );
        self.calls = plan.primary_calls;
        self.secondary_calls = plan.secondary_calls;
        self.primary_slot = new_primary_slot;
        if plan.swapped_net {
            if let Some(mut old_sec) = self.secondary.take() {
                std::mem::swap(&mut self.primary_net, &mut old_sec.net);
            }
        } else if self
            .secondary
            .as_ref()
            .is_some_and(|s| Some(s.slot) != new_secondary_slot)
        {
            self.secondary = None;
        }
        let sec_slot = new_secondary_slot.unwrap_or(old_secondary_slot.unwrap_or(2));
        let (all, slots) =
            build_calls_snapshot(&self.calls, self.primary_slot, &self.secondary_calls, sec_slot);
        d.bus.publish_calls_with_slots(all, slots);
        for t in &plan.ended_primary {
            if let Some(call) = try_bus_call_exposed(t, false) {
                d.bus.call_ended(&call);
            }
            log_call_on_slot(d, t, old_primary_slot);
        }
        let old_sec_slot = old_secondary_slot.unwrap_or(2);
        for t in &plan.ended_secondary {
            if let Some(call) = try_bus_call_exposed(t, true) {
                d.bus.call_ended(&call);
            }
            log_call_on_slot(d, t, old_sec_slot);
        }
    }

    async fn on_wds(&mut self, d: &Daemon<'_>, msg: Message) {
        if msg.id != data::WDS_PACKET_SERVICE_STATUS
            || !self.session.is_some_and(|(_, slot, _)| slot == self.primary_slot)
        {
            return;
        }
        self.handle_wds_status(d, msg).await;
    }

    async fn on_wds_secondary(&mut self, d: &Daemon<'_>, msg: Message) {
        let Some(sec_slot) = self.secondary.as_ref().map(|s| s.slot) else {
            return;
        };
        if msg.id != data::WDS_PACKET_SERVICE_STATUS
            || !self.session.is_some_and(|(_, slot, _)| slot == sec_slot)
        {
            return;
        }
        self.handle_wds_status(d, msg).await;
    }

    async fn handle_wds_status(&mut self, d: &Daemon<'_>, msg: Message) {
        if let Some((data::Status::Disconnected, why)) = data::parse_status(&msg) {
            // The end of a session dmail stopped itself can come in after
            // the next one started.
            if why.client_end() {
                return;
            }
            log(format!("the network ended the data session: {why}"));
            let link = self.session.take().map(|(_, _, l)| l);
            if let Some(link) = link {
                self.drop_link(link);
            }
            d.update_data(|p| {
                p.drops += 1;
                p.last_failure = (format!("The network ended it: {why}"), now());
            });
            self.schedule_retry(d).await;
        }
    }

    async fn schedule_retry(&mut self, d: &Daemon<'_>) {
        if self.refused {
            d.publish_data("failed");
            return;
        }
        d.publish_data("connecting");
        self.retry_at = Some(Instant::now() + self.retry);
        let at = now() + self.retry.as_secs() as i64;
        d.update_data(|p| p.retry_at = at);
        self.retry = (self.retry * 2).min(LAST_RETRY);
    }

    /// Brings the session up if it is wanted and possible.
    async fn connect(&mut self, d: &Daemon<'_>) {
        if !d.settings.data_enabled || !d.settings.radio_enabled {
            d.publish_data("off");
            return;
        }
        if self.session.is_some() {
            return;
        }
        if self.refused {
            d.publish_data("failed");
            return;
        }
        d.publish_data("connecting");
        if !self.selected_ready(d) || !self.selected_attached(d) {
            return;
        }
        self.retry_at = None;
        d.update_data(|p| p.retry_at = 0);
        match self.start_session(d).await {
            Ok(s) => {
                self.retry = FIRST_RETRY;
                let apn = self.apn.clone().unwrap_or_default();
                let link = self.session.map_or("rmnet_data0", |(_, _, l)| l);
                d.update_data(|p| {
                    p.state = "connected".into();
                    p.interface = link.into();
                    p.apn = apn;
                    p.address = format!("{}/{}", s.address, s.prefix);
                    p.dns = s.dns.iter().map(ToString::to_string).collect();
                    p.mtu = s.mtu.unwrap_or(0);
                    p.since = now();
                });
                self.dns = s.dns;
                self.dns_default = None;
                if let Ok(index) = netlink::index(link)
                    && let Err(e) = resolved::set_link(
                        d.bus.connection(),
                        index,
                        &self.dns.iter().map(|&a| a.into()).collect::<Vec<_>>(),
                    )
                    .await
                {
                    log(format!("cellular DNS: {e}"));
                }
                self.follow_routes(d).await;
            }
            Err(e) => {
                log(format!("data session: {e}"));
                let apn = self.apn.clone().unwrap_or_default();
                d.update_data(|p| {
                    p.apn = apn;
                    p.last_failure = (format!("Could not start: {e}"), now());
                });
                self.end_session().await;
                self.schedule_retry(d).await;
            }
        }
    }

    /// Starts a session; returns the settings the network gave it, with the
    /// MTU as set on the link.
    async fn start_session(&mut self, d: &Daemon<'_>) -> Result<data::Settings, String> {
        let cfg = &d.device.data;
        self.open_port(d).await?;
        let slot = d.settings.sim_slot;
        let is_sec = self.selected_is_secondary(d);
        let (link, mux_id, subscription) = data::data_path_for_slot(if is_sec { 2 } else { 1 });
        let apn = match &self.apn {
            Some(apn) => apn.clone(),
            None => {
                let apn = self.pick_apn(is_sec).await;
                log(format!("APN {apn:?}"));
                self.apn.insert(apn).clone()
            }
        };

        let net = |e: std::io::Error| format!("{link}: {e}");
        // The link is dmail's alone: whatever is left of it is stale.
        self.drop_link(link);
        self.netlink
            .add_rmnet(&cfg.ipa_netdev, link, mux_id.into(), netlink::RMNET_FLAGS)
            .map_err(net)?;

        let wds = if is_sec {
            if self.wds2.is_none() {
                let client = Client::new(self.addrs.wds)
                    .map(Rc::new)
                    .map_err(|e| format!("WDS2 client: {e}"))?;
                self._tasks.push(forward_secondary(
                    d.ex,
                    client.clone(),
                    Event::Wds2,
                    self.events.clone(),
                ));
                self.wds2 = Some(client);
            }
            self.wds2.as_ref().unwrap().clone()
        } else {
            self.m.wds.clone()
        };
        data::bind_mux(&wds, self.endpoint, mux_id)
            .await
            .map_err(qmi_error("binding the mux"))?;
        data::bind_subscription(&wds, subscription)
            .await
            .map_err(qmi_error("binding the subscription"))?;
        data::prefer_ipv4(&wds)
            .await
            .map_err(qmi_error("IP family"))?;
        let started = data::start(&wds, &apn)
            .await
            .map_err(qmi_error("starting"))?;
        let handle = match started {
            (Ok(handle), _) => handle,
            (Err(e), why) => return Err(format!("refused: {e}, {why:?}")),
        };
        self.session = Some((handle, slot, link));
        let mut s = data::settings(&wds)
            .await
            .map_err(qmi_error("settings"))?;
        let mtu = s.mtu.unwrap_or(cfg.mtu_max).min(cfg.mtu_max);
        s.mtu = Some(mtu);
        self.netlink.set_up(link, Some(mtu)).map_err(net)?;
        self.netlink
            .add_address(link, s.address, s.prefix)
            .map_err(net)?;
        self.netlink
            .add_default_route(link, ROUTE_METRIC)
            .map_err(net)?;
        let dns: Vec<_> = s.dns.iter().map(ToString::to_string).collect();
        log(format!(
            "data session up on sim {slot} ({link} mux {mux_id}) {apn:?}, mtu {mtu}, dns {}",
            dns.join(" ")
        ));
        Ok(s)
    }

    /// Opens and frames the data port, once per modem life; the data session
    /// and VoLTE both run on it.
    async fn open_port(&mut self, d: &Daemon<'_>) -> Result<(), String> {
        if self.port_ready {
            return Ok(());
        }
        let cfg = &d.device.data;
        data::open_port(&self.m.dpm, self.endpoint, cfg.dpm.rx, cfg.dpm.tx)
            .await
            .map_err(qmi_error("data port"))?;
        data::set_format(
            &self.m.wda,
            self.endpoint,
            cfg.dl_datagrams,
            cfg.dl_datagram_size,
        )
        .await
        .map_err(qmi_error("data format"))?;
        self.netlink
            .set_up(&cfg.ipa_netdev, None)
            .map_err(|e| format!("{}: {e}", cfg.ipa_netdev))?;
        self.port_ready = true;
        Ok(())
    }

    /// Tells resolved whether every lookup goes to the carrier's DNS: only
    /// while the session's default route is the best one, so lookups on
    /// Wi-Fi never wake the modem.
    async fn follow_routes(&mut self, d: &Daemon<'_>) {
        let Some((_, _, link)) = self.session else {
            return;
        };
        if self.dns.is_empty() {
            return;
        }
        let Ok(index) = netlink::index(link) else {
            return;
        };
        let routes = match self.netlink.default_routes() {
            Ok(routes) => routes,
            Err(e) => return log(format!("reading routes: {e}")),
        };
        let ours = routes.iter().find(|&&(oif, _)| oif == index);
        let best = ours.is_some_and(|&(_, metric)| {
            routes
                .iter()
                .all(|&(oif, other)| oif == index || other > metric)
        });
        if self.dns_default == Some(best) {
            return;
        }
        match resolved::set_default_route(d.bus.connection(), index, best).await {
            Ok(()) => {
                let lookups = if best { "every lookup" } else { "no lookups" };
                log(format!("cellular DNS: {lookups}"));
                self.dns_default = Some(best);
            }
            Err(e) => log(format!("cellular DNS: {e}")),
        }
    }

    /// The device's override, else the provider database for the SIM's home
    /// network and provider name, else the modem's default.
    async fn pick_apn(&self, secondary: bool) -> String {
        match config::apn_override(Path::new(config::APN_FILE)) {
            Ok(Some(apn)) => return apn,
            Ok(None) => {}
            Err(e) => log(e),
        }
        let (uim_session, nas) = if secondary {
            if let Some(ref sec) = self.secondary {
                (sec.session, &*sec.nas)
            } else {
                (sim::SESSION_PRIMARY_GW, &*self.m.nas)
            }
        } else {
            (sim::SESSION_PRIMARY_GW, &*self.m.nas)
        };
        let spn = match sim::service_provider_name_for(&self.m.uim, uim_session).await {
            Ok(spn) => spn,
            Err(e) => {
                log(format!("SIM provider name: {e}"));
                None
            }
        };
        match network::home_network(nas).await {
            Ok(Some((mcc, mnc))) => {
                log(format!("home network {mcc} {mnc}, SIM provider {spn:?}"));
                apn::lookup(mcc, mnc, spn.as_deref()).unwrap_or_default()
            }
            Ok(None) => String::new(),
            Err(e) => {
                log(format!("home network: {e}"));
                String::new()
            }
        }
    }

    /// Stops the session, if there is one, and removes the link.
    async fn end_session(&mut self) {
        self.retry_at = None;
        self.dns.clear();
        self.dns_default = None;
        if let Some((handle, slot, link)) = self.session.take() {
            let wds = if slot != self.primary_slot {
                self.wds2.as_deref().unwrap_or(&self.m.wds)
            } else {
                &self.m.wds
            };
            if let Err(e) = data::stop(wds, handle).await {
                log(format!("stopping the data session: {e}"));
            }
            self.drop_link(link);
        } else {
            self.drop_link("rmnet_data0");
        }
    }

    fn drop_link(&self, link: &str) {
        if netlink::index(link).is_ok()
            && let Err(e) = self.netlink.delete_link(link)
        {
            log(format!("removing {link}: {e}"));
        }
    }

    /// Answers first: what follows an unlock or the toggle can take as long
    /// as starting a session.
    async fn on_command(&mut self, d: &mut Daemon<'_>, props: &mut ModemProps, command: Command) {
        match command {
            Command::UnlockPin(pin, reply) => {
                let result = self.unlock(props, pin).await;
                let unlocked = result.is_ok();
                let _ = reply.try_send(result);
                if unlocked {
                    self.sim_ready(d, props).await;
                } else {
                    d.publish_modem(props);
                }
            }
            Command::SetData(enabled, reply) => {
                d.settings.data_enabled = enabled;
                d.save(config::DATA_ENABLED, enabled.into());
                let _ = reply.try_send(Ok(()));
                if enabled {
                    self.refused = false;
                    self.retry = FIRST_RETRY;
                    self.connect(d).await;
                } else {
                    self.end_session().await;
                    d.publish_data("off");
                }
            }
            Command::Reconnect(reply) => {
                if !d.settings.data_enabled {
                    let _ = reply.try_send(Err(Error::NotReady("mobile data is off".into())));
                    return;
                }
                let _ = reply.try_send(Ok(()));
                log("reconnecting mobile data, as asked");
                self.end_session().await;
                self.refused = false;
                self.retry = FIRST_RETRY;
                self.connect(d).await;
            }
            Command::SetRadioPower(powered, reply) => {
                let done = self.set_radio_power(d, props, powered).await;
                let changed_on = powered && done.is_ok();
                let _ = reply.try_send(done);
                if changed_on {
                    self.refresh_network(d, props).await;
                    self.connect(d).await;
                }
            }
            Command::RestartRadio(reply) => {
                if !d.settings.radio_enabled {
                    let _ = reply.try_send(Err(Error::NotReady("the radio is off".into())));
                    return;
                }
                if !self.calls.is_empty() || !self.secondary_calls.is_empty() {
                    let _ = reply.try_send(Err(Error::NotReady("a call is on".into())));
                    return;
                }
                let done = self.restart_radio().await;
                let restarted = done.is_ok();
                let _ = reply.try_send(done);
                if restarted {
                    self.refresh_network(d, props).await;
                    self.connect(d).await;
                }
            }
            // The life loop ends the life for it.
            Command::Restart(reply) => {
                let _ = reply.try_send(Err(Error::Failed("not here".into())));
            }
            Command::SetSimSlot(slot, reply) => {
                let changed = slot != d.settings.sim_slot;
                d.set_sim_slot(slot);
                props.sim_slot = slot;
                let _ = reply.try_send(Ok(()));
                if changed {
                    self.switch_sim(d, props).await;
                } else {
                    d.publish_modem(props);
                }
            }
            Command::SetDeliveryReports(enabled, reply) => {
                d.set_delivery_reports(enabled, reply).await;
            }
            Command::Dial(number, reply) => {
                let is_secondary = self.selected_is_secondary(d);
                if let Err(e) = check_dial_dsds_conflict(
                    is_secondary,
                    self.primary_slot,
                    &self.calls,
                    self.secondary.as_ref().map(|s| s.slot),
                    &self.secondary_calls,
                ) {
                    let _ = reply.try_send(Err(e));
                    return;
                }
                let voice = if is_secondary {
                    self.secondary.as_ref().map_or(&self.m.voice, |s| &s.voice)
                } else {
                    &self.m.voice
                };
                let id = voice::dial(voice, &number)
                    .await
                    .map_err(call_error)
                    .and_then(|raw_id| encode_call_id(raw_id, is_secondary));
                let _ = reply.try_send(id);
            }
            Command::DialOnSlot(number, slot, reply) => {
                let secondary = self
                    .secondary
                    .as_ref()
                    .map(|s| (s.slot, s.sim, s.net.state.as_str()));
                let allow_emergency = is_emergency_number(&number);
                let target = check_slot_for_action(
                    d.settings.radio_enabled,
                    slot,
                    self.primary_slot,
                    self.sim,
                    &self.primary_net.state,
                    secondary,
                    allow_emergency,
                )
                .and_then(|is_sec| {
                    check_dial_dsds_conflict(
                        is_sec,
                        self.primary_slot,
                        &self.calls,
                        self.secondary.as_ref().map(|s| s.slot),
                        &self.secondary_calls,
                    )?;
                    Ok(is_sec)
                });
                let is_secondary = match target {
                    Ok(is_sec) => is_sec,
                    Err(e) => {
                        let _ = reply.try_send(Err(e));
                        return;
                    }
                };
                let voice = if is_secondary {
                    self.secondary.as_ref().map_or(&self.m.voice, |s| &s.voice)
                } else {
                    &self.m.voice
                };
                let id = voice::dial(voice, &number)
                    .await
                    .map_err(call_error)
                    .and_then(|raw_id| encode_call_id(raw_id, is_secondary));
                let _ = reply.try_send(id);
            }
            Command::Answer(id, reply) => {
                let (in_sec, raw_id) = match resolve_call_target(
                    &self.calls,
                    &self.secondary_calls,
                    self.secondary.is_some(),
                    id,
                    false,
                ) {
                    Ok(target) => target,
                    Err(e) => {
                        let _ = reply.try_send(Err(e));
                        return;
                    }
                };
                let voice = self.voice_client(in_sec);
                let done = voice::answer(voice, raw_id).await;
                let _ = reply.try_send(done.map_err(call_error));
            }
            Command::Hangup(id, reply) => {
                let (in_sec, raw_id) = match resolve_call_target(
                    &self.calls,
                    &self.secondary_calls,
                    self.secondary.is_some(),
                    id,
                    true,
                ) {
                    Ok(target) => target,
                    Err(e) => {
                        let _ = reply.try_send(Err(e));
                        return;
                    }
                };
                // Marked first: the call's end can come in before the reply.
                let ringing = |t: &&mut Tracked| {
                    t.call.id == raw_id
                        && matches!(t.call.state, voice::State::Incoming | voice::State::Waiting)
                };
                let list = if in_sec {
                    &mut self.secondary_calls
                } else {
                    &mut self.calls
                };
                let declined = match list.iter_mut().find(ringing) {
                    Some(t) => {
                        t.declined = true;
                        true
                    }
                    None => false,
                };
                let voice = self.voice_client(in_sec);
                let done = voice::end(voice, raw_id).await;
                if declined
                    && done.is_err()
                    && let Some(t) = (if in_sec {
                        &mut self.secondary_calls
                    } else {
                        &mut self.calls
                    })
                    .iter_mut()
                    .find(|t| t.call.id == raw_id)
                {
                    t.declined = false;
                }
                let _ = reply.try_send(done.map_err(call_error));
            }
            Command::LocationStart(name, reply) => {
                let added = d.location.insert(name.clone());
                let started = self.update_gnss(d).await;
                if started.is_err() && added {
                    d.location.remove(&name);
                }
                let _ = reply.try_send(started);
            }
            Command::LocationStop(name, reply) => {
                d.location.remove(&name);
                let _ = reply.try_send(self.update_gnss(d).await);
            }
            Command::NameLost(name) => {
                if d.location.remove(&name)
                    && let Err(e) = self.update_gnss(d).await
                {
                    log(format!("location: {e:?}"));
                }
            }
            Command::Hold(id, hold, reply) => {
                let (in_sec, raw_id) = match resolve_call_target(
                    &self.calls,
                    &self.secondary_calls,
                    self.secondary.is_some(),
                    id,
                    false,
                ) {
                    Ok(target) => target,
                    Err(e) => {
                        let _ = reply.try_send(Err(e));
                        return;
                    }
                };
                let states: Vec<_> = (if in_sec {
                    &self.secondary_calls
                } else {
                    &self.calls
                })
                .iter()
                .map(|t| (t.call.id, t.call.state))
                .collect();
                let voice = self.voice_client(in_sec);
                let done = match voice::can_switch_hold(&states, raw_id, hold) {
                    Ok(()) => voice::switch_hold(voice).await.map_err(call_error),
                    Err(e) => Err(e),
                };
                let _ = reply.try_send(done);
            }
            Command::SendDtmf(id, digits, reply) => {
                let (in_sec, raw_id) = match resolve_call_target(
                    &self.calls,
                    &self.secondary_calls,
                    self.secondary.is_some(),
                    id,
                    false,
                ) {
                    Ok(target) => target,
                    Err(e) => {
                        let _ = reply.try_send(Err(e));
                        return;
                    }
                };
                let client = self.voice_client(in_sec).clone();
                d.ex.spawn(async move {
                    let done = voice::dtmf(&client, raw_id, &digits).await;
                    let _ = reply.try_send(done.map_err(call_error));
                })
                .detach();
            }
            Command::Send(peer, text, reply) => {
                let (is_secondary, slot) = resolve_default_send_target(
                    d.settings.sim_slot,
                    self.primary_slot,
                    self.secondary.as_ref().map(|s| s.slot),
                );
                let id = match d
                    .store
                    .lock()
                    .unwrap()
                    .add_outgoing_on_slot(&peer, &text, now(), slot)
                {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = reply.try_send(Err(Error::Failed(format!("message store: {e}"))));
                        return;
                    }
                };
                let _ = reply.try_send(Ok(id));
                let report = d.settings.delivery_reports;
                let wms = if is_secondary {
                    self.secondary.as_ref().map_or(&self.m.wms, |s| &s.wms)
                } else {
                    &self.m.wms
                }
                .clone();
                let task = send(d.bus.clone(), d.store.clone(), wms, id, report);
                d.ex.spawn(task).detach();
            }
            Command::SendOnSlot(peer, text, slot, reply) => {
                let secondary = self
                    .secondary
                    .as_ref()
                    .map(|s| (s.slot, s.sim, s.net.state.as_str()));
                let is_secondary = match check_slot_for_action(
                    d.settings.radio_enabled,
                    slot,
                    self.primary_slot,
                    self.sim,
                    &self.primary_net.state,
                    secondary,
                    false,
                ) {
                    Ok(is_sec) => is_sec,
                    Err(e) => {
                        let _ = reply.try_send(Err(e));
                        return;
                    }
                };
                let id = match d
                    .store
                    .lock()
                    .unwrap()
                    .add_outgoing_on_slot(&peer, &text, now(), slot)
                {
                    Ok(id) => id,
                    Err(e) => {
                        let _ = reply.try_send(Err(Error::Failed(format!("message store: {e}"))));
                        return;
                    }
                };
                let _ = reply.try_send(Ok(id));
                let report = d.settings.delivery_reports;
                let wms = if is_secondary {
                    self.secondary.as_ref().map_or(&self.m.wms, |s| &s.wms)
                } else {
                    &self.m.wms
                }
                .clone();
                let task = send(d.bus.clone(), d.store.clone(), wms, id, report);
                d.ex.spawn(task).detach();
            }
        }
    }

    /// Turns the cellular radio off (LPM) or online.
    async fn set_radio_power(
        &mut self,
        d: &mut Daemon<'_>,
        props: &mut ModemProps,
        powered: bool,
    ) -> Result<(), Error> {
        let failed = |e: qmi::Error| Error::Failed(format!("the modem refused: {e}"));
        if !powered {
            log("turning cellular radio off");
            self.end_session().await;
            d.publish_data("off");
            modem::set_low_power(&self.m.dms).await.map_err(failed)?;
            d.settings.radio_enabled = false;
            d.save(config::RADIO_ENABLED, 0);
            props.radio_powered = false;
            props.state = "off".into();
            props.technology = "none".into();
            props.signal = 0;
            props.operator.clear();
            props.roaming = false;
            props.attached = false;
            props.ims = "off".into();
            self.attached = false;
            self.primary_net.attached = false;
            self.primary_net.state = "off".into();
            self.primary_net.technology = "none".into();
            self.primary_net.signal = 0;
            self.primary_net.operator.clear();
            self.primary_net.roaming = false;
            if let Some(ref mut sec) = self.secondary {
                sec.net.attached = false;
                sec.net.state = "off".into();
                sec.net.technology = "none".into();
                sec.net.signal = 0;
                sec.net.operator.clear();
                sec.net.roaming = false;
            }
            self.ims = Registration::Off;
            self.ims_has_bearer = false;
            self.ims_wake_until = None;
            self._ims_wake_task = None;
            self.sec_ims = Registration::Off;
            self.sec_ims_has_bearer = false;
            self.sec_ims_wake_until = None;
            self._sec_ims_wake_task = None;
            self.sync_modem_props(d, props);
        } else {
            log("turning cellular radio on");
            modem::set_online(&self.m.dms).await.map_err(failed)?;
            d.settings.radio_enabled = true;
            d.save(config::RADIO_ENABLED, 1);
            props.radio_powered = true;
            self.refused = false;
            self.retry = FIRST_RETRY;
            if d.device.ims.is_some() {
                self.ims = Registration::Registering;
                self.arm_primary_ims_wake(d);
                self.hold_voice_preference().await;
                if self.secondary.is_some() {
                    self.sec_ims = Registration::Registering;
                    self.arm_secondary_ims_wake(d);
                    self.hold_secondary_voice_preference().await;
                }
                self.nudge_ims_wake();
            }
            self.sync_modem_props(d, props);
        }
        Ok(())
    }

    /// Radio off and on: the modem registers anew and asks for packet
    /// service again, even after a refusal (DESIGN.md, Open, 1). Publishes
    /// nothing: the caller answers first.
    async fn restart_radio(&mut self) -> Result<(), Error> {
        log("restarting the radio, as asked");
        let failed = |e: qmi::Error| Error::Failed(format!("the modem refused: {e}"));
        self.end_session().await;
        modem::set_low_power(&self.m.dms).await.map_err(failed)?;
        Timer::after(RADIO_OFF).await;
        modem::set_online(&self.m.dms).await.map_err(failed)?;
        self.refused = false;
        self.retry = FIRST_RETRY;
        Ok(())
    }

    /// Moves SMS and data to the SIM in the newly chosen slot.
    async fn switch_sim(&mut self, d: &Daemon<'_>, props: &mut ModemProps) {
        log(format!(
            "switching default data/SMS/voice slot to sim {} (keeping both standby sessions alive)",
            d.settings.sim_slot
        ));
        self.end_session().await;
        // A refusal was the old SIM's; packet service stays attached through
        // the switch, so nothing else would clear it.
        self.refused = false;
        self.retry = FIRST_RETRY;
        self.apn = None;
        if let Err(e) = self.open_sim(d, props).await {
            log(e);
        }
        self.refresh_network(d, props).await;
        self.refresh_secondary_network(d, props).await;
        self.connect(d).await;
    }

    fn voice_client(&self, is_secondary: bool) -> &Rc<Client> {
        if is_secondary
            && let Some(ref sec) = self.secondary
        {
            return &sec.voice;
        }
        &self.m.voice
    }

    /// One PIN attempt. The PIN goes no further than the modem. Publishes
    /// nothing: the caller answers first.
    async fn unlock(&mut self, props: &mut ModemProps, pin: String) -> Result<(), Error> {
        if self.sim != Sim::Locked {
            return Err(Error::NotReady("the SIM is not locked".into()));
        }
        let verified = sim::verify_pin1(&self.m.uim, pin.as_bytes()).await;
        drop(pin);
        let (outcome, retries) = verified.map_err(|e| Error::Failed(e.to_string()))?;
        if let Some((left, _)) = retries {
            props.pin_retries = left.into();
        }
        match outcome {
            Ok(()) => {
                self.sim = Sim::Ready;
                Ok(())
            }
            Err(e) => Err(Error::WrongPin(format!(
                "{e}; {} tries left",
                props.pin_retries
            ))),
        }
    }

    async fn on_wms(&mut self, d: &Daemon<'_>, msg: Message) {
        let wms = self.m.wms.clone();
        self.handle_wms(d, &wms, self.primary_slot, msg).await;
    }

    async fn on_wms_secondary(&mut self, d: &Daemon<'_>, msg: Message) {
        let Some(ref sec) = self.secondary else {
            return;
        };
        let wms = sec.wms.clone();
        let slot = sec.slot;
        self.handle_wms(d, &wms, slot, msg).await;
    }

    async fn handle_wms(&self, d: &Daemon<'_>, wms: &Client, slot: u8, msg: Message) {
        if msg.id != wms::EVENT_REPORT {
            return;
        }
        for incoming in wms::parse_event(&msg) {
            match incoming {
                wms::Incoming::Transferred {
                    ack,
                    transaction,
                    format,
                    tpdu,
                    on_ims,
                } => {
                    // Stored before the ack: if dmail dies in between, the
                    // network sends it again and the store ignores the copy.
                    if format == FORMAT_GW_PP {
                        receive_on_slot(d, &tpdu, true, slot).await;
                    } else {
                        log(format!("ignoring an SMS in format {format}"));
                    }
                    if ack && let Err(e) = wms::ack(wms, transaction, on_ims).await {
                        log(format!("SMS ack: {e}"));
                    }
                }
                wms::Incoming::Stored { storage, index } => {
                    self.read_stored(d, wms, slot, storage, index, true).await;
                }
            }
        }
    }

    /// Reads one message the modem stored. It stays where it is: the store
    /// ignores a PDU it already has.
    async fn read_stored(
        &self,
        d: &Daemon<'_>,
        wms: &Client,
        slot: u8,
        storage: u8,
        index: u32,
        announce: bool,
    ) {
        match wms::raw_read(wms, storage, index).await {
            Ok((_, raw)) => match pdu::skip_smsc(&raw) {
                Ok(tpdu) => receive_on_slot(d, tpdu, announce, slot).await,
                Err(e) => log(format!("stored SMS {storage}/{index}: {e}")),
            },
            Err(e) => log(format!("reading stored SMS {storage}/{index}: {e}")),
        }
    }

    /// Takes in what the SIM and the modem stored while dmail was not
    /// listening, without announcing it.
    async fn import_stored(&self, d: &Daemon<'_>, client: &Client, slot: u8) {
        for storage in [0, 1] {
            // The SIM's storage answers a while after the SIM opens.
            let list = move || async move {
                wms::list(client, storage)
                    .await
                    .map_err(|e| ("listing stored SMS", e))
            };
            match when_ready(list).await {
                Ok(indexes) => {
                    for index in indexes {
                        self.read_stored(d, client, slot, storage, index, false).await;
                    }
                }
                Err((step, e)) => log(format!("{step} in {storage}: {e}")),
            }
        }
    }
}

/// Decodes and stores one received TPDU: a message, announcing finished
/// ones, or a status report.
pub(crate) async fn receive(d: &Daemon<'_>, tpdu: &[u8], announce: bool) {
    receive_on_slot(d, tpdu, announce, 1).await;
}

pub(crate) async fn receive_on_slot(d: &Daemon<'_>, tpdu: &[u8], announce: bool, slot: u8) {
    let m = match pdu::decode(tpdu) {
        Ok(pdu::Tpdu::Deliver(m)) => m,
        Ok(pdu::Tpdu::StatusReport(r)) => return settle(d, &r).await,
        Ok(pdu::Tpdu::PortData(p)) => return port_data(d, tpdu, &p),
        Err(e) => {
            log(format!("undecodable SMS: {e}"));
            return;
        }
    };
    let now = now();
    let done = {
        let mut store = d.store.lock().unwrap();
        store.receive_on_slot(tpdu, &m, now, slot).and_then(|done| {
            let stale = store.flush_stale_parts(now)?;
            Ok(done.into_iter().chain(stale).collect::<Vec<_>>())
        })
    };
    match done {
        Ok(messages) if announce => {
            for (id, peer) in messages {
                d.bus.message_received(id, &peer);
            }
        }
        Ok(_) => {}
        Err(e) => log(format!("storing an SMS: {e}")),
    }
}

/// How long a notice with no expiry of its own waits: a week, as MMSCs
/// commonly keep messages.
const MMS_EXPIRY: i64 = 7 * 24 * 60 * 60;

/// 8-bit data to an application port. A WAP push of an MMS notice is kept
/// until the message is fetched (on a SIT modem; see sit::life). A push
/// split over several SMS waits in the store for its other parts: the SMS
/// are acked as they come, so a part held only in memory would be lost.
/// Every backend sends its port data here.
pub(crate) fn port_data(d: &Daemon<'_>, tpdu: &[u8], p: &pdu::PortData) {
    use crate::mms::{self, pdu::Expiry};
    if p.port != mms::WAP_PUSH_PORT {
        return log(format!(
            "SMS data for port {}, {} octets: not read",
            p.port,
            p.data.len()
        ));
    }
    let joined;
    let data = match p.part {
        None => &p.data,
        Some(part) => match d.store.lock().unwrap().port_part(tpdu, p, part, now()) {
            Ok(Some(data)) => {
                joined = data;
                &joined
            }
            Ok(None) => {
                return log(format!(
                    "WAP push part {} of {}: kept",
                    part.sequence, part.total
                ));
            }
            Err(e) => return log(format!("storing a WAP push part: {e}")),
        },
    };
    let push = match mms::wsp::push(data) {
        Ok(push) => push,
        Err(e) => return log(format!("WAP push: {e}")),
    };
    if push.content_type.media != "application/vnd.wap.mms-message" {
        return log(format!("WAP push of {}: not read", push.content_type.media));
    }
    let n = match mms::pdu::notification(push.body) {
        Ok(Some(n)) => n,
        Ok(None) => return log("MMS push other than a notice: not read"),
        Err(e) => return log(format!("MMS notice: {e}")),
    };
    let now = now();
    let expires = match n.expiry {
        Some(Expiry::At(t)) => t,
        Some(Expiry::After(s)) => now.saturating_add(s.min(i64::MAX as u64) as i64),
        None => now + MMS_EXPIRY,
    };
    let sender = n.from.as_deref().unwrap_or(&p.sender);
    let kept = d.store.lock().unwrap().mms_notice(
        &n.transaction_id,
        &n.location,
        sender,
        n.size,
        now,
        expires,
    );
    match kept {
        Ok(true) => log(format!(
            "MMS notice: {} octets to fetch",
            n.size.unwrap_or(0)
        )),
        Ok(false) => log("MMS notice again: known"),
        Err(e) => log(format!("storing an MMS notice: {e}")),
    }
}

/// Settles a sent message's state once every part has its report.
async fn settle(d: &Daemon<'_>, r: &pdu::StatusReport) {
    log(format!(
        "status report for reference {}: status {:#04x}",
        r.reference, r.status
    ));
    let Some(outcome) = r.outcome() else {
        return;
    };
    let settled = d
        .store
        .lock()
        .unwrap()
        .report(&r.recipient, r.reference, outcome);
    match settled {
        Ok(Some((id, state))) => {
            d.bus.message_changed(id, &state);
        }
        Ok(None) => {}
        Err(e) => log(format!("storing a status report: {e}")),
    }
}

/// Sends a stored outgoing message, part by part; with `report`, every part
/// asks for a status report.
async fn send(bus: Bus, store: Arc<Mutex<Store>>, wms: Rc<Client>, id: u64, report: bool) {
    let message = store.lock().unwrap().outgoing(id);
    let parts = match message {
        Ok(Some((peer, text))) => pdu::encode_submit(&peer, &text, (now() & 0xff) as u8, report)
            .map_err(|e| e.to_string()),
        Ok(None) => return,
        Err(e) => Err(e.to_string()),
    };
    let sent = match parts {
        Ok(parts) => send_parts(&store, &wms, id, &parts, report).await,
        Err(e) => Err(e),
    };
    let state = match sent {
        Ok(()) => "sent",
        Err(e) => {
            log(format!("SMS {id} not sent: {e}"));
            "failed"
        }
    };
    if let Err(e) = store.lock().unwrap().set_state(id, state) {
        log(format!("SMS {id}: {e}"));
    }
    bus.message_changed(id, state);
}

/// Sends the parts in order. A part asking for a report is recorded as soon
/// as it is out, before its report can arrive.
async fn send_parts(
    store: &Mutex<Store>,
    wms: &Client,
    id: u64,
    parts: &[Vec<u8>],
    report: bool,
) -> Result<(), String> {
    for part in parts {
        match wms::raw_send(wms, part).await {
            Ok((Ok(reference), _)) => {
                if report && let Err(e) = store.lock().unwrap().await_report(id, reference) {
                    log(format!("SMS {id}: {e}"));
                }
            }
            Ok((Err(e), cause)) => return Err(format!("{e}, cause {cause:?}")),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

impl Life {
    /// Looks for the modem's GNSS engine. With nobody wanting location it
    /// makes sure the engine is locked, as it would be after a stop.
    async fn find_gnss(&mut self, d: &Daemon<'_>) {
        let addr = match qrtr::find(service::LOC).await {
            Ok(Some(s)) => s.addr,
            Ok(None) => {
                log("location: the modem has no GNSS engine");
                d.bus
                    .update_location(|p| *p = LocationProps::with_state("unavailable"));
                return;
            }
            Err(e) => {
                log(format!("location: QRTR lookup: {e}"));
                return;
            }
        };
        self.gnss = Some(Gnss {
            addr,
            session: None,
            status: None,
            satellites: Vec::new(),
            used: Vec::new(),
            xtra: None,
            xtra_failed: Rc::default(),
        });
        d.bus
            .update_location(|p| *p = LocationProps::with_state("off"));
        if d.location.is_empty() {
            lock_gnss(addr, true).await;
        } else if let Err(e) = self.update_gnss(d).await {
            log(format!("location: {e:?}"));
        }
    }

    /// Runs the GNSS session while anyone wants location, and only then.
    async fn update_gnss(&mut self, d: &Daemon<'_>) -> Result<(), Error> {
        let wanted = !d.location.is_empty();
        let Some(g) = &mut self.gnss else {
            if wanted {
                return Err(Error::NotSupported("the modem has no GNSS engine".into()));
            }
            return Ok(());
        };
        match (wanted, g.session.is_some()) {
            (true, false) => {
                let session = start_gnss(d.ex, g.addr, self.events.clone())
                    .await
                    .map_err(|e| {
                        log(format!("location: {e}"));
                        Error::Failed(e)
                    })?;
                g.session = Some(session);
                g.status = None;
                g.satellites.clear();
                g.used.clear();
                log("location: engine on");
                g.refresh_xtra(d);
                d.bus
                    .update_location(|p| *p = LocationProps::with_state("searching"));
            }
            (false, true) => {
                self.stop_gnss().await;
                d.bus
                    .update_location(|p| *p = LocationProps::with_state("off"));
            }
            _ => {}
        }
        Ok(())
    }

    /// Ends the session, if one runs, and locks the engine again.
    async fn stop_gnss(&mut self) {
        let Some(g) = &mut self.gnss else {
            return;
        };
        let Some((session, task)) = g.session.take() else {
            return;
        };
        drop(task);
        if let Err(e) = location::stop(&session, GNSS_SESSION).await {
            log(format!("location: stopping the session: {e}"));
        }
        // Closing the client ends whatever the stop left.
        drop(session);
        lock_gnss(g.addr, false).await;
        log("location: engine off");
    }

    async fn on_gnss(&mut self, d: &Daemon<'_>, msg: Message) {
        let Some(g) = &mut self.gnss else {
            return;
        };
        match msg.id {
            location::POSITION_REPORT => {
                let Some(r) = location::parse_report(&msg) else {
                    return;
                };
                if g.status != Some(r.status) {
                    log(format!("location: {}", location::status_name(r.status)));
                    g.status = Some(r.status);
                }
                d.nmea.send(&r);
                if let Some(fix) = bus_fix(&r) {
                    g.used = r.used_signals;
                    let satellites = bus_satellites(&g.satellites, &g.used);
                    d.bus.update_location(|p| {
                        p.state = "fixed".into();
                        p.fix = Some(fix);
                        p.satellites_used = r.used;
                        p.satellites = satellites;
                    });
                }
            }
            location::SATELLITES => {
                if let Some(satellites) = location::parse_satellites(&msg) {
                    g.satellites = satellites;
                    let tracked = location::tracked(&g.satellites);
                    let satellites = bus_satellites(&g.satellites, &g.used);
                    d.bus.update_location(|p| {
                        p.satellites_tracked = tracked;
                        p.satellites = satellites;
                    });
                }
            }
            location::XTRA_WANTED => {
                log("location: the engine asks for predicted orbits");
                g.refresh_xtra(d);
            }
            location::INJECT_TIME_WANTED => {
                let ctl = match Client::new(g.addr) {
                    Ok(ctl) => ctl,
                    Err(e) => return log(format!("location: QMI client: {e}")),
                };
                match location::inject_time(&ctl).await {
                    Ok(true) => log("location: gave the engine the time it asked for"),
                    Ok(false) => {}
                    Err(e) => log(format!("location: injecting time: {e}")),
                }
            }
            _ => {}
        }
    }
}

/// A position report as Location1 publishes it, if it is a fix.
pub(crate) fn bus_fix(r: &location::Report) -> Option<bus::Fix> {
    if !r.is_fix() {
        return None;
    }
    let wide = |v: Option<f32>| v.map(f64::from);
    Some(bus::Fix {
        latitude: r.latitude?,
        longitude: r.longitude?,
        accuracy: wide(r.accuracy).map_or(f64::NAN, |a| a * to_68(r.confidence)),
        vertical_accuracy: wide(r.vertical_accuracy),
        speed_accuracy: wide(r.speed_accuracy),
        heading_accuracy: wide(r.heading_accuracy),
        altitude: wide(r.altitude),
        speed: wide(r.speed),
        heading: wide(r.heading),
        time: r.time_ms.map_or_else(|| now() * 1000, |t| t as i64),
    })
}

/// What turns a horizontal radius of `confidence` percent into the radius
/// of 68%, for a circular normal error: r(p) grows as sqrt(-ln(1 - p)).
fn to_68(confidence: Option<u8>) -> f64 {
    confidence.map_or(1.0, |c| {
        let c = f64::from(c) / 100.0;
        ((1.0f64 - 0.68).ln() / (1.0 - c).ln()).sqrt()
    })
}

/// The satellite report as Location1 lists it, each signal marked used
/// when the last fix used it. A used list without signals marks every
/// signal of the satellite.
fn bus_satellites(list: &[location::Satellite], used: &[(u16, u64)]) -> Vec<bus::Satellite> {
    list.iter()
        .filter_map(|s| {
            let system = location::system_name(s.system)?;
            let band = location::signal(s);
            let wide = |v: Option<f32>| v.map(f64::from);
            Some(bus::Satellite {
                system,
                number: location::number(s)?,
                band: band.map_or("", |b| b.0),
                frequency: band.map(|b| b.1),
                cn0: wide(s.cn0),
                elevation: wide(s.elevation),
                azimuth: wide(s.azimuth),
                tracked: s.tracked,
                used: used.iter().any(|&(id, signals)| {
                    id == location::used_id(s) && (signals == 0 || signals & s.signal != 0)
                }),
                ephemeris: s.ephemeris,
                almanac: s.almanac,
            })
        })
        .collect()
}

/// Unlocks the engine and starts a session that reports every second. Its
/// reports come as `Event::Gnss`.
async fn start_gnss(
    ex: &LocalExecutor<'static>,
    addr: Addr,
    tx: Sender<Event>,
) -> Result<(Rc<Client>, Task<()>), String> {
    let ctl = Client::new(addr).map_err(|e| format!("QMI client: {e}"))?;
    location::set_engine_lock(&ctl, location::LOCK_NONE)
        .await
        .map_err(qmi_error("unlocking the engine"))?;
    let started = async {
        let session = Rc::new(Client::new(addr).map_err(|e| format!("QMI client: {e}"))?);
        location::register(&session)
            .await
            .map_err(|e| format!("registering for reports: {e}"))?;
        match location::inject_time(&ctl).await {
            Ok(true) => log("location: gave the engine the time"),
            Ok(false) => log("location: the clock is not synchronized, no time for the engine"),
            Err(e) => log(format!("location: injecting time: {e}")),
        }
        location::start(&session, GNSS_SESSION)
            .await
            .map_err(|e| format!("starting the session: {e}"))?;
        Ok::<_, String>(session)
    };
    let session = match started.await {
        Ok(session) => session,
        Err(e) => {
            lock_gnss(addr, false).await;
            return Err(e);
        }
    };
    let task = forward_gnss(ex, session.clone(), tx);
    Ok((session, task))
}

/// Locks the engine: nobody may start a session. `if_needed` asks first and
/// leaves an engine that is already locked alone.
async fn lock_gnss(addr: Addr, if_needed: bool) {
    let locked = async {
        let ctl = Client::new(addr)?;
        if if_needed && location::engine_lock(&ctl).await? == location::LOCK_ALL {
            return Ok(false);
        }
        location::set_engine_lock(&ctl, location::LOCK_ALL).await?;
        Ok::<_, qmi::Error>(true)
    };
    match locked.await {
        Ok(true) if if_needed => log("location: locked the engine, which was left unlocked"),
        Ok(_) => {}
        Err(e) => log(format!("location: locking the engine: {e}")),
    }
}

/// Passes the session's reports on. Its socket failing ends only the
/// reports: the modem going away is noticed on the name service.
fn forward_gnss(ex: &LocalExecutor<'static>, client: Rc<Client>, tx: Sender<Event>) -> Task<()> {
    ex.spawn(async move {
        loop {
            match client.indication().await {
                Ok(msg) => {
                    if tx.send(Event::Gnss(msg)).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    log(format!("location: QMI socket: {e}"));
                    return;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_accuracy_becomes_68_percent() {
        // The 12R's 39%: one standard deviation of a circular error.
        assert!((to_68(Some(39)) - 1.518).abs() < 1e-3);
        assert!((to_68(Some(68)) - 1.0).abs() < 1e-9);
        assert_eq!(to_68(None), 1.0);
    }

    #[test]
    fn finds_the_modem_remoteproc_by_name() {
        let class = std::env::temp_dir().join(format!("dmail-rproc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&class);
        for (dir, name) in [("remoteproc0", "adsp\n"), ("remoteproc1", "modem\n")] {
            std::fs::create_dir_all(class.join(dir)).unwrap();
            std::fs::write(class.join(dir).join("name"), name).unwrap();
        }
        assert_eq!(modem_remoteproc(&class), Some(class.join("remoteproc1")));
        std::fs::write(class.join("remoteproc1").join("name"), "cdsp\n").unwrap();
        assert_eq!(modem_remoteproc(&class), None);
        std::fs::remove_dir_all(&class).unwrap();
        assert_eq!(modem_remoteproc(&class), None);
    }

    #[test]
    fn waits_for_a_crash_until_cancelled() {
        let state = std::env::temp_dir().join(format!("dmail-state-{}", std::process::id()));
        std::fs::write(&state, "crashed\n").unwrap();
        let cancel = Cancel::new().unwrap();
        assert!(wait_crashed(&state, &cancel.0).unwrap());
        // A regular file never reports POLLPRI, so only the cancel ends this.
        std::fs::write(&state, "running\n").unwrap();
        let fd = cancel.0.clone();
        let path = state.clone();
        let waiter = std::thread::spawn(move || wait_crashed(&path, &fd).unwrap());
        drop(cancel);
        assert!(!waiter.join().unwrap());
        std::fs::remove_file(&state).unwrap();
    }

    #[test]
    fn radio_power_cycle_with_the_same_technology_reads_the_signal_again() {
        // Radio off sets Modem1.Technology to "none" and the signal to 0,
        // but leaves the last Shown snapshot in place. Coming back on with
        // the same type must still read the signal again: the comparison is
        // with Modem1.Technology, not with the old snapshot.
        let serving = network::Serving {
            registration: 1,
            packet: 1,
            radios: vec![12], // NR5G
            roaming: None,
            plmn: None,
        };
        let shown = network::shown_from(&serving, None);
        assert_eq!(shown.technology.as_str(), "5g");

        // The old snapshot equals the new one, so comparing snapshots would
        // call the network unchanged and never read the signal (0 after off).
        assert_eq!(shown, network::shown_from(&serving, None));
        // The judgment the daemon uses compares with the published type.
        assert!(radio_changed(shown.technology.as_str(), "none"));
        assert!(!radio_changed(shown.technology.as_str(), "5g"));
    }

    #[test]
    fn voice_preference_uses_voice_centric_only_when_registered() {
        let off = voice_preference_for_ims(Registration::Off);
        let registering = voice_preference_for_ims(Registration::Registering);
        let registered = voice_preference_for_ims(Registration::Registered);
        assert_eq!(off.usage, Some(network::DATA_CENTRIC));
        assert_eq!(registering.usage, Some(network::DATA_CENTRIC));
        assert_eq!(registered.usage, Some(network::VOICE_CENTRIC));
        let now = Instant::now();
        let waking = voice_preference_for_ims_at(
            Registration::Registering,
            Some(now + IMS_VOICE_WAKE_WINDOW),
            now + Duration::from_secs(5),
        );
        let expired = voice_preference_for_ims_at(
            Registration::Registering,
            Some(now + IMS_VOICE_WAKE_WINDOW),
            now + IMS_VOICE_WAKE_WINDOW,
        );
        assert_eq!(waking.usage, Some(network::VOICE_CENTRIC));
        assert_eq!(expired.usage, Some(network::DATA_CENTRIC));
        let bearer_held = voice_preference_for_slot_at(
            Registration::Registering,
            true,
            Some(now + IMS_VOICE_WAKE_WINDOW),
            now + IMS_VOICE_WAKE_WINDOW + Duration::from_secs(300),
        );
        assert_eq!(bearer_held.usage, Some(network::VOICE_CENTRIC));
        assert_eq!(
            effective_slot_ims(Registration::Registering, true),
            Registration::Registered
        );
        assert_eq!(
            effective_slot_ims(Registration::Registering, false),
            Registration::Registering
        );
        for p in [off, registering, registered] {
            assert_eq!(p.voice, Some(network::VOICE_PS_PREFERRED));
            assert_eq!(p.service_domain, Some(network::SERVICE_DOMAIN_PS_ONLY));
        }
    }

    #[test]
    fn voice_preference_debounce_suppresses_identical_writes_within_two_seconds() {
        let data = voice_preference_for_ims(Registration::Off);
        let voice = voice_preference_for_ims(Registration::Registered);
        let t0 = Instant::now();
        assert!(should_send_voice_preference(None, data, t0));
        assert!(!should_send_voice_preference(
            Some((t0, data)),
            data,
            t0 + Duration::from_millis(1999)
        ));
        assert!(should_send_voice_preference(
            Some((t0, data)),
            data,
            t0 + VOICE_PREF_DEBOUNCE
        ));
        assert!(should_send_voice_preference(
            Some((t0, data)),
            voice,
            t0 + Duration::from_millis(100)
        ));
    }

    #[test]
    fn sim_plan_preserves_dual_sim_standby_when_switching_preferred_slot() {
        let present_card = sim::Card {
            state: sim::CARD_PRESENT,
            error: 0,
            apps: vec![sim::App {
                kind: sim::APP_USIM,
                state: sim::APP_READY,
                perso_state: 0,
                perso_feature: 0,
                aid: vec![0xa0, 0x00, 0x87],
                pin1: sim::Pin::Disabled,
                pin1_retries: 3,
                puk1_retries: 10,
            }],
        };
        let empty_card = sim::Card {
            state: 0,
            error: 3,
            apps: Vec::new(),
        };
        let both = [present_card.clone(), present_card.clone()];
        // Existing primary=1, secondary=2 stays intact even when user picks slot 2.
        assert_eq!(
            plan_sim_sessions(&both, Some(1), Some(2), 2),
            Some(SimPlan {
                primary_slot: 1,
                secondary_slot: Some(2),
            })
        );
        // Unprovisioned dual cards pick preferred slot as primary and the other as secondary.
        assert_eq!(
            plan_sim_sessions(&both, None, None, 2),
            Some(SimPlan {
                primary_slot: 2,
                secondary_slot: Some(1),
            })
        );
        // Single present card uses primary only.
        assert_eq!(
            plan_sim_sessions(&[present_card, empty_card.clone()], Some(1), None, 2),
            Some(SimPlan {
                primary_slot: 1,
                secondary_slot: None,
            })
        );
        assert_eq!(plan_sim_sessions(&[empty_card], None, None, 1), None);
    }

    fn tracked_call(raw_id: u8, state: voice::State, incoming: bool, number: &str) -> Tracked {
        Tracked {
            call: voice::Call {
                id: raw_id,
                state,
                incoming,
                number: number.into(),
            },
            started: 10,
            connected: if state == voice::State::Active { 12 } else { 0 },
            declined: false,
        }
    }

    #[test]
    fn call_id_encoding_prevents_dual_sim_collision() {
        let p_id = encode_call_id(1, false).unwrap();
        let s_id = encode_call_id(1, true).unwrap();
        assert_eq!((p_id, s_id), (1, 129));
        assert_ne!(p_id, s_id);
        assert_eq!(decode_call_id(p_id), (false, 1));
        assert_eq!(decode_call_id(s_id), (true, 1));

        let primary = vec![tracked_call(1, voice::State::Active, false, "10086")];
        let secondary = vec![tracked_call(1, voice::State::Incoming, true, "10010")];
        // Primary subscription bound to physical slot 2, secondary to slot 1.
        let (calls, slots) = build_calls_snapshot(&primary, 2, &secondary, 1);
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].0, calls[0].1.as_str()), (1, "10086"));
        assert_eq!((calls[1].0, calls[1].1.as_str()), (129, "10010"));
        assert_eq!(slots, vec![(1, 2), (129, 1)]);

        assert_eq!(
            resolve_call_target(&primary, &secondary, true, 1, false).unwrap(),
            (false, 1)
        );
        assert_eq!(
            resolve_call_target(&primary, &secondary, true, 129, false).unwrap(),
            (true, 1)
        );
        // Pre-indication fallback is only allowed for Hangup, never for Answer/Hold/DTMF.
        assert_eq!(
            resolve_call_target(&[], &[], true, 130, true).unwrap(),
            (true, 2)
        );
        assert!(resolve_call_target(&[], &[], true, 130, false).is_err());
        assert!(resolve_call_target(&[], &[], false, 129, true).is_err());
        assert!(resolve_call_target(&[], &[], true, 0, true).is_err());
        assert!(resolve_call_target(&[], &[], true, SECONDARY_CALL_ID_BIT, true).is_err());
    }

    #[test]
    fn call_id_out_of_range_rejected_and_never_collides() {
        assert!(encode_call_id(0, false).is_err());
        assert!(encode_call_id(0, true).is_err());
        assert!(encode_call_id(128, false).is_err());
        assert!(encode_call_id(255, true).is_err());
        assert_eq!(encode_call_id(127, false).unwrap(), 127);
        assert_eq!(encode_call_id(127, true).unwrap(), 255);

        // A rogue primary raw_id >= 0x80 must never mask secondary call 1 (129).
        let rogue_primary = vec![tracked_call(129, voice::State::Active, false, "bad")];
        let secondary = vec![tracked_call(1, voice::State::Incoming, true, "10010")];
        let (calls, slots) = build_calls_snapshot(&rogue_primary, 1, &secondary, 2);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, 129);
        assert_eq!(calls[0].1, "10010");
        assert_eq!(slots, vec![(129, 2)]);
        assert_eq!(
            resolve_call_target(&rogue_primary, &secondary, true, 129, false).unwrap(),
            (true, 1)
        );
    }

    #[test]
    fn validate_slot_and_dial_guards() {
        assert!(bus::validate_sim_slot(0).is_err());
        assert!(bus::validate_sim_slot(3).is_err());
        assert!(bus::validate_sim_slot(1).is_ok());
        assert!(bus::validate_sim_slot(2).is_ok());

        // Radio off rejected.
        assert!(
            check_slot_for_action(false, 1, 1, Sim::Ready, "registered", None, false).is_err()
        );
        // Secondary absent / locked / unregistered rejected for non-emergency actions.
        assert!(
            check_slot_for_action(true, 2, 1, Sim::Ready, "registered", None, false).is_err()
        );
        assert!(
            check_slot_for_action(
                true,
                2,
                1,
                Sim::Ready,
                "registered",
                Some((2, Sim::Locked, "searching")),
                false
            )
            .is_err()
        );
        assert!(
            check_slot_for_action(
                true,
                2,
                1,
                Sim::Ready,
                "registered",
                Some((2, Sim::Ready, "searching")),
                false
            )
            .is_err()
        );
        // Ready and registered secondary routes without error even when primary is searching.
        assert_eq!(
            check_slot_for_action(
                true,
                2,
                1,
                Sim::Ready,
                "searching",
                Some((2, Sim::Ready, "registered")),
                false
            )
            .unwrap(),
            true
        );
        // Emergency numbers bypass registration and PIN lock checks.
        for em in ["112", "911", "110", "119", "120", "122", "999", "000"] {
            assert!(is_emergency_number(em), "expected emergency: {em}");
        }
        assert!(!is_emergency_number("10010"));
        assert_eq!(
            check_slot_for_action(
                true,
                2,
                1,
                Sim::Ready,
                "searching",
                Some((2, Sim::Locked, "searching")),
                is_emergency_number("122"),
            )
            .unwrap(),
            true
        );
        assert_eq!(
            check_slot_for_action(
                true,
                1,
                1,
                Sim::Locked,
                "locked",
                None,
                is_emergency_number("999"),
            )
            .unwrap(),
            false
        );

        // DSDS conflict detection covers both DialOnSlot and legacy Dial.
        let active = vec![tracked_call(1, voice::State::Active, false, "10086")];
        let ended = vec![tracked_call(1, voice::State::Ended, false, "10086")];
        assert!(check_dial_dsds_conflict(true, 1, &active, Some(2), &[]).is_err());
        assert!(check_dial_dsds_conflict(false, 1, &[], Some(2), &active).is_err());
        assert!(check_dial_dsds_conflict(true, 1, &ended, Some(2), &[]).is_ok());
        assert!(check_dial_dsds_conflict(false, 1, &active, Some(2), &[]).is_ok());
    }

    #[test]
    fn default_send_target_records_actual_sim_slot() {
        // Default SIM 2 with dual SIMs active routes to secondary and records slot 2.
        assert_eq!(resolve_default_send_target(2, 1, Some(2)), (true, 2));
        // Single SIM inserted in physical slot 2 records slot 2 on primary WMS.
        assert_eq!(resolve_default_send_target(1, 2, None), (false, 2));
        assert_eq!(resolve_default_send_target(2, 2, None), (false, 2));
        // Swapped slots: default SIM 1 uses secondary bound to slot 1.
        assert_eq!(resolve_default_send_target(1, 2, Some(1)), (true, 1));
        assert_eq!(resolve_default_send_target(1, 1, Some(2)), (false, 1));

        // Verify persisted ListMessageSlots reflects the resolved slot 2.
        let mut store = Store::in_memory().unwrap();
        let (_, slot) = resolve_default_send_target(2, 1, Some(2));
        let id = store
            .add_outgoing_on_slot("10010", "hello sim2", 100, slot)
            .unwrap();
        assert_eq!(
            store.message_slots("10010", i64::MAX, 10).unwrap(),
            vec![(id, 2)]
        );
    }

    #[test]
    fn secondary_removal_clears_ghost_calls_and_reconciles_swap() {
        // Simulate secondary call cleared when secondary SIM is removed:
        // no ghost remains, Hangup(129) returns no call, and primary dial is unlocked.
        let primary = Vec::new();
        let mut secondary_calls = vec![tracked_call(1, voice::State::Active, false, "10010")];
        assert!(check_dial_dsds_conflict(false, 1, &primary, Some(2), &secondary_calls).is_err());

        secondary_calls.clear();
        assert!(resolve_call_target(&primary, &secondary_calls, false, 129, true).is_err());
        assert!(check_dial_dsds_conflict(false, 1, &primary, None, &secondary_calls).is_ok());

        // Pure physical swap (primary 1 <-> secondary 2) keeps calls attached to their SIMs.
        let p = vec![tracked_call(1, voice::State::Active, false, "10086")];
        let s = vec![tracked_call(2, voice::State::Held, true, "10010")];
        let swapped = reconcile_primary_slot_change(1, Some(2), 2, Some(1), p.clone(), s.clone());
        assert!(swapped.swapped_net);
        assert!(swapped.ended_primary.is_empty());
        assert!(swapped.ended_secondary.is_empty());
        assert_eq!(swapped.primary_calls[0].call.number, "10010");
        assert_eq!(swapped.secondary_calls[0].call.number, "10086");

        // Primary removed and former secondary promoted to primary: old primary call ends.
        let promoted = reconcile_primary_slot_change(1, Some(2), 2, None, p.clone(), s.clone());
        assert!(promoted.swapped_net);
        assert_eq!(promoted.ended_primary.len(), 1);
        assert_eq!(promoted.ended_primary[0].call.number, "10086");
        assert_eq!(promoted.primary_calls[0].call.number, "10010");
        assert!(promoted.secondary_calls.is_empty());

        // Unrelated re-initialization ends both old call lists cleanly.
        let reset = reconcile_primary_slot_change(1, Some(2), 3, None, p, s);
        assert!(!reset.swapped_net);
        assert_eq!(reset.ended_primary.len(), 1);
        assert_eq!(reset.ended_secondary.len(), 1);
        assert!(reset.primary_calls.is_empty());
        assert!(reset.secondary_calls.is_empty());
    }

    #[test]
    fn deduplicates_and_debounces_mirrored_secondary_calls() {
        // 1. Brand-new primary voice event while DSDS secondary is active is debounced
        //    so Event::Voice2 can claim a secondary call before anything hits D-Bus.
        let pri_setup = vec![voice::Call {
            id: 1,
            state: voice::State::Dialing,
            incoming: false,
            number: String::new(),
        }];
        assert!(should_debounce_primary_voice(true, &[], &pri_setup));
        assert!(!should_debounce_primary_voice(false, &[], &pri_setup));

        let mut pending = Some(pri_setup);
        let sec_setup = vec![voice::Call {
            id: 1,
            state: voice::State::Incoming,
            incoming: true,
            number: "+8613800138000".into(),
        }];
        // Even across the Dialing -> Incoming setup transition, Voice2 strips the pending mirror.
        assert!(strip_pending_primary_mirrors(&mut pending, &sec_setup));
        assert!(pending.is_none());

        // 2. Fallback strip if Event::Voice had already been tracked before Event::Voice2.
        let mut primary_calls = vec![Tracked {
            call: voice::Call {
                id: 1,
                state: voice::State::Incoming,
                incoming: true,
                number: "+8613800138000".into(),
            },
            started: 1000,
            connected: 0,
            declined: false,
        }];
        assert!(strip_tracked_primary_mirrors(&mut primary_calls, &sec_setup, 1001));
        assert!(primary_calls.is_empty());

        let secondary_calls = vec![tracked_call(1, voice::State::Incoming, true, "+8613800138000")];
        let (calls, slots) = build_calls_snapshot(&primary_calls, 1, &secondary_calls, 2);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, 129);
        assert_eq!(slots, vec![(129, 2)]);

        // 3. Subsequent primary broadcasts while secondary call is live are filtered out.
        let t0 = Instant::now();
        let filtered = filter_primary_mirrored_calls(sec_setup.clone(), &secondary_calls, &[], t0);
        assert!(filtered.is_empty());

        // 4. Trailing primary Ending broadcast right after secondary Ended is suppressed
        //    within MIRROR_GUARD_WINDOW, then allowed once expired.
        let ended_sec = vec![(
            t0,
            voice::Call {
                id: 1,
                state: voice::State::Ended,
                incoming: true,
                number: "+8613800138000".into(),
            },
        )];
        let trailing = vec![voice::Call {
            id: 1,
            state: voice::State::Ending,
            incoming: true,
            number: "+8613800138000".into(),
        }];
        assert!(
            filter_primary_mirrored_calls(trailing.clone(), &[], &ended_sec, t0 + Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(
            filter_primary_mirrored_calls(trailing, &[], &ended_sec, t0 + Duration::from_secs(5)).len(),
            1
        );

        // 5. Distinct numbers on primary and secondary are never mistaken for mirrors.
        let mut distinct_pri = vec![Tracked {
            call: voice::Call {
                id: 1,
                state: voice::State::Active,
                incoming: false,
                number: "10086".into(),
            },
            started: 1000,
            connected: 1000,
            declined: false,
        }];
        assert!(!strip_tracked_primary_mirrors(&mut distinct_pri, &sec_setup, 1001));
        assert_eq!(distinct_pri.len(), 1);
    }
}
