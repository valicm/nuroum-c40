//! Mute light + buttons: the C40's standard HID telephony/consumer reports, and the
//! system microphone mute state (PipeWire via `pactl`).
//!
//! From the C40 report descriptor:
//! - output report 3 (LED page): bit0 Off-Hook, bit1 Ring, bit2 Mute
//! - input report 1 (Telephony): bit0 Hook Switch, bit1 Line Busy, bit2 Phone Mute, bit3 Flash
//! - input reports 2 / 4 (Consumer): volume up/down and mute, in different bit orders
//!
//! The LED byte is `(muted ? 4 : 0) | (off_hook ? 1 : 0)`.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::Duration;

pub const LED_REPORT_ID: u8 = 3;
pub const LED_OFF_HOOK: u8 = 0x01;
pub const LED_MUTE: u8 = 0x04;

pub fn led_report(muted: bool, off_hook: bool) -> [u8; 2] {
    let mut bits = 0;
    if muted {
        bits |= LED_MUTE;
    }
    if off_hook {
        bits |= LED_OFF_HOOK;
    }
    [LED_REPORT_ID, bits]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    HookSwitch,
    PhoneMute,
    Flash,
    VolumeUp,
    VolumeDown,
    Mute,
}

/// Buttons reported as pressed in an input report (report ID first).
pub fn decode_input(report: &[u8]) -> Vec<Button> {
    let (Some(&id), Some(&bits)) = (report.first(), report.get(1)) else { return vec![] };
    let map: &[(u8, Button)] = match id {
        1 => &[(0x01, Button::HookSwitch), (0x04, Button::PhoneMute), (0x08, Button::Flash)],
        2 => &[(0x01, Button::VolumeUp), (0x02, Button::VolumeDown), (0x04, Button::Mute)],
        4 => &[(0x01, Button::VolumeDown), (0x02, Button::VolumeUp), (0x04, Button::Mute)],
        _ => &[],
    };
    map.iter().filter(|(m, _)| bits & m != 0).map(|&(_, b)| b).collect()
}

fn pactl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("pactl").args(args).output().map_err(|e| format!("pactl: {e}"))?;
    if !out.status.success() {
        return Err(format!("pactl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Is the default microphone (PipeWire/PulseAudio default source) muted?
pub fn mic_muted() -> Result<bool, String> {
    let out = pactl(&["get-source-mute", "@DEFAULT_SOURCE@"])?;
    match out.trim() {
        "Mute: yes" => Ok(true),
        "Mute: no" => Ok(false),
        other => Err(format!("unexpected pactl output: {other}")),
    }
}

pub fn set_mic_muted(muted: bool) -> Result<(), String> {
    pactl(&["set-source-mute", "@DEFAULT_SOURCE@", if muted { "1" } else { "0" }]).map(|_| ())
}

/// Run `pactl subscribe` and signal `tx` on every source/server change (mute toggles,
/// default-device switches). Restarts pactl if it exits; returns when `tx` is closed.
pub fn watch_audio(tx: Sender<()>) {
    std::thread::Builder::new()
        .name("c40-pactl".into())
        .spawn(move || {
            loop {
                let child = Command::new("pactl").arg("subscribe").stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
                match child {
                    Ok(mut child) => {
                        let stdout = child.stdout.take().expect("piped stdout");
                        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                            if (line.contains("on source") || line.contains("on server")) && tx.send(()).is_err() {
                                let _ = child.kill();
                                return;
                            }
                        }
                        let _ = child.wait();
                    }
                    Err(e) => eprintln!("pactl subscribe: {e}"),
                }
                // PipeWire restarting or not up yet: poke the main loop and retry.
                if tx.send(()).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        })
        .expect("spawn pactl watcher");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn led_bits_are_mute_and_off_hook() {
        assert_eq!(led_report(true, false), [3, 0x04]);
        assert_eq!(led_report(true, true), [3, 0x05]);
        assert_eq!(led_report(false, true), [3, 0x01]);
        assert_eq!(led_report(false, false), [3, 0x00]);
    }

    #[test]
    fn decodes_telephony_and_consumer_reports() {
        assert_eq!(decode_input(&[1, 0x04, 0]), vec![Button::PhoneMute]);
        assert_eq!(decode_input(&[2, 0x01]), vec![Button::VolumeUp]);
        assert_eq!(decode_input(&[4, 0x01]), vec![Button::VolumeDown]);
        assert!(decode_input(&[5, 0xff]).is_empty());
    }
}
