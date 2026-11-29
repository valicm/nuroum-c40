# Nuroum C40 on Linux

Preview and configure the Nuroum C40  without the
vendor's Windows/macOS app.

- `nuroum-c40`: desktop app (GTK 4 and libadwaita) with live preview, all settings
  and firmware updates
- `c40ctl`: command-line equivalent
- `c40ctl daemon`: background service that re-applies a start-up profile whenever the
  camera connects

## Why
There is official APP for Windows and Mac, but not the Linux. If you want to update firmware you can't on Linux.
The goal of this app is that I can update piece of hardware which isn't that cheap. And if I need to change / adapt
some basic settings, now it's possible. 

**The app supports updating firmware, but it's not officially supported and be proven 100% of time that it works. The firmware installer is
experimental and haven't been fully tested. We aren't responsible for potential bricking your device.
USE AT YOUR OWN RISK**

![nuroum-c40.png](nuroum-c40.png)

## Install

The [releases](https://github.com/valicm/nuroum-c40/releases) have packages for
x86_64 computers with glibc 2.35 or newer. The desktop app also needs GTK 4.14 and
libadwaita 1.5 or newer: Fedora 40, Debian 13, Ubuntu 24.04 and later. The .deb
and the .rpm depend on them; on an older system, the tarball's `c40ctl` and
background service still work without them. `SHA256SUMS` there checks a download:
`sha256sum -c --ignore-missing SHA256SUMS`.

If you installed a build from source before, remove it first. Its launcher and
its copy of the service take precedence over the package's, so they would keep
running the old build, and its udev rule in `/etc/udev/rules.d` replaces the
package's copy in `/usr/lib/udev/rules.d`:

```sh
systemctl --user disable --now nuroum-c40-daemon.service
rm ~/.config/systemd/user/nuroum-c40-daemon.service ~/.local/share/applications/nuroum-c40.desktop
cargo uninstall NuroumC40
sudo rm /etc/udev/rules.d/70-nuroum-c40.rules   # for the .deb/.rpm; install.sh rewrites this file itself
```

Then install from the release as below, and follow steps 1 and 2.

- **Fedora** and other RPM distributions:
  `sudo dnf install ./nuroum-c40-<version>-1.x86_64.rpm`
- **Debian and Ubuntu:** `sudo apt install ./nuroum-c40_<version>-1_amd64.deb`
- **Other distributions:** the tarball's `install.sh` installs to `/usr/local`
  (`--prefix DIR` for elsewhere). Run it as your own user: it says what it does
  and uses sudo only where your user can't write. `./install.sh --uninstall`
  removes it again.

  ```sh
  tar xzf nuroum-c40-<version>-x86_64-linux.tar.gz
  cd nuroum-c40-<version>-x86_64-linux && ./install.sh
  ```

Each installs the two programs, the app's menu entry, the udev rule that gives
the logged-in user the camera's vendor controls, and the background service,
which it leaves off. Then, as your own user (not with sudo):

1. Unplug the camera and plug it back in, so that the udev rule applies to it.
2. To apply the start-up profile at login and whenever the camera connects
   (see below), enable the background service:

   ```sh
   systemctl --user enable --now nuroum-c40-daemon.service
   ```

After an upgrade, reopen the app and restart the service
(`systemctl --user daemon-reload && systemctl --user try-restart nuroum-c40-daemon.service`).
To remove it all, disable the service first
(`systemctl --user disable --now nuroum-c40-daemon.service`), then run
`sudo dnf remove nuroum-c40`, `sudo apt remove nuroum-c40` or
`./install.sh --uninstall`.

### Building from source

The vendor controls use a HID channel (`/dev/hidrawN`) that is root-only by
default. Install the udev rule once, then replug the camera:

```sh
sudo cp udev/70-nuroum-c40.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=hidraw
```

Building the app needs GTK 4 and libadwaita's development files
(`sudo dnf install gtk4-devel libadwaita-devel` on Fedora,
`sudo apt install libgtk-4-dev libadwaita-1-dev` on Debian and Ubuntu).
`cargo install --path . --no-default-features` builds only `c40ctl`, without them.

Build and install the binaries into `~/.cargo/bin`, add the launcher, and enable the
background service:

```sh
cargo install --path .
sed "s|^Exec=.*|Exec=$HOME/.cargo/bin/nuroum-c40|" packaging/nuroum-c40.desktop \
    > ~/.local/share/applications/nuroum-c40.desktop
cp packaging/nuroum-c40-daemon.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now nuroum-c40-daemon.service
```

There are three copies of the service's unit, one per way of installing:

| Unit | Runs | Used by |
|---|---|---|
| `packaging/nuroum-c40-daemon.service` | `~/.cargo/bin/c40ctl` | `cargo install`, as above |
| `packaging/deb-rpm/nuroum-c40-daemon.service` | `/usr/bin/c40ctl` | the .deb and the .rpm |
| `packaging/tarball/nuroum-c40-daemon.service` | `/usr/local/bin/c40ctl` | the tarball's `install.sh` |

The release workflow (`.github/workflows/release.yml`) runs the tests and builds
the three packages from a tag `v<version>`, on GitHub's `ubuntu-24.04` runner:
the oldest Ubuntu image GitHub supports, now that `ubuntu-22.04` is being retired.
Started by hand, it builds them without publishing a release. The binaries need
glibc 2.35, not the runner's 2.39: they use the newer functions only if they are
there. `packaging/check-binaries.sh` checks that, and that they link nothing the
packages don't depend on.

## Settings

Which settings exist depends on the camera's firmware. The app and
`c40ctl status` show only the ones the connected camera has.

| Setting | Values | Path | Firmware |
|---|---|---|---|
| `mode` | panorama, framing (auto-framing), tracking (speaker tracking, undocumented) | HID | all |
| `power-line` | 50hz, 60hz | HID | all |
| `hdr` | on, off | HID | all |
| `mirror`, `flip`, `osd-mirror` | on, off | HID | all |
| `brightness` | 0–200 | UVC | all |
| `contrast`, `saturation`, `hue` | 0–200 | UVC | V1.100+ |
| `fps60` | on, off (effect untested; CLI only) | HID | V1.100+ |
| `noise`, `reverb`, `echo` | mild, medium, severe | HID (audio DSP) | V1.0.0.0 only |
| `exposure-mode`, `exposure`, `zoom` | driver ranges | UVC | V1.0.0.0 only |

```sh
c40ctl status            # read everything
c40ctl set mode framing  # auto-framing on
c40ctl -v get hdr        # show raw HID frames
c40ctl bench 1920x1080   # capture/decode test
c40ctl firmware          # compare firmware with the vendor's latest
c40ctl events            # show button presses from the camera
```

Settings are stored in the camera, so they also apply in Zoom, Meet, and other apps.

## Start-up profile

The background service (`nuroum-c40-daemon.service`) applies
`~/.config/nuroum-c40/profile.conf` at login and every time the camera is plugged
in, writing only settings that differ. The UVC controls (brightness, contrast and
so on) reset on every power cycle; the other settings are stored in the camera.
Entries the camera's firmware doesn't have are skipped. Save the current
settings with `c40ctl profile save` or the app's *Device → Start-up profile*
button. HDR is never part of a profile. The camera mode isn't saved either: the
camera keeps it and its own mode button switches it, so re-applying it would undo
that button. You can still add a `mode = …` line by hand.

**Mute light:** the computer can't switch the camera's mute light. The camera
ignores the standard HID telephony LED report (report 3) on both firmware
versions tested, and on V1.0.0.0 it also stayed dark with the off-hook bit set
and when the host muted the USB audio input. The light shows the camera's own
mute, which only its button and the remote switch. `c40ctl mute-light on|off`
sends the report by hand, for testing other firmware.

**Muting from the computer** (GNOME, or the app's *Mute microphone* switch) works through
PipeWire: on V1.100 it delivers silence to every app that records through the
desktop's sound system (measured 2026-11-28: all samples zero). PipeWire also
turns off the camera's USB audio `Mic Capture Switch`, but V1.100 ignores that
switch: a program reading the audio device directly, bypassing PipeWire, still
hears the microphone (measured; on V1.0.0.0 the switch did mute the camera
itself). The camera's own mute button and the remote mute inside the camera.

**Camera buttons:** on V1.0.0.0 only volume up/down send anything to the computer
(`c40ctl events` shows them). The mute and mode buttons act inside the camera
and send nothing, so the computer can't follow the camera's own mute. The app
re-reads the camera mode every few seconds, so its *Camera mode* menu follows
the mode button.

Logs: `journalctl --user -u nuroum-c40-daemon`.

## Firmware

`c40ctl firmware` (or *Check* under *Device → Firmware* in the app) reads the camera's firmware
version over HID and asks the vendor's update server (slug `c40-nuroum`) for the
latest release. No device data is sent.

`c40ctl firmware prepare` (or *Download* in the app) prepares an update
without touching the camera:

- downloads the package to `~/.cache/nuroum-c40/firmware/` with curl, ignoring
  `~/.curlrc`, HTTPS only. A cached copy is reused only if the size and MD5 the
  storage server reports (`Content-MD5`, or the ETag of a plain OSS object)
  confirm it, and a fresh download is rejected if it contradicts them. When the
  server reports no MD5, the package is downloaded again every time, and only its
  size and the checks below vouch for it. V1.100.1.5's exact size and MD5 are also
  pinned in the code, so a cached copy of it can be used offline.
- accepts only the vendor's exact archive layout (one `updateAll.img`, nothing
  added), then checks the zip CRC32, the Novatek `ZL-DVR` flash image CRC32, and
  the header and data CRC32 of all five partitions (fdt, u-boot, config, kernel,
  rootfs)
- dry-runs the update: builds every packet, checks that each fits one HID report
  and that they reassemble to the package's MD5

`c40ctl firmware install` (or *Install…* in the app, after a confirmation
step) sends the package to the camera and waits until the flashed camera itself
(same serial number) reports the new version. Before sending anything it refuses
unless:

- it runs as your own user. Root (`sudo`) is refused: your other programs couldn't
  see a root update and would keep using the camera. The udev rule gives your user
  the access it needs.
- no other firmware update is running, and no other program keeps the camera busy
  for more than 20 s (the refusal names it, if it can)
- the camera of an earlier update that didn't finish has been replugged since (see
  *If an update didn't finish* below)
- exactly one C40 is connected, and it runs an older version than the package
- no other program streams the camera's video. Its capture queue is then held
  until the camera restarts, so none can start streaming meanwhile. That is all it
  holds off: other camera apps' format, frame-rate and control requests still
  reach the camera. Close them first, and don't start calls or camera apps until
  the update has finished.
- nothing plays or records through the camera's microphone or speaker. This is
  checked once, before sending: a call or a system sound that starts later isn't
  held off. If the camera is your default microphone or speaker, pick another one
  first.
- the computer can be kept from sleeping. A `systemd-inhibit` block lock on sleep,
  idle and shutdown is taken and confirmed. Over SSH or without logind this fails;
  `--allow-sleep`, or the matching checkbox in the app, goes ahead anyway.
- it can record that the update is starting (see *If an update didn't finish*)

Before you start, keep the computer on mains power, and if the camera is plugged
into a monitor or a dock, plug it straight into the computer: some cut USB power
when the screen sleeps. On GNOME the updater keeps the screen from blanking or
locking by itself while it runs; elsewhere the screen may still go to sleep.

While it runs:

- **The camera is locked to the updater.** The camera's hidraw node and your
  user's marker (`/run/user/<uid>/nuroum-c40-update-<uid>.lock`) are locked, so
  your other `c40ctl`, app and daemon processes get "a firmware update is in
  progress": vendor commands, UVC controls and video alike. A running preview
  stops within about a second. Other users' processes are held off only by the
  hidraw lock, if they can open the node.
- **The kernel's own writes aren't covered.** The kernel sends the camera's
  mute-light report (HID report 3) on the same endpoint as the update whenever it
  switches the camera's mute LED. Through the LED's `audio-mute` trigger, that LED
  follows the computer's speaker mute on laptops with a mute light. No lock covers
  it, and whether a stray report between firmware slices disturbs the camera is
  unknown: don't mute or unmute the sound meanwhile.
- **It can't be interrupted from the terminal.** Ctrl+Z is ignored from the moment
  the camera is locked, just after you confirm: a stopped updater would keep every
  other program off the camera. Ctrl+C, terminal hang-ups and termination requests
  are ignored from the start of the transfer. Both stay ignored until the update
  has ended. A terminal paused with Ctrl+S only stops the progress display, not the
  update; Ctrl+Q resumes it.
- **Keeping the computer awake has limits.** Before systemd 257 the block lock
  doesn't stop a suspend, restart or power-off asked for from your own session:
  from its menu, say, or by a power manager other than GNOME's when the computer
  is idle (turn its automatic suspend off first). Don't suspend, restart or power
  off the computer until the update has finished. On GNOME the updater also asks
  the session not to suspend the computer or blank the screen when idle (so the
  screen doesn't lock by itself meanwhile), and to warn about the update at logout
  and when switching users. It takes that, and a lock on the lid switch
  where it can, with `--allow-sleep` too. The updater can't stop UPower's action
  at critically low battery (power off, hibernate or hybrid sleep): keep the
  computer on mains power.
- **Logging out ends it part-way.** The updater can't prevent that: GNOME's
  warning is only a warning. Stay logged in until it has finished.
- **The app stays open.** It refuses to close, even when minimised. If its window
  disappears anyway, or the app fails with a panic (after a graphics driver error,
  say), the update goes on in the background, for up to about 25 minutes from its
  start: leave the camera plugged in and the computer awake until it has ended.
  After a panic the window stays on screen, frozen, and closes by itself when the
  update has ended; a desktop notification says so as the window freezes. If GNOME says that the app isn't responding, choose *Wait*,
  never *Force Quit*: that would kill the update. The update has ended when the
  frozen window has closed, when no `nuroum-c40` process is left
  (`pgrep -x nuroum-c40` prints nothing, with no other window of the app open), or
  when `c40ctl firmware` no longer reports "a firmware update is in progress". The
  app can't show the result then: only now follow the replug steps below. None of
  this helps if you log out, or if the app is killed or crashes in another way. If
  that happens during an update, the camera may still be checking or installing
  the file: leave it plugged in, with the computer awake, for at least 20 minutes
  before you follow the replug steps.
- **Afterwards it stays hands-off.** After an update of its own that reached the
  camera but didn't succeed, or when another program's update has ended, the app
  leaves the camera alone until you press *Reconnect*. Its message says what to do
  first.

After the transfer the camera checks the file (about 25 s; the
updater waits up to 3 minutes for its answer), installs it and restarts (about
20 s more). The updater keeps the camera locked, and the computer awake if it can,
while it waits: up to 5 minutes for the camera to come back with the new version,
then, saying that it takes longer than expected, up to 10 more. If the camera is
between two states at the end of that (it answered within the last 2 minutes but
doesn't now, so it may be restarting, or its answers with another version haven't
lasted 20 s yet), the updater waits up to 3 more minutes, still holding
everything: until the camera is back with the new version, settles on another
one, or has been silent for 2 minutes. Once the new version shows up, it keeps the
camera for 15 more seconds, so the camera can finish starting before other
programs talk to it. It ends with one of:

- **done:** the camera runs the new version.
- **not applied:** the camera confirmed the file, was seen leaving the bus to
  restart, and came back with the version it had before, answering with it without
  a gap for at least the last 20 s of the wait. It works as before; it's safe to
  use it, and to try the update again. Answers with the old version never end the
  wait early: the camera may still be about to restart and install the update.
- **failed:** the transfer didn't start, broke off, or failed the camera's check.
  Or the camera kept the version it had before, but without confirming the file,
  or without being seen restarting: it may still be in update mode, or install the
  update the next time it starts.
- **unknown:** the new version didn't show up in time, or the camera came back
  with a version that is neither the old nor the new one. The computer is no
  longer kept awake.

**The replug steps.** After **failed** or **unknown**, do this before anything
else with the camera; the update's own message ends with the same steps. If you
didn't see how an update ended (it was killed or crashed, or its window or
terminal closed), the camera may still be checking or installing the file: first
leave it plugged in for 20 minutes, with the computer awake and on power, then
follow the steps.

> Unplug the camera, wait 10 seconds and plug it back in. Then leave it plugged in, with the computer awake and on power, for at least 5 minutes, even if it doesn't show up at first (if it received the update, it may install it while it starts), and don't unplug it again meanwhile. Then check its firmware version.

**If an update didn't finish.** Just before the transfer starts, the updater
records it in `~/.local/state/nuroum-c40/replug-pending-<machine id>` (the home
directory comes from the user database, not from `$HOME` or `$XDG_STATE_HOME`, so
every program finds the same record; the machine ID keeps computers that share a
home apart); if it can't, it refuses and sends nothing. It removes the record only after **done** or **not
applied**: **failed**, **unknown**, a crash and a killed updater leave it. While
the record names a camera that is still connected as it was during that update,
your programs keep off it: `c40ctl` refuses with "the last firmware update didn't
finish", then the replug steps, preceded by a 20-minute wait for an ending you
didn't see (a killed or crashed updater leaves the camera checking or installing
the file), the app shows that message instead of its controls
(also when it starts, and when *Reconnect* is pressed too early) and drops what
was queued for the camera, the installer refuses to start, and the background
service waits before applying the start-up profile. The record names this boot and the camera's device node, so it
ends by itself once the camera gets another node (when you replug it, or when it
restarts) or the computer restarts. To clear it by hand, delete the file. Programs
built before the record existed don't know about it: after installing a new
build, restart the background service
(`systemctl --user restart nuroum-c40-daemon.service`) and reopen the app.

**Status of the installer - EXPERIMENTAL - NOT FULLY TESTED.** It has not yet
updated a real camera.

To rehearse the whole flow against a simulated camera, without sending anything
(`--allow-sleep`, or the app's checkbox, rehearses where sleep can't be blocked):

```sh
c40ctl firmware install --simulate
nuroum-c40 --simulate-update
```

## Known firmware behaviour

Both versions:

- **50 Hz anti-flicker caps video at 25/50 fps** instead of 30/60.
- The UVC extension unit `{c987a729-59d3-4569-8467-ff0849fc19e8}` stalls every
  request. All vendor control goes through HID.
- No answer to the combo-key, privacy or watermark commands.

V1.0.0.0.R.221114 (November 2022):

- **Toggling HDR while nothing was streaming froze the camera** until it was
  replugged. The app only enables the HDR switch while its preview runs; whether
  that prevents the freeze is unconfirmed.
- UVC controls: brightness, auto exposure mode, exposure time, zoom.
- Answers the microphone-processing commands (noise, reverb, echo).
- The computer can't drive the mute light, and the mute and mode buttons send
  nothing (see above).

V1.100.1.5.R.250605 (June 2025), installed with the vendor's app on 2026-11-26:

- UVC controls: brightness, contrast, saturation, hue, power-line frequency.
  The exposure and zoom controls are gone.
- No answer to the microphone-processing commands.
- Newly answers the 60 fps switch (off), split-screen number (6) and
  vertical-screen mode (0). Their effect is unexplored.
- The HDR read is answered with the correct reply ID. Whether the HDR freeze is
  fixed is untested.
- The HID report descriptor is unchanged, and the mute-light report (mute bit)
  is still ignored. The buttons have not been re-tested on this version.

## Protocol
See implementation in `src/protocol.rs`.


**Not affiliated with Nuroum or Nearity USA Inc.**