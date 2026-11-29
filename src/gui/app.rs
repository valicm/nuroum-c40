//! The app's state and behaviour, apart from how it is drawn (that is `ui`): the
//! camera's settings as last read, the preview, the firmware update flow, and the
//! holds that keep the app off the camera after an update that didn't end cleanly.
//!
//! `ui` calls [`App::tick`] whenever a worker, the preview or the microphone watcher
//! has news (and on a timer), and the action methods when the user does something;
//! after each it redraws from this state.

use crate::preview::{Preview, State};
use crate::worker::{self, Req, Resp, Worker};
use crate::{Wake, live};
use nuroum_c40::camera::{self, Backend, DeviceInfo, Range, SETTINGS, Setting};
use nuroum_c40::dfu::{DryRun, Failure, Package, Progress, REPLUG_STEPS, UNSEEN_END_WAIT, UpdateError, UpdateOptions};
use nuroum_c40::firmware::{self, DeviceVersion, Release};
use nuroum_c40::hid;
use nuroum_c40::v4l2::VideoMode;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the app re-reads the camera's mode (its button changes it) and looks for
/// a firmware update run by another program.
pub const MODE_POLL: Duration = Duration::from_secs(3);

/// The preview's error when its capture thread gave way to a firmware update (the
/// text `capture::run` stops with).
const PREVIEW_PAUSED: &str = "preview paused: a firmware update is running";

/// How a replug instruction ([`REPLUG_STEPS`]) ends in this app: its last step (check
/// the firmware version, or use the camera) starts with Reconnect here.
pub const RECONNECT_AFTER: &str = "In this app, press Reconnect for that.";

/// Where the app's hold and update messages are shown.
pub const SEE_MESSAGE: &str = "the message at the top of the settings panel";

/// After the worker thread died during this app's install. Its locks and sleep block
/// unwound with it, and the camera may be in the middle of installing the update.
pub const WORKER_LOST: &str = concat!(
    "The app lost track of the firmware update (internal error), and the computer isn't kept awake now. ",
    "The camera may still be installing it: leave it plugged in for 20 minutes, with the computer awake and on power, ",
    "then follow these steps: ",
    nuroum_c40::replug_steps!()
);

/// What not to do while a firmware update runs, this app's or another program's: the
/// update can't hold off a logout, or a call or camera app started after it.
pub const WHILE_UPDATING: &str = "Don't unplug the camera or log out, and don't start calls or camera apps.";

/// Before systemd 257 the update's sleep lock lets this user's own suspend, restart or
/// power off through (see `dfu::update_camera`). Muting the sound can make the kernel
/// switch the camera's mute light over the channel the update uses (see the README).
pub const DONT_SUSPEND: &str = "Don't suspend, restart or power off the computer, or mute or unmute the sound, until the update has finished.";

/// Firmware the simulation pretends the camera runs.
pub const SIMULATED_FIRMWARE: &str = "V1.0.0.0.R.221114";

/// Settings the app shows. Which of them exist depends on the camera's firmware;
/// the ones it doesn't have are hidden (see `App::supported`).
pub const SHOWN: &[&str] = &[
    "mode", "zoom", "brightness", "contrast", "saturation", "hue", "exposure-mode", "exposure", "power-line", "hdr", "mirror", "flip",
    "osd-mirror", "noise", "reverb", "echo",
];

/// How long the app shows a mute it asked for before the sound server confirms it.
const MIC_PENDING: Duration = Duration::from_millis(1500);

pub fn idx(name: &str) -> usize {
    SETTINGS.iter().position(|s| s.name == name).expect("known setting")
}

/// Indexes into SETTINGS of the settings the app shows (what the worker reads).
fn shown() -> Vec<usize> {
    SHOWN.iter().map(|n| idx(n)).collect()
}

/// Why the app keeps its controls and preview off the camera until the user presses
/// Reconnect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hold {
    /// This app's install ended this way after reaching the camera: `NeedsReplug`,
    /// `NotApplied` or `Uncertain`.
    Failed(Failure),
    /// The worker thread died during this app's install, so its outcome is unknown.
    WorkerLost,
    /// An update that reached the camera didn't end cleanly, and the camera hasn't been
    /// replugged since (this user's record says so: `hid::replug_pending`). Maybe one this
    /// app never saw: run before it started, or by another program between two polls.
    ReplugPending,
    /// Another program's update has ended without leaving that record: it succeeded, or
    /// wasn't applied, or sent nothing, or its camera has left the bus since (restarting,
    /// maybe installing the update), or it was another user's. Which is unknown here.
    OtherUpdateEnded,
}

impl Hold {
    /// The banner shown meanwhile: a title, and what to do. Every replug instruction
    /// is [`REPLUG_STEPS`], as everywhere else.
    pub fn banner(self) -> (&'static str, String) {
        match self {
            // Refused and SleepNotBlocked never hold (nothing was sent); NeedsReplug does.
            Hold::Failed(Failure::NeedsReplug | Failure::Refused | Failure::SleepNotBlocked) => (
                "Replug the camera",
                format!("The firmware update didn't complete. {REPLUG_STEPS} {RECONNECT_AFTER}"),
            ),
            // Only reported after the extra wait: the camera has had all the time it
            // could need, and the computer is no longer kept awake (see dfu::Failure).
            Hold::Failed(Failure::Uncertain) => (
                "The update's result is unknown",
                format!(
                    "The camera didn't come back with the new firmware in time, and the computer is no longer kept awake. {REPLUG_STEPS} {RECONNECT_AFTER}"
                ),
            ),
            Hold::Failed(Failure::NotApplied) => (
                "The update wasn't applied",
                "After the whole wait the camera still runs its old firmware, so the update wasn't installed. It works as before: press Reconnect to use it again. You can also try the update again.".into(),
            ),
            Hold::WorkerLost => ("Leave the camera plugged in", format!("{WORKER_LOST} {RECONNECT_AFTER}")),
            // Found from a record: how that update ended may not have been seen here.
            Hold::ReplugPending => ("The last firmware update didn't finish", format!("{UNSEEN_END_WAIT}{REPLUG_STEPS} {RECONNECT_AFTER}")),
            // Safe for an ending nobody saw (its terminal or window was closed, or it was
            // killed): the camera may still be installing, so wait first. 20 minutes
            // covers the updater's own wait after the camera's verdict (restart timeout,
            // grace and extension: 18 minutes), many times what a real update took.
            Hold::OtherUpdateEnded => (
                "Another program's firmware update has ended",
                format!(
                    "Do what it told you before pressing Reconnect. If you didn't see how it ended, leave the camera plugged in for 20 minutes, with the computer awake and on power, then follow these steps: {REPLUG_STEPS} {RECONNECT_AFTER}"
                ),
            ),
        }
    }

    /// This app's own update asked for a replug. What other programs leave behind
    /// (`ReplugPending`, `OtherUpdateEnded`) mustn't replace it: it says more.
    fn own_replug(self) -> bool {
        matches!(self, Hold::Failed(Failure::NeedsReplug | Failure::Uncertain) | Hold::WorkerLost)
    }

    /// The hold once `new` comes while `current` holds: `new`, unless it is what other
    /// programs leave behind and `current` is this app's own replug instruction.
    fn after(current: Option<Hold>, new: Hold) -> Hold {
        match current {
            Some(own) if own.own_replug() && matches!(new, Hold::ReplugPending | Hold::OtherUpdateEnded) => own,
            _ => new,
        }
    }
}

/// Is `now` set, having been clear at the last look? `last` follows `now`, so each time
/// it gets set counts once (and only once).
fn rising_edge(now: bool, last: &mut bool) -> bool {
    let edge = now && !*last;
    *last = now;
    edge
}

/// Where the firmware install flow is.
pub enum UpdateUi {
    Idle,
    Confirm { understood: bool, allow_sleep: bool },
    Running(Progress),
    /// The version now running, or what went wrong.
    Finished(Result<String, UpdateError>),
}

/// How far the `--screenshot` self-test drives the firmware flow before capturing.
#[derive(Clone, Copy, PartialEq)]
pub enum Stage {
    Prepared,
    Confirm,
    Progress,
    Done,
}

pub struct App {
    wake: Wake,
    worker: Worker,
    pub values: Vec<Option<Result<u32, String>>>,
    pub ranges: Vec<Option<Range>>,
    /// Last local edit per setting; stale read-backs during a drag are ignored.
    edited: Vec<Option<Instant>>,
    pub hid_error: Option<String>,
    pub video_error: Option<String>,
    pub info: Option<DeviceInfo>,
    pub video_path: Option<PathBuf>,
    pub modes: Vec<VideoMode>,
    pub mode_idx: usize,
    pub fps: u32,
    pub preview: Preview,
    /// Messages not yet shown: (text, is an error). `ui` takes them.
    pub notes: Vec<(String, bool)>,
    pub screenshot: Option<PathBuf>,
    launched: Instant,
    pub version: Option<Result<DeviceVersion, String>>,
    pub latest: Option<Result<Release, String>>,
    pub checking_firmware: bool,
    pub profile_exists: bool,
    pub daemon_active: Option<bool>,
    live: Arc<Mutex<live::Live>>,
    /// The microphone mute the user just asked for, until the sound server says so.
    mic_wanted: Option<(bool, Instant)>,
    pub preparing: bool,
    /// The camera's mode button changes the mode behind our back; re-read it periodically.
    last_mode_poll: Instant,
    pub prepared: Option<Result<(Package, DryRun), String>>,
    pub update: UpdateUi,
    /// Rehearsal mode: pretend the camera is outdated and install to a simulated camera.
    pub simulate: bool,
    /// Re-find the camera's nodes after it restarted into new firmware.
    rediscover: bool,
    stage: Stage,
    stage_since: Option<Instant>,
    /// An update ended in a way that may have left the camera in update mode, or
    /// without a known outcome (this app's, another program's, or an earlier one whose
    /// camera must still be replugged): leave the camera alone until the user has done
    /// what the banner says and pressed Reconnect. A hold starts through `set_hold` (or
    /// in `new`), which sets `held` too.
    pub hold: Option<Hold>,
    /// Shared with the worker: set with every hold and while another program's update
    /// runs, so the worker drops camera requests queued before (see `worker::spawn`).
    /// The worker clears it when Reconnect's Reopen reaches it.
    held: Arc<AtomicBool>,
    /// Another process is updating the camera's firmware.
    pub other_update: bool,
    last_busy_poll: Instant,
    /// The preview's error is (still) its pause for a firmware update, as of the last
    /// frame: each new pause shows as a change of this.
    preview_paused: bool,
    /// This install runs without a sleep block (the user allowed it).
    pub sleep_unblocked: bool,
    /// This install's camera is taking longer than expected to come back.
    pub slow: bool,
    /// The last attempt was refused because sleep couldn't be blocked.
    pub offer_allow_sleep: bool,
    /// Set by the worker while a real install runs (see `main`); a replacement worker
    /// gets it too.
    install_flag: Arc<AtomicBool>,
}

impl App {
    pub fn new(wake: Wake, screenshot: Option<PathBuf>, simulate: bool, stage: Stage, installing: Arc<AtomicBool>) -> Self {
        let video_path = camera::find_video_node();
        let modes = video_path.as_deref().map(camera::video_modes).unwrap_or_default();
        let mode_idx = modes.iter().position(|m| (m.width, m.height) == (1920, 1080)).unwrap_or(0);
        let fps = modes.get(mode_idx).and_then(|m| m.fps.iter().copied().find(|&f| f == 30).or(m.fps.first().copied())).unwrap_or(30);
        // As poll_other_update does, from the start, so that neither the worker nor the
        // preview touches the camera meanwhile: another program's update may be running
        // (it has a record of its own until it ends, so only between updates does a
        // record mean one didn't finish), or the camera of an earlier update that didn't
        // finish must be replugged before anything else. (The record is about the real
        // camera, also in a simulation.)
        let state = hid::update_state();
        let (updating, replug) = (state == hid::UpdateState::Running, state == hid::UpdateState::ReplugPending);
        let held = Arc::new(AtomicBool::new(updating || replug));
        let mut app = Self {
            worker: worker::spawn(wake.clone(), shown(), simulate, installing.clone(), held.clone()),
            live: live::spawn(wake.clone()),
            wake,
            values: vec![None; SETTINGS.len()],
            ranges: vec![None; SETTINGS.len()],
            edited: vec![None; SETTINGS.len()],
            hid_error: None,
            video_error: None,
            info: camera::device_info(),
            video_path,
            modes,
            mode_idx,
            fps,
            preview: Preview::new(),
            notes: Vec::new(),
            screenshot,
            launched: Instant::now(),
            version: None,
            latest: None,
            checking_firmware: false,
            profile_exists: false,
            daemon_active: None,
            mic_wanted: None,
            preparing: false,
            last_mode_poll: Instant::now(),
            prepared: None,
            update: UpdateUi::Idle,
            simulate,
            rediscover: false,
            stage,
            stage_since: None,
            hold: replug.then_some(Hold::ReplugPending),
            held,
            other_update: updating,
            last_busy_poll: Instant::now(),
            preview_paused: false,
            sleep_unblocked: false,
            slow: false,
            offer_allow_sleep: false,
            install_flag: installing,
        };
        if updating {
            app.note("Another program is updating the camera's firmware", true);
        } else if app.hold.is_none() {
            app.start_preview();
        }
        app
    }

    fn start_preview(&mut self) {
        let (Some(path), Some(m)) = (self.video_path.clone(), self.modes.get(self.mode_idx)) else {
            self.note("Camera video node not found", true);
            return;
        };
        self.preview.start(&self.wake, path, m.width, m.height, self.fps);
    }

    pub fn note(&mut self, msg: impl Into<String>, error: bool) {
        self.notes.push((msg.into(), error));
    }

    /// Keep the controls and the preview off the camera until Reconnect, for this reason.
    /// What other programs leave behind doesn't replace this app's own replug instruction
    /// (see `Hold::after`).
    fn set_hold(&mut self, hold: Hold) {
        self.hold = Some(Hold::after(self.hold, hold));
        self.preview.stop();
        // Requests already queued for the worker mustn't reach the camera either.
        self.held.store(true, Ordering::SeqCst);
    }

    /// Write setting `SETTINGS[i]` (the worker reads it back).
    pub fn set(&mut self, i: usize, v: u32) {
        self.values[i] = Some(Ok(v));
        self.edited[i] = Some(Instant::now());
        let _ = self.worker.tx.send(Req::Set(i, v));
    }

    fn drain_worker(&mut self) {
        loop {
            let r = match self.worker.rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // The worker thread died. If it was installing, say so instead of
                    // showing "don't unplug" for ever, and stay off the camera until
                    // Reconnect (which starts a new worker). By now the install's locks
                    // and sleep block are gone: they unwound with the worker.
                    if self.installing() {
                        let message = if self.simulate {
                            "The app lost track of the simulated update (internal error). Nothing was sent to the camera.".into()
                        } else {
                            format!("{WORKER_LOST} {RECONNECT_AFTER}")
                        };
                        self.update = UpdateUi::Finished(Err(UpdateError { kind: Failure::Uncertain, message }));
                        if !self.simulate {
                            self.set_hold(Hold::WorkerLost);
                        }
                    }
                    break;
                }
            };
            match r {
                Resp::Value(i, v) => {
                    let recent = self.edited[i].is_some_and(|t| t.elapsed() < Duration::from_millis(400));
                    if !(recent && v.is_ok()) {
                        self.values[i] = Some(v);
                    }
                }
                Resp::Access { hid, video } => {
                    self.hid_error = hid;
                    self.video_error = video;
                }
                Resp::Ranges(r) => self.ranges = r,
                Resp::Message(m) => self.note(m, false),
                Resp::Error(e) => self.note(e, true),
                Resp::Version(v) => self.version = Some(v),
                Resp::Latest(r) => {
                    self.checking_firmware = false;
                    self.latest = Some(r);
                }
                Resp::Prepared(p) => {
                    self.preparing = false;
                    self.prepared = Some(p);
                }
                // Notices, not stages: keep showing the stage they arrived in.
                Resp::InstallProgress(Progress::SleepNotBlocked) => self.sleep_unblocked = true,
                Resp::InstallProgress(Progress::Slow) => self.slow = true,
                Resp::InstallProgress(p) => self.update = UpdateUi::Running(p),
                Resp::InstallDone(r) => {
                    self.rediscover = r.is_ok() && !self.simulate;
                    // Every outcome that reached the camera, other than success, holds
                    // the app until Reconnect; the banner says whether to replug first.
                    // (Nothing reaches the camera in a simulation.) Otherwise a hold
                    // stays as it was: an install starts only without one, except the
                    // self-test's simulated one, which mustn't end a real one.
                    if let Err(e) = &r
                        && !self.simulate
                        && matches!(e.kind, Failure::NeedsReplug | Failure::NotApplied | Failure::Uncertain)
                    {
                        self.set_hold(Hold::Failed(e.kind));
                    }
                    self.offer_allow_sleep = matches!(&r, Err(e) if e.kind == Failure::SleepNotBlocked);
                    self.update = UpdateUi::Finished(r);
                }
                Resp::Background { profile, daemon } => {
                    self.profile_exists = profile;
                    self.daemon_active = Some(daemon);
                }
            }
        }
    }

    /// Everything that happens without the user: what the worker and the preview have
    /// sent, polls for another program's update and for the camera's mode, and
    /// re-finding the camera after an update. Runs whenever there is news and on a
    /// timer, also while the window is hidden, so a hidden app gives way too.
    pub fn tick(&mut self) {
        self.drain_worker();
        self.preview.poll();
        // Notice an update run by another process. The preview's capture thread also
        // gives way by itself within about a second, and that update may be over before
        // the next poll: look at once then. An edge, so every pause counts once: the flag
        // follows the preview's error, which a restarted preview clears, so the next
        // pause is a new edge.
        let paused = self.preview.error.as_deref() == Some(PREVIEW_PAUSED);
        let gave_way = rising_edge(paused, &mut self.preview_paused);
        if !self.installing() && (gave_way || self.last_busy_poll.elapsed() >= MODE_POLL) {
            self.poll_other_update(gave_way);
        }
        if std::mem::take(&mut self.rediscover) {
            self.reconnect(false);
        }
        let mode = idx("mode");
        let editing = self.edited[mode].is_some_and(|t| t.elapsed() < MODE_POLL);
        if self.hid_error.is_none() && !editing && !self.busy() && self.last_mode_poll.elapsed() >= MODE_POLL {
            self.last_mode_poll = Instant::now();
            let _ = self.worker.tx.send(Req::Read(mode));
        }
        // A confirmation that is no longer offered (the check failed or no longer offers
        // an update, or the camera's version changed) mustn't linger: it would keep
        // "Check" disabled with nothing to cancel it.
        if matches!(self.update, UpdateUi::Confirm { .. }) && self.available_update().is_none() {
            self.update = UpdateUi::Idle;
        }
    }

    /// This app is installing firmware.
    pub fn installing(&self) -> bool {
        matches!(self.update, UpdateUi::Running(_))
    }

    /// A firmware update is running: ours or another process's.
    pub fn updating(&self) -> bool {
        self.installing() || self.other_update
    }

    /// Keep the controls and the preview off the camera: an update is running, or the
    /// app is held until Reconnect.
    pub fn busy(&self) -> bool {
        self.updating() || self.hold.is_some()
    }

    /// Re-find the camera's device nodes (after a replug or a firmware restart).
    /// `reopen` (the Reconnect button): also reopen the camera's controls, which ends
    /// a hold, unless the camera of an update that didn't finish still has to be
    /// replugged.
    pub fn reconnect(&mut self, reopen: bool) {
        if reopen {
            // Not while an update runs (the button is disabled then too).
            if self.installing() {
                return;
            }
            // Look again first: another program's update may have started since the
            // last poll (its banner then says so), or the last update's camera may still
            // have to be replugged. Either way the hold stays.
            let replug = self.poll_other_update(false);
            if self.other_update {
                return;
            }
            if replug {
                self.note(format!("Not reconnected: the camera must be replugged first (see {SEE_MESSAGE})."), true);
                return;
            }
        }
        self.info = camera::device_info();
        self.video_path = camera::find_video_node();
        self.modes = self.video_path.as_deref().map(camera::video_modes).unwrap_or_default();
        self.mode_idx = self.mode_idx.min(self.modes.len().saturating_sub(1));
        if reopen {
            self.hold = None;
            // A worker that died (see drain_worker) is replaced; the new one opens the
            // camera as it starts. It can't clear `held` the way Reopen does, so that
            // goes first: it would drop every request otherwise.
            if self.worker.tx.send(Req::Reopen).is_err() {
                self.held.store(false, Ordering::SeqCst);
                self.worker = worker::spawn(self.wake.clone(), shown(), self.simulate, self.install_flag.clone(), self.held.clone());
            }
        }
        if self.hold.is_none() {
            self.start_preview();
        }
    }

    /// Look for a firmware update run by another process (c40ctl, a second window), and,
    /// between updates, for one that reached the camera and didn't end cleanly (this
    /// user's record: `hid::replug_pending`). `gave_way`: the preview has just stopped
    /// for an update. Returns whether that record says the camera must still be
    /// replugged.
    fn poll_other_update(&mut self, gave_way: bool) -> bool {
        self.last_busy_poll = Instant::now();
        let state = hid::update_state();
        let other = state == hid::UpdateState::Running;
        if other && !self.other_update {
            self.preview.stop();
            // What the app queued meanwhile mustn't reach the camera after the update.
            self.held.store(true, Ordering::SeqCst);
            self.note("Another program is updating the camera's firmware", true);
        }
        // Not during an update: its record exists until it has ended.
        let replug = state == hid::UpdateState::ReplugPending;
        if replug {
            // Also when no update was seen: a short one can start and fail between two
            // polls, or have run before this app started.
            self.set_hold(Hold::ReplugPending);
        } else if !other && (self.other_update || gave_way) {
            // It has ended without that record, and how is unknown here. Stay off the
            // camera (no preview, no reads) until the user presses Reconnect.
            self.set_hold(Hold::OtherUpdateEnded);
        }
        self.other_update = other;
        replug
    }

    pub fn value(&self, name: &str) -> Option<u32> {
        self.values[idx(name)].as_ref().and_then(|v| v.as_ref().ok().copied())
    }

    /// False once the camera has told us its firmware doesn't have this setting.
    pub fn supported(&self, name: &str) -> bool {
        !matches!(&self.values[idx(name)], Some(Err(e)) if camera::is_unsupported(e))
    }

    /// The control path this setting needs is open.
    pub fn available(&self, s: &Setting) -> bool {
        match s.backend {
            Backend::Hid { .. } | Backend::Mode => self.hid_error.is_none(),
            Backend::Uvc { .. } => self.video_error.is_none(),
        }
    }

    // ------------------------------------------------------------ actions

    /// Read every setting again.
    pub fn refresh(&mut self) {
        if !self.busy() {
            let _ = self.worker.tx.send(Req::ReadAll);
        }
    }

    pub fn reset_audio(&mut self) {
        let _ = self.worker.tx.send(Req::ResetAudio);
    }

    pub fn save_profile(&mut self) {
        let _ = self.worker.tx.send(Req::SaveProfile);
    }

    /// The system microphone's mute state to show: what the user just asked for, until
    /// the sound server has had time to say so.
    pub fn mic_muted(&mut self) -> Option<bool> {
        if let Some((m, t)) = self.mic_wanted {
            if t.elapsed() < MIC_PENDING {
                return Some(m);
            }
            self.mic_wanted = None;
        }
        self.live.lock().unwrap().mic_muted
    }

    pub fn set_mic(&mut self, muted: bool) {
        self.mic_wanted = Some((muted, Instant::now()));
        let _ = self.worker.tx.send(Req::SetMic(muted));
    }

    /// Start or stop the preview.
    pub fn toggle_preview(&mut self) {
        if self.preview.state != State::Stopped {
            self.preview.stop();
        } else if !self.busy() {
            self.start_preview();
        }
    }

    /// Pick the preview's resolution: `self.modes[n]`.
    pub fn select_mode(&mut self, n: usize) {
        let Some(m) = self.modes.get(n) else { return };
        if n == self.mode_idx {
            return;
        }
        self.mode_idx = n;
        if !m.fps.contains(&self.fps) {
            self.fps = m.fps.iter().copied().min_by_key(|f| f.abs_diff(30)).unwrap_or(30);
        }
        if !self.busy() {
            self.start_preview();
        }
    }

    pub fn select_fps(&mut self, fps: u32) {
        if fps == self.fps {
            return;
        }
        self.fps = fps;
        if !self.busy() {
            self.start_preview();
        }
    }

    /// The firmware the camera runs, as far as known (the simulated one in a
    /// simulation).
    pub fn current_firmware(&self) -> Option<String> {
        match &self.version {
            _ if self.simulate => Some(SIMULATED_FIRMWARE.into()),
            Some(Ok(v)) => Some(v.firmware.clone()),
            _ => None,
        }
    }

    /// The release to offer: the update check found one newer than the camera's.
    pub fn available_update(&self) -> Option<&Release> {
        match (&self.latest, self.current_firmware()) {
            (Some(Ok(r)), Some(cur)) if firmware::is_newer(&r.version, &cur) == Some(true) => Some(r),
            _ => None,
        }
    }

    /// "Check" (for updates) can be pressed.
    pub fn can_check_firmware(&self) -> bool {
        !self.checking_firmware && !self.busy() && !matches!(self.update, UpdateUi::Confirm { .. })
    }

    pub fn check_firmware(&mut self) {
        if self.can_check_firmware() {
            self.checking_firmware = true;
            let _ = self.worker.tx.send(Req::CheckFirmware);
        }
    }

    /// Download, verify and rehearse the offered release (never touches the camera).
    pub fn prepare_firmware(&mut self) {
        if self.preparing || self.prepared.is_some() {
            return;
        }
        if let Some(r) = self.available_update().cloned() {
            self.preparing = true;
            let _ = self.worker.tx.send(Req::PrepareFirmware(r));
        }
    }

    /// After a failed package check: offer the download again.
    pub fn retry_prepare(&mut self) {
        if matches!(self.prepared, Some(Err(_))) {
            self.prepared = None;
        }
    }

    /// Why an install can't start now: another update runs, or the app is held until
    /// Reconnect.
    pub fn install_blocked(&self) -> Option<String> {
        if self.other_update {
            Some("Another program is updating the camera: wait for it to finish.".into())
        } else if self.hold.is_some() {
            Some(format!("First do what {SEE_MESSAGE} says, then press Reconnect."))
        } else {
            None
        }
    }

    /// Why "Install now" can't be pressed in the confirmation, if it can't.
    pub fn install_wait(&self) -> Option<String> {
        self.install_blocked().or_else(|| self.checking_firmware.then(|| "Wait for the update check to finish.".into()))
    }

    /// Open the confirmation ("Install…").
    pub fn ask_install(&mut self) {
        if matches!(self.update, UpdateUi::Idle) && matches!(self.prepared, Some(Ok(_))) && self.install_blocked().is_none() {
            self.update = UpdateUi::Confirm { understood: false, allow_sleep: false };
        }
    }

    /// The confirmation's checkboxes.
    pub fn set_confirm(&mut self, understood_now: Option<bool>, allow_sleep_now: Option<bool>) {
        if let UpdateUi::Confirm { understood, allow_sleep } = &mut self.update {
            if let Some(u) = understood_now {
                *understood = u;
            }
            if let Some(a) = allow_sleep_now {
                *allow_sleep = a;
            }
        }
    }

    pub fn cancel_install(&mut self) {
        if matches!(self.update, UpdateUi::Confirm { .. }) {
            self.update = UpdateUi::Idle;
        }
    }

    /// "Install now": only from the confirmation, with the risk acknowledged and
    /// nothing in the way.
    pub fn start_install(&mut self) {
        let UpdateUi::Confirm { understood: true, allow_sleep } = self.update else { return };
        if self.install_wait().is_some() {
            return;
        }
        let Some(Ok((pkg, _))) = &self.prepared else { return };
        let pkg = pkg.clone();
        self.preview.stop();
        self.sleep_unblocked = false;
        self.slow = false;
        self.update = if self.worker.tx.send(Req::InstallFirmware(pkg, UpdateOptions { allow_sleep })).is_ok() {
            UpdateUi::Running(Progress::Starting)
        } else {
            // The worker died before (see drain_worker): nothing was sent.
            UpdateUi::Finished(Err(UpdateError {
                kind: Failure::Refused,
                message: "The app's camera worker has stopped (internal error); nothing was sent. Press Reconnect, then try again.".into(),
            }))
        };
    }

    /// Dismiss a finished update's result.
    pub fn dismiss_result(&mut self) {
        if matches!(self.update, UpdateUi::Finished(_)) {
            self.update = UpdateUi::Idle;
        }
    }

    /// `--screenshot`: drive the self-test's firmware flow (check, then download and
    /// verify, then as far as `--selftest-stage` says), and say when the window is
    /// ready to be captured.
    pub fn selftest_ready(&mut self) -> bool {
        if self.latest.is_none() && !self.checking_firmware {
            self.checking_firmware = true;
            let _ = self.worker.tx.send(Req::CheckFirmware);
        }
        if matches!(self.latest, Some(Ok(_))) && self.prepared.is_none() && !self.preparing {
            // Not prepare_firmware: the self-test also prepares a release that isn't
            // newer than the camera's firmware.
            if let Some(Ok(r)) = &self.latest {
                self.preparing = true;
                let _ = self.worker.tx.send(Req::PrepareFirmware(r.clone()));
            }
        }
        let reached = match self.stage {
            Stage::Prepared => self.prepared.is_some(),
            Stage::Confirm => {
                // main() only allows this stage together with --simulate-update.
                if self.simulate && matches!(self.prepared, Some(Ok(_))) && matches!(self.update, UpdateUi::Idle) {
                    self.update = UpdateUi::Confirm { understood: true, allow_sleep: false };
                }
                matches!(self.update, UpdateUi::Confirm { .. })
            }
            Stage::Progress | Stage::Done => {
                // The self-test only ever installs to the simulated camera.
                if self.simulate
                    && matches!(self.update, UpdateUi::Idle)
                    && let Some(Ok((pkg, _))) = &self.prepared
                {
                    self.preview.stop();
                    self.update = UpdateUi::Running(Progress::Starting);
                    let _ = self.worker.tx.send(Req::InstallFirmware(pkg.clone(), UpdateOptions::default()));
                }
                match (self.stage, &self.update) {
                    (Stage::Progress, UpdateUi::Running(Progress::Sending { sent, total })) => sent * 3 > *total,
                    (Stage::Done, UpdateUi::Finished(_)) => true,
                    _ => false,
                }
            }
        };
        // Let the reached state get drawn before capturing it.
        if reached {
            self.stage_since.get_or_insert_with(Instant::now);
        }
        let settled = self.stage_since.is_some_and(|t| t.elapsed() > Duration::from_millis(600));
        let preview_ok = self.stage != Stage::Prepared || self.preview.frames > 40 || self.launched.elapsed() > Duration::from_secs(10);
        (settled && preview_ok) || self.launched.elapsed() > Duration::from_secs(45)
    }
}

// Pure logic only: this binary links the library without its test overrides, so a test
// here must never call into `hid` (it would see the real marker, record and nodes).
#[cfg(test)]
mod tests {
    use super::*;

    /// Every hold that asks for a replug says it with the shared steps, then how to go
    /// on in this app; none says to unplug the camera at once any more.
    #[test]
    fn replug_banners_use_the_shared_steps() {
        let tail = format!("{REPLUG_STEPS} {RECONNECT_AFTER}");
        for hold in [Hold::Failed(Failure::NeedsReplug), Hold::Failed(Failure::Uncertain), Hold::WorkerLost, Hold::ReplugPending, Hold::OtherUpdateEnded] {
            let (_, text) = hold.banner();
            assert!(text.ends_with(&tail), "{hold:?}: {text}");
            assert!(!text.contains("Unplug the camera now"), "{hold:?}: {text}");
        }
        assert_eq!(Hold::ReplugPending.banner(), ("The last firmware update didn't finish", format!("{UNSEEN_END_WAIT}{tail}")));
        // Nothing to replug after "not applied".
        assert!(!Hold::Failed(Failure::NotApplied).banner().1.contains(REPLUG_STEPS));
        // An ending nobody saw, or a lost worker: wait first, the camera may be installing.
        for hold in [Hold::OtherUpdateEnded, Hold::WorkerLost] {
            let (_, text) = hold.banner();
            assert!(text.contains("plugged in for 20 minutes, with the computer awake and on power, then follow these steps: "), "{text}");
        }
        assert!(Hold::OtherUpdateEnded.banner().1.starts_with("Do what it told you before pressing Reconnect. If you didn't see how it ended, "));
        assert!(WORKER_LOST.ends_with(REPLUG_STEPS));
    }

    /// What other programs leave behind doesn't replace this app's own replug
    /// instruction; everything else is replaced.
    #[test]
    fn own_replug_instructions_stay() {
        let from_others = [Hold::ReplugPending, Hold::OtherUpdateEnded];
        for own in [Hold::Failed(Failure::NeedsReplug), Hold::Failed(Failure::Uncertain), Hold::WorkerLost] {
            for new in from_others {
                assert_eq!(Hold::after(Some(own), new), own);
            }
            // A new result of this app's own replaces it.
            assert_eq!(Hold::after(Some(own), Hold::Failed(Failure::NotApplied)), Hold::Failed(Failure::NotApplied));
        }
        for current in [None, Some(Hold::Failed(Failure::NotApplied)), Some(Hold::ReplugPending), Some(Hold::OtherUpdateEnded)] {
            for new in from_others {
                assert_eq!(Hold::after(current, new), new);
            }
        }
    }

    /// Every time the preview gives way counts, not just the first one (it used to
    /// latch, so a later short update by another program went unnoticed).
    #[test]
    fn every_give_way_is_an_edge() {
        let mut last = false;
        let paused = [true, true, false, true, true, false, false, true];
        let edges: Vec<bool> = paused.iter().map(|&p| rising_edge(p, &mut last)).collect();
        assert_eq!(edges, [true, false, false, true, false, false, false, true]);
        assert!(last);
    }
}
