//! Live preview: runs a capture thread and hands the newest frame to the UI.

use crate::Wake;
use gtk::prelude::Cast;
use gtk::{gdk, glib};
use nuroum_c40::capture::{Capture, Event, Stats};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Stopped,
    Starting,
    Streaming { width: u32, height: u32 },
}

/// A decoded frame as the capture thread leaves it: width, height and RGB8 pixels.
type Frame = (usize, usize, glib::Bytes);

#[derive(Default)]
struct Shared {
    /// Newest decoded frame the UI hasn't taken yet.
    frame: Option<Frame>,
    stats: Stats,
    state: Option<State>,
    error: Option<String>,
    frames: u64,
}

pub struct Preview {
    shared: Arc<Mutex<Shared>>,
    capture: Option<Capture>,
    /// The newest frame, ready to draw; None while there is none to show.
    pub texture: Option<gdk::Texture>,
    /// Counts changes of `texture`, so the UI redraws only when there is a new one.
    pub generation: u64,
    pub state: State,
    pub stats: Stats,
    pub error: Option<String>,
    pub frames: u64,
}

impl Preview {
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            capture: None,
            texture: None,
            generation: 0,
            state: State::Stopped,
            stats: Stats::default(),
            error: None,
            frames: 0,
        }
    }

    pub fn start(&mut self, wake: &Wake, path: PathBuf, width: u32, height: u32, fps: u32) {
        self.stop();
        *self.shared.lock().unwrap() = Shared { state: Some(State::Starting), ..Default::default() };
        self.state = State::Starting;
        self.error = None;
        let shared = self.shared.clone();
        let wake = wake.clone();
        self.capture = Some(Capture::start(path, width, height, fps, move |ev| {
            let mut s = shared.lock().unwrap();
            match ev {
                Event::Started { width, height, .. } => s.state = Some(State::Streaming { width, height }),
                Event::Frame(p, stats) => {
                    // Wraps the pixels without copying them; a frame the UI hasn't
                    // taken yet is simply replaced.
                    s.frame = Some((p.width, p.height, glib::Bytes::from_owned(p.rgb)));
                    s.stats = stats;
                    s.frames += 1;
                    s.error = None;
                }
                Event::Error(e) => s.error = Some(e),
                Event::Stopped => s.state = Some(State::Stopped),
            }
            drop(s);
            wake();
        }));
    }

    pub fn stop(&mut self) {
        if let Some(c) = self.capture.take() {
            c.stop();
        }
        self.state = State::Stopped;
        if self.texture.take().is_some() {
            self.generation += 1;
        }
    }

    pub fn is_streaming(&self) -> bool {
        matches!(self.state, State::Streaming { .. }) && self.frames > 0
    }

    /// Pull the newest frame and state from the capture thread.
    pub fn poll(&mut self) {
        let mut s = self.shared.lock().unwrap();
        if let Some(state) = s.state.take() {
            self.state = state;
        }
        self.stats = s.stats;
        self.error.clone_from(&s.error);
        self.frames = s.frames;
        let frame = s.frame.take();
        drop(s);
        // A frame that arrived after stop() belongs to the stopped capture.
        if let Some((w, h, rgb)) = frame
            && self.capture.is_some()
        {
            let texture = gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8, &rgb, w * 3);
            self.texture = Some(texture.upcast());
            self.generation += 1;
        }
        if self.state == State::Stopped {
            self.capture = None;
        }
    }
}
