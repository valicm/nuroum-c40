//! Live system microphone mute state for the Microphone section.
//!
//! (The camera's own buttons send nothing the app could show: on firmware V1.0.0.0
//! only volume up/down produce HID reports, and the desktop already handles those.)

use crate::Wake;
use nuroum_c40::mute;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub struct Live {
    pub mic_muted: Option<bool>,
}

pub fn spawn(wake: Wake) -> Arc<Mutex<Live>> {
    let live = Arc::new(Mutex::new(Live::default()));
    let (tx, rx) = channel();
    mute::watch_audio(tx);
    let state = live.clone();
    thread::Builder::new()
        .name("c40-mic".into())
        .spawn(move || {
            loop {
                let m = mute::mic_muted().ok();
                state.lock().unwrap().mic_muted = m;
                wake();
                if rx.recv().is_err() {
                    return;
                }
                // Coalesce bursts of PipeWire events.
                while rx.recv_timeout(Duration::from_millis(30)).is_ok() {}
            }
        })
        .expect("spawn mic watcher");
    live
}
