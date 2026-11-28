//! User-Agent Client Hints (<https://wicg.github.io/ua-client-hints/>):
//! `navigator.userAgentData` and the `Sec-CH-UA*` request headers, derived
//! from the user-agent string so the two always agree.
//!
//! The brand list follows Chromium's algorithm
//! (`GenerateBrandVersionList` and the updated GREASE of
//! `GetGreasedUserAgentBrandVersion`, both seeded with the major version):
//! a GREASE brand (`Not_A Brand` for 142), `Chromium` with the version the
//! `Chrome/` token claims and our own product brand (`rustOmium`, the
//! product token of the user-agent string, with its own version as Opera
//! and other Chromium-based browsers do), in the order Chrome uses for that
//! version. `Google Chrome` is never claimed.

use std::sync::OnceLock;

/// A brand and its version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Brand {
    /// The brand name.
    pub brand: String,
    /// Its version (major only, or the full version).
    pub version: String,
}

/// The `Chrome/<version>` token of `ua` (e.g. `142.0.0.0`).
fn chrome_version(ua: &str) -> Option<&str> {
    let rest = &ua[ua.find("Chrome/")? + "Chrome/".len()..];
    let v = rest
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    (!v.is_empty() && v.as_bytes()[0].is_ascii_digit()).then_some(v)
}

/// The version of our product token in `ua` (`rustOmium/<version>`),
/// digits and dots only (`0.1.0-alpha.7` → `0.1.0`).
fn product_version(ua: &str) -> Option<&str> {
    let token = format!("{}/", crate::PRODUCT_NAME);
    let rest = &ua[ua.find(&token)? + token.len()..];
    let v = rest
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    let v = v.trim_end_matches('.');
    (!v.is_empty()).then_some(v)
}

fn major(v: &str) -> &str {
    v.split('.').next().unwrap_or(v)
}

/// The brand list for user agent `ua` (`full`: full versions, the
/// `fullVersionList` hint), or `None` when `ua` claims no Chrome version
/// (no client hints then).
pub fn brands(ua: &str, full: bool) -> Option<Vec<Brand>> {
    let chrome = chrome_version(ua)?;
    let seed: usize = major(chrome).parse().ok()?;
    // Chromium: `orders[seed % 6]`, GREASE characters and versions.
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    const CHARS: [&str; 11] = [" ", "(", ":", "-", ".", "/", ")", ";", "=", "?", "_"];
    const VERSIONS: [&str; 3] = ["8", "99", "24"];
    let pick = |v: &str| {
        if full {
            v.to_owned()
        } else {
            major(v).to_owned()
        }
    };
    let grease_version = VERSIONS[seed % VERSIONS.len()];
    let grease = Brand {
        brand: format!(
            "Not{}A{}Brand",
            CHARS[seed % CHARS.len()],
            CHARS[(seed + 1) % CHARS.len()]
        ),
        version: if full {
            format!("{grease_version}.0.0.0")
        } else {
            grease_version.to_owned()
        },
    };
    let chromium = Brand {
        brand: "Chromium".into(),
        version: pick(chrome),
    };
    let Some(product) = product_version(ua) else {
        // Chromium without a brand of its own: two entries.
        let mut list = vec![grease.clone(), grease];
        list[(seed + 1) % 2] = chromium;
        return Some(list);
    };
    let ours = Brand {
        brand: crate::PRODUCT_NAME.into(),
        version: pick(product),
    };
    let order = ORDERS[seed % ORDERS.len()];
    let mut list = vec![grease.clone(), grease.clone(), grease];
    list[order[1]] = chromium;
    list[order[2]] = ours;
    Some(list)
}

/// A brand list as a structured header (`Sec-CH-UA`):
/// `"Chromium";v="142", "rustOmium";v="0", "Not_A Brand";v="99"`.
pub fn header_value(brands: &[Brand]) -> String {
    brands
        .iter()
        .map(|b| format!("\"{}\";v=\"{}\"", b.brand, b.version))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `platform` hint (`Sec-CH-UA-Platform`).
pub fn platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "android") {
        "Android"
    } else {
        "Linux"
    }
}

/// The `architecture` hint.
pub fn architecture() -> &'static str {
    if cfg!(any(target_arch = "arm", target_arch = "aarch64")) {
        "arm"
    } else {
        "x86"
    }
}

/// The `bitness` hint.
pub fn bitness() -> &'static str {
    if cfg!(target_pointer_width = "64") {
        "64"
    } else {
        "32"
    }
}

static OS_BUILD: OnceLock<Option<u32>> = OnceLock::new();

/// Records the operating system's build number (Windows), for
/// [`platform_version`]. The first call wins.
pub fn set_os_build(build: Option<u32>) {
    let _ = OS_BUILD.set(build);
}

/// The `platformVersion` hint. On Windows, Chrome reports the major
/// version of the `Windows.Foundation.UniversalApiContract` (Windows 11
/// is 13 and up), which follows the build number.
pub fn platform_version() -> String {
    if !cfg!(target_os = "windows") {
        return String::new();
    }
    let build = OS_BUILD.get().copied().flatten().unwrap_or(0);
    let contract = match build {
        26100.. => 19,
        22621.. => 15,
        22000.. => 14,
        20348.. => 12,
        19041.. => 10,
        18362.. => 8,
        17763.. => 7,
        _ => 0,
    };
    format!("{contract}.0.0")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(ua: &str) -> String {
        header_value(&brands(ua, false).unwrap())
    }

    #[test]
    fn brands_follow_chromes_grease_and_order() {
        // Known Chrome headers, with our brand where Chrome has its own.
        let ua = |v: u32| {
            format!("Mozilla/5.0 (X) rustOmium/0.1.0-alpha.7 Chrome/{v}.0.0.0 Safari/537.36")
        };
        assert_eq!(
            list(&ua(120)),
            r#""Not_A Brand";v="8", "Chromium";v="120", "rustOmium";v="0""#
        );
        assert_eq!(
            list(&ua(124)),
            r#""Chromium";v="124", "rustOmium";v="0", "Not-A.Brand";v="99""#
        );
        assert_eq!(
            list(&ua(142)),
            r#""Chromium";v="142", "rustOmium";v="0", "Not_A Brand";v="99""#
        );
        let full = header_value(&brands(&ua(142), true).unwrap());
        assert_eq!(
            full,
            r#""Chromium";v="142.0.0.0", "rustOmium";v="0.1.0", "Not_A Brand";v="99.0.0.0""#
        );
        // Without a product token: Chromium's two entries.
        assert_eq!(
            list("Mozilla/5.0 Chrome/142.0.0.0 Safari/537.36"),
            r#""Not_A Brand";v="99", "Chromium";v="142""#
        );
        assert!(brands("Mozilla/5.0 Firefox/140.0", false).is_none());
    }

    #[test]
    fn the_default_user_agent_has_hints() {
        let b = brands(&crate::default_user_agent(), false).unwrap();
        assert_eq!(b.len(), 3);
        assert!(b.iter().any(
            |b| b.brand == "Chromium" && b.version == crate::COMPAT_CHROME_VERSION.to_string()
        ));
    }
}
