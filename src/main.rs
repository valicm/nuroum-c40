//! c40ctl — command-line control for the Nuroum C40.

use nuroum_c40::camera::{self, Backend, Camera, EXTRA_GETS, SETTINGS, Setting, name_of, parse_value};
use nuroum_c40::capture::{Capture, Event};
use nuroum_c40::profile::{self, Outcome};
use nuroum_c40::{daemon, dfu, firmware, mute};
use nuroum_c40::hid::{self, Hid};
use nuroum_c40::v4l2::*;
use std::io::{self, Write};
use std::process::exit;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Vendor extension unit declared in the UVC descriptor (stalls every request on fw 0.10).
const XU_UNIT: u8 = 5;
const XU_GUID: &str = "c987a729-59d3-4569-8467-ff0849fc19e8";

fn die(msg: &str) -> ! {
    // A closed stderr must not turn this into a panic (exit 101, message lost).
    let _ = writeln!(io::stderr(), "error: {msg}");
    exit(1)
}

fn show(s: &Setting, cam: &mut Camera) -> String {
    match cam.read(s) {
        Ok(v) => name_of(s.choices, v),
        Err(e) if camera::is_unsupported(&e) => "- (not on this firmware)".to_string(),
        Err(e) => format!("? ({})", e.lines().next().unwrap_or_default()),
    }
}

fn cmd_status(all: bool, verbose: bool) {
    let mut cam = Camera::open(verbose);
    if let Some(info) = camera::device_info() {
        let fw = cam.device_version().map(|v| v.firmware).unwrap_or_else(|_| format!("USB rev {}", info.firmware));
        println!("  {} {} — serial {}, firmware {fw}", info.manufacturer.trim(), info.product.trim(), info.serial);
    }
    for s in SETTINGS {
        println!("  {:<15} {}", s.name, show(s, &mut cam));
    }
    if let Some(e) = cam.hid_error() {
        eprintln!("\nHID settings unavailable: {e}");
    }
    if all {
        println!("  -- extra read-only queries (sibling products) --");
        for (name, c, dst) in EXTRA_GETS {
            let r = cam.hid_get(*c, *dst).map(|x| x.to_string()).unwrap_or_else(|e| format!("? ({e})"));
            println!("  {name:<22} {r}");
        }
    }
}

fn cmd_list() {
    println!("settings (c40ctl set <name> <value>):");
    for s in SETTINGS {
        let vals = if s.choices.is_empty() {
            "<int>".to_string()
        } else {
            s.choices.iter().map(|c| c.0).collect::<Vec<_>>().join(" | ")
        };
        println!("  {:<15} {:<30} {}", s.name, vals, s.help);
    }
}

fn type_name(t: u32) -> &'static str {
    match t {
        CTRL_TYPE_INTEGER => "int",
        CTRL_TYPE_BOOLEAN => "bool",
        CTRL_TYPE_MENU => "menu",
        CTRL_TYPE_BUTTON => "button",
        CTRL_TYPE_INTEGER_MENU => "intmenu",
        _ => "other",
    }
}

fn cmd_probe() {
    // The extension-unit probe below sends requests; not during a firmware update.
    let _guard = hid::camera_guard().unwrap_or_else(|e| die(&e.to_string()));
    let cam = Camera::open(false);
    let dev = cam.video().unwrap_or_else(|e| die(&e));
    if let Ok(cap) = dev.querycap() {
        println!("video: driver={} card={} bus={}", cstr(&cap.driver), cstr(&cap.card), cstr(&cap.bus_info));
    }
    println!("\n== MJPEG modes ==");
    for m in dev.modes(PIX_FMT_MJPEG) {
        println!("  {}x{} @ {:?} fps", m.width, m.height, m.fps);
    }
    println!("\n== UVC controls exposed by uvcvideo ==");
    for c in dev.controls() {
        if c.ty == CTRL_TYPE_CTRL_CLASS {
            println!("[{}]", cstr(&c.name));
            continue;
        }
        let cur = dev.get_ctrl(c.id).map(|v| v.to_string()).unwrap_or_else(|e| format!("err({e})"));
        println!(
            "  0x{:08x} {:<26} {:<5} min={} max={} step={} def={} cur={}",
            c.id,
            cstr(&c.name),
            type_name(c.ty),
            c.minimum,
            c.maximum,
            c.step,
            c.default_value,
            cur
        );
        if c.ty == CTRL_TYPE_MENU || c.ty == CTRL_TYPE_INTEGER_MENU {
            for (i, n) in dev.menu(&c) {
                println!("      {i}: {n}");
            }
        }
    }

    println!("\n== UVC extension unit {XU_UNIT} {{{XU_GUID}}} ==");
    let mut answered = 0;
    for sel in 1..=16u8 {
        let Ok(info) = dev.xu_info(XU_UNIT, sel) else { continue };
        answered += 1;
        let len = dev.xu_len(XU_UNIT, sel).unwrap_or(0);
        print!("  sel {sel:>2} info=0x{info:02x} len={len}");
        if info & 1 != 0 && len > 0
            && let Ok(d) = dev.xu_get(XU_UNIT, sel, UVC_GET_CUR, len) {
                print!(" cur=[{}]", hid::hex(&d[..d.len().min(32)]));
            }
        println!();
    }
    if answered == 0 {
        println!("  no selector answers (firmware stalls XU requests; control goes through HID instead)");
    }

    println!("\n== vendor HID channel ==");
    match hid::find_node() {
        Some(p) => match Hid::open(&p) {
            Ok(_) => println!("  {}: accessible", p.display()),
            Err(e) => println!("  {}: {e} (see README, Install)", p.display()),
        },
        None => println!("  not found"),
    }
}

/// Capture for a few seconds and report frame rate / decode cost (no GUI needed).
fn cmd_bench(size: Option<&str>, fps: Option<&str>, secs: Option<&str>) {
    let (w, h) = size
        .and_then(|s| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .unwrap_or((1920, 1080));
    let fps: u32 = fps.and_then(|f| f.parse().ok()).unwrap_or(30);
    let secs: u64 = secs.and_then(|s| s.parse().ok()).unwrap_or(5);
    let path = camera::find_video_node().unwrap_or_else(|| die("C40 video node not found"));
    let (tx, rx) = mpsc::channel();
    let cap = Capture::start(path, w, h, fps, move |e| {
        let _ = tx.send(e);
    });
    let end = Instant::now() + Duration::from_secs(secs);
    let (mut frames, mut decode, mut first_seq, mut last) = (0u32, 0f32, None, None);
    let mut last_error = None;
    while Instant::now() < end {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Event::Started { width, height, fps }) => println!("streaming {width}x{height} @ {fps} fps requested"),
            Ok(Event::Frame(p, s)) => {
                frames += 1;
                decode += s.decode_ms;
                first_seq.get_or_insert(s.sequence);
                last = Some((p.width, p.height, s));
            }
            Ok(Event::Error(e)) => {
                eprintln!("capture error: {e}");
                last_error = Some(e);
            }
            Ok(Event::Stopped) => break,
            Err(_) => {}
        }
    }
    cap.stop();
    match last {
        Some((pw, ph, s)) => println!(
            "{frames} frames decoded ({pw}x{ph}), measured {:.1} fps, avg decode {:.1} ms, last JPEG {:.0} KiB, dropped {}",
            s.fps,
            decode / frames as f32,
            s.jpeg_kib,
            (s.sequence - first_seq.unwrap_or(0) + 1).saturating_sub(frames)
        ),
        None => die(&last_error.unwrap_or_else(|| "no frames received".into())),
    }
}

/// What `c40ctl firmware` says while a firmware update runs. The README tells users to
/// run it to see whether an update has ended, so it must say this in every phase of the
/// update, also while the camera restarts and has no HID node.
const UPDATE_IN_PROGRESS: &str = "a firmware update is in progress; don't unplug any camera until it has finished";

fn cmd_firmware(verbose: bool) {
    // A running update first: while its camera restarts it has no HID node, and "not
    // found" must not read as "the update has ended". (Its own record of an unfinished
    // update isn't looked at meanwhile: that is the running update's.)
    match hid::update_state() {
        hid::UpdateState::Running => die(UPDATE_IN_PROGRESS),
        hid::UpdateState::ReplugPending => die(hid::REPLUG_PENDING),
        hid::UpdateState::Clear => {}
    }
    let mut cam = Camera::open(verbose);
    if let Some(e) = cam.hid_error() {
        die(e);
    }
    let dev = cam.device_version().unwrap_or_else(|e| die(&format!("device info: {e}")));
    println!("camera:   {} (hardware {}, serial {})", dev.product, dev.hardware, dev.serial);
    println!("firmware: {}", dev.firmware);
    match firmware::latest_release() {
        Ok(r) => {
            println!("latest:   {} ({})", r.version, r.file_name);
            match firmware::is_newer(&r.version, &dev.firmware) {
                Some(true) => println!(
                    "\nAn update is available. Read the warnings in the README first, then:\n  \
                     c40ctl firmware install            # or Install\u{2026} on the app's Device page\n  \
                     c40ctl firmware install --simulate # rehearsal, nothing is sent to the camera\n\
                     The vendor's Windows or macOS app can install it too."
                ),
                Some(false) => println!("\nThe camera is up to date."),
                None => println!("\nCan't compare these version strings."),
            }
        }
        Err(e) => die(&e),
    }
}

fn cmd_firmware_verify(path: &std::path::Path) {
    let pkg = dfu::validate(path).unwrap_or_else(|e| die(&format!("invalid package: {e}")));
    println!("package:    {} ({:.1} MB)", pkg.path.display(), pkg.file_len as f64 / 1e6);
    println!("version:    {}", pkg.version.as_deref().unwrap_or("?"));
    println!("md5:        {}", hid::hex(&pkg.md5).replace(' ', ""));
    println!("archive:    CRC32 ok, updateAll.img ({:.1} MB)", pkg.image_len as f64 / 1e6);
    let parts: Vec<String> = pkg.partitions.iter().map(|p| format!("{} {} KiB", p.name, p.size / 1024)).collect();
    println!("partitions: all CRC32 ok — {}", parts.join(", "));
    let dry = dfu::dry_run(&pkg).unwrap_or_else(|e| die(&format!("dry run failed: {e}")));
    println!(
        "dry run:    {} frames (largest {} B, {:.1} MB on the wire), slices reassemble to the same MD5",
        dry.frames,
        dry.largest_frame,
        dry.bytes_on_wire as f64 / 1e6
    );
}

/// Shown before asking. The only text a c40ctl user is sure to read before the update,
/// so it carries the README's cautions for the time the update runs.
const INSTALL_WARNING: &str = "\
This sends the firmware to the camera (about 4 minutes); the camera then checks it,
installs it and restarts by itself (usually about a minute; this waits up to about
22 minutes for it).
  - Once sending has started, Ctrl+C and closing this terminal are ignored until it
    has finished (keep the terminal open to see the result). Logging out still stops
    it part-way: stay logged in. If the output stops moving, Ctrl+S may have paused
    this terminal: Ctrl+Q resumes it, and the update goes on meanwhile.
  - Close the apps that use the camera, its microphone or its speaker (calls,
    recorders, browser tabs) before you go on, and don't start calls or camera apps
    until it has finished.
  - If the camera is your default microphone or speaker, pick another one first: a
    call or a system sound that starts later would use it. Don't mute or unmute the
    sound until it has finished.
  - Don't unplug the camera. If it is plugged into a monitor or a dock, plug it
    straight into the computer first: some cut USB power when the screen sleeps.
  - Keep the computer on mains power with its lid open, and don't suspend, restart
    or power it off until it has finished: the updater blocks sleep where it can,
    but it can't block everything.
  - Losing power while the camera writes its flash can permanently break it.
  - Don't run this as root (sudo).
This updater is experimental: it has not updated a camera yet.";

/// The update refuses to run as root (`dfu::run_update`), with this text. Said before
/// anything is downloaded or asked.
use dfu::ROOT_REFUSED;

/// Print without ever panicking: a closed terminal or pipe must not kill an update.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// Does a camera running `current` already have `latest`, or a newer version? Only
/// then is there nothing to install. Versions that can't be compared don't count.
fn up_to_date(current: &str, latest: &str) -> bool {
    firmware::is_newer(latest, current) == Some(false)
}

/// Refusal before asking when several C40s are connected: the update must know which
/// one it flashes.
const MORE_THAN_ONE: &str = "more than one C40 is connected; unplug the others before updating";

/// Why `firmware install` refuses before it asks, if it does. `update_camera` checks all
/// of this again; here it avoids a pointless prompt. The order is the update's own:
/// - a running update first, whatever else is seen: its camera may be in the middle of
///   the transfer or restarting (with no HID node), and must not be unplugged. Its own
///   record of an unfinished update, written before its transfer, must not turn into
///   "unplug the camera" meanwhile;
/// - then an earlier update that didn't finish: its camera must be replugged before
///   anything else is done with it, a new update included;
/// - then the camera count. No camera at all isn't refused here: reading the version
///   then fails, saying why.
fn refusal_before_asking(update_running: bool, replug_pending: bool, cameras: usize) -> Option<&'static str> {
    if update_running {
        Some(hid::ANOTHER_UPDATE)
    } else if replug_pending {
        Some(hid::REPLUG_PENDING)
    } else if cameras > 1 {
        Some(MORE_THAN_ONE)
    } else {
        None
    }
}

/// How much longer a real update may wait for the camera once it has said that the
/// camera is slow ([`dfu::Progress::Slow`]): the grace period, then the extension for a
/// camera that is between two states at its end.
fn slow_wait(plan: &dfu::Plan) -> Duration {
    plan.grace + plan.extension
}

/// What to run to go on when the computer can't be kept from sleeping. A rehearsal
/// stays a rehearsal: its hint keeps `--simulate`.
fn sleep_hint(simulate: bool) -> &'static str {
    if simulate {
        "The real update would stop here too. To finish the rehearsal anyway: c40ctl firmware install --simulate --allow-sleep"
    } else {
        "To go ahead anyway: c40ctl firmware install --allow-sleep"
    }
}

/// Shows an update's progress from a thread of its own.
///
/// The update calls its progress callback from inside the paced slice loop, where
/// nothing may wait: no slice goes out while the callback blocks, and the camera sits
/// in update mode with part of the file. So the callback ([`ProgressDisplay::queue`])
/// only hands the value over, through an unbounded channel, which never blocks. If the
/// terminal stops taking output (Ctrl+S, Scroll Lock), only the display thread waits;
/// the transfer goes on. Write errors (the terminal was closed) are ignored.
struct ProgressDisplay<W> {
    tx: mpsc::Sender<dfu::Progress>,
    thread: JoinHandle<W>,
}

impl<W: Write + Send + 'static> ProgressDisplay<W> {
    /// `more`: how much longer the update may wait for a slow camera, if known
    /// ([`slow_wait`]).
    fn start(mut out: W, more: Option<Duration>) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new().name("progress".into()).spawn(move || {
            show_progress(rx, &mut out, more);
            out
        })?;
        Ok(Self { tx, thread })
    }

    /// The update's progress callback: returns at once.
    fn queue(&self, p: dfu::Progress) {
        let _ = self.tx.send(p);
    }

    /// Once the update has returned: wait until everything queued has been shown, so
    /// the result comes after it. Gives the output back (`None` if the thread died).
    fn finish(self) -> Option<W> {
        drop(self.tx);
        self.thread.join().ok()
    }
}

/// Write each progress value as it arrives, until the sender is dropped.
fn show_progress(rx: mpsc::Receiver<dfu::Progress>, out: &mut dyn Write, more: Option<Duration>) {
    let mut last_pct = usize::MAX;
    // "sending NN%" is rewritten in place, so its line is left open.
    let mut open_line = false;
    // The computer is kept awake, unless a notice says it couldn't be.
    let mut awake = true;
    for p in rx {
        let line = match p {
            dfu::Progress::Sending { sent, total } => {
                let pct = sent * 100 / total.max(1);
                if pct != last_pct {
                    last_pct = pct;
                    open_line = true;
                    let _ = write!(out, "\rsending {pct:3}%").and_then(|_| out.flush());
                }
                continue;
            }
            dfu::Progress::Starting => "starting…".to_string(),
            dfu::Progress::SleepNotBlocked => {
                awake = false;
                "WARNING: the computer can't be kept from sleeping. Keep it awake, on power and with its lid open, and stay logged in, until this has finished.".to_string()
            }
            dfu::Progress::Verifying => "the camera is checking the file…".to_string(),
            dfu::Progress::Restarting => "the camera is installing the update and restarting…".to_string(),
            dfu::Progress::Slow => slow_notice(awake, more),
        };
        let end_sending = if std::mem::take(&mut open_line) { "\n" } else { "" };
        let _ = writeln!(out, "{end_sending}{line}").and_then(|_| out.flush());
    }
    if open_line {
        let _ = writeln!(out);
    }
    let _ = out.flush();
}

/// The one-line notice for a camera that takes longer than expected to come back. The
/// update keeps waiting and keeps everything it holds. Its sleep block doesn't stop a
/// suspend, restart or power-off that the user asks for on every system, hence the
/// "don't".
fn slow_notice(awake: bool, more: Option<Duration>) -> String {
    let more = more.map(|m| format!(", up to {} more minutes", m.as_secs().div_ceil(60))).unwrap_or_default();
    let what_to_do = if awake {
        "The computer is still kept awake. Leave the camera plugged in, stay logged in, and don't suspend, restart or power off the computer."
    } else {
        "Keep the computer awake (don't suspend, restart or power it off), leave the camera plugged in and stay logged in."
    };
    format!("the camera is taking longer than expected to come back; still waiting for it{more}. {what_to_do}")
}

fn cmd_firmware_install(simulate: bool, allow_sleep: bool) {
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        die(ROOT_REFUSED);
    }
    let release = firmware::latest_release().unwrap_or_else(|e| die(&e));
    say!("latest firmware: {}", release.version);
    let (pkg, _) = dfu::prepare(&release).unwrap_or_else(|e| die(&format!("can't prepare the update: {e}")));
    say!("package verified: {:.1} MB, all checksums ok", pkg.file_len as f64 / 1e6);

    if simulate {
        say!("SIMULATION: nothing is sent to the camera and no lock is taken.");
    } else {
        // See refusal_before_asking for the order. The record of an unfinished update is
        // only looked at when no update runs: a running one has written its own.
        let state = hid::update_state();
        let (running, pending) = (state == hid::UpdateState::Running, state == hid::UpdateState::ReplugPending);
        if let Some(why) = refusal_before_asking(running, pending, hid::find_nodes().len()) {
            die(why);
        }
        let dev = Camera::open(false).device_version().unwrap_or_else(|e| {
            // An update that started since the check above: say so, with its warning.
            if hid::update_in_progress() {
                die(hid::ANOTHER_UPDATE);
            }
            die(&format!("can't read the camera's version: {e}"))
        });
        if let Err(why) = dfu::check_update(&dev, &release.version) {
            // Only a camera that already has this version (or a newer one) has nothing
            // to install; any other refusal is an error.
            if up_to_date(&dev.firmware, &release.version) {
                say!("Nothing to install: the camera already has {} (the latest release is {}).", dev.firmware, release.version);
                return;
            }
            die(&format!("the update can't be installed: {why}; nothing was sent"));
        }
        say!("camera firmware: {}\n\n{INSTALL_WARNING}\n", dev.firmware);
        if allow_sleep {
            say!("--allow-sleep: if the computer can't be kept from sleeping, the update goes ahead anyway; then keep it awake yourself.\n");
        }
        let _ = write!(io::stdout(), "Type 'install' to continue: ");
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let _ = io::stdin().read_line(&mut answer);
        if answer.trim() != "install" {
            die("cancelled; nothing was sent");
        }
    }

    // The rehearsal's extra wait is shorter, and not public.
    let more = (!simulate).then(|| slow_wait(&dfu::Plan::default()));
    let display = ProgressDisplay::start(io::stdout(), more).unwrap_or_else(|e| die(&format!("can't show the update's progress ({e}); nothing was sent")));
    let mut queue = |p| display.queue(p);
    let opts = dfu::UpdateOptions { allow_sleep };
    let result = if simulate { dfu::simulate_update(&pkg, &opts, &mut queue) } else { dfu::update_camera(&pkg, &opts, &mut queue) };
    // The update has ended and let go of the camera, the sleep block and the signals. A
    // stopped terminal can now only delay what follows.
    display.finish();
    match result {
        Ok(v) if simulate => say!("simulation finished: the simulated camera came back with {v}"),
        Ok(v) => say!("done: the camera now runs {v}"),
        Err(e) if e.kind == dfu::Failure::SleepNotBlocked => {
            let _ = writeln!(io::stderr(), "{e}\n{}", sleep_hint(simulate));
            exit(1)
        }
        // Every other failure is printed as it comes: its message says what it means for
        // the camera and what to do. NeedsReplug and Uncertain end with the replug steps
        // (dfu::REPLUG_STEPS). NotApplied (the camera confirmed the file, was seen
        // restarting and came back steadily with the version it had before) says that it
        // works as before and is safe to use and to update again. All are failures, so the
        // status is 1.
        Err(e) => die(&e.message),
    }
}

fn cmd_profile_save(verbose: bool) {
    let mut cam = Camera::open(verbose);
    let (entries, errors) = profile::capture(&mut cam);
    for e in &errors {
        eprintln!("skipped {e}");
    }
    if entries.is_empty() {
        die("nothing to save");
    }
    let path = profile::store(&entries).unwrap_or_else(|e| die(&e));
    print!("saved {}:\n{}", path.display(), profile::render(&entries));
}

fn cmd_profile_apply(verbose: bool) {
    let entries = match profile::load() {
        Ok(Some(e)) => e,
        Ok(None) => die(&format!("no profile at {}", profile::path().display())),
        Err(e) => die(&e),
    };
    let mut cam = Camera::open(verbose);
    for (name, outcome) in profile::apply(&mut cam, &entries) {
        let s = camera::setting(name).expect("profile settings exist");
        let want = entries.iter().find(|(e, _)| e.name == name).map(|(_, v)| name_of(s.choices, *v)).unwrap_or_default();
        match outcome {
            Outcome::Unchanged => println!("  {name:<14} {want} (unchanged)"),
            Outcome::Changed { from } => println!("  {name:<14} {} -> {want}", name_of(s.choices, from)),
            Outcome::Unsupported => println!("  {name:<14} {want} (skipped: not on this firmware)"),
            Outcome::Failed(e) => println!("  {name:<14} failed: {}", e.lines().next().unwrap_or_default()),
        }
    }
}

fn cmd_events() {
    let path = hid::find_node().unwrap_or_else(|| die("C40 HID interface not found"));
    let mut h = Hid::open(&path).unwrap_or_else(|e| die(&format!("open {}: {e}", path.display())));
    eprintln!("listening on {} — press buttons on the camera or remote (Ctrl+C to stop)", path.display());
    loop {
        match h.read_report(Duration::from_secs(1)) {
            Ok(Some(r)) if r.first() != Some(&hid::REPORT_ID) => {
                let buttons = mute::decode_input(&r);
                let mic = mute::mic_muted().map(|m| if m { "muted" } else { "live" }).unwrap_or("?");
                println!("report [{}]  pressed {:?}  (system mic: {mic})", hid::hex(&r), buttons);
            }
            Ok(_) => {}
            Err(e) => die(&format!("camera disconnected: {e}")),
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "c40ctl - Nuroum C40 control for Linux

usage:
  c40ctl status [--all]        show current settings (--all: also probe extra queries)
  c40ctl get <setting>         read one setting
  c40ctl set <setting> <value> change a setting
  c40ctl reset-audio           restore mic noise/reverb/echo defaults
  c40ctl list                  list settings and values
  c40ctl probe                 dump video modes, UVC controls, extension unit, HID access
  c40ctl bench [WxH] [fps] [s] capture test: frame rate and decode time
  c40ctl firmware              compare camera firmware with the vendor's latest
  c40ctl firmware prepare      download + validate the latest package, dry-run the update
  c40ctl firmware verify <zip> validate a local package and dry-run it (nothing is flashed)
  c40ctl firmware install [--allow-sleep]   install the latest firmware (asks first)
  c40ctl firmware install --simulate [--allow-sleep]   rehearse it against a simulated camera
  c40ctl profile save|show|apply  start-up profile (~/.config/nuroum-c40/profile.conf)
  c40ctl mute-light on|off [--off-hook]  drive the mute light directly
  c40ctl events                print button presses from the camera
  c40ctl daemon [--no-profile] [--mute-light [--off-hook]]
                               apply the start-up profile on connect; optionally drive
                               the HID mute light (ignored by firmware V1.0.0.0)

options:
  -v                           print raw HID frames"
    );
    exit(2)
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let verbose = args.iter().any(|a| a == "-v");
    args.retain(|a| a != "-v");
    let find = |name: &str| camera::setting(name).unwrap_or_else(|| die(&format!("unknown setting '{name}' (try: c40ctl list)")));
    let hid_only = |s: &Setting| matches!(s.backend, Backend::Hid { .. } | Backend::Mode);

    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] | ["status"] => cmd_status(false, verbose),
        ["status", "--all"] => cmd_status(true, verbose),
        ["list"] => cmd_list(),
        ["probe"] => cmd_probe(),
        ["bench", rest @ ..] if rest.len() <= 3 => cmd_bench(rest.first().copied(), rest.get(1).copied(), rest.get(2).copied()),
        ["get", name] => {
            let s = find(name);
            let mut cam = Camera::open(verbose);
            match cam.read(s) {
                Ok(v) => println!("{}", name_of(s.choices, v)),
                Err(e) => die(&e),
            }
        }
        ["set", name, value] => {
            let s = find(name);
            let v = parse_value(s, value).unwrap_or_else(|e| die(&e));
            let mut cam = Camera::open(verbose);
            if let (true, Some(e)) = (hid_only(s), cam.hid_error()) {
                die(e);
            }
            match cam.write(s, v) {
                Ok(()) => println!("{name} = {}", name_of(s.choices, v)),
                Err(e) => die(&e),
            }
        }
        ["reset-audio"] => match Camera::open(verbose).reset_audio() {
            Ok(()) => println!("audio algorithm parameters reset"),
            Err(e) => die(&e),
        },
        ["firmware"] => cmd_firmware(verbose),
        ["firmware", "prepare"] => {
            let r = firmware::latest_release().unwrap_or_else(|e| die(&e));
            println!("downloading {} …", r.file_name);
            let (pkg, _) = dfu::prepare(&r).unwrap_or_else(|e| die(&format!("can't prepare the update: {e}")));
            cmd_firmware_verify(&pkg.path);
        }
        ["firmware", "verify", file] => cmd_firmware_verify(std::path::Path::new(file)),
        ["firmware", "install", flags @ ..] => {
            if let Some(f) = flags.iter().find(|f| !["--simulate", "--allow-sleep"].contains(f)) {
                die(&format!("unknown option {f}"));
            }
            cmd_firmware_install(flags.contains(&"--simulate"), flags.contains(&"--allow-sleep"))
        }
        ["profile", "save"] => cmd_profile_save(verbose),
        ["profile", "show"] => match profile::load() {
            Ok(Some(e)) => print!("# {}\n{}", profile::path().display(), profile::render(&e)),
            Ok(None) => println!("no profile yet ({}); create one with `c40ctl profile save`", profile::path().display()),
            Err(e) => die(&e),
        },
        ["profile", "apply"] => cmd_profile_apply(verbose),
        ["mute-light", state, flags @ ..] if flags.iter().all(|f| *f == "--off-hook") => {
            let on = match *state {
                "on" => true,
                "off" => false,
                _ => usage(),
            };
            let path = hid::find_node().unwrap_or_else(|| die("C40 HID interface not found"));
            let mut h = Hid::open(&path).unwrap_or_else(|e| die(&format!("open {}: {e}", path.display())));
            h.verbose = verbose;
            h.write_report(&mute::led_report(on, on && !flags.is_empty())).unwrap_or_else(|e| die(&e.to_string()));
        }
        ["events"] => cmd_events(),
        ["daemon", flags @ ..] => {
            let known = ["--mute-light", "--no-profile", "--off-hook"];
            if let Some(f) = flags.iter().find(|f| !known.contains(f)) {
                die(&format!("unknown daemon option {f}"));
            }
            daemon::run(daemon::Options {
                mute_light: flags.contains(&"--mute-light"),
                profile: !flags.contains(&"--no-profile"),
                off_hook: flags.contains(&"--off-hook"),
                verbose,
            })
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    // Nothing here touches a camera, a lock or the terminal.
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A terminal whose output was stopped with Ctrl+S: its first write waits until
    /// `resume` sends (Ctrl+Q). At most 5 s, so that a display that holds the transfer
    /// up fails the test instead of hanging it.
    struct StoppedTerminal {
        resume: mpsc::Receiver<()>,
        stopped: bool,
        shown: Arc<AtomicBool>,
        text: Vec<u8>,
    }

    impl Write for StoppedTerminal {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.stopped) {
                let _ = self.resume.recv_timeout(Duration::from_secs(5));
            }
            self.shown.store(true, Ordering::SeqCst);
            self.text.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_stopped_terminal_never_holds_up_the_transfer() {
        let (resume, resumed) = mpsc::channel();
        let shown = Arc::new(AtomicBool::new(false));
        let terminal = StoppedTerminal { resume: resumed, stopped: true, shown: shown.clone(), text: Vec::new() };
        let display = ProgressDisplay::start(terminal, None).unwrap();
        // Five progress reports' worth of slices, sent as fast as the camera takes them.
        let data: Vec<u8> = (0..dfu::SLICE_SIZE * 64 * 5).map(|i| (i % 251) as u8).collect();
        let fast = dfu::Timing {
            slice_interval: Duration::ZERO,
            min_gap: Duration::ZERO,
            after_enter: Duration::ZERO,
            after_block_info: Duration::ZERO,
            ..dfu::Timing::default()
        };
        let mut camera = dfu::SimulatedCamera::default();
        let r = dfu::install(&mut camera, &data, &dfu::md5(&data), &fast, &mut |p| display.queue(p));
        // The whole file went out, and the verdict came back, while nothing could be shown.
        assert_eq!(r, Ok(()));
        assert_eq!(camera.received(), &data[..]);
        assert!(!shown.load(Ordering::SeqCst), "the transfer waited for the terminal");
        let _ = resume.send(());
        let text = String::from_utf8(display.finish().unwrap().text).unwrap();
        assert_eq!(
            text,
            "starting…\n\rsending  20%\rsending  40%\rsending  60%\rsending  80%\rsending 100%\nthe camera is checking the file…\n"
        );
    }

    #[test]
    fn an_interrupted_transfer_leaves_no_line_open() {
        let display = ProgressDisplay::start(Vec::new(), None).unwrap();
        display.queue(dfu::Progress::Starting);
        display.queue(dfu::Progress::Sending { sent: 64, total: 640 });
        display.queue(dfu::Progress::Sending { sent: 70, total: 640 });
        let text = String::from_utf8(display.finish().unwrap()).unwrap();
        // The same percentage is shown once, and the error that follows gets a line of its own.
        assert_eq!(text, "starting…\n\rsending  10%\n");
    }

    #[test]
    fn the_slow_notice_is_one_line_and_says_whether_the_computer_is_kept_awake() {
        // The grace period (10 minutes), then up to 3 more for a camera between two states.
        let more = Some(slow_wait(&dfu::Plan::default()));
        let display = ProgressDisplay::start(Vec::new(), more).unwrap();
        display.queue(dfu::Progress::Restarting);
        display.queue(dfu::Progress::Slow);
        let text = String::from_utf8(display.finish().unwrap()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[1].contains("up to 13 more minutes") && lines[1].contains("still kept awake"), "{text}");
        assert!(lines[1].contains("plugged in") && lines[1].contains("logged in"), "{text}");
        // The sleep block doesn't stop the user's own suspend on every system.
        assert!(lines[1].contains("don't suspend, restart or power off the computer"), "{text}");

        // With --allow-sleep and no sleep block, it must not claim the computer is kept awake.
        let display = ProgressDisplay::start(Vec::new(), None).unwrap();
        display.queue(dfu::Progress::SleepNotBlocked);
        display.queue(dfu::Progress::Slow);
        let text = String::from_utf8(display.finish().unwrap()).unwrap();
        let slow = text.lines().last().unwrap();
        assert!(!slow.contains("still kept awake") && slow.contains("Keep the computer awake"), "{text}");
        assert!(slow.contains("don't suspend, restart or power it off"), "{text}");
        assert!(!slow.contains("minutes"), "the rehearsal's wait isn't known here: {text}");
    }

    #[test]
    fn the_slow_wait_covers_the_grace_period_and_the_extension() {
        let plan = dfu::Plan::default();
        assert_eq!(slow_wait(&plan), Duration::from_secs(13 * 60));
        let plan = dfu::Plan { grace: Duration::from_secs(60), extension: Duration::from_secs(30), ..plan };
        assert_eq!(slow_wait(&plan), Duration::from_secs(90));
    }

    #[test]
    fn a_running_update_is_reported_before_anything_else_is_refused() {
        for cameras in 0..=3 {
            // Whatever the cameras look like: the one being updated may be restarting
            // (no node), and a running update has a record of its own.
            assert_eq!(refusal_before_asking(true, false, cameras), Some(hid::ANOTHER_UPDATE), "{cameras} cameras");
            assert_eq!(refusal_before_asking(true, true, cameras), Some(hid::ANOTHER_UPDATE), "{cameras} cameras");
            // Then an update that didn't finish: its camera must be replugged first.
            assert_eq!(refusal_before_asking(false, true, cameras), Some(hid::REPLUG_PENDING), "{cameras} cameras");
        }
        assert_eq!(refusal_before_asking(false, false, 2), Some(MORE_THAN_ONE));
        assert_eq!(refusal_before_asking(false, false, 3), Some(MORE_THAN_ONE));
        assert_eq!(refusal_before_asking(false, false, 1), None);
        // No camera: reading its version fails next, saying why.
        assert_eq!(refusal_before_asking(false, false, 0), None);
        // The refusals say what matters most: don't unplug during an update, and how to
        // replug after one that didn't finish.
        assert!(hid::ANOTHER_UPDATE.contains("don't unplug"));
        assert!(hid::REPLUG_PENDING.ends_with(dfu::REPLUG_STEPS));
        assert!(UPDATE_IN_PROGRESS.starts_with("a firmware update is in progress") && UPDATE_IN_PROGRESS.contains("don't unplug"));
    }

    #[test]
    fn the_install_warning_gives_every_caution_for_the_time_the_update_runs() {
        // Its lines are wrapped: compare words, not line breaks.
        let text = INSTALL_WARNING.split_whitespace().collect::<Vec<_>>().join(" ");
        for caution in [
            "don't start calls or camera apps until it has finished",
            "If the camera is your default microphone or speaker, pick another one first",
            "Don't mute or unmute the sound until it has finished",
            "Don't unplug the camera",
            "plug it straight into the computer",
            "Keep the computer on mains power with its lid open",
            "don't suspend, restart or power it off until it has finished",
            "stay logged in",
            "Don't run this as root",
        ] {
            assert!(text.contains(caution), "missing: {caution}\n{text}");
        }
        // It must not promise that the computer can't sleep: a suspend the user asks for
        // gets through before systemd 257, and the battery's critical action always does.
        assert!(!text.contains("it is kept from sleeping"), "{text}");
    }

    #[test]
    fn a_rehearsal_only_ever_points_to_another_rehearsal() {
        assert!(sleep_hint(true).contains("c40ctl firmware install --simulate --allow-sleep"), "{}", sleep_hint(true));
        assert!(!sleep_hint(false).contains("--simulate"));
        assert!(sleep_hint(false).contains("c40ctl firmware install --allow-sleep"));
    }

    #[test]
    fn only_a_camera_that_is_up_to_date_has_nothing_to_install() {
        assert!(up_to_date("V1.100.1.5.R.250605", "V1.100.1.5.R.250605"));
        assert!(up_to_date("V1.100.1.6.R.250801", "V1.100.1.5.R.250605"));
        assert!(!up_to_date("V1.0.0.0.R.221114", "V1.100.1.5.R.250605"));
        // Versions that can't be compared are a refusal (status 1), not "nothing to install".
        assert!(!up_to_date("V1.100.1.5.B.250101", "V1.100.1.5.R.250605"));
        assert!(!up_to_date("V1.100.1.R.250605", "V1.100.1.5.R.250605"));
        assert!(!up_to_date("", "V1.100.1.5.R.250605"));
    }
}
