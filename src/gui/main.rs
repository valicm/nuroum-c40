//! nuroum-c40 — desktop app (GTK 4 + libadwaita): live preview and settings for the
//! Nuroum C40.

mod app;
mod live;
mod preview;
mod ui;
mod worker;

use adw::prelude::*;
use app::Stage;
use gtk::{gio, glib};
use nuroum_c40::dfu::REPLUG_STEPS;
use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Tells the UI thread that a worker, the preview or the microphone watcher has news.
/// It never blocks.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Notice when a UI-thread panic stops the window during an install (see `main`).
const FROZEN_NOTICE: &str = "The app hit an internal error, but the camera's firmware update goes on. The app's window stops responding until the update has finished, then closes by itself. If your desktop says the app isn't responding, choose Wait, never Force Quit. Until then, don't unplug the camera or log out, and don't suspend, restart or power off the computer.";

/// Notice when the window has gone during an install (see `main`).
const CLOSED_NOTICE: &str = "The app's window has closed, but the camera's firmware update goes on in the background. Another notice says when it has ended. Until then, don't unplug the camera or log out, and don't suspend, restart or power off the computer.";

/// Notice once an install whose window has gone has ended.
const RESULT_UNKNOWN: &str = concat!("The app can't show its result. ", nuroum_c40::replug_steps!());

/// Show a desktop notification, for when the window can't (it has gone, or stopped
/// responding). Fire and forget: it never waits for `notify-send`, and ignores every
/// error, since it also runs in the panic hook, where nothing may panic or block.
fn notify(summary: &str, body: &str) {
    let child = Command::new("notify-send")
        .args(["-u", "critical", "-a", "Nuroum C40", summary, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // Reap it in the background, so it doesn't linger as a zombie while the app waits.
    if let Ok(mut child) = child {
        let _ = std::thread::Builder::new().name("c40-notify".into()).spawn(move || {
            let _ = child.wait();
        });
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: nuroum-c40 [--simulate-update] [--size WxH] [--page camera|audio|device|about] [--screenshot <file.png> [--selftest-stage confirm|progress|done]]\n\
         \n  --simulate-update  rehearse the firmware update flow against a simulated camera"
    );
    std::process::exit(2);
}

fn main() -> glib::ExitCode {
    let mut args = std::env::args().skip(1);
    let mut screenshot = None;
    let mut size = (1280, 800);
    let mut simulate = false;
    let mut stage = Stage::Prepared;
    let mut page = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--screenshot" => screenshot = Some(args.next().map(PathBuf::from).unwrap_or_else(|| usage())),
            "--simulate-update" => simulate = true,
            "--page" => page = Some(args.next().unwrap_or_else(|| usage())),
            "--selftest-stage" => {
                stage = match args.next().as_deref() {
                    Some("confirm") => Stage::Confirm,
                    Some("progress") => Stage::Progress,
                    Some("done") => Stage::Done,
                    _ => Stage::Prepared,
                }
            }
            "--size" => {
                let parsed = args.next().and_then(|v| {
                    let (w, h) = v.split_once('x')?;
                    Some((w.parse().ok()?, h.parse().ok()?))
                });
                size = parsed.unwrap_or(size);
            }
            _ => usage(),
        }
    }
    if stage != Stage::Prepared && !simulate {
        eprintln!("--selftest-stage needs --simulate-update: the self-test never drives a real install");
        std::process::exit(2);
    }
    let installing = Arc::new(AtomicBool::new(false));
    // A panic on the UI thread ends the whole process (the hook aborts it), and with it
    // an install in flight on the worker thread: let the install finish first. Not on the worker itself: its panic ends
    // the install, and the flag clears as it unwinds. Nothing here may panic, and
    // writes to a closed terminal fail: ignore them.
    let default_hook = std::panic::take_hook();
    let flag = installing.clone();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        // A panic on the main (UI) thread ends the process, below. A panic on any other
        // thread (the worker included) ends just that thread; holding it here could
        // keep a lock the UI needs until the update is over.
        if std::thread::current().name() != Some("main") {
            return;
        }
        // glib catches panics in the main loop's futures (where the app does most of
        // its work) and carries on, which would leave the app half-updated: end the
        // process here instead, whichever path panicked.
        if !flag.load(Ordering::SeqCst) {
            std::process::abort();
        }
        let _ = writeln!(std::io::stderr(), "nuroum-c40: a firmware update is running; waiting for it to finish…");
        // The window stops responding while this waits (its event loop is this thread),
        // and the desktop may offer to force it to quit, which would kill the update: say
        // so where the user sees it. stderr is lost when the app was started from a menu.
        notify("Firmware update still running", FROZEN_NOTICE);
        while flag.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(500));
        }
        // This panic now ends the app before it can show the result.
        let _ = writeln!(std::io::stderr(), "nuroum-c40: the update has ended, but its result can't be shown. {REPLUG_STEPS}");
        notify("Firmware update ended", RESULT_UNKNOWN);
        std::process::abort();
    }));

    // One app per user session: a second launch shows the first one's window. The
    // self-test and the rehearsal run on their own, beside a running app.
    let flags = if screenshot.is_some() || simulate { gio::ApplicationFlags::NON_UNIQUE } else { gio::ApplicationFlags::empty() };
    let gapp = adw::Application::builder().application_id(ui::APP_ID).flags(flags).build();
    let opts = RefCell::new(Some(ui::Options { screenshot, simulate, stage, size, page, installing: installing.clone() }));
    gapp.connect_activate(move |gapp| ui::activate(gapp, &opts));
    // The options above are this program's own, not GTK's.
    let result = gapp.run_with_args(&[std::env::args().next().unwrap_or_else(|| "nuroum-c40".into())]);

    // However the window went away, an install in flight must finish: the transfer, the
    // update lock and the sleep block all live in this process. Nothing here may panic
    // (eprintln! does when the terminal has gone away), or the process ends at once.
    if installing.load(Ordering::SeqCst) {
        let _ = writeln!(std::io::stderr(), "nuroum-c40: the window closed during a firmware update; waiting for the update to finish…");
        notify("Firmware update still running", CLOSED_NOTICE);
        while installing.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = writeln!(std::io::stderr(), "nuroum-c40: the update has ended, but its result can't be shown. {REPLUG_STEPS}");
        notify("Firmware update ended", RESULT_UNKNOWN);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_result_says_how_to_go_on() {
        assert!(RESULT_UNKNOWN.ends_with(REPLUG_STEPS));
    }
}
