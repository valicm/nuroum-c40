//! Start-up profile: a plain `name = value` file applied whenever the camera connects.
//!
//! HID settings live in the camera's flash already; the profile mostly matters for the
//! UVC controls (brightness, contrast, zoom, ...), which reset on every power cycle.
//! Which settings exist depends on the firmware, so entries the camera doesn't have
//! are skipped, not treated as failures.
//! HDR is deliberately excluded: switching it with no stream running froze fw 1.0.0.0.

use crate::camera::{self, Backend, Camera, Setting, name_of, parse_value};
use std::fs;
use std::path::PathBuf;

/// Settings a profile may contain, in apply order (exposure mode before exposure time).
/// `mode` is accepted in hand-written profiles but never saved: the camera keeps it
/// and its own mode button changes it, so re-applying it would undo that button.
pub const PROFILE_SETTINGS: &[&str] =
    &["mode", "power-line", "mirror", "flip", "osd-mirror", "noise", "reverb", "echo", "zoom", "brightness", "contrast", "saturation", "hue", "exposure-mode", "exposure"];

/// `~/.config/nuroum-c40` (honours `XDG_CONFIG_HOME`).
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("nuroum-c40")
}

pub fn path() -> PathBuf {
    config_dir().join("profile.conf")
}

pub type Entries = Vec<(&'static Setting, u32)>;

pub fn parse(text: &str) -> Result<Entries, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once('=').ok_or_else(|| format!("line {}: expected `name = value`", n + 1))?;
        let (k, v) = (k.trim(), v.trim());
        if !PROFILE_SETTINGS.contains(&k) {
            return Err(format!("line {}: '{k}' can't be part of a profile", n + 1));
        }
        let s = camera::setting(k).ok_or_else(|| format!("line {}: unknown setting '{k}'", n + 1))?;
        out.push((s, parse_value(s, v).map_err(|e| format!("line {}: {e}", n + 1))?));
    }
    // Apply in canonical order regardless of file order.
    out.sort_by_key(|(s, _)| PROFILE_SETTINGS.iter().position(|n| *n == s.name));
    Ok(out)
}

pub fn render(entries: &Entries) -> String {
    let mut s = String::from(
        "# Nuroum C40 start-up profile, applied by `c40ctl daemon` whenever the camera connects.\n\
         # Remove a line to leave that setting alone. Values: see `c40ctl list`.\n",
    );
    for (setting, v) in entries {
        s.push_str(&format!("{} = {}\n", setting.name, name_of(setting.choices, *v)));
    }
    s
}

pub fn load() -> Result<Option<Entries>, String> {
    let p = path();
    match fs::read_to_string(&p) {
        Ok(text) => parse(&text).map(Some).map_err(|e| format!("{}: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", p.display())),
    }
}

pub fn store(entries: &Entries) -> Result<PathBuf, String> {
    let p = path();
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fs::write(&p, render(entries)).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

/// Snapshot the camera's current values of every profile setting this firmware has.
/// Returns the entries plus read errors (settings the firmware lacks aren't errors).
pub fn capture(cam: &mut Camera) -> (Entries, Vec<String>) {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for name in PROFILE_SETTINGS.iter().filter(|n| **n != "mode") {
        let s = camera::setting(name).expect("profile settings exist");
        match cam.read(s) {
            Ok(v) => entries.push((s, v)),
            Err(e) if camera::is_unsupported(&e) => {}
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    // Exposure time only means something in shutter-priority mode.
    let manual = entries.iter().any(|(s, v)| s.name == "exposure-mode" && *v != 0);
    if !manual {
        entries.retain(|(s, _)| s.name != "exposure");
    }
    (entries, errors)
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Unchanged,
    Changed { from: u32 },
    /// The camera's firmware doesn't have this setting.
    Unsupported,
    Failed(String),
}

/// Write only the settings that differ from the camera's current state.
pub fn apply(cam: &mut Camera, entries: &Entries) -> Vec<(&'static str, Outcome)> {
    entries
        .iter()
        .map(|&(s, want)| {
            let outcome = match cam.read(s) {
                Ok(cur) if cur == want => Outcome::Unchanged,
                Ok(cur) => match cam.write(s, want) {
                    Ok(()) => Outcome::Changed { from: cur },
                    Err(e) => Outcome::Failed(e),
                },
                Err(e) if camera::is_unsupported(&e) => Outcome::Unsupported,
                // UVC controls can be read even if HID can't; a failed read is a failed apply.
                Err(e) => Outcome::Failed(e),
            };
            (s.name, outcome)
        })
        .collect()
}

pub fn is_hid(s: &Setting) -> bool {
    matches!(s.backend, Backend::Hid { .. } | Backend::Mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_and_orders() {
        let text = "zoom = 10\n# comment\nmode = framing\nexposure-mode = auto  # trailing\n";
        let e = parse(text).unwrap();
        assert_eq!(e.iter().map(|(s, _)| s.name).collect::<Vec<_>>(), ["mode", "zoom", "exposure-mode"]);
        let key = |e: &Entries| e.iter().map(|(s, v)| (s.name, *v)).collect::<Vec<_>>();
        assert_eq!(key(&parse(&render(&e)).unwrap()), key(&e));
    }

    #[test]
    fn rejects_hdr_and_garbage() {
        assert!(parse("hdr = on").is_err());
        assert!(parse("mode framing").is_err());
        assert!(parse("mode = sideways").is_err());
    }
}
