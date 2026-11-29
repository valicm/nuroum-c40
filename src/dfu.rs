//! Firmware updates: package download and validation, and the update itself.
//!
//! The C40 update protocol, with the timing of a real update from V1.0.0.0 to
//! V1.100.1.5 (2026-11-26):
//!
//! 1. enter update mode: cmd 0x0001 → dst 0xFFFF, no payload; reply 0x81 = u32 0
//! 2. block info, about 18 ms later: cmd 0x0011 → dst 0x0002, 32 bytes, big-endian:
//!    `u32 0xFBCA0001 | u32 slice_size (235) | u32 slice_count | u32 file_len | md5[16]`;
//!    reply 0x91 = u32 0
//! 3. slices: cmd 0x0012, `u32 index | ≤235 bytes`, streamed with no replies. The file
//!    sent is the downloaded zip as-is. A real update took 243 s for 63,591 slices: a slice
//!    every 2.25 ms (median), and never less than about 1 ms after the previous write
//!    completed.
//! 4. verdict: reply 0x92 = 0xFFFFFFFF (success) or 0xFFFFEEEE (failure), about 25 s
//!    after the last slice. On success the camera restarts by itself and answered
//!    again about 23 s later, with the same serial number.
//!
//! [`update_camera`] runs the whole flow against the real camera; [`simulate_update`]
//! runs the same flow ([`run_update`]) against a simulated one. The real path has not
//! updated a camera yet: none needed an update after it was written.

use crate::protocol::{DST_AUDIO, Frame, Parser, REPLY_OFFSET, cmd};
use crate::camera::{self, HID_TIMEOUT};
use crate::firmware::{self, DeviceVersion, Release};
use crate::hid::{self, Hid, UpdateLock};
use crate::v4l2::Device;
use flate2::read::DeflateDecoder;
use md5::{Digest, Md5};
use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const UPGRADE_DST: u16 = 0x0002;
pub const CMD_ENTER_UPDATE: u16 = 0x0001;
pub const ENTER_UPDATE_DST: u16 = 0xFFFF;
pub const CMD_BLOCK_INFO: u16 = 0x0011;
pub const CMD_SLICE: u16 = 0x0012;
pub const BLOCK_ID: u32 = 0xFBCA_0001;
pub const SLICE_SIZE: usize = 235;
pub const VERDICT_OK: u32 = 0xFFFF_FFFF;
pub const VERDICT_FAILED: u32 = 0xFFFF_EEEE;
const IMAGE_NAME: &str = "updateAll.img";
const EXPECTED_PARTITIONS: &[&str] = &["fdt", "u-boot", "config", "kernel", "rootfs"];
/// Largest package or flash image accepted (the real ones are 15 and 20 MB).
const MAX_LEN: usize = 64 << 20;

/// The text of [`UNSEEN_END_WAIT`](crate::dfu::UNSEEN_END_WAIT) as a literal, for
/// `concat!`.
#[macro_export]
macro_rules! unseen_end_wait {
    () => {
        "If you didn't see it end (it was killed or crashed, or its window or terminal closed), the camera may still be checking or installing the update: first leave it plugged in for 20 minutes, with the computer awake and on power. Then: "
    };
}

/// Goes before [`REPLUG_STEPS`] wherever the reader may not have seen how an update
/// ended (a record of an unfinished update found later): a killed updater leaves the
/// camera checking or installing the file, and 20 minutes covers the updater's own wait.
pub const UNSEEN_END_WAIT: &str = crate::unseen_end_wait!();

/// The text of [`REPLUG_STEPS`](crate::dfu::REPLUG_STEPS) as a literal, for `concat!`.
#[macro_export]
macro_rules! replug_steps {
    () => {
        "Unplug the camera, wait 10 seconds and plug it back in. Then leave it plugged in, with the computer awake and on power, for at least 5 minutes, even if it doesn't show up at first (if it received the update, it may install it while it starts), and don't unplug it again meanwhile. Then check its firmware version."
    };
}

/// What to do with a camera after an update that reached it and didn't end cleanly, said
/// the same way everywhere (update results, the app, c40ctl, the README). A camera that
/// has staged an update writes it to its flash at its next start, before it shows up on
/// the bus, and losing power then can break it: hence the wait after plugging it back in.
pub const REPLUG_STEPS: &str = crate::replug_steps!();

/// Packages whose exact bytes are known: (file name, length, MD5).
const KNOWN_PACKAGES: &[(&str, usize, &str)] =
    &[("General_MC_[Hamedal_C40]_V1.100.1.5.R.250605.bin", 14_943_733, "3bf66d046eb80057d12fa032128da583")];

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("nuroum-c40").join("firmware")
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out.copy_from_slice(&Md5::digest(data));
    out
}

fn md5_hex(data: &[u8]) -> String {
    hid::hex(&md5(data)).replace(' ', "")
}

// ---------------------------------------------------------------- download

/// What the storage server says about the file, from a HEAD request.
#[derive(Debug, Default, PartialEq)]
struct Remote {
    len: Option<usize>,
    md5: Option<[u8; 16]>,
}

impl Remote {
    /// `Some(true)` only if the server gave an MD5 and everything it gave matches;
    /// `Some(false)` if anything it gave differs; `None` if it gave no MD5 (and the
    /// size, if it gave one, matches).
    fn confirms(&self, data: &[u8]) -> Option<bool> {
        if self.len.is_some_and(|l| l != data.len()) {
            return Some(false);
        }
        self.md5.map(|m| m == md5(data))
    }
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.trim().trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn hex16(s: &str) -> Option<[u8; 16]> {
    let s = s.trim().trim_matches('"');
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Parse a `curl -D -` header dump; only the last response counts.
fn parse_head(dump: &str) -> Remote {
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in dump.lines() {
        if line.starts_with("HTTP/") {
            headers.clear();
        } else if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let md5 = get("content-md5").and_then(base64_decode).and_then(|b| <[u8; 16]>::try_from(b).ok()).or_else(|| {
        // An OSS "Normal" object's ETag is its MD5.
        (get("x-oss-object-type") == Some("Normal")).then(|| get("etag").and_then(hex16)).flatten()
    });
    Remote { len: get("content-length").and_then(|v| v.parse().ok()), md5 }
}

fn remote_checksum(url: &str) -> Result<Remote, String> {
    let out = firmware::curl()
        .args(["--fail", "--globoff", "--location", "--head", "--max-time", "20", "-D", "-", "-o", "/dev/null", url])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("storage server unreachable: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(parse_head(&String::from_utf8_lossy(&out.stdout)))
}

/// The pinned length and MD5 for a known package name: `Some(true)` if `data` matches.
fn pinned(file_name: &str, data: &[u8]) -> Option<bool> {
    KNOWN_PACKAGES.iter().find(|p| p.0 == file_name).map(|&(_, len, sum)| data.len() == len && md5_hex(data) == sum)
}

/// What to do with a package that is already in the cache.
#[derive(Debug, PartialEq)]
enum Cached {
    /// Use it: the server's size and MD5 confirm it, or the server can't be reached and
    /// it is exactly the known release of that name.
    Reuse,
    /// Download it again: it differs from what the server reports, or the server gave
    /// no MD5 to check it with.
    Refetch,
    /// Give up: the server can't be reached and nothing else vouches for the copy.
    Fail(String),
}

/// The decision for a cached copy `data`, given the server's answer and what
/// [`pinned`] says about the copy.
fn cached_copy(remote: &Result<Remote, String>, data: &[u8], pinned: Option<bool>) -> Cached {
    match remote {
        Ok(r) if r.confirms(data) == Some(true) => Cached::Reuse,
        Ok(_) => Cached::Refetch,
        Err(_) if pinned == Some(true) => Cached::Reuse,
        Err(e) => Cached::Fail(format!("can't check the cached package against the server ({e})")),
    }
}

/// A download in progress is written to `<file name>.part-<pid of the downloader>`.
const PART: &str = ".part-";
/// No download takes longer than this (curl's `--max-time`), so an older part file is
/// left over from an interrupted one.
const PART_MAX_AGE: Duration = Duration::from_secs(600);

/// The downloader's PID in a part file's name, if it is one.
fn part_pid(name: &str) -> Option<u32> {
    let (_, pid) = name.rsplit_once(PART)?;
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

/// Delete the part files of interrupted downloads (the app closed or c40ctl killed
/// while curl ran): those whose process is gone, or that are older than any download
/// can take. Never this process's own.
fn remove_stale_parts(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let Some(pid) = part_pid(&e.file_name().to_string_lossy()) else { continue };
        if pid == std::process::id() {
            continue;
        }
        let gone = !Path::new(&format!("/proc/{pid}")).exists();
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > PART_MAX_AGE);
        if gone || old {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Download `release` into the cache and return its path.
///
/// A cached copy is reused only if the server's size and MD5 confirm it, or, when the
/// server can't be reached, if it is exactly the known release of that name
/// (`KNOWN_PACKAGES`). Otherwise it is downloaded again, and the new download is
/// rejected if it contradicts the size or MD5 the server reports. When the server
/// reports no MD5 (OSS multipart or appendable objects, other hosts), nothing from the
/// server vouches for the bytes: the file is downloaded again every time, checked here
/// only against the reported size, and then only by the archive's own CRC32s and the
/// flash image checks in [`prepare`] (and, for a known release, its pinned MD5).
pub fn download(release: &Release) -> Result<PathBuf, String> {
    let dir = cache_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    remove_stale_parts(&dir);
    let dest = dir.join(&release.file_name);
    let remote = remote_checksum(&release.url);
    if let Ok(data) = fs::read(&dest) {
        match cached_copy(&remote, &data, pinned(&release.file_name, &data)) {
            Cached::Reuse => return Ok(dest),
            Cached::Refetch => {}
            Cached::Fail(e) => return Err(e),
        }
    }
    let remote = remote?;
    // A name of our own, so two downloads at once can't write into each other's file.
    let part = dir.join(format!("{}{PART}{}", release.file_name, std::process::id()));
    // Whichever way this fails, our part file must not stay behind.
    let fail = |why: String| {
        let _ = fs::remove_file(&part);
        why
    };
    let out = firmware::curl()
        .args(["--fail", "--globoff", "--location", "--max-time", "600", "--max-filesize", &MAX_LEN.to_string(), "-o"])
        .arg(&part)
        .arg(&release.url)
        .output()
        .map_err(|e| fail(format!("curl: {e}")))?;
    if !out.status.success() {
        return Err(fail(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    let data = fs::read(&part).map_err(|e| fail(format!("{}: {e}", part.display())))?;
    if remote.confirms(&data) == Some(false) {
        return Err(fail("the downloaded file doesn't match the server's size or checksum".into()));
    }
    fs::rename(&part, &dest).map_err(|e| fail(format!("{}: {e}", dest.display())))?;
    Ok(dest)
}

// ---------------------------------------------------------------- validation

#[derive(Clone, Debug, PartialEq)]
pub struct Partition {
    pub name: String,
    pub size: usize,
}

#[derive(Clone, Debug)]
pub struct Package {
    pub path: PathBuf,
    pub version: Option<String>,
    pub file_len: usize,
    pub md5: [u8; 16],
    pub image_len: usize,
    pub partitions: Vec<Partition>,
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u32be(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

/// Extract `updateAll.img` from the package. Only the exact layout of the vendor's
/// packages is accepted: one stored-or-deflated file, local and central records that
/// agree, nothing before, between or after them. Never panics, whatever the input.
pub fn unzip_image(zip: &[u8]) -> Result<Vec<u8>, String> {
    let bad = |what: &str| format!("corrupt archive ({what})");
    let le16 = |at: usize, what: &str| zip.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize).ok_or_else(|| bad(what));
    let le32 = |at: usize, what: &str| zip.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize).ok_or_else(|| bad(what));

    // The end record is the last 22 bytes: no comment, nothing appended.
    let eocd = zip.len().checked_sub(22).ok_or("not a zip archive")?;
    if zip[eocd..eocd + 4] != [0x50, 0x4b, 0x05, 0x06] {
        return Err("not a zip archive, or something is appended to it".into());
    }
    if le16(eocd + 4, "disk")? != 0 || le16(eocd + 6, "disk")? != 0 || le16(eocd + 20, "comment")? != 0 {
        return Err(bad("end record"));
    }
    let (here, total) = (le16(eocd + 8, "entries")?, le16(eocd + 10, "entries")?);
    if here != 1 || total != 1 {
        return Err(format!("expected 1 file in the archive, found {total}"));
    }
    let (cd_size, cd) = (le32(eocd + 12, "directory")?, le32(eocd + 16, "directory")?);
    if cd.checked_add(cd_size) != Some(eocd) || zip.get(cd..cd + 4) != Some(&[0x50, 0x4b, 0x01, 0x02]) {
        return Err(bad("central directory"));
    }

    let flags = le16(cd + 8, "flags")?;
    let method = le16(cd + 10, "method")?;
    let crc = le32(cd + 16, "crc")?;
    let comp = le32(cd + 20, "size")?;
    let size = le32(cd + 24, "size")?;
    let name_len = le16(cd + 28, "name")?;
    let extra_len = le16(cd + 30, "extra")?;
    let comment_len = le16(cd + 32, "comment")?;
    // Flags 0: not encrypted, sizes in the headers (no data descriptor).
    if flags != 0 || le16(cd + 34, "disk")? != 0 || le32(cd + 42, "offset")? != 0 || 46 + name_len + extra_len + comment_len != cd_size {
        return Err(bad("central directory entry"));
    }
    let name = zip.get(cd + 46..cd + 46 + name_len).ok_or_else(|| bad("name"))?;
    if name != IMAGE_NAME.as_bytes() {
        return Err(format!("unexpected file in archive: {}", String::from_utf8_lossy(name)));
    }
    if size > MAX_LEN || comp > MAX_LEN {
        return Err(format!("the image is implausibly large ({size} bytes)"));
    }

    // The local record at offset 0 must say exactly what the central one says.
    if zip.get(0..4) != Some(&[0x50, 0x4b, 0x03, 0x04])
        || le16(6, "flags")? != flags
        || le16(8, "method")? != method
        || le32(14, "crc")? != crc
        || le32(18, "size")? != comp
        || le32(22, "size")? != size
        || le16(26, "name")? != name_len
        || zip.get(30..30 + name_len) != Some(name)
    {
        return Err(bad("local header"));
    }
    let start = 30 + name_len + le16(28, "extra")?;
    if start.checked_add(comp) != Some(cd) {
        return Err(bad("data size"));
    }
    let data = &zip[start..cd];
    let image = match method {
        0 => data.to_vec(),
        8 => {
            let mut out = Vec::with_capacity(size);
            // One byte past the declared size is enough to notice a mismatch.
            DeflateDecoder::new(data).take(size as u64 + 1).read_to_end(&mut out).map_err(|e| format!("inflate: {e}"))?;
            out
        }
        m => return Err(format!("unsupported compression method {m}")),
    };
    if image.len() != size || crc32fast::hash(&image) as usize != crc {
        return Err("archive CRC32 mismatch".into());
    }
    Ok(image)
}

/// Check the Novatek "ZL-DVR" full-flash image and every U-Boot partition header.
pub fn check_image(img: &[u8]) -> Result<Vec<Partition>, String> {
    if img.len() < 0x40 || &img[..6] != b"ZL-DVR" {
        return Err("not a ZL-DVR flash image".into());
    }
    let hdr_len = u32le(img, 0x14) as usize;
    let total = u32le(img, 0x18) as usize;
    if hdr_len != 0x40 || total != img.len() {
        return Err(format!("image header says {total} bytes, file has {}", img.len()));
    }
    if crc32fast::hash(&img[hdr_len..]) != u32le(img, 0x10) {
        return Err("image CRC32 mismatch".into());
    }
    let mut parts = Vec::new();
    let mut at = hdr_len;
    while at < img.len() {
        let h = img.get(at..at + 64).ok_or("truncated partition header")?;
        if u32be(h, 0) != 0x2705_1956 {
            return Err(format!("bad partition magic at {at:#x}"));
        }
        let mut zeroed = h.to_vec();
        zeroed[4..8].fill(0);
        let size = u32be(h, 12) as usize;
        let name = String::from_utf8_lossy(h[32..].split(|&b| b == 0).next().unwrap_or_default()).into_owned();
        if crc32fast::hash(&zeroed) != u32be(h, 4) {
            return Err(format!("{name}: header CRC32 mismatch"));
        }
        let data = img.get(at + 64..at + 64 + size).ok_or_else(|| format!("{name}: truncated"))?;
        if crc32fast::hash(data) != u32be(h, 24) {
            return Err(format!("{name}: data CRC32 mismatch"));
        }
        parts.push(Partition { name, size });
        at += 64 + size;
    }
    let names: Vec<&str> = parts.iter().map(|p| p.name.as_str()).collect();
    if names != EXPECTED_PARTITIONS {
        return Err(format!("unexpected partition layout {names:?}"));
    }
    Ok(parts)
}

/// Check a package's bytes (its file name carries the model and the version).
fn validate_bytes(path: &Path, zip: &[u8]) -> Result<Package, String> {
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !file_name.contains("C40") {
        return Err(format!("{file_name} is not a C40 firmware package"));
    }
    if pinned(&file_name, zip) == Some(false) {
        return Err(format!("{file_name} differs from the known release of that name (size or MD5)"));
    }
    let image = unzip_image(zip)?;
    let partitions = check_image(&image)?;
    Ok(Package {
        path: path.to_path_buf(),
        version: firmware::version_from_file_name(&file_name),
        file_len: zip.len(),
        md5: md5(zip),
        image_len: image.len(),
        partitions,
    })
}

/// Fully validate a downloaded update package.
pub fn validate(path: &Path) -> Result<Package, String> {
    let zip = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    validate_bytes(path, &zip)
}

/// Download, validate and dry-run the package for `release`. A download whose
/// contents fail the checks is deleted, so the next attempt fetches a fresh copy.
pub fn prepare(release: &Release) -> Result<(Package, DryRun), String> {
    let path = download(release).map_err(|e| format!("download failed: {e}"))?;
    let zip = fs::read(&path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let pkg = validate_bytes(&path, &zip).map_err(|e| {
        let _ = fs::remove_file(&path);
        format!("invalid package: {e}")
    })?;
    let dry = dry_run(&pkg).map_err(|e| format!("dry run failed: {e}"))?;
    Ok((pkg, dry))
}

fn read_verified(pkg: &Package) -> Result<Vec<u8>, String> {
    let data = fs::read(&pkg.path).map_err(|e| format!("{}: {e}", pkg.path.display()))?;
    if md5(&data) != pkg.md5 {
        return Err("the package changed on disk after it was verified".into());
    }
    Ok(data)
}

// ---------------------------------------------------------------- frames

pub fn slice_count(len: usize) -> usize {
    len.div_ceil(SLICE_SIZE)
}

pub fn block_info_frame(len: usize, md5: &[u8; 16]) -> Frame {
    let mut p = Vec::with_capacity(32);
    for v in [BLOCK_ID, SLICE_SIZE as u32, slice_count(len) as u32, len as u32] {
        p.extend_from_slice(&v.to_be_bytes());
    }
    p.extend_from_slice(md5);
    Frame::request(UPGRADE_DST, CMD_BLOCK_INFO, p)
}

pub fn slice_frame(data: &[u8], index: usize) -> Frame {
    let chunk = &data[index * SLICE_SIZE..((index + 1) * SLICE_SIZE).min(data.len())];
    let mut p = Vec::with_capacity(4 + chunk.len());
    p.extend_from_slice(&(index as u32).to_be_bytes());
    p.extend_from_slice(chunk);
    Frame::request(UPGRADE_DST, CMD_SLICE, p)
}

#[derive(Clone, Debug)]
pub struct DryRun {
    pub frames: usize,
    pub largest_frame: usize,
    pub bytes_on_wire: usize,
}

/// Build every frame an update would send and prove they reassemble to the file.
/// Writes nothing to the camera.
pub fn dry_run(pkg: &Package) -> Result<DryRun, String> {
    let data = read_verified(pkg)?;
    let n = slice_count(data.len());
    let info = block_info_frame(data.len(), &pkg.md5);
    let mut largest = info.encode().len();
    let mut wire = largest;
    let mut rebuilt = Vec::with_capacity(data.len());
    for i in 0..n {
        let bytes = slice_frame(&data, i).encode();
        largest = largest.max(bytes.len());
        wire += bytes.len();
        // Round-trip through the parser: index and payload must survive encoding.
        let mut parser = Parser::default();
        parser.push(&bytes);
        let back = parser.next_frame().ok_or_else(|| format!("slice {i} doesn't parse"))?;
        if !back.crc_ok || u32be(&back.payload, 0) as usize != i {
            return Err(format!("slice {i} corrupt after encoding"));
        }
        rebuilt.extend_from_slice(&back.payload[4..]);
    }
    if largest > hid::REPORT_LEN {
        return Err(format!("frame of {largest} bytes doesn't fit one HID report"));
    }
    if md5(&rebuilt) != pkg.md5 || rebuilt.len() != data.len() {
        return Err("reassembled slices don't match the package".into());
    }
    Ok(DryRun { frames: n + 1, largest_frame: largest, bytes_on_wire: wire })
}

// ---------------------------------------------------------------- the transfer

/// The camera's end of the vendor channel during an update. Implemented by the HID
/// transport and by [`SimulatedCamera`].
pub trait Link {
    fn send(&mut self, frame: &Frame) -> io::Result<()>;
    /// Next frame from the camera, or `None` if none arrived within `timeout`.
    fn recv(&mut self, timeout: Duration) -> io::Result<Option<Frame>>;
}

impl Link for Hid {
    fn send(&mut self, frame: &Frame) -> io::Result<()> {
        Hid::send(self, frame)
    }

    fn recv(&mut self, timeout: Duration) -> io::Result<Option<Frame>> {
        self.next_frame(timeout)
    }
}

/// Pacing and timeouts. The defaults are never faster than a real update was.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Minimum time from the start of one slice to the start of the next (real update:
    /// median 2.25 ms).
    pub slice_interval: Duration,
    /// Minimum pause after a slice's write has completed (real update: about 1 ms).
    pub min_gap: Duration,
    /// Pause between the update-mode ack and the block info (real update: 17.7 ms).
    pub after_enter: Duration,
    /// Pause between the block-info ack and the first slice (real update: 1.5 ms).
    pub after_block_info: Duration,
    /// How long to wait for each of the two start acknowledgements.
    pub ack_timeout: Duration,
    /// How long to wait for the verdict after the last slice (25 s in a real update).
    pub verdict_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            slice_interval: Duration::from_micros(2250),
            min_gap: Duration::from_millis(1),
            after_enter: Duration::from_millis(20),
            after_block_info: Duration::from_millis(2),
            ack_timeout: Duration::from_secs(5),
            verdict_timeout: Duration::from_secs(180),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Progress {
    Starting,
    /// A notice, not a stage: the computer couldn't be kept from sleeping (no sleep lock);
    /// the user chose to go on anyway. The lid lock and GNOME's logout and suspend
    /// warning are still held where they could be taken.
    SleepNotBlocked,
    Sending { sent: usize, total: usize },
    /// Everything is sent; the camera is checking the file.
    Verifying,
    /// The camera is installing the update and restarting into it.
    Restarting,
    /// A notice, not a stage (the stage stays `Restarting`), sent at most once: the
    /// camera is taking longer than expected to come back. The update keeps waiting, up
    /// to [`Plan::grace`] more (and up to [`Plan::extension`] beyond that while the camera
    /// is between two states), and keeps everything it holds: the computer is still kept
    /// awake (unless it couldn't be from the start, see `SleepNotBlocked`) and other
    /// programs are still kept off the camera. Leave the camera plugged in.
    Slow,
}

#[derive(Debug, PartialEq)]
pub enum InstallError {
    /// The camera didn't confirm entering update mode. No firmware was sent.
    NotStarted(String),
    /// The camera entered update mode, but the transfer never began.
    StartFailed(String),
    /// The transfer broke off part-way.
    Interrupted { sent: usize, total: usize, reason: String },
    /// The camera received everything and reported a failed check.
    Rejected,
    /// Everything was sent, but no verdict arrived.
    NoVerdict,
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotStarted(why) => write!(f, "The update didn't start: {why}. No firmware was sent. {REPLUG_STEPS}"),
            Self::StartFailed(why) => write!(f, "The camera entered update mode, but the update didn't start: {why}. No firmware was sent. {REPLUG_STEPS}"),
            Self::Interrupted { sent, total, reason } => write!(
                f,
                "The transfer stopped at {}% ({reason}). The camera only installs a complete file that passes its check, so it should still have its old firmware. {REPLUG_STEPS}",
                sent * 100 / (*total).max(1)
            ),
            Self::Rejected => write!(f, "The camera received the file but reported that its check failed, so it should have kept its old firmware. {REPLUG_STEPS}"),
            // Only ever the start of a longer message: see run_update.
            Self::NoVerdict => write!(f, "Everything was sent, but the camera didn't confirm the result."),
        }
    }
}

/// Wait up to `timeout` for the reply to `cmd`, skipping unrelated frames.
fn await_reply(link: &mut dyn Link, cmd: u16, timeout: Duration) -> io::Result<Option<Frame>> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match link.recv(left)? {
            // A frame that fails its CRC is noise, not an answer.
            Some(f) if f.crc_ok && f.cmd == cmd.wrapping_add(REPLY_OFFSET) => return Ok(Some(f)),
            Some(_) => {}
            None if left.is_zero() => return Ok(None),
            None => {}
        }
    }
}

fn sleep_until(t: Instant) {
    let now = Instant::now();
    if t > now {
        std::thread::sleep(t - now);
    }
}

/// Send `data` (the update zip) to the camera and wait for
/// the camera's verdict. `Ok` means the camera accepted the file and will restart
/// into the new firmware by itself.
///
/// `progress` is called on this thread, from inside the paced slice loop: it must
/// return at once and never block (on a terminal whose output is stopped with Ctrl+S,
/// a lock, a full channel...). While it blocks no slice goes out, and the camera waits
/// in update mode with part of the file. If showing progress might block, hand the
/// value to another thread, e.g. through an unbounded channel.
pub fn install(link: &mut dyn Link, data: &[u8], md5: &[u8; 16], timing: &Timing, progress: &mut dyn FnMut(Progress)) -> Result<(), InstallError> {
    use InstallError::*;
    progress(Progress::Starting);
    // Drop anything left over from earlier exchanges, e.g. a late verdict from a
    // previous attempt, so it can't be mistaken for an answer to this one.
    while let Ok(Some(_)) = link.recv(Duration::ZERO) {}

    let enter = Frame::request(ENTER_UPDATE_DST, CMD_ENTER_UPDATE, vec![]);
    link.send(&enter).map_err(|e| NotStarted(format!("couldn't reach the camera ({e})")))?;
    match await_reply(link, CMD_ENTER_UPDATE, timing.ack_timeout) {
        Ok(Some(f)) if f.value() == Some(0) => {}
        Ok(Some(f)) => return Err(NotStarted(format!("the camera refused to enter update mode (reply [{}])", hid::hex(&f.payload)))),
        Ok(None) => return Err(NotStarted("the camera didn't answer the request to enter update mode".into())),
        Err(e) => return Err(NotStarted(format!("lost the camera ({e})"))),
    }
    std::thread::sleep(timing.after_enter);
    link.send(&block_info_frame(data.len(), md5)).map_err(|e| StartFailed(format!("lost the camera ({e})")))?;
    match await_reply(link, CMD_BLOCK_INFO, timing.ack_timeout) {
        Ok(Some(f)) if f.value() == Some(0) => {}
        Ok(Some(f)) => return Err(StartFailed(format!("it refused the update description (reply [{}])", hid::hex(&f.payload)))),
        Ok(None) => return Err(StartFailed("it didn't answer the update description".into())),
        Err(e) => return Err(StartFailed(format!("lost the camera ({e})"))),
    }

    let total = slice_count(data.len());
    let mut due = Instant::now() + timing.after_block_info;
    for i in 0..total {
        sleep_until(due);
        let started = Instant::now();
        // The pacing test checks this schedule itself, not a clock read later.
        #[cfg(test)]
        tests::SLICE_STARTS.with(|s| s.borrow_mut().push(started));
        link.send(&slice_frame(data, i)).map_err(|e| Interrupted { sent: i, total, reason: e.to_string() })?;
        // Never sooner than one interval after this slice started, nor right after the
        // camera has taken it (it may have held the write off).
        due = (started + timing.slice_interval).max(Instant::now() + timing.min_gap);
        if i % 64 == 63 || i + 1 == total {
            progress(Progress::Sending { sent: i + 1, total });
            // The camera is silent during a healthy transfer. A failure verdict now
            // means it has given up, so stop feeding it.
            if i + 1 < total
                && let Ok(Some(f)) = link.recv(Duration::ZERO)
                && f.crc_ok
                && f.cmd == CMD_SLICE + REPLY_OFFSET
                && f.value() == Some(VERDICT_FAILED)
            {
                return Err(Interrupted { sent: i + 1, total, reason: "the camera reported a failure".into() });
            }
        }
    }

    progress(Progress::Verifying);
    let deadline = Instant::now() + timing.verdict_timeout;
    loop {
        match await_reply(link, CMD_SLICE, deadline.saturating_duration_since(Instant::now())) {
            Ok(Some(f)) if f.value() == Some(VERDICT_OK) => return Ok(()),
            Ok(Some(f)) if f.value() == Some(VERDICT_FAILED) => return Err(Rejected),
            // Anything else on 0x92 is unknown; keep waiting for a real verdict.
            Ok(Some(_)) => {}
            // No verdict, or the camera vanished (it may already be restarting).
            Ok(None) | Err(_) => return Err(NoVerdict),
        }
    }
}

/// The camera's side of the update exchange, as in a real update. It checks
/// what an update sends (order, sizes, MD5) without any hardware, and leaves the bus
/// after its verdict, as the real camera does.
#[derive(Default)]
pub struct SimulatedCamera {
    /// Answer the block info with an error status.
    pub refuse: bool,
    /// Never send a verdict.
    pub silent: bool,
    /// Give up with a failure verdict after this many slices.
    pub fail_after: Option<usize>,
    replies: VecDeque<Frame>,
    update_mode: bool,
    /// Slice count, file length and MD5 announced by the block info.
    expect: Option<(usize, usize, [u8; 16])>,
    received: Vec<u8>,
    slices: usize,
    out_of_order: bool,
    /// Frames of any kind received.
    frames: usize,
    gone: bool,
}

impl SimulatedCamera {
    /// The file data received so far.
    pub fn received(&self) -> &[u8] {
        &self.received
    }

    fn reply(&mut self, cmd: u16, value: u32) {
        self.replies.push_back(Frame { dst: 1, src: UPGRADE_DST, cmd: cmd + REPLY_OFFSET, payload: value.to_be_bytes().to_vec(), crc_ok: true });
    }
}

impl Link for SimulatedCamera {
    fn send(&mut self, frame: &Frame) -> io::Result<()> {
        if self.gone {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "the camera has left the bus"));
        }
        self.frames += 1;
        // Go through the wire encoding, as the real camera would see it.
        let mut parser = Parser::default();
        parser.push(&frame.encode());
        let f = parser.next_frame().filter(|f| f.crc_ok).ok_or_else(|| io::Error::other("undecodable frame"))?;
        match (f.dst, f.cmd) {
            (ENTER_UPDATE_DST, CMD_ENTER_UPDATE) => {
                self.update_mode = true;
                self.reply(CMD_ENTER_UPDATE, 0);
            }
            (UPGRADE_DST, CMD_BLOCK_INFO) => {
                let p = &f.payload;
                let ok = self.update_mode
                    && !self.refuse
                    && p.len() == 32
                    && u32be(p, 0) == BLOCK_ID
                    && u32be(p, 4) as usize == SLICE_SIZE
                    && u32be(p, 8) as usize == slice_count(u32be(p, 12) as usize);
                if ok {
                    self.expect = Some((u32be(p, 8) as usize, u32be(p, 12) as usize, p[16..32].try_into().unwrap()));
                    self.received.clear();
                    self.slices = 0;
                    self.out_of_order = false;
                }
                self.reply(CMD_BLOCK_INFO, if ok { 0 } else { 1 });
            }
            (UPGRADE_DST, CMD_SLICE) => {
                let Some((count, len, sum)) = self.expect else { return Ok(()) };
                if f.payload.len() > 4 && u32be(&f.payload, 0) as usize == self.slices {
                    self.received.extend_from_slice(&f.payload[4..]);
                } else {
                    self.out_of_order = true;
                }
                self.slices += 1;
                if self.fail_after == Some(self.slices) {
                    self.reply(CMD_SLICE, VERDICT_FAILED);
                    self.expect = None;
                } else if self.slices == count {
                    let good = !self.out_of_order && self.received.len() == len && md5(&self.received) == sum;
                    if !self.silent {
                        self.reply(CMD_SLICE, if good { VERDICT_OK } else { VERDICT_FAILED });
                    }
                    self.expect = None;
                    self.gone = good;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn recv(&mut self, timeout: Duration) -> io::Result<Option<Frame>> {
        if self.replies.is_empty() && !timeout.is_zero() {
            std::thread::sleep(timeout.min(Duration::from_millis(2)));
        }
        Ok(self.replies.pop_front())
    }
}

// ---------------------------------------------------------------- the whole update

/// What a failed update means for the camera and the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nothing was sent; the camera is unchanged. Fix the cause and try again.
    Refused,
    /// Nothing was sent because the computer can't be kept from sleeping. Trying again
    /// with [`UpdateOptions::allow_sleep`] is possible.
    SleepNotBlocked,
    /// Something reached the camera and it didn't take the update: the transfer failed,
    /// or the camera kept the version it had before without confirming the file, or
    /// without restarting (then it may still be in update mode, or install the update
    /// when it next starts). Follow [`REPLUG_STEPS`] before anything else. While the
    /// camera is still connected as it was during the update, this user's programs keep
    /// off it until it has been replugged ([`hid::replug_pending`]); a camera that left
    /// the bus meanwhile isn't covered.
    NeedsReplug,
    /// The flashed camera (same serial number) confirmed the file, was seen leaving the
    /// bus to restart, and came back answering steadily with the version it had before:
    /// the update wasn't applied and the camera works as before. It is safe to use, and
    /// to try the update again.
    NotApplied,
    /// The outcome is unknown: the camera didn't come back with the new version, even
    /// after the extra wait ([`Plan::grace`], [`Plan::extension`]), or it came back with
    /// a version that is neither the old nor the new one. By the time [`update_camera`]
    /// returns this the computer is no longer kept awake: follow [`REPLUG_STEPS`]. This
    /// user's programs keep off the camera while it is still connected as it was during
    /// the update ([`hid::replug_pending`]).
    Uncertain,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateError {
    pub kind: Failure,
    pub message: String,
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

fn refused(message: impl Into<String>) -> UpdateError {
    UpdateError { kind: Failure::Refused, message: message.into() }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct UpdateOptions {
    /// Go on even if the computer can't be kept from sleeping.
    pub allow_sleep: bool,
}

/// Is updating `dev` to `want` allowed? Only a C40 that reports a serial number and a
/// version older than `want`.
pub fn check_update(dev: &DeviceVersion, want: &str) -> Result<(), String> {
    if !dev.product.contains("C40") {
        return Err(format!("this package is for the C40, but the camera says it is '{}'", dev.product));
    }
    if dev.serial.is_empty() {
        return Err("the camera didn't report a serial number".into());
    }
    match firmware::is_newer(want, &dev.firmware) {
        Some(true) => Ok(()),
        Some(false) => Err(format!("the camera already has {} (the package is {want})", dev.firmware)),
        None => Err(format!("can't compare the camera's version '{}' with {want}", dev.firmware)),
    }
}

/// Everything the update needs from the outside world. [`update_camera`] uses the real
/// camera and computer; [`SimTarget`] stands in for both.
pub trait Target {
    /// The effective user ID the update runs as (0 is root, which is refused).
    fn euid(&self) -> u32;
    /// How many C40s are connected.
    fn cameras(&self) -> usize;
    /// Keep every other process and thread off the camera until the end. From the start
    /// of this, job-control stops (Ctrl+Z) are ignored: a stopped updater would keep the
    /// camera from everything else.
    fn lock(&mut self) -> Result<(), String>;
    /// Did this user's last update reach the camera without ending cleanly, the camera
    /// not having been replugged since ([`hid::replug_pending`])?
    fn replug_pending(&self) -> bool;
    /// What the locked camera reports before the update.
    fn device_version(&mut self) -> Result<DeviceVersion, String>;
    /// Keep other programs from streaming video until the camera has left the bus to
    /// restart, or the update has ended.
    fn reserve_video(&mut self) -> Result<(), String>;
    /// `Err` (why, for a refusal) if an app uses the camera's microphone or speaker.
    fn audio_in_use(&mut self) -> Result<(), String>;
    /// Keep the computer from sleeping; `Err` says why it can't. The other protections
    /// that could be taken (the lid lock, GNOME's logout and suspend inhibitor) are kept
    /// either way, until the end.
    fn keep_awake(&mut self) -> Result<(), String>;
    /// Ignore Ctrl+C, terminal hang-ups and termination requests until the end.
    fn ignore_signals(&mut self);
    /// Record that the update is about to reach the camera, before anything is sent
    /// ([`hid::UpdateLock::mark_unfinished`]). `Err`: it couldn't be recorded.
    fn mark_unfinished(&mut self) -> Result<(), String>;
    /// Remove that record: the update ended in a state that needs no replug.
    fn clear_unfinished(&mut self);
    fn link(&mut self) -> Result<&mut dyn Link, String>;
    /// Close the vendor channel before the camera restarts. Everything else stays held,
    /// including the video reservation (see [`Target::reserve_video`]).
    fn release(&mut self);
    /// The firmware reported by the camera with this serial number, if it answers.
    fn firmware_of(&mut self, serial: &str) -> Option<String>;
    /// Was the flashed camera seen leaving the bus since [`Target::release`] (while
    /// [`Target::firmware_of`] looked for it)?
    fn camera_left(&self) -> bool;
    /// The time, as the wait for the camera measures it.
    fn now(&self) -> Instant {
        Instant::now()
    }
    /// Let `d` pass (between two looks for the camera, and while it settles).
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d)
    }
}

/// Timing of one update run.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub timing: Timing,
    /// How often to look for the camera after its verdict.
    pub poll_every: Duration,
    /// How long to wait for it to come back with the new version (23 s in a real update).
    pub restart_timeout: Duration,
    /// How much longer to wait when it hasn't by then, still holding the lock, the
    /// sleep and logout inhibitors and the signal guard. [`Progress::Slow`] marks the
    /// start of this.
    pub grace: Duration,
    /// A camera that has kept answering with one other version than the package's,
    /// without a gap, for at least this long by the end of the wait has settled on it
    /// (then [`Failure::NotApplied`], [`Failure::NeedsReplug`] or [`Failure::Uncertain`],
    /// see [`run_update`]). Answers with another version never end the wait early: the
    /// camera may still be about to restart and write the update.
    pub not_applied_after: Duration,
    /// At the end of the wait, a camera that answered within this long but hasn't
    /// settled (it doesn't answer now, so it may be restarting, or it answers another
    /// version, but not for `not_applied_after` yet) is waited for, up to `extension`
    /// more. Several times the ~21 s a restart kept it off the bus in a real update.
    pub restart_window: Duration,
    /// How much longer to wait, still holding everything, for such a camera: until it is
    /// back with the new version, settles on another one, or has been silent for
    /// `restart_window`. At least `restart_window + not_applied_after`.
    pub extension: Duration,
    /// How long to keep holding everything once the new version is seen, so the camera
    /// can finish its first start before other programs write settings.
    pub settle: Duration,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            timing: Timing::default(),
            poll_every: Duration::from_secs(1),
            restart_timeout: Duration::from_secs(300),
            grace: Duration::from_secs(600),
            not_applied_after: Duration::from_secs(20),
            restart_window: Duration::from_secs(120),
            extension: Duration::from_secs(180),
            settle: Duration::from_secs(15),
        }
    }
}

/// Refusal for an update run as root: its update marker belongs to root, so the user's
/// own programs (app, c40ctl, daemon) can't see it and would keep using the camera.
pub const ROOT_REFUSED: &str = "Don't run the firmware installer as root (sudo): your other programs couldn't see the update and would keep using the camera. Install the udev rule (see README) and run it as your user.";

/// Refusal while an app uses the camera's microphone or speaker.
const AUDIO_BUSY: &str = "The camera's microphone or speaker is in use. Close apps that use them (calls, recorders, browser tabs) and try again; nothing was sent.";

/// Refusal while another program streams the camera's video.
const VIDEO_BUSY: &str = "Another application is using the camera's video (a video call, a browser tab or a camera app). Close it and try again; nothing was sent.";

/// Refusal while the last update's camera hasn't been replugged ([`hid::replug_pending`]).
const UNFINISHED: &str = concat!("The last firmware update didn't finish. ", crate::unseen_end_wait!(), crate::replug_steps!(), " Nothing was sent.");

/// The update flow, independent of whether the camera is real. Returns the firmware
/// version the camera reports after restarting.
///
/// From just before the first frame goes out, a record of the unfinished update keeps
/// this user's other programs off the camera ([`hid::replug_pending`]). It is removed
/// when the update ends in a state that needs no replug: success, or
/// [`Failure::NotApplied`]. Every other end (and a crash, or a kill) leaves it, until the
/// camera is replugged.
///
/// `progress` is called on this thread, partly from inside the paced slice loop: it
/// must return at once and never block (see [`install`]).
pub fn run_update(target: &mut dyn Target, pkg: &Package, opts: &UpdateOptions, plan: &Plan, progress: &mut dyn FnMut(Progress)) -> Result<String, UpdateError> {
    // Before anything else: as root, the update would be invisible to the user's own
    // programs, which would go on using the camera during it.
    if target.euid() == 0 {
        return Err(refused(ROOT_REFUSED));
    }
    let want = pkg.version.clone().ok_or_else(|| refused("the package has no version"))?;
    let data = read_verified(pkg).map_err(refused)?;
    // The lock first: an update already running is then reported as such, whatever the
    // cameras look like meanwhile (the one being updated may be restarting).
    target.lock().map_err(refused)?;
    // Then an earlier update that didn't finish: its camera may still be in update mode,
    // and must be replugged before anything else, a new update included. (This thread
    // holds the lock, so nothing else here would refuse.)
    if target.replug_pending() {
        return Err(refused(UNFINISHED));
    }
    match target.cameras() {
        0 => return Err(refused("the camera isn't connected")),
        1 => {}
        _ => return Err(refused(hid::MORE_THAN_ONE)),
    }
    let dev = target.device_version().map_err(|e| refused(format!("can't read the camera's version: {e}")))?;
    check_update(&dev, &want).map_err(refused)?;
    target.reserve_video().map_err(refused)?;
    target.audio_in_use().map_err(refused)?;
    if let Err(why) = target.keep_awake() {
        if !opts.allow_sleep {
            return Err(UpdateError {
                kind: Failure::SleepNotBlocked,
                message: format!(
                    "The computer can't be kept from sleeping during the update ({why}). Nothing was sent. If you are connected remotely (over SSH), run the update from the computer's own desktop session instead. Or go on anyway: then keep the computer awake, on power and with its lid open yourself, and don't log out, until the update has finished."
                ),
            });
        }
        progress(Progress::SleepNotBlocked);
    }
    target.ignore_signals();
    // Recorded before anything is sent, and kept through a failure, a crash or a kill:
    // the camera may be left in update mode, and every program of this user must keep
    // off it until it has been replugged. If that can't be recorded, nothing is sent.
    target.mark_unfinished().map_err(|e| refused(format!("can't record that the update is starting ({e}). Nothing was sent.")))?;

    let result = match target.link() {
        Ok(link) => install(link, &data, &pkg.md5, &plan.timing, progress),
        Err(e) => {
            // Nothing was sent after all: the camera is as it was.
            target.clear_unfinished();
            return Err(refused(format!("can't reach the camera: {e}")));
        }
    };
    target.release();
    match &result {
        Ok(()) | Err(InstallError::NoVerdict) => {}
        Err(e) => return Err(UpdateError { kind: Failure::NeedsReplug, message: e.to_string() }),
    }

    // The proof is the flashed camera itself reporting the new version.
    progress(Progress::Restarting);
    let before = &dev.firmware;
    match await_restart(target, &dev.serial, &want, plan, progress) {
        Restart::Updated(fw) => {
            target.clear_unfinished();
            Ok(fw)
        }
        // Neither the old version nor the new one: nothing says what happened.
        Restart::Old { fw, waited } if !firmware::same_version(&fw, before) => {
            let minutes = waited.as_secs().div_ceil(60);
            let what = match &result {
                Ok(()) => format!("The camera accepted the update to {want}, but after {minutes} minutes it reports {fw}"),
                Err(e) => format!("{e} After {minutes} minutes the camera reports {fw}, not the update's {want}"),
            };
            Err(UpdateError {
                kind: Failure::Uncertain,
                message: format!("{what}, and it ran {before} before. The computer is no longer kept awake. {REPLUG_STEPS}"),
            })
        }
        // Back with the old version: "not applied" only for a camera that confirmed the
        // file and was seen leaving the bus to restart. One that never confirmed it, or
        // never restarted, may still be in update mode, or install the update the next
        // time it starts.
        Restart::Old { fw, waited } => {
            let minutes = waited.as_secs().div_ceil(60);
            let left = target.camera_left();
            match (&result, left) {
                (Ok(()), true) => {
                    target.clear_unfinished();
                    Err(UpdateError {
                        kind: Failure::NotApplied,
                        message: format!(
                            "After {minutes} minutes the camera still runs {fw}, not {want}: the update wasn't applied. It works as before; it's safe to use it, and to try the update again."
                        ),
                    })
                }
                (Ok(()), false) => Err(UpdateError {
                    kind: Failure::NeedsReplug,
                    message: format!(
                        "The camera accepted the update but never restarted to install it: after {minutes} minutes it still runs {fw}, not {want}, so the update wasn't applied. It may still be in update mode, or install the update the next time it starts. {REPLUG_STEPS}"
                    ),
                }),
                (Err(e), true) => Err(UpdateError {
                    kind: Failure::NeedsReplug,
                    message: format!("{e} It restarted, but after {minutes} minutes it still runs {fw}, not {want}: the update wasn't applied. {REPLUG_STEPS}"),
                }),
                (Err(e), false) => Err(UpdateError {
                    kind: Failure::NeedsReplug,
                    message: format!(
                        "{e} It never restarted: after {minutes} minutes it still runs {fw}, not {want}, so the update wasn't applied. It may still be in update mode. {REPLUG_STEPS}"
                    ),
                }),
            }
        }
        Restart::TimedOut { last_seen, waited } => {
            let minutes = waited.as_secs().div_ceil(60);
            let seen = match last_seen {
                Some(v) if firmware::same_version(&v, before) => format!(" It last reported {v}."),
                Some(v) => format!(" It last reported {v}, and it ran {before} before."),
                None => String::new(),
            };
            let what = match result {
                Ok(()) => format!("The camera accepted the update but hasn't come back with {want} after {minutes} minutes."),
                Err(e) => format!("{e} It hasn't come back with {want} after {minutes} minutes."),
            };
            Err(UpdateError { kind: Failure::Uncertain, message: format!("{what}{seen} The computer is no longer kept awake. {REPLUG_STEPS}") })
        }
    }
}

/// How the wait for the flashed camera ended, and how long it took (without `settle`).
#[derive(Debug, PartialEq)]
enum Restart {
    /// It reports the package's version (and has had time to settle).
    Updated(String),
    /// By the end of the wait it had kept answering with this other version, without a
    /// gap, for at least [`Plan::not_applied_after`].
    Old { fw: String, waited: Duration },
    /// It didn't come back with the package's version, nor settle on another one, in
    /// time. It last reported this other version, if it answered at all.
    TimedOut { last_seen: Option<String>, waited: Duration },
}

/// Poll for the camera with this serial number until it reports `want`: for up to
/// `restart_timeout`, then (after [`Progress::Slow`]) up to `grace` more, then, while it
/// is between two states, up to `extension` more. Everything the target holds stays held
/// meanwhile, and for `settle` after `want` is seen.
///
/// Nothing ends the wait early except the new version. A camera that answers with its
/// old version may still be about to restart and write the update: nothing recorded
/// shows when it stops answering after its verdict, or whether it answers between two
/// restarts. At the end of the wait:
/// - a camera that has kept answering with one other version, without a gap, for at
///   least `not_applied_after` up to then, has settled on it: [`Restart::Old`];
/// - one that answered within the last `restart_window` but hasn't settled (it doesn't
///   answer now, so it may be restarting, or its answers with another version haven't
///   lasted long enough yet) is waited for, up to `extension` more, until it is back with
///   `want`, settles on another version, or has been silent for `restart_window`;
/// - otherwise (it never answered, or not for `restart_window`) [`Restart::TimedOut`].
fn await_restart(target: &mut dyn Target, serial: &str, want: &str, plan: &Plan, progress: &mut dyn FnMut(Progress)) -> Restart {
    let started = target.now();
    let end = plan.restart_timeout + plan.grace;
    let mut slow = false;
    // The other version the camera has kept answering with, without a gap, and since when.
    let mut steady: Option<(String, Instant)> = None;
    // When it last answered at all, and with which version.
    let mut last_answer: Option<Instant> = None;
    // When it was first seen leaving the bus (its hidraw node gone or replaced).
    let mut departed: Option<Instant> = None;
    let mut last_seen: Option<String> = None;
    loop {
        target.sleep(plan.poll_every);
        let answer = target.firmware_of(serial);
        let now = target.now();
        if departed.is_none() && target.camera_left() {
            departed = Some(now);
        }
        match answer {
            Some(fw) if firmware::same_version(&fw, want) => {
                target.sleep(plan.settle);
                return Restart::Updated(fw);
            }
            Some(fw) => {
                if steady.as_ref().is_none_or(|(v, _)| *v != fw) {
                    steady = Some((fw.clone(), now));
                }
                last_answer = Some(now);
                last_seen = Some(fw);
            }
            None => steady = None,
        }
        let waited = now - started;
        if waited >= end {
            if let Some((fw, since)) = &steady
                && now - *since >= plan.not_applied_after
            {
                return Restart::Old { fw: fw.clone(), waited };
            }
            // Answered, or left the bus, recently: it may be restarting or installing.
            let recent = |t: Option<Instant>| t.is_some_and(|t| now - t < plan.restart_window);
            let between_states = recent(last_answer) || recent(departed);
            if !between_states || waited >= end + plan.extension {
                return Restart::TimedOut { last_seen, waited };
            }
        }
        if waited >= plan.restart_timeout && !slow {
            slow = true;
            progress(Progress::Slow);
        }
    }
}

/// Keeps the computer awake during an update. Suspending cuts USB power, and losing
/// power while the camera writes its flash can brick it. Three helpers, each taken on
/// its own and kept if it could be had, and each confirmed rather than assumed: the
/// helper's `cat` only runs once the lock is granted, so a byte echoed through it proves
/// the lock is held (see [`hold`]).
///
/// - A `systemd-inhibit` block lock on sleep, idle and shutdown: the one that decides
///   whether the update may go on without the user's consent
///   ([`UpdateOptions::allow_sleep`]). Before systemd 257, logind lets requests from the
///   lock holder's own user through it: the session's own suspend, restart or power off
///   (from its menu, say, or a power manager other than GNOME's) still go ahead; logind's
///   own actions (the lid, idle) and other users' requests are blocked.
/// - A lock on the lid switch's action (local sessions only).
/// - A GNOME session inhibitor on logout, user switching and suspend: GNOME's logout and
///   switch-user dialogs name the update, and GNOME doesn't suspend the computer when it
///   is idle, whatever the systemd version. It only warns about logging out: that still
///   goes ahead after the dialog's countdown and ends the update, so every warning must
///   also say not to log out.
struct StayAwake {
    sleep: Option<Child>,
    lid: Option<Child>,
    logout: Option<Child>,
}

/// The helpers [`StayAwake`] takes, in this order.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Helper {
    Sleep,
    Lid,
    Logout,
}

/// `gnome-session-inhibit`'s arguments (the command comes after them). The app ID must
/// be the .desktop file's name, or GNOME's logout dialog leaves the entry out. One
/// `--inhibit` with a colon-separated list: the form older gnome-session versions
/// document, which newer ones still accept. With `suspend`, GNOME's power manager
/// doesn't arm its idle suspend while this is held.
/// `idle` too: the screen mustn't blank meanwhile, since a monitor or dock whose USB
/// ports the camera hangs off may cut their power when the screen sleeps.
const GNOME_INHIBIT: &[&str] = &["--app-id", "nuroum-c40", "--reason", "Camera firmware update in progress", "--inhibit", "logout:switch-user:suspend:idle"];

/// Run `program args... cat` and wait until a byte written to it comes back through
/// `cat`. The helpers used here only start their command once they hold what they
/// asked for, and keep it until the command ends, so the echo proves it is held.
fn hold(program: &str, args: &[&str]) -> Result<Child, String> {
    let mut child = Command::new(program)
        .args(args)
        .arg("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group: Ctrl+C or a terminal hang-up must not end it.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{program} isn't available: {e}"))?;
    let echoed = (|| {
        child.stdin.as_mut()?.write_all(b"x").ok()?;
        let out = child.stdout.as_mut()?;
        let mut pfd = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: valid pollfd for the duration of the call.
        if unsafe { libc::poll(&mut pfd, 1, 5000) } <= 0 {
            return None;
        }
        let mut b = [0u8; 1];
        (out.read(&mut b).ok()? == 1).then_some(())
    })();
    if echoed.is_some() {
        return Ok(child);
    }
    let _ = child.kill();
    let _ = child.wait();
    let mut why = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut why);
    }
    let why = why.trim();
    Err(if why.is_empty() { "the system refused the request".into() } else { why.to_string() })
}

fn end(mut child: Child) {
    // `cat` sees end of input and exits, which releases the lock.
    drop((child.stdin.take(), child.stdout.take()));
    let _ = child.wait();
}

/// The version in `systemd-inhibit --version`'s first line, "systemd 255 (255.4-1ubuntu8.4)".
fn systemd_version(version_output: &str) -> Option<u32> {
    let mut words = version_output.lines().next()?.split_whitespace();
    if words.next()? != "systemd" {
        return None;
    }
    let v = words.next()?;
    v[..v.bytes().take_while(u8::is_ascii_digit).count()].parse().ok()
}

/// Does a `systemd-inhibit --version` output show a version that knows
/// `--no-ask-password`? It came with systemd 257, together with the password prompt it
/// suppresses; older ones refuse to start with it. Unknown counts as no: without the
/// option an old one never prompts, and a new one that prompts is refused (or times
/// out) all the same, so nothing is sent.
fn knows_no_ask_password(version_output: &str) -> bool {
    systemd_version(version_output).is_some_and(|v| v >= 257)
}

/// Does this computer's `systemd-inhibit` know `--no-ask-password`?
fn inhibit_knows_no_ask_password() -> bool {
    Command::new("systemd-inhibit")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| knows_no_ask_password(&String::from_utf8_lossy(&out.stdout)))
}

/// `systemd-inhibit`'s arguments for a block lock on `what` (the command comes after
/// them), with `--no-ask-password` first if it is known.
fn inhibit_args(what: &str, no_ask_password: bool) -> Vec<String> {
    let mut args = Vec::new();
    if no_ask_password {
        args.push("--no-ask-password".to_string());
    }
    args.extend([format!("--what={what}"), "--mode=block".into(), "--who=Nuroum C40".into(), "--why=Camera firmware update in progress".into()]);
    args
}

/// A `systemd-inhibit` block lock on `what`, confirmed by [`hold`].
fn inhibitor(what: &str, no_ask_password: bool) -> Result<Child, String> {
    let args = inhibit_args(what, no_ask_password);
    hold("systemd-inhibit", &args.iter().map(String::as_str).collect::<Vec<_>>())
}

impl StayAwake {
    /// Take the three helpers. The second value is the sleep lock's result, the only
    /// one that decides whether the update may go on without the user's consent.
    fn start() -> (Self, Result<(), String>) {
        // Asked once, for both locks.
        let no_ask_password = inhibit_knows_no_ask_password();
        Self::start_with(|helper| match helper {
            Helper::Sleep => inhibitor("sleep:idle:shutdown", no_ask_password),
            // Only local sessions may take this one.
            Helper::Lid => inhibitor("handle-lid-switch", no_ask_password),
            // GNOME only.
            Helper::Logout => hold("gnome-session-inhibit", GNOME_INHIBIT),
        })
    }

    /// Take each helper with `take`, on its own: one that can't be had never keeps the
    /// others from being tried, and whatever was obtained is kept.
    fn start_with(mut take: impl FnMut(Helper) -> Result<Child, String>) -> (Self, Result<(), String>) {
        let sleep = take(Helper::Sleep);
        let lid = take(Helper::Lid).ok();
        let logout = take(Helper::Logout).ok();
        let (sleep, held) = match sleep {
            Ok(child) => (Some(child), Ok(())),
            Err(why) => (None, Err(why)),
        };
        (Self { sleep, lid, logout }, held)
    }
}

impl Drop for StayAwake {
    fn drop(&mut self) {
        // The sleep lock last.
        for helper in [self.logout.take(), self.lid.take(), self.sleep.take()].into_iter().flatten() {
            end(helper);
        }
    }
}

/// The signals that would end the process part-way: Ctrl+C, Ctrl+\, termination
/// requests, a terminal hang-up, and Ctrl+Z (which stops it).
const FATAL_SIGNALS: &[libc::c_int] = &[libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP, libc::SIGTSTP];

/// The job-control stops: Ctrl+Z, and a background process reading or writing its
/// terminal. A stopped process keeps everything it holds.
const STOP_SIGNALS: &[libc::c_int] = &[libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU];

/// Ignores the signals `sigs` for the whole process, and restores their previous
/// handling when dropped. Ignoring rather than catching them keeps `poll` and `write`
/// from being interrupted. Guards that overlap must be dropped in the reverse order of
/// their creation.
struct IgnoreSignals(Vec<(libc::c_int, libc::sigaction)>);

impl IgnoreSignals {
    fn new(sigs: &[libc::c_int]) -> Self {
        let mut saved = Vec::new();
        for &sig in sigs {
            // SAFETY: plain sigaction calls with initialised structures.
            unsafe {
                let mut ignore: libc::sigaction = std::mem::zeroed();
                ignore.sa_sigaction = libc::SIG_IGN;
                libc::sigemptyset(&mut ignore.sa_mask);
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, &ignore, &mut old) == 0 {
                    saved.push((sig, old));
                }
            }
        }
        Self(saved)
    }
}

impl Drop for IgnoreSignals {
    fn drop(&mut self) {
        for (sig, old) in &self.0 {
            // SAFETY: restoring an action obtained from sigaction.
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
    }
}

/// The real camera and computer.
#[derive(Default)]
struct RealTarget {
    // Dropped in this order: video queue, vendor channel, then the protections, the stop
    // guard last of all (`signals` found the stops already ignored, and restores that).
    video: Option<Device>,
    hid: Option<Hid>,
    lock: Option<UpdateLock>,
    awake: Option<StayAwake>,
    signals: Option<IgnoreSignals>,
    /// Job-control stops ignored from the start of `lock()`.
    stops: Option<IgnoreSignals>,
    /// The flashed camera was seen leaving the bus since `release()`.
    left: bool,
}

/// This process's effective user ID.
fn effective_uid() -> u32 {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() }
}

/// What the camera on `hid` reports about itself.
fn read_version(hid: &mut Hid) -> Result<DeviceVersion, String> {
    match hid.request(&Frame::request(DST_AUDIO, cmd::GET_DEVICE_INFO, vec![]), HID_TIMEOUT) {
        Ok(Some(f)) => firmware::parse_device_info(&f.payload).ok_or_else(|| "short device-info reply".to_string()),
        Ok(None) => Err(camera::NO_REPLY.into()),
        Err(e) => Err(e.to_string()),
    }
}

fn query_version(node: &PathBuf) -> Option<DeviceVersion> {
    read_version(&mut Hid::open(node).ok()?).ok()
}

/// The firmware of the camera with this serial number, among the cameras that
/// answered: only the flashed camera itself proves the update, never another C40.
fn firmware_with_serial(answered: impl IntoIterator<Item = DeviceVersion>, serial: &str) -> Option<String> {
    if serial.is_empty() {
        return None;
    }
    answered.into_iter().find(|v| v.serial == serial).map(|v| v.firmware)
}

/// What reserving the capture queue means for the update: `Ok(true)`, it's ours, keep
/// the device open; `Ok(false)`, it couldn't be reserved for another reason (so nothing
/// else streams either), go on without it; `Err`, another program streams: refuse.
fn video_reservation(reserved: io::Result<()>) -> Result<bool, String> {
    match reserved {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Err(VIDEO_BUSY.into()),
        Err(_) => Ok(false),
    }
}

/// Is this video handle stale? Its node answers `ENODEV` once the camera has left the
/// bus or uvcvideo was rebound (a USB reset); any other answer means it may still work.
fn video_gone<T>(probe: &io::Result<T>) -> bool {
    matches!(probe, Err(e) if e.raw_os_error() == Some(libc::ENODEV))
}

/// Does a PCM substream's `status` file (`/proc/asound/cardN/pcmXY/subZ/status`) say
/// that audio flows? It reads `closed` when unused, and `state: RUNNING` while running.
fn substream_running(status: &str) -> bool {
    // An open stream that underran (XRUN), is draining or is paused is in use too.
    status.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| k.trim() == "state" && matches!(v.trim(), "RUNNING" | "XRUN" | "DRAINING" | "PAUSED"))
    })
}

/// Does any PCM substream of this ALSA card (`/proc/asound/cardN`) run? Files that
/// can't be read count as not running.
fn card_running(card: &Path) -> bool {
    let entries = |dir: &Path, prefix: &str| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(prefix)).map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    entries(card, "pcm")
        .iter()
        .flat_map(|pcm| entries(pcm, "sub"))
        .any(|sub| fs::read_to_string(sub.join("status")).is_ok_and(|s| substream_running(&s)))
}

impl Target for RealTarget {
    fn euid(&self) -> u32 {
        effective_uid()
    }

    fn cameras(&self) -> usize {
        hid::find_nodes().len()
    }

    fn lock(&mut self) -> Result<(), String> {
        // A stopped process keeps what it holds: from here on the marker, then the
        // camera, its video and the sleep block, while every other program waits for an
        // update that has stopped. So Ctrl+Z (and the stops for using the terminal from
        // the background) are ignored from now until the end. Ctrl+C still ends the
        // process, which lets go of everything, until ignore_signals().
        self.stops = Some(IgnoreSignals::new(STOP_SIGNALS));
        match UpdateLock::acquire() {
            Ok(lock) => {
                self.lock = Some(lock);
                Ok(())
            }
            Err(e) => {
                self.stops = None;
                Err(e)
            }
        }
    }

    fn replug_pending(&self) -> bool {
        hid::replug_pending()
    }

    fn device_version(&mut self) -> Result<DeviceVersion, String> {
        let lock = self.lock.as_ref().ok_or("the camera isn't locked")?;
        let node = lock.node().to_path_buf();
        let mut hid = Hid::open(&node).map_err(|e| format!("can't open {}: {e}", node.display()))?;
        // Exactly the node that was locked, not one that took its name since.
        if !lock.holds(&hid) {
            return Err("the camera was replugged, or another one plugged in, while it was being locked. Nothing was sent; try again.".into());
        }
        let version = read_version(&mut hid)?;
        self.hid = Some(hid);
        Ok(version)
    }

    fn reserve_video(&mut self) -> Result<(), String> {
        // With exactly one C40 connected (checked under the lock), this is its node.
        let Some(path) = camera::find_video_node() else { return Ok(()) };
        let Ok(dev) = Device::open(&path) else { return Ok(()) };
        if video_reservation(dev.reserve_queue())? {
            self.video = Some(dev);
        }
        Ok(())
    }

    fn audio_in_use(&mut self) -> Result<(), String> {
        // No card found, or nothing readable, counts as not in use.
        if camera::find_sound_cards().iter().any(|card| card_running(card)) { Err(AUDIO_BUSY.into()) } else { Ok(()) }
    }

    fn keep_awake(&mut self) -> Result<(), String> {
        // Whatever could be taken is kept, also when the sleep lock couldn't be.
        let (awake, held) = StayAwake::start();
        self.awake = Some(awake);
        held
    }

    fn ignore_signals(&mut self) {
        self.signals = Some(IgnoreSignals::new(FATAL_SIGNALS));
    }

    fn mark_unfinished(&mut self) -> Result<(), String> {
        let lock = self.lock.as_ref().ok_or("the camera isn't locked")?;
        lock.mark_unfinished().map_err(|e| e.to_string())
    }

    fn clear_unfinished(&mut self) {
        hid::clear_unfinished();
    }

    fn link(&mut self) -> Result<&mut dyn Link, String> {
        let link: &mut dyn Link = self.hid.as_mut().ok_or("the camera isn't open")?;
        Ok(link)
    }

    fn release(&mut self) {
        // The vendor channel only: the video queue stays reserved (see firmware_of).
        self.hid = None;
    }

    fn firmware_of(&mut self, serial: &str) -> Option<String> {
        // Keep other programs from streaming for as long as the camera's video node is
        // there. Once it answers ENODEV (asking sends nothing to the camera), close the
        // stale handle, so a restarted camera comes back under its usual node name.
        // That alone doesn't prove a restart: a USB reset rebinds uvcvideo too.
        if self.video.as_ref().is_some_and(|v| video_gone(&v.querycap())) {
            self.video = None;
        }
        if let Some(lock) = self.lock.as_mut() {
            // The camera left the bus: the locked hidraw node is gone, or its name leads
            // to another one. (usbhid keeps its node through a USB reset.)
            if lock.camera_left() {
                self.left = true;
            }
            lock.follow();
        }
        firmware_with_serial(hid::find_nodes().iter().filter_map(query_version), serial)
    }

    fn camera_left(&self) -> bool {
        self.left
    }
}

/// Update the connected camera with a validated package and wait for it to come back.
/// Returns the firmware version the flashed camera reports afterwards.
///
/// Refuses (sending nothing) when run as root, while the last update's camera hasn't
/// been replugged ([`hid::replug_pending`]), and unless exactly one C40 is connected, it
/// runs an older version, no other program streams its video or uses its microphone or
/// speaker, and the computer can be kept awake (or `opts.allow_sleep`). Ctrl+Z is
/// ignored from the moment the camera is locked, and Ctrl+C and termination signals
/// from just before the transfer. Where it can, it also locks the lid switch's action,
/// and on GNOME keeps the session from suspending when idle and makes the logout dialog
/// name the update (it can't stop a logout, which ends the update); with
/// `opts.allow_sleep` too.
///
/// After the transfer it waits for the camera to come back with the new version: up to
/// 5 minutes, then (with [`Progress::Slow`]) up to 10 more, and up to 3 more if the
/// camera is between two states then, then 15 s for it to settle, keeping other
/// programs off the camera and the computer awake all along.
///
/// `progress` is called on this thread, partly from inside the paced slice loop: it
/// must return at once and never block (see [`install`]).
pub fn update_camera(pkg: &Package, opts: &UpdateOptions, progress: &mut dyn FnMut(Progress)) -> Result<String, UpdateError> {
    let mut target = RealTarget::default();
    run_update(&mut target, pkg, opts, &Plan::default(), progress)
}

/// Stands in for the camera and the computer, so the whole flow runs without hardware.
/// Nothing it does reaches a real camera, lock or record.
pub struct SimTarget {
    pub camera: SimulatedCamera,
    pub before: DeviceVersion,
    /// What the camera reports after restarting; `None`: it never comes back.
    pub after: Option<DeviceVersion>,
    /// Polls after the transfer before it answers again (it doesn't answer before).
    pub restart_polls: usize,
    /// What the camera answers to each poll after the transfer, in order, the last one
    /// repeated: `None` means it isn't on the bus (restarting). When given, this replaces
    /// `after` and `restart_polls`.
    pub answers: Vec<Option<DeviceVersion>>,
    /// The first this many polls without an answer are a camera still on the bus that
    /// just doesn't answer (a busy one): they don't count as leaving it.
    pub silent_on_bus: usize,
    pub cameras: usize,
    pub lock_busy: bool,
    pub video_busy: bool,
    /// An app uses the camera's microphone or speaker.
    pub audio_busy: bool,
    /// The effective user ID the update runs as (a desktop user unless set; 0 is root).
    pub euid: u32,
    pub inhibitor: SimInhibitor,
    /// The record of an unfinished update exists (see [`hid::replug_pending`]): set
    /// to simulate one left by an earlier update. The simulated camera is never
    /// replugged, so only clearing it ends it.
    pub unfinished: bool,
    /// Writing that record fails, with this.
    pub unwritable: Option<String>,
    /// The wait for the camera runs on a clock of its own, which each pause moves on at
    /// once: the real plan's minutes pass in no time, and how fast the machine runs
    /// doesn't change the outcome. Off for a rehearsal, which a person watches.
    pub virtual_clock: bool,
    polls: usize,
    released: bool,
    /// A poll after the transfer found no answer: the camera left the bus.
    left: bool,
    awake: Option<StayAwake>,
    /// How many frames the camera had received when signals began to be ignored.
    signals_ignored_at: Option<usize>,
    /// How many frames the camera had received when the record was written.
    marked_at: Option<usize>,
    /// When the camera first answered after the transfer (on the target's clock).
    came_back: Option<Instant>,
    /// The virtual clock: it started at `epoch`, and this much has passed on it.
    epoch: Instant,
    elapsed: Duration,
}

pub enum SimInhibitor {
    /// Take the real sleep lock, as a real update would (the rehearsal).
    Real,
    Granted,
    Refused(String),
}

impl SimTarget {
    pub fn new(before: DeviceVersion, after: Option<DeviceVersion>) -> Self {
        Self {
            camera: SimulatedCamera::default(),
            before,
            after,
            restart_polls: 2,
            answers: Vec::new(),
            silent_on_bus: 0,
            cameras: 1,
            lock_busy: false,
            video_busy: false,
            audio_busy: false,
            euid: 1000,
            inhibitor: SimInhibitor::Granted,
            unfinished: false,
            unwritable: None,
            virtual_clock: false,
            polls: 0,
            released: false,
            left: false,
            awake: None,
            signals_ignored_at: None,
            marked_at: None,
            came_back: None,
            epoch: Instant::now(),
            elapsed: Duration::ZERO,
        }
    }
}

impl Target for SimTarget {
    fn euid(&self) -> u32 {
        self.euid
    }

    fn cameras(&self) -> usize {
        self.cameras
    }

    fn lock(&mut self) -> Result<(), String> {
        if self.lock_busy { Err(hid::ANOTHER_UPDATE.into()) } else { Ok(()) }
    }

    fn replug_pending(&self) -> bool {
        self.unfinished
    }

    fn device_version(&mut self) -> Result<DeviceVersion, String> {
        Ok(self.before.clone())
    }

    fn reserve_video(&mut self) -> Result<(), String> {
        if self.video_busy { Err(VIDEO_BUSY.into()) } else { Ok(()) }
    }

    fn audio_in_use(&mut self) -> Result<(), String> {
        if self.audio_busy { Err(AUDIO_BUSY.into()) } else { Ok(()) }
    }

    fn keep_awake(&mut self) -> Result<(), String> {
        match &self.inhibitor {
            SimInhibitor::Real => {
                // As the real update does: whatever could be taken is kept.
                let (awake, held) = StayAwake::start();
                self.awake = Some(awake);
                held
            }
            SimInhibitor::Granted => Ok(()),
            SimInhibitor::Refused(why) => Err(why.clone()),
        }
    }

    fn ignore_signals(&mut self) {
        // Recorded, not done: a rehearsal may be stopped with Ctrl+C (no camera is
        // involved), and tests share one process. The real guard is tested through
        // RealTarget.
        self.signals_ignored_at = Some(self.camera.frames);
    }

    fn mark_unfinished(&mut self) -> Result<(), String> {
        if let Some(why) = &self.unwritable {
            return Err(why.clone());
        }
        self.unfinished = true;
        self.marked_at = Some(self.camera.frames);
        Ok(())
    }

    fn clear_unfinished(&mut self) {
        self.unfinished = false;
    }

    fn link(&mut self) -> Result<&mut dyn Link, String> {
        Ok(&mut self.camera)
    }

    fn release(&mut self) {
        self.released = true;
    }

    fn firmware_of(&mut self, serial: &str) -> Option<String> {
        if !self.released {
            return None;
        }
        self.polls += 1;
        let answer = match self.answers.last() {
            Some(last) => self.answers.get(self.polls - 1).unwrap_or(last).clone(),
            None if self.polls < self.restart_polls => None,
            None => self.after.clone(),
        };
        let found = firmware_with_serial(answer, serial);
        match found {
            Some(_) => {
                let now = self.now();
                self.came_back.get_or_insert(now);
            }
            // Not there: in its restart window (unless it is only silent).
            None if self.polls > self.silent_on_bus => self.left = true,
            None => {}
        }
        found
    }

    fn camera_left(&self) -> bool {
        self.left
    }

    fn now(&self) -> Instant {
        if self.virtual_clock { self.epoch + self.elapsed } else { Instant::now() }
    }

    fn sleep(&mut self, d: Duration) {
        if self.virtual_clock {
            self.elapsed += d;
        } else {
            std::thread::sleep(d);
        }
    }
}

/// Rehearse the whole update against a simulated camera: the checks (including the
/// refusal to run as root), keeping the computer awake and warning against logging
/// out, the transfer and the restart wait. Nothing is sent to the camera, and no lock
/// or record of an unfinished update is taken or looked at.
pub fn simulate_update(pkg: &Package, opts: &UpdateOptions, progress: &mut dyn FnMut(Progress)) -> Result<String, UpdateError> {
    let want = pkg.version.clone().ok_or_else(|| refused("the package has no version"))?;
    let before = DeviceVersion { product: "Nuroum C40 (simulated)".into(), hardware: "hw210104".into(), firmware: "V1.0.0.0.R.221114".into(), serial: "SIMULATED".into() };
    let after = DeviceVersion { firmware: want, ..before.clone() };
    let mut target = SimTarget::new(before, Some(after));
    target.inhibitor = SimInhibitor::Real;
    target.euid = effective_uid();
    // The real waits, scaled down.
    let plan = Plan {
        timing: Timing { slice_interval: Duration::from_micros(100), min_gap: Duration::ZERO, ..Timing::default() },
        poll_every: Duration::from_secs(1),
        restart_timeout: Duration::from_secs(30),
        grace: Duration::from_secs(30),
        not_applied_after: Duration::from_secs(2),
        restart_window: Duration::from_secs(12),
        extension: Duration::from_secs(18),
        // The simulated camera has nothing to finish; a short pause shows the step.
        settle: Duration::from_secs(1),
    };
    let version = run_update(&mut target, pkg, opts, &plan, progress)?;
    if target.camera.received() != read_verified(pkg).map_err(refused)? {
        return Err(refused("the simulated camera received different data"));
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        /// When install() started each slice, by its own clock (each test has its own
        /// thread, so its own list).
        pub(super) static SLICE_STARTS: RefCell<Vec<Instant>> = const { RefCell::new(Vec::new()) };
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn fast() -> Timing {
        Timing {
            slice_interval: Duration::ZERO,
            min_gap: Duration::ZERO,
            after_enter: Duration::ZERO,
            after_block_info: Duration::ZERO,
            ack_timeout: Duration::from_millis(20),
            verdict_timeout: Duration::from_millis(20),
        }
    }

    fn sample() -> Vec<u8> {
        (0..20_000u32).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    fn run(cam: &mut SimulatedCamera, data: &[u8], sum: &[u8; 16]) -> (Result<(), InstallError>, Vec<Progress>) {
        let mut seen = Vec::new();
        let r = install(cam, data, sum, &fast(), &mut |p| seen.push(p));
        (r, seen)
    }

    /// Records what goes out and when.
    struct Recorder<L> {
        inner: L,
        sent: Vec<(Instant, Vec<u8>)>,
    }

    impl<L: Link> Link for Recorder<L> {
        fn send(&mut self, f: &Frame) -> io::Result<()> {
            self.sent.push((Instant::now(), f.encode()));
            self.inner.send(f)
        }
        fn recv(&mut self, t: Duration) -> io::Result<Option<Frame>> {
            self.inner.recv(t)
        }
    }

    // ------------------------------------------- frames, against a real update

    #[test]
    fn md5_and_base64_match_known_values() {
        assert_eq!(hid::hex(&md5(b"abc")).replace(' ', ""), "900150983cd24fb0d6963f7d28e17f72");
        // The storage server's Content-MD5 for V1.100.1.5, and the package MD5.
        assert_eq!(base64_decode("O/ZtBG64AFfRL6AyEo2lgw==").unwrap(), unhex("3bf66d046eb80057d12fa032128da583"));
        assert_eq!(base64_decode("not base64!"), None);
    }

    #[test]
    fn block_info_matches_a_real_update_byte_for_byte() {
        let sum: [u8; 16] = unhex("3bf66d046eb80057d12fa032128da583").try_into().unwrap();
        assert_eq!(slice_count(14_943_733), 63_591);
        assert_eq!(
            block_info_frame(14_943_733, &sum).encode(),
            unhex("ffa500010002000100110020bc1cfbca0001000000eb0000f86700e405f53bf66d046eb80057d12fa032128da583")
        );
    }

    #[test]
    fn install_sends_the_known_command_bytes() {
        let data = sample();
        let mut link = Recorder { inner: SimulatedCamera::default(), sent: Vec::new() };
        install(&mut link, &data, &md5(&data), &fast(), &mut |_| {}).unwrap();
        // Enter update mode, as in a real update.
        assert_eq!(link.sent[0].1, unhex("ffa50001ffff0001000100004fd2"));
        // First slice: dst 2, src 1, cmd 0x0012, 239-byte payload, index 0.
        assert_eq!(&link.sent[2].1[..10], &unhex("ffa50001000200010012")[..]);
        assert_eq!(&link.sent[2].1[10..12], &[0x00, 0xef]);
        assert_eq!(&link.sent[2].1[14..18], &[0, 0, 0, 0]);
        assert_eq!(link.sent.len(), 2 + slice_count(data.len()));
        assert_eq!(VERDICT_OK, 0xFFFF_FFFF);
        assert_eq!(VERDICT_FAILED, 0xFFFF_EEEE);
    }

    /// Answers with the real camera's replies, byte for byte from a real update, through
    /// the same parser and report padding as the HID transport.
    struct Replay {
        parser: Parser,
        slices_left: usize,
    }

    impl Replay {
        fn push(&mut self, hex: &str) {
            let mut report = unhex(hex);
            report.resize(hid::REPORT_LEN, 0);
            self.parser.push(&report);
        }
    }

    impl Link for Replay {
        fn send(&mut self, f: &Frame) -> io::Result<()> {
            match f.cmd {
                CMD_ENTER_UPDATE => {
                    // Something unrelated first: it must not be taken for the answer.
                    self.push(&hid::hex(&Frame { dst: 1, src: 2, cmd: 0x00C0, payload: vec![0, 0, 0, 1], crc_ok: true }.encode()).replace(' ', ""));
                    self.push("ffa5000100010002008100045b0100000000");
                }
                CMD_BLOCK_INFO => self.push("ffa50001000100020091000408ff00000000"),
                CMD_SLICE => {
                    self.slices_left -= 1;
                    if self.slices_left == 0 {
                        self.push("ffa500010001000200920004bc74ffffffff");
                    }
                }
                _ => {}
            }
            Ok(())
        }
        fn recv(&mut self, _: Duration) -> io::Result<Option<Frame>> {
            Ok(self.parser.next_frame())
        }
    }

    #[test]
    fn install_accepts_the_real_cameras_replies() {
        let data = sample();
        let mut link = Replay { parser: Parser::default(), slices_left: slice_count(data.len()) };
        assert_eq!(install(&mut link, &data, &md5(&data), &fast(), &mut |_| {}), Ok(()));
    }

    #[test]
    fn a_corrupted_reply_fails_its_crc() {
        let mut bytes = unhex("ffa50001000100020091000408ff00000000");
        bytes[17] ^= 1;
        let mut p = Parser::default();
        p.push(&bytes);
        assert!(!p.next_frame().unwrap().crc_ok);
    }

    #[test]
    fn slices_cover_the_file_and_fit_a_report() {
        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let n = slice_count(data.len());
        let mut rebuilt = Vec::new();
        for i in 0..n {
            let f = slice_frame(&data, i);
            assert!(f.encode().len() <= hid::REPORT_LEN);
            assert_eq!(u32be(&f.payload, 0) as usize, i);
            rebuilt.extend_from_slice(&f.payload[4..]);
        }
        assert_eq!(rebuilt, data);
        assert_eq!(slice_frame(&data, n - 1).payload.len(), 4 + 1000 - 4 * 235);
    }

    // ------------------------------------------------ the transfer

    #[test]
    fn install_delivers_the_file_and_reports_progress() {
        let data = sample();
        let mut cam = SimulatedCamera::default();
        let (r, seen) = run(&mut cam, &data, &md5(&data));
        assert_eq!(r, Ok(()));
        assert_eq!(cam.received(), data);
        let total = slice_count(data.len());
        assert_eq!(seen.first(), Some(&Progress::Starting));
        assert!(seen.contains(&Progress::Sending { sent: total, total }));
        assert_eq!(seen.last(), Some(&Progress::Verifying));
    }

    /// Run install() over 40 slices with `timing`, the camera holding every fourth
    /// write off for 4 ms (as it sometimes did), and check the pacing.
    fn check_pacing(timing: Timing) {
        struct Slow {
            inner: SimulatedCamera,
            n: usize,
            done: Vec<Instant>,
        }
        impl Link for Slow {
            fn send(&mut self, f: &Frame) -> io::Result<()> {
                self.n += 1;
                if f.cmd == CMD_SLICE && self.n.is_multiple_of(4) {
                    std::thread::sleep(Duration::from_millis(4));
                }
                let r = self.inner.send(f);
                self.done.push(Instant::now());
                r
            }
            fn recv(&mut self, t: Duration) -> io::Result<Option<Frame>> {
                self.inner.recv(t)
            }
        }
        let data: Vec<u8> = (0..(SLICE_SIZE * 40) as u32).map(|i| i as u8).collect();
        let mut link = Recorder { inner: Slow { inner: SimulatedCamera::default(), n: 0, done: Vec::new() }, sent: Vec::new() };
        SLICE_STARTS.with(|s| s.borrow_mut().clear());
        assert_eq!(install(&mut link, &data, &md5(&data), &timing, &mut |_| {}), Ok(()));
        // Start to start, on install's own schedule: a clock read in the link comes a
        // little later, by a varying amount, so it can't show this exactly.
        let own = SLICE_STARTS.with(|s| s.borrow().clone());
        assert_eq!(own.len(), 40);
        for k in 1..own.len() {
            assert!(own[k] - own[k - 1] >= timing.slice_interval, "slice {k} started too soon");
        }
        // The pauses after each completed write: each start the link sees is no earlier
        // than install's own, so these are exact.
        let starts: Vec<Instant> = link.sent.iter().map(|s| s.0).collect();
        let done = &link.inner.done;
        assert!(starts[1] - done[0] >= timing.after_enter, "block info too soon after entering update mode");
        assert!(starts[2] - done[1] >= timing.after_block_info, "first slice too soon after the block info");
        for i in 3..starts.len() {
            assert!(starts[i] - done[i - 1] >= timing.min_gap, "no pause after slice {}", i - 3);
        }
    }

    #[test]
    fn install_paces_slices_like_a_real_update() {
        check_pacing(Timing { slice_interval: Duration::from_millis(2), min_gap: Duration::from_millis(1), after_enter: Duration::from_millis(5), after_block_info: Duration::from_millis(2), ..fast() });
        // And with the delays that ship (about 0.15 s for 40 slices).
        check_pacing(Timing::default());
    }

    #[test]
    fn default_timing_is_never_faster_than_a_real_update() {
        // The numbers of a real update. update_camera uses
        // Plan::default().
        let p = Plan::default();
        for t in [Timing::default(), p.timing] {
            assert!(t.slice_interval >= Duration::from_micros(2250), "median start to start");
            assert!(t.min_gap >= Duration::from_millis(1), "pause after each completed write");
            assert!(t.after_enter >= Duration::from_micros(17_700), "after the 0x81 ack");
            assert!(t.after_block_info >= Duration::from_micros(1_500), "after the 0x91 ack");
            assert!(t.ack_timeout >= Duration::from_secs(1), "acks came within 0.6 ms");
            assert!(t.verdict_timeout >= Duration::from_secs(60), "the verdict came 25 s after the last slice");
        }
        // The camera answered again 23 s after its verdict.
        assert!(p.restart_timeout >= Duration::from_secs(120));
        assert!(p.grace >= Duration::from_secs(300));
        assert!(p.not_applied_after >= Duration::from_secs(20));
        assert!(p.settle >= Duration::from_secs(13));
        assert!(p.poll_every <= Duration::from_secs(2));
        // A restart kept the camera off the bus for about 21 s: one that answered within
        // a few times that may be restarting, and must have time to come back and settle.
        assert!(p.restart_window >= Duration::from_secs(60));
        assert!(p.extension >= p.restart_window + p.not_applied_after);
    }

    #[test]
    fn install_stops_before_sending_when_the_camera_refuses() {
        let data = sample();
        let mut cam = SimulatedCamera { refuse: true, ..Default::default() };
        let (r, _) = run(&mut cam, &data, &md5(&data));
        assert!(matches!(r, Err(InstallError::StartFailed(_))), "{r:?}");
        assert!(cam.received().is_empty());
    }

    #[test]
    fn install_reports_a_failed_check_and_a_missing_verdict() {
        let data = sample();
        // Announcing the wrong MD5 makes the camera's check fail.
        let (r, _) = run(&mut SimulatedCamera::default(), &data, &[0; 16]);
        assert_eq!(r, Err(InstallError::Rejected));
        let (r, _) = run(&mut SimulatedCamera { silent: true, ..Default::default() }, &data, &md5(&data));
        assert_eq!(r, Err(InstallError::NoVerdict));
    }

    #[test]
    fn install_reports_where_a_broken_link_stopped() {
        /// Fails every send after `left` frames.
        struct Flaky(SimulatedCamera, usize);
        impl Link for Flaky {
            fn send(&mut self, f: &Frame) -> io::Result<()> {
                if self.1 == 0 {
                    return Err(io::Error::other("unplugged"));
                }
                self.1 -= 1;
                self.0.send(f)
            }
            fn recv(&mut self, t: Duration) -> io::Result<Option<Frame>> {
                self.0.recv(t)
            }
        }
        let data = sample();
        // Two start frames, then 10 slices get through.
        let r = install(&mut Flaky(SimulatedCamera::default(), 12), &data, &md5(&data), &fast(), &mut |_| {});
        assert!(matches!(r, Err(InstallError::Interrupted { sent: 10, .. })), "{r:?}");
    }

    #[test]
    fn install_stops_when_the_camera_gives_up_part_way() {
        let data = sample();
        let mut cam = SimulatedCamera { fail_after: Some(10), ..Default::default() };
        let (r, _) = run(&mut cam, &data, &md5(&data));
        // The failure is noticed at the next check, after 64 slices.
        assert!(matches!(r, Err(InstallError::Interrupted { sent: 64, .. })), "{r:?}");
    }

    #[test]
    fn install_ignores_replies_that_fail_their_crc() {
        /// Marks every reply as corrupted.
        struct Noisy(SimulatedCamera);
        impl Link for Noisy {
            fn send(&mut self, f: &Frame) -> io::Result<()> {
                self.0.send(f)
            }
            fn recv(&mut self, t: Duration) -> io::Result<Option<Frame>> {
                Ok(self.0.recv(t)?.map(|f| Frame { crc_ok: false, ..f }))
            }
        }
        let data = sample();
        let r = install(&mut Noisy(SimulatedCamera::default()), &data, &md5(&data), &fast(), &mut |_| {});
        assert!(matches!(r, Err(InstallError::NotStarted(_))), "{r:?}");
    }

    #[test]
    fn install_discards_stale_frames_before_starting() {
        let data = sample();
        let mut cam = SimulatedCamera::default();
        // A refusal left over from an earlier attempt: taken as the answer, it would
        // stop this one.
        cam.reply(CMD_ENTER_UPDATE, 1);
        let (r, _) = run(&mut cam, &data, &md5(&data));
        assert_eq!(r, Ok(()));
    }

    // ------------------------------------------------ the whole flow

    fn device(firmware: &str, serial: &str) -> DeviceVersion {
        DeviceVersion { product: "Nuroum C40".into(), hardware: "hw210104".into(), firmware: firmware.into(), serial: serial.into() }
    }

    const OLD: &str = "V1.0.0.0.R.221114";
    const NEW: &str = "V9.9.9.9.R.990101";
    /// Neither the old version nor the new one.
    const THIRD: &str = "V5.5.5.5.R.550505";

    /// A directory for one test, removed however the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("c40-dfu-test-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Pkg {
        dir: TempDir,
        pkg: Package,
    }

    fn package(tag: &str) -> Pkg {
        let dir = TempDir::new(tag);
        let path = dir.0.join(format!("General_MC_[Hamedal_C40]_{NEW}.bin"));
        fs::write(&path, zip_of(IMAGE_NAME, &image())).unwrap();
        let pkg = validate(&path).unwrap();
        Pkg { dir, pkg }
    }

    /// For the one run on the real clock, in which the camera comes back: timeouts no
    /// test machine reaches.
    fn plan() -> Plan {
        Plan {
            timing: fast(),
            poll_every: Duration::from_millis(1),
            restart_timeout: Duration::from_secs(5),
            grace: Duration::from_secs(5),
            not_applied_after: Duration::from_millis(5),
            restart_window: Duration::from_millis(50),
            extension: Duration::from_millis(100),
            settle: Duration::ZERO,
        }
    }

    /// The plan update_camera uses, with an instant transfer. On a target's virtual
    /// clock its minutes pass in no time, exactly.
    fn shipped() -> Plan {
        Plan { timing: fast(), ..Plan::default() }
    }

    /// When the shipped plan's wait ends, unless it is extended.
    fn end() -> Duration {
        shipped().restart_timeout + shipped().grace
    }

    /// A simulated camera and computer, on the virtual clock.
    fn sim(before: DeviceVersion, after: Option<DeviceVersion>) -> SimTarget {
        SimTarget { virtual_clock: true, ..SimTarget::new(before, after) }
    }

    /// Answers to the polls after the transfer: runs of `n` polls answered with a version
    /// by camera A1, or not at all (`None`: off the bus). The last answer repeats.
    fn answers(runs: &[(usize, Option<&str>)]) -> Vec<Option<DeviceVersion>> {
        runs.iter().flat_map(|&(n, v)| std::iter::repeat_n(v.map(|v| device(v, "A1")), n)).collect()
    }

    fn update_with(target: &mut SimTarget, pkg: &Package, opts: UpdateOptions, plan: &Plan) -> (Result<String, UpdateError>, Vec<Progress>) {
        // Minutes-long plans only on the virtual clock.
        let longest = plan.restart_timeout + plan.grace + plan.extension + plan.settle;
        assert!(target.virtual_clock || longest <= Duration::from_secs(30), "a long plan on the real clock: use sim()");
        let mut seen = Vec::new();
        let r = run_update(target, pkg, &opts, plan, &mut |p| seen.push(p));
        (r, seen)
    }

    fn update(target: &mut SimTarget, pkg: &Package, opts: UpdateOptions) -> (Result<String, UpdateError>, Vec<Progress>) {
        update_with(target, pkg, opts, &shipped())
    }

    fn slow_notices(seen: &[Progress]) -> usize {
        seen.iter().filter(|p| **p == Progress::Slow).count()
    }

    #[test]
    fn update_succeeds_when_the_flashed_camera_returns_with_the_new_version() {
        let p = package("ok");
        // On the real clock, as a rehearsal runs.
        let mut t = SimTarget::new(device(OLD, "A1"), Some(device(NEW, "A1")));
        let (r, seen) = update_with(&mut t, &p.pkg, UpdateOptions::default(), &plan());
        assert_eq!(r, Ok(NEW.to_string()));
        assert_eq!(t.camera.received(), fs::read(&p.pkg.path).unwrap());
        assert_eq!(seen.last(), Some(&Progress::Restarting));
        // Signals were ignored, and the update recorded as unfinished, before the first
        // frame went out; the record went again once the camera was back.
        assert_eq!(t.signals_ignored_at, Some(0));
        assert_eq!(t.marked_at, Some(0));
        assert!(!t.unfinished);
    }

    #[test]
    fn update_refuses_without_sending_anything() {
        let p = package("refuse");
        type Setup = Box<dyn Fn(&mut SimTarget)>;
        let cases: Vec<(&str, Setup)> = vec![
            ("root", Box::new(|t| t.euid = 0)),
            ("two cameras", Box::new(|t| t.cameras = 2)),
            ("no camera", Box::new(|t| t.cameras = 0)),
            ("same version", Box::new(|t| t.before = device(NEW, "A1"))),
            ("newer camera", Box::new(|t| t.before = device("V9.9.9.9.R.991231", "A1"))),
            ("unreadable version", Box::new(|t| t.before = device("V1.0.0.0", "A1"))),
            ("other product", Box::new(|t| t.before = DeviceVersion { product: "Nuroum C30".into(), ..device(OLD, "A1") })),
            ("no serial", Box::new(|t| t.before = device(OLD, ""))),
            ("lock busy", Box::new(|t| t.lock_busy = true)),
            ("video busy", Box::new(|t| t.video_busy = true)),
            ("audio busy", Box::new(|t| t.audio_busy = true)),
            ("last update unfinished", Box::new(|t| t.unfinished = true)),
        ];
        for (what, setup) in cases {
            let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
            setup(&mut t);
            let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
            assert_eq!(r.as_ref().map_err(|e| e.kind), Err(Failure::Refused), "{what}: {r:?}");
            assert_eq!(t.camera.frames, 0, "{what}: something was sent");
            assert_eq!(t.signals_ignored_at, None, "{what}: signals ignored for a refusal");
            assert_eq!(t.marked_at, None, "{what}: recorded as unfinished");
        }
    }

    #[test]
    fn root_is_refused_before_anything_else() {
        let p = package("root");
        // Even another update running, or no camera at all, comes second.
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        (t.euid, t.lock_busy, t.cameras) = (0, true, 0);
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!((e.kind, e.message.as_str()), (Failure::Refused, ROOT_REFUSED));
        assert!(e.message.contains("sudo") && e.message.contains("udev rule") && e.message.contains("as your user"));
    }

    #[test]
    fn a_running_update_is_reported_before_the_camera_count() {
        let p = package("order");
        // The camera being updated by someone else may be restarting (none there) or
        // be joined by another: either way, what the user must hear is the update.
        for cameras in [0, 1, 2] {
            let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
            (t.lock_busy, t.cameras) = (true, cameras);
            let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
            assert_eq!(e.message, hid::ANOTHER_UPDATE, "{cameras} camera(s)");
        }
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.cameras = 2;
        assert_eq!(update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err().message, hid::MORE_THAN_ONE);
    }

    #[test]
    fn a_microphone_or_speaker_in_use_is_refused() {
        let p = package("audio");
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.audio_busy = true;
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!((e.kind, e.message.as_str()), (Failure::Refused, AUDIO_BUSY));
        assert_eq!(t.camera.frames, 0);
    }

    #[test]
    fn update_needs_consent_to_run_without_a_sleep_block() {
        let p = package("sleep");
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.inhibitor = SimInhibitor::Refused("remote session".into());
        let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
        let e = r.unwrap_err();
        assert_eq!(e.kind, Failure::SleepNotBlocked);
        assert!(e.message.contains("remote session") && e.message.contains("don't log out"), "{}", e.message);
        assert_eq!(t.camera.frames, 0);
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.inhibitor = SimInhibitor::Refused("remote session".into());
        let (r, seen) = update(&mut t, &p.pkg, UpdateOptions { allow_sleep: true });
        assert_eq!(r, Ok(NEW.to_string()));
        assert!(seen.contains(&Progress::SleepNotBlocked));
    }

    #[test]
    fn each_protection_is_taken_on_its_own() {
        // GNOME is asked not to suspend on its own either, not only to warn at logout.
        assert_eq!(GNOME_INHIBIT[GNOME_INHIBIT.len() - 2..], ["--inhibit", "logout:switch-user:suspend:idle"]);
        // This test starts processes: stand-ins for the helpers, holding nothing.
        let _spawning = hid::tests::spawning();
        let stand_in = || hold("env", &[]);
        let mut asked = Vec::new();
        let (awake, held) = StayAwake::start_with(|helper| {
            asked.push(helper);
            if helper == Helper::Sleep { Err("refused".to_string()) } else { stand_in() }
        });
        // No sleep lock: the update needs consent, and the other two are still kept.
        assert_eq!(asked, [Helper::Sleep, Helper::Lid, Helper::Logout]);
        assert_eq!(held, Err("refused".to_string()));
        assert!(awake.sleep.is_none() && awake.lid.is_some() && awake.logout.is_some());
        drop(awake);
        // Only the sleep lock decides.
        let (awake, held) = StayAwake::start_with(|helper| if helper == Helper::Sleep { stand_in() } else { Err("not here".to_string()) });
        assert_eq!(held, Ok(()));
        assert!(awake.sleep.is_some() && awake.lid.is_none() && awake.logout.is_none());
    }

    #[test]
    fn update_only_trusts_the_camera_it_flashed() {
        let p = package("serial");
        // Another C40 (different serial) shows up with the new version; ours never returns.
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "B2")));
        let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(r.map_err(|e| e.kind), Err(Failure::Uncertain));
        // Ours restarts, but comes back on the old version (decided at the end of the wait).
        let mut t = sim(device(OLD, "A1"), Some(device(OLD, "A1")));
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::NotApplied);
        assert!(e.message.contains(OLD), "{}", e.message);
    }

    #[test]
    fn old_answers_never_end_the_wait_early() {
        let p = package("old");
        // Gone for a poll (restarting), then back with the old version for good: only at
        // the end of the whole wait does that count as "not applied".
        let mut t = sim(device(OLD, "A1"), Some(device(OLD, "A1")));
        let (r, seen) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(t.elapsed, end(), "decided exactly at the end of the wait");
        let e = r.unwrap_err();
        assert_eq!(e.kind, Failure::NotApplied);
        for says in ["After 15 minutes", "wasn't applied", "safe to use", "try the update again", OLD] {
            assert!(e.message.contains(says), "{}", e.message);
        }
        assert_eq!(slow_notices(&seen), 1);
        assert!(!t.unfinished, "nothing left to replug");
        // Old answers that can't have lasted long enough, even after the extension: the
        // outcome is unknown.
        let long = Plan { not_applied_after: Duration::from_secs(3600), ..shipped() };
        let mut t = sim(device(OLD, "A1"), Some(device(OLD, "A1")));
        let e = update_with(&mut t, &p.pkg, UpdateOptions::default(), &long).0.unwrap_err();
        assert_eq!(e.kind, Failure::Uncertain);
        assert_eq!(t.elapsed, end() + long.extension);
        assert!(e.message.contains(&format!("It last reported {OLD}.")), "{}", e.message);
    }

    #[test]
    fn not_applied_needs_a_verdict_a_restart_and_the_old_version() {
        let p = package("notapplied");
        // `silent`: the camera never gives its verdict. Polls it doesn't answer are its
        // restart: it was off the bus.
        let run = |silent: bool, script: &[(usize, Option<&str>)]| {
            let mut t = sim(device(OLD, "A1"), None);
            t.camera.silent = silent;
            t.answers = answers(script);
            let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
            (e, t.unfinished)
        };
        // Confirmed, restarted, back with the old version: not applied, nothing to replug.
        let (e, unfinished) = run(false, &[(2, None), (1, Some(OLD))]);
        assert_eq!(e.kind, Failure::NotApplied, "{}", e.message);
        for says in ["wasn't applied", "safe to use", "try the update again", OLD, NEW] {
            assert!(e.message.contains(says), "{}", e.message);
        }
        assert!(!e.message.contains("plug"), "{}", e.message);
        assert!(!unfinished);
        // Confirmed, but never seen leaving the bus: it may still be in update mode, or
        // install the update the next time it starts.
        let (e, unfinished) = run(false, &[(1, Some(OLD))]);
        assert_eq!(e.kind, Failure::NeedsReplug, "{}", e.message);
        for says in ["never restarted", "wasn't applied", "update mode", "the next time it starts", OLD, NEW] {
            assert!(e.message.contains(says), "{}", e.message);
        }
        assert!(e.message.ends_with(REPLUG_STEPS), "{}", e.message);
        assert!(unfinished);
        // No verdict, whether or not it restarted: what it did with the file is unknown.
        let no_verdict = InstallError::NoVerdict.to_string();
        for script in [&[(1, Some(OLD))][..], &[(2, None), (1, Some(OLD))][..]] {
            let (e, unfinished) = run(true, script);
            assert_eq!(e.kind, Failure::NeedsReplug, "{script:?}: {}", e.message);
            assert!(e.message.starts_with(&no_verdict) && e.message.contains("wasn't applied"), "{}", e.message);
            assert!(e.message.ends_with(REPLUG_STEPS) && !e.message.contains("safe to use"), "{}", e.message);
            assert!(unfinished);
        }
    }

    #[test]
    fn a_third_version_is_an_unknown_outcome() {
        let p = package("third");
        let mut t = sim(device(OLD, "A1"), None);
        t.answers = answers(&[(2, None), (1, Some(THIRD))]);
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::Uncertain, "{}", e.message);
        for says in [OLD, NEW, THIRD, "no longer kept awake", REPLUG_STEPS] {
            assert!(e.message.contains(says), "{}", e.message);
        }
        assert!(!e.message.contains("safe to use"), "{}", e.message);
        assert!(t.unfinished);
    }

    #[test]
    fn a_camera_that_answered_and_then_vanished_is_an_unknown_outcome() {
        let p = package("vanished");
        // Old answers for a while after its verdict, then gone, maybe writing the update.
        let mut t = sim(device(OLD, "A1"), None);
        t.answers = answers(&[(100, Some(OLD)), (1, None)]);
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::Uncertain, "{}", e.message);
        // Silent for longer than the restart window by the end: decided then.
        assert_eq!(t.elapsed, end());
        for says in [format!("It last reported {OLD}."), "no longer kept awake".into(), REPLUG_STEPS.into()] {
            assert!(e.message.contains(&says), "{}", e.message);
        }
        assert!(t.unfinished);
    }

    #[test]
    fn a_camera_between_two_states_at_the_end_is_waited_for() {
        let p = package("extension");
        let plan = shipped();
        let secs = Duration::from_secs;
        let run = |answered: Vec<Option<DeviceVersion>>| {
            let mut t = sim(device(OLD, "A1"), None);
            t.answers = answered;
            let (r, seen) = update(&mut t, &p.pkg, UpdateOptions::default());
            (r.map_err(|e| e.kind), slow_notices(&seen), t.elapsed)
        };
        // Old answers up to the last second, then a restart into the new version.
        let (r, slow, took) = run(answers(&[(899, Some(OLD)), (20, None), (1, Some(NEW))]));
        assert_eq!((r, slow, took), (Ok(NEW.to_string()), 1, secs(920) + plan.settle));
        // The same, but it doesn't come back: unknown, once the restart window has
        // passed since it was last seen. It left the bus at 900 s (the simulated camera
        // is off the bus while it doesn't answer), which counts like an answer.
        let (r, _, took) = run(answers(&[(899, Some(OLD)), (1, None)]));
        assert_eq!((r, took), (Err(Failure::Uncertain), secs(900) + plan.restart_window));
        // Silent but on the bus, then gone just before the deadline: the departure alone
        // earns the extension, and a return with the new version still counts.
        let mut t = sim(device(OLD, "A1"), None);
        (t.answers, t.silent_on_bus) = (answers(&[(925, None), (1, Some(NEW))]), 895);
        let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(r, Ok(NEW.to_string()));
        // Without that departure, the same silence is decided at the deadline.
        let mut t = sim(device(OLD, "A1"), None);
        (t.answers, t.silent_on_bus) = (answers(&[(925, None), (1, Some(NEW))]), 925);
        let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(r.map_err(|e| e.kind), Err(Failure::Uncertain));
        // Back with the old version after a restart, just before the end: not applied,
        // once that has lasted.
        let (r, _, took) = run(answers(&[(890, None), (1, Some(OLD))]));
        assert_eq!((r, took), (Err(Failure::NotApplied), secs(891) + plan.not_applied_after));
        // Answers that never settle: the extension ends it.
        let flapping = (0..1200).map(|i| (i % 2 == 0).then(|| device(OLD, "A1"))).collect();
        let (r, _, took) = run(flapping);
        assert_eq!((r, took), (Err(Failure::Uncertain), end() + plan.extension));
        // Settled on the old version, or never answered: decided at the end, not extended.
        let (r, _, took) = run(answers(&[(2, None), (1, Some(OLD))]));
        assert_eq!((r, took), (Err(Failure::NotApplied), end()));
        let (r, _, took) = run(answers(&[(1, None)]));
        assert_eq!((r, took), (Err(Failure::Uncertain), end()));
    }

    #[test]
    fn a_slow_camera_gets_the_grace_period_with_everything_still_held() {
        let p = package("grace");
        // Back only after the restart timeout, within the grace period: one Slow notice,
        // then success.
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.restart_polls = 400;
        let (r, seen) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(r, Ok(NEW.to_string()));
        assert_eq!(slow_notices(&seen), 1);
        assert_eq!(&seen[seen.len() - 2..], [Progress::Restarting, Progress::Slow]);
        // Never back: the whole grace period passes, then the outcome is unknown, and
        // the message says what that means now.
        let mut t = sim(device(OLD, "A1"), None);
        let (r, seen) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(t.elapsed, end());
        assert_eq!(slow_notices(&seen), 1);
        let e = r.unwrap_err();
        assert_eq!(e.kind, Failure::Uncertain);
        for says in ["hasn't come back", "after 15 minutes", "no longer kept awake", REPLUG_STEPS] {
            assert!(e.message.contains(says), "{}", e.message);
        }
        // Without a grace period, no notice.
        let mut t = sim(device(OLD, "A1"), None);
        let (r, seen) = update_with(&mut t, &p.pkg, UpdateOptions::default(), &Plan { grace: Duration::ZERO, ..shipped() });
        assert_eq!(r.map_err(|e| e.kind), Err(Failure::Uncertain));
        assert_eq!(slow_notices(&seen), 0);
    }

    #[test]
    fn the_camera_settles_before_the_update_lets_go() {
        let p = package("settle");
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
        // run_update holds the target (lock, inhibitors, signal guard) until it returns.
        assert_eq!(r, Ok(NEW.to_string()));
        assert_eq!(t.now() - t.came_back.unwrap(), shipped().settle);
    }

    #[test]
    fn update_failures_say_whether_the_camera_needs_a_replug() {
        let p = package("fail");
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.camera.refuse = true;
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::NeedsReplug);
        assert!(e.message.ends_with(REPLUG_STEPS), "{}", e.message);
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.camera.fail_after = Some(3);
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::NeedsReplug);
        assert!(e.message.ends_with(REPLUG_STEPS), "{}", e.message);
        // No verdict, but the camera comes back updated: that's a success.
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.camera.silent = true;
        assert_eq!(update(&mut t, &p.pkg, UpdateOptions::default()).0, Ok(NEW.to_string()));
        assert!(!t.unfinished);
        // No verdict and it never comes back: uncertain, not a failure to retry.
        let mut t = sim(device(OLD, "A1"), None);
        t.camera.silent = true;
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::Uncertain);
        assert!(e.message.starts_with(&InstallError::NoVerdict.to_string()), "{}", e.message);
        assert!(e.message.ends_with(REPLUG_STEPS), "{}", e.message);
    }

    #[test]
    fn every_replug_instruction_says_how_to_do_it_safely() {
        for says in [
            "Unplug the camera, wait 10 seconds and plug it back in.",
            "with the computer awake and on power",
            "for at least 5 minutes",
            "even if it doesn't show up at first",
            "it may install it while it starts",
            "don't unplug it again meanwhile",
            "Then check its firmware version.",
        ] {
            assert!(REPLUG_STEPS.contains(says), "{says}");
        }
        let failed = [
            InstallError::NotStarted("x".into()),
            InstallError::StartFailed("x".into()),
            InstallError::Interrupted { sent: 1, total: 2, reason: "x".into() },
            InstallError::Rejected,
        ];
        for e in failed {
            assert!(e.to_string().ends_with(REPLUG_STEPS), "{e}");
        }
        assert!(hid::REPLUG_PENDING.ends_with(REPLUG_STEPS));
        assert!(UNFINISHED.starts_with("The last firmware update didn't finish. ") && UNFINISHED.ends_with(&format!("{REPLUG_STEPS} Nothing was sent.")));
        // A record found later: its reader may not have seen how the update ended.
        for text in [UNFINISHED, hid::REPLUG_PENDING] {
            assert!(text.contains(&format!("{UNSEEN_END_WAIT}{REPLUG_STEPS}")), "{text}");
        }
    }

    #[test]
    fn an_update_that_didnt_finish_must_be_replugged_first() {
        let p = package("unfinished");
        // Whatever reached the camera and didn't end cleanly leaves the record, written
        // before the first frame went out, and the next update is refused, sending
        // nothing, until the camera has been replugged.
        type Setup = Box<dyn Fn(&mut SimTarget)>;
        let failures: Vec<(&str, Setup)> = vec![
            ("refused the update", Box::new(|t| t.camera.refuse = true)),
            ("gave up part-way", Box::new(|t| t.camera.fail_after = Some(3))),
            ("never came back", Box::new(|t| t.after = None)),
            ("never restarted", Box::new(|t| t.answers = answers(&[(1, Some(OLD))]))),
            ("third version", Box::new(|t| t.answers = answers(&[(2, None), (1, Some(THIRD))]))),
        ];
        for (what, setup) in failures {
            let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
            setup(&mut t);
            let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
            assert!(matches!(e.kind, Failure::NeedsReplug | Failure::Uncertain), "{what}: {e:?}");
            assert_eq!(t.marked_at, Some(0), "{what}: not recorded before the first frame");
            assert!(t.unfinished, "{what}: the record went");
            let frames = t.camera.frames;
            let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
            assert_eq!((e.kind, e.message.as_str()), (Failure::Refused, UNFINISHED), "{what}");
            assert_eq!(t.camera.frames, frames, "{what}: something was sent");
            assert!(t.unfinished, "{what}");
        }
        // If it can't be recorded, the update doesn't start.
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        t.unwritable = Some("Read-only file system (os error 30)".into());
        let e = update(&mut t, &p.pkg, UpdateOptions::default()).0.unwrap_err();
        assert_eq!(e.kind, Failure::Refused);
        assert!(e.message.contains("Read-only file system") && e.message.ends_with("Nothing was sent."), "{}", e.message);
        assert_eq!(t.camera.frames, 0);
        assert!(!t.unfinished);
    }

    #[test]
    fn only_the_flashed_cameras_answer_counts() {
        let answered = || vec![device(NEW, "B2"), device(OLD, "A1")];
        assert_eq!(firmware_with_serial(answered(), "A1"), Some(OLD.to_string()));
        assert_eq!(firmware_with_serial(answered(), "B2"), Some(NEW.to_string()));
        assert_eq!(firmware_with_serial(vec![device(NEW, "B2")], "A1"), None);
        assert_eq!(firmware_with_serial(Vec::new(), "A1"), None);
        assert_eq!(firmware_with_serial(vec![device(NEW, "")], ""), None, "no serial proves nothing");
    }

    #[test]
    fn the_video_reservation_is_kept_until_the_camera_leaves_the_bus() {
        let err = io::Error::from_raw_os_error;
        assert_eq!(video_reservation(Ok(())), Ok(true));
        assert_eq!(video_reservation(Err(err(libc::EBUSY))), Err(VIDEO_BUSY.into()));
        // Couldn't reserve for another reason: nothing else streams either; go on.
        assert_eq!(video_reservation(Err(err(libc::EINVAL))), Ok(false));
        // During the restart wait: only ENODEV means the camera has gone.
        assert!(video_gone(&Err::<(), _>(err(libc::ENODEV))));
        assert!(!video_gone(&Ok(())));
        assert!(!video_gone(&Err::<(), _>(err(libc::EIO))));
        assert!(!video_gone(&Err::<(), _>(err(libc::EBUSY))));
        assert!(!video_gone(&Err::<(), _>(io::Error::other("unknown"))));
    }

    #[test]
    fn audio_in_use_is_read_from_the_substreams() {
        assert!(substream_running("state: RUNNING\nowner_pid   : 4242\ntrigger_time: 1.5\n"));
        for busy in ["XRUN", "DRAINING", "PAUSED"] {
            assert!(substream_running(&format!("state: {busy}\nowner_pid   : 4242\n")), "{busy}");
        }
        for idle in ["closed\n", "state: PREPARED\nowner_pid   : 4242\n", "state: SETUP\n", "state: RUNNINGX\n", ""] {
            assert!(!substream_running(idle), "{idle:?}");
        }
        // A directory shaped like /proc/asound/cardN.
        let dir = TempDir::new("card");
        let card = dir.0.join("card3");
        for (pcm, status) in [("pcm0c", "closed\n"), ("pcm0p", "state: PREPARED\n")] {
            fs::create_dir_all(card.join(pcm).join("sub0")).unwrap();
            fs::write(card.join(pcm).join("sub0/status"), status).unwrap();
        }
        assert!(!card_running(&card));
        fs::write(card.join("pcm0p/sub0/status"), "state: RUNNING\nowner_pid   : 4242\n").unwrap();
        assert!(card_running(&card));
        fs::remove_dir_all(&card).unwrap();
        assert!(!card_running(&card), "no card means not in use");
    }

    #[test]
    fn no_ask_password_only_for_systemd_257_and_later() {
        assert_eq!(systemd_version("systemd 255 (255.4-1ubuntu8.4)\n+PAM +AUDIT +SELINUX\n"), Some(255));
        assert_eq!(systemd_version("systemd 259 (259.10-1.fc44)\n"), Some(259));
        assert_eq!(systemd_version("systemd 252\n"), Some(252));
        for junk in ["", "\n", "elogind 252", "systemd", "systemd (unknown)"] {
            assert_eq!(systemd_version(junk), None, "{junk:?}");
        }
        for old in ["systemd 252\n", "systemd 255 (255.4-1ubuntu8.4)\n", "systemd 256 (256.11-1.fc41)\n"] {
            assert!(!knows_no_ask_password(old), "{old:?}");
        }
        for new in ["systemd 257 (257.1-1)\n", "systemd 259 (259.10-1.fc44)\n"] {
            assert!(knows_no_ask_password(new), "{new:?}");
        }
        // Unknown counts as no.
        for unknown in ["", "elogind 252", "systemd (unknown)"] {
            assert!(!knows_no_ask_password(unknown), "{unknown:?}");
        }
        // The option goes first, and only where it is known.
        let flag = "--no-ask-password".to_string();
        let without = inhibit_args("sleep:idle:shutdown", knows_no_ask_password("systemd 256 (256.11-1.fc41)\n"));
        assert!(!without.contains(&flag), "{without:?}");
        let with = inhibit_args("sleep:idle:shutdown", knows_no_ask_password("systemd 257 (257.1-1)\n"));
        assert_eq!(with[0], flag);
        assert_eq!(with[1..], without[..]);
        for arg in ["--what=sleep:idle:shutdown", "--mode=block"] {
            assert!(without.iter().any(|a| a == arg), "{without:?}");
        }
    }

    #[test]
    fn update_refuses_a_package_changed_after_validation() {
        let p = package("changed");
        let mut bytes = fs::read(&p.pkg.path).unwrap();
        let n = bytes.len();
        bytes[n / 2] ^= 1;
        fs::write(&p.pkg.path, bytes).unwrap();
        let mut t = sim(device(OLD, "A1"), Some(device(NEW, "A1")));
        let (r, _) = update(&mut t, &p.pkg, UpdateOptions::default());
        assert_eq!(r.map_err(|e| e.kind), Err(Failure::Refused));
        assert_eq!(t.camera.frames, 0);
    }

    #[test]
    fn signals_are_ignored_while_the_guard_lives() {
        let action = |sig| {
            // SAFETY: querying the current action only.
            unsafe {
                let mut cur: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, std::ptr::null(), &mut cur);
                cur.sa_sigaction
            }
        };
        // All signal checks stay in this one test: the actions are process-wide.
        let all = [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU];
        let before = all.map(action);
        // Through the real target, as update_camera has it, with stand-ins for the
        // update marker and the camera's node (this part needs no camera).
        let s = hid::tests::Scratch::new("dfu-signals");
        let mut t = RealTarget::default();
        // A lock that is refused restores them at once.
        s.connect(&[]);
        assert!(t.lock().is_err());
        assert_eq!(all.map(action), before);
        // From the start of the lock, Ctrl+Z can't stop the process that holds it, while
        // Ctrl+C still ends it (which lets go of everything).
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        t.lock().unwrap();
        for &sig in STOP_SIGNALS {
            assert_eq!(action(sig), libc::SIG_IGN, "signal {sig}");
        }
        assert_eq!(action(libc::SIGINT), before[0]);
        // Just before the transfer, nothing can end it either.
        t.ignore_signals();
        for sig in all {
            assert_eq!(action(sig), libc::SIG_IGN, "signal {sig}");
        }
        // SAFETY: SIGINT is ignored right now, so this is a no-op for the process.
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        drop(t);
        assert_eq!(all.map(action), before, "the previous actions must come back");
    }

    #[test]
    fn version_guard() {
        assert!(check_update(&device(OLD, "A1"), NEW).is_ok());
        assert!(check_update(&device(NEW, "A1"), NEW).is_err());
        assert!(check_update(&device("V1.0.0.0.R", "A1"), NEW).is_err());
    }

    // ------------------------------------------------ packages

    /// A stored single-file zip, shaped like the vendor package but tiny.
    fn zip_of(name: &str, content: &[u8]) -> Vec<u8> {
        let crc = crc32fast::hash(content).to_le_bytes();
        let len = (content.len() as u32).to_le_bytes();
        let name_len = (name.len() as u16).to_le_bytes();
        let mut z = vec![0x50, 0x4b, 0x03, 0x04, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]; // local header: version, flags, method, time, date
        z.extend_from_slice(&[&crc[..], &len[..], &len[..], &name_len[..], &[0, 0][..], name.as_bytes(), content].concat());
        let cd = z.len();
        z.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02, 20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // central header up to the date
        z.extend_from_slice(&[&crc[..], &len[..], &len[..], &name_len[..], &[0; 12][..], &[0; 4][..], name.as_bytes()].concat());
        let cd_len = ((z.len() - cd) as u32).to_le_bytes();
        z.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 1, 0, 1, 0]);
        z.extend_from_slice(&[&cd_len[..], &(cd as u32).to_le_bytes()[..], &[0, 0][..]].concat());
        z
    }

    /// A tiny flash image with the real layout: ZL-DVR header and the five partitions.
    fn image() -> Vec<u8> {
        let mut body = Vec::new();
        for (i, name) in EXPECTED_PARTITIONS.iter().enumerate() {
            let data: Vec<u8> = (0..40 + i * 13).map(|b| (b * (i + 3)) as u8).collect();
            let mut h = [0u8; 64];
            h[0..4].copy_from_slice(&0x2705_1956u32.to_be_bytes());
            h[12..16].copy_from_slice(&(data.len() as u32).to_be_bytes());
            h[24..28].copy_from_slice(&crc32fast::hash(&data).to_be_bytes());
            h[32..32 + name.len()].copy_from_slice(name.as_bytes());
            let header_crc = crc32fast::hash(&h); // computed with its own field still zero
            h[4..8].copy_from_slice(&header_crc.to_be_bytes());
            body.extend_from_slice(&h);
            body.extend_from_slice(&data);
        }
        let mut img = vec![0u8; 0x40];
        img[..6].copy_from_slice(b"ZL-DVR");
        img[0x10..0x14].copy_from_slice(&crc32fast::hash(&body).to_le_bytes());
        img[0x14..0x18].copy_from_slice(&0x40u32.to_le_bytes());
        img[0x18..0x1c].copy_from_slice(&((0x40 + body.len()) as u32).to_le_bytes());
        img.extend_from_slice(&body);
        img
    }

    #[test]
    fn validates_and_dry_runs_a_well_formed_package() {
        let p = package("valid");
        assert_eq!(p.pkg.version.as_deref(), Some(NEW));
        assert_eq!(p.pkg.partitions.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), EXPECTED_PARTITIONS);
        let dry = dry_run(&p.pkg).unwrap();
        assert_eq!(dry.frames, slice_count(p.pkg.file_len) + 1);
        // The same bytes under a name without the model are refused.
        let other = p.dir.0.join(format!("General_MC_[Something_Else]_{NEW}.bin"));
        fs::copy(&p.pkg.path, &other).unwrap();
        assert!(validate(&other).is_err());
        // Under the name of the known release, other bytes are refused.
        let known = p.dir.0.join(KNOWN_PACKAGES[0].0);
        fs::copy(&p.pkg.path, &known).unwrap();
        assert!(validate(&known).unwrap_err().contains("differs from the known release"));
    }

    #[test]
    fn damaged_archives_are_rejected_without_panicking() {
        let content = image();
        let zip = zip_of(IMAGE_NAME, &content);
        assert_eq!(unzip_image(&zip).unwrap(), content);
        for n in 0..zip.len() {
            assert!(unzip_image(&zip[..n]).is_err(), "truncated to {n} bytes");
        }
        // Only fields no reader relies on may change: versions, times and dates, file
        // attributes.
        let cd = zip.len() - 22 - (46 + IMAGE_NAME.len());
        let mut may_pass = vec![4, 5, 10, 11, 12, 13];
        may_pass.extend([4, 5, 6, 7, 12, 13, 14, 15, 36, 37, 38, 39, 40, 41].map(|o| cd + o));
        for i in 0..zip.len() {
            let mut z = zip.clone();
            z[i] ^= 0x5a;
            if let Ok(out) = unzip_image(&z) {
                assert!(may_pass.contains(&i), "a flip at byte {i} went unnoticed");
                assert_eq!(out, content);
            }
        }
        let mut appended = zip.clone();
        appended.extend_from_slice(&[0; 100]);
        assert!(unzip_image(&appended).is_err(), "data after the end");
        let mut prefixed = vec![0u8; 16];
        prefixed.extend_from_slice(&zip);
        assert!(unzip_image(&prefixed).is_err(), "data before the start");
        assert!(unzip_image(&zip_of("other.img", &content)).is_err());
        assert!(unzip_image(b"PK nope").is_err());
    }

    #[test]
    fn damaged_images_are_rejected_without_panicking() {
        let img = image();
        assert_eq!(check_image(&img).unwrap().len(), 5);
        for n in 0..img.len() {
            assert!(check_image(&img[..n]).is_err(), "truncated to {n} bytes");
        }
        for i in 0x40..img.len() {
            let mut bad = img.clone();
            bad[i] ^= 0x5a;
            assert!(check_image(&bad).is_err(), "flip at {i:#x} went unnoticed");
        }
        for i in 0..0x40 {
            let mut bad = img.clone();
            bad[i] ^= 0x5a;
            let _ = check_image(&bad); // header flips: must not panic
        }
        assert!(check_image(b"not an image at all, definitely not ZL-DVR............................").is_err());
    }

    #[test]
    fn server_headers_give_size_and_md5() {
        let dump = "HTTP/1.1 301 Moved\r\nLocation: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 14943733\r\nETag: \"3BF66D046EB80057D12FA032128DA583\"\r\nx-oss-object-type: Normal\r\nContent-MD5: O/ZtBG64AFfRL6AyEo2lgw==\r\n\r\n";
        let r = parse_head(dump);
        assert_eq!(r.len, Some(14_943_733));
        assert_eq!(r.md5.map(|m| m.to_vec()), Some(unhex("3bf66d046eb80057d12fa032128da583")));
        // Without Content-MD5, an OSS Normal object's ETag is its MD5.
        let r = parse_head("HTTP/1.1 200 OK\r\nETag: \"3BF66D046EB80057D12FA032128DA583\"\r\nx-oss-object-type: Normal\r\n");
        assert_eq!(r.md5.map(|m| m.to_vec()), Some(unhex("3bf66d046eb80057d12fa032128da583")));
        // Any other ETag is not a checksum.
        assert_eq!(parse_head("HTTP/1.1 200 OK\r\nETag: \"3BF66D046EB80057D12FA032128DA583\"\r\n").md5, None);
        let data = b"abc";
        assert_eq!(Remote { len: Some(3), md5: Some(md5(data)) }.confirms(data), Some(true));
        assert_eq!(Remote { len: None, md5: Some(md5(data)) }.confirms(data), Some(true));
        assert_eq!(Remote { len: Some(4), md5: None }.confirms(data), Some(false));
        assert_eq!(Remote { len: Some(3), md5: None }.confirms(data), None);
        // A wrong MD5 is a mismatch, whether or not the size matches or is known.
        assert_eq!(Remote { len: Some(3), md5: Some([0; 16]) }.confirms(data), Some(false));
        assert_eq!(Remote { len: None, md5: Some(md5(b"abd")) }.confirms(data), Some(false));
    }

    #[test]
    fn a_cached_package_is_reused_only_when_something_vouches_for_it() {
        let data = b"abc";
        let server = |len, sum| -> Result<Remote, String> { Ok(Remote { len, md5: sum }) };
        let offline: Result<Remote, String> = Err("storage server unreachable: timeout".into());
        assert_eq!(cached_copy(&server(Some(3), Some(md5(data))), data, None), Cached::Reuse);
        // The server's word beats the pinned release whenever it can be asked.
        assert_eq!(cached_copy(&server(Some(3), Some(md5(b"abd"))), data, Some(true)), Cached::Refetch);
        assert_eq!(cached_copy(&server(Some(4), None), data, Some(true)), Cached::Refetch);
        // No checksum from the server: nothing vouches for the copy, fetch it again.
        assert_eq!(cached_copy(&server(Some(3), None), data, None), Cached::Refetch);
        assert_eq!(cached_copy(&server(None, None), data, Some(true)), Cached::Refetch);
        // Offline, only an exact known release may be used.
        assert_eq!(cached_copy(&offline, data, Some(true)), Cached::Reuse);
        for pin in [Some(false), None] {
            assert!(matches!(cached_copy(&offline, data, pin), Cached::Fail(e) if e.contains("unreachable")), "{pin:?}");
        }
    }

    #[test]
    fn interrupted_downloads_leave_no_part_files_behind() {
        assert_eq!(part_pid("General_MC_[Hamedal_C40]_V1.100.1.5.R.250605.bin.part-4242"), Some(4242));
        for name in ["x.bin", "x.bin.part-", "x.bin.part-12a", "x.bin.part--1", "x.part"] {
            assert_eq!(part_pid(name), None, "{name}");
        }
        let scratch = TempDir::new("parts");
        let dir = &scratch.0;
        let file = |name: &str| {
            fs::write(dir.join(name), b"partial").unwrap();
            dir.join(name)
        };
        let ours = file(&format!("x.bin.part-{}", std::process::id()));
        let running = file("x.bin.part-1"); // PID 1 always runs
        let dead = file("x.bin.part-4294967"); // above any PID the kernel hands out
        let old = file("y.bin.part-1");
        fs::File::options().write(true).open(&old).unwrap().set_modified(std::time::SystemTime::now() - PART_MAX_AGE - Duration::from_secs(60)).unwrap();
        let package = file("x.bin");
        remove_stale_parts(dir);
        for (path, stays) in [(&ours, true), (&running, true), (&package, true), (&dead, false), (&old, false)] {
            assert_eq!(path.exists(), stays, "{}", path.display());
        }
    }
}
