//! The daemon: follows the sensor hub, runs the sensors someone claims,
//! and turns their readings into the bus properties. The hub is the
//! Snapdragon Sensor Core on a Qualcomm phone, or USF on the Pixel 6's AoC
//! where the boot image's tail describes its registry.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use async_channel::Receiver;
use async_io::Timer;
use async_signal::Signals;
use futures_lite::{StreamExt, future};

use crate::bus::{Bus, Command, Event as Signal, Kind, Props};
use crate::frame::Frame;
use crate::fusion::{Fusion, heading};
use crate::iio;
use crate::magcal::{self, HardIron};
use crate::orientation::Classifier;
use crate::pb::{self, Value};
use crate::qmi;
use crate::ssc::{self, Attributes, Core, Event, Uid, attr, msg};
use crate::usf::{self, Hub, Registry};

/// Where readings come from: one data type on the sensor hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Accel,
    Gyro,
    /// The gyroscope's bias, which the core tracks while the phone is still.
    GyroCal,
    /// The magnetometer, uncorrected: the phone's own magnets put hundreds
    /// of uT on it.
    Mag,
    /// The magnetometer's hard-iron bias and how well the core knows it,
    /// which the core tracks as the phone turns (a figure 8).
    MagCal,
    /// The core's rotation vector, fused from the accelerometer, gyroscope
    /// and a magnetometer it calibrates itself.
    RotationVector,
    Light,
    /// OnePlus's under-display colour sensor, on phones whose core has no
    /// ambient_light: its readings carry the illuminance among the colour
    /// channels.
    WiseRgb,
    /// Qualcomm QSH colour/RGBC sensor (e.g. Vishay VEML3328), on platforms
    /// whose core has no ambient_light or wise_rgb: values[0] carries the
    /// illuminance in lux.
    Color,
    /// Raw ambient light channels (Xiaomi TCS3720 fallback when processed
    /// ambient_light reports zeros).
    AmbientLightRaw,
    /// Rear TCS3720 cover-screen sensor discovered dynamically by attributes;
    /// data_type is empty so follow() skips direct lookup.
    BackLightStrm,
    Proximity,
    // USF only, for now.
    Pressure,
    StepCounter,
    Pickup,
    DoubleTwist,
    SignificantMotion,
}

impl Source {
    const ALL: [Source; 17] = [
        Source::Accel,
        Source::Gyro,
        Source::GyroCal,
        Source::Mag,
        Source::MagCal,
        Source::RotationVector,
        Source::Light,
        Source::WiseRgb,
        Source::Color,
        Source::AmbientLightRaw,
        Source::BackLightStrm,
        Source::Proximity,
        Source::Pressure,
        Source::StepCounter,
        Source::Pickup,
        Source::DoubleTwist,
        Source::SignificantMotion,
    ];

    /// steinerd reads it from the Snapdragon Sensor Core too.
    fn ssc(self) -> bool {
        !matches!(
            self,
            Source::Pressure
                | Source::StepCounter
                | Source::Pickup
                | Source::DoubleTwist
                | Source::SignificantMotion
        )
    }

    fn data_type(self) -> &'static str {
        match self {
            Source::Accel => "accel",
            Source::Gyro => "gyro",
            Source::GyroCal => "gyro_cal",
            Source::Mag => "mag",
            Source::MagCal => "mag_cal",
            Source::RotationVector => "rotv",
            Source::Light => "ambient_light",
            Source::WiseRgb => "wise_rgb",
            Source::Color => "color",
            Source::AmbientLightRaw => "ambient_light_raw",
            Source::BackLightStrm => "",
            Source::Proximity => "proximity",
            Source::Pressure => "pressure",
            Source::StepCounter => "step_count",
            Source::Pickup => "pickup",
            Source::DoubleTwist => "double_twist",
            Source::SignificantMotion => "sig_motion",
        }
    }

    /// The USF sensor type, where USF has one. USF's gyroscope is
    /// calibrated already.
    fn usf_kind(self) -> Option<u32> {
        Some(match self {
            Source::Accel => usf::kind::ACCEL,
            Source::Gyro => usf::kind::GYRO,
            Source::GyroCal | Source::Mag | Source::MagCal => return None,
            Source::RotationVector => usf::kind::ROTATION_VECTOR,
            Source::Light => usf::kind::LIGHT,
            Source::WiseRgb | Source::Color | Source::AmbientLightRaw | Source::BackLightStrm => {
                return None;
            }
            Source::Proximity => usf::kind::PROXIMITY,
            Source::Pressure => usf::kind::PRESSURE,
            Source::StepCounter => usf::kind::STEP_COUNTER,
            // Of the AoC's two pickup sensors, the quick one fires as the
            // phone leaves the table; "Device Pickup" lags by seconds.
            Source::Pickup => usf::kind::QUICK_PICKUP,
            Source::DoubleTwist => usf::kind::DOUBLE_TWIST,
            Source::SignificantMotion => usf::kind::SIGNIFICANT_MOTION,
        })
    }

    /// How to start it on USF: `None` on change; else its slowest period,
    /// but at least once a second for the barometer, whose slowest is 10 s.
    /// (The sensor core says which in its attributes.)
    fn usf_period(self, info: &usf::Info) -> Option<i64> {
        match self {
            _ if info.on_change() => None,
            Source::Pressure => Some(info.max_period_ns.min(NS as i64)),
            _ => Some(info.max_period_ns),
        }
    }
}

/// The physical sensors the local fusion needs, where the hub has no
/// rotation vector of its own.
const FUSION_SOURCES: &[Source] = &[
    Source::Accel,
    Source::Gyro,
    Source::GyroCal,
    Source::Mag,
    Source::MagCal,
];

/// The sources a claim runs. The first gives the readings and says whether
/// the phone has the sensor; the gyroscope's calibration comes along where
/// the core has one, and wise_rgb or color stands in for a missing
/// ambient_light.
fn sources(kind: Kind) -> &'static [Source] {
    match kind {
        Kind::Orientation | Kind::Accel => &[Source::Accel],
        Kind::Gyro => &[Source::Gyro, Source::GyroCal],
        Kind::Compass => &[Source::RotationVector],
        Kind::Light => &[
            Source::Light,
            Source::WiseRgb,
            Source::Color,
            Source::AmbientLightRaw,
            Source::BackLightStrm,
        ],
        Kind::Proximity => &[Source::Proximity],
        Kind::Pressure => &[Source::Pressure],
        Kind::Steps => &[Source::StepCounter],
        Kind::Pickup => &[Source::Pickup],
        Kind::DoubleTwist => &[Source::DoubleTwist],
        Kind::SignificantMotion => &[Source::SignificantMotion],
    }
}

/// Where wise_rgb puts the illuminance in lux among its values: 0 covered,
/// 566 in a room, 2464 under a torch on a OnePlus 15. The first value is
/// the colour temperature, then come the raw and scaled channels.
const WISE_RGB_LUX: usize = 9;

/// The Xiaomi MIX Flip 2 inner screen's under-display ambient light sensor
/// sees the OLED panel's own light. Scale the subtracted leakage with the live
/// quadratic luminance ratio `(brightness / max_brightness)^2`, calibrated
/// against dark-room captures (`br=8688/16383` -> ~18.5 lux leakage):
///   - ~2.6 lux at minimum backlight (avoids deadlocking dim desks at min)
///   - ~19.4 lux at 53% slider (`br=8688`, cancels measured dark-room leakage)
///   - ~64.0 lux at full brightness (matches stock 60 lux floor)
const FRONT_OLED_LEAKAGE_MIN_LUX: f32 = 2.0;
const FRONT_OLED_LEAKAGE_SPAN_LUX: f32 = 62.0;
const FRONT_OLED_LEAKAGE_FALLBACK_LUX: f32 = 10.0;
#[cfg(not(test))]
const INNER_BACKLIGHT_DIR: &str = "/sys/class/backlight/ae94000.dsi.0";

fn front_oled_leakage_lux(backlight_ratio: Option<f32>) -> f32 {
    match backlight_ratio {
        Some(r) if r.is_finite() => {
            let clamped = r.clamp(0.0, 1.0);
            FRONT_OLED_LEAKAGE_MIN_LUX + FRONT_OLED_LEAKAGE_SPAN_LUX * clamped * clamped
        }
        _ => FRONT_OLED_LEAKAGE_FALLBACK_LUX,
    }
}

fn parse_backlight_ratio(brightness_raw: &str, max_raw: &str) -> Option<f32> {
    let val: f32 = brightness_raw.trim().parse().ok()?;
    let max: f32 = max_raw.trim().parse().ok()?;
    if !val.is_finite() || !max.is_finite() || max <= 0.0 {
        return None;
    }
    Some((val / max).clamp(0.0, 1.0))
}

#[cfg(not(test))]
fn read_inner_backlight_ratio() -> Option<f32> {
    let dir = std::path::Path::new(INNER_BACKLIGHT_DIR);
    let brightness = std::fs::read_to_string(dir.join("brightness")).ok()?;
    let max = std::fs::read_to_string(dir.join("max_brightness")).ok()?;
    parse_backlight_ratio(&brightness, &max)
}

#[cfg(test)]
fn read_inner_backlight_ratio() -> Option<f32> {
    None
}

const NS: u64 = 1_000_000_000;
/// The heading is published at most 20 times a second, from a rotation
/// vector that comes 100 times.
const HEADING_NS: u64 = NS / 20;
/// Acceleration and rotation rate are published at most 30 times a second:
/// the core streams the physical sensor's rate to every client, 100 Hz or
/// more while the rotation vector runs.
const MOTION_NS: u64 = NS / 30;

/// The sensor core's timestamp, DSP clock ticks at 19.2 MHz, in ns.
fn ssc_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 625 / 12) as u64
}

/// Whether a value last published at `at` may be published again at `now`,
/// `every` ns apart; if so, `now` becomes its time.
fn due(at: &mut Option<u64>, now: u64, every: u64) -> bool {
    let due = at.is_none_or(|at| now.wrapping_sub(at) >= every);
    if due {
        *at = Some(now);
    }
    due
}

/// A sensor on USF: its id, how to start it, and its sampling handle while
/// it runs.
#[derive(Clone, Copy, Debug)]
struct UsfSensor {
    id: u32,
    /// `None` on change.
    period_ns: Option<i64>,
    max_range: f32,
    handle: Option<u32>,
}

#[derive(Default)]
struct Sensor {
    uid: Option<Uid>,
    attrs: Option<Attributes>,
    usf: Option<UsfSensor>,
    /// Its attributes came and do not say it is unavailable.
    available: bool,
    /// The hub has answered whether it has it.
    looked_up: bool,
    on: bool,
}

impl Sensor {
    /// How to start it on the sensor core: `None` on change, else the
    /// lowest rate it offers.
    fn rate(&self) -> Option<f32> {
        let attrs = self.attrs.as_ref()?;
        if attrs.on_change() {
            return None;
        }
        attrs.rates().into_iter().reduce(f32::min)
    }

    /// The hub knows it.
    fn known(&self) -> bool {
        self.uid.is_some() || self.usf.is_some()
    }

    /// It can start.
    fn ready(&self) -> bool {
        self.usf.is_some() || self.attrs.is_some()
    }
}

/// The hub a daemon follows.
#[derive(Clone, Copy)]
enum Hubs<'a> {
    Ssc(&'a Core),
    Usf(&'a Hub),
}

/// One reading, in the hub's frame.
enum Reading {
    Accel([f32; 3]),
    Gyro([f32; 3]),
    GyroBias([f32; 3]),
    /// In µT, and the calibration's accuracy, 0 to 3.
    Mag([f32; 3]),
    /// The magnetometer's bias and how well the core knows it, 0-3.
    MagBias([f32; 3], u8),
    /// x, y, z, w, and the heading's accuracy, 0 to 3.
    Rotation([f32; 4], u8),
    Lux(f32),
    Near(bool),
    /// hPa.
    Pressure(f32),
    /// The step counter's count since it started.
    StepCount(u64),
    Fired(Signal),
}

pub struct Daemon {
    pub bus: Bus,
    pub commands: Receiver<Command>,
    pub signals: Signals,
}

enum Wake {
    Core(Result<Core, qmi::Error>),
    Hub(std::io::Result<Hub>),
    Events(Result<Vec<Event>, qmi::Error>),
    Samples(Result<Vec<usf::Sample>, usf::Error>),
    Gone,
    Command(Command),
    Stop,
}

#[derive(Default)]
struct State {
    props: Props,
    claims: BTreeMap<Kind, BTreeSet<String>>,
    sensors: BTreeMap<Source, Sensor>,
    classifier: Classifier,
    /// The sensor hub's axes against the screen's.
    frame: Frame,
    /// The magnetometer's axes against the screen's.
    mag_frame: Frame,
    /// The gyroscope's bias in rad/s, as the core last reported it.
    gyro_bias: [f32; 3],
    /// The magnetometer's bias in µT, as `mag_cal` last reported it, and
    /// how well the core knows it (0-3): the heading's accuracy.
    mag_bias: [f32; 3],
    mag_accuracy: u8,
    /// How well the core's own `mag_cal` knows the bias; while it does
    /// not (0), steinerd fits the bias itself.
    core_mag_accuracy: u8,
    hard_iron: HardIron,
    /// Why the last fit missed, said once.
    mag_miss: Option<magcal::Miss>,
    /// The bias last written for the next run.
    mag_saved: Option<[f32; 3]>,
    /// The local rotation vector, while the compass runs where the hub has
    /// no `rotv`. It holds the filter; the last reading of each sensor it
    /// fuses follows.
    fusion: Option<Fusion>,
    fusion_accel: [f32; 3],
    fusion_gyro: [f32; 3],
    fusion_mag: [f32; 3],
    /// When the filter last stepped, in ns.
    fusion_at: Option<u64>,
    /// When each throttled value was last published, in ns.
    heading_at: Option<u64>,
    acceleration_at: Option<u64>,
    rotation_rate_at: Option<u64>,
    /// True between logind PrepareForSleep(true) and PrepareForSleep(false).
    suspended: bool,
    /// True while logind reports `LidClosed` (clamshell closed).
    lid_closed: bool,
    /// The step counter's last count since it started; `None` until its
    /// first report, which is the count it starts from.
    step_count: Option<u64>,
    /// Events not yet sent.
    fired: Vec<Signal>,
    /// Claims to answer once the properties are published.
    replies: Vec<async_channel::Sender<()>>,
    /// Claims that started the orientation, answered with its first
    /// reading.
    first_reading: Vec<async_channel::Sender<()>>,
    /// Smoothing and debounce for Xiaomi TCS3720 raw light readings.
    raw_light: RawLightFilter,
    /// Latest valid lux from the cover screen's back light sensor.
    last_back_lux: Option<f32>,
    /// Latest valid lux from the inner screen's under-display sensor before
    /// OLED leakage subtraction.
    last_front_lux: Option<f32>,
    /// Candidate UIDs still to probe for the rear TCS3720 sensor.
    back_light_scan: VecDeque<Uid>,
    /// The single candidate with an attributes request in flight.
    back_light_scanning: Option<Uid>,
    back_light_requested: bool,
    /// Last clamshell state observed by dual-ALS fusion.
    last_lid_closed: bool,
    /// When the unfolded rear sensor first waited for a front sample, in ns.
    front_wait_since: Option<u64>,
}

/// How long one wait for the sensor hub lasts before it is logged again.
const CORE_WAIT: Duration = Duration::from_secs(60);
/// How often steinerd looks for the USF device while it is missing.
const HUB_POLL: Duration = Duration::from_secs(1);
/// How often, and how many times, steinerd lists USF's sensors while its
/// drivers come up.
const SETTLE: Duration = Duration::from_millis(500);
const SETTLE_TRIES: usize = 20;

impl Daemon {
    pub async fn run(mut self) -> Result<(), String> {
        let frame = Frame::load();
        let mut state = State {
            frame,
            mag_frame: Frame::load_mag(frame),
            ..State::default()
        };
        if let Some(registry) = Registry::load() {
            return self.run_usf(&registry, &mut state).await;
        }
        let iio_sensors = iio::Sensors::discover();
        if !iio_sensors.is_empty() {
            eprintln!("steinerd: using Linux IIO backend");
            return self.follow_iio(&iio_sensors, &mut state).await;
        }
        loop {
            let started = Instant::now();
            let wake = future::or(
                async { Wake::Core(Core::connect(CORE_WAIT).await) },
                self.outside(),
            )
            .await;
            let core = match wake {
                Wake::Core(Ok(core)) => core,
                Wake::Core(Err(qmi::Error::Io(ref io)))
                    if io.raw_os_error() == Some(libc::EAFNOSUPPORT) =>
                {
                    return self.wait_iio_or_idle(&mut state).await;
                }
                Wake::Core(Err(e)) => {
                    eprintln!("steinerd: waiting for the sensor core: {e}");
                    if let Some(remaining) = CORE_WAIT.checked_sub(started.elapsed())
                        && !remaining.is_zero()
                    {
                        match future::or(
                            async {
                                Timer::after(remaining).await;
                                Wake::Gone
                            },
                            self.outside(),
                        )
                        .await
                        {
                            Wake::Command(c) => self.idle_command(&mut state, c),
                            Wake::Stop => return Ok(()),
                            _ => {}
                        }
                    }
                    continue;
                }
                Wake::Command(c) => {
                    self.idle_command(&mut state, c);
                    continue;
                }
                Wake::Stop => return Ok(()),
                _ => continue,
            };
            eprintln!("steinerd: sensor core up");
            match self.follow(&core, &mut state).await {
                Ok(()) => {
                    state.stop(Hubs::Ssc(&core)).await;
                    return Ok(());
                }
                Err(e) => eprintln!("steinerd: sensor core lost: {e}"),
            }
            state.lost();
            self.publish(&mut state);
        }
    }

    /// On kernels without QRTR (MediaTek, etc.), briefly waits for late-probing
    /// Linux IIO sensor modules and otherwise idles with zero timers while still
    /// answering D-Bus requests.
    async fn wait_iio_or_idle(&mut self, state: &mut State) -> Result<(), String> {
        for _ in 0..SETTLE_TRIES {
            let wait = async {
                Timer::after(SETTLE).await;
                Wake::Gone
            };
            match future::or(self.outside(), wait).await {
                Wake::Command(c) => self.idle_command(state, c),
                Wake::Stop => return Ok(()),
                _ => {}
            }
            let iio_sensors = iio::Sensors::discover();
            if !iio_sensors.is_empty() {
                eprintln!("steinerd: using Linux IIO backend");
                return self.follow_iio(&iio_sensors, state).await;
            }
        }
        eprintln!("steinerd: no sensor core or IIO sensors available; idling");
        loop {
            match self.outside().await {
                Wake::Command(c) => self.idle_command(state, c),
                Wake::Stop => return Ok(()),
                _ => {}
            }
        }
    }

    /// Follows USF on the AoC: opens its device once it is there, loads the
    /// registry, and starts again whenever the AoC restarts.
    async fn run_usf(&mut self, registry: &Registry, state: &mut State) -> Result<(), String> {
        let mut missing = 0u32;
        loop {
            let open = async {
                match Hub::open(usf::DEVICE).await {
                    Err(e) => {
                        Timer::after(HUB_POLL).await;
                        Wake::Hub(Err(e))
                    }
                    r => Wake::Hub(r),
                }
            };
            // Commands and signals first: the hub can be ready every time.
            let hub = match future::or(self.outside(), open).await {
                Wake::Hub(Ok(hub)) => hub,
                Wake::Hub(Err(e)) => {
                    // Logged once a minute while the AoC is down.
                    if missing.is_multiple_of(CORE_WAIT.as_secs() as u32) {
                        eprintln!("steinerd: waiting for USF at {}: {e}", usf::DEVICE);
                    }
                    missing = missing.wrapping_add(1);
                    continue;
                }
                Wake::Command(c) => {
                    self.idle_command(state, c);
                    continue;
                }
                Wake::Stop => return Ok(()),
                _ => continue,
            };
            missing = 0;
            eprintln!("steinerd: USF up");
            match self.follow_usf(&hub, registry, state).await {
                Ok(()) => {
                    state.stop(Hubs::Usf(&hub)).await;
                    return Ok(());
                }
                Err(e) => eprintln!("steinerd: USF lost: {e}"),
            }
            drop(hub);
            state.lost();
            self.publish(state);
        }
    }

    /// The properties, then the events and the claims' answers since.
    fn publish(&self, state: &mut State) {
        self.bus.publish(&state.props);
        for event in state.fired.drain(..) {
            self.bus.emit(event);
        }
        for reply in state.replies.drain(..) {
            self.bus.reply(reply);
        }
    }

    /// Takes a command while no hub runs: there is nothing to start or
    /// stop.
    fn idle_command(&self, state: &mut State, c: Command) {
        if let Some(ack) = state.command(c) {
            let _ = ack.try_send(());
        }
        self.publish(state);
    }

    /// A command or a stop signal.
    async fn outside(&mut self) -> Wake {
        future::or(
            async {
                match self.commands.recv().await {
                    Ok(c) => Wake::Command(c),
                    Err(_) => Wake::Stop,
                }
            },
            async {
                self.signals.next().await;
                Wake::Stop
            },
        )
        .await
    }

    /// Runs against direct Linux IIO sensors. Polls only while at least one
    /// sensor is claimed and the system is awake; blocks with zero wakeups
    /// while idle.
    async fn follow_iio(
        &mut self,
        sensors: &iio::Sensors,
        state: &mut State,
    ) -> Result<(), String> {
        state.props.has_orientation = sensors.has_accel();
        state.props.has_accel = sensors.has_accel();
        state.props.has_gyro = sensors.has_gyro();
        state.props.has_compass = sensors.has_compass();
        state.props.has_light = sensors.has_light();
        state.props.has_proximity = sensors.has_proximity();
        self.publish(state);

        let started = Instant::now();
        let mut was_light = false;
        let mut was_proximity = false;
        let mut was_compass = false;

        loop {
            let claimed = |kind: Kind| {
                !state.suspended && state.claims.get(&kind).is_some_and(|c| !c.is_empty())
            };
            let want_orient = claimed(Kind::Orientation) && sensors.has_accel();
            let want_accel = claimed(Kind::Accel) && sensors.has_accel();
            let want_gyro = claimed(Kind::Gyro) && sensors.has_gyro();
            let want_compass = claimed(Kind::Compass) && sensors.has_compass();
            let want_light = claimed(Kind::Light) && sensors.has_light();
            let want_prox = claimed(Kind::Proximity) && sensors.has_proximity();

            if was_light && !want_light {
                state.props.light = -1.0;
            }
            if was_proximity && !want_prox {
                state.props.near = false;
            }
            if was_compass && !want_compass {
                state.props.heading = -1.0;
                state.props.heading_accuracy = 0;
            }
            was_light = want_light;
            was_proximity = want_prox;
            was_compass = want_compass;

            let interval = if want_accel || want_gyro {
                Some(Duration::from_millis(33))
            } else if want_compass {
                Some(Duration::from_millis(50))
            } else if want_orient || want_light || want_prox {
                Some(Duration::from_millis(200))
            } else {
                None
            };

            if interval.is_some() {
                let now_ns = started.elapsed().as_nanos() as u64;
                let accel = if want_orient || want_accel || want_compass {
                    sensors.read_accel().map(|(x, y, z)| {
                        let (fx, fy, fz) = state.frame.vector(x as f32, y as f32, z as f32);
                        (f64::from(fx), f64::from(fy), f64::from(fz))
                    })
                } else {
                    None
                };

                if let Some((x, y, z)) = accel {
                    if want_orient {
                        state.orient(x as f32, y as f32, z as f32, now_ns);
                    }
                    if want_accel {
                        state.props.acceleration = (x, y, z);
                    }
                }
                if want_gyro && let Some((x, y, z)) = sensors.read_gyro() {
                    let (fx, fy, fz) = state.frame.vector(x as f32, y as f32, z as f32);
                    state.props.rotation_rate = (f64::from(fx), f64::from(fy), f64::from(fz));
                }
                if want_compass && let (Some(a), Some((mx, my, mz))) = (accel, sensors.read_mag()) {
                    let (fx, fy, fz) = state.mag_frame.vector(mx as f32, my as f32, mz as f32);
                    let m = (f64::from(fx), f64::from(fy), f64::from(fz));
                    if let Some(h) = iio::tilt_heading(a, m) {
                        state.props.heading = (h * 10.0).round() / 10.0 % 360.0;
                        state.props.heading_accuracy = 1;
                    }
                }
                if want_light && let Some(lux) = sensors.read_light() {
                    state.props.light = lux;
                }
                if want_prox && let Some(near) = sensors.read_near() {
                    state.props.near = near;
                }
            }

            self.publish(state);

            let wake = match interval {
                Some(dt) => {
                    future::or(
                        async {
                            Timer::after(dt).await;
                            Wake::Gone
                        },
                        self.outside(),
                    )
                    .await
                }
                None => self.outside().await,
            };

            match wake {
                Wake::Command(c) => {
                    if let Some(ack) = state.command(c) {
                        let _ = ack.try_send(());
                    }
                }
                Wake::Stop => return Ok(()),
                _ => {}
            }
        }
    }

    /// Runs on one core until it goes away (an error) or steinerd stops.
    async fn follow(&mut self, core: &Core, state: &mut State) -> Result<(), String> {
        for source in Source::ALL
            .into_iter()
            .filter(|s| s.ssc() && !s.data_type().is_empty())
        {
            core.request_suids(source.data_type(), true)
                .await
                .map_err(|e| format!("looking up {}: {e}", source.data_type()))?;
        }
        loop {
            let core_wake = async {
                future::or(async { Wake::Events(core.events().await) }, async {
                    let _ = core.gone().await;
                    Wake::Gone
                })
                .await
            };
            let mut sleep_ack = None;
            match future::or(core_wake, self.outside()).await {
                Wake::Events(Ok(events)) => {
                    for e in &events {
                        state.event(core, e).await;
                    }
                }
                Wake::Events(Err(e)) => return Err(e.to_string()),
                Wake::Gone => return Err("it left the bus".into()),
                Wake::Command(c) => sleep_ack = state.command(c),
                Wake::Stop => return Ok(()),
                _ => {}
            }
            state.sync(Hubs::Ssc(core)).await;
            if let Some(ack) = sleep_ack {
                let _ = ack.try_send(());
            }
            self.publish(state);
        }
    }

    /// Runs on one start of the AoC until it stops (an error) or steinerd
    /// stops.
    async fn follow_usf(
        &mut self,
        hub: &Hub,
        registry: &Registry,
        state: &mut State,
    ) -> Result<(), String> {
        hub.load_registry(registry)
            .await
            .map_err(|e| format!("loading the registry: {e}"))?;
        state.discover(hub).await?;
        self.publish(state);
        loop {
            let mut sleep_ack = None;
            // Commands and signals first: under a steady stream of samples
            // the hub is ready every time.
            match future::or(self.outside(), async { Wake::Samples(hub.samples().await) }).await {
                Wake::Samples(Ok(samples)) => {
                    for s in &samples {
                        state.sample(s);
                    }
                }
                Wake::Samples(Err(e)) => return Err(e.to_string()),
                Wake::Command(c) => sleep_ack = state.command(c),
                Wake::Stop => return Ok(()),
                _ => {}
            }
            state.sync(Hubs::Usf(hub)).await;
            if let Some(ack) = sleep_ack {
                let _ = ack.try_send(());
            }
            self.publish(state);
        }
    }
}

impl State {
    fn command(&mut self, c: Command) -> Option<async_channel::Sender<()>> {
        match c {
            Command::Claim(kind, who, reply) => {
                let holders = self.claims.entry(kind).or_default();
                let starts = holders.is_empty();
                holders.insert(who);
                // After a while off, the device may be held any way: the
                // claim returns with a reading taken now.
                if kind == Kind::Orientation && starts && self.props.has_orientation {
                    self.classifier.restart();
                    self.first_reading.push(reply);
                } else {
                    self.replies.push(reply);
                }
                None
            }
            Command::Release(kind, who) => {
                self.claims.entry(kind).or_default().remove(&who);
                self.forget_unclaimed();
                None
            }
            Command::Gone(who) => {
                for holders in self.claims.values_mut() {
                    holders.remove(&who);
                }
                self.forget_unclaimed();
                None
            }
            Command::Suspend(ack) => {
                self.suspended = true;
                Some(ack)
            }
            Command::Resume => {
                self.suspended = false;
                None
            }
            Command::LidClosed(closed) => {
                self.set_lid_closed(closed);
                None
            }
        }
    }

    /// Updates lid state and performs a full dual-ALS reset whenever the
    /// clamshell opens or closes so stale readings from the previous screen
    /// never bleed into the newly active one (while keeping the >250 lux
    /// two-frame confirmation active). Repeated identical states are no-ops.
    fn set_lid_closed(&mut self, closed: bool) {
        if self.lid_closed == closed && self.last_lid_closed == closed {
            return;
        }
        self.lid_closed = closed;
        self.last_lid_closed = closed;
        self.raw_light.reset();
        self.last_front_lux = None;
        self.last_back_lux = None;
        self.front_wait_since = None;
    }

    /// Feeds one accelerometer reading, in the screen's frame, to the
    /// orientation, and answers the claims waiting for one.
    fn orient(&mut self, x: f32, y: f32, z: f32, ns: u64) {
        if let Some(o) = self.classifier.feed(x, y, z, ns) {
            self.props.orientation = o;
        }
        self.replies.append(&mut self.first_reading);
    }

    /// No claim waits for a reading no one holds a claim for.
    fn forget_unclaimed(&mut self) {
        if self
            .claims
            .get(&Kind::Orientation)
            .is_none_or(BTreeSet::is_empty)
        {
            self.replies.append(&mut self.first_reading);
        }
    }

    /// The hub went away, and its sensors with it.
    fn lost(&mut self) {
        // No reading comes before it is back.
        self.replies.append(&mut self.first_reading);
        self.sensors.clear();
        self.back_light_scan.clear();
        self.back_light_scanning = None;
        self.back_light_requested = false;
        self.raw_light.reset();
        self.last_back_lux = None;
        self.last_front_lux = None;
        self.front_wait_since = None;
        self.last_lid_closed = self.lid_closed;
        self.step_count = None;
        self.fusion = None;
        self.fusion_at = None;
        self.refresh_has();
    }

    /// The sources a claim runs against this hub. The compass reads the
    /// core's rotation vector where it has one, and runs the local fusion
    /// over the physical sensors once the hub has said it has none; until
    /// then it runs nothing.
    fn sources(&self, kind: Kind) -> &'static [Source] {
        match kind {
            Kind::Compass if !self.has_rotation_vector() => {
                if self.lacks_rotation_vector() {
                    FUSION_SOURCES
                } else {
                    &[]
                }
            }
            _ => sources(kind),
        }
    }

    fn has_rotation_vector(&self) -> bool {
        self.sensors
            .get(&Source::RotationVector)
            .is_some_and(|s| s.known())
    }

    /// The hub has answered, and has no rotation vector.
    fn lacks_rotation_vector(&self) -> bool {
        self.sensors
            .get(&Source::RotationVector)
            .is_some_and(|s| s.looked_up && !s.known())
    }

    /// Starts the claimed sensors that are ready and stops the rest.
    async fn sync(&mut self, hub: Hubs<'_>) {
        for source in Source::ALL {
            let claimed = Kind::ALL.into_iter().any(|kind| {
                self.sources(kind).contains(&source)
                    && self.claims.get(&kind).is_some_and(|c| !c.is_empty())
            });
            // The stand-ins run only once the hub has said it has no
            // preferred light source, so they never start for a moment on a
            // device that has ambient_light (or wise_rgb before color).
            let light_missing = self
                .sensors
                .get(&Source::Light)
                .is_some_and(|s| s.looked_up && !s.available);
            let wise_rgb_missing = self
                .sensors
                .get(&Source::WiseRgb)
                .is_some_and(|s| s.looked_up && !s.available);
            let stand_in = (source == Source::WiseRgb && !light_missing)
                || (source == Source::Color && !(light_missing && wise_rgb_missing));
            let blocked = self.light_blocked(source);
            let sensor = self.sensors.entry(source).or_default();
            if !sensor.known() {
                continue;
            }
            let want = !self.suspended && claimed && !stand_in && !blocked && sensor.ready();
            if want == sensor.on {
                continue;
            }
            let was_on = sensor.on;
            let done = match (hub, sensor.uid, sensor.usf.as_mut()) {
                (Hubs::Ssc(core), Some(uid), _) => if want {
                    core.enable(uid, sensor.rate()).await
                } else {
                    core.disable(uid).await
                }
                .map_err(|e| e.to_string()),
                (Hubs::Usf(hub), _, Some(s)) => if want {
                    if source == Source::StepCounter {
                        self.step_count = None;
                    }
                    hub.start(s.id, s.period_ns)
                        .await
                        .map(|h| s.handle = Some(h))
                } else {
                    match s.handle.take() {
                        Some(h) => hub.stop(s.id, h).await,
                        None => Ok(()),
                    }
                }
                .map_err(|e| e.to_string()),
                _ => continue,
            };
            match done {
                Ok(()) => sensor.on = want,
                Err(e) => {
                    let verb = if want { "starting" } else { "stopping" };
                    eprintln!("steinerd: {verb} {}: {e}", source.data_type());
                    // A failed stop still leaves no one listening.
                    sensor.on = false;
                }
            }
            let now_on = sensor.on;
            // Nothing reads a stopped sensor: the next claim starts without
            // the last one's reading.
            match source {
                Source::Proximity if !now_on => self.props.near = false,
                Source::BackLightStrm if !now_on && was_on => {
                    self.last_back_lux = None;
                    self.front_wait_since = None;
                    if !self
                        .sensors
                        .get(&Source::AmbientLightRaw)
                        .is_some_and(|s| s.on)
                    {
                        self.props.light = -1.0;
                        self.raw_light.reset();
                    }
                }
                Source::AmbientLightRaw if !now_on && was_on => {
                    self.last_front_lux = None;
                    self.front_wait_since = None;
                    if !self
                        .sensors
                        .get(&Source::BackLightStrm)
                        .is_some_and(|s| s.on)
                    {
                        self.props.light = -1.0;
                        self.raw_light.reset();
                    }
                }
                Source::Light if !now_on && was_on => self.props.light = -1.0,
                _ => {}
            }
        }
        match (
            !self.suspended
                && self
                    .claims
                    .get(&Kind::Compass)
                    .is_some_and(|c| !c.is_empty())
                && self.lacks_rotation_vector(),
            self.fusion.as_mut(),
        ) {
            (true, None) => {
                self.fusion = Some(Fusion::new());
                // The bias a past run fitted, until this one fits again.
                if self.mag_accuracy == 0
                    && let Some(b) = magcal::load()
                {
                    self.mag_bias = b;
                    self.mag_accuracy = 1;
                }
            }
            (false, Some(_)) => {
                self.fusion = None;
                self.fusion_at = None;
            }
            _ => {}
        }
    }

    async fn stop(&mut self, hub: Hubs<'_>) {
        self.claims.clear();
        self.sync(hub).await;
    }

    /// Finds the sensors USF offers, the first of each type.
    async fn discover(&mut self, hub: &Hub) -> Result<(), String> {
        // The drivers come up after the registry loads, over about a
        // second: the list is taken once it stops growing.
        let mut ids = Vec::new();
        for _ in 0..SETTLE_TRIES {
            Timer::after(SETTLE).await;
            let now = hub
                .sensors()
                .await
                .map_err(|e| format!("listing the sensors: {e}"))?;
            if !now.is_empty() && now.len() == ids.len() {
                break;
            }
            ids = now;
        }
        eprintln!("steinerd: USF offers {} sensors", ids.len());
        // USF lists its sensors newest first; the physical ones have the
        // lowest ids.
        let mut infos = Vec::new();
        for id in ids {
            match hub.info(id).await {
                Ok(info) => infos.push(info),
                Err(e) => eprintln!("steinerd: sensor {id}: {e}"),
            }
        }
        infos.sort_by_key(|i| i.id);
        for source in Source::ALL {
            let Some(kind) = source.usf_kind() else {
                continue;
            };
            let Some(info) = infos.iter().find(|i| i.kind == kind) else {
                continue;
            };
            eprintln!("steinerd: {}: {}", source.data_type(), info.name);
            let period_ns = source.usf_period(info);
            self.sensors.insert(
                source,
                Sensor {
                    usf: Some(UsfSensor {
                        id: info.id,
                        period_ns,
                        max_range: info.max_range,
                        handle: None,
                    }),
                    available: true,
                    looked_up: true,
                    ..Sensor::default()
                },
            );
        }
        // USF lists everything at once: what it did not list it lacks.
        for source in Source::ALL {
            self.sensors.entry(source).or_default().looked_up = true;
        }
        self.refresh_has();
        Ok(())
    }

    fn sample(&mut self, s: &usf::Sample) {
        let Some((source, max_range)) = self.sensors.iter().find_map(|(source, sensor)| {
            let u = sensor.usf?;
            (sensor.on && u.handle == Some(s.handle)).then_some((*source, u.max_range))
        }) else {
            return;
        };
        if source == Source::StepCounter {
            if let Some(count) = s.u64() {
                self.reading(Reading::StepCount(count), s.timestamp);
            }
            return;
        }
        let reading = match (source, &s.floats()[..]) {
            (Source::Accel, [x, y, z, ..]) => Reading::Accel([*x, *y, *z]),
            (Source::Gyro, [x, y, z, ..]) => Reading::Gyro([*x, *y, *z]),
            (Source::RotationVector, [x, y, z, w, rest @ ..]) => {
                Reading::Rotation([*x, *y, *z, *w], heading_accuracy(rest.first().copied()))
            }
            (Source::Light, [lux, ..]) => Reading::Lux(*lux),
            // A distance in cm; the sensor's range means nothing in it.
            (Source::Proximity, [cm, ..]) => Reading::Near(*cm < max_range),
            (Source::Pressure, [hpa, ..]) => Reading::Pressure(*hpa),
            (Source::Pickup, _) => Reading::Fired(Signal::Pickup),
            (Source::DoubleTwist, _) => Reading::Fired(Signal::DoubleTwist),
            (Source::SignificantMotion, _) => Reading::Fired(Signal::SignificantMotion),
            _ => return,
        };
        self.reading(reading, s.timestamp);
    }

    async fn event(&mut self, core: &Core, e: &Event) {
        if let Some((data_type, uids)) = ssc::suid_answer(e) {
            if data_type.is_empty() {
                if self.back_light_requested
                    && !self
                        .sensors
                        .get(&Source::BackLightStrm)
                        .is_some_and(|s| s.uid.is_some())
                {
                    for uid in uids {
                        if !self.sensors.values().any(|s| s.uid == Some(uid))
                            && self.back_light_scanning != Some(uid)
                            && !self.back_light_scan.contains(&uid)
                        {
                            self.back_light_scan.push_back(uid);
                        }
                    }
                    if self.back_light_scanning.is_none() {
                        self.scan_next_back_light(core).await;
                    }
                }
                return;
            }
            let Some(source) = Source::ALL
                .into_iter()
                .find(|s| s.ssc() && s.data_type() == data_type)
            else {
                return;
            };
            let sensor = self.sensors.entry(source).or_default();
            let uid = uids.first().copied();
            if sensor.uid == uid && sensor.looked_up {
                return;
            }
            *sensor = Sensor {
                uid,
                looked_up: true,
                ..Sensor::default()
            };
            self.refresh_has();
            if let Some(uid) = uid
                && let Err(e) = core.request_attributes(uid).await
            {
                eprintln!("steinerd: {data_type} attributes: {e}");
            }
            return;
        }
        if e.msg_id == msg::ATTRIBUTES && self.back_light_scanning == Some(e.uid) {
            self.back_light_scanning = None;
            let attrs = Attributes::decode(&e.payload);
            if is_back_light_strm(&attrs) {
                eprintln!(
                    "steinerd: back light: {} {}",
                    attrs.str(attr::VENDOR).unwrap_or("?"),
                    attrs.str(attr::NAME).unwrap_or("?"),
                );
                self.sensors.insert(
                    Source::BackLightStrm,
                    Sensor {
                        uid: Some(e.uid),
                        available: attrs.bool(attr::AVAILABLE) != Some(false),
                        looked_up: true,
                        attrs: Some(attrs),
                        ..Sensor::default()
                    },
                );
                self.back_light_scan.clear();
                self.raw_light.reset();
                self.last_front_lux = None;
                self.last_back_lux = None;
                self.front_wait_since = None;
                self.refresh_has();
            } else {
                self.scan_next_back_light(core).await;
            }
            return;
        }
        let Some((source, sensor)) = self.sensors.iter_mut().find(|(_, s)| s.uid == Some(e.uid))
        else {
            return;
        };
        let source = *source;
        // Packed or one field per value.
        let floats = || -> Vec<f32> {
            pb::Reader::new(&e.payload)
                .filter(|(f, _)| *f == 1)
                .flat_map(|(_, v)| v.floats())
                .collect()
        };
        let reading = match (source, e.msg_id) {
            (_, msg::ATTRIBUTES) => {
                let attrs = Attributes::decode(&e.payload);
                eprintln!(
                    "steinerd: {}: {} {}",
                    source.data_type(),
                    attrs.str(attr::VENDOR).unwrap_or("?"),
                    attrs.str(attr::NAME).unwrap_or("?"),
                );
                sensor.available = attrs.bool(attr::AVAILABLE) != Some(false);
                let probe_back = source == Source::Light
                    && !self.back_light_requested
                    && is_xiaomi_tcs3720(&attrs);
                sensor.attrs = Some(attrs);
                self.refresh_has();
                if probe_back {
                    self.back_light_requested = true;
                    if let Err(e) = core.request_suids_all("", false).await {
                        eprintln!("steinerd: looking up all light sensors: {e}");
                    }
                }
                return;
            }
            (Source::Accel, msg::MEASUREMENT) => match floats()[..] {
                [x, y, z, ..] => Reading::Accel([x, y, z]),
                _ => return,
            },
            (Source::Gyro, msg::MEASUREMENT) => match floats()[..] {
                [x, y, z, ..] => Reading::Gyro([x, y, z]),
                _ => return,
            },
            (Source::GyroCal, msg::CALIBRATION) => match floats()[..] {
                [x, y, z, ..] => Reading::GyroBias([x, y, z]),
                _ => return,
            },
            // sns_cal_event: the bias (1), the compensation matrix (2) and
            // the status (3), how well the core knows the bias.
            (Source::MagCal, msg::CALIBRATION) => {
                let accuracy = pb::field(&e.payload, 3)
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(3) as u8;
                match floats()[..] {
                    [x, y, z, ..] => Reading::MagBias([x, y, z], accuracy),
                    _ => return,
                }
            }
            (Source::Mag, msg::MEASUREMENT) => match floats()[..] {
                [x, y, z, ..] => Reading::Mag([x, y, z]),
                _ => return,
            },
            (Source::RotationVector, msg::MEASUREMENT) => {
                let accuracy = pb::field(&e.payload, 2)
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(3) as u8;
                match floats()[..] {
                    [x, y, z, w, ..] => Reading::Rotation([x, y, z, w], accuracy),
                    _ => return,
                }
            }
            (Source::Light | Source::Color, msg::MEASUREMENT) => {
                match pb::field(&e.payload, 1).and_then(|v| v.floats().first().copied()) {
                    Some(lux) => Reading::Lux(lux),
                    None => return,
                }
            }
            (Source::WiseRgb, msg::MEASUREMENT) => match floats().get(WISE_RGB_LUX) {
                Some(&lux) => Reading::Lux(lux),
                None => return,
            },
            (Source::AmbientLightRaw, msg::MEASUREMENT) => {
                let values = floats();
                let Some(front_lux) = front_light_lux(&values) else {
                    return;
                };
                self.last_front_lux = Some(front_lux);
                self.front_wait_since = None;
                let Some(lux) =
                    self.feed_fused_light(Source::AmbientLightRaw, ssc_ns(e.timestamp))
                else {
                    return;
                };
                Reading::Lux(lux)
            }
            (Source::BackLightStrm, msg::MEASUREMENT) => {
                let values = floats();
                let Some(back_lux) = back_light_lux(&values) else {
                    return;
                };
                self.last_back_lux = Some(back_lux);
                let Some(lux) = self.feed_fused_light(Source::BackLightStrm, ssc_ns(e.timestamp))
                else {
                    return;
                };
                Reading::Lux(lux)
            }
            (Source::Proximity, msg::PROXIMITY_EVENT) => {
                match pb::field(&e.payload, 1).and_then(Value::as_u64) {
                    Some(near) => Reading::Near(near != 0),
                    None => return,
                }
            }
            _ => return,
        };
        self.reading(reading, ssc_ns(e.timestamp));
    }

    /// One step of the local fusion from whichever reading just came; the
    /// filter keeps the last of each sensor between them. The magnetometer
    /// takes no part while its calibration is unreliable. The step lands in
    /// the heading properties, throttled as the core's rotation vector is.
    fn fuse(
        &mut self,
        ns: u64,
        accel: Option<[f32; 3]>,
        gyro: Option<[f32; 3]>,
        mag: Option<[f32; 3]>,
    ) {
        if let Some(a) = accel {
            self.fusion_accel = a;
        }
        if let Some(g) = gyro {
            self.fusion_gyro = g;
        }
        if let Some(m) = mag {
            self.fusion_mag = m;
        }
        let dt = match self.fusion_at {
            Some(last) => (ns.saturating_sub(last) as f64) / 1e9,
            None => {
                self.fusion_at = Some(ns);
                return;
            }
        };
        self.fusion_at = Some(ns);
        let Some(fusion) = self.fusion.as_mut() else {
            return;
        };
        let mag = if self.mag_accuracy > 0 {
            self.fusion_mag
        } else {
            [0.0; 3]
        };
        fusion.update(self.fusion_gyro, self.fusion_accel, mag, dt as f32);
        let (x, y, z, w) = fusion.quaternion();
        let accuracy = self.mag_accuracy;
        // The quaternion is already in the screen's frame.
        let changed = accuracy != self.props.heading_accuracy;
        if due(&mut self.heading_at, ns, HEADING_NS) || changed {
            self.props.heading = (heading(x, y, z, w) * 10.0).round() / 10.0 % 360.0;
            self.props.heading_accuracy = accuracy;
        }
    }

    /// Takes steinerd's own fit of the magnetometer's bias.
    fn calibrated(&mut self, fit: Result<magcal::Bias, magcal::Miss>) {
        match fit {
            Ok(b) => {
                if b.accuracy != self.mag_accuracy || self.mag_miss.is_some() {
                    eprintln!(
                        "steinerd: magnetometer bias {:.1?} µT, field {:.1} µT, accuracy {}",
                        b.centre, b.radius, b.accuracy
                    );
                }
                self.mag_miss = None;
                // A fit runs every 20 readings while the phone turns: write
                // only when the centre has moved.
                if b.accuracy >= 2
                    && self
                        .mag_saved
                        .is_none_or(|s| magcal::dist(s, b.centre) >= magcal::MOVED)
                {
                    magcal::save(b.centre);
                    self.mag_saved = Some(b.centre);
                }
                self.mag_bias = b.centre;
                self.mag_accuracy = b.accuracy;
            }
            // Said once each time the reason changes, and only while
            // nothing better is known.
            Err(miss) if self.mag_accuracy <= 1 && self.mag_miss != Some(miss) => {
                eprintln!("steinerd: magnetometer not calibrated yet: {miss:?}");
                self.mag_miss = Some(miss);
            }
            Err(_) => {}
        }
    }

    /// Turns one reading, taken at `ns`, into the properties.
    fn reading(&mut self, reading: Reading, ns: u64) {
        match reading {
            Reading::Accel([x, y, z]) => {
                let (x, y, z) = self.frame.vector(x, y, z);
                self.orient(x, y, z, ns);
                // Orientation runs the accelerometer too; its claimants
                // must not be woken by readings they never asked for.
                if self.claims.get(&Kind::Accel).is_some_and(|c| !c.is_empty())
                    && due(&mut self.acceleration_at, ns, MOTION_NS)
                {
                    self.props.acceleration = (x.into(), y.into(), z.into());
                }
                if self.fusion.is_some() {
                    self.fuse(ns, Some([x, y, z]), None, None);
                }
            }
            Reading::Gyro([x, y, z]) => {
                let [bx, by, bz] = self.gyro_bias;
                let (x, y, z) = self.frame.vector(x - bx, y - by, z - bz);
                if self.fusion.is_some() {
                    self.fuse(ns, None, Some([x, y, z]), None);
                }
                if due(&mut self.rotation_rate_at, ns, MOTION_NS) {
                    self.props.rotation_rate = (x.into(), y.into(), z.into());
                }
            }
            Reading::GyroBias(bias) => self.gyro_bias = bias,
            Reading::Mag([x, y, z]) => {
                if self.core_mag_accuracy == 0
                    && self.fusion.is_some()
                    && let Some(fit) = self.hard_iron.feed([x, y, z])
                {
                    self.calibrated(fit);
                }
                let [bx, by, bz] = self.mag_bias;
                let (x, y, z) = self.mag_frame.vector(x - bx, y - by, z - bz);
                if self.fusion.is_some() {
                    self.fuse(ns, None, None, Some([x, y, z]));
                }
            }
            Reading::MagBias(bias, accuracy) => {
                self.core_mag_accuracy = accuracy;
                // An empty mag_cal leaves steinerd's own fit in place.
                if accuracy > 0 {
                    self.mag_bias = bias;
                    self.mag_accuracy = accuracy;
                }
            }
            Reading::Rotation([x, y, z, w], accuracy) => {
                let changed = accuracy != self.props.heading_accuracy;
                if due(&mut self.heading_at, ns, HEADING_NS) || changed {
                    let (x, y, z, w) = self.frame.attitude(x, y, z, w);
                    self.props.heading = (heading(x, y, z, w) * 10.0).round() / 10.0 % 360.0;
                    self.props.heading_accuracy = accuracy;
                }
            }
            Reading::Lux(lux) => self.props.light = f64::from(lux),
            Reading::Near(near) => self.props.near = near,
            Reading::Pressure(hpa) => {
                self.props.pressure = (f64::from(hpa) * 100.0).round() / 100.0;
            }
            Reading::StepCount(count) => {
                if let Some(last) = self.step_count {
                    // A count that went back started again from zero.
                    let new = if count >= last { count - last } else { count };
                    self.props.steps += new;
                }
                self.step_count = Some(count);
            }
            Reading::Fired(event) => self.fired.push(event),
        }
    }

    /// Fuses the inner screen's under-display light sensor and the cover
    /// screen's rear light sensor using the current clamshell lid state from
    /// logind. Only applies the MIX Flip 2 OLED leakage model and stock curve
    /// when Xiaomi's `Back Ambient Light Strm` dual-ALS sensor is present.
    fn feed_fused_light(&mut self, source: Source, ns: u64) -> Option<f32> {
        self.feed_fused_light_with_lid(source, self.lid_closed, ns)
    }

    fn feed_fused_light_with_lid(
        &mut self,
        source: Source,
        lid_closed: bool,
        ns: u64,
    ) -> Option<f32> {
        const FRONT_STARTUP_GRACE_NS: u64 = 2_000_000_000;

        self.set_lid_closed(lid_closed);

        let dual_als = self.has_back_light();
        if !dual_als {
            if source != Source::AmbientLightRaw {
                return None;
            }
            return self.raw_light.feed_lux(self.last_front_lux?, ns);
        }

        let front_active = self
            .sensors
            .get(&Source::AmbientLightRaw)
            .is_some_and(|s| s.available && s.on);
        let back_active = self
            .sensors
            .get(&Source::BackLightStrm)
            .is_some_and(|s| s.available && s.on);

        if !lid_closed
            && source == Source::BackLightStrm
            && self.last_front_lux.is_none()
            && front_active
        {
            let since = *self.front_wait_since.get_or_insert(ns);
            if ns.saturating_sub(since) < FRONT_STARTUP_GRACE_NS {
                return None;
            }
        }

        let last_front_effective = if !lid_closed || self.last_back_lux.is_none() {
            self.last_front_lux.map(|lux| {
                let floor = front_oled_leakage_lux(read_inner_backlight_ratio());
                (lux - floor).max(0.0)
            })
        } else {
            None
        };

        let back_dominates_open = !lid_closed
            && match (last_front_effective, self.last_back_lux) {
                (Some(f), Some(b)) => open_back_effective_lux(b) > f,
                (None, Some(_)) => true,
                _ => false,
            };

        // Keep a single dominant sensor driving RawLightFilter at any moment so
        // the non-dominant sensor never re-feeds a stale value (which would
        // self-confirm a single-frame spike or double-step EMA/up_hold).
        if self.raw_light.smoothed.is_none() {
            if !lid_closed {
                let waiting_for_front = self.last_front_lux.is_none()
                    && front_active
                    && self
                        .front_wait_since
                        .is_none_or(|since| ns.saturating_sub(since) < FRONT_STARTUP_GRACE_NS);
                if waiting_for_front {
                    if source != Source::AmbientLightRaw {
                        return None;
                    }
                } else if back_dominates_open {
                    if back_active && source != Source::BackLightStrm {
                        return None;
                    }
                } else if (front_active || self.last_front_lux.is_some())
                    && source != Source::AmbientLightRaw
                {
                    return None;
                }
            } else if (back_active || self.last_back_lux.is_some())
                && source != Source::BackLightStrm
            {
                return None;
            }
        } else if !lid_closed {
            if back_dominates_open {
                if source == Source::AmbientLightRaw && (back_active || self.last_back_lux.is_some())
                {
                    return None;
                }
            } else if source == Source::BackLightStrm
                && (front_active || last_front_effective.is_some())
            {
                return None;
            }
        } else if source == Source::AmbientLightRaw && self.last_back_lux.is_some() {
            return None;
        }

        let fused_real_lux =
            fuse_front_back_lux(lid_closed, last_front_effective, self.last_back_lux)?;
        self.raw_light
            .feed_lux(fused_real_lux, ns)
            .map(bixi_stock_lux_to_denial_lux)
    }

    /// Whether the phone has each sensor, from its first source, or for
    /// light from its stand-in.
    fn refresh_has(&mut self) {
        let prefer_raw = self.prefer_raw_light();
        let available = |source| self.sensors.get(&source).is_some_and(|s| s.available);
        let has = |kind| {
            available(sources(kind)[0])
                || (kind == Kind::Light
                    && (available(Source::WiseRgb)
                        || available(Source::Color)
                        || available(Source::BackLightStrm)
                        || prefer_raw))
        };
        self.props.has_orientation = has(Kind::Orientation);
        self.props.has_light = has(Kind::Light);
        self.props.has_proximity = has(Kind::Proximity);
        self.props.has_accel = has(Kind::Accel);
        self.props.has_gyro = has(Kind::Gyro);
        self.props.has_compass = self
            .sensors
            .get(&Source::RotationVector)
            .is_some_and(|s| s.available)
            || (has(Kind::Accel)
                && has(Kind::Gyro)
                && self.sensors.get(&Source::Mag).is_some_and(|s| s.available));
        self.props.has_pressure = has(Kind::Pressure);
        self.props.has_steps = has(Kind::Steps);
        self.props.has_pickup = has(Kind::Pickup);
        self.props.has_double_twist = has(Kind::DoubleTwist);
        self.props.has_significant_motion = has(Kind::SignificantMotion);
    }

    /// Whether the raw TCS3720 light sensor should stand in for
    /// `ambient_light`. Scoped strictly to Xiaomi TCS3720 so non-Xiaomi phones
    /// keep their existing light paths unchanged.
    fn prefer_raw_light(&self) -> bool {
        if !self.has_front_light() {
            return false;
        }
        let Some(light) = self.sensors.get(&Source::Light) else {
            return false;
        };
        light.attrs.as_ref().is_some_and(is_xiaomi_tcs3720)
    }

    fn has_back_light(&self) -> bool {
        self.sensors
            .get(&Source::BackLightStrm)
            .is_some_and(|s| s.available)
    }

    fn has_front_light(&self) -> bool {
        self.sensors
            .get(&Source::AmbientLightRaw)
            .is_some_and(|s| s.available)
    }

    /// With Xiaomi's back light present, the raw front sensor runs beside it;
    /// without a back light, raw stands in only for Xiaomi's TCS3720
    /// `ambient_light`; all other phones keep only their normal light source.
    fn light_blocked(&self, source: Source) -> bool {
        match source {
            Source::BackLightStrm => !self.has_back_light(),
            Source::Light => self.has_back_light() || self.prefer_raw_light(),
            Source::AmbientLightRaw => {
                !(self.has_back_light() && self.has_front_light()) && !self.prefer_raw_light()
            }
            _ => false,
        }
    }

    /// Requests attributes for queued candidates, keeping at most one in flight.
    async fn scan_next_back_light(&mut self, core: &Core) {
        while let Some(uid) = self.back_light_scan.pop_front() {
            match core.request_attributes(uid).await {
                Ok(()) => {
                    self.back_light_scanning = Some(uid);
                    return;
                }
                Err(e) => {
                    eprintln!("steinerd: back light candidate attributes: {e}");
                }
            }
        }
        self.back_light_scanning = None;
    }
}

/// Scales the rear (cover-screen) sensor's contribution while the clamshell is
/// unfolded: gentle (0.25x) in near-darkness (`<= 5 lux`) so stray night-light
/// reflections never jar a dark room, ramping smoothly to 0.75x at 80 lux and
/// 0.90x from 500 lux upward so backlit rooms, lamps, and shaded outdoor scenes
/// respond naturally.
fn open_back_effective_lux(back: f32) -> f32 {
    if !back.is_finite() || back <= 0.0 {
        return 0.0;
    }
    let scale = if back <= 5.0 {
        0.25
    } else if back <= 80.0 {
        0.25 + (back - 5.0) / 75.0 * 0.50
    } else if back <= 500.0 {
        0.75 + (back - 80.0) / 420.0 * 0.15
    } else {
        0.90
    };
    back * scale
}

/// Fuses front (inner-screen) and back (cover-screen) lux readings.
///
/// - When closed (`lid_closed == true`), the inner screen is hidden inside the
///   fold so the cover-screen sensor leads directly.
/// - When open (`lid_closed == false`), takes the stronger of the effective
///   inner-screen reading and `open_back_effective_lux(back)`: covering the
///   rear sensor with a finger never dims the inner screen (`b <= f`), while
///   backlit indoor or outdoor light behind the phone lifts brightness smoothly.
fn fuse_front_back_lux(
    lid_closed: bool,
    front_eff: Option<f32>,
    back: Option<f32>,
) -> Option<f32> {
    if lid_closed {
        return back.or(front_eff);
    }
    match (front_eff, back) {
        (Some(f), Some(b)) => Some(f.max(open_back_effective_lux(b))),
        (Some(f), None) => Some(f),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Stock Xiaomi MIX Flip 2 (HyperOS OS4.0.4.0 `mBrightnessLevelsLuxMap` ->
/// `mBrightnessLevelsNits` -> `mNitsToBacklightSpline`) mapped to the
/// equivalent lux that produces the same physical nits through Denial's
/// `LIGHT_LEVELS` and the kernel's quadratic perceptual DBV curve.
const BIXI_STOCK_LUX_CURVE: &[(f32, f32)] = &[
    (0.0, 0.32), (1.0, 3.71), (2.0, 7.74), (3.0, 12.32),
    (4.0, 17.40), (6.0, 29.16), (8.0, 34.65), (10.0, 39.57),
    (15.0, 54.24), (20.0, 71.54), (25.0, 91.68), (30.0, 118.20),
    (50.0, 121.49), (100.0, 129.56), (200.0, 143.24), (300.0, 157.38),
    (500.0, 187.29), (700.0, 225.44), (1000.0, 297.84), (1500.0, 449.91),
    (2000.0, 640.54), (2500.0, 875.21), (3000.0, 1167.24), (5000.0, 1561.40),
    (8000.0, 2269.03), (10000.0, 2658.56), (15000.0, 3460.09), (20000.0, 3909.39),
    (25000.0, 4597.74), (30000.0, 5367.77), (35000.0, 6164.99), (40000.0, 6746.66),
    (50000.0, 8007.28), (55000.0, 8687.76), (60000.0, 9402.70), (64000.0, 10000.00),
];

fn bixi_stock_lux_to_denial_lux(real_lux: f32) -> f32 {
    if !real_lux.is_finite() || real_lux <= BIXI_STOCK_LUX_CURVE[0].0 {
        return BIXI_STOCK_LUX_CURVE[0].1;
    }
    let last = *BIXI_STOCK_LUX_CURVE.last().unwrap();
    if real_lux >= last.0 {
        return last.1;
    }
    let idx = BIXI_STOCK_LUX_CURVE.partition_point(|&(x, _)| x <= real_lux);
    let (x0, y0) = BIXI_STOCK_LUX_CURVE[idx - 1];
    let (x1, y1) = BIXI_STOCK_LUX_CURVE[idx];
    let t = (real_lux - x0) / (x1 - x0);
    y0 + t * (y1 - y0)
}

fn is_xiaomi_tcs3720(attrs: &Attributes) -> bool {
    attrs
        .str(attr::VENDOR)
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("xiaomi")
        && attrs.str(attr::NAME).unwrap_or("").contains("TCS3720")
}

fn is_back_light_strm(attrs: &Attributes) -> bool {
    attrs
        .str(attr::VENDOR)
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("xiaomi")
        && attrs
            .str(attr::NAME)
            .unwrap_or("")
            .contains("Back Ambient Light Strm")
}

/// Converts the rear TCS3720's raw channels, [C, R, G, B], to lux with the
/// stock `tcs3720_fb_back_platform.als.coefficient` (ver=3).
fn back_tcs3720_crgb_to_lux(c: f32, r: f32, g: f32, b: f32) -> Option<f32> {
    if !c.is_finite()
        || !r.is_finite()
        || !g.is_finite()
        || !b.is_finite()
        || c < 0.0
        || r < 0.0
        || g < 0.0
        || b < 0.0
    {
        return None;
    }
    let lo_ir = 0.11862 * c - 0.0999386 * r - 0.076289 * g - 0.0967038 * b;
    let hi_ir = 0.0339346 * c - 0.0253902 * r - 0.0019125 * g - 0.0164973 * b;
    // Strong infrared light, or a non-positive low-IR estimate, takes the
    // high-IR curve.
    let lux = if (c > 0.0 && (c - (r + g + b)).max(0.0) / c > 0.1) || lo_ir <= 0.0 {
        hi_ir
    } else {
        lo_ir
    };
    lux.is_finite().then_some(lux.max(0.0))
}

/// Converts the inner-screen front TCS3720's raw channels, [C, R, G, B], to
/// lux with the stock `tcs3720_fb_platform.als.coefficient` (ver=4).
fn front_tcs3720_crgb_to_lux(c: f32, r: f32, g: f32, b: f32) -> Option<f32> {
    if !c.is_finite()
        || !r.is_finite()
        || !g.is_finite()
        || !b.is_finite()
        || c < 0.0
        || r < 0.0
        || g < 0.0
        || b < 0.0
    {
        return None;
    }
    let lo_ir = 0.07463 * c - 0.059065 * r - 0.041076 * g - 0.053525 * b;
    let hi_ir = 0.030981 * c - 0.023619 * r - 0.007664 * g - 0.004049 * b;
    let lux = if (c > 0.0 && (c - (r + g + b)).max(0.0) / c > 0.1) || lo_ir <= 0.0 {
        hi_ir
    } else {
        lo_ir
    };
    lux.is_finite().then_some(lux.max(0.0))
}

/// The cover screen's back light reading: `floats[4..8]` always carry the rear
/// TCS3720's [C, R, G, B] channels (never fall back to `floats[0..4]` when a
/// dark room produces legitimate near-zero counts), or the Clear channel at
/// index 4.
fn back_light_lux(values: &[f32]) -> Option<f32> {
    if let Some(&[c, r, g, b]) = values.get(4..8) {
        return back_tcs3720_crgb_to_lux(c, r, g, b);
    }
    let clear = *values.get(4)?;
    let lux = clear * 0.25;
    (lux.is_finite() && lux >= 0.0).then_some(lux)
}

/// The inner screen's under-display ambient light reading: on Xiaomi TCS3720
/// ALSPRX (`ambient_light_raw`), `floats[0..4]` always carry the live
/// [C, R, G, B] channels regardless of proximity state (while `floats[4..8]`
/// hold `[1.0, 1.0, 1.0, 1.0]` placeholders when proximity is off). Never fall
/// back from `0..4` to `4..8` on dark low counts.
fn front_light_lux(values: &[f32]) -> Option<f32> {
    if let Some(&[c, r, g, b]) = values.get(0..4) {
        return front_tcs3720_crgb_to_lux(c, r, g, b);
    }
    let clear = *values.first()?;
    let lux = clear * 0.25;
    (lux.is_finite() && lux >= 0.0).then_some(lux)
}

/// First sample above this lux after reset waits for one confirming sample
/// (publishing `min(first, second)`) so single-frame wake/AGC spikes cannot
/// blast the screen to full brightness.
const STARTUP_CONFIRM_THRESHOLD_LUX: f32 = 250.0;

/// Smooths a TCS3720 light reading and publishes only on a noticeable change
/// after a hold and cooldown, so transient reflections or 5-10 Hz noise never
/// flicker the backlight.
///
/// Filtering is asymmetric: brightening uses a brief 0.5 s hold (0.28 blend,
/// 0.8 s cooldown, 0.20 hysteresis) to reject single-frame specular spikes,
/// while dimming uses a 2.0 s hold (0.18 blend, 0.30 hysteresis) so brief hand
/// occlusion never plunges brightness yet real room darkening settles smoothly.
#[derive(Default)]
struct RawLightFilter {
    smoothed: Option<f32>,
    startup_sample: Option<f32>,
    published: f32,
    published_at: u64,
    /// When a bright-enough reading first became a brighten candidate, in ns.
    up_pending_since: Option<u64>,
    /// When a dark-enough reading first became a dim candidate, in ns.
    dim_pending_since: Option<u64>,
}

impl RawLightFilter {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Feeds the raw Clear channel, whose lux is a quarter of its count.
    #[cfg(test)]
    fn feed(&mut self, clear: f32, ns: u64) -> Option<f32> {
        self.feed_lux(clear * 0.25, ns)
    }

    fn feed_lux(&mut self, lux: f32, ns: u64) -> Option<f32> {
        if !lux.is_finite() || lux < 0.0 {
            return None;
        }
        let Some(prev) = self.smoothed else {
            let initial = match self.startup_sample.take() {
                Some(first) => first.min(lux),
                None if lux > STARTUP_CONFIRM_THRESHOLD_LUX => {
                    self.startup_sample = Some(lux);
                    return None;
                }
                None => lux,
            };
            self.smoothed = Some(initial);
            self.published = initial;
            self.published_at = ns;
            self.up_pending_since = None;
            self.dim_pending_since = None;
            return Some(initial);
        };

        // Upward: responsive brightening with a 0.5 s confirmation hold to
        // reject momentary reflections or sensor spikes.
        if lux >= self.published {
            self.dim_pending_since = None;
            let alpha_up = 0.28;
            let up_hold = 500_000_000;
            let cooldown_up = 800_000_000;
            let delta_up = 0.20;
            let smoothed = prev * (1.0 - alpha_up) + lux * alpha_up;
            self.smoothed = Some(smoothed);
            let delta = ((smoothed + 1.0).ln() - (self.published + 1.0).ln()).abs();
            if smoothed >= self.published && delta >= delta_up {
                let pending = *self.up_pending_since.get_or_insert(ns);
                if ns.saturating_sub(pending) >= up_hold
                    && ns.saturating_sub(self.published_at) >= cooldown_up
                {
                    self.published = smoothed;
                    self.published_at = ns;
                    self.up_pending_since = None;
                    return Some(smoothed);
                }
            } else {
                self.up_pending_since = None;
            }
            return None;
        }

        // Downward: gentle smoothing and a 2 s hold so brief hand occlusion
        // cannot dim the screen while real darkening settles promptly.
        self.up_pending_since = None;
        let alpha_down = 0.18;
        let delta_down = 0.30;
        let dim_hold = 2_000_000_000;
        let dim_gap = 1_500_000_000;
        let smoothed = prev * (1.0 - alpha_down) + lux * alpha_down;
        self.smoothed = Some(smoothed);
        let delta = ((smoothed + 1.0).ln() - (self.published + 1.0).ln()).abs();
        if smoothed < self.published && delta >= delta_down {
            let pending = *self.dim_pending_since.get_or_insert(ns);
            if ns.saturating_sub(pending) >= dim_hold
                && ns.saturating_sub(self.published_at) >= dim_gap
            {
                // One downward publish drops at most 40 % of what was
                // published: a real dark room fades down in gentle steps.
                let published = smoothed.max(self.published * 0.60);
                self.published = published;
                self.published_at = ns;
                self.dim_pending_since = None;
                return Some(published);
            }
        } else {
            self.dim_pending_since = None;
        }
        None
    }
}

/// USF's rotation vector carries Android's estimated heading accuracy, in
/// radians (-1 where it has none), as the sensor core's 0-3 status.
fn heading_accuracy(radians: Option<f32>) -> u8 {
    match radians {
        Some(r) if r >= 0.0 && r <= 10f32.to_radians() => 3,
        Some(r) if r >= 0.0 && r <= 30f32.to_radians() => 2,
        Some(r) if r >= 0.0 => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use crate::fusion::heading;

    /// A turn of `degrees` about `axis` as a rotation vector.
    fn turn(axis: [f32; 3], degrees: f32) -> (f32, f32, f32, f32) {
        let (sin, cos) = (degrees.to_radians() / 2.0).sin_cos();
        (axis[0] * sin, axis[1] * sin, axis[2] * sin, cos)
    }

    fn close(a: f64, b: f64) -> bool {
        let d = (a - b).rem_euclid(360.0);
        d.min(360.0 - d) < 0.01
    }

    #[test]
    fn flat_heading_follows_the_top_edge() {
        let (x, y, z, w) = turn([0.0, 0.0, 1.0], 0.0);
        assert!(close(heading(x, y, z, w), 0.0));
        // Turned 90 degrees counterclockwise about up: the top edge points
        // west.
        let (x, y, z, w) = turn([0.0, 0.0, 1.0], 90.0);
        assert!(close(heading(x, y, z, w), 270.0));
    }

    #[test]
    fn upright_heading_follows_the_back() {
        // Stood up from flat, facing north: the screen faces south, the
        // back north.
        let (x, y, z, w) = turn([1.0, 0.0, 0.0], 90.0);
        assert!(close(heading(x, y, z, w), 0.0));
    }

    #[test]
    fn sample_from_the_redmagic() {
        // Lying on a desk, steinerctl raw rotv.
        let h = heading(0.0088, -0.0078, -0.938, 0.3465);
        assert!((h - 139.5).abs() < 1.0, "{h}");
    }

    #[test]
    fn suspend_and_resume_toggle_state_and_return_ack() {
        use super::{Command, State};
        use crate::bus::Kind;

        let mut state = State::default();
        assert!(!state.suspended);
        let (reply, _answered) = async_channel::bounded(1);
        assert!(
            state
                .command(Command::Claim(Kind::Orientation, ":1.1".into(), reply))
                .is_none()
        );

        let (tx, _rx) = async_channel::bounded(1);
        assert!(state.command(Command::Suspend(tx)).is_some());
        assert!(state.suspended);

        assert!(state.command(Command::Resume).is_none());
        assert!(!state.suspended);
    }

    #[test]
    fn a_claim_that_starts_the_orientation_waits_for_its_first_reading() {
        use super::{Command, State};
        use crate::bus::Kind;
        use crate::orientation::Orientation;

        const G: f32 = 9.8;
        let claim = |state: &mut State, kind, who: &str| {
            let (reply, answered) = async_channel::bounded(1);
            state.command(Command::Claim(kind, who.into(), reply));
            answered
        };
        let mut state = State::default();
        state.props.has_orientation = true;
        state.orient(0.0, G, 0.0, 0);
        state.command(Command::Release(Kind::Orientation, ":1.0".into()));

        // Turned while the sensor was off.
        let first = claim(&mut state, Kind::Orientation, ":1.1");
        assert!(state.replies.is_empty());
        // Another claim on a running sensor, and another sensor's, are
        // answered with the next publication.
        let second = claim(&mut state, Kind::Orientation, ":1.2");
        let light = claim(&mut state, Kind::Light, ":1.1");
        assert_eq!(state.replies.len(), 2);
        state.orient(-G, 0.0, 0.0, 10_000_000);
        assert_eq!(state.props.orientation, Orientation::LeftUp);
        assert_eq!(state.replies.len(), 3);
        for reply in state.replies.drain(..) {
            reply.try_send(()).unwrap();
        }
        assert!(first.try_recv().is_ok() && second.try_recv().is_ok() && light.try_recv().is_ok());

        // A release answers a claim still waiting.
        state.command(Command::Release(Kind::Orientation, ":1.1".into()));
        state.command(Command::Release(Kind::Orientation, ":1.2".into()));
        let waiting = claim(&mut state, Kind::Orientation, ":1.3");
        assert!(state.replies.is_empty());
        state.command(Command::Gone(":1.3".into()));
        assert_eq!(state.replies.len(), 1);
        drop(waiting);
    }

    #[test]
    fn raw_light_filter_smooths_and_debounces() {
        use super::RawLightFilter;

        const S: u64 = 1_000_000_000;
        let mut f = RawLightFilter::default();
        assert_eq!(f.feed(-1.0, 0), None);
        assert_eq!(f.feed(f32::NAN, 0), None);
        assert_eq!(f.feed(f32::INFINITY, 0), None);
        assert_eq!(f.feed(800.0, 0), Some(200.0));
        // Small noise around 200 lux stays suppressed.
        for i in 0..5 {
            let clear = if i % 2 == 0 { 820.0 } else { 780.0 };
            assert_eq!(f.feed(clear, S + (i as u64 + 1) * S), None);
        }

        // Brightening: a single spike is rejected; past the 0.5 s hold and
        // 0.8 s cooldown a sustained bright reading publishes.
        let mut bright = RawLightFilter::default();
        assert_eq!(bright.feed(800.0, 0), Some(200.0));
        assert_eq!(bright.feed(8000.0, 300_000_000), None);
        assert_eq!(bright.feed(8000.0, 800_000_000 - 1), None);
        let published = bright
            .feed(8000.0, 800_000_000)
            .expect("brightens after 0.5 s hold and 0.8 s cooldown");
        assert!(published > 200.0);

        // Reset makes the next valid sample publish immediately.
        f.reset();
        assert_eq!(f.feed(-1.0, 10 * S), None);
        assert_eq!(f.feed(800.0, 10 * S + 1), Some(200.0));
    }

    #[test]
    fn raw_light_filter_feed_lux_takes_lux_directly() {
        use super::RawLightFilter;

        let mut f = RawLightFilter::default();
        assert_eq!(f.feed_lux(-0.1, 0), None);
        assert_eq!(f.feed_lux(f32::NAN, 0), None);
        assert_eq!(f.feed_lux(f32::INFINITY, 0), None);
        assert_eq!(f.feed_lux(17.9, 0), Some(17.9));

        let mut clear = RawLightFilter::default();
        let mut lux = RawLightFilter::default();
        assert_eq!(clear.feed(800.0, 0), lux.feed_lux(200.0, 0));

        // EMA is 0.72 * prev + 0.28 * lux; brightening needs both a 0.5 s
        // confirmation hold and the 0.8 s cooldown.
        let mut ema = RawLightFilter::default();
        assert_eq!(ema.feed_lux(100.0, 0), Some(100.0));
        assert_eq!(ema.feed_lux(1000.0, 300_000_000), None); // smoothed = 352.0
        let smoothed = ema.feed_lux(1000.0, 800_000_000).unwrap(); // smoothed = 533.44
        assert!((smoothed - 533.44).abs() < 0.01, "{smoothed}");

        // Single spike after cooldown still waits out the 0.5 s hold.
        let mut spike = RawLightFilter::default();
        assert_eq!(spike.feed_lux(100.0, 0), Some(100.0));
        assert_eq!(spike.feed_lux(1000.0, 1_000_000_000), None);
        assert_eq!(spike.feed_lux(1000.0, 1_499_999_999), None);
        assert!(spike.feed_lux(1000.0, 1_500_000_000).is_some());
    }

    #[test]
    fn back_light_short_occlusion_does_not_dim() {
        use super::RawLightFilter;

        const MS: u64 = 1_000_000;
        let mut f = RawLightFilter::default();
        assert_eq!(f.feed_lux(100.0, 0), Some(100.0));

        // A hand covers the light sensor: 0 lux for 1.5 s (under the 2 s hold).
        for i in 1..=15 {
            assert_eq!(f.feed_lux(0.0, i * 100 * MS), None, "dimmed at {i}");
        }
        assert!(f.dim_pending_since.is_some());
        // The hand leaves before the 2 s hold: no dim is published.
        for i in 16..=40 {
            assert_eq!(f.feed_lux(100.0, i * 100 * MS), None, "dimmed at {i}");
        }
        assert!(f.dim_pending_since.is_none());
        assert_eq!(f.published, 100.0);
    }

    #[test]
    fn back_light_sustained_dark_dims_in_slow_steps() {
        use super::RawLightFilter;

        const MS: u64 = 1_000_000;
        let mut f = RawLightFilter::default();
        assert_eq!(f.feed_lux(100.0, 0), Some(100.0));

        let mut published = Vec::new();
        for i in 1..=150 {
            if let Some(lux) = f.feed_lux(0.0, i * 100 * MS) {
                published.push((i * 100, lux));
            }
        }
        assert!(published.len() >= 4, "{published:?}");

        let (first_at, first) = published[0];
        assert!(first_at >= 2_000, "{first_at} ms");
        assert!((first - 60.0).abs() < 0.01, "{first}");

        let mut last = 100.0_f32;
        for &(_, lux) in &published {
            assert!(lux >= last * 0.60 - 0.01, "{lux} from {last}");
            assert!(lux < last, "{lux} from {last}");
            last = lux;
        }
        assert!(last < 20.0, "{last}");
    }

    #[test]
    fn back_light_brightens_after_half_second_hold() {
        use super::RawLightFilter;

        const MS: u64 = 1_000_000;
        let mut f = RawLightFilter::default();
        assert_eq!(f.feed_lux(10.0, 0), Some(10.0));
        assert_eq!(f.feed_lux(10.0, 1_000 * MS), None);

        let bright_at = 2_000 * MS;
        assert_eq!(f.feed_lux(1000.0, bright_at), None);
        assert_eq!(f.feed_lux(1000.0, bright_at + 450 * MS), None);
        let first = f
            .feed_lux(1000.0, bright_at + 500 * MS)
            .expect("brightens after 500 ms hold");
        assert!((first - 630.48).abs() < 0.05, "{first}");

        let mut last = first;
        let mut i = 1;
        while last < 900.0 && i <= 40 {
            if let Some(next) = f.feed_lux(1000.0, bright_at + (500 + i * 50) * MS) {
                last = next;
            }
            i += 1;
        }
        assert!(last > 900.0, "{last}");
        assert!(i * 50 <= 1_500, "{} ms", i * 50);
    }

    #[test]
    fn back_tcs3720_crgb_formula_and_invalid_frames() {
        use super::back_tcs3720_crgb_to_lux;

        let indoor = back_tcs3720_crgb_to_lux(694.25, 333.0, 232.25, 139.0).unwrap();
        assert!((indoor - 17.9).abs() < 0.05, "{indoor}");
        let strong = back_tcs3720_crgb_to_lux(1000.0, 100.0, 100.0, 100.0).unwrap();
        assert!((strong - 29.55).abs() < 0.05, "{strong}");
        let hi_ir = back_tcs3720_crgb_to_lux(300.0, 400.0, 0.0, 0.0).unwrap();
        assert!((hi_ir - 0.0243).abs() < 0.001, "{hi_ir}");
        assert_eq!(back_tcs3720_crgb_to_lux(0.0, 100.0, 0.0, 0.0), Some(0.0));
        assert_eq!(back_tcs3720_crgb_to_lux(-1.0, 0.0, 0.0, 0.0), None);
        assert_eq!(back_tcs3720_crgb_to_lux(f32::NAN, 1.0, 1.0, 1.0), None);
        assert_eq!(back_tcs3720_crgb_to_lux(1.0, f32::INFINITY, 1.0, 1.0), None);
        assert_eq!(back_tcs3720_crgb_to_lux(1.0, 1.0, f32::NAN, 1.0), None);
        assert_eq!(
            back_tcs3720_crgb_to_lux(1.0, 1.0, 1.0, f32::NEG_INFINITY),
            None
        );
    }

    #[test]
    fn prefer_raw_light_strictly_scoped_to_xiaomi_tcs3720() {
        use super::{Attributes, Sensor, Source, State};
        use crate::ssc::{AttrValue, attr};

        let light_attrs = |vendor: &str, name: &str| {
            Attributes(vec![
                (attr::VENDOR, vec![AttrValue::Str(vendor.to_owned())]),
                (attr::NAME, vec![AttrValue::Str(name.to_owned())]),
            ])
        };
        let mut state = State::default();
        state.sensors.insert(
            Source::AmbientLightRaw,
            Sensor {
                available: false,
                ..Sensor::default()
            },
        );
        assert!(!state.prefer_raw_light());
        state
            .sensors
            .get_mut(&Source::AmbientLightRaw)
            .unwrap()
            .available = true;
        assert!(!state.prefer_raw_light());
        // Missing ambient_light on a non-Xiaomi phone stays false so
        // Source::WiseRgb / Source::Color and non-TCS3720 phones are untouched.
        state.sensors.insert(
            Source::Light,
            Sensor {
                looked_up: true,
                available: false,
                ..Sensor::default()
            },
        );
        assert!(!state.prefer_raw_light());
        // Xiaomi TCS3720 (vendor case-insensitive) -> true.
        state.sensors.insert(
            Source::Light,
            Sensor {
                looked_up: true,
                available: true,
                attrs: Some(light_attrs("Xiaomi", "TCS3720ALSPRX")),
                ..Sensor::default()
            },
        );
        assert!(state.prefer_raw_light());
        // Other vendor with same name -> false.
        state.sensors.get_mut(&Source::Light).unwrap().attrs =
            Some(light_attrs("ams", "TCS3720"));
        assert!(!state.prefer_raw_light());
        // Xiaomi but different sensor -> false.
        state.sensors.get_mut(&Source::Light).unwrap().attrs =
            Some(light_attrs("xiaomi", "TCS3701"));
        assert!(!state.prefer_raw_light());

        // Single-sensor Xiaomi TCS3720 without BackLightStrm returns raw
        // filtered lux directly without applying bixi's dual-ALS curve.
        state.sensors.get_mut(&Source::Light).unwrap().attrs =
            Some(light_attrs("xiaomi", "TCS3720ALSPRX"));
        state.last_front_lux = Some(100.0);
        assert_eq!(state.feed_fused_light(Source::AmbientLightRaw, 0), Some(100.0));
    }

    #[test]
    fn back_light_priority_and_gating() {
        use super::{Attributes, Kind, Sensor, Source, State, Uid};
        use crate::ssc::{AttrValue, attr};

        let attrs = |vendor: &str, name: &str| {
            Attributes(vec![
                (attr::VENDOR, vec![AttrValue::Str(vendor.to_owned())]),
                (attr::NAME, vec![AttrValue::Str(name.to_owned())]),
            ])
        };
        let mut state = State::default();
        state.claims.entry(Kind::Light).or_default().insert("who".into());
        state.sensors.insert(
            Source::Light,
            Sensor {
                uid: Some(Uid { low: 1, high: 0 }),
                looked_up: true,
                available: true,
                attrs: Some(attrs("xiaomi", "TCS3720ALSPRX")),
                ..Sensor::default()
            },
        );
        state.sensors.insert(
            Source::AmbientLightRaw,
            Sensor {
                uid: Some(Uid { low: 2, high: 0 }),
                available: true,
                ..Sensor::default()
            },
        );
        assert!(state.light_blocked(Source::Light));
        assert!(!state.light_blocked(Source::AmbientLightRaw));

        state.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                uid: Some(Uid { low: 3, high: 0 }),
                available: true,
                ..Sensor::default()
            },
        );
        assert!(!state.light_blocked(Source::BackLightStrm));
        assert!(state.light_blocked(Source::Light));
        assert!(!state.light_blocked(Source::AmbientLightRaw));

        state.sensors.get_mut(&Source::AmbientLightRaw).unwrap().available = false;
        assert!(state.light_blocked(Source::AmbientLightRaw));
        state.sensors.get_mut(&Source::AmbientLightRaw).unwrap().available = true;

        state.sensors.get_mut(&Source::BackLightStrm).unwrap().available = false;
        assert!(state.light_blocked(Source::BackLightStrm));
        assert!(!state.light_blocked(Source::AmbientLightRaw));
    }

    #[test]
    fn front_light_brightens_when_back_is_covered() {
        use super::{
            FRONT_OLED_LEAKAGE_FALLBACK_LUX, Sensor, Source, State, bixi_stock_lux_to_denial_lux,
        };

        const MS: u64 = 1_000_000;
        let mut state = State::default();
        state.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        state.last_back_lux = Some(0.0);
        state.last_front_lux = Some(FRONT_OLED_LEAKAGE_FALLBACK_LUX);
        assert_eq!(
            state.feed_fused_light(Source::AmbientLightRaw, 0),
            Some(bixi_stock_lux_to_denial_lux(0.0))
        );

        // Single-frame specular spike (under 500 ms) is rejected, and
        // interleaved dark rear samples must NOT re-feed the stale front spike.
        state.last_front_lux = Some(500.0);
        let bright_at = 1_000 * MS;
        assert_eq!(state.feed_fused_light(Source::AmbientLightRaw, bright_at), None);
        assert_eq!(state.feed_fused_light(Source::BackLightStrm, bright_at + 600 * MS), None);
        assert_eq!(state.feed_fused_light(Source::AmbientLightRaw, bright_at + 300 * MS), None);

        let first = state
            .feed_fused_light(Source::AmbientLightRaw, bright_at + 500 * MS)
            .expect("brightens after 500 ms hold");
        assert!(first > bixi_stock_lux_to_denial_lux(100.0), "{first}");

        let mut last = first;
        let target = bixi_stock_lux_to_denial_lux(400.0);
        for step in 1..=30 {
            if let Some(next) =
                state.feed_fused_light(Source::AmbientLightRaw, bright_at + (500 + step * 100) * MS)
            {
                last = next;
            }
        }
        assert!(last >= target, "{last} < {target}");
    }

    #[test]
    fn front_oled_leakage_scales_with_backlight_and_never_deadlocks_on_table() {
        use super::{
            FRONT_OLED_LEAKAGE_FALLBACK_LUX, Sensor, Source, State, bixi_stock_lux_to_denial_lux,
            front_oled_leakage_lux, parse_backlight_ratio,
        };

        assert_eq!(parse_backlight_ratio("8688\n", "16383\n"), Some(8688.0 / 16383.0));
        assert_eq!(parse_backlight_ratio("20000", "16383"), Some(1.0));
        assert_eq!(parse_backlight_ratio("-5", "16383"), Some(0.0));
        assert_eq!(parse_backlight_ratio("100", "0"), None);
        assert_eq!(parse_backlight_ratio("bad", "16383"), None);

        let min_leak = front_oled_leakage_lux(Some(1627.0 / 16383.0));
        assert!(min_leak < 3.0 && min_leak > 2.0, "{min_leak}");
        let mid_leak = front_oled_leakage_lux(Some(8688.0 / 16383.0));
        assert!(mid_leak > 18.5 && mid_leak < 21.0, "{mid_leak}");
        let max_leak = front_oled_leakage_lux(Some(1.0));
        assert!((max_leak - 64.0).abs() < 0.01, "{max_leak}");
        assert_eq!(front_oled_leakage_lux(None), FRONT_OLED_LEAKAGE_FALLBACK_LUX);

        const MS: u64 = 1_000_000;
        let mut state = State::default();
        state.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        state.last_back_lux = Some(0.0);
        state.last_front_lux = Some(FRONT_OLED_LEAKAGE_FALLBACK_LUX);
        assert_eq!(
            state.feed_fused_light(Source::AmbientLightRaw, 0),
            Some(bixi_stock_lux_to_denial_lux(0.0))
        );
        for i in 1..=100 {
            assert_eq!(
                state.feed_fused_light(Source::AmbientLightRaw, i * 100 * MS),
                None,
                "at {i}"
            );
            assert_eq!(state.raw_light.published, 0.0);
        }

        let mut desk = State::default();
        desk.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        desk.last_back_lux = Some(0.0);
        desk.last_front_lux = Some(35.0);
        let desk_lux = desk.feed_fused_light(Source::AmbientLightRaw, 0).unwrap();
        assert!(desk_lux > 80.0, "desk_lux={desk_lux}");
    }

    #[test]
    fn dual_als_fusion_scales_outer_sensor_when_open_and_prefers_it_when_closed() {
        use super::{
            FRONT_OLED_LEAKAGE_FALLBACK_LUX, Sensor, Source, State,
            bixi_stock_lux_to_denial_lux, fuse_front_back_lux, open_back_effective_lux,
        };

        // Near-darkness keeps the rear sensor gentle (0.25x <= 5 lux) so stray
        // room reflections do not lift dark-room brightness.
        assert!((open_back_effective_lux(0.0) - 0.0).abs() < 0.001);
        assert!((open_back_effective_lux(4.0) - 1.0).abs() < 0.001);
        assert!((open_back_effective_lux(80.0) - 60.0).abs() < 0.01);
        assert!((open_back_effective_lux(500.0) - 450.0).abs() < 0.01);
        assert!((open_back_effective_lux(20_000.0) - 18_000.0).abs() < 0.1);
        assert_eq!(open_back_effective_lux(-5.0), 0.0);
        assert_eq!(open_back_effective_lux(f32::NAN), 0.0);

        // Covering the rear sensor (b <= f) never dims the inner screen.
        assert_eq!(fuse_front_back_lux(false, Some(50.0), Some(0.0)), Some(50.0));
        assert_eq!(fuse_front_back_lux(false, Some(120.0), Some(80.0)), Some(120.0));

        // Backlit rooms, lamps, and shaded outdoor scenes engage the rear
        // sensor smoothly even when the front sensor is in shadow (<= 25 lux).
        let lamp = fuse_front_back_lux(false, Some(5.0), Some(300.0)).unwrap();
        assert!(lamp > 240.0 && lamp < 260.0, "{lamp}");
        let bright_back = fuse_front_back_lux(false, Some(0.0), Some(5_000.0)).unwrap();
        assert!((bright_back - 4_500.0).abs() < 1.0, "{bright_back}");
        let sun = fuse_front_back_lux(false, Some(500.0), Some(20_000.0)).unwrap();
        assert!((sun - 18_000.0).abs() < 1.0, "{sun}");

        // Closed: rear cover sensor leads directly without scaling.
        assert_eq!(fuse_front_back_lux(true, Some(0.0), Some(420.0)), Some(420.0));

        assert!((bixi_stock_lux_to_denial_lux(0.0) - 0.32).abs() < 0.01);
        assert!((bixi_stock_lux_to_denial_lux(100.0) - 129.56).abs() < 0.01);
        assert!((bixi_stock_lux_to_denial_lux(64_000.0) - 10_000.0).abs() < 0.01);
        assert_eq!(bixi_stock_lux_to_denial_lux(100_000.0), 10_000.0);

        // End-to-end unfolded rear-lamp test: shining a lamp on the rear sensor
        // while the inner screen sits in dim light brightens after the 500 ms
        // hold, yet interleaved front frames cannot prematurely confirm a
        // single-frame rear specular glitch, and removing the lamp dims back.
        const MS: u64 = 1_000_000;
        let mut state = State::default();
        for source in [Source::AmbientLightRaw, Source::BackLightStrm] {
            state.sensors.insert(
                source,
                Sensor {
                    available: true,
                    on: true,
                    ..Sensor::default()
                },
            );
        }
        state.last_front_lux = Some(FRONT_OLED_LEAKAGE_FALLBACK_LUX + 5.0);
        state.last_back_lux = Some(2.0);
        let base = state
            .feed_fused_light(Source::AmbientLightRaw, 0)
            .expect("initial dim reading");
        assert!((base - bixi_stock_lux_to_denial_lux(5.0)).abs() < 0.1, "{base}");

        // Rear lamp turns on (1000 lux -> 900 eff). First frame starts 500 ms hold;
        // interleaved front samples must NOT advance or confirm it early.
        state.last_back_lux = Some(1_000.0);
        assert_eq!(state.feed_fused_light(Source::BackLightStrm, 1_000 * MS), None);
        assert_eq!(state.feed_fused_light(Source::AmbientLightRaw, 1_600 * MS), None);
        assert_eq!(state.feed_fused_light(Source::AmbientLightRaw, 1_900 * MS), None);

        // Second rear sample at 2.0 s confirms and brightens clearly.
        let lifted = state
            .feed_fused_light(Source::BackLightStrm, 2_000 * MS)
            .expect("rear lamp brightens unfolded screen");
        assert!(lifted > base + 50.0, "lifted={lifted} base={base}");

        // Rear lamp removed: front takes back control and dims after 2.0 s hold.
        state.last_back_lux = Some(2.0);
        assert_eq!(state.feed_fused_light(Source::BackLightStrm, 3_000 * MS), None);
        let mut dimmed = None;
        for step in 0..=15 {
            if let Some(v) =
                state.feed_fused_light(Source::AmbientLightRaw, (3_200 + step * 300) * MS)
            {
                dimmed = Some(v);
                break;
            }
        }
        assert!(dimmed.is_some_and(|v| v < lifted), "dimmed={dimmed:?} lifted={lifted}");

        // Cold-start single-frame rear spike while unfolded must NOT be
        // confirmed by front samples before the rear sensor sends its own
        // second frame.
        let mut rear_spike = State::default();
        for source in [Source::AmbientLightRaw, Source::BackLightStrm] {
            rear_spike.sensors.insert(
                source,
                Sensor {
                    available: true,
                    on: true,
                    ..Sensor::default()
                },
            );
        }
        rear_spike.last_back_lux = Some(50_000.0);
        assert_eq!(rear_spike.feed_fused_light(Source::BackLightStrm, 0), None);
        rear_spike.last_front_lux = Some(FRONT_OLED_LEAKAGE_FALLBACK_LUX + 5.0);
        assert_eq!(rear_spike.feed_fused_light(Source::AmbientLightRaw, 200 * MS), None);
        assert_eq!(rear_spike.feed_fused_light(Source::AmbientLightRaw, 500 * MS), None);
        rear_spike.last_back_lux = Some(0.0);
        assert_eq!(rear_spike.feed_fused_light(Source::BackLightStrm, 1_000 * MS), None);
        let clean = rear_spike
            .feed_fused_light(Source::AmbientLightRaw, 1_300 * MS)
            .expect("front publishes cleanly once rear spike clears");
        assert!((clean - bixi_stock_lux_to_denial_lux(5.0)).abs() < 0.1, "{clean}");
    }

    #[test]
    fn front_and_back_dark_readings_never_fall_back_to_other_channels() {
        use super::{
            Command, RawLightFilter, Sensor, Source, State, back_light_lux,
            back_tcs3720_crgb_to_lux, bixi_stock_lux_to_denial_lux, front_light_lux,
            front_tcs3720_crgb_to_lux,
        };

        const MS: u64 = 1_000_000;

        let prox_off = [
            8249.75f32, 3657.75, 3227.75, 1548.5, 1.0, 1.0, 1.0, 1.0,
            11.0, 11.0, 11.0, 11.0, 0.0, 0.0, 0.0, 0.0,
        ];
        let lux_off = front_light_lux(&prox_off).unwrap();
        assert!((lux_off - 184.17).abs() < 0.2, "{lux_off}");

        let prox_on = [
            8052.25f32, 3545.75, 3177.75, 1527.75, 8052.25, 3545.75, 3177.75, 1527.75,
        ];
        let lux_on = front_light_lux(&prox_on).unwrap();
        assert!((lux_on - 179.2).abs() < 1.0, "{lux_on}");

        assert_eq!(front_tcs3720_crgb_to_lux(100.0, -1.0, 0.0, 0.0), None);
        assert_eq!(front_tcs3720_crgb_to_lux(100.0, 0.0, -1.0, 0.0), None);
        assert_eq!(back_tcs3720_crgb_to_lux(100.0, 0.0, 0.0, -1.0), None);

        let front_dark = [0.5f32, 0.25, 0.25, 0.0, 99_999.0, 100.0, 100.0, 100.0];
        assert!(front_light_lux(&front_dark).unwrap() < 0.1);
        let front_zero = [0.0f32, 0.0, 0.0, 0.0, 99_999.0, 100.0, 100.0, 100.0];
        assert_eq!(front_light_lux(&front_zero), Some(0.0));

        let back_dark_zero = [99_999.0f32, 100.0, 100.0, 100.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(back_light_lux(&back_dark_zero), Some(0.0));
        let back_dark_low = [35_000.0f32, 500.0, 500.0, 500.0, 0.5, 0.25, 0.25, 0.0];
        assert!(back_light_lux(&back_dark_low).unwrap() < 0.1);

        assert_eq!(front_light_lux(&[800.0]), Some(200.0));
        assert_eq!(front_light_lux(&[]), None);
        assert_eq!(front_light_lux(&[f32::NAN]), None);

        let mut wait_front = State::default();
        wait_front.sensors.insert(
            Source::AmbientLightRaw,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        wait_front.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        wait_front.last_back_lux = Some(50.0);
        assert_eq!(
            wait_front.feed_fused_light_with_lid(Source::BackLightStrm, false, 0),
            None
        );
        assert_eq!(
            wait_front.feed_fused_light_with_lid(Source::BackLightStrm, false, 1_500 * MS),
            None
        );
        assert_eq!(
            wait_front.feed_fused_light_with_lid(Source::BackLightStrm, false, 2_000 * MS),
            Some(bixi_stock_lux_to_denial_lux(50.0))
        );

        let mut open_spike = State::default();
        open_spike.sensors.insert(
            Source::AmbientLightRaw,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        open_spike.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        open_spike.last_front_lux = Some(50_000.0);
        assert_eq!(
            open_spike.feed_fused_light_with_lid(Source::AmbientLightRaw, false, 100 * MS),
            None
        );
        open_spike.last_back_lux = Some(0.0);
        assert_eq!(
            open_spike.feed_fused_light_with_lid(Source::BackLightStrm, false, 150 * MS),
            None
        );
        open_spike.last_front_lux = Some(12.0);
        let settled = open_spike
            .feed_fused_light_with_lid(Source::AmbientLightRaw, false, 600 * MS)
            .expect("second front sample confirms low lux");
        assert!(settled < 20.0, "settled={settled}");

        let mut closed_spike = State::default();
        closed_spike.sensors.insert(
            Source::AmbientLightRaw,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        closed_spike.sensors.insert(
            Source::BackLightStrm,
            Sensor {
                available: true,
                on: true,
                ..Sensor::default()
            },
        );
        closed_spike.command(Command::LidClosed(true));
        closed_spike.last_back_lux = Some(50_000.0);
        assert_eq!(
            closed_spike.feed_fused_light_with_lid(Source::BackLightStrm, true, 100 * MS),
            None
        );
        closed_spike.last_front_lux = Some(0.0);
        assert_eq!(
            closed_spike.feed_fused_light_with_lid(Source::AmbientLightRaw, true, 150 * MS),
            None
        );
        closed_spike.last_back_lux = Some(2.0);
        let closed_settled = closed_spike
            .feed_fused_light_with_lid(Source::BackLightStrm, true, 600 * MS)
            .expect("second rear sample confirms low lux");
        assert!(closed_settled < 20.0, "closed_settled={closed_settled}");

        // Lid transition fully resets filter state and stale sensor caches
        // while keeping >250 lux two-frame spike protection active.
        closed_spike.command(Command::LidClosed(false));
        assert!(closed_spike.raw_light.smoothed.is_none());
        assert!(closed_spike.raw_light.startup_sample.is_none());
        assert!(closed_spike.last_front_lux.is_none());
        assert!(closed_spike.last_back_lux.is_none());
        assert!(closed_spike.front_wait_since.is_none());

        closed_spike.last_front_lux = Some(1_000.0);
        assert_eq!(
            closed_spike.feed_fused_light(Source::AmbientLightRaw, 1_000 * MS),
            None
        );
        closed_spike.last_front_lux = Some(20.0);
        let after_flip = closed_spike
            .feed_fused_light(Source::AmbientLightRaw, 1_200 * MS)
            .expect("post-flip reading confirmed");
        assert!(after_flip < 50.0, "after_flip={after_flip}");

        let mut spike = RawLightFilter::default();
        assert_eq!(spike.feed_lux(50_000.0, 0), None);
        assert_eq!(spike.feed_lux(2.0, 200 * MS), Some(2.0));

        let mut sun_wake = RawLightFilter::default();
        assert_eq!(sun_wake.feed_lux(20_000.0, 0), None);
        assert_eq!(sun_wake.feed_lux(18_000.0, 200 * MS), Some(18_000.0));
    }

    #[test]
    fn lid_transition_clears_stale_caches_and_ignores_repeats() {
        use super::{
            Command, FRONT_OLED_LEAKAGE_FALLBACK_LUX, Sensor, Source, State,
            bixi_stock_lux_to_denial_lux,
        };

        const MS: u64 = 1_000_000;
        let mut state = State::default();
        for source in [Source::AmbientLightRaw, Source::BackLightStrm] {
            state.sensors.insert(
                source,
                Sensor {
                    available: true,
                    on: true,
                    ..Sensor::default()
                },
            );
        }

        // (a) Outdoors closed (20,000 lux on rear sensor) -> walk indoors and
        // unfold -> first indoor front reading (50 lux) must NOT blend with the
        // stale 20,000 lux rear reading.
        state.command(Command::LidClosed(true));
        state.last_back_lux = Some(20_000.0);
        assert_eq!(state.feed_fused_light(Source::BackLightStrm, 0), None);
        assert!(state.feed_fused_light(Source::BackLightStrm, 200 * MS).is_some());

        state.command(Command::LidClosed(false));
        assert_eq!(state.last_back_lux, None);
        assert_eq!(state.last_front_lux, None);
        assert!(state.raw_light.smoothed.is_none());
        assert!(state.front_wait_since.is_none());

        state.last_front_lux = Some(50.0);
        let indoor_front_eff = (50.0 - FRONT_OLED_LEAKAGE_FALLBACK_LUX).max(0.0);
        let indoor_out = state
            .feed_fused_light(Source::AmbientLightRaw, 500 * MS)
            .expect("indoor front sample publishes immediately after unfold");
        assert!(
            (indoor_out - bixi_stock_lux_to_denial_lux(indoor_front_eff)).abs() < 0.01,
            "indoor_out={indoor_out}"
        );

        // (b) Repeating the same lid state must NOT clear caches or filter.
        state.command(Command::LidClosed(false));
        assert_eq!(state.last_front_lux, Some(50.0));
        assert_eq!(state.raw_light.smoothed, Some(indoor_front_eff));
        assert_eq!(state.raw_light.published, indoor_front_eff);

        // (c) Reverse direction: unfolding in bright sun then closing clears
        // both caches so a subsequent dim rear reading stays clean.
        state.last_front_lux = Some(20_000.0);
        state.command(Command::LidClosed(true));
        assert_eq!(state.last_front_lux, None);
        assert_eq!(state.last_back_lux, None);
        assert!(state.raw_light.smoothed.is_none());
        state.last_back_lux = Some(15.0);
        assert_eq!(
            state.feed_fused_light(Source::BackLightStrm, 1_000 * MS),
            Some(bixi_stock_lux_to_denial_lux(15.0))
        );
    }
}
