//! `c40ctl daemon`: keeps the camera in sync while you're logged in.
//!
//! - applies the start-up profile whenever the camera (re)connects
//! - optionally mirrors the system mic mute onto the HID mute-light report (off by
//!   default: firmware V1.0.0.0 ignores that report and lights only for its own mute)
//!
//! The camera's mute and mode buttons act inside the camera and send no HID reports
//! on V1.0.0.0, so there is nothing to forward from them.

use crate::camera::Camera;
use crate::hid::{self, Hid};
use crate::mute;
use crate::profile::{self, Outcome};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant, SystemTime};

pub struct Options {
    pub mute_light: bool,
    pub profile: bool,
    /// Also set the Off-Hook bit while muted (some UC firmwares only light mute in a "call").
    pub off_hook: bool,
    pub verbose: bool,
}

/// Mute-light options that can change while the daemon runs
/// (`~/.config/nuroum-c40/daemon.conf`, re-read whenever it changes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LightConfig {
    pub mute_light: bool,
    pub off_hook: bool,
}

impl LightConfig {
    pub fn path() -> PathBuf {
        profile::config_dir().join("daemon.conf")
    }

    /// Parse `key = on|off` lines; unknown keys are ignored, missing keys keep `self`.
    pub fn parse(mut self, text: &str) -> Self {
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((k, v)) = line.split_once('=') else { continue };
            let on = matches!(v.trim(), "on" | "true" | "yes" | "1");
            match k.trim() {
                "mute_light" => self.mute_light = on,
                "off_hook" => self.off_hook = on,
                _ => {}
            }
        }
        self
    }

    pub fn render(&self) -> String {
        let b = |v: bool| if v { "on" } else { "off" };
        format!(
            "# c40ctl daemon options; the daemon re-reads this file when it changes.\n\
             # mute_light: drive the HID mute-light report from the system mic mute\n\
             #   (firmware V1.0.0.0 ignores it; for re-testing after an update)\n\
             # off_hook: also set the \"in call\" bit while muted\n\
             mute_light = {}\noff_hook = {}\n",
            b(self.mute_light),
            b(self.off_hook)
        )
    }

    pub fn load() -> Option<Self> {
        fs::read_to_string(Self::path()).ok().map(|t| Self::default().parse(&t))
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let p = Self::path();
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        fs::write(&p, self.render()).map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(p)
    }
}

fn config_mtime() -> Option<SystemTime> {
    fs::metadata(LightConfig::path()).and_then(|m| m.modified()).ok()
}

fn log(msg: &str) {
    // journald adds timestamps when run as a service.
    eprintln!("{msg}");
}

fn apply_profile(verbose: bool) {
    let entries = match profile::load() {
        Ok(Some(e)) => e,
        Ok(None) => return,
        Err(e) => return log(&format!("profile: {e}")),
    };
    let mut cam = Camera::open(verbose);
    let (mut changed, mut unsupported) = (0, 0);
    for (name, outcome) in profile::apply(&mut cam, &entries) {
        match outcome {
            Outcome::Unchanged => {}
            Outcome::Changed { .. } => changed += 1,
            Outcome::Unsupported => unsupported += 1,
            Outcome::Failed(e) => log(&format!("profile: {name}: {}", e.lines().next().unwrap_or_default())),
        }
    }
    let skipped = if unsupported > 0 { format!(", {unsupported} not on this firmware") } else { String::new() };
    log(&format!("profile applied ({changed} setting(s) changed{skipped})"));
}

pub fn run(mut opts: Options) -> ! {
    let (tx, audio_events) = channel();
    mute::watch_audio(tx);
    let mut cfg_seen = config_mtime();
    if let Some(c) = LightConfig::load() {
        (opts.mute_light, opts.off_hook) = (c.mute_light, c.off_hook);
    }
    log(&format!("c40 daemon started (profile: {}, mute light: {})", opts.profile, opts.mute_light));

    let mut dev: Option<Hid> = None;
    let mut shown: Option<bool> = None;
    let mut refresh = true;
    let mut retry_light = false;
    loop {
        // (Re)connect.
        if dev.is_none() {
            let Some(path) = hid::find_node() else {
                if let Err(RecvTimeoutError::Disconnected) = audio_events.recv_timeout(Duration::from_secs(2)) {
                    std::thread::sleep(Duration::from_secs(2));
                }
                continue;
            };
            match Hid::open(&path) {
                Ok(mut h) => {
                    h.verbose = opts.verbose;
                    log(&format!("camera connected ({})", path.display()));
                    if opts.profile {
                        // Freshly plugged cameras need a moment before answering HID.
                        // After a firmware update, also wait for the updater to finish,
                        // and after one that didn't finish, for the camera to be
                        // replugged: nothing may be written to it until then.
                        std::thread::sleep(Duration::from_secs(3));
                        if hid::replug_pending() {
                            log("the last firmware update didn't finish: waiting until the camera has been replugged");
                        }
                        while hid::update_in_progress() || hid::replug_pending() {
                            std::thread::sleep(Duration::from_secs(2));
                        }
                        apply_profile(opts.verbose);
                    }
                    dev = Some(h);
                    shown = None;
                    refresh = true;
                }
                Err(e) => {
                    log(&format!("open {}: {e}", path.display()));
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            }
        }
        let h = dev.as_mut().expect("connected");

        // Pick up option changes.
        let mtime = config_mtime();
        if mtime != cfg_seen {
            cfg_seen = mtime;
            let c = LightConfig::load().unwrap_or_default();
            if (c.mute_light, c.off_hook) != (opts.mute_light, opts.off_hook) {
                log(&format!("options: mute light {}, off-hook {}", c.mute_light, c.off_hook));
                if opts.mute_light && !c.mute_light {
                    let _ = h.write_report(&mute::led_report(false, false));
                }
                (opts.mute_light, opts.off_hook) = (c.mute_light, c.off_hook);
                shown = None;
                refresh = true;
            }
        }

        // Mirror the mic mute state onto the light (retried after a firmware update, and
        // once the camera has been replugged after one that didn't finish).
        if retry_light && !hid::update_in_progress() && !hid::replug_pending() {
            retry_light = false;
            refresh = true;
        }
        if opts.mute_light && refresh {
            refresh = false;
            match mute::mic_muted() {
                Ok(m) if shown != Some(m) => match h.write_report(&mute::led_report(m, m && opts.off_hook)) {
                    Ok(()) => {
                        shown = Some(m);
                        if opts.verbose {
                            log(&format!("mute light {}", if m { "on" } else { "off" }));
                        }
                    }
                    // A firmware update is running, or the last one waits for a replug:
                    // keep the handle and try again after that.
                    Err(e) if e.kind() == std::io::ErrorKind::ResourceBusy || hid::replug_pending() => retry_light = true,
                    Err(e) => {
                        log(&format!("camera gone ({e})"));
                        dev = None;
                        continue;
                    }
                },
                Ok(_) => {}
                Err(e) => log(&format!("mic state: {e}")),
            }
        }

        // Drain camera input (this also notices an unplug) or wake on an audio change.
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            match h.read_report(Duration::from_millis(100)) {
                Ok(_) => {}
                Err(e) => {
                    log(&format!("camera disconnected ({e})"));
                    dev = None;
                    break;
                }
            }
            if audio_events.try_recv().is_ok() {
                refresh = true;
                break;
            }
        }
        // Coalesce bursts of PipeWire events into one pactl query.
        while let Ok(()) = audio_events.recv_timeout(Duration::from_millis(20)) {
            refresh = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_config_roundtrips_and_tolerates_junk() {
        let c = LightConfig { mute_light: true, off_hook: true };
        assert_eq!(LightConfig::default().parse(&c.render()), c);
        // Old files may still carry handle_button; it's ignored.
        let partial = LightConfig::default().parse("off_hook = on\nhandle_button = on\nnonsense\n");
        assert_eq!(partial, LightConfig { off_hook: true, ..LightConfig::default() });
    }
}
