//! Minimal V4L2 + uvcvideo ioctl bindings (just what we need, no bindgen).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

// ---- ioctl number helpers (asm-generic layout, x86_64/aarch64) ----
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;
const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32) as libc::c_ulong
}
const fn iowr<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_READ | IOC_WRITE, ty, nr, size_of::<T>())
}
const fn ior<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_READ, ty, nr, size_of::<T>())
}

// ---- structs ----
#[repr(C)]
#[derive(Default)]
pub struct Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
pub struct QueryExtCtrl {
    pub id: u32,
    pub ty: u32,
    pub name: [u8; 32],
    pub minimum: i64,
    pub maximum: i64,
    pub step: u64,
    pub default_value: i64,
    pub flags: u32,
    pub elem_size: u32,
    pub elems: u32,
    pub nr_of_dims: u32,
    pub dims: [u32; 4],
    pub reserved: [u32; 32],
}

#[repr(C, packed)]
pub struct QueryMenu {
    pub id: u32,
    pub index: u32,
    pub name: [u8; 32], // union { name[32]; s64 value; }
    pub reserved: u32,
}

#[repr(C)]
pub struct Control {
    pub id: u32,
    pub value: i32,
}

#[repr(C)]
pub struct XuQuery {
    pub unit: u8,
    pub selector: u8,
    pub query: u8,
    pub size: u16,
    pub data: *mut u8,
}

const _: () = assert!(size_of::<Capability>() == 104);
const _: () = assert!(size_of::<QueryExtCtrl>() == 232);
const _: () = assert!(size_of::<QueryMenu>() == 44);
const _: () = assert!(size_of::<XuQuery>() == 16);

const VIDIOC_QUERYCAP: libc::c_ulong = ior::<Capability>(b'V', 0);
const VIDIOC_G_CTRL: libc::c_ulong = iowr::<Control>(b'V', 27);
const VIDIOC_S_CTRL: libc::c_ulong = iowr::<Control>(b'V', 28);
const VIDIOC_QUERYMENU: libc::c_ulong = iowr::<QueryMenu>(b'V', 37);
const VIDIOC_QUERY_EXT_CTRL: libc::c_ulong = iowr::<QueryExtCtrl>(b'V', 103);
const UVCIOC_CTRL_QUERY: libc::c_ulong = iowr::<XuQuery>(b'u', 0x21);

pub const CTRL_FLAG_NEXT_CTRL: u32 = 0x8000_0000;
pub const CTRL_FLAG_NEXT_COMPOUND: u32 = 0x4000_0000;

pub const CTRL_TYPE_INTEGER: u32 = 1;
pub const CTRL_TYPE_BOOLEAN: u32 = 2;
pub const CTRL_TYPE_MENU: u32 = 3;
pub const CTRL_TYPE_BUTTON: u32 = 4;
pub const CTRL_TYPE_CTRL_CLASS: u32 = 6;
pub const CTRL_TYPE_INTEGER_MENU: u32 = 9;

// UVC request codes
pub const UVC_GET_CUR: u8 = 0x81;
pub const UVC_GET_LEN: u8 = 0x85;
pub const UVC_GET_INFO: u8 = 0x86;

pub fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_string()
}

pub struct Device {
    file: File,
}

impl Device {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self { file })
    }

    fn ioctl<T>(&self, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
        // SAFETY: arg is a properly sized repr(C) struct matching `req`.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), req, arg as *mut T) };
        if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    pub fn querycap(&self) -> io::Result<Capability> {
        let mut c = Capability::default();
        self.ioctl(VIDIOC_QUERYCAP, &mut c)?;
        Ok(c)
    }

    /// Enumerate all controls exposed by the driver.
    pub fn controls(&self) -> Vec<QueryExtCtrl> {
        let mut out = Vec::new();
        let mut id = CTRL_FLAG_NEXT_CTRL | CTRL_FLAG_NEXT_COMPOUND;
        loop {
            // SAFETY: all-zero is a valid QueryExtCtrl.
            let mut q: QueryExtCtrl = unsafe { std::mem::zeroed() };
            q.id = id;
            if self.ioctl(VIDIOC_QUERY_EXT_CTRL, &mut q).is_err() {
                break;
            }
            id = q.id | CTRL_FLAG_NEXT_CTRL | CTRL_FLAG_NEXT_COMPOUND;
            out.push(q);
        }
        out
    }

    pub fn menu(&self, c: &QueryExtCtrl) -> Vec<(i64, String)> {
        let mut out = Vec::new();
        for idx in c.minimum..=c.maximum {
            let mut m = QueryMenu { id: c.id, index: idx as u32, name: [0; 32], reserved: 0 };
            if self.ioctl(VIDIOC_QUERYMENU, &mut m).is_ok() {
                let name = if c.ty == CTRL_TYPE_INTEGER_MENU {
                    i64::from_ne_bytes(m.name[..8].try_into().unwrap()).to_string()
                } else {
                    cstr(&m.name)
                };
                out.push((idx, name));
            }
        }
        out
    }

    pub fn get_ctrl(&self, id: u32) -> io::Result<i32> {
        let mut c = Control { id, value: 0 };
        self.ioctl(VIDIOC_G_CTRL, &mut c)?;
        Ok(c.value)
    }

    pub fn set_ctrl(&self, id: u32, value: i32) -> io::Result<()> {
        let mut c = Control { id, value };
        self.ioctl(VIDIOC_S_CTRL, &mut c)
    }

    /// Raw UVC extension-unit request. `buf.len()` is sent as the length.
    pub fn xu_query(&self, unit: u8, selector: u8, query: u8, buf: &mut [u8]) -> io::Result<()> {
        let mut q = XuQuery {
            unit,
            selector,
            query,
            size: buf.len() as u16,
            data: buf.as_mut_ptr(),
        };
        self.ioctl(UVCIOC_CTRL_QUERY, &mut q)
    }

    pub fn xu_len(&self, unit: u8, selector: u8) -> io::Result<u16> {
        let mut b = [0u8; 2];
        self.xu_query(unit, selector, UVC_GET_LEN, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn xu_info(&self, unit: u8, selector: u8) -> io::Result<u8> {
        let mut b = [0u8; 1];
        self.xu_query(unit, selector, UVC_GET_INFO, &mut b)?;
        Ok(b[0])
    }

    pub fn xu_get(&self, unit: u8, selector: u8, query: u8, len: u16) -> io::Result<Vec<u8>> {
        let mut b = vec![0u8; len as usize];
        self.xu_query(unit, selector, query, &mut b)?;
        Ok(b)
    }
}

// ---------------------------------------------------------------- streaming

const fn iow<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_WRITE, ty, nr, size_of::<T>())
}

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const MEMORY_MMAP: u32 = 1;
const FRMSIZE_TYPE_DISCRETE: u32 = 1;
const FRMIVAL_TYPE_DISCRETE: u32 = 1;
pub const PIX_FMT_MJPEG: u32 = u32::from_le_bytes(*b"MJPG");

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

/// struct v4l2_format: the union is 8-aligned (it holds pointers), hence the pad.
#[repr(C)]
struct Format {
    ty: u32,
    _pad: u32,
    pix: PixFormat,
    _rest: [u8; 200 - 48],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Fract {
    numerator: u32,
    denominator: u32,
}

#[repr(C)]
struct StreamParm {
    ty: u32,
    capability: u32,
    capturemode: u32,
    timeperframe: Fract,
    extendedmode: u32,
    readbuffers: u32,
    reserved: [u32; 4],
    _rest: [u8; 200 - 40],
}

#[repr(C)]
#[derive(Default)]
struct RequestBuffers {
    count: u32,
    ty: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Default)]
struct Buffer {
    index: u32,
    ty: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    _pad0: u32,
    timestamp_sec: i64,
    timestamp_usec: i64,
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    m: u64, // union { __u32 offset; ... } — offset sits in the low 32 bits
    length: u32,
    reserved2: u32,
    request_fd: u32,
    _pad1: u32,
}

#[repr(C)]
#[derive(Default)]
struct FrmSizeEnum {
    index: u32,
    pixel_format: u32,
    ty: u32,
    u: [u32; 6], // discrete: width, height
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Default)]
struct FrmIvalEnum {
    index: u32,
    pixel_format: u32,
    width: u32,
    height: u32,
    ty: u32,
    u: [u32; 6], // discrete: numerator, denominator
    reserved: [u32; 2],
}

const _: () = assert!(size_of::<Format>() == 208);
const _: () = assert!(size_of::<StreamParm>() == 204);
const _: () = assert!(size_of::<RequestBuffers>() == 20);
const _: () = assert!(size_of::<Buffer>() == 88);
const _: () = assert!(size_of::<FrmSizeEnum>() == 44);
const _: () = assert!(size_of::<FrmIvalEnum>() == 52);

const VIDIOC_S_FMT: libc::c_ulong = iowr::<Format>(b'V', 5);
const VIDIOC_REQBUFS: libc::c_ulong = iowr::<RequestBuffers>(b'V', 8);
const VIDIOC_QUERYBUF: libc::c_ulong = iowr::<Buffer>(b'V', 9);
const VIDIOC_QBUF: libc::c_ulong = iowr::<Buffer>(b'V', 15);
const VIDIOC_DQBUF: libc::c_ulong = iowr::<Buffer>(b'V', 17);
const VIDIOC_STREAMON: libc::c_ulong = iow::<libc::c_int>(b'V', 18);
const VIDIOC_STREAMOFF: libc::c_ulong = iow::<libc::c_int>(b'V', 19);
const VIDIOC_S_PARM: libc::c_ulong = iowr::<StreamParm>(b'V', 22);
const VIDIOC_ENUM_FRAMESIZES: libc::c_ulong = iowr::<FrmSizeEnum>(b'V', 74);
const VIDIOC_ENUM_FRAMEINTERVALS: libc::c_ulong = iowr::<FrmIvalEnum>(b'V', 75);

/// One capture resolution with its discrete frame rates (fps, highest first).
#[derive(Clone, Debug, PartialEq)]
pub struct VideoMode {
    pub width: u32,
    pub height: u32,
    pub fps: Vec<u32>,
}

impl Device {
    pub fn modes(&self, fourcc: u32) -> Vec<VideoMode> {
        let mut out = Vec::new();
        for index in 0.. {
            let mut s = FrmSizeEnum { index, pixel_format: fourcc, ..Default::default() };
            if self.ioctl(VIDIOC_ENUM_FRAMESIZES, &mut s).is_err() || s.ty != FRMSIZE_TYPE_DISCRETE {
                break;
            }
            let (width, height) = (s.u[0], s.u[1]);
            let mut fps = Vec::new();
            for index in 0.. {
                let mut iv = FrmIvalEnum { index, pixel_format: fourcc, width, height, ..Default::default() };
                if self.ioctl(VIDIOC_ENUM_FRAMEINTERVALS, &mut iv).is_err() || iv.ty != FRMIVAL_TYPE_DISCRETE {
                    break;
                }
                if iv.u[0] > 0 {
                    fps.push((iv.u[1] as f32 / iv.u[0] as f32).round() as u32);
                }
            }
            fps.sort_unstable_by(|a, b| b.cmp(a));
            out.push(VideoMode { width, height, fps });
        }
        out
    }

    /// Set capture format; returns what the driver actually chose.
    pub fn set_format(&self, fourcc: u32, width: u32, height: u32) -> io::Result<PixFormat> {
        // SAFETY: all-zero is valid for this plain-data struct.
        let mut f: Format = unsafe { std::mem::zeroed() };
        f.ty = BUF_TYPE_VIDEO_CAPTURE;
        f.pix = PixFormat { width, height, pixelformat: fourcc, ..Default::default() };
        self.ioctl(VIDIOC_S_FMT, &mut f)?;
        Ok(f.pix)
    }

    /// Request a frame rate; returns the rate the driver accepted.
    pub fn set_fps(&self, fps: u32) -> io::Result<f32> {
        // SAFETY: all-zero is valid for this plain-data struct.
        let mut p: StreamParm = unsafe { std::mem::zeroed() };
        p.ty = BUF_TYPE_VIDEO_CAPTURE;
        p.timeperframe = Fract { numerator: 1, denominator: fps };
        self.ioctl(VIDIOC_S_PARM, &mut p)?;
        let t = p.timeperframe;
        Ok(if t.numerator == 0 { 0.0 } else { t.denominator as f32 / t.numerator as f32 })
    }

    /// Reserve the capture queue with one buffer (`REQBUFS` 1), which makes this file
    /// handle the queue's owner. `EBUSY` means another program already owns it, i.e.
    /// streams. Sends nothing to the camera. Released by [`Device::release_queue`] or by
    /// closing the device.
    ///
    /// What it stops, for every other file handle while held: allocating buffers and
    /// streaming (`REQBUFS`, `CREATE_BUFS` and `STREAMON` fail with `EBUSY`), and so
    /// any video stream.
    ///
    /// What it doesn't stop (uvcvideo, checked on kernel 7.3): their `TRY_FMT`, and
    /// their `S_FMT` before it fails with `EBUSY`, still send format probe requests to
    /// the camera; their `S_PARM` (frame rate) is accepted and probes it too; and their
    /// UVC control and extension-unit requests are untouched. Only closing the other
    /// camera apps, and not starting any, keeps those requests off the camera.
    pub fn reserve_queue(&self) -> io::Result<()> {
        let mut req = RequestBuffers { count: 1, ty: BUF_TYPE_VIDEO_CAPTURE, memory: MEMORY_MMAP, ..Default::default() };
        self.ioctl(VIDIOC_REQBUFS, &mut req)
    }

    pub fn release_queue(&self) {
        let mut req = RequestBuffers { count: 0, ty: BUF_TYPE_VIDEO_CAPTURE, memory: MEMORY_MMAP, ..Default::default() };
        let _ = self.ioctl(VIDIOC_REQBUFS, &mut req);
    }

    /// Start mmap streaming with `count` buffers (format must be set first).
    pub fn stream(&self, count: u32) -> io::Result<Stream<'_>> {
        let mut req = RequestBuffers { count, ty: BUF_TYPE_VIDEO_CAPTURE, memory: MEMORY_MMAP, ..Default::default() };
        self.ioctl(VIDIOC_REQBUFS, &mut req)?;
        let mut stream = Stream { dev: self, maps: Vec::new(), on: false };
        for index in 0..req.count {
            let mut b = Buffer { index, ty: BUF_TYPE_VIDEO_CAPTURE, memory: MEMORY_MMAP, ..Default::default() };
            self.ioctl(VIDIOC_QUERYBUF, &mut b)?;
            // SAFETY: mapping a driver buffer of the size/offset it reported.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    b.length as usize,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    self.file.as_raw_fd(),
                    (b.m & 0xffff_ffff) as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            stream.maps.push((ptr as *const u8, b.length as usize));
            self.ioctl(VIDIOC_QBUF, &mut b)?;
        }
        let mut ty = BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
        self.ioctl(VIDIOC_STREAMON, &mut ty)?;
        stream.on = true;
        Ok(stream)
    }

    fn wait_readable(&self, timeout_ms: i32) -> io::Result<bool> {
        let mut pfd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: valid pollfd for the duration of the call.
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
        }
        Ok(r > 0)
    }
}

/// An active mmap capture; stops streaming and unmaps on drop.
pub struct Stream<'a> {
    dev: &'a Device,
    maps: Vec<(*const u8, usize)>,
    on: bool,
}

impl Stream<'_> {
    /// Wait up to `timeout_ms` for a frame and hand its bytes to `f`.
    /// Returns `Ok(None)` on timeout.
    pub fn next<R>(&mut self, timeout_ms: i32, f: impl FnOnce(&[u8], u32) -> R) -> io::Result<Option<R>> {
        if !self.dev.wait_readable(timeout_ms)? {
            return Ok(None);
        }
        let mut b = Buffer { ty: BUF_TYPE_VIDEO_CAPTURE, memory: MEMORY_MMAP, ..Default::default() };
        match self.dev.ioctl(VIDIOC_DQBUF, &mut b) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            r => r?,
        }
        let (ptr, len) = self.maps[b.index as usize];
        // SAFETY: the buffer is dequeued, so the driver won't write it until we QBUF it back.
        let data = unsafe { std::slice::from_raw_parts(ptr, (b.bytesused as usize).min(len)) };
        let r = f(data, b.sequence);
        self.dev.ioctl(VIDIOC_QBUF, &mut b)?;
        Ok(Some(r))
    }
}

impl Drop for Stream<'_> {
    fn drop(&mut self) {
        if self.on {
            let mut ty = BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
            let _ = self.dev.ioctl(VIDIOC_STREAMOFF, &mut ty);
        }
        for &(ptr, len) in &self.maps {
            // SAFETY: unmapping exactly what stream() mapped.
            unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
        }
        let mut req = RequestBuffers { count: 0, ty: BUF_TYPE_VIDEO_CAPTURE, memory: MEMORY_MMAP, ..Default::default() };
        let _ = self.dev.ioctl(VIDIOC_REQBUFS, &mut req);
    }
}
