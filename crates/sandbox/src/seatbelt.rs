//! macOS Seatbelt profiles (SBPL text), built on every OS so that their
//! structure is unit-tested everywhere; `macos.rs` applies them.
//!
//! The profiles are deny-default, Chromium-style: `(deny default)` and
//! then only what a process of each [`Level`] needs. Rules later in a
//! profile take precedence over earlier ones.
//!
//! What children need (and why they need little), from the code:
//!
//! - **IPC**: the link and the courier are `socketpair`s inherited across
//!   `exec`; further links and shared memory arrive as descriptors over
//!   `SCM_RIGHTS` (no permission is checked to use a received descriptor).
//!   Children also create shared memory themselves (frames, rings):
//!   `shm_open` of a `/rom<pid>.<n>.<nanos>` name that is unlinked at once
//!   (`rustomium_ipc::os::unix`), and `socketpair`s for new links.
//! - **Fonts**: renderers get installed fonts as read-only mappings from
//!   the browser's font service (D-31) and never enumerate or read font
//!   files; text shaping and rasterization are our own (no CoreText).
//! - **Graphics, audio, media**: rasterizing, compositing, WebGL and audio
//!   output run in the browser process on macOS (there is no GPU process
//!   on macOS: `ProcessKind::Gpu` children start only on Windows). Media
//!   processes decode in software (dav1d, libvpx, Opus; no VideoToolbox),
//!   so renderers and media processes need no Mach services at all.
//! - **Network service**: outbound and inbound IP sockets (HTTP, WebSocket,
//!   WebRTC's UDP with local binds and mDNS), DNS through `getaddrinfo`
//!   (mDNSResponder), certificate verification through the Security
//!   framework (`rustls-platform-verifier`: trustd, securityd), and reads
//!   of `file:` URLs, which the network service serves. It writes nothing:
//!   the HTTP cache's persistent tier and the cookie store live in the
//!   browser (`rustomium_net::cache_service`, `cookie_persist`).
//! - **Capture process** (`Level::Device`): microphones through CoreAudio
//!   (cpal) — coreaudiod/audiohald and TCC; no network (WebRTC transport
//!   runs in the network service), no cameras on macOS yet.
//!
//! Before `sandbox_init` the process already ran dyld and every library
//! initializer (the binary links AppKit, Metal, CoreAudio, Security …),
//! claimed its IPC link and, for media processes, preloaded decoders.

use crate::Level;

/// Font directories strict children may not read (the user's own,
/// `~/Library/Fonts`, is in the home directory nothing allows).
pub(crate) const FONT_DIRS: &[&str] = &[
    "/System/Library/Fonts",
    "/Library/Fonts",
    "/Network/Library/Fonts",
];

/// Downloadable system fonts (mobile assets) strict children may not read.
const FONT_ASSETS_REGEX: &str = "^/System/Library/AssetsV2/com_apple_MobileAsset_Font";

/// System libraries and frameworks every child may read and map
/// executable: dyld loads them lazily for code paths that run after
/// `sandbox_init` (and symbolizing a backtrace reads them).
const SYSTEM_LIBRARY_PATHS: &[&str] = &[
    "/usr/lib",
    "/System/Library/Frameworks",
    "/System/Library/PrivateFrameworks",
    // The dyld shared cache: macOS 11–12, then the OS cryptex (13+).
    "/System/Library/dyld",
    "/System/Volumes/Preboot/Cryptexes/OS",
    "/System/Cryptexes/OS",
    "/private/var/db/dyld",
];

/// Single system files every child may read.
const SYSTEM_FILES: &[&str] = &[
    // The OS version (`NSProcessInfo`, CoreFoundation).
    "/System/Library/CoreServices/SystemVersion.plist",
    // Randomness (getentropy needs no file, but some libraries open these).
    "/dev/urandom",
    "/dev/random",
];

/// sysctl names every child may read: CPU and memory facts the standard
/// library, the allocator, the JIT's feature detection and the system
/// libraries ask for. Notably not `kern.proc.*` (other processes),
/// `kern.hostname` or network tables.
const SYSCTL_READ_PREFIXES: &[&str] = &["hw.", "machdep.cpu."];
const SYSCTL_READ_NAMES: &[&str] = &[
    "kern.argmax",
    "kern.hv_vmm_present",
    "kern.maxfilesperproc",
    "kern.osproductversion",
    "kern.osrelease",
    "kern.ostype",
    "kern.osvariant_status",
    "kern.osversion",
    "kern.secure_kernel",
    "kern.usrstack64",
    "kern.version",
    "sysctl.proc_cputype",
    "sysctl.proc_native",
    "sysctl.proc_translated",
];

/// Mach services of the network service (`Level::Medium`).
const NETWORK_MACH_SERVICES: &[&str] = &[
    // DNS: getaddrinfo asks mDNSResponder; libinfo reads the resolver
    // configuration from configd.
    "com.apple.dnssd.service",
    "com.apple.SystemConfiguration.DNSConfiguration",
    "com.apple.SystemConfiguration.configd",
    // Certificate verification (Security framework, SecTrust).
    "com.apple.trustd",
    "com.apple.trustd.agent",
    "com.apple.SecurityServer",
    "com.apple.ocspd",
    // User and group lookups the Security framework makes.
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.opendirectoryd.membership",
    // CFPreferences (Security framework settings) and notifications
    // (keychain changes, time zone changes).
    "com.apple.cfprefsd.daemon",
    "com.apple.cfprefsd.agent",
    "com.apple.system.notification_center",
];

/// Mach services of the capture process (`Level::Device`).
const CAPTURE_MACH_SERVICES: &[&str] = &[
    // CoreAudio's HAL client (cpal input streams).
    "com.apple.audio.audiohald",
    "com.apple.audio.coreaudiod",
    "com.apple.audio.AudioComponentRegistrar",
    // Microphone permission (TCC).
    "com.apple.tccd",
    "com.apple.tccd.system",
    "com.apple.cfprefsd.daemon",
    "com.apple.cfprefsd.agent",
    "com.apple.system.notification_center",
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.opendirectoryd.membership",
];

/// Paths injected into a profile (absolute; unusable ones leave their rule
/// out).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Params {
    /// The process's own executable, resolved (no symbolic links: Seatbelt
    /// matches resolved paths). Readable so that a panic can symbolize its
    /// backtrace.
    pub(crate) exe: Option<String>,
    /// The home directory (the legacy profile denies reading it).
    pub(crate) home: Option<String>,
}

/// Which profile [`lockdown`](crate::macos) applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `(deny default)` with minimal allows (the default).
    DenyDefault,
    /// The first profiles, `(allow default)` with denials
    /// (`RUSTOMIUM_SEATBELT_LEGACY=1`, for diagnosing breakage).
    Legacy,
}

/// The environment variable that selects [`Kind::Legacy`] (value `1`).
pub(crate) const LEGACY_ENV: &str = "RUSTOMIUM_SEATBELT_LEGACY";

impl Kind {
    /// The kind selected by the environment variable value `legacy`.
    pub(crate) fn from_env_value(legacy: Option<&str>) -> Kind {
        match legacy.map(str::trim) {
            Some("1" | "true" | "yes") => Kind::Legacy,
            _ => Kind::DenyDefault,
        }
    }

    /// The layer name [`crate::Report::applied`] lists.
    pub(crate) fn layer(self) -> &'static str {
        match self {
            Kind::DenyDefault => "seatbelt-deny-default",
            Kind::Legacy => "seatbelt-legacy",
        }
    }
}

/// Quotes `s` as an SBPL string literal; `None` for strings that do not
/// belong in a profile (control characters).
pub(crate) fn sbpl_string(s: &str) -> Option<String> {
    if s.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Some(out)
}

/// An absolute path without trailing slashes, quoted; `None` if it is not
/// usable in a rule (relative, the root itself, control characters).
fn path_literal(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if !path.starts_with('/') || trimmed.is_empty() {
        return None;
    }
    sbpl_string(trimmed)
}

/// The directories above `path` (`/a/b/c` → `/`, `/a`, `/a/b`).
fn ancestors(path: &str) -> Vec<String> {
    let mut out = vec!["/".to_owned()];
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for i in 1..parts.len() {
        out.push(format!("/{}", parts[..i].join("/")));
    }
    out
}

/// The profile of `kind` for a process at `level`.
pub(crate) fn profile(kind: Kind, level: Level, params: &Params) -> String {
    match kind {
        Kind::DenyDefault => deny_default(level, params),
        Kind::Legacy => legacy(level, params.home.as_deref()),
    }
}

/// Appends `(<action> <ops> <filter> …)` with one filter per line.
fn rule(p: &mut String, head: &str, filters: &[String]) {
    if filters.is_empty() {
        return;
    }
    p.push('(');
    p.push_str(head);
    for f in filters {
        p.push_str("\n  ");
        p.push_str(f);
    }
    p.push_str(")\n");
}

fn literals(paths: &[&str]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|s| path_literal(s))
        .map(|s| format!("(literal {s})"))
        .collect()
}

fn subpaths(paths: &[&str]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|s| path_literal(s))
        .map(|s| format!("(subpath {s})"))
        .collect()
}

fn global_names(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter_map(|s| sbpl_string(s))
        .map(|s| format!("(global-name {s})"))
        .collect()
}

/// The deny-default profile of `level`.
fn deny_default(level: Level, params: &Params) -> String {
    let mut p = String::from(
        "(version 1)\n\
         ; Everything not allowed below is denied (and logged by the kernel).\n\
         (deny default)\n",
    );

    p.push_str("\n; This process only: its own info and signals (abort on panic).\n");
    p.push_str("(allow process-info* (target self))\n");
    p.push_str("(allow signal (target self))\n");

    p.push_str("\n; CPU, memory and OS version facts; not other processes.\n");
    let mut sysctl: Vec<String> = SYSCTL_READ_PREFIXES
        .iter()
        .filter_map(|s| sbpl_string(s))
        .map(|s| format!("(sysctl-name-prefix {s})"))
        .collect();
    sysctl.extend(
        SYSCTL_READ_NAMES
            .iter()
            .filter_map(|s| sbpl_string(s))
            .map(|s| format!("(sysctl-name {s})")),
    );
    if level == Level::Strict {
        rule(&mut p, "allow sysctl-read", &sysctl);
    } else {
        // Services also enumerate network interfaces (WebRTC candidates,
        // getifaddrs reads the routing tables) and ask libraries that read
        // further names; reading is harmless at this level. No writes.
        p.push_str("(allow sysctl-read)\n");
    }

    p.push_str(
        "\n; IPC: shared memory this process creates (`shm_open` of /rom<pid>.<n>.<t>,\n\
         ; unlinked at once) and socketpairs for new links. Inherited and received\n\
         ; descriptors need no rule.\n",
    );
    p.push_str(
        "(allow ipc-posix-shm-read-data ipc-posix-shm-read-metadata\n  \
         ipc-posix-shm-write-create ipc-posix-shm-write-data ipc-posix-shm-write-unlink\n  \
         (ipc-posix-name-regex #\"^/?rom[0-9a-f]+\\.[0-9a-f]+\\.[0-9a-f]+$\"))\n",
    );
    // AF_UNIX is 1.
    p.push_str("(allow system-socket (socket-domain 1))\n");

    p.push_str("\n; Devices.\n");
    p.push_str("(allow file-read* file-write-data (literal \"/dev/null\"))\n");
    p.push_str(
        "; dyld registers DTrace probes through it (at load, harmless later).\n\
         (allow file-read* file-write-data file-ioctl (literal \"/dev/dtracehelper\"))\n",
    );

    p.push_str("\n; System libraries, frameworks, the dyld shared cache, the OS version.\n");
    let libs = subpaths(SYSTEM_LIBRARY_PATHS);
    rule(&mut p, "allow file-read* file-map-executable", &libs);
    rule(&mut p, "allow file-read*", &literals(SYSTEM_FILES));

    let exe = params.exe.as_deref().and_then(path_literal);
    if let Some(exe) = &exe {
        p.push_str("\n; The own executable and its debug symbols (backtraces of panics).\n");
        let dsym = params
            .exe
            .as_deref()
            .and_then(|e| path_literal(&format!("{}.dSYM", e.trim_end_matches('/'))));
        let mut own = vec![format!("(literal {exe})")];
        own.extend(dsym.map(|d| format!("(subpath {d})")));
        rule(&mut p, "allow file-read* file-map-executable", &own);
    }

    // Metadata of the directories above everything readable (path
    // resolution, `realpath`); not their contents.
    let mut above: Vec<String> = Vec::new();
    let readable = SYSTEM_LIBRARY_PATHS
        .iter()
        .chain(SYSTEM_FILES)
        .map(|s| (*s).to_owned())
        .chain(params.exe.clone().filter(|_| exe.is_some()));
    for path in readable {
        for a in ancestors(&path) {
            if !above.contains(&a) {
                above.push(a);
            }
        }
    }
    above.sort();
    let above: Vec<&str> = above.iter().map(String::as_str).collect();
    let mut meta: Vec<String> = vec!["(literal \"/\")".to_owned()];
    meta.extend(literals(&above));
    meta.dedup();
    p.push_str("\n; Metadata (not contents) of the directories above those.\n");
    rule(&mut p, "allow file-read-metadata", &meta);

    match level {
        Level::Strict => strict(&mut p),
        Level::Medium | Level::Gpu => network(&mut p),
        Level::Device => capture(&mut p),
    }
    p
}

/// Renderers and media processes: nothing beyond the common rules but the
/// JIT. No network, no Mach services, no files beyond system libraries.
fn strict(p: &mut String) {
    p.push_str(
        "\n; Strict (renderers, media processes): no network, no Mach services, no\n\
         ; IOKit, no files but the above, no fork or exec.\n\
         ; The JavaScript JIT maps memory read-write, then read-execute.\n\
         (allow dynamic-code-generation)\n",
    );
    p.push_str(
        "; Fonts reach renderers from the browser's font service (D-31). Nothing\n\
         ; above allows them; these rules keep it so if a broader allow is added.\n",
    );
    let mut fonts = subpaths(FONT_DIRS);
    fonts.push(format!("(regex #\"{FONT_ASSETS_REGEX}\")"));
    fonts.push("(regex #\"/Library/Fonts(/|$)\")".to_owned());
    rule(p, "deny file-read*", &fonts);
}

/// The network service (`Level::Medium`; `Level::Gpu` shares it: there is
/// no GPU process on macOS, a future one would need Metal and IOKit rules).
fn network(p: &mut String) {
    p.push_str(
        "\n; Network service: reads files (it serves file: URLs; trust settings and\n\
         ; keychains for certificate verification), writes none.\n\
         (allow file-read*)\n\
         ; Preferences of the Security framework.\n\
         (allow user-preference-read)\n",
    );
    p.push_str(
        "; IP sockets: HTTP(S), WebSocket, WebRTC (UDP, local binds, mDNS).\n\
         (allow system-socket)\n\
         (allow network-outbound (remote ip))\n\
         (allow network-inbound (local ip))\n\
         (allow network-bind (local ip))\n\
         ; DNS: getaddrinfo talks to mDNSResponder over this socket.\n\
         (allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n",
    );
    p.push_str("; DNS, certificate verification, preferences, notifications.\n");
    rule(p, "allow mach-lookup", &global_names(NETWORK_MACH_SERVICES));
    p.push_str(
        "; Keychain change notifications of the Security framework.\n\
         (allow ipc-posix-shm-read-data ipc-posix-shm-write-data\n  \
         (ipc-posix-name \"com.apple.AppleDatabaseChanged\"))\n",
    );
}

/// The capture process (`Level::Device`): microphones through CoreAudio.
fn capture(p: &mut String) {
    p.push_str(
        "\n; Capture process: microphones through CoreAudio. Reads files (HAL\n\
         ; plug-ins, audio component registrations), writes none, no network.\n\
         (allow file-read*)\n\
         (allow user-preference-read)\n\
         (allow device-microphone)\n",
    );
    rule(p, "allow mach-lookup", &global_names(CAPTURE_MACH_SERVICES));
    p.push_str(
        "; CoreAudio's I/O buffers shared with coreaudiod.\n\
         (allow ipc-posix-shm-read-data ipc-posix-shm-read-metadata ipc-posix-shm-write-data\n  \
         (ipc-posix-name-regex #\"^/?AudioIO\"))\n",
    );
}

/// The first profiles: deny-lists on top of `(allow default)`. Strict
/// children cannot open IP sockets, write files, execute or fork programs,
/// or read the home directory or the font directories; the others cannot
/// write files or execute programs.
///
/// Both kinds leave dynamic code generation allowed: renderers run
/// oxide-js's JIT, which maps memory read-write and then read-execute (no
/// `MAP_JIT`). Builds are not signed with the hardened runtime; a signed
/// build would need the `com.apple.security.cs.allow-unsigned-executable-memory`
/// entitlement for renderers, else the JIT's start-up probe fails and the
/// engine interprets.
fn legacy(level: Level, home: Option<&str>) -> String {
    let mut p = String::from(
        "(version 1)\n\
         (allow default)\n\
         (deny process-exec*)\n\
         (deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\"))\n",
    );
    if level == Level::Strict {
        p.push_str(
            "(deny process-fork)\n\
             (deny network-outbound (remote ip))\n\
             (deny network-inbound (local ip))\n\
             (deny network-bind (local ip))\n",
        );
        if let Some(home) = home.and_then(path_literal) {
            p.push_str(&format!("(deny file-read* (subpath {home}))\n"));
        }
        // Installed fonts reach renderers through the browser's font
        // service: no font files, no CoreText enumeration in the child.
        for dir in subpaths(FONT_DIRS) {
            p.push_str(&format!("(deny file-read* {dir})\n"));
        }
        p.push_str(&format!(
            "(deny file-read* (regex #\"{FONT_ASSETS_REGEX}\"))\n"
        ));
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVELS: [Level; 4] = [Level::Strict, Level::Medium, Level::Gpu, Level::Device];

    fn params() -> Params {
        Params {
            exe: Some("/Applications/rustOmium.app/Contents/MacOS/rustomium".into()),
            home: Some("/Users/a".into()),
        }
    }

    /// The top-level forms of an SBPL text (comments dropped), checking
    /// that parentheses balance outside strings and regex literals and
    /// that every string is terminated.
    fn forms(p: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut cur = String::new();
        let mut chars = p.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ';' => {
                    // A comment to the end of the line.
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                '"' => {
                    cur.push(c);
                    let mut closed = false;
                    while let Some(c) = chars.next() {
                        cur.push(c);
                        match c {
                            '\\' => cur.push(chars.next().expect("escape at end")),
                            '"' => {
                                closed = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    assert!(closed, "unterminated string in {p}");
                    continue;
                }
                '(' => depth += 1,
                ')' => {
                    assert!(depth > 0, "unbalanced ')' in {p}");
                    depth -= 1;
                }
                _ => {}
            }
            if depth > 0 || c == ')' {
                cur.push(c);
            } else {
                assert!(c.is_whitespace(), "stray {c:?} outside a form in {p}");
            }
            if depth == 0 && c == ')' {
                out.push(std::mem::take(&mut cur));
            }
        }
        assert_eq!(depth, 0, "unbalanced '(' in {p}");
        out
    }

    #[test]
    fn every_level_is_deny_default_and_well_formed() {
        for level in LEVELS {
            let p = profile(Kind::DenyDefault, level, &params());
            let f = forms(&p);
            assert_eq!(f[0], "(version 1)", "{level:?}");
            assert_eq!(f[1], "(deny default)", "{level:?}");
            assert!(
                !p.contains("(allow default)"),
                "{level:?} allows by default"
            );
            for form in &f {
                assert!(
                    form.starts_with("(version ")
                        || form.starts_with("(allow ")
                        || form.starts_with("(deny "),
                    "{level:?}: {form}"
                );
            }
        }
        for level in LEVELS {
            forms(&profile(Kind::Legacy, level, &params()));
        }
    }

    #[test]
    fn common_rules_are_present() {
        for level in LEVELS {
            let p = profile(Kind::DenyDefault, level, &params());
            for needle in [
                "(allow process-info* (target self))",
                "(allow signal (target self))",
                "ipc-posix-shm-write-create",
                "(ipc-posix-name-regex #\"^/?rom",
                "(allow system-socket (socket-domain 1))",
                "(subpath \"/usr/lib\")",
                "(subpath \"/System/Library/Frameworks\")",
                "(subpath \"/System/Volumes/Preboot/Cryptexes/OS\")",
                "(literal \"/dev/urandom\")",
                "(literal \"/Applications/rustOmium.app/Contents/MacOS/rustomium\")",
                "(subpath \"/Applications/rustOmium.app/Contents/MacOS/rustomium.dSYM\")",
                "(literal \"/Applications/rustOmium.app/Contents/MacOS\")",
            ] {
                assert!(p.contains(needle), "{level:?} lacks {needle}:\n{p}");
            }
            // Nobody writes files, forks or executes programs.
            for needle in [
                "file-write*",
                "process-fork",
                "process-exec",
                "sysctl-write",
            ] {
                assert!(!p.contains(needle), "{level:?} has {needle}:\n{p}");
            }
            // The home directory is never allowed.
            assert!(!p.contains("/Users/a"), "{level:?}:\n{p}");
        }
    }

    #[test]
    fn strict_profile_allows_no_services_network_or_fonts() {
        let p = profile(Kind::DenyDefault, Level::Strict, &params());
        for needle in [
            "mach-lookup",
            "network-outbound",
            "network-inbound",
            "network-bind",
            "iokit",
            "user-preference",
            "(allow file-read*)\n",
            "(allow sysctl-read)\n",
            "kern.proc",
            "(subpath \"/System/Library\")",
        ] {
            assert!(!p.contains(needle), "strict profile has {needle}:\n{p}");
        }
        assert!(p.contains("(allow dynamic-code-generation)"));
        assert!(p.contains("(sysctl-name-prefix \"hw.\")"));
        for dir in FONT_DIRS {
            assert!(p.contains(&format!("(subpath \"{dir}\")")), "{dir}");
        }
        assert!(p.contains("com_apple_MobileAsset_Font"));
        // The font denials come after every allow (later rules win).
        let last_allow = p.rfind("(allow ").expect("allows");
        let font_deny = p.find("(deny file-read*").expect("font denial");
        assert!(font_deny > last_allow, "{p}");
    }

    #[test]
    fn network_profile_has_sockets_dns_and_trust_but_no_writes() {
        for level in [Level::Medium, Level::Gpu] {
            let p = profile(Kind::DenyDefault, level, &params());
            for needle in [
                "(allow network-outbound (remote ip))",
                "(allow network-inbound (local ip))",
                "(allow network-bind (local ip))",
                "(literal \"/private/var/run/mDNSResponder\")",
                "(global-name \"com.apple.dnssd.service\")",
                "(global-name \"com.apple.trustd.agent\")",
                "(global-name \"com.apple.SecurityServer\")",
                "(allow file-read*)\n",
            ] {
                assert!(p.contains(needle), "{level:?} lacks {needle}:\n{p}");
            }
            assert!(!p.contains("dynamic-code-generation"), "{p}");
            assert!(!p.contains("audio"), "{p}");
        }
    }

    #[test]
    fn capture_profile_has_audio_but_no_network() {
        let p = profile(Kind::DenyDefault, Level::Device, &params());
        for needle in [
            "(global-name \"com.apple.audio.coreaudiod\")",
            "(global-name \"com.apple.audio.audiohald\")",
            "(global-name \"com.apple.tccd\")",
            "(allow device-microphone)",
        ] {
            assert!(p.contains(needle), "lacks {needle}:\n{p}");
        }
        for needle in ["network-", "dnssd", "trustd", "dynamic-code-generation"] {
            assert!(!p.contains(needle), "has {needle}:\n{p}");
        }
    }

    #[test]
    fn paths_are_quoted_and_bad_ones_left_out() {
        assert_eq!(
            sbpl_string("/Users/a \"b\"\\c").as_deref(),
            Some("\"/Users/a \\\"b\\\"\\\\c\"")
        );
        assert_eq!(sbpl_string("/a\nb"), None);
        assert_eq!(path_literal("/a/b/").as_deref(), Some("\"/a/b\""));
        assert_eq!(path_literal("a/b"), None);
        assert_eq!(path_literal("/"), None);
        // An executable path that would break out of its string is quoted.
        let evil = Params {
            exe: Some("/tmp/x\") (allow default) (\"".into()),
            home: None,
        };
        let p = profile(Kind::DenyDefault, Level::Strict, &evil);
        let f = forms(&p);
        assert!(!f.iter().any(|f| f == "(allow default)"), "{p}");
        assert!(p.contains("(literal \"/tmp/x\\\") (allow default) (\\\"\")"));
        // Control characters leave the rule out.
        let bad = Params {
            exe: Some("/tmp/x\n(allow default)".into()),
            home: None,
        };
        let p = profile(Kind::DenyDefault, Level::Strict, &bad);
        forms(&p);
        assert!(!p.contains("/tmp/x"), "{p}");
        // No executable: still well formed.
        forms(&profile(
            Kind::DenyDefault,
            Level::Medium,
            &Params::default(),
        ));
    }

    #[test]
    fn ancestors_of_paths() {
        assert_eq!(ancestors("/a/b/c"), ["/", "/a", "/a/b"]);
        assert_eq!(ancestors("/a"), ["/"]);
    }

    #[test]
    fn legacy_profile_is_the_old_deny_list() {
        let p = profile(
            Kind::Legacy,
            Level::Strict,
            &Params {
                exe: None,
                home: Some("/Users/a \"b\"/".into()),
            },
        );
        assert!(p.contains("(allow default)"));
        assert!(p.contains("(deny file-read* (subpath \"/Users/a \\\"b\\\"\"))"));
        assert!(p.contains("(deny file-read* (subpath \"/System/Library/Fonts\"))"));
        assert!(p.contains("(deny file-read* (subpath \"/Library/Fonts\"))"));
        assert!(p.contains("com_apple_MobileAsset_Font"));
        assert!(!p.contains("(allow file-read*"));
        let m = profile(Kind::Legacy, Level::Medium, &params());
        assert!(m.contains("(deny file-write*)"));
        assert!(!m.contains("Fonts"));
    }

    #[test]
    fn legacy_knob() {
        assert_eq!(Kind::from_env_value(None), Kind::DenyDefault);
        assert_eq!(Kind::from_env_value(Some("0")), Kind::DenyDefault);
        assert_eq!(Kind::from_env_value(Some("1")), Kind::Legacy);
        assert_ne!(Kind::Legacy.layer(), Kind::DenyDefault.layer());
    }
}
