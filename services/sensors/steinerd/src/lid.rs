//! Bixi clamshell lid bridge: ADSP `hinge_angle` (or `flip_status`) -> uinput `SW_LID`.
//!
//! The MIX Flip 2 has no AP GPIO or stock `SW_LID` input for its hinge. The
//! ADSP Sensor Core fuses the IMUs and soft hall into `hinge_angle` (0 deg
//! closed, ~179 deg open). This task reads that sensor and publishes the
//! asymmetric hysteresis measured on the stock hardware: close at <= 5 deg,
//! open at >= 90 deg.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::future;

use crate::pb::{self, Value};
use crate::ssc::{self, Core, msg};

const CLOSE_ANGLE: f32 = 5.0;
const OPEN_ANGLE: f32 = 90.0;
const UINPUT_DEV: &str = "/dev/uinput";

const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_SWBIT: libc::c_ulong = 0x4004_556d;

const EV_SW: u16 = 0x05;
const SW_LID: u16 = 0x00;
const SYN_REPORT: u16 = 0;
const BUS_VIRTUAL: u16 = 0x06;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputEvent {
    time: libc::timeval,
    kind: u16,
    code: u16,
    value: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LidSensor {
    HingeAngle,
    FlipStatus,
}

impl LidSensor {
    fn name(self) -> &'static str {
        match self {
            Self::HingeAngle => "hinge_angle",
            Self::FlipStatus => "flip_status",
        }
    }

    fn angle_index(self) -> usize {
        match self {
            Self::HingeAngle => 0,
            // flip_status packs [status, angle, ...]
            Self::FlipStatus => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LidState {
    Open,
    Closed,
}

#[derive(Debug, Default)]
struct LidFilter {
    state: Option<LidState>,
}

impl LidFilter {
    /// Applies the measured 5 deg / 90 deg hysteresis. Returns `Some` only
    /// when the logical lid state changes.
    fn update(&mut self, angle: f32) -> Option<LidState> {
        if !angle.is_finite() {
            return None;
        }
        let next = match self.state {
            None if angle <= CLOSE_ANGLE => LidState::Closed,
            None => LidState::Open,
            Some(LidState::Closed) if angle >= OPEN_ANGLE => LidState::Open,
            Some(LidState::Closed) => LidState::Closed,
            Some(LidState::Open) if angle <= CLOSE_ANGLE => LidState::Closed,
            Some(LidState::Open) => LidState::Open,
        };
        let changed = self.state != Some(next);
        self.state = Some(next);
        changed.then_some(next)
    }
}

fn open_uinput() -> io::Result<File> {
    let _ = ensure_uinput_node();
    let open = || {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(UINPUT_DEV)
    };
    match open() {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let _ = Command::new("modprobe").arg("uinput").status();
            std::thread::sleep(Duration::from_millis(200));
            open()
        }
        Err(error) => Err(error),
    }
}

/// devtmpfs/udev can miss the uinput node when the module is loaded late;
/// create it from the kernel's misc device numbers if needed.
fn ensure_uinput_node() -> io::Result<()> {
    if Path::new(UINPUT_DEV).exists() {
        return Ok(());
    }
    let dev = std::fs::read_to_string("/sys/class/misc/uinput/dev")?;
    let (major, minor) = dev
        .trim()
        .split_once(':')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad uinput dev"))?;
    let major: u32 = major
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad uinput major"))?;
    let minor: u32 = minor
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad uinput minor"))?;
    let path = CString::new(UINPUT_DEV)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad path"))?;
    // SAFETY: path is a valid NUL-terminated string.
    let r = unsafe {
        libc::mknod(
            path.as_ptr(),
            libc::S_IFCHR | 0o600,
            libc::makedev(major, minor),
        )
    };
    if r < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    eprintln!("steinerd: created /dev/uinput {major}:{minor}");
    Ok(())
}

fn ioctl(fd: libc::c_int, request: libc::c_ulong, arg: libc::c_ulong) -> io::Result<()> {
    // SAFETY: the request and argument are the documented uinput ioctls.
    let r = unsafe { libc::ioctl(fd, request, arg) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn create_uinput() -> io::Result<File> {
    let file = open_uinput()?;
    let fd = file.as_raw_fd();
    ioctl(fd, UI_SET_EVBIT, EV_SW.into())?;
    ioctl(fd, UI_SET_SWBIT, SW_LID.into())?;
    let mut setup = UinputSetup {
        id: InputId {
            bustype: BUS_VIRTUAL,
            vendor: 0x0001,
            product: 0x0001,
            version: 1,
        },
        name: [0; 80],
        ff_effects_max: 0,
    };
    let name = b"bixi hinge lid";
    setup.name[..name.len()].copy_from_slice(name);
    ioctl(fd, UI_DEV_SETUP, (&raw const setup) as libc::c_ulong)?;
    ioctl(fd, UI_DEV_CREATE, 0)?;
    Ok(file)
}

fn write_event(file: &File, kind: u16, code: u16, value: i32) -> io::Result<()> {
    let event = InputEvent {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        kind,
        code,
        value,
    };
    // SAFETY: event is a plain old data struct of the expected size.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&raw const event) as *const u8,
            std::mem::size_of::<InputEvent>(),
        )
    };
    let n = unsafe { libc::write(file.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else if n as usize != bytes.len() {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short uinput write",
        ))
    } else {
        Ok(())
    }
}

fn emit_lid(file: &File, closed: bool) -> io::Result<()> {
    write_event(file, EV_SW, SW_LID, i32::from(closed))?;
    write_event(file, 0x00, SYN_REPORT, 0)
}

fn parse_angle(event: &ssc::Event, sensor: LidSensor) -> Option<f32> {
    if event.msg_id != msg::MEASUREMENT {
        return None;
    }
    let value = pb::field(&event.payload, 1)?;
    let floats = match value {
        Value::Bytes(bytes) => Value::Bytes(bytes).floats(),
        other => other.floats(),
    };
    floats.get(sensor.angle_index()).copied()
}

fn diagnose() {
    eprintln!("steinerd: lid diag: start");
    for path in [
        "/run/hexagonrpcd/odm/sensors/config/sns_oem_hinge_angle.json",
        "/run/hexagonrpcd/odm/sensors/config/sns_flip_status.json",
        "/run/hexagonrpcd/sensors/config/sns_oem_hinge_angle.json",
        "/run/hexagonrpcd/sensors/config/sns_flip_status.json",
        "/run/hexagonrpcd/sensors/registry/registry",
    ] {
        eprintln!(
            "steinerd: lid diag: path {path} exists={}",
            Path::new(path).exists()
        );
    }
    for dir in [
        "/run/hexagonrpcd",
        "/run/hexagonrpcd/odm/sensors/config",
        "/run/hexagonrpcd/sensors/config",
    ] {
        match std::fs::read_dir(dir) {
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                eprintln!("steinerd: lid diag: dir {dir} entries={names:?}");
            }
            Err(e) => eprintln!("steinerd: lid diag: dir {dir} error={e}"),
        }
    }
    match Command::new("/usr/bin/steinerctl").arg("list").output() {
        Ok(output) => {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                eprintln!("steinerd: lid diag: steinerctl {line}");
            }
            for line in String::from_utf8_lossy(&output.stderr).lines() {
                eprintln!("steinerd: lid diag: steinerctl stderr {line}");
            }
            eprintln!("steinerd: lid diag: steinerctl status={}", output.status);
        }
        Err(e) => eprintln!("steinerd: lid diag: steinerctl spawn failed: {e}"),
    }
    eprintln!("steinerd: lid diag: end");
}

async fn bridge(
    file: &File,
    filter: &mut LidFilter,
    last_diag: &mut Option<Instant>,
) -> Result<(), String> {
    let core = Core::connect(Duration::from_secs(5))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let mut sensor = LidSensor::HingeAngle;
    let mut uids = core
        .suids("hinge_angle")
        .await
        .map_err(|e| format!("lookup hinge_angle: {e}"))?;
    if uids.is_empty() {
        match core.suids("flip_status").await {
            Ok(flip) if !flip.is_empty() => {
                sensor = LidSensor::FlipStatus;
                uids = flip;
            }
            Ok(_) => {
                if last_diag
                    .as_ref()
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
                {
                    diagnose();
                    *last_diag = Some(Instant::now());
                }
                return Err("no hinge_angle or flip_status sensor".into());
            }
            Err(e) => {
                if last_diag
                    .as_ref()
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
                {
                    diagnose();
                    *last_diag = Some(Instant::now());
                }
                return Err(format!(
                    "lookup hinge_angle: no sensor; lookup flip_status: {e}"
                ));
            }
        }
    }
    let uid = uids[0];
    core.enable(uid, None)
        .await
        .map_err(|e| format!("enable {}: {e}", sensor.name()))?;
    eprintln!("steinerd: lid bridge enabled {} uid={uid}", sensor.name());
    loop {
        let batch = future::or(async { Some(core.events().await) }, async {
            Timer::after(Duration::from_secs(5)).await;
            None
        })
        .await;
        let events = match batch {
            Some(Ok(events)) => events,
            Some(Err(e)) => return Err(format!("events: {e}")),
            None => continue,
        };
        for event in events {
            if event.uid != uid {
                continue;
            }
            let Some(angle) = parse_angle(&event, sensor) else {
                continue;
            };
            if let Some(state) = filter.update(angle) {
                let closed = state == LidState::Closed;
                emit_lid(file, closed).map_err(|e| format!("uinput: {e}"))?;
                eprintln!(
                    "steinerd: lid {} angle={angle:.1}",
                    if closed { "closed" } else { "open" }
                );
            }
        }
    }
}

/// Starts the lid bridge on its own thread. It never returns while steinerd
/// runs; a missing ADSP or uinput is retried.
pub fn spawn() {
    let _ = std::thread::Builder::new()
        .name("steiner-lid".to_owned())
        .spawn(|| {
            async_io::block_on(async {
                let file = loop {
                    match create_uinput() {
                        Ok(file) => break file,
                        Err(e) => {
                            eprintln!("steinerd: lid uinput unavailable: {e}");
                            Timer::after(Duration::from_secs(5)).await;
                        }
                    }
                };
                if let Err(e) = emit_lid(&file, false) {
                    eprintln!("steinerd: lid initial uinput event: {e}");
                }
                eprintln!("steinerd: lid uinput ready");
                let mut filter = LidFilter::default();
                let mut last_diag = None;
                loop {
                    if let Err(e) = bridge(&file, &mut filter, &mut last_diag).await {
                        eprintln!("steinerd: lid bridge: {e}");
                    }
                    Timer::after(Duration::from_secs(2)).await;
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_closes_at_five_and_opens_at_ninety() {
        let mut filter = LidFilter::default();
        assert_eq!(filter.update(179.0), Some(LidState::Open));
        assert_eq!(filter.update(50.0), None);
        assert_eq!(filter.update(5.0), Some(LidState::Closed));
        assert_eq!(filter.update(89.0), None);
        assert_eq!(filter.update(90.0), Some(LidState::Open));
        assert_eq!(filter.update(179.0), None);
    }

    #[test]
    fn startup_closed_is_reported() {
        let mut filter = LidFilter::default();
        assert_eq!(filter.update(0.0), Some(LidState::Closed));
        assert_eq!(filter.update(30.0), None);
        assert_eq!(filter.update(90.0), Some(LidState::Open));
    }
}
