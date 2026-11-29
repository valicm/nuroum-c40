//! Firmware versions: what the camera runs and what the vendor's update server offers.
//!
//! The device reports its versions through the vendor protocol's "get device info" (cmd 0x0002 to
//! 0xFFFF). The latest release is what
//! the vendor's update endpoint for slug `c40-nuroum` redirects to. Downloading and
//! installing a release is in [`crate::dfu`].

use std::process::Command;

pub const UPDATE_URL: &str = "https://mosapi-admin.auditoryworks.co/v1/updates/product/c40-nuroum/latest";

/// curl that ignores the user's `~/.curlrc` (`-q` must come first) and speaks HTTPS
/// only, including on redirects.
pub(crate) fn curl() -> Command {
    let mut c = Command::new("curl");
    c.args(["-q", "-sS", "--proto", "=https", "--proto-redir", "=https", "--max-redirs", "3"]);
    c
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceVersion {
    pub product: String,
    pub hardware: String,
    pub firmware: String,
    pub serial: String,
}

/// Payload of the device-info reply: 8-byte header, then 33-byte text fields.
pub fn parse_device_info(payload: &[u8]) -> Option<DeviceVersion> {
    let field = |k: usize| -> Option<String> {
        let raw = payload.get(8 + k * 33..8 + (k + 1) * 33)?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        Some(String::from_utf8_lossy(&raw[..end]).trim().to_string())
    };
    Some(DeviceVersion { product: field(0)?, hardware: field(1)?, firmware: field(2)?, serial: field(3)? })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub file_name: String,
    pub url: String,
}

/// Version from a release file name like `General_MC_[Hamedal_C40]_V1.100.1.5.R.250605.bin`.
/// `None` unless the name ends in exactly such a version.
pub fn version_from_file_name(name: &str) -> Option<String> {
    let start = name.rfind("_V")? + 1;
    let v = name[start..].strip_suffix(".bin").unwrap_or(&name[start..]);
    parse_version(v).map(|_| v.to_string())
}

/// `V1.100.1.5.R.250605` -> ([1, 100, 1, 5], 250605). Ordered (numbers, build date).
///
/// Fails closed: no "R", no date, a date that isn't a number, or anything after the
/// date gives `None`, so an unusual string can never look older than it is.
pub fn parse_version(v: &str) -> Option<(Vec<u32>, u32)> {
    let s = v.trim();
    let s = s.strip_prefix(['V', 'v']).unwrap_or(s);
    let mut parts = s.split('.');
    let mut nums = Vec::new();
    loop {
        let p = parts.next()?;
        if p.eq_ignore_ascii_case("R") {
            break;
        }
        if !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(p.parse().ok()?);
    }
    let date = parts.next()?;
    if nums.is_empty() || date.is_empty() || !date.bytes().all(|b| b.is_ascii_digit()) || parts.next().is_some() {
        return None;
    }
    Some((nums, date.parse().ok()?))
}

/// Is `latest` newer than `current`? `None` if either doesn't parse, or if they don't
/// have the same number of components (then they can't be compared reliably).
pub fn is_newer(latest: &str, current: &str) -> Option<bool> {
    let (l, c) = (parse_version(latest)?, parse_version(current)?);
    (l.0.len() == c.0.len()).then(|| l > c)
}

/// Do two strings name the same version (ignoring case and the leading "V")?
pub fn same_version(a: &str, b: &str) -> bool {
    matches!((parse_version(a), parse_version(b)), (Some(x), Some(y)) if x == y)
}

/// Ask the vendor server which firmware is current. Follows no redirect and sends no
/// device data.
pub fn latest_release() -> Result<Release, String> {
    let out = curl()
        .args(["--max-time", "15", "-o", "/dev/null", "-w", "%{http_code} %{redirect_url}", UPDATE_URL])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        return Err(format!("update server unreachable: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let (code, url) = text.split_once(' ').unwrap_or((&text, ""));
    if !code.starts_with('3') || url.is_empty() {
        return Err(format!("unexpected update server reply (HTTP {code})"));
    }
    if !url.starts_with("https://") {
        return Err(format!("the update server redirected to a non-HTTPS address ({url})"));
    }
    let file_name = url.rsplit('/').next().unwrap_or(url).to_string();
    let version = version_from_file_name(&file_name).ok_or_else(|| format!("can't read a version from {file_name}"))?;
    Ok(Release { version, file_name, url: url.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_names_and_compares() {
        let v = version_from_file_name("General_MC_[Hamedal_C40]_V1.100.1.5.R.250605.bin").unwrap();
        assert_eq!(v, "V1.100.1.5.R.250605");
        assert_eq!(is_newer(&v, "V1.0.0.0.R.221114"), Some(true));
        assert_eq!(is_newer("V1.0.0.0.R.221114", &v), Some(false));
        assert_eq!(is_newer(&v, &v), Some(false));
        assert_eq!(is_newer("garbage", &v), None);
    }

    #[test]
    fn the_build_date_orders_equal_numbers() {
        assert_eq!(is_newer("V1.100.1.5.R.250801", "V1.100.1.5.R.250605"), Some(true));
        assert_eq!(is_newer("V1.100.1.5.R.250605", "V1.100.1.5.R.250801"), Some(false));
    }

    #[test]
    fn unusual_versions_fail_closed() {
        let latest = "V1.100.1.5.R.250605";
        for current in ["V1.100.1.5", "V1.100.1.5.R", "V1.100.1.5.R.", "V1.100.1.5.R.25O605", "V1.100.1.5.R.250605a", "V1.100.1.5.R.250605.1", "V1..1.5.R.250605", "V+1.100.1.5.R.250605", ""] {
            assert_eq!(is_newer(latest, current), None, "camera reports {current:?}");
        }
        // A different number of components can't be ordered reliably.
        assert_eq!(is_newer("V1.100.1.5.1.R.250605", "V1.100.1.5.R.250605"), None);
        for name in ["General_MC_[Hamedal_C40]_V1.100.1.5.R.250605.bin?Expires=1", "General_MC_[Hamedal_C40]_V1.100.1.5.R.250605.BIN", "General_MC_[Hamedal_C40]_V1.100.1.5.R.250605_all.bin"] {
            assert_eq!(version_from_file_name(name), None, "{name}");
        }
    }

    #[test]
    fn same_version_ignores_spelling_only() {
        assert!(same_version("V1.100.1.5.R.250605", "v1.100.1.5.r.250605"));
        assert!(same_version("V1.100.1.5.R.250605", " 1.100.1.5.R.250605 "));
        assert!(!same_version("V1.100.1.5.R.250605", "V1.100.1.5.R.250606"));
        assert!(!same_version("garbage", "garbage"));
    }

    #[test]
    fn parses_device_info_payload() {
        let mut p = vec![0, 1, 0, 0x33, 0, 0, 0, 0x0f];
        for s in [" Nuroum C40", " hw210104", " V1.0.0.0.R.221114", " AW99TEST9EXAMPLE01"] {
            let mut f = s.as_bytes().to_vec();
            f.resize(33, 0);
            p.extend(f);
        }
        let d = parse_device_info(&p).unwrap();
        assert_eq!(d.firmware, "V1.0.0.0.R.221114");
        assert_eq!(d.product, "Nuroum C40");
        assert_eq!(d.serial, "AW99TEST9EXAMPLE01");
    }
}
