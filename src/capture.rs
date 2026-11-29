//! Background MJPEG capture + decode for the live preview.

use crate::v4l2::{Device, PIX_FMT_MJPEG};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// A decoded RGB8 frame.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Frames per second measured over the last second.
    pub fps: f32,
    pub decode_ms: f32,
    pub jpeg_kib: f32,
    pub sequence: u32,
}

pub enum Event {
    /// Streaming started with the negotiated size and frame rate.
    Started { width: u32, height: u32, fps: f32 },
    Frame(Picture, Stats),
    Error(String),
    Stopped,
}

pub fn decode_mjpeg(data: &[u8]) -> Result<Picture, String> {
    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(data), opts);
    let rgb = dec.decode().map_err(|e| format!("jpeg: {e:?}"))?;
    let info = dec.info().ok_or("jpeg: no header")?;
    Ok(Picture { width: info.width as usize, height: info.height as usize, rgb })
}

/// Handle to a running capture thread; stops it on drop.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Open `path`, stream MJPEG at `width`x`height`@`fps`, and call `sink` with events
    /// from the capture thread.
    pub fn start(path: PathBuf, width: u32, height: u32, fps: u32, mut sink: impl FnMut(Event) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("c40-capture".into())
            .spawn(move || {
                if let Err(e) = run(&path, width, height, fps, &flag, &mut sink) {
                    sink(Event::Error(e));
                }
                sink(Event::Stopped);
            })
            .expect("spawn capture thread");
        Self { stop, thread: Some(thread) }
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.halt();
    }
}

/// How often a running stream looks for a firmware update that wants the camera.
const UPDATE_CHECK: Duration = Duration::from_secs(1);

fn run(path: &PathBuf, width: u32, height: u32, fps: u32, stop: &AtomicBool, sink: &mut impl FnMut(Event)) -> Result<(), String> {
    // Held for the whole stream: no firmware update can take the camera while it runs,
    // and the stream can't start during one. An update that wants the camera holds the
    // marker meanwhile; the loop below sees that and ends the stream, which releases
    // this guard, so a forgotten preview (in a hidden window, say) never keeps an
    // update waiting for long.
    let _guard = crate::hid::camera_guard().map_err(|e| e.to_string())?;
    let dev = Device::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let fmt = dev.set_format(PIX_FMT_MJPEG, width, height).map_err(|e| match e.raw_os_error() {
        Some(libc::EBUSY) => "camera is in use by another application".to_string(),
        _ => format!("set format: {e}"),
    })?;
    let got_fps = dev.set_fps(fps).unwrap_or(0.0);
    let mut stream = dev.stream(4).map_err(|e| match e.raw_os_error() {
        Some(libc::EBUSY) => "camera is in use by another application".to_string(),
        _ => format!("start stream: {e}"),
    })?;
    sink(Event::Started { width: fmt.width, height: fmt.height, fps: got_fps });

    let mut window_start = Instant::now();
    let mut window_frames = 0u32;
    let mut stats = Stats::default();
    let mut timeouts = 0;
    let mut last_update_check = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        // A firmware update waits up to 20 s for the camera: give way well before that.
        if last_update_check.elapsed() >= UPDATE_CHECK {
            last_update_check = Instant::now();
            if crate::hid::update_in_progress() {
                return Err("preview paused: a firmware update is running".into());
            }
        }
        let frame = stream
            .next(250, |jpeg, seq| {
                let t = Instant::now();
                let pic = decode_mjpeg(jpeg);
                (pic, t.elapsed().as_secs_f32() * 1000.0, jpeg.len(), seq)
            })
            .map_err(|e| format!("capture: {e}"))?;
        let Some((pic, decode_ms, size, seq)) = frame else {
            timeouts += 1;
            if timeouts == 12 {
                sink(Event::Error("no frames from the camera for 3 s".into()));
            }
            continue;
        };
        timeouts = 0;
        window_frames += 1;
        let elapsed = window_start.elapsed().as_secs_f32();
        if elapsed >= 1.0 {
            stats.fps = window_frames as f32 / elapsed;
            window_frames = 0;
            window_start = Instant::now();
        }
        stats.decode_ms = decode_ms;
        stats.jpeg_kib = size as f32 / 1024.0;
        stats.sequence = seq;
        match pic {
            Ok(p) => sink(Event::Frame(p, stats)),
            Err(e) => sink(Event::Error(e)),
        }
    }
    Ok(())
}
