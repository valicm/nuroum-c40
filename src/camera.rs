//! High-level C40 settings shared by the CLI and the desktop app.
//!
//! Each setting is either a vendor HID get/set pair or a standard UVC control.
//! Values are plain `u32`s; settings with `choices` map names to those values.

use crate::protocol::{DST_AUDIO, DST_VIDEO, Frame, cmd};
use crate::firmware::{self, DeviceVersion};
use crate::hid::{self, Hid};
use crate::v4l2::{self, Device};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const VID: &str = "0627";
pub const PID: &str = "a6bf";
pub const HID_TIMEOUT: Duration = Duration::from_millis(1500);

pub const ON_OFF: &[(&str, u32)] = &[("off", 0), ("on", 1)];
pub const LEVELS: &[(&str, u32)] = &[("mild", 1), ("medium", 2), ("severe", 3)];
pub const POWER_LINE: &[(&str, u32)] = &[("50hz", 1), ("60hz", 2)];
pub const EXPOSURE_MODES: &[(&str, u32)] = &[("auto", 0), ("shutter-priority", 2)];
/// Camera mode choices; the value indexes [`MODE_WIRE`].
pub const MODES: &[(&str, u32)] = &[("panorama", 0), ("framing", 1), ("tracking", 2)];
/// (videoMode, trackMode) sent for each [`MODES`] entry.
const MODE_WIRE: &[(u32, u32)] = &[(0, 5), (1, 0), (1, 1)];

pub mod uvc {
    pub const BRIGHTNESS: u32 = 0x0098_0900;
    pub const CONTRAST: u32 = 0x0098_0901;
    pub const SATURATION: u32 = 0x0098_0902;
    pub const HUE: u32 = 0x0098_0903;
    pub const EXPOSURE_AUTO: u32 = 0x009a_0901;
    pub const EXPOSURE: u32 = 0x009a_0902;
    pub const ZOOM: u32 = 0x009a_090d;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Backend {
    /// Vendor HID get/set pair. `width` = payload bytes for set (1 or 4).
    Hid { get: u16, set: u16, dst: u16, width: u8 },
    /// Camera mode = videoMode + trackMode pair.
    Mode,
    /// Standard UVC control exposed by uvcvideo.
    Uvc { id: u32 },
}

#[derive(Debug)]
pub struct Setting {
    pub name: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub backend: Backend,
    /// Named values; empty = free integer.
    pub choices: &'static [(&'static str, u32)],
}

const fn hid(get: u16, set: u16, dst: u16, width: u8) -> Backend {
    Backend::Hid { get, set, dst, width }
}

pub const SETTINGS: &[Setting] = &[
    Setting { name: "mode", label: "Camera mode", help: "panorama | framing (auto-framing) | tracking (speaker tracking, undocumented)", backend: Backend::Mode, choices: MODES },
    Setting { name: "power-line", label: "Anti-flicker", help: "mains frequency; 50 Hz caps the frame rate at 25/50 fps", backend: hid(cmd::GET_POWER_LINE, cmd::SET_POWER_LINE, DST_VIDEO, 1), choices: POWER_LINE },
    Setting { name: "hdr", label: "HDR", help: "wide dynamic range (not at 60 fps). Toggling it with no stream running froze firmware V1.0.0.0 until replug", backend: hid(cmd::GET_WDR, cmd::SET_WDR, DST_VIDEO, 4), choices: ON_OFF },
    Setting { name: "mirror", label: "Mirror", help: "horizontal flip of the video", backend: hid(cmd::GET_MIRROR, cmd::SET_MIRROR, DST_VIDEO, 4), choices: ON_OFF },
    Setting { name: "flip", label: "Flip vertically", help: "upside-down mounting (undocumented)", backend: hid(cmd::GET_FLIP, cmd::SET_FLIP, DST_VIDEO, 4), choices: ON_OFF },
    Setting { name: "osd-mirror", label: "Mirror on-screen display", help: "mirror the camera's OSD overlay", backend: hid(cmd::GET_OSD_MIRROR, cmd::SET_OSD_MIRROR, DST_VIDEO, 4), choices: ON_OFF },
    Setting { name: "fps60", label: "60 fps switch", help: "undocumented; only firmware V1.100+ answers; effect untested", backend: hid(cmd::GET_FRAME_RATE_SWITCH, cmd::SET_FRAME_RATE_SWITCH, DST_VIDEO, 4), choices: ON_OFF },
    Setting { name: "combo-key", label: "Button combos", help: "+/- light, -/mute prompt tone; no C40 firmware seen so far answers", backend: hid(cmd::GET_COMBO_KEY, cmd::SET_COMBO_KEY, DST_VIDEO, 4), choices: ON_OFF },
    Setting { name: "noise", label: "Noise suppression", help: "microphone noise suppression level (firmware V1.0.0.0 only)", backend: hid(cmd::GET_NOISE_SUPPRESSION, cmd::SET_NOISE_SUPPRESSION, DST_AUDIO, 1), choices: LEVELS },
    Setting { name: "reverb", label: "Reverb suppression", help: "microphone reverberation suppression level (firmware V1.0.0.0 only)", backend: hid(cmd::GET_REVERB_SUPPRESSION, cmd::SET_REVERB_SUPPRESSION, DST_AUDIO, 1), choices: LEVELS },
    Setting { name: "echo", label: "Echo cancellation", help: "echo cancellation level (firmware V1.0.0.0 only)", backend: hid(cmd::GET_ECHO_CANCELLATION, cmd::SET_ECHO_CANCELLATION, DST_AUDIO, 1), choices: LEVELS },
    Setting { name: "brightness", label: "Brightness", help: "UVC brightness (default 100)", backend: Backend::Uvc { id: uvc::BRIGHTNESS }, choices: &[] },
    Setting { name: "contrast", label: "Contrast", help: "UVC contrast (firmware V1.100+)", backend: Backend::Uvc { id: uvc::CONTRAST }, choices: &[] },
    Setting { name: "saturation", label: "Saturation", help: "UVC saturation (firmware V1.100+)", backend: Backend::Uvc { id: uvc::SATURATION }, choices: &[] },
    Setting { name: "hue", label: "Hue", help: "UVC hue (firmware V1.100+)", backend: Backend::Uvc { id: uvc::HUE }, choices: &[] },
    Setting { name: "exposure-mode", label: "Exposure", help: "UVC auto exposure mode (firmware V1.0.0.0 only)", backend: Backend::Uvc { id: uvc::EXPOSURE_AUTO }, choices: EXPOSURE_MODES },
    Setting { name: "exposure", label: "Exposure time", help: "UVC exposure time, shutter-priority only (firmware V1.0.0.0 only)", backend: Backend::Uvc { id: uvc::EXPOSURE }, choices: &[] },
    Setting { name: "zoom", label: "Zoom", help: "UVC digital zoom (firmware V1.0.0.0 only; later firmware zooms from the remote)", backend: Backend::Uvc { id: uvc::ZOOM }, choices: &[] },
];

/// Read-only queries of related products; `c40ctl status --all`
/// uses them to discover what this firmware answers.
pub const EXTRA_GETS: &[(&str, u16, u16)] = &[
    ("speaker-track-delay", cmd::GET_SPEAKER_TRACK_DELAY, DST_VIDEO),
    ("split-screen-number", cmd::GET_SPLIT_SCREEN_NUMBER, DST_VIDEO),
    ("vertical-screen", cmd::GET_VERTICAL_SCREEN_MODE, DST_VIDEO),
    ("mute-light", cmd::GET_MUTE_LIGHT, DST_AUDIO),
    ("uac-state", cmd::GET_UAC_STATE, DST_VIDEO),
    ("usb-speed-mode", cmd::GET_USB_SPEED_MODE, DST_VIDEO),
    ("privacy", cmd::GET_PRIVACY, DST_VIDEO),
    ("image-style", cmd::GET_IMAGE_STYLE, DST_VIDEO),
    ("pip-mode", cmd::GET_PIP_MODE, DST_VIDEO),
    ("watermark", cmd::GET_WATERMARK, DST_VIDEO),
    ("human-detection-blind", cmd::GET_HUMAN_DETECTION_BLIND, DST_VIDEO),
    ("tips", cmd::GET_TIPS_STATUS, DST_VIDEO),
];

/// Error text when the camera doesn't answer a vendor command (it ignores commands
/// its firmware doesn't implement).
pub const NO_REPLY: &str = "no reply";
/// Error text for a UVC control this firmware doesn't expose.
pub const NOT_SUPPORTED: &str = "not supported by this firmware";

/// Does this read/write error mean "this firmware doesn't have the setting"?
/// Which settings exist depends on the firmware version, so callers hide these
/// instead of reporting a failure.
pub fn is_unsupported(err: &str) -> bool {
    err == NO_REPLY || err == NOT_SUPPORTED
}

pub fn setting(name: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|s| s.name == name)
}

pub fn name_of(choices: &[(&str, u32)], v: u32) -> String {
    choices.iter().find(|c| c.1 == v).map(|c| c.0.to_string()).unwrap_or_else(|| v.to_string())
}

/// Parse user input ("on", "50hz", "framing", "120", ...) into a setting value.
pub fn parse_value(s: &Setting, input: &str) -> Result<u32, String> {
    let lower = input.to_ascii_lowercase();
    if let Some(c) = s.choices.iter().find(|c| c.0 == lower) {
        return Ok(c.1);
    }
    let alias = match lower.as_str() {
        "true" | "enable" | "enabled" | "1" if s.choices == ON_OFF => Some(1),
        "false" | "disable" | "disabled" | "0" if s.choices == ON_OFF => Some(0),
        "50" if s.choices == POWER_LINE => Some(1),
        "60" if s.choices == POWER_LINE => Some(2),
        _ => None,
    };
    if let Some(v) = alias {
        return Ok(v);
    }
    if (s.choices.is_empty() || s.choices == LEVELS)
        && let Ok(v) = input.parse::<u32>() {
            return Ok(v);
        }
    let opts: Vec<_> = s.choices.iter().map(|c| c.0).collect();
    Err(if opts.is_empty() {
        format!("{}: expected an integer", s.name)
    } else {
        format!("{}: expected one of {}", s.name, opts.join(" | "))
    })
}

// ---------------------------------------------------------------- discovery

fn usb_device_dir() -> Option<PathBuf> {
    fs::read_dir("/sys/bus/usb/devices").ok()?.flatten().map(|e| e.path()).find(|p| {
        let read = |f: &str| fs::read_to_string(p.join(f)).unwrap_or_default().trim().to_string();
        read("idVendor") == VID && read("idProduct") == PID
    })
}

/// The C40's capture node (video4linux index 0 on its USB device).
pub fn find_video_node() -> Option<PathBuf> {
    let mut nodes: Vec<_> = fs::read_dir("/sys/class/video4linux").ok()?.flatten().collect();
    nodes.sort_by_key(|e| e.file_name());
    nodes.into_iter().find_map(|e| {
        let usb = e.path().join("device/..");
        let read = |f: &str| fs::read_to_string(usb.join(f)).unwrap_or_default().trim().to_string();
        let index = fs::read_to_string(e.path().join("index")).unwrap_or_default();
        (read("idVendor") == VID && read("idProduct") == PID && index.trim() == "0")
            .then(|| PathBuf::from("/dev").join(e.file_name()))
    })
}

/// The C40's ALSA sound cards, as `/proc/asound/cardN` directories: every
/// `/sys/class/sound/cardN` whose device lies under a USB device with the C40's vendor
/// and product IDs. Sorted; empty if there is none (or sysfs can't be read).
pub fn find_sound_cards() -> Vec<PathBuf> {
    let read = |dir: &Path, f: &str| fs::read_to_string(dir.join(f)).unwrap_or_default().trim().to_string();
    let c40s: Vec<PathBuf> = fs::read_dir("/sys/bus/usb/devices")
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| read(p, "idVendor") == VID && read(p, "idProduct") == PID)
                .filter_map(|p| fs::canonicalize(p).ok())
                .collect()
        })
        .unwrap_or_default();
    let Ok(cards) = fs::read_dir("/sys/class/sound") else { return Vec::new() };
    let mut found: Vec<PathBuf> = cards
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let n = name.strip_prefix("card")?;
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // The card's device is a USB interface of the camera, e.g. .../3-2/3-2:1.3.
            let device = fs::canonicalize(e.path().join("device")).ok()?;
            c40s.iter().any(|usb| device.starts_with(usb)).then(|| PathBuf::from("/proc/asound").join(&name))
        })
        .collect();
    found.sort();
    found
}

#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub product: String,
    pub manufacturer: String,
    pub serial: String,
    /// bcdDevice as "major.minor", e.g. "0.10".
    pub firmware: String,
    /// USB link speed in Mbit/s.
    pub speed: String,
}

pub fn device_info() -> Option<DeviceInfo> {
    let dir = usb_device_dir()?;
    let read = |f: &str| fs::read_to_string(dir.join(f)).unwrap_or_default().trim().to_string();
    let bcd = read("bcdDevice");
    let firmware = match u16::from_str_radix(&bcd, 16) {
        Ok(v) => format!("{}.{:02x}", v >> 8, v & 0xff),
        Err(_) => bcd,
    };
    Some(DeviceInfo {
        product: read("product"),
        manufacturer: read("manufacturer"),
        serial: read("serial"),
        firmware,
        speed: read("speed"),
    })
}

/// What to do when this user may not open the camera's hidraw node. [`Camera::open`]
/// adds it to that error (and only to that one); the app shows it below the error.
/// The packages install the rule themselves, a source checkout doesn't.
pub const UDEV_HINT: &str = "The udev rule 70-nuroum-c40.rules gives access to the user logged in at the computer.\n  \
    The .deb, the .rpm and the release tarball install it: replug the camera.\n  \
    From a source checkout, install it once, then replug the camera:\n    \
    sudo cp udev/70-nuroum-c40.rules /etc/udev/rules.d/\n    \
    sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=hidraw";

// ---------------------------------------------------------------- device access

/// Min/max/step/default of a UVC control as reported by the driver.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    pub min: i64,
    pub max: i64,
    pub step: u64,
    pub default: i64,
}

/// Handles to both control paths. Either may be unavailable; errors are kept as text.
pub struct Camera {
    hid: Result<Hid, String>,
    video: Result<Device, String>,
}

impl Camera {
    pub fn open(verbose: bool) -> Self {
        let hid = match hid::find_node() {
            None => Err("C40 HID interface not found".to_string()),
            Some(p) => match Hid::open(&p) {
                Ok(mut h) => {
                    h.verbose = verbose;
                    Ok(h)
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    Err(format!("no access to {} (root-only by default).\n{UDEV_HINT}", p.display()))
                }
                Err(e) => Err(format!("open {}: {e}", p.display())),
            },
        };
        let video = match find_video_node() {
            None => Err(format!("C40 ({VID}:{PID}) video node not found")),
            Some(p) => Device::open(&p).map_err(|e| format!("open {}: {e}", p.display())),
        };
        Self { hid, video }
    }

    pub fn hid_error(&self) -> Option<&str> {
        self.hid.as_ref().err().map(String::as_str)
    }

    pub fn video_error(&self) -> Option<&str> {
        self.video.as_ref().err().map(String::as_str)
    }

    fn hid(&mut self) -> Result<&mut Hid, String> {
        self.hid.as_mut().map_err(|e| e.clone())
    }

    /// Direct access to the vendor channel (used by the firmware updater).
    pub fn hid_link(&mut self) -> Result<&mut Hid, String> {
        self.hid()
    }

    pub fn video(&self) -> Result<&Device, String> {
        self.video.as_ref().map_err(|e| e.clone())
    }

    pub fn hid_get(&mut self, cmd: u16, dst: u16) -> Result<u32, String> {
        match self.hid()?.request(&Frame::request(dst, cmd, vec![]), HID_TIMEOUT) {
            Ok(Some(f)) => f.value().ok_or_else(|| format!("unexpected payload [{}]", hid::hex(&f.payload))),
            Ok(None) => Err(NO_REPLY.into()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn hid_set(&mut self, cmd: u16, dst: u16, width: u8, value: u32) -> Result<(), String> {
        let payload = match width {
            1 => vec![value as u8],
            _ => value.to_be_bytes().to_vec(),
        };
        match self.hid()?.request(&Frame::request(dst, cmd, payload), HID_TIMEOUT) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(NO_REPLY.into()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Write a raw HID output report (report ID first), e.g. the mute-light report.
    pub fn write_report(&mut self, report: &[u8]) -> Result<(), String> {
        self.hid()?.write_report(report).map_err(|e| e.to_string())
    }

    /// Product, hardware, firmware and serial strings as the camera reports them.
    pub fn device_version(&mut self) -> Result<DeviceVersion, String> {
        match self.hid()?.request(&Frame::request(DST_AUDIO, cmd::GET_DEVICE_INFO, vec![]), HID_TIMEOUT) {
            Ok(Some(f)) => firmware::parse_device_info(&f.payload).ok_or_else(|| "short device-info reply".to_string()),
            Ok(None) => Err(NO_REPLY.into()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn reset_audio(&mut self) -> Result<(), String> {
        match self.hid()?.request(&Frame::request(DST_AUDIO, cmd::RESET_AUDIO_ALGORITHM, vec![]), HID_TIMEOUT) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(NO_REPLY.into()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn read(&mut self, s: &Setting) -> Result<u32, String> {
        match s.backend {
            Backend::Hid { get, dst, .. } => self.hid_get(get, dst),
            Backend::Mode => {
                let vm = self.hid_get(cmd::GET_VIDEO_MODE, DST_VIDEO)?;
                let tm = self.hid_get(cmd::GET_VIDEO_TRACK_MODE, DST_VIDEO)?;
                MODE_WIRE
                    .iter()
                    .position(|&w| w == (vm, tm))
                    .map(|i| i as u32)
                    .ok_or_else(|| format!("unknown mode (video={vm} track={tm})"))
            }
            Backend::Uvc { id } => {
                let _guard = hid::camera_guard().map_err(|e| e.to_string())?;
                self.video()?.get_ctrl(id).map(|v| v as u32).map_err(uvc_error)
            }
        }
    }

    pub fn write(&mut self, s: &Setting, value: u32) -> Result<(), String> {
        match s.backend {
            Backend::Hid { set, dst, width, .. } => self.hid_set(set, dst, width, value),
            Backend::Mode => {
                let &(vm, tm) = MODE_WIRE.get(value as usize).ok_or("mode: bad value")?;
                self.hid_set(cmd::SET_VIDEO_MODE, DST_VIDEO, 4, vm)?;
                self.hid_set(cmd::SET_VIDEO_TRACK_MODE, DST_VIDEO, 4, tm)
            }
            Backend::Uvc { id } => {
                let _guard = hid::camera_guard().map_err(|e| e.to_string())?;
                self.video()?.set_ctrl(id, value as i32).map_err(uvc_error)
            }
        }
    }

    /// Driver-reported range of a UVC-backed setting.
    pub fn range(&self, s: &Setting) -> Option<Range> {
        let Backend::Uvc { id } = s.backend else { return None };
        let dev = self.video.as_ref().ok()?;
        // Enumerating controls queries the camera; not during a firmware update.
        let _guard = hid::camera_guard().ok()?;
        dev.controls().into_iter().find(|c| c.id == id).map(|c| Range {
            min: c.minimum,
            max: c.maximum,
            step: c.step,
            default: c.default_value,
        })
    }
}

/// uvcvideo answers EINVAL for a control the camera doesn't have.
fn uvc_error(e: std::io::Error) -> String {
    if e.raw_os_error() == Some(libc::EINVAL) { NOT_SUPPORTED.to_string() } else { e.to_string() }
}

/// Supported MJPEG capture modes of the C40's video node.
pub fn video_modes(path: &Path) -> Vec<v4l2::VideoMode> {
    Device::open(path).map(|d| d.modes(v4l2::PIX_FMT_MJPEG)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_aliases_and_numbers() {
        assert_eq!(parse_value(setting("hdr").unwrap(), "ON"), Ok(1));
        assert_eq!(parse_value(setting("hdr").unwrap(), "false"), Ok(0));
        assert_eq!(parse_value(setting("power-line").unwrap(), "60"), Ok(2));
        assert_eq!(parse_value(setting("mode").unwrap(), "framing"), Ok(1));
        assert_eq!(parse_value(setting("noise").unwrap(), "2"), Ok(2));
        assert_eq!(parse_value(setting("zoom").unwrap(), "15"), Ok(15));
        assert!(parse_value(setting("mode").unwrap(), "zoomed").is_err());
    }

    #[test]
    fn every_mode_choice_has_wire_values() {
        assert!(MODES.iter().all(|m| (m.1 as usize) < MODE_WIRE.len()));
    }
}
