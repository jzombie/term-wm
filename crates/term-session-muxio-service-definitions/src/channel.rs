use std::fmt;

use interprocess::local_socket::{GenericNamespaced, prelude::*};
pub use term_wm_config::env::{GATEWAY_NAMESPACE, NAMESPACE_ENV_VAR, SESSION_GATEWAY_ENV_VAR};

// TODO: Move to config
/// Default workspace name (namespace when no `/` is present).
pub const DEFAULT_WORKSPACE: &str = "default";

/// Client-side cap for one reachability-probe connect. Interprocess defaults
/// to `ConnectWaitMode::Unbounded`, which on Windows parks in a kernel wait
/// indefinitely when a server instance is busy; probes must stay finite.
/// The 2s floor rides out named-pipe allocation latency on loaded CI workers.
const PROBE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2000);

/// Default session channel name within a workspace.
pub const SESSION_CHANNEL_NAME: &str = "main";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelName {
    pub namespace: String,
    pub name: String,
}

impl ChannelName {
    /// Construct a session channel for the given workspace.
    pub fn session(workspace: &str) -> Self {
        Self {
            namespace: workspace.to_string(),
            name: SESSION_CHANNEL_NAME.to_string(),
        }
    }

    /// Extract the workspace (namespace) from an arbitrary input string.
    /// Handles both raw workspace names (`"ws-123"`) and full channel paths
    /// (`"ws-123/main"`). Does NOT use `ChannelName::parse` which would
    /// misinterpret single-segment strings as a name in the "default" namespace.
    pub fn parse_workspace(input: &str) -> &str {
        input.split('/').next().unwrap_or(input)
    }

    /// Extract the workspace (namespace) from a parsed channel.
    pub fn workspace(&self) -> &str {
        &self.namespace
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let parts: Vec<&str> = input.split('/').collect();
        let (ns, name) = match parts.as_slice() {
            [name] => ("default", *name),
            [ns, name] => (*ns, *name),
            _ => {
                return Err(format!(
                    "invalid channel format '{input}': expected 'name' or 'namespace/name'"
                ));
            }
        };
        let is_valid = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        if !is_valid(ns) {
            return Err(format!(
                "invalid namespace '{ns}': must be non-empty alphanumeric, hyphen, or underscore"
            ));
        }
        if !is_valid(name) {
            return Err(format!(
                "invalid name '{name}': must be non-empty alphanumeric, hyphen, or underscore"
            ));
        }
        Ok(Self {
            namespace: ns.to_string(),
            name: name.to_string(),
        })
    }

    /// Parse a gateway channel string losslessly.
    ///
    /// Unlike [`Self::parse`] (session channels, strictly `name` or
    /// `namespace/name`), gateway names carry the full endpoint path, e.g.
    /// `term-wm-dev-1a2b3c4d/prod/alice/gateway`. The namespace is everything
    /// before the **last** `/` (possibly multi-segment) and the name is the
    /// trailing segment. [`Display`](fmt::Display) rejoins both with `/`, so
    /// a parsed gateway round-trips byte-exact; this is what makes pinned
    /// `--gateway <name>` daemon spawns bind exactly the socket the client
    /// probed.
    pub fn parse_gateway(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let Some((ns, name)) = input.rsplit_once('/') else {
            return Err(format!(
                "invalid gateway '{input}': expected '<namespace>/<name>'"
            ));
        };
        let is_valid = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        for segment in ns.split('/').chain(std::iter::once(name)) {
            if !is_valid(segment) {
                return Err(format!(
                    "invalid gateway segment '{segment}' in '{input}': segments must be non-empty alphanumeric, hyphen, or underscore"
                ));
            }
        }
        Ok(Self {
            namespace: ns.to_string(),
            name: name.to_string(),
        })
    }
}

impl fmt::Display for ChannelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

// ── Build identity / generation scoping ─────────────────────
//
// Identity constants and selection logic live in
// `term_wm_config::build_identity` (single source of truth, publishable);
// this crate consumes the baked values through its build script and picks
// the generation hash at runtime via the accessor below.

/// Public read-only accessor: the generation hash applied by THIS process
/// to default-resolved gateway names (`gateway-<hash8>` suffix).
///
/// Deliberately NOT applied to explicit `--gateway <NAME>` overrides: those
/// are power-user/test escape hatches taken verbatim.
pub fn default_generation_hash() -> &'static str {
    term_wm_config::build_identity::default_generation_hash()
}

// ── IPC endpoint probing ──────────────────────────────────────────────

/// Returns `true` if a session server is reachable on the given channel.
///
/// The probe uses the exact same `GenericNamespaced` mapping as muxio's
/// `RpcIpcServer::serve` and `RpcIpcClient`, so it always targets the socket
/// location the library chose on the current platform (Linux abstract
/// namespace, macOS `/tmp`, Windows named pipes).
///
/// The client connect carries a hard timeout (`PROBE_CONNECT_TIMEOUT`):
/// interprocess defaults to `ConnectWaitMode::Unbounded`, which on Windows
/// parks in a kernel wait indefinitely when a server instance is busy (a
/// freshly spawned daemon still serving a previous connection), so probes
/// must stay finite or callers can hang forever.
pub fn probe_ipc_endpoint(channel: &ChannelName) -> bool {
    matches!(probe_endpoint_outcome(channel), Ok(ProbeOutcome::Live))
}

/// Fine-grained probe result used by the daemon's stale-socket recovery gate
///. Only [`ProbeOutcome::Stale`] authorizes unlinking an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// A live server answered the connect.
    Live,
    /// Nothing is accepting: either the connect was refused (stale socket
    /// file left behind by a crashed daemon) or the socket file has already
    /// vanished. Safe to remove and re-bind.
    Stale,
}

/// Probe the channel and classify the outcome by OS error kind.
///
/// - `Ok(_)` connect succeeded -> [`ProbeOutcome::Live`]
/// - `ConnectionRefused` / `NotFound` -> [`ProbeOutcome::Stale`]
/// - anything else (busy backlog `WouldBlock`, timeout, platform errors)
///   is returned verbatim as `Err`: the caller must NOT unlink in this
///   case, because a live-but-slow owner is indistinguishable from a wedge
///   here.
pub fn probe_endpoint_outcome(channel: &ChannelName) -> Result<ProbeOutcome, std::io::Error> {
    let Ok(name) = channel.to_string().to_ns_name::<GenericNamespaced>() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid channel name for platform",
        ));
    };
    match interprocess::local_socket::ConnectOptions::new()
        .name(name)
        .wait_mode(interprocess::ConnectWaitMode::Timeout(
            PROBE_CONNECT_TIMEOUT,
        ))
        .connect_sync()
    {
        Ok(_) => Ok(ProbeOutcome::Live),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Ok(ProbeOutcome::Stale),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProbeOutcome::Stale),
        // BSD/macOS: connecting to a path that holds a NON-socket regular
        // file (a stale artifact from a crashed daemon) yields ENOTSOCK
        // rather than ConnectionRefused. A live daemon always presents a
        // real socket, so ENOTSOCK proves the path is safely vacated.
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly"
        ))]
        Err(e) if e.raw_os_error() == Some(libc::ENOTSOCK) => Ok(ProbeOutcome::Stale),
        Err(e) => Err(e),
    }
}

/// Resolve the logical gateway channel name.
///
/// Resolution order:
/// 1. The process-local override installed via
///    `term_wm_config::env::set_gateway_override` (fed by the `--gateway
///    <NAME>` CLI flag) wins wholesale (parsed with
///    [`ChannelName::parse_gateway`] so multi-segment endpoint paths
///    round-trip byte-exact; the caller takes full responsibility for the
///    entire path, including the user segment). Deliberately process-local:
///    it never reaches PTY children, so a pinned launch cannot leak its
///    endpoint into descendants' resolution.
/// 2. Otherwise the endpoint is `<namespace>/<user>/gateway` where:
///    - `<namespace>` is `TERM_WM_NAMESPACE` when set to a valid segment
///      (alphanumeric/hyphen/underscore, same charset as
///      [`ChannelName::parse_gateway`]; invalid or empty values are rejected
///      and fall back to the default), else [`GATEWAY_NAMESPACE`];
///    - `<user>` is the current OS user, folded onto a bounded segment
///      charset (valid names up to 49 bytes pass through unchanged).
///
/// The path deliberately contains NO application-profile component: the
/// environment (`TERM_WM_ENV`, `--env`) scopes project tasks only, so
/// changing a runtime profile can never fork daemon lifecycles. Local
/// development isolation is enforced at the toolchain boundary: the repo's
/// committed `.cargo/config.toml` sets `TERM_WM_NAMESPACE=term-wm-dev` for
/// every cargo-driven execution while preserving the OS-level `<user>`
/// segment (multi-tenant safe). Binaries executed directly never see the
/// injection and bind the shared default namespace.
///
/// The inception marker ([`SESSION_GATEWAY_ENV_VAR`]) is deliberately NOT an
/// input here: daemons stamp the socket they actually bound, so children can
/// compare their host session's endpoint against any requested target.
pub fn gateway_channel_name() -> ChannelName {
    if let Some(name) = term_wm_config::env::gateway_override() {
        return ChannelName::parse_gateway(&name).unwrap_or_else(|_| ChannelName {
            namespace: GATEWAY_NAMESPACE.to_string(),
            name: "gateway".to_string(),
        });
    }
    // Keep the namespace/name split identical to `parse_gateway`'s.
    ChannelName {
        namespace: format!(
            "{}/{}",
            resolve_gateway_namespace(),
            sanitize_gateway_user(&current_os_user())
        ),
        name: format!(
            "gateway{}",
            term_wm_config::build_identity::default_generation_suffix()
        ),
    }
}

/// Byte cap on the folded username prefix, leaving `sun_path` headroom.
const MAX_SANITIZED_USER_PREFIX: usize = 32;

/// Longest user segment produced by [`sanitize_gateway_user`]: the capped
/// prefix plus `-` and a 16-hex-digit digest.
const MAX_GATEWAY_USER_SEGMENT: usize = MAX_SANITIZED_USER_PREFIX + 1 + 16;

/// Fold an OS username onto a bounded gateway segment (`[A-Za-z0-9_-]+`).
/// Empty/whitespace inputs return `"user"`; valid segments up to
/// [`MAX_GATEWAY_USER_SEGMENT`] bytes pass through unchanged; all other
/// inputs fold to an ASCII prefix capped at [`MAX_SANITIZED_USER_PREFIX`]
/// bytes plus a 64-bit FNV-1a hex digest of `raw`.
fn sanitize_gateway_user(raw: &str) -> String {
    if raw.trim().is_empty() {
        return "user".to_string();
    }
    if is_valid_segment(raw) && raw.len() <= MAX_GATEWAY_USER_SEGMENT {
        return raw.to_string();
    }
    let mut cleaned = String::with_capacity(MAX_SANITIZED_USER_PREFIX);
    for c in raw.chars() {
        let mapped = if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            c
        } else {
            '-'
        };
        if mapped == '-' && (cleaned.is_empty() || cleaned.ends_with('-')) {
            continue;
        }
        cleaned.push(mapped);
        if cleaned.len() == MAX_SANITIZED_USER_PREFIX {
            break;
        }
    }
    let prefix = cleaned.trim_end_matches('-');
    let prefix = if prefix.is_empty() { "user" } else { prefix };
    format!(
        "{prefix}-{:016x}",
        term_wm_config::build_identity::fnv1a64(raw.as_bytes())
    )
}

/// Resolve the gateway namespace root: `TERM_WM_NAMESPACE` when set to a
/// valid segment, else [`GATEWAY_NAMESPACE`].
///
/// Validation matches the strict segment charset (`parse_gateway`):
/// alphanumeric, hyphen, underscore. Values containing path characters
/// (`/`, `.`) or empty after trimming are rejected and fall back to the
/// static default, so the namespace can never smuggle path traversal into
/// the endpoint.
fn resolve_gateway_namespace() -> String {
    match std::env::var(NAMESPACE_ENV_VAR) {
        Ok(ns) if is_valid_segment(ns.trim()) => ns.trim().to_string(),
        _ => GATEWAY_NAMESPACE.to_string(),
    }
}

/// Whether `s` is a valid single channel segment: non-empty and composed
/// only of ASCII alphanumerics, hyphens, and underscores.
fn is_valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// One-line `--help` footer describing the resolved gateway. Shared by both
/// the `term-wm` and `term-session` binaries so the label stays consistent.
pub fn gateway_help_line() -> String {
    format!("Persistence gateway: {}", gateway_channel_name())
}

/// Current OS username for the user-scoped default gateway name.
/// From `$USER` (Unix) / `USERNAME` (Windows), falling back to "user".
fn current_os_user() -> String {
    #[cfg(windows)]
    {
        std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string())
    }
    #[cfg(not(windows))]
    {
        std::env::var("USER").unwrap_or_else(|_| {
            // Fall back to the numeric uid via getpwuid when $USER is unset.
            let uid = unsafe { libc::getuid() };
            unsafe {
                let pw = libc::getpwuid(uid);
                if pw.is_null() {
                    return "user".to_string();
                }
                let name = (*pw).pw_name;
                if name.is_null() {
                    return "user".to_string();
                }
                let cstr = std::ffi::CStr::from_ptr(name);
                cstr.to_string_lossy().into_owned()
            }
        })
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;

    /// Pins subcrate build-identity wiring: this crate's
    /// build.rs must walk to the SAME canonicalized `[workspace]` root as
    /// every other participating crate, or default endpoints would split
    /// by crate. Any build.rs that stops early or skips canonicalization
    /// flips this red.
    #[test]
    fn generation_hash_is_identical_across_workspace_crates() {
        assert_eq!(
            default_generation_hash(),
            term_wm_config::build_identity::default_generation_hash()
        );
    }

    /// Serializes tests that mutate the process-local gateway override,
    /// which is process-global state unsafe to read/write concurrently.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Snapshot of the env vars and override cell gateway resolution
    /// reads, restored on drop (including on panic). Owns the
    /// `env_lock` guard, which is released only after restoration:
    /// `Drop::drop` runs before any field is dropped.
    struct GatewayEnvSnapshot {
        user: Option<std::ffi::OsString>,
        username: Option<std::ffi::OsString>,
        logname: Option<std::ffi::OsString>,
        namespace: Option<std::ffi::OsString>,
        environment: Option<std::ffi::OsString>,
        gateway_override: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl GatewayEnvSnapshot {
        fn acquire() -> Self {
            let lock = env_lock();
            Self {
                user: std::env::var_os("USER"),
                username: std::env::var_os("USERNAME"),
                logname: std::env::var_os("LOGNAME"),
                namespace: std::env::var_os(NAMESPACE_ENV_VAR),
                environment: std::env::var_os(term_wm_config::env::ENVIRONMENT_ENV_VAR),
                gateway_override: term_wm_config::env::gateway_override(),
                _lock: lock,
            }
        }
    }

    impl Drop for GatewayEnvSnapshot {
        fn drop(&mut self) {
            // SAFETY: `self._lock` serializes every test in this module
            // that reads or writes these keys (all such access in this
            // crate is in this module) and stays held until after this
            // body. Threads outside those tests could still be reading
            // unrelated env vars concurrently, as with any `set_var` use.
            unsafe {
                let pairs = [
                    ("USER", &self.user),
                    ("USERNAME", &self.username),
                    ("LOGNAME", &self.logname),
                    (NAMESPACE_ENV_VAR, &self.namespace),
                    (term_wm_config::env::ENVIRONMENT_ENV_VAR, &self.environment),
                ];
                for (key, value) in pairs {
                    match value {
                        Some(v) => std::env::set_var(key, v),
                        None => std::env::remove_var(key),
                    }
                }
            }
            term_wm_config::env::set_gateway_override(self.gateway_override.as_deref());
        }
    }

    #[test]
    fn channel_name_parses_name_and_namespace() {
        let single = ChannelName::parse("main").unwrap();
        assert_eq!(single.namespace, "default");
        assert_eq!(single.name, "main");

        let both = ChannelName::parse("workspace/dev").unwrap();
        assert_eq!(both.namespace, "workspace");
        assert_eq!(both.name, "dev");
    }

    #[test]
    fn channel_name_rejects_invalid_input() {
        assert!(ChannelName::parse("").is_err());
        assert!(ChannelName::parse("a/b/c").is_err());
        assert!(ChannelName::parse("has space/name").is_err());
        assert!(ChannelName::parse("/bare").is_err());
    }

    #[test]
    fn channel_name_display_round_trips() {
        let ch = ChannelName::parse("default/main").unwrap();
        assert_eq!(ch.to_string(), "default/main");
    }

    #[test]
    fn gateway_parse_is_lossless_for_multi_segment_endpoints() {
        let raw = "term-wm-dev-1a2b3c4d/prod/alice/gateway";
        let gw = ChannelName::parse_gateway(raw).unwrap();
        assert_eq!(gw.namespace, "term-wm-dev-1a2b3c4d/prod/alice");
        assert_eq!(gw.name, "gateway");
        // Byte-exact round-trip is the property daemon spawn pinning relies on.
        assert_eq!(gw.to_string(), raw);
    }

    #[test]
    fn gateway_parse_accepts_two_segments_like_strict_parse() {
        let gw = ChannelName::parse_gateway("custom/gateway").unwrap();
        assert_eq!(gw.namespace, "custom");
        assert_eq!(gw.name, "gateway");
    }

    #[test]
    fn gateway_parse_rejects_invalid_input() {
        // Bare name without a namespace: gateways are always fully qualified
        // so a pinned spawn can never silently reinterpret its target.
        assert!(ChannelName::parse_gateway("gateway").is_err());
        assert!(ChannelName::parse_gateway("").is_err());
        assert!(ChannelName::parse_gateway("/bare").is_err());
        assert!(ChannelName::parse_gateway("ns/gateway/").is_err());
        assert!(ChannelName::parse_gateway("has space/gateway").is_err());
        assert!(ChannelName::parse_gateway("a//b").is_err());
    }

    #[test]
    fn probe_is_false_when_nothing_is_bound() {
        let channel = ChannelName::parse("probe/not_listening").unwrap();
        assert!(!probe_ipc_endpoint(&channel));
    }

    #[test]
    fn gateway_override_env_wins() {
        let _env = GatewayEnvSnapshot::acquire();
        // SAFETY: `_env` owns the lock serializing this module's env-mutating
        // tests. See `GatewayEnvSnapshot` for the exact scope of that claim.
        unsafe {
            term_wm_config::env::set_gateway_override(Some("test/iso-gateway"));
            std::env::set_var(term_wm_config::env::ENVIRONMENT_ENV_VAR, "prod");
        }
        let gw = gateway_channel_name();
        assert_eq!(gw.to_string(), "test/iso-gateway");
    }

    #[test]
    fn gateway_override_env_round_trips_multi_segment_paths() {
        let _env = GatewayEnvSnapshot::acquire();
        let raw = "term-wm-dev-1a2b3c4d/test/tester/gateway";
        term_wm_config::env::set_gateway_override(Some(raw));
        assert_eq!(gateway_channel_name().to_string(), raw);
    }

    #[test]
    fn gateway_default_is_deterministic_and_user_scoped() {
        let _env = GatewayEnvSnapshot::acquire();
        // SAFETY: `_env` owns the lock serializing this module's env-mutating
        // tests. See `GatewayEnvSnapshot` for the exact scope of that claim.
        unsafe {
            term_wm_config::env::set_gateway_override(None);
            std::env::remove_var(NAMESPACE_ENV_VAR);
            // `current_os_user()` reads $USER on Unix, %USERNAME% on Windows.
            std::env::set_var("USER", "tester");
            std::env::set_var("USERNAME", "tester");
        }
        let a = gateway_channel_name();
        let b = gateway_channel_name();
        assert_eq!(a, b);
        assert_eq!(a.namespace, format!("{GATEWAY_NAMESPACE}/tester"));
        assert_eq!(
            a.to_string(),
            format!(
                "{GATEWAY_NAMESPACE}/tester/gateway{}",
                term_wm_config::build_identity::default_generation_suffix()
            )
        );
        assert!(
            a.name.starts_with("gateway-"),
            "expected generation-suffixed gateway name, got {}",
            a.name
        );
        assert_eq!(
            ChannelName::parse_gateway(&a.to_string()).expect("default must parse"),
            a,
            "default endpoint must survive the pinned-daemon parse unchanged"
        );
    }

    #[test]
    fn gateway_namespace_override_preserves_user_segment() {
        let _env = GatewayEnvSnapshot::acquire();
        // SAFETY: `_env` owns the lock serializing this module's env-mutating
        // tests. See `GatewayEnvSnapshot` for the exact scope of that claim.
        unsafe {
            term_wm_config::env::set_gateway_override(None);
            std::env::set_var(NAMESPACE_ENV_VAR, "term-wm-dev");
            std::env::set_var("USER", "tester");
            std::env::set_var("USERNAME", "tester");
        }
        let gw = gateway_channel_name();
        assert_eq!(gw.namespace, "term-wm-dev/tester");
        assert_eq!(
            gw.to_string(),
            format!(
                "term-wm-dev/tester/gateway{}",
                term_wm_config::build_identity::default_generation_suffix()
            )
        );
    }

    #[test]
    fn gateway_namespace_override_rejects_invalid_segments() {
        let _env = GatewayEnvSnapshot::acquire();
        for bogus in ["../evil", "has.dot", "has/slash", "", "   "] {
            // SAFETY: `_env` owns the lock serializing this module's
            // env-mutating tests. See `GatewayEnvSnapshot` for scope.
            unsafe {
                term_wm_config::env::set_gateway_override(None);
                std::env::set_var(NAMESPACE_ENV_VAR, bogus);
            }
            let gw = gateway_channel_name();
            assert_eq!(
                gw.namespace.split('/').next(),
                Some(GATEWAY_NAMESPACE),
                "bogus={bogus:?} must fall back to the default namespace root"
            );
        }
    }

    #[test]
    fn sanitize_gateway_user_passes_valid_names_through() {
        assert_eq!(sanitize_gateway_user("tester"), "tester");
        assert_eq!(sanitize_gateway_user("john-smith_2"), "john-smith_2");
    }

    #[test]
    fn sanitize_gateway_user_folds_invalid_names_onto_valid_segments() {
        for raw in [
            "John Smith",
            "john.smith",
            "o'brien",
            "jérémy",
            "a..b",
            "张三",
            "иван",
            "...",
            "  tester  ",
        ] {
            let cleaned = sanitize_gateway_user(raw);
            assert!(
                is_valid_segment(&cleaned),
                "raw={raw:?} cleaned={cleaned:?} must be a valid segment"
            );
        }
        assert!(sanitize_gateway_user("John Smith").starts_with("John-Smith-"));
        assert_eq!(sanitize_gateway_user(""), "user");
        assert_eq!(sanitize_gateway_user("   "), "user");
        assert!(sanitize_gateway_user("...").starts_with("user-"));
        assert_ne!(sanitize_gateway_user("..."), "user");
    }

    #[test]
    fn sanitize_gateway_user_keeps_folded_names_distinct() {
        assert_ne!(
            sanitize_gateway_user("john.smith"),
            sanitize_gateway_user("john smith")
        );
        assert_ne!(
            sanitize_gateway_user("john.smith"),
            sanitize_gateway_user("john-smith")
        );
        assert_ne!(sanitize_gateway_user("  tester  "), "tester");
        assert_ne!(
            sanitize_gateway_user("  tester  "),
            sanitize_gateway_user("tester")
        );
        assert_ne!(
            sanitize_gateway_user(" john.smith"),
            sanitize_gateway_user("john.smith")
        );
        assert_ne!(sanitize_gateway_user("张三"), "user");
        assert_ne!(sanitize_gateway_user("李四"), "user");
        assert_ne!(sanitize_gateway_user("张三"), sanitize_gateway_user("李四"));
        assert_ne!(sanitize_gateway_user("张三"), sanitize_gateway_user("田中"));
    }

    #[test]
    fn sanitize_gateway_user_bounds_overlong_names() {
        let long_a = format!("{}b", "a.".repeat(128));
        let long_b = format!("{}c", "a.".repeat(128));
        let cleaned_a = sanitize_gateway_user(&long_a);
        let cleaned_b = sanitize_gateway_user(&long_b);
        assert!(is_valid_segment(&cleaned_a));
        assert!(
            cleaned_a.len() <= MAX_GATEWAY_USER_SEGMENT,
            "cleaned={cleaned_a:?} must stay within the segment bound"
        );
        assert_ne!(cleaned_a, cleaned_b);
        // An overlong name made only of valid characters must not bypass
        // the bound via passthrough.
        let overlong_valid = "a".repeat(128);
        let cleaned_valid = sanitize_gateway_user(&overlong_valid);
        assert!(is_valid_segment(&cleaned_valid));
        assert!(
            cleaned_valid.len() <= MAX_GATEWAY_USER_SEGMENT,
            "cleaned={cleaned_valid:?} must stay within the segment bound"
        );
        assert_ne!(cleaned_valid, overlong_valid);
        // Exact passthrough cutoff: 49 valid bytes pass through, 50 do not.
        let exact = "a".repeat(MAX_GATEWAY_USER_SEGMENT);
        assert_eq!(sanitize_gateway_user(&exact), exact);
        let plus_one = "a".repeat(MAX_GATEWAY_USER_SEGMENT + 1);
        assert_ne!(sanitize_gateway_user(&plus_one), plus_one);
        assert!(sanitize_gateway_user(&plus_one).len() <= MAX_GATEWAY_USER_SEGMENT);
        // An overlong hyphen-only valid segment folds to `user-<digest>`.
        let hyphens = "-".repeat(MAX_GATEWAY_USER_SEGMENT + 1);
        assert!(sanitize_gateway_user(&hyphens).starts_with("user-"));
        // Truncation landing on a folded separator must not leave `--`.
        let boundary_sep = format!("{}.b", "a".repeat(MAX_SANITIZED_USER_PREFIX - 1));
        assert!(!sanitize_gateway_user(&boundary_sep).contains("--"));
    }

    #[test]
    fn gateway_default_round_trips_through_parse_gateway_for_invalid_os_users() {
        let _env = GatewayEnvSnapshot::acquire();
        for bogus in [
            "John Smith",
            "john.smith",
            "o'brien",
            "",
            "张三",
            "  padded  ",
        ] {
            // SAFETY: `_env` owns the lock serializing this module's
            // env-mutating tests. See `GatewayEnvSnapshot` for scope.
            unsafe {
                term_wm_config::env::set_gateway_override(None);
                std::env::remove_var(NAMESPACE_ENV_VAR);
                std::env::remove_var("LOGNAME");
                std::env::set_var("USER", bogus);
                std::env::set_var("USERNAME", bogus);
            }
            let gw = gateway_channel_name();
            let parsed = ChannelName::parse_gateway(&gw.to_string())
                .unwrap_or_else(|e| panic!("bogus={bogus:?} gw={gw} must parse: {e}"));
            assert_eq!(parsed, gw, "bogus={bogus:?} must round-trip unchanged");
        }
    }

    #[test]
    fn gateway_help_line_mentions_gateway() {
        let _env = GatewayEnvSnapshot::acquire();
        // SAFETY: `_env` owns the lock serializing this module's env-mutating
        // tests. See `GatewayEnvSnapshot` for the exact scope of that claim.
        unsafe {
            term_wm_config::env::set_gateway_override(None);
            std::env::remove_var(NAMESPACE_ENV_VAR);
        }
        assert!(
            gateway_help_line().starts_with(&format!("Persistence gateway: {GATEWAY_NAMESPACE}/"))
        );
    }

    #[test]
    fn session_channel_constructs_correctly() {
        let ch = ChannelName::session("ws-123");
        assert_eq!(ch.namespace, "ws-123");
        assert_eq!(ch.name, "main");
        assert_eq!(ch.to_string(), "ws-123/main");
    }

    #[test]
    fn session_channel_default_workspace() {
        let ch = ChannelName::session(DEFAULT_WORKSPACE);
        assert_eq!(ch.to_string(), "default/main");
    }

    #[test]
    fn parse_workspace_raw_name() {
        assert_eq!(ChannelName::parse_workspace("ws-123"), "ws-123");
    }

    #[test]
    fn parse_workspace_channel_path() {
        assert_eq!(ChannelName::parse_workspace("ws-123/main"), "ws-123");
    }

    #[test]
    fn parse_workspace_double_main() {
        assert_eq!(ChannelName::parse_workspace("ws-123/main/main"), "ws-123");
    }

    #[test]
    fn parse_workspace_empty() {
        assert_eq!(ChannelName::parse_workspace(""), "");
    }

    #[test]
    fn workspace_method_returns_namespace() {
        let ch = ChannelName::session("dev");
        assert_eq!(ch.workspace(), "dev");
    }
}
