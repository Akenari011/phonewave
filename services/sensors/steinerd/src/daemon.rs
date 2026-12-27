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
use crate::orientation::Classifier;
use crate::pb::{self, Value};
use crate::qmi;
use crate::ssc::{self, Attributes, Core, EnableOpts, Event, Uid, attr, msg};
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
    /// Raw ambient light channels (Clear first), used when the processed
    /// ambient_light sensor reports zeros on Xiaomi TCS3720.
    AmbientLightRaw,
    /// The rear TCS3720 (found dynamically by name; data_type is empty so
    /// follow() never looks it up as a regular data type).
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
    const ALL: [Source; 16] = [
        Source::Accel,
        Source::Gyro,
        Source::GyroCal,
        Source::Mag,
        Source::MagCal,
        Source::RotationVector,
        Source::Light,
        Source::WiseRgb,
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
            Source::WiseRgb | Source::AmbientLightRaw | Source::BackLightStrm => return None,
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
/// the core has one, and wise_rgb stands in for a missing ambient_light.
fn sources(kind: Kind) -> &'static [Source] {
    match kind {
        Kind::Orientation | Kind::Accel => &[Source::Accel],
        Kind::Gyro => &[Source::Gyro, Source::GyroCal],
        Kind::Compass => &[Source::RotationVector],
        Kind::Light => &[
            Source::Light,
            Source::WiseRgb,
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

/// The inner screen's ambient light sensor sits under the OLED panel and sees
/// the panel's own light: subtract this leakage floor from its readings before
/// fusing them with the cover screen's back light sensor.
const FRONT_OLED_LEAKAGE_FLOOR_LUX: f32 = 60.0;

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
    active_batch_us: Option<u32>,
    active_wakeup: bool,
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
    /// The gyroscope's bias in rad/s, as the core last reported it.
    gyro_bias: [f32; 3],
    /// The magnetometer's bias in µT, as `mag_cal` last reported it, and
    /// how well the core knows it (0-3): the heading's accuracy.
    mag_bias: [f32; 3],
    mag_accuracy: u8,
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
    /// The step counter's last count since it started; `None` until its
    /// first report, which is the count it starts from.
    step_count: Option<u64>,
    /// Events not yet sent.
    fired: Vec<Signal>,
    /// Smoothing and debounce for the raw TCS3720 light channel.
    raw_light: RawLightFilter,
    /// The latest valid lux from the cover screen's back light sensor.
    last_back_lux: Option<f32>,
    /// The latest valid lux from the inner screen's under-display ambient
    /// light sensor, before the OLED leakage floor is subtracted.
    last_front_lux: Option<f32>,
    /// Candidate UIDs still to probe for the rear light sensor.
    back_light_scan: VecDeque<Uid>,
    /// The single candidate with an attributes request in flight.
    back_light_scanning: Option<Uid>,
    back_light_requested: bool,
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
        let mut state = State {
            frame: Frame::load(),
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
                            Wake::Command(c) => {
                                if let Some(ack) = state.command(c) {
                                    let _ = ack.try_send(());
                                }
                            }
                            Wake::Stop => return Ok(()),
                            _ => {}
                        }
                    }
                    continue;
                }
                Wake::Command(c) => {
                    if let Some(ack) = state.command(c) {
                        let _ = ack.try_send(());
                    }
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
            self.bus.publish(&state.props);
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
                Wake::Command(c) => {
                    if let Some(ack) = state.command(c) {
                        let _ = ack.try_send(());
                    }
                }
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
                    if let Some(ack) = state.command(c) {
                        let _ = ack.try_send(());
                    }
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
            self.bus.publish(&state.props);
        }
    }

    /// The properties, then the events since.
    fn publish(&self, state: &mut State) {
        self.bus.publish(&state.props);
        for event in state.fired.drain(..) {
            self.bus.emit(event);
        }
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
        self.bus.publish(&state.props);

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
                    if want_orient
                        && let Some(o) = state.classifier.feed(x as f32, y as f32, z as f32, now_ns)
                    {
                        state.props.orientation = o;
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
                    let (fx, fy, fz) = state.frame.vector(mx as f32, my as f32, mz as f32);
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

            self.bus.publish(&state.props);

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
        let mut gone = std::pin::pin!(core.gone());
        loop {
            let core_wake = async {
                future::or(async { Wake::Events(core.events().await) }, async {
                    let _ = gone.as_mut().await;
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
        self.bus.publish(&state.props);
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
            Command::Claim(kind, who) => {
                self.claims.entry(kind).or_default().insert(who);
                None
            }
            Command::Release(kind, who) => {
                self.claims.entry(kind).or_default().remove(&who);
                None
            }
            Command::Gone(who) => {
                for holders in self.claims.values_mut() {
                    holders.remove(&who);
                }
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
        }
    }

    /// The hub went away, and its sensors with it.
    fn lost(&mut self) {
        self.sensors.clear();
        self.back_light_scan.clear();
        self.back_light_scanning = None;
        self.back_light_requested = false;
        self.raw_light.reset();
        self.last_back_lux = None;
        self.last_front_lux = None;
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

    /// Chooses ADSP batching period (in us) and suspend-wakeup delivery for a source
    /// based on active claims: orientation-only accel batches at 250 ms (4 Hz),
    /// ambient/back light batches at 500 ms (2 Hz), motion/compass batch at 33-50 ms.
    fn ssc_policy(&self, source: Source) -> (Option<u32>, bool) {
        let has_claim = |k| self.claims.get(&k).is_some_and(|c| !c.is_empty());
        match source {
            Source::Accel => {
                if has_claim(Kind::Accel) || has_claim(Kind::Compass) {
                    (Some(33_000), false)
                } else {
                    (Some(250_000), false)
                }
            }
            Source::Gyro | Source::Mag => (Some(33_000), false),
            Source::RotationVector => (Some(50_000), false),
            Source::Light | Source::WiseRgb | Source::AmbientLightRaw | Source::BackLightStrm => {
                (Some(500_000), false)
            }
            Source::GyroCal | Source::MagCal => (None, false),
            Source::Proximity => (None, true),
            _ => (None, true),
        }
    }

    /// Starts the claimed sensors that are ready and stops the rest.
    async fn sync(&mut self, hub: Hubs<'_>) {
        for source in Source::ALL {
            let claimed = Kind::ALL.into_iter().any(|kind| {
                self.sources(kind).contains(&source)
                    && self.claims.get(&kind).is_some_and(|c| !c.is_empty())
            });
            // The stand-in runs only once the hub has said it has no
            // ambient_light, so it never starts for a moment on a phone
            // that has one.
            let stand_in = source == Source::WiseRgb
                && !self
                    .sensors
                    .get(&Source::Light)
                    .is_some_and(|s| s.looked_up && !s.available);
            let blocked = self.light_blocked(source);
            let (batch_period_us, wakeup) = self.ssc_policy(source);
            let sensor = self.sensors.entry(source).or_default();
            if !sensor.known() {
                continue;
            }
            let want = !self.suspended && claimed && !stand_in && !blocked && sensor.ready();
            let reconfig = want
                && sensor.on
                && matches!(hub, Hubs::Ssc(_))
                && (sensor.active_batch_us != batch_period_us || sensor.active_wakeup != wakeup);
            if want == sensor.on && !reconfig {
                continue;
            }
            let done = match (hub, sensor.uid, sensor.usf.as_mut()) {
                (Hubs::Ssc(core), Some(uid), _) => if want {
                    core.enable_with_opts(
                        uid,
                        EnableOpts {
                            rate: sensor.rate(),
                            batch_period_us,
                            wakeup,
                        },
                    )
                    .await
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
                Ok(()) => {
                    sensor.on = want;
                    if want {
                        sensor.active_batch_us = batch_period_us;
                        sensor.active_wakeup = wakeup;
                    } else {
                        sensor.active_batch_us = None;
                        sensor.active_wakeup = false;
                    }
                }
                Err(e) => {
                    let verb = if want { "starting" } else { "stopping" };
                    eprintln!("steinerd: {verb} {}: {e}", source.data_type());
                    // A failed stop still leaves no one listening.
                    sensor.on = false;
                    sensor.active_batch_us = None;
                    sensor.active_wakeup = false;
                }
            }
            // Nothing reads a stopped sensor: the next claim starts without
            // the last one's reading.
            match source {
                Source::Proximity if !sensor.on => self.props.near = false,
                Source::BackLightStrm if !sensor.on => {
                    self.last_back_lux = None;
                    self.props.light = -1.0;
                    self.raw_light.reset();
                }
                Source::AmbientLightRaw if !sensor.on => {
                    self.last_front_lux = None;
                    self.props.light = -1.0;
                    self.raw_light.reset();
                }
                Source::Light | Source::WiseRgb if !sensor.on => self.props.light = -1.0,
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
            (true, None) => self.fusion = Some(Fusion::new()),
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
                    && !self.sensors.get(&Source::BackLightStrm).is_some_and(|s| s.uid.is_some())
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
            (Source::Light, msg::MEASUREMENT) => {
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
                let Some(lux) = self.feed_fused_light(ssc_ns(e.timestamp)) else {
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
                let Some(lux) = self.feed_fused_light(ssc_ns(e.timestamp)) else {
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

    /// Turns one reading, taken at `ns`, into the properties.
    fn reading(&mut self, reading: Reading, ns: u64) {
        match reading {
            Reading::Accel([x, y, z]) => {
                let (x, y, z) = self.frame.vector(x, y, z);
                if let Some(o) = self.classifier.feed(x, y, z, ns) {
                    self.props.orientation = o;
                }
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
                let [bx, by, bz] = self.mag_bias;
                let (x, y, z) = self.frame.vector(x - bx, y - by, z - bz);
                if self.fusion.is_some() {
                    self.fuse(ns, None, None, Some([x, y, z]));
                }
            }
            Reading::MagBias(bias, accuracy) => {
                self.mag_bias = bias;
                self.mag_accuracy = accuracy;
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

    /// Records the larger of the two screen light sensors' latest readings
    /// (the front one net of its OLED leakage floor) and feeds it to the shared
    /// smoothing filter. Returns the filtered value to publish, if any.
    fn feed_fused_light(&mut self, ns: u64) -> Option<f32> {
        let last_front_effective = self
            .last_front_lux
            .map(|lux| (lux - FRONT_OLED_LEAKAGE_FLOOR_LUX).max(0.0));
        let fused_lux = match (self.last_back_lux, last_front_effective) {
            (Some(b), Some(f)) => b.max(f),
            (Some(b), None) => b,
            (None, Some(f)) => f,
            (None, None) => return None,
        };
        self.raw_light.feed_lux(fused_lux, ns)
    }

    /// Whether the phone has each sensor, from its first source, or for
    /// light from its stand-in.
    fn refresh_has(&mut self) {
        let available = |source| self.sensors.get(&source).is_some_and(|s| s.available);
        let has = |kind| {
            available(sources(kind)[0])
                || (kind == Kind::Light
                    && (available(Source::WiseRgb)
                        || available(Source::AmbientLightRaw)
                        || available(Source::BackLightStrm)))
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

    /// Whether the raw TCS3720 light sensor should stand in for ambient_light:
    /// it is available and ambient_light is missing or Xiaomi's broken one.
    fn prefer_raw_light(&self) -> bool {
        if !self
            .sensors
            .get(&Source::AmbientLightRaw)
            .is_some_and(|s| s.available)
        {
            return false;
        }
        let Some(light) = self.sensors.get(&Source::Light) else {
            return false;
        };
        if light.looked_up && !light.available {
            return true;
        }
        let attr_str = |id| light.attrs.as_ref().and_then(|a| a.str(id)).unwrap_or("");
        let vendor = attr_str(attr::VENDOR).to_ascii_lowercase();
        vendor.contains("xiaomi") && attr_str(attr::NAME).contains("TCS3720")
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

    /// With a back light, the raw sensor runs beside it as the inner screen's
    /// front light; without one, raw stands in for Xiaomi's broken
    /// ambient_light; otherwise only Light runs.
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

    /// Requests attributes for one queued candidate, keeping at most one in flight.
    async fn scan_next_back_light(&mut self, core: &Core) {
        self.back_light_scanning = self.back_light_scan.pop_front();
        if let Some(uid) = self.back_light_scanning
            && let Err(e) = core.request_attributes(uid).await
        {
            eprintln!("steinerd: back light candidate attributes: {e}");
            self.back_light_scanning = None;
        }
    }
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

/// Converts the rear TCS3720's raw channels, `floats[4..8]` as [C, R, G, B],
/// to lux with the vendor's `tcs3720_fb_get_lux` formula. `None` for an
/// invalid frame.
fn back_tcs3720_crgb_to_lux(c: f32, r: f32, g: f32, b: f32) -> Option<f32> {
    if !c.is_finite() || !r.is_finite() || !g.is_finite() || !b.is_finite() || c < 0.0 {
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
    Some(lux.max(0.0))
}

/// The cover screen's back light reading: `floats[4..8]` as [C, R, G, B] with
/// the TCS3720 formula, or the Clear channel at index 4 at a quarter.
fn back_light_lux(values: &[f32]) -> Option<f32> {
    if let Some(&[c, r, g, b]) = values.get(4..8) {
        return back_tcs3720_crgb_to_lux(c, r, g, b);
    }
    let clear = *values.get(4)?;
    let lux = clear * 0.25;
    (lux.is_finite() && lux >= 0.0).then_some(lux)
}

/// The inner screen's under-display ambient light reading: with at least eight
/// values the four colour channels at `floats[4..8]` use the same TCS3720
/// formula as the back sensor; otherwise Clear (index 0) at a quarter. It
/// still carries the OLED's own leakage, subtracted at fusion.
fn front_light_lux(values: &[f32]) -> Option<f32> {
    if values.len() >= 8
        && let Some(&[c, r, g, b]) = values.get(4..8)
        && let Some(lux) = back_tcs3720_crgb_to_lux(c, r, g, b)
    {
        return Some(lux);
    }
    let clear = *values.first()?;
    let lux = clear * 0.25;
    (lux.is_finite() && lux >= 0.0).then_some(lux)
}

/// Smooths a TCS3720 light reading and publishes only on a noticeable change
/// after a cooldown, so 5-10 Hz noise does not flicker the backlight.
///
/// Filtering is asymmetric: brightening stays quick (0.35 blend, 0.8 s
/// cooldown, 0.20 hysteresis), while dimming is slow (0.12 blend) and must
/// hold for 4 s at a 0.35 hysteresis before anything is published. The rear
/// light sensor is on the cover screen, where a hand can briefly cover it.
#[derive(Default)]
struct RawLightFilter {
    smoothed: Option<f32>,
    published: f32,
    published_at: u64,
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
            self.smoothed = Some(lux);
            self.published = lux;
            self.published_at = ns;
            self.dim_pending_since = None;
            return Some(lux);
        };

        // Upward: brightening stays responsive, and any reading at or above
        // the published value abandons a pending dim at once.
        if lux >= self.published {
            self.dim_pending_since = None;
            let alpha_up = 0.35;
            let cooldown_up = 800_000_000;
            let delta_up = 0.20;
            let smoothed = prev * (1.0 - alpha_up) + lux * alpha_up;
            self.smoothed = Some(smoothed);
            let delta = ((smoothed + 1.0).ln() - (self.published + 1.0).ln()).abs();
            if smoothed >= self.published
                && delta >= delta_up
                && ns.saturating_sub(self.published_at) >= cooldown_up
            {
                self.published = smoothed;
                self.published_at = ns;
                return Some(smoothed);
            }
            return None;
        }

        // Downward: slow smoothing, a raised hysteresis and a long hold so
        // a hand over the cover-screen light sensor cannot dim the screen.
        let alpha_down = 0.12;
        let delta_down = 0.35;
        let dim_hold = 4_000_000_000;
        let dim_gap = 2_500_000_000;
        let smoothed = prev * (1.0 - alpha_down) + lux * alpha_down;
        self.smoothed = Some(smoothed);
        let delta = ((smoothed + 1.0).ln() - (self.published + 1.0).ln()).abs();
        if smoothed < self.published && delta >= delta_down {
            let pending = *self.dim_pending_since.get_or_insert(ns);
            if ns.saturating_sub(pending) >= dim_hold
                && ns.saturating_sub(self.published_at) >= dim_gap
            {
                // One downward publish drops at most 35 % of what was
                // published: a real dark room fades down in gentle steps.
                let published = smoothed.max(self.published * 0.65);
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
        assert!(
            state
                .command(Command::Claim(Kind::Orientation, ":1.1".into()))
                .is_none()
        );

        let (tx, _rx) = async_channel::bounded(1);
        assert!(state.command(Command::Suspend(tx)).is_some());
        assert!(state.suspended);

        assert!(state.command(Command::Resume).is_none());
        assert!(!state.suspended);
    }

    #[test]
    fn raw_light_filter_smooths_and_debounces() {
        use super::RawLightFilter;

        const S: u64 = 1_000_000_000;
        let mut f = RawLightFilter::default();
        // Invalid frames are ignored, even before the first valid one.
        assert_eq!(f.feed(-1.0, 0), None);
        assert_eq!(f.feed(f32::NAN, 0), None);
        assert_eq!(f.feed(f32::INFINITY, 0), None);
        // First valid sample publishes immediately (lux = clear * 0.25).
        assert_eq!(f.feed(800.0, S), Some(200.0));
        // Small indoor jitter does not publish even after the cooldown.
        for (i, clear) in [780.0, 820.0, 790.0, 810.0, 800.0].into_iter().enumerate() {
            assert_eq!(f.feed(clear, S + (i as u64 + 1) * S), None);
        }

        // Brightening: past the 0.5 s cooldown a large change publishes.
        let mut bright = RawLightFilter::default();
        assert_eq!(bright.feed(800.0, 0), Some(200.0));
        assert_eq!(bright.feed(8000.0, 800_000_000 - 1), None); // cooldown not over
        let published = bright
            .feed(8000.0, 800_000_000)
            .expect("brightens after 0.8 s");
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
        // feed(clear) is feed_lux(clear * 0.25).
        let mut clear = RawLightFilter::default();
        let mut lux = RawLightFilter::default();
        assert_eq!(clear.feed(800.0, 0), lux.feed_lux(200.0, 0));
        // EMA is 0.65 * prev + 0.35 * lux; brightness needs the 0.8 s cooldown.
        let mut ema = RawLightFilter::default();
        assert_eq!(ema.feed_lux(100.0, 0), Some(100.0));
        let smoothed = ema.feed_lux(1000.0, 800_000_000).unwrap();
        assert!((smoothed - 415.0).abs() < 0.01, "{smoothed}");
        let mut early = RawLightFilter::default();
        assert_eq!(early.feed_lux(100.0, 0), Some(100.0));
        assert_eq!(early.feed_lux(1000.0, 800_000_000 - 1), None);
    }

    #[test]
    fn back_light_short_occlusion_does_not_dim() {
        use super::RawLightFilter;

        const MS: u64 = 1_000_000;
        let mut f = RawLightFilter::default();
        assert_eq!(f.feed_lux(100.0, 0), Some(100.0));

        // A hand covers the cover-screen light sensor: 0 lux for 2.5 s.
        for i in 1..=25 {
            assert_eq!(f.feed_lux(0.0, i * 100 * MS), None, "dimmed at {i}");
        }
        assert!(f.dim_pending_since.is_some());
        // The hand leaves before the 4 s hold: the light returns and no dim
        // is published.
        for i in 26..=50 {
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

        // The room stays dark at 0 lux for 20 s.
        let mut published = Vec::new();
        for i in 1..=200 {
            if let Some(lux) = f.feed_lux(0.0, i * 100 * MS) {
                published.push((i * 100, lux));
            }
        }
        assert_eq!(published.len(), 4, "{published:?}");

        // The first drop waits out the full 4 s hold (after the smoothing
        // lead-in), and is a soft 35 % cut rather than a jump to zero.
        let (first_at, first) = published[0];
        assert!(first_at >= 4_000, "{first_at} ms");
        assert!((first - 65.0).abs() < 0.01, "{first}");

        // Each further step is another gentle cut, not a sudden drop.
        let mut last = 100.0_f32;
        for &(_, lux) in &published {
            assert!(lux >= last * 0.65 - 0.01, "{lux} from {last}");
            assert!(lux < last, "{lux} from {last}");
            last = lux;
        }
        assert!(last > 10.0, "{last}");
    }

    #[test]
    fn back_light_sudden_brightening_is_prompt() {
        use super::RawLightFilter;

        const MS: u64 = 1_000_000;
        let mut f = RawLightFilter::default();
        assert_eq!(f.feed_lux(10.0, 0), Some(10.0));
        assert_eq!(f.feed_lux(10.0, 1_000 * MS), None);

        // From a dark room to bright light: the first bright sample already
        // publishes, with the 0.35 upward blend.
        let bright_at = 2_000 * MS;
        let first = f.feed_lux(1000.0, bright_at).expect("brightens at once");
        assert!((first - 356.5).abs() < 0.01, "{first}");

        // It reaches near the new level within a second.
        let mut last = first;
        let mut i = 1;
        while last < 900.0 && i <= 20 {
            if let Some(next) = f.feed_lux(1000.0, bright_at + i * 50 * MS) {
                last = next;
            }
            i += 1;
        }
        assert!(last > 900.0, "{last}");
        assert!(i * 50 < 1_000, "{} ms", i * 50);
    }

    #[test]
    fn back_tcs3720_crgb_to_lux_matches_the_vendor_formula() {
        use super::back_tcs3720_crgb_to_lux;

        // An indoor reading takes the low-infrared curve: about 17.9 lux.
        let indoor = back_tcs3720_crgb_to_lux(694.25, 333.0, 232.25, 139.0).unwrap();
        assert!((indoor - 17.9).abs() < 0.05, "{indoor}");

        // Strong infrared light takes the high-infrared curve.
        let strong = back_tcs3720_crgb_to_lux(1000.0, 100.0, 100.0, 100.0).unwrap();
        assert!((strong - 29.55).abs() < 0.05, "{strong}");
        // A non-positive low-infrared estimate also takes the high-infrared
        // curve.
        let hi_ir = back_tcs3720_crgb_to_lux(300.0, 400.0, 0.0, 0.0).unwrap();
        assert!((hi_ir - 0.0243).abs() < 0.001, "{hi_ir}");
        // A negative lux is clamped to zero.
        assert_eq!(back_tcs3720_crgb_to_lux(0.0, 100.0, 0.0, 0.0), Some(0.0));

        // Invalid frames are ignored.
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
    fn prefer_raw_light_only_for_xiaomi_tcs3720_or_missing_light() {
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
        // Raw unavailable -> false.
        assert!(!state.prefer_raw_light());
        state
            .sensors
            .get_mut(&Source::AmbientLightRaw)
            .unwrap()
            .available = true;
        // No ambient_light entry yet -> false.
        assert!(!state.prefer_raw_light());
        // Looked up and unavailable -> true.
        state.sensors.insert(
            Source::Light,
            Sensor {
                looked_up: true,
                available: false,
                ..Sensor::default()
            },
        );
        assert!(state.prefer_raw_light());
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
    }

    #[test]
    fn back_light_priority_scan_reset_and_index_four() {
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
        // Raw fallback first.
        assert!(state.light_blocked(Source::Light));
        assert!(!state.light_blocked(Source::AmbientLightRaw));
        // Back light available and the raw front light available: both run.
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
        // Without the front light only the back light runs.
        state.sensors.get_mut(&Source::AmbientLightRaw).unwrap().available = false;
        assert!(state.light_blocked(Source::AmbientLightRaw));
        state.sensors.get_mut(&Source::AmbientLightRaw).unwrap().available = true;
        // Unavailable back light falls back to raw again.
        state.sensors.get_mut(&Source::BackLightStrm).unwrap().available = false;
        assert!(state.light_blocked(Source::BackLightStrm));
        assert!(!state.light_blocked(Source::AmbientLightRaw));

        // Index 4 (Clear) feeds the shared smoother; index 0 is another channel.
        let mut sample = vec![9999.0f32; 16];
        sample[4] = 800.0;
        let lux = sample
            .get(4)
            .copied()
            .and_then(|c| state.raw_light.feed(c, 0));
        assert_eq!(lux, Some(200.0));
        sample[4] = -1.0;
        assert_eq!(
            sample.get(4).copied().and_then(|c| state.raw_light.feed(c, 1)),
            None
        );

        // lost() clears the scan state and discovered sensors.
        state.back_light_scan.push_back(Uid { low: 9, high: 0 });
        state.back_light_scanning = Some(Uid { low: 9, high: 0 });
        state.back_light_requested = true;
        state.last_back_lux = Some(1.0);
        state.last_front_lux = Some(2.0);
        state.lost();
        assert!(state.back_light_scan.is_empty());
        assert_eq!(state.back_light_scanning, None);
        assert!(!state.back_light_requested);
        assert_eq!(state.last_back_lux, None);
        assert_eq!(state.last_front_lux, None);
        assert!(state.sensors.is_empty());
    }

    #[test]
    fn front_light_brightens_when_back_is_covered() {
        use super::{FRONT_OLED_LEAKAGE_FLOOR_LUX, State};

        const MS: u64 = 1_000_000;
        let mut state = State::default();
        // Cover screen covered (back 0) in a dark room: the inner screen only
        // sees its own OLED leakage, at the floor, so nothing brightens.
        state.last_back_lux = Some(0.0);
        state.last_front_lux = Some(FRONT_OLED_LEAKAGE_FLOOR_LUX);
        assert_eq!(state.feed_fused_light(0), Some(0.0));

        // A torch on the inner screen reads 500 lux: 440 after the floor, and
        // the fused value brightens at once.
        state.last_front_lux = Some(500.0);
        let bright_at = 1_000 * MS;
        let first = state
            .feed_fused_light(bright_at)
            .expect("brightens at once");
        assert!((first - 154.0).abs() < 0.01, "{first}");

        // Reaches near the new level well within a second.
        let mut last = first;
        let mut i = 1;
        while last < 400.0 && i <= 20 {
            if let Some(next) = state.feed_fused_light(bright_at + i * 50 * MS) {
                last = next;
            }
            i += 1;
        }
        assert!(last > 400.0, "{last}");
        assert!(i * 50 < 1_000, "{} ms", i * 50);
    }

    #[test]
    fn front_oled_leakage_floor_does_not_self_brighten() {
        use super::State;

        const MS: u64 = 1_000_000;
        let mut state = State::default();
        state.last_back_lux = Some(0.0);
        // A dark room: the inner screen's OLED leakage reads 45 lux, below
        // the 60 lux floor, so the fused value stays 0 and never brightens.
        state.last_front_lux = Some(45.0);
        assert_eq!(state.feed_fused_light(0), Some(0.0));
        for i in 1..=100 {
            assert_eq!(state.feed_fused_light(i * 100 * MS), None, "at {i}");
            assert_eq!(state.raw_light.published, 0.0);
        }

        // At the floor exactly the effective front light is still zero.
        let mut floor = State::default();
        floor.last_front_lux = Some(60.0);
        assert_eq!(floor.feed_fused_light(0), Some(0.0));
    }

    #[test]
    fn front_light_lux_uses_crgb_or_clear() {
        use super::front_light_lux;

        // Eight or more floats: the four CRGB channels use the same TCS3720
        // formula as the back light sensor (indoor: about 17.9 lux).
        let mut values = vec![0.0f32; 8];
        values[4..8].copy_from_slice(&[694.25, 333.0, 232.25, 139.0]);
        assert!((front_light_lux(&values).unwrap() - 17.9).abs() < 0.05);
        // Shorter frames: Clear (first) at a quarter.
        assert_eq!(front_light_lux(&[800.0]), Some(200.0));
        assert_eq!(front_light_lux(&[]), None);
        assert_eq!(front_light_lux(&[f32::NAN]), None);
        // A formula that cannot be used falls back to Clear.
        let mut bad = vec![0.0f32; 8];
        bad[0] = 800.0;
        bad[4] = -1.0;
        assert_eq!(front_light_lux(&bad), Some(200.0));
    }
}
