//! Settings worker: owns the camera control handles so blocking HID round-trips
//! (up to ~1.5 s on timeout) never stall the UI thread.

use crate::Wake;
use nuroum_c40::camera::{Camera, Range, SETTINGS};
use nuroum_c40::mute;
use nuroum_c40::dfu::{self, DryRun, Package, Progress, UpdateError, UpdateOptions};
use nuroum_c40::firmware::{self, DeviceVersion, Release};
use nuroum_c40::profile;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

pub enum Req {
    /// Re-read every setting in `shown`.
    ReadAll,
    /// Write setting `SETTINGS[i]` and read it back.
    Set(usize, u32),
    ResetAudio,
    /// Re-open the HID and video control handles (after replug / udev changes).
    Reopen,
    /// Ask the vendor server for the latest firmware.
    CheckFirmware,
    /// Snapshot current settings into the start-up profile.
    SaveProfile,
    /// Mute or unmute the system default microphone.
    SetMic(bool),
    /// Re-read one setting (e.g. the camera mode, which its own button changes).
    Read(usize),
    /// Download, validate and dry-run a firmware package (never flashes).
    PrepareFirmware(Release),
    /// Install a prepared package (against the simulated camera in simulation mode).
    InstallFirmware(Package, UpdateOptions),
}

impl Req {
    /// Reads or writes the camera's controls: dropped while the app holds off the camera
    /// (see [`spawn`]). Reopen ends that hold. The others don't use the controls: the
    /// firmware check and download never touch the camera, the mic mute goes through the
    /// sound server, and an install makes its own checks (the app offers none while
    /// held).
    fn uses_camera(&self) -> bool {
        matches!(self, Req::Set(..) | Req::Read(_) | Req::ReadAll | Req::ResetAudio | Req::SaveProfile)
    }
}

/// Why the worker drops a request the user asked for (see [`spawn`]).
const HELD: &str = "the app keeps off the camera until you press Reconnect (see the message at the top of the settings panel)";

pub enum Resp {
    Value(usize, Result<u32, String>),
    Access { hid: Option<String>, video: Option<String> },
    Ranges(Vec<Option<Range>>),
    Message(String),
    Error(String),
    Version(Result<DeviceVersion, String>),
    Latest(Result<Release, String>),
    Prepared(Result<(Package, DryRun), String>),
    InstallProgress(Progress),
    /// The firmware version now running, or what went wrong.
    InstallDone(Result<String, UpdateError>),
    /// Background service state: (profile exists, daemon active).
    Background { profile: bool, daemon: bool },
}

pub const DAEMON_UNIT: &str = "nuroum-c40-daemon.service";

/// The worker thread's name; `main`'s panic hook tells it apart by this.
pub const THREAD_NAME: &str = "c40-settings";

/// Sets the `installing` flag, and clears it when dropped: also when the install
/// panics, so `main` and its panic hook, which wait while it is set, never wait for
/// ever.
struct Installing<'a>(&'a AtomicBool);

impl<'a> Installing<'a> {
    fn start(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for Installing<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn background_state() -> Resp {
    let daemon = Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", DAEMON_UNIT])
        .status()
        .is_ok_and(|s| s.success());
    Resp::Background { profile: profile::path().exists(), daemon }
}

pub struct Worker {
    pub tx: Sender<Req>,
    pub rx: Receiver<Resp>,
}

/// `wake` tells the UI after each response. It never blocks: during an install the
/// progress callback runs inside the paced slice loop and must never wait, and a UI
/// thread that panicked waits in `main`'s panic hook until the install has ended.
/// `shown`: indexes into SETTINGS the UI displays (others are never queried).
/// `simulate`: firmware installs run against `dfu::SimulatedCamera`, never the device.
/// `installing` is set for exactly as long as a real firmware install runs, so `main`
/// can keep the process alive after the window closes (or the UI thread panicked).
/// `held` is set by the app whenever it holds off the camera (another program's update
/// runs, or an update ended in a way that needs Reconnect first). Meanwhile the worker
/// drops the camera requests that reach it ([`Req::uses_camera`]): ones the app queued
/// while the worker was busy (a download, an update check) must not reach the camera
/// after such an update either. Reconnect's [`Req::Reopen`] clears it, so whatever is
/// queued after that runs again. A worker spawned while it is set reads nothing until
/// then.
pub fn spawn(wake: Wake, shown: Vec<usize>, simulate: bool, installing: Arc<AtomicBool>, held: Arc<AtomicBool>) -> Worker {
    let (req_tx, req_rx) = channel::<Req>();
    let (resp_tx, resp_rx) = channel::<Resp>();
    std::thread::Builder::new()
        .name(THREAD_NAME.into())
        .spawn(move || {
            // Never blocks: the channel is unbounded, and so is wake's.
            let send = |r: Resp| {
                let _ = resp_tx.send(r);
                wake();
            };
            let mut cam = Camera::open(false);
            let announce = |cam: &Camera| {
                send(Resp::Access { hid: cam.hid_error().map(str::to_owned), video: cam.video_error().map(str::to_owned) });
                send(Resp::Ranges(SETTINGS.iter().map(|s| cam.range(s)).collect()));
            };
            let read_all = |cam: &mut Camera| {
                for &i in &shown {
                    send(Resp::Value(i, cam.read(&SETTINGS[i])));
                }
            };
            send(background_state());
            // An app held from the start (another program's update runs, or the last
            // update's camera must be replugged first) has the camera read only once
            // Reconnect sends Reopen.
            if !held.load(Ordering::SeqCst) {
                announce(&cam);
                send(Resp::Version(cam.device_version()));
                read_all(&mut cam);
            }

            while let Ok(first) = req_rx.recv() {
                let mut batch = vec![first];
                batch.extend(req_rx.try_iter());
                for (n, req) in batch.iter().enumerate() {
                    // Looked at for each request: a hold can start while this batch runs.
                    if req.uses_camera() && held.load(Ordering::SeqCst) {
                        // Say so for what the user asked for by name; settings are read
                        // again at Reconnect anyway.
                        match req {
                            Req::SaveProfile => send(Resp::Error(format!("Start-up profile not saved: {HELD}"))),
                            Req::ResetAudio => send(Resp::Error(format!("Microphone processing not reset: {HELD}"))),
                            _ => {}
                        }
                        continue;
                    }
                    match *req {
                        // Slider drags queue many writes; only the newest per setting matters.
                        Req::Set(i, _) if batch[n + 1..].iter().any(|r| matches!(r, Req::Set(j, _) if *j == i)) => {}
                        Req::Set(i, v) => {
                            let s = &SETTINGS[i];
                            if let Err(e) = cam.write(s, v) {
                                send(Resp::Error(format!("{}: {e}", s.label)));
                            }
                            send(Resp::Value(i, cam.read(s)));
                        }
                        Req::ReadAll => {
                            send(background_state());
                            read_all(&mut cam);
                        }
                        Req::CheckFirmware => send(Resp::Latest(firmware::latest_release())),
                        Req::SaveProfile => {
                            let (entries, errors) = profile::capture(&mut cam);
                            match profile::store(&entries) {
                                Ok(p) if errors.is_empty() => send(Resp::Message(format!("Start-up profile saved to {}", p.display()))),
                                Ok(p) => send(Resp::Error(format!("Profile saved to {} without: {}", p.display(), errors.join(", ")))),
                                Err(e) => send(Resp::Error(format!("save profile: {e}"))),
                            }
                            send(background_state());
                        }
                        Req::SetMic(m) => {
                            if let Err(e) = mute::set_mic_muted(m) {
                                send(Resp::Error(e));
                            }
                        }
                        Req::PrepareFirmware(ref r) => {
                            send(Resp::Prepared(dfu::prepare(r)));
                        }
                        Req::InstallFirmware(ref pkg, opts) => {
                            let mut report = |p: Progress| send(Resp::InstallProgress(p));
                            let result = if simulate {
                                dfu::simulate_update(pkg, &opts, &mut report)
                            } else {
                                // The install is over (lock, sleep block and all) when
                                // update_camera returns or unwinds.
                                let r = {
                                    let _installing = Installing::start(&installing);
                                    dfu::update_camera(pkg, &opts, &mut report)
                                };
                                if r.is_ok() {
                                    // The camera restarted into the new firmware, and
                                    // update_camera has already given it time to settle:
                                    // new handles, new version, and its settings again.
                                    cam = Camera::open(false);
                                    announce(&cam);
                                    send(Resp::Version(cam.device_version()));
                                    read_all(&mut cam);
                                }
                                // NeedsReplug, NotApplied and Uncertain reached the camera:
                                // leave it alone until the user presses Reconnect
                                // (Req::Reopen opens new handles; these are stale if it
                                // restarted). The app says whether to replug it first.
                                // After a refusal nothing was sent and these still work.
                                r
                            };
                            send(Resp::InstallDone(result));
                        }
                        Req::Read(i) => send(Resp::Value(i, cam.read(&SETTINGS[i]))),
                        Req::ResetAudio => {
                            match cam.reset_audio() {
                                Ok(()) => send(Resp::Message("Microphone processing reset to defaults".into())),
                                Err(e) => send(Resp::Error(format!("reset audio: {e}"))),
                            }
                            read_all(&mut cam);
                        }
                        Req::Reopen => {
                            // Reconnect: the app's hold has ended, and what it queued
                            // before this has been dropped above.
                            held.store(false, Ordering::SeqCst);
                            cam = Camera::open(false);
                            announce(&cam);
                            send(Resp::Version(cam.device_version()));
                            read_all(&mut cam);
                        }
                    }
                }
            }
        })
        .expect("spawn settings worker");
    Worker { tx: req_tx, rx: resp_rx }
}

// Pure logic only: spawning a worker would open the real camera.
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// While the app is held, exactly the requests that read or write the camera's
    /// controls are dropped; Reconnect's Reopen, which ends the hold, never is.
    #[test]
    fn held_drops_only_camera_requests() {
        for r in [Req::Set(0, 1), Req::Read(0), Req::ReadAll, Req::ResetAudio, Req::SaveProfile] {
            assert!(r.uses_camera());
        }
        let release = Release { version: String::new(), file_name: String::new(), url: String::new() };
        let pkg = Package { path: PathBuf::new(), version: None, file_len: 0, md5: [0; 16], image_len: 0, partitions: Vec::new() };
        for r in [
            Req::Reopen,
            Req::CheckFirmware,
            Req::SetMic(true),
            Req::PrepareFirmware(release),
            Req::InstallFirmware(pkg, UpdateOptions::default()),
        ] {
            assert!(!r.uses_camera());
        }
    }
}
