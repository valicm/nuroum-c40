//! hidraw transport for the C40's vendor HID channel (report ID 5, 255-byte reports),
//! and the locks that keep everything else off the camera during a firmware update, and
//! after one that didn't finish until the camera has been replugged.

use crate::protocol::{Frame, Parser};
use std::cell::Cell;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const REPORT_ID: u8 = 5;
pub const REPORT_LEN: usize = 255;
const HID_ID: &str = "0003:00000627:0000A6BF";

/// Every hidraw node belonging to a C40, found through sysfs (no access to the nodes
/// themselves is needed). Sorted by node name.
pub fn find_nodes() -> Vec<PathBuf> {
    // Tests never see (or open) a real camera: they list their own stand-in files.
    #[cfg(test)]
    {
        tests::NODES.with(|n| n.borrow().clone())
    }
    #[cfg(not(test))]
    {
        sysfs_nodes()
    }
}

#[cfg_attr(test, allow(dead_code))]
fn sysfs_nodes() -> Vec<PathBuf> {
    let Ok(dir) = fs::read_dir("/sys/class/hidraw") else { return Vec::new() };
    let mut entries: Vec<_> = dir.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    entries
        .into_iter()
        .filter(|e| {
            fs::read_to_string(e.path().join("device/uevent"))
                .is_ok_and(|u| u.lines().any(|l| l.eq_ignore_ascii_case(&format!("HID_ID={HID_ID}"))))
        })
        .map(|e| PathBuf::from("/dev").join(e.file_name()))
        .collect()
}

/// The C40's hidraw node (the first one, if several cameras are connected).
pub fn find_node() -> Option<PathBuf> {
    find_nodes().into_iter().next()
}

// ---------------------------------------------------------------- update lock
//
// A firmware update must have the camera to itself: a stray request must not land
// between firmware slices. Two advisory `flock`s, both released if their holder dies:
//
// - The camera's hidraw node itself. Every process that talks to the camera's vendor
//   channel opens it, whatever its user, environment or working directory. Each
//   exchange holds it shared; the updater holds it exclusively, and also takes the new
//   node when the camera re-enumerates after restarting.
// - A per-user marker file, held exclusively for the whole update. New exchanges check
//   it first, so a waiting updater is never starved by back-to-back requests, and
//   other processes of the user can see the update while the camera is restarting and
//   has no node at all. Video previews check it about once a second and stop.
//
// The marker belongs to one user, so it only works because the installer refuses to
// run as root (`dfu::run_update`): the update always runs as the desktop user, who has
// the udev rule's access to the node and whose own programs check that user's marker.
//
// After an update that reached the camera but didn't end cleanly, a record keeps the
// same programs off the camera until it has been replugged (see `replug_pending`).
//
// Only the updater's own thread may skip them.

thread_local! {
    static UPDATER_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Refusal when several C40s are connected: the update must know which one it flashes.
pub(crate) const MORE_THAN_ONE: &str = "More than one C40 is connected. Unplug the others before updating; nothing was sent.";

/// Refusal when another firmware update holds the marker: it may be sending to its
/// camera, or waiting for it to restart (then it may have no node at all).
pub const ANOTHER_UPDATE: &str = "another firmware update is already running; don't unplug any camera until it has finished";

/// Refusal when the camera was replugged, or another one plugged in or unplugged, while
/// the update waited for other programs to let go of it.
const CAMERAS_CHANGED: &str = "The connected cameras changed while waiting for other programs to let go of the camera \
     (it was unplugged or replugged, or another one was plugged in). Nothing was sent. Check that only the camera to \
     update is connected, then try again.";

fn is_updater_thread() -> bool {
    UPDATER_THREAD.with(Cell::get)
}

fn busy() -> io::Error {
    io::Error::new(ErrorKind::ResourceBusy, "a firmware update is in progress")
}

/// Refusal while the last update's camera must be replugged first. Not `ResourceBusy`:
/// that means an update is running, and this one won't end by waiting.
fn replug_first() -> io::Error {
    io::Error::other(REPLUG_PENDING)
}

/// `Ok(true)` if the lock was taken, `Ok(false)` if someone else holds a conflicting one.
fn try_flock(file: &File, operation: libc::c_int) -> io::Result<bool> {
    // SAFETY: flock on a file descriptor we own.
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(false) } else { Err(e) }
}

fn unlock(file: &File) {
    // SAFETY: flock on a file descriptor we own.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

/// The update marker of this process's user.
fn marker_path() -> PathBuf {
    // Tests never touch the real marker: they get a file of their own.
    #[cfg(test)]
    {
        tests::MARKER.with(|m| m.borrow().clone())
    }
    #[cfg(not(test))]
    {
        uid_marker_path()
    }
}

/// `/run/user/<uid>/` (or `/tmp` without a login session), chosen from the user ID
/// rather than the environment, so the app, terminals and the user's services all
/// agree. Each user has their own: another user's processes (root's too) can't see it.
#[cfg_attr(test, allow(dead_code))]
fn uid_marker_path() -> PathBuf {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let run = PathBuf::from(format!("/run/user/{uid}"));
    let dir = if run.is_dir() { run } else { PathBuf::from("/tmp") };
    dir.join(format!("nuroum-c40-update-{uid}.lock"))
}

fn open_existing(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)
}

/// Does another process (or thread) hold the update marker?
fn marker_held() -> bool {
    open_existing(&marker_path()).is_ok_and(|f| matches!(try_flock(&f, libc::LOCK_SH), Ok(false)))
}

/// Held for one exchange with the camera; releases its lock when dropped.
pub enum ExchangeGuard {
    /// This thread runs the update, or there is nothing to coordinate with.
    Free,
    /// Shared lock, held through this file. It is either a `dup` of a node another
    /// object keeps open (a flock belongs to the open file, so the dup shares it and
    /// the drop must release it explicitly) or a node opened just for this exchange.
    Locked(File),
}

impl Drop for ExchangeGuard {
    fn drop(&mut self) {
        if let Self::Locked(f) = self {
            unlock(f);
        }
    }
}

/// Lock an already open node for one exchange.
fn exchange_on(node: &File) -> io::Result<ExchangeGuard> {
    if is_updater_thread() {
        return Ok(ExchangeGuard::Free);
    }
    if marker_held() {
        return Err(busy());
    }
    if replug_pending() {
        // An update that started meanwhile has written its own record: report that.
        return Err(if marker_held() { busy() } else { replug_first() });
    }
    let dup = node.try_clone()?;
    if !try_flock(&dup, libc::LOCK_SH)? {
        return Err(busy());
    }
    Ok(ExchangeGuard::Locked(dup))
}

/// Lock the camera for an exchange that doesn't go through the vendor channel: UVC
/// controls and video streaming. Fails while a firmware update runs, and while the last
/// one's camera must be replugged ([`REPLUG_PENDING`]).
///
/// Without access to the camera's hidraw node (no udev rule) this user can't be running
/// an update, and the installer refuses to run as root, so a `sudo` update can't be
/// running either: that is allowed. (Another user's update is kept apart only by the
/// node lock, which takes that access.)
pub fn camera_guard() -> io::Result<ExchangeGuard> {
    if is_updater_thread() {
        return Ok(ExchangeGuard::Free);
    }
    if marker_held() {
        return Err(busy());
    }
    if replug_pending() {
        // An update that started meanwhile has written its own record: report that.
        return Err(if marker_held() { busy() } else { replug_first() });
    }
    let Some(node) = find_node() else { return Ok(ExchangeGuard::Free) };
    match open_existing(&node) {
        Ok(f) if try_flock(&f, libc::LOCK_SH)? => Ok(ExchangeGuard::Locked(f)),
        Ok(_) => Err(busy()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Ok(ExchangeGuard::Free),
        Err(e) => Err(e),
    }
}

/// Is another process (or thread) in the middle of a firmware update? This user's
/// updates show through the marker, also while the camera restarts and has no node;
/// another user's only while it holds the node, and only if this user can open it.
pub fn update_in_progress() -> bool {
    if is_updater_thread() {
        return false;
    }
    if marker_held() {
        return true;
    }
    find_node().and_then(|n| open_existing(&n).ok()).is_some_and(|f| matches!(try_flock(&f, libc::LOCK_SH), Ok(false)))
}

/// Exclusive hold on the camera for a firmware update. While it exists, every other
/// process and thread of this user gets "a firmware update is in progress" from this
/// crate (vendor commands, UVC controls, previews), and no other process can lock the
/// camera's vendor channel.
pub struct UpdateLock {
    _marker: File,
    /// The camera's node when the lock was taken: the camera being updated.
    node: PathBuf,
    /// Locked nodes: `node` first, then any the camera gets when it restarts.
    nodes: Vec<File>,
}

/// Device number and inode of an open file. A replugged camera's node may get the same
/// name again, but never the same inode.
fn identity(file: &File) -> Option<(u64, u64)> {
    file.metadata().ok().map(|m| (m.rdev(), m.ino()))
}

impl UpdateLock {
    /// Takes the marker, then waits up to 20 s for exchanges in flight to finish, and
    /// checks that the camera is still the only C40 and still on the node it locked.
    /// Must be called on the thread that runs the update.
    pub fn acquire() -> Result<Self, String> {
        let path = marker_path();
        let marker = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .map_err(|e| format!("can't create the update lock {}: {e}", path.display()))?;
        // Other processes probe the marker with a shared lock for microseconds at a time.
        if !retry(Duration::from_secs(1), || try_flock(&marker, libc::LOCK_EX)).map_err(|e| format!("can't lock {}: {e}", path.display()))? {
            return Err(ANOTHER_UPDATE.into());
        }
        // New exchanges now see the marker and stay away; wait for the ones in flight.
        let node = match find_nodes().as_slice() {
            [] => return Err("the camera isn't connected (its HID interface wasn't found)".into()),
            [node] => node.clone(),
            _ => return Err(MORE_THAN_ONE.into()),
        };
        let file = open_existing(&node).map_err(|e| match e.kind() {
            ErrorKind::PermissionDenied => format!(
                "no access to {}. Install the udev rule (see README), replug the camera and try again; nothing was sent.",
                node.display()
            ),
            _ => format!("can't open {}: {e}", node.display()),
        })?;
        if !retry(Duration::from_secs(20), || try_flock(&file, libc::LOCK_EX)).map_err(|e| format!("can't lock {}: {e}", node.display()))? {
            return Err(in_use_message(&lock_holders(&node)));
        }
        // The camera may have been replugged, or another one plugged in, meanwhile.
        still_the_same_camera(&file, &node, &find_nodes())?;
        UPDATER_THREAD.with(|t| t.set(true));
        Ok(Self { _marker: marker, node, nodes: vec![file] })
    }

    /// The camera's hidraw node, as it was locked: the one to open for the update.
    pub fn node(&self) -> &Path {
        &self.node
    }

    /// Is `hid` open on exactly the node that was locked (not on a node that took its
    /// name since)?
    pub fn holds(&self, hid: &Hid) -> bool {
        matches!((identity(&self.nodes[0]), identity(&hid.file)), (Some(a), Some(b)) if a == b)
    }

    /// Also lock C40 nodes that appeared since: the camera gets a new one when it
    /// restarts into the new firmware. Best effort.
    pub fn follow(&mut self) {
        for node in find_nodes() {
            let Ok(file) = open_existing(&node) else { continue };
            let Some(id) = identity(&file) else { continue };
            let known = self.nodes.iter().any(|f| identity(f) == Some(id));
            if !known && matches!(try_flock(&file, libc::LOCK_EX), Ok(true)) {
                self.nodes.push(file);
            }
        }
    }

    /// Has the locked camera left the bus since it was locked? Its node is gone, or its
    /// name now leads to another device file: a node keeps its name and its inode for as
    /// long as its device is there. Asking sends nothing to the camera.
    pub fn camera_left(&self) -> bool {
        let Some(locked) = identity(&self.nodes[0]) else { return false };
        match fs::metadata(&self.node) {
            Ok(m) => (m.rdev(), m.ino()) != locked,
            Err(e) => e.kind() == ErrorKind::NotFound,
        }
    }

    /// Record that this update is about to reach the camera, naming the locked node (see
    /// [`replug_pending`]). Until [`clear_unfinished`] removes the record, or the camera
    /// gets another node (a replug, a restart), this user's other programs keep off it.
    pub fn mark_unfinished(&self) -> io::Result<()> {
        let path = record_path().ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no home directory in the user database, or no machine ID"))?;
        let boot = boot_id().ok_or_else(|| io::Error::other("can't read this boot's ID"))?;
        let node = identity(&self.nodes[0]).ok_or_else(|| io::Error::other("can't identify the camera's node"))?;
        write_record(&path, &Record { boot, node }).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
    }
}

/// After waiting for the lock: `now` (the C40 nodes there are now) must be exactly the
/// locked node, and that name must still lead to the locked file.
fn still_the_same_camera(locked: &File, node: &Path, now: &[PathBuf]) -> Result<(), String> {
    if now.len() > 1 {
        return Err(MORE_THAN_ONE.into());
    }
    let same_name = now.len() == 1 && now[0].as_path() == node;
    let same_file = matches!((identity(locked), fs::metadata(node)), (Some(id), Ok(m)) if id == (m.rdev(), m.ino()));
    if same_name && same_file { Ok(()) } else { Err(CAMERAS_CHANGED.into()) }
}

/// Why the update can't have the camera, naming the programs that hold it if known.
fn in_use_message(holders: &[String]) -> String {
    let (who, what) = match holders {
        [] => (
            "another program (most likely the Nuroum C40 app's video preview, `c40ctl bench` or another c40ctl command)".to_string(),
            "Stop its video preview or quit it",
        ),
        [one] => (one.clone(), "Stop its video preview or quit it"),
        _ => (holders.join(" and "), "Stop their video previews or quit them"),
    };
    format!("The camera is in use by {who}. {what}, then try again; nothing was sent.")
}

/// The programs holding a lock on `node`, as "name (process N)", from /proc/locks.
/// Empty if that can't be read.
fn lock_holders(node: &Path) -> Vec<String> {
    let Ok(meta) = fs::metadata(node) else { return Vec::new() };
    let file = (libc::major(meta.dev()), libc::minor(meta.dev()), meta.ino());
    // The kernel hands /proc/locks out a page at a time and walks its list again for
    // each page, so a page can miss an entry while other locks come and go: try again.
    let pids = (0..5)
        .find_map(|_| {
            let pids = flock_pids(&fs::read_to_string("/proc/locks").ok()?, file);
            (!pids.is_empty()).then_some(pids)
        })
        .unwrap_or_default();
    pids.into_iter()
        .map(|pid| match fs::read_to_string(format!("/proc/{pid}/comm")) {
            Ok(name) if !name.trim().is_empty() => format!("{} (process {pid})", name.trim()),
            _ => format!("process {pid}"),
        })
        .collect()
}

/// PIDs holding a `flock` on the file `(major, minor, inode)`, from the text of
/// /proc/locks: `1: FLOCK  ADVISORY  READ 4242 00:05:1037 0 EOF`, where `00:05` is the
/// file system's device in hex. Waiters (`1: -> FLOCK ...`) hold nothing.
fn flock_pids(locks: &str, file: (u32, u32, u64)) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in locks.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 || f[1] != "FLOCK" {
            continue;
        }
        let mut id = f[5].split(':');
        let parsed = (|| Some((u32::from_str_radix(id.next()?, 16).ok()?, u32::from_str_radix(id.next()?, 16).ok()?, id.next()?.parse().ok()?)))();
        if let (Some(found), Ok(pid)) = (parsed, f[4].parse::<u32>())
            && found == file
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
    }
    pids
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        // The flocks go away when the files close.
        UPDATER_THREAD.with(|t| t.set(false));
    }
}

/// Call `attempt` until it returns `Ok(true)`, an error, or `within` has passed.
fn retry(within: Duration, mut attempt: impl FnMut() -> io::Result<bool>) -> io::Result<bool> {
    let deadline = Instant::now() + within;
    loop {
        if attempt()? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------- unfinished updates
//
// From just before an update sends its first frame until it ends in a state that needs
// no replug (the new version, or the old one after a restart: see `dfu::run_update`), a
// record says so. While it names a camera that is still connected as it was then, this
// user's programs keep off that camera, as they do during the update itself: it may
// still be in update mode with part of a file. That holds for programs that never saw
// the update too (started later, or polling at the wrong moment), and also when the
// updater failed, crashed or was killed.
//
// The record names the boot and the camera's hidraw node (device number and inode). A
// replug, a re-enumeration or a reboot gives the camera another node, which makes the
// record stale, and the next look removes it. It is kept in the user's state directory,
// not next to the marker: /run/user/<uid> is emptied when the user's last session ends,
// and logging out doesn't replug the camera.

/// Refusal while the last update's camera hasn't been replugged (see [`replug_pending`]).
pub const REPLUG_PENDING: &str = concat!("the last firmware update didn't finish. ", crate::unseen_end_wait!(), crate::replug_steps!());

/// The record of an unfinished update: `~/.local/state/nuroum-c40/replug-pending-<machine
/// ID>`, with the home directory taken from the user database, not the environment
/// (like the marker, which follows the uid): a shell, the app and the systemd user
/// service must all find the same record, whatever `$HOME` or `$XDG_STATE_HOME` they
/// were given. The machine ID keeps a home shared between computers (NFS) from mixing
/// up their records: another machine would read one as stale and remove it. `None`
/// without a home directory or a machine ID.
fn record_path() -> Option<PathBuf> {
    // Tests never touch the real record: they get a file of their own.
    #[cfg(test)]
    {
        Some(tests::RECORD.with(|r| r.borrow().clone()))
    }
    #[cfg(not(test))]
    {
        passwd_home().zip(machine_id()).map(|(home, id)| record_path_in(&home, &id))
    }
}

/// The record's path under this home directory, for this machine.
fn record_path_in(home: &Path, machine: &str) -> PathBuf {
    home.join(format!(".local/state/nuroum-c40/replug-pending-{machine}"))
}

/// This machine's ID (`/etc/machine-id`, 32 hex digits), or else its host name, if it is
/// safe in a file name.
fn machine_id() -> Option<String> {
    let id = fs::read_to_string("/etc/machine-id").ok().map(|s| s.trim().to_string());
    if let Some(id) = id.filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Some(id);
    }
    let mut buf = [0u8; 256];
    // SAFETY: the buffer and its length are valid; gethostname NUL-terminates within it
    // on success (the last byte stays 0 if it was truncated).
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&buf).ok()?.to_str().ok()?;
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))).then(|| name.to_string())
}

/// This user's home directory from the user database (`getpwuid_r`), if it is an
/// absolute path.
fn passwd_home() -> Option<PathBuf> {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: zeroed is a valid passwd (null pointers); getpwuid_r fills it, pointing
    // into `buf`, which outlives every use of `pwd` below.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    loop {
        // SAFETY: valid pointers to pwd, buf (with its length) and found.
        let rc = unsafe { libc::getpwuid_r(libc::getuid(), &mut pwd, buf.as_mut_ptr(), buf.len(), &mut found) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || found.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        break;
    }
    // SAFETY: pw_dir is a NUL-terminated string inside `buf`.
    let dir = unsafe { CStr::from_ptr(pwd.pw_dir) };
    let home = PathBuf::from(OsStr::from_bytes(dir.to_bytes()));
    home.is_absolute().then_some(home)
}

/// Where the camera stands, update-wise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateState {
    /// A firmware update runs now ([`update_in_progress`]).
    Running,
    /// None runs, but an earlier one didn't finish and its camera must be replugged
    /// first ([`replug_pending`]).
    ReplugPending,
    /// Neither.
    Clear,
}

/// [`update_in_progress`] and then [`replug_pending`], without a race: an update that
/// starts between the two looks writes its record only after taking the marker, so a
/// record found is checked against the marker again. A running update always wins.
pub fn update_state() -> UpdateState {
    if update_in_progress() {
        return UpdateState::Running;
    }
    if replug_pending() {
        return if update_in_progress() { UpdateState::Running } else { UpdateState::ReplugPending };
    }
    UpdateState::Clear
}

/// This boot's ID: it changes at every boot.
fn boot_id() -> Option<String> {
    #[cfg(test)]
    {
        tests::BOOT_ID.with(|b| b.borrow().clone())
    }
    #[cfg(not(test))]
    {
        read_boot_id()
    }
}

fn read_boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// What the record says: the boot it was written in, and the device number and inode of
/// the camera's node then.
#[derive(Debug, PartialEq)]
struct Record {
    boot: String,
    node: (u64, u64),
}

impl Record {
    /// Two lines: the boot ID, then "rdev ino".
    fn render(&self) -> String {
        format!("{}\n{} {}\n", self.boot, self.node.0, self.node.1)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let boot = lines.next()?.trim();
        let mut id = lines.next()?.split_whitespace();
        let node = (id.next()?.parse().ok()?, id.next()?.parse().ok()?);
        let more = id.next().is_some() || lines.any(|l| !l.trim().is_empty());
        (!boot.is_empty() && !more).then(|| Self { boot: boot.to_string(), node })
    }
}

/// What the record at a path means now.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RecordState {
    /// There is none (or it can't be read: then nothing can be said about it).
    Missing,
    /// It names a camera that is connected as it was then, in this boot.
    Pending,
    /// It doesn't: the camera was replugged or re-enumerated, or the computer restarted.
    /// Anything there that isn't a record counts as stale too.
    Stale,
}

fn record_state(path: &Path) -> RecordState {
    // Not following a symbolic link, and not waiting on whatever else may be there (a
    // FIFO, say).
    let opened = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path);
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return RecordState::Missing,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return RecordState::Stale,
        Err(_) => return RecordState::Missing,
    };
    let mut text = String::new();
    let read = file.metadata().is_ok_and(|m| m.is_file()) && file.take(4096).read_to_string(&mut text).is_ok();
    let Some(record) = read.then(|| Record::parse(&text)).flatten() else { return RecordState::Stale };
    // Without this boot's ID, boots can't be told apart; the node still tells cameras apart.
    let same_boot = boot_id().is_none_or(|b| b == record.boot);
    let connected = find_nodes().iter().any(|n| fs::metadata(n).is_ok_and(|m| (m.rdev(), m.ino()) == record.node));
    if same_boot && connected { RecordState::Pending } else { RecordState::Stale }
}

/// Must the camera be unplugged and plugged back in before anything talks to it? True
/// while this user's last update that reached the camera hasn't ended in a state that
/// needs no replug (it failed, its outcome is unknown, or it crashed), and that camera is
/// still connected as it was then: same boot, same hidraw node. A record that no longer
/// matches is removed, so a replug, a re-enumeration or a reboot ends this by itself.
///
/// Meanwhile [`camera_guard`] and every vendor exchange refuse with [`REPLUG_PENDING`]
/// (except on the thread running an update), and the firmware installer refuses to start.
/// [`update_in_progress`] stays false: no update is running.
pub fn replug_pending() -> bool {
    let Some(path) = record_path() else { return false };
    match record_state(&path) {
        RecordState::Missing => false,
        RecordState::Pending => true,
        RecordState::Stale => {
            // Remove it, unless an update is writing a new one: writing takes the
            // directory's lock too, so look again while holding it.
            let Ok(Some(_dir)) = lock_record_dir(&path, Duration::ZERO) else { return false };
            match record_state(&path) {
                RecordState::Stale => {
                    let _ = fs::remove_file(&path);
                    false
                }
                now => now == RecordState::Pending,
            }
        }
    }
}

/// Remove the record of an unfinished update: the update ended in a state that needs no
/// replug.
pub fn clear_unfinished() {
    if let Some(path) = record_path() {
        let _ = fs::remove_file(path);
    }
}

/// The record's directory, locked exclusively while a record is written or a stale one
/// removed: so a stale record is never removed just after a new one took its place.
/// Waits up to `within`; `Ok(None)` if it stays locked.
fn lock_record_dir(record: &Path, within: Duration) -> io::Result<Option<File>> {
    let dir = record.parent().ok_or_else(|| io::Error::other("the record has no directory"))?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC).open(dir)?;
    Ok(retry(within, || try_flock(&file, libc::LOCK_EX))?.then_some(file))
}

/// Write the record, creating its directory if needed: aside first (mode 0600, without
/// following links), then renamed into place. Readers see all of it or none, and
/// whatever was at its path (a symbolic link, say) is replaced, never written through.
fn write_record(path: &Path, record: &Record) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("the record has no directory"))?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let _dir = lock_record_dir(path, Duration::from_secs(5))?
        .ok_or_else(|| io::Error::new(ErrorKind::ResourceBusy, format!("{} stayed locked", dir.display())))?;
    let new = path.with_extension("new");
    let _ = fs::remove_file(&new);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&new)
        .and_then(|mut f| f.write_all(record.render().as_bytes()))
        .and_then(|()| fs::rename(&new, path));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

// ---------------------------------------------------------------- transport

pub struct Hid {
    file: File,
    parser: Parser,
    pub verbose: bool,
}

impl Hid {
    pub fn open(path: &PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open(path)?;
        Ok(Self { file, parser: Parser::default(), verbose: false })
    }

    fn wait_readable(&self, timeout: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            let mut pfd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32;
            // SAFETY: valid pollfd for the duration of the call.
            let r = unsafe { libc::poll(&mut pfd, 1, ms) };
            if r >= 0 {
                return Ok(r > 0);
            }
            let e = io::Error::last_os_error();
            if e.kind() != ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// Next input report (report ID first), or `None` after `timeout`.
    pub fn read_report(&mut self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        if !self.wait_readable(timeout)? {
            return Ok(None);
        }
        let mut buf = [0u8; REPORT_LEN + 1];
        let n = self.file.read(&mut buf)?;
        if n == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "device closed"));
        }
        Ok(Some(buf[..n].to_vec()))
    }

    /// Write one raw output report (report ID first), e.g. the telephony LED report.
    /// Refused while a firmware update runs.
    pub fn write_report(&mut self, report: &[u8]) -> io::Result<()> {
        let _guard = exchange_on(&self.file)?;
        if self.verbose {
            eprintln!("-> report {}", hex(report));
        }
        self.file.write_all(report)
    }

    /// Discard anything already queued (button presses, stale replies).
    fn drain(&mut self) -> io::Result<()> {
        while self.read_report(Duration::ZERO)?.is_some() {}
        self.parser = Parser::default();
        Ok(())
    }

    /// Send a frame without the exchange lock. Only the firmware updater uses this
    /// directly, from the thread that holds the [`UpdateLock`].
    pub fn send(&mut self, frame: &Frame) -> io::Result<()> {
        let bytes = frame.encode();
        if self.verbose {
            eprintln!("-> {}", hex(&bytes));
        }
        for chunk in bytes.chunks(REPORT_LEN) {
            let mut report = [0u8; REPORT_LEN + 1];
            report[0] = REPORT_ID;
            report[1..1 + chunk.len()].copy_from_slice(chunk);
            self.file.write_all(&report)?;
        }
        Ok(())
    }

    /// Next vendor frame from the camera, whatever its command, or `None` once
    /// `timeout` has passed. Other reports (buttons) are skipped.
    pub fn next_frame(&mut self, timeout: Duration) -> io::Result<Option<Frame>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(f) = self.parser.next_frame() {
                return Ok(Some(f));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.read_report(left)? {
                Some(r) if r.first() == Some(&REPORT_ID) => self.parser.push(&r[1..]),
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// Send a request and wait for its reply (see `protocol::is_reply`).
    /// Refused while a firmware update runs.
    pub fn request(&mut self, frame: &Frame, timeout: Duration) -> io::Result<Option<Frame>> {
        let guard = exchange_on(&self.file)?;
        let reply = self.request_unlocked(frame, timeout);
        drop(guard);
        reply
    }

    fn request_unlocked(&mut self, frame: &Frame, timeout: Duration) -> io::Result<Option<Frame>> {
        self.drain()?;
        self.send(frame)?;
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(f) = self.parser.next_frame() {
                if self.verbose {
                    eprintln!(
                        "<- cmd=0x{:04x} dst=0x{:04x} src=0x{:04x} payload=[{}]{}",
                        f.cmd,
                        f.dst,
                        f.src,
                        hex(&f.payload),
                        if f.crc_ok { "" } else { " (bad crc)" }
                    );
                }
                // A frame that fails its CRC is noise, not an answer.
                if f.crc_ok && crate::protocol::is_reply(frame, &f) {
                    return Ok(Some(f));
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            match self.read_report(left)? {
                Some(r) if r.first() == Some(&REPORT_ID) => self.parser.push(&r[1..]),
                Some(r) if self.verbose => eprintln!("   (ignored report {})", hex(&r)),
                _ => {}
            }
        }
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

    thread_local! {
        /// The update marker this test thread's code uses: never the real one. Nothing
        /// creates this default path; tests that hold a marker point it elsewhere.
        pub(super) static MARKER: RefCell<PathBuf> =
            RefCell::new(std::env::temp_dir().join(format!("c40-hid-test-{}-no-marker", std::process::id())));
        /// The C40 hidraw nodes this test thread's code finds: stand-in files, never
        /// the real nodes. None unless a test sets some.
        pub(super) static NODES: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
        /// The record of an unfinished update this test thread's code uses: never the
        /// real one. Nothing creates this default path; tests that write a record point
        /// it elsewhere.
        pub(super) static RECORD: RefCell<PathBuf> = RefCell::new(
            std::env::temp_dir().join(format!("c40-hid-test-{}-no-record", std::process::id())).join("replug-pending"),
        );
        /// The boot ID this test thread's code sees.
        pub(super) static BOOT_ID: RefCell<Option<String>> = RefCell::new(Some("test-boot".into()));
    }

    /// A new process gets a copy of every open file of this one, until it starts its
    /// program, and with them their locks: a test that checks that a lock went away with
    /// its file could see it still held. Such tests hold this shared (through
    /// [`Scratch`]); a test that starts processes holds it exclusively ([`spawning`]).
    static SPAWN: RwLock<()> = RwLock::new(());

    /// Held by a test while it starts processes.
    pub(crate) fn spawning() -> RwLockWriteGuard<'static, ()> {
        SPAWN.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// A scratch directory for one test, holding its marker, its record of an unfinished
    /// update and its stand-in nodes. Removed when dropped, also when the test fails. At
    /// most one per test: each holds [`SPAWN`] shared.
    pub(crate) struct Scratch {
        dir: PathBuf,
        _no_spawn: RwLockReadGuard<'static, ()>,
    }

    impl Scratch {
        pub(crate) fn new(name: &str) -> Self {
            let no_spawn = SPAWN.read().unwrap_or_else(PoisonError::into_inner);
            let dir = std::env::temp_dir().join(format!("c40-hid-test-{}-{name}.d", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            MARKER.with(|m| *m.borrow_mut() = dir.join("marker.lock"));
            // Its directory doesn't exist yet: writing a record creates it.
            RECORD.with(|r| *r.borrow_mut() = dir.join("state/nuroum-c40/replug-pending"));
            Self { dir, _no_spawn: no_spawn }
        }

        pub(crate) fn marker(&self) -> PathBuf {
            self.dir.join("marker.lock")
        }

        pub(crate) fn record(&self) -> PathBuf {
            self.dir.join("state/nuroum-c40/replug-pending")
        }

        /// A path in this directory, not created.
        pub(crate) fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        /// A stand-in for a camera's hidraw node (or any other empty file).
        pub(crate) fn node(&self, name: &str) -> PathBuf {
            let p = self.dir.join(name);
            fs::write(&p, b"").unwrap();
            p
        }

        /// The cameras `find_nodes()` reports from now on.
        pub(crate) fn connect(&self, nodes: &[&PathBuf]) {
            NODES.with(|n| *n.borrow_mut() = nodes.iter().map(|p| p.to_path_buf()).collect());
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_held_marker_refuses_every_exchange_and_shows_the_update() {
        let s = Scratch::new("marker");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        // Another process holds the marker: an update is waiting or running.
        fs::write(s.marker(), b"").unwrap();
        let marker = open_existing(&s.marker()).unwrap();
        assert!(try_flock(&marker, libc::LOCK_EX).unwrap());
        assert!(update_in_progress());
        assert_eq!(camera_guard().err().map(|e| e.kind()), Some(ErrorKind::ResourceBusy));
        assert_eq!(exchange_on(&open_existing(&node).unwrap()).err().map(|e| e.kind()), Some(ErrorKind::ResourceBusy));
        // Once it's released everything goes through again, and the guard holds the
        // node shared, which keeps an update from starting.
        drop(marker);
        assert!(!update_in_progress());
        let guard = camera_guard().unwrap();
        assert!(matches!(guard, ExchangeGuard::Locked(_)));
        assert!(!try_flock(&open_existing(&node).unwrap(), libc::LOCK_EX).unwrap());
        drop(guard);
        assert!(try_flock(&open_existing(&node).unwrap(), libc::LOCK_EX).unwrap());
    }

    #[test]
    fn the_update_lock_holds_the_marker_and_the_node_it_flashes() {
        let s = Scratch::new("acquire");
        let node = s.node("hidraw3");
        s.connect(&[&node]);
        let lock = UpdateLock::acquire().unwrap();
        assert_eq!(lock.node(), node.as_path());
        assert!(is_updater_thread());
        // No other open of the marker or the node gets even a shared lock.
        assert!(!try_flock(&open_existing(&s.marker()).unwrap(), libc::LOCK_SH).unwrap());
        assert!(!try_flock(&open_existing(&node).unwrap(), libc::LOCK_SH).unwrap());
        // The update talks to exactly the file it locked.
        assert!(lock.holds(&Hid::open(&node).unwrap()));
        assert!(!lock.holds(&Hid::open(&s.node("hidraw4")).unwrap()));
        // A second update is refused while this one runs, and says not to unplug.
        assert_eq!(UpdateLock::acquire().err().as_deref(), Some(ANOTHER_UPDATE));
        assert!(ANOTHER_UPDATE.ends_with("don't unplug any camera until it has finished"));
        drop(lock);
        assert!(!is_updater_thread());
        assert!(try_flock(&open_existing(&s.marker()).unwrap(), libc::LOCK_EX).unwrap());
        assert!(try_flock(&open_existing(&node).unwrap(), libc::LOCK_EX).unwrap());
    }

    #[test]
    fn the_update_lock_needs_exactly_one_camera() {
        let s = Scratch::new("count");
        s.connect(&[]);
        assert!(UpdateLock::acquire().err().is_some_and(|e| e.contains("isn't connected")));
        let (a, b) = (s.node("hidraw0"), s.node("hidraw1"));
        s.connect(&[&a, &b]);
        assert_eq!(UpdateLock::acquire().err().as_deref(), Some(MORE_THAN_ONE));
        // A refusal lets go of the marker at once.
        assert!(!is_updater_thread());
        assert!(try_flock(&open_existing(&s.marker()).unwrap(), libc::LOCK_EX).unwrap());
    }

    #[test]
    fn a_camera_that_changed_while_waiting_is_refused() {
        let s = Scratch::new("changed");
        let node = s.node("hidraw0");
        let locked = open_existing(&node).unwrap();
        assert_eq!(still_the_same_camera(&locked, &node, std::slice::from_ref(&node)), Ok(()));
        let other = s.node("hidraw1");
        assert_eq!(still_the_same_camera(&locked, &node, &[node.clone(), other.clone()]), Err(MORE_THAN_ONE.into()));
        assert_eq!(still_the_same_camera(&locked, &node, &[]), Err(CAMERAS_CHANGED.into()));
        assert_eq!(still_the_same_camera(&locked, &node, std::slice::from_ref(&other)), Err(CAMERAS_CHANGED.into()));
        // Replugged: a new file under the same name, while the locked one is still open.
        fs::rename(&other, &node).unwrap();
        assert_eq!(still_the_same_camera(&locked, &node, std::slice::from_ref(&node)), Err(CAMERAS_CHANGED.into()));
    }

    #[test]
    fn whoever_holds_the_camera_is_named() {
        let locks = "1: FLOCK  ADVISORY  READ  4242 00:05:1037 0 EOF\n\
                     2: FLOCK  ADVISORY  WRITE 77 00:05:2000 0 EOF\n\
                     2: -> FLOCK  ADVISORY  WRITE 99 00:05:1037 0 EOF\n\
                     3: POSIX  ADVISORY  WRITE 55 00:05:1037 0 EOF\n\
                     4: FLOCK  ADVISORY  READ  4242 00:05:1037 0 EOF\n\
                     5: FLOCK  ADVISORY  READ  4243 fd:01:1037 0 EOF\n\
                     6: OFDLCK ADVISORY  READ  -1 00:05:1037 0 EOF\n\
                     7: FLOCK  ADVISORY  READ  5000 00:05:1037 0 EOF\n";
        assert_eq!(flock_pids(locks, (0, 5, 1037)), vec![4242, 5000]);
        assert_eq!(flock_pids(locks, (0xfd, 1, 1037)), vec![4243]);
        assert!(flock_pids("nonsense\n\n1: FLOCK\n", (0, 5, 1037)).is_empty());
        // A real shared lock, as a preview holds it, is found with this process's name.
        // The file goes in /dev/shm if there is one: like devtmpfs, where the camera's
        // node lives, it's a tmpfs, whose device stat and /proc/locks number alike
        // (btrfs, say, doesn't).
        let s = Scratch::new("holders");
        let shm = Path::new("/dev/shm");
        let node = if shm.is_dir() { shm.join(format!("c40-hid-test-{}-holder", std::process::id())) } else { s.path("hidraw0") };
        // Removed however the test ends, a failed assertion included.
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        fs::write(&node, b"").unwrap();
        let _cleanup = RemoveOnDrop(node.clone());
        let held = open_existing(&node).unwrap();
        assert!(try_flock(&held, libc::LOCK_SH).unwrap());
        let me = format!("(process {})", std::process::id());
        let holders = lock_holders(&node);
        assert!(holders.iter().any(|h| h.ends_with(&me)), "{holders:?}");
        let msg = in_use_message(&holders);
        assert!(msg.contains(&me) && msg.contains("Stop its video preview or quit it") && msg.contains("nothing was sent"), "{msg}");
        drop(held);
        // Several, or none known: the likely holders, and the same advice.
        let two = in_use_message(&["nuroum-c40 (process 1)".into(), "c40ctl (process 2)".into()]);
        assert!(two.contains("nuroum-c40 (process 1) and c40ctl (process 2). Stop their video previews or quit them"), "{two}");
        assert!(in_use_message(&[]).contains("the Nuroum C40 app's video preview"));
    }

    #[test]
    fn exclusive_and_shared_locks_exclude_each_other_across_opens() {
        let s = Scratch::new("flock");
        let p = s.node("node");
        let (a, b) = (open_existing(&p).unwrap(), open_existing(&p).unwrap());
        assert!(try_flock(&a, libc::LOCK_EX).unwrap());
        assert!(!try_flock(&b, libc::LOCK_SH).unwrap(), "shared granted under exclusive");
        unlock(&a);
        assert!(try_flock(&b, libc::LOCK_SH).unwrap());
        assert!(!try_flock(&a, libc::LOCK_EX).unwrap(), "exclusive granted under shared");
        drop(b);
        assert!(try_flock(&a, libc::LOCK_EX).unwrap(), "closing the file must release its lock");
    }

    #[test]
    fn exchange_guard_releases_its_shared_lock() {
        let s = Scratch::new("guard");
        let p = s.node("node");
        let (node, other) = (open_existing(&p).unwrap(), open_existing(&p).unwrap());
        {
            let _g = exchange_on(&node).unwrap();
            assert!(!try_flock(&other, libc::LOCK_EX).unwrap(), "an exchange must block an update");
        }
        assert!(try_flock(&other, libc::LOCK_EX).unwrap(), "the guard must release on drop");
        // While another file holds it exclusively, a new exchange is refused as busy.
        let e = exchange_on(&node).err().expect("exchange during an update");
        assert_eq!(e.kind(), ErrorKind::ResourceBusy);
    }

    #[test]
    fn retry_gives_up_after_its_deadline_and_passes_errors_through() {
        let started = Instant::now();
        assert!(!retry(Duration::from_millis(60), || Ok(false)).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(60));
        let mut n = 0;
        assert!(retry(Duration::from_secs(1), || {
            n += 1;
            Ok(n == 3)
        })
        .unwrap());
        assert!(retry(Duration::from_secs(1), || Err(io::Error::other("x"))).is_err());
    }

    #[test]
    fn marker_path_comes_from_the_uid_not_the_environment() {
        // Only the name is checked: the real marker is never opened by a test.
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let run = PathBuf::from(format!("/run/user/{uid}"));
        let dir = if run.is_dir() { run } else { PathBuf::from("/tmp") };
        assert_eq!(uid_marker_path(), dir.join(format!("nuroum-c40-update-{uid}.lock")));
        // The same in a process whose environment points elsewhere: this test again, alone,
        // in a copy of this test program, which stops here.
        const CHILD: &str = "C40_HID_TEST_MARKER_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return;
        }
        let _spawning = spawning();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "hid::tests::marker_path_comes_from_the_uid_not_the_environment", "--test-threads=1"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", "/nonexistent/run")
            .env("TMPDIR", "/nonexistent/tmp")
            .output()
            .unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    #[test]
    fn the_update_lock_follows_the_restarted_camera() {
        let s = Scratch::new("follow");
        let old = s.node("hidraw0");
        s.connect(&[&old]);
        let mut lock = UpdateLock::acquire().unwrap();
        assert!(!lock.camera_left());
        // The camera restarts: its node goes, and a new one appears, held for a moment
        // by another program, which keeps it from being taken.
        let new = s.node("hidraw1");
        let other = open_existing(&new).unwrap();
        assert!(try_flock(&other, libc::LOCK_SH).unwrap());
        fs::remove_file(&old).unwrap();
        s.connect(&[&new]);
        assert!(lock.camera_left());
        lock.follow();
        assert_eq!(lock.nodes.len(), 1);
        drop(other);
        lock.follow();
        assert_eq!(lock.nodes.len(), 2);
        assert!(!try_flock(&open_existing(&new).unwrap(), libc::LOCK_SH).unwrap(), "the new node isn't locked");
        // Nothing new: nothing changes, and the update still names the node it flashed.
        lock.follow();
        assert_eq!(lock.nodes.len(), 2);
        assert_eq!(lock.node(), old.as_path());
        drop(lock);
        assert!(try_flock(&open_existing(&new).unwrap(), libc::LOCK_EX).unwrap());
    }

    #[test]
    fn a_camera_that_came_back_under_its_old_name_has_left() {
        let s = Scratch::new("left");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        let lock = UpdateLock::acquire().unwrap();
        assert!(!lock.camera_left());
        // Replugged: a new file under the same name (the locked one is still open).
        let back = s.node("hidraw0.new");
        fs::rename(&back, &node).unwrap();
        assert!(lock.camera_left());
    }

    #[test]
    fn the_update_lock_waits_for_exchanges_in_flight() {
        let s = Scratch::new("wait");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        // A preview holds the camera, and lets go after 300 ms.
        let held = open_existing(&node).unwrap();
        assert!(try_flock(&held, libc::LOCK_SH).unwrap());
        let started = Instant::now();
        let preview = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let lock = UpdateLock::acquire();
        preview.join().unwrap();
        assert!(lock.is_ok(), "{:?}", lock.err());
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(!try_flock(&open_existing(&node).unwrap(), libc::LOCK_SH).unwrap());
    }

    #[test]
    fn a_camera_replugged_while_the_lock_waits_is_refused() {
        let s = Scratch::new("replugged");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        let held = open_existing(&node).unwrap();
        assert!(try_flock(&held, libc::LOCK_SH).unwrap());
        // Once the lock has opened the node and waits for it, the camera is replugged: a
        // new file under its name. Then the old one lets go.
        let back = s.node("hidraw0.new");
        let name = node.clone();
        let opens = |p: &Path| fs::read_dir("/proc/self/fd").map(|d| d.flatten().filter(|e| fs::read_link(e.path()).is_ok_and(|l| l == p)).count());
        let replug = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while opens(&name).is_ok_and(|n| n < 2) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            fs::rename(&back, &name).unwrap();
            drop(held);
        });
        let refused = UpdateLock::acquire().err();
        replug.join().unwrap();
        assert_eq!(refused.as_deref(), Some(CAMERAS_CHANGED));
        assert!(!is_updater_thread());
        assert!(try_flock(&open_existing(&s.marker()).unwrap(), libc::LOCK_EX).unwrap());
    }

    #[test]
    fn an_unfinished_update_keeps_everyone_off_the_camera_until_it_is_replugged() {
        let s = Scratch::new("record");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        assert!(!replug_pending());
        let lock = UpdateLock::acquire().unwrap();
        lock.mark_unfinished().unwrap();
        // This boot and the locked node's device number and inode, for this user only.
        let id = fs::metadata(&node).unwrap();
        assert_eq!(fs::read_to_string(s.record()).unwrap(), format!("test-boot\n{} {}\n", id.rdev(), id.ino()));
        assert_eq!(fs::metadata(s.record()).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(replug_pending());
        // The update's own thread goes on.
        assert!(matches!(camera_guard(), Ok(ExchangeGuard::Free)));
        drop(lock);
        // Once it has ended, nothing else talks to the camera. That isn't "an update is
        // running", which would say to wait.
        assert!(replug_pending());
        assert!(!update_in_progress());
        let refusal = |r: io::Result<ExchangeGuard>| r.err().map(|e| (e.kind(), e.to_string()));
        let expected = Some((ErrorKind::Other, REPLUG_PENDING.to_string()));
        assert_eq!(refusal(camera_guard()), expected);
        assert_eq!(refusal(exchange_on(&open_existing(&node).unwrap())), expected);
        assert!(REPLUG_PENDING.ends_with(crate::dfu::REPLUG_STEPS));
        // Until the record is cleared: an update that ended cleanly.
        clear_unfinished();
        assert!(!s.record().exists());
        assert!(!replug_pending());
        assert!(matches!(camera_guard(), Ok(ExchangeGuard::Locked(_))));
    }

    #[test]
    fn a_replug_or_a_restart_clears_the_record() {
        let s = Scratch::new("stale");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        let mark = || {
            UpdateLock::acquire().unwrap().mark_unfinished().unwrap();
            assert!(replug_pending());
        };
        // Unplugged: no node has the recorded identity, and the record goes.
        mark();
        s.connect(&[]);
        assert!(!replug_pending());
        assert!(!s.record().exists());
        // Replugged: a new node under the same name.
        s.connect(&[&node]);
        mark();
        let back = s.node("hidraw0.new");
        fs::rename(&back, &node).unwrap();
        assert!(!replug_pending());
        assert!(!s.record().exists());
        // The computer restarted.
        mark();
        BOOT_ID.with(|b| *b.borrow_mut() = Some("another-boot".into()));
        assert!(!replug_pending());
        assert!(!s.record().exists());
        // Without this boot's ID nothing is recorded, and a record is matched by its node.
        mark();
        BOOT_ID.with(|b| *b.borrow_mut() = None);
        assert!(replug_pending());
        assert!(UpdateLock::acquire().unwrap().mark_unfinished().is_err());
    }

    #[test]
    fn only_a_record_counts_as_one() {
        let s = Scratch::new("junk");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        // Anything else at its path is removed; a link is removed, not followed.
        fs::create_dir_all(s.record().parent().unwrap()).unwrap();
        fs::write(s.record(), "garbage\n").unwrap();
        assert!(!replug_pending());
        assert!(!s.record().exists());
        let elsewhere = s.node("elsewhere");
        std::os::unix::fs::symlink(&elsewhere, s.record()).unwrap();
        assert!(!replug_pending());
        assert!(fs::symlink_metadata(s.record()).is_err());
        // A link there when a record is written is replaced, not written through.
        std::os::unix::fs::symlink(&elsewhere, s.record()).unwrap();
        UpdateLock::acquire().unwrap().mark_unfinished().unwrap();
        assert!(fs::symlink_metadata(s.record()).unwrap().file_type().is_file());
        assert_eq!(fs::read(&elsewhere).unwrap(), b"");
        assert!(replug_pending());
        // Records round-trip; anything else doesn't parse.
        let r = Record { boot: "b".into(), node: (1, 2) };
        assert_eq!(Record::parse(&r.render()), Some(r));
        for bad in ["", "b\n", "b\n1\n", "b\n1 2 3\n", "\n1 2\n", "b\nx 2\n", "b\n1 2\nmore\n"] {
            assert_eq!(Record::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_stale_record_is_only_removed_while_no_record_is_written() {
        let s = Scratch::new("racing");
        let node = s.node("hidraw0");
        s.connect(&[&node]);
        UpdateLock::acquire().unwrap().mark_unfinished().unwrap();
        s.connect(&[]);
        // An update is writing a record meanwhile: the stale one stays for now.
        let writing = lock_record_dir(&s.record(), Duration::ZERO).unwrap().expect("the directory is free");
        assert!(!replug_pending());
        assert!(s.record().exists());
        drop(writing);
        assert!(!replug_pending());
        assert!(!s.record().exists());
    }

    #[test]
    fn the_record_is_kept_in_the_users_state_directory() {
        assert_eq!(record_path_in(Path::new("/home/u"), "0123abcd"), PathBuf::from("/home/u/.local/state/nuroum-c40/replug-pending-0123abcd"));
        // Each machine has its own record, even in a shared home.
        let id = machine_id().expect("this machine has an ID");
        assert!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)), "{id}");
        // The home directory comes from the user database, whatever the environment says.
        let home = passwd_home().expect("this user has a home directory");
        assert!(home.is_absolute(), "{}", home.display());
        // This boot's ID, as the kernel gives it.
        assert!(read_boot_id().is_some_and(|id| id.len() == 36), "{:?}", read_boot_id());
    }
}
