//! An opencode v2 server API implemented on top of the Ante agent.
//!
//! The point of this shim is to let opencode's *own* TUI run unchanged:
//! `opencode2 --server http://127.0.0.1:PORT` cannot tell it apart from the real
//! server. Everything Ante has no concept of (LSP, formatters, OAuth, git
//! operations) is stubbed, and the pieces Ante does have (a session with a
//! streaming reply, the MCP servers it connects) are translated into the
//! message/event shapes the TUI reads.
//!
//! Shapes come from `packages/protocol/openapi.json` on opencode's `v2` branch.
//! Note the envelope is *not* uniform: most reads answer `{location, data}`,
//! some (like `/api/config`) are a bare array.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ante_sdk::{
    ConnectOptions, EventReceiver, OpSender, connect,
    protocol::{
        Evt, Id, McpServerInfo, Op, PermissionMode, ReviewDecision, SessionRequest, SessionUpdate,
        SkillMetadata, ToolDecision, ToolUse, TurnPauseReason,
    },
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        connect_info::ConnectInfo,
    },
    http::{HeaderMap, Method, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, patch, post},
};
use futures::stream::{self, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Client adapters: stateless wire and launch profiles composed onto the core.
mod adapters;
/// Optional opencode features shared by clients.
mod features;
/// Pasted images: opencode's inline `data:` URL → Ante's `@path` mention.
mod attachments;
/// `/connect`: Ante's provider sign-in, served as opencode integrations.
mod integrations;
/// Mobile push notifications: registration, key agreement and the relay box.
mod push;
/// The sidebar's quota panel: what the client asks for over `/api/rpc`.
mod quota;
/// Rebuilding the snapshot Ante refuses to open after a killed turn.
mod repair;
/// One-command mode owns the terminal: the client must die with us, and the tty
/// must not outlive either of them in raw mode.
mod terminal;

/// Where the shim settles a request when the client does not say. The client
/// normally passes `location[directory]` on every call, so this is only a
/// fallback — and it is derived at runtime, not baked in.
fn default_directory() -> String {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_else(|| ".".to_string())
}
/// antex has no release cadence of its own — it follows whatever Ante and
/// opencode are on — so its version is the day the binary was built.
const ANTEX_VERSION: &str = env!("ANTEX_VERSION");
/// Declared in PKGBUILD (CI builds from the tag of the same name). Separate
/// from `ANTEX_VERSION` on purpose: this answers "which package", that one
/// answers "which source". A local `cargo build` moves only the latter.
const ANTEX_PKG_VERSION: &str = env!("ANTEX_PKG_VERSION");
/// Upstream opencode release the vendored client was built from.
const ANTEX_CLIENT_VERSION: &str = env!("ANTEX_CLIENT_VERSION");
/// The Ante backend's version, read once by the startup self-check. `health`
/// reports *this* as `version`: the shim stands in for Ante, so the client's
/// own version number (what it used to answer) said nothing about either end.
static ANTE_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// The URL this instance listens on, set once the port is known (`ServerInfo`
/// declares `urls`, and the client builds its display address from it).
static SERVER_URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// The port the listener actually chose; `antex pair`/`/api/experimental/pairing`
/// need it to build the reachable URL list.
static SERVER_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
/// The host the HTTP listener binds to. `ANTEX_BIND` overrides the local-only
/// default; a phone needs either this or a proxy that reaches loopback.
static BIND_HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A one-time pairing code and the token it grants.
struct PairingCode {
    token: String,
    expires_at: u64,
}

struct PairingToken {
    token: String,
    expires_at: u64,
}

/// Pairing is opt-in on loopback (set `ANTEX_PAIRING=1`) and on by default when
/// the listener is exposed, because an unauthenticated LAN listener is worse
/// than a pairing prompt. The token survives restarts in `~/.ante`.
struct PairingState {
    enabled: bool,
    token: Mutex<Option<PairingToken>>,
    codes: Mutex<HashMap<String, PairingCode>>,
}

static PAIRING: std::sync::OnceLock<PairingState> = std::sync::OnceLock::new();
static AUTH_FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const PAIRING_CODE_TTL_MS: u64 = 10 * 60 * 1000;
const PAIRING_TOKEN_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// The packaged user service's fixed port. No-argument `antex` attaches here.
const SERVICE_PORT: u16 = 42100;

fn bind_host() -> String {
    BIND_HOST
        .get()
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn bind_is_loopback() -> bool {
    matches!(
        bind_host().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

fn pairing_requested() -> bool {
    match std::env::var("ANTEX_PAIRING") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => !bind_is_loopback(),
    }
}

fn pairing() -> &'static PairingState {
    PAIRING.get_or_init(PairingState::load)
}

impl PairingState {
    fn load() -> Self {
        let enabled = pairing_requested();
        let token = if enabled {
            Some(load_or_create_pairing_token())
        } else {
            None
        };
        Self {
            enabled,
            token: Mutex::new(token),
            codes: Mutex::new(HashMap::new()),
        }
    }

    fn enabled(&self) -> bool {
        self.enabled
    }

    /// A single-use code that expires in ten minutes. The app may race several
    /// addresses with the same code; only the first redemption wins, as upstream
    /// does — a lost response means asking for a new code by restarting serve.
    fn issue_code(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let token = self.current_token()?;
        let code = random_hex(16);
        let expires_at = now_ms() as u64 + PAIRING_CODE_TTL_MS;
        self.codes.lock().ok()?.insert(
            code.clone(),
            PairingCode {
                token,
                expires_at,
            },
        );
        Some(code)
    }

    fn redeem(&self, code: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let entry = self.codes.lock().ok()?.remove(code)?;
        (entry.expires_at > now_ms() as u64).then_some(entry.token)
    }

    /// The persisted token, rotated when it is close to expiry.
    fn current_token(&self) -> Option<String> {
        let mut slot = self.token.lock().ok()?;
        let now = now_ms() as u64;
        let expires_soon = slot
            .as_ref()
            .map_or(true, |token| token.expires_at <= now + 24 * 60 * 60 * 1000);
        if expires_soon {
            let token = new_pairing_token();
            write_pairing_token(&token);
            *slot = Some(token);
        }
        slot.as_ref().map(|token| token.token.clone())
    }

    fn accepts(&self, candidate: &str) -> bool {
        if let Ok(static_token) = std::env::var("ANTEX_TOKEN") {
            let static_token = static_token.trim();
            if !static_token.is_empty() && constant_time_eq(static_token, candidate) {
                return true;
            }
        }
        if !self.enabled {
            return false;
        }
        let now = now_ms() as u64;
        self.token
            .lock()
            .ok()
            .and_then(|slot| {
                slot.as_ref().map(|token| {
                    token.expires_at > now && constant_time_eq(&token.token, candidate)
                })
            })
            .unwrap_or(false)
    }
}

fn new_pairing_token() -> PairingToken {
    PairingToken {
        token: random_hex(32),
        expires_at: now_ms() as u64 + pairing_token_ttl_ms(),
    }
}

fn pairing_token_ttl_ms() -> u64 {
    std::env::var("ANTEX_PAIRING_TOKEN_DAYS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|days| *days > 0)
        .map(|days| days * 24 * 60 * 60 * 1000)
        .unwrap_or(PAIRING_TOKEN_TTL_MS)
}

fn pairing_file() -> std::path::PathBuf {
    ante_home().join(".antex-pairing.json")
}

fn load_or_create_pairing_token() -> PairingToken {
    if let Ok(raw) = std::fs::read_to_string(pairing_file())
        && let Ok(value) = serde_json::from_str::<Value>(&raw)
        && let Some(token) = value.get("token").and_then(Value::as_str)
        && let Some(expires_at) = value.get("expires_at").and_then(Value::as_u64)
        && expires_at > now_ms() as u64 + 24 * 60 * 60 * 1000
    {
        return PairingToken {
            token: token.to_string(),
            expires_at,
        };
    }
    let token = new_pairing_token();
    write_pairing_token(&token);
    token
}

fn write_pairing_token(token: &PairingToken) {
    let path = pairing_file();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = json!({ "token": token.token, "expires_at": token.expires_at }).to_string();
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = file.write_all(body.as_bytes());
        }
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::write(&path, body);
    }
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    if getrandom::fill(&mut buffer).is_err() {
        // The OS source is unavailable: a time/pid/counter hash keeps pairing
        // working instead of taking the process down. This is a fallback, not
        // the normal path.
        use sha2::Digest as _;
        let counter = AUTH_FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let seed = format!("{}-{}-{counter}", now_ms(), std::process::id());
        let digest = sha2::Sha256::digest(seed.as_bytes());
        for (index, byte) in buffer.iter_mut().enumerate() {
            *byte = digest[index % digest.len()];
        }
    }
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

fn auth_required() -> bool {
    std::env::var("ANTEX_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
        .is_some()
        || pairing().enabled()
}

/// The password half of `Authorization: Basic`, or a bearer token.
fn header_token(headers: &HeaderMap) -> Option<String> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim();
    let (scheme, credential) = value.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        return Some(credential.trim().to_string());
    }
    if scheme.eq_ignore_ascii_case("basic") {
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(credential.trim())
            .ok()?;
        let text = String::from_utf8(decoded).ok()?;
        return text
            .split_once(':')
            .map(|(_, password)| password.to_string());
    }
    None
}

/// A request that reached a loopback listener through a local proxy (Cloudflare
/// Tunnel, Tailscale Serve, nginx). The TCP peer is then 127.0.0.1 even though
/// the caller is remote, so loopback must not be an authentication exemption
/// unless the operator explicitly trusts that proxy.
fn proxied_request(headers: &HeaderMap) -> bool {
    ["x-forwarded-for", "forwarded", "x-real-ip", "cf-connecting-ip"]
        .iter()
        .any(|name| headers.contains_key(*name))
}

fn trust_proxy() -> bool {
    std::env::var("ANTEX_TRUST_PROXY")
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
}

/// Whether a loopback peer is exempt from auth. A direct local client is; a
/// loopback peer carrying proxy headers is only exempt when the operator marked
/// that proxy as the boundary.
fn loopback_allowed(loopback: bool, proxied: bool, trust_proxy: bool) -> bool {
    loopback && (!proxied || trust_proxy)
}

/// A persistent-PTY WebSocket URL that carries its single-use ticket. The
/// handshake has no Basic/Bearer header, so the outer auth must let it reach the
/// handler; the handler is the one that consumes and validates the ticket.
fn pty_connect_ticket_uri(uri: &axum::http::Uri) -> bool {
    uri.path().starts_with("/api/experimental/persistent-pty/")
        && uri.path().ends_with("/connect")
        && uri.query().is_some_and(|query| {
            query
                .split('&')
                .any(|pair| pair.strip_prefix("ticket=").is_some_and(|value| !value.is_empty()))
        })
}

/// Remote callers need a token when pairing or `ANTEX_TOKEN` is on. A direct
/// loopback caller is exempt so the TUI keeps working without it. A loopback
/// peer that arrived through a proxy is not: its real caller is remote.
async fn require_auth(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if let Some(origin) = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        && !origin_allowed(origin)
    {
        return (StatusCode::FORBIDDEN, "origin not allowed\n").into_response();
    }
    if req.uri().path().starts_with("/auth/connect/") {
        return next.run(req).await;
    }
    if pty_connect_ticket_uri(req.uri()) {
        return next.run(req).await;
    }
    let loopback = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip().is_loopback())
        .unwrap_or(true);
    let proxied = proxied_request(req.headers());
    if loopback_allowed(loopback, proxied, trust_proxy()) {
        return next.run(req).await;
    }
    if !auth_required() {
        if loopback && proxied {
            return (
                StatusCode::FORBIDDEN,
                "a proxied loopback request requires ANTEX_TRUST_PROXY=1 or a token\n",
            )
                .into_response();
        }
        return next.run(req).await;
    }
    match header_token(req.headers()) {
        Some(token) if pairing().accepts(&token) => next.run(req).await,
        _ => (StatusCode::UNAUTHORIZED, "authentication required\n").into_response(),
    }
}

/// `GET /auth/connect/{code}` — the pairing route the Android client redeems.
///
/// The response is intentionally *not* wrapped in `{data:…}`: the upstream
/// client decodes `{token, device:{name}}` at the top level.
async fn auth_connect(Path(code): Path<String>) -> Response {
    let pairing = pairing();
    if !pairing.enabled() {
        return unsupported_route("Pairing is not enabled on this antex instance.");
    }
    match pairing.redeem(&code) {
        Some(token) => Json(json!({
            "token": token,
            "device": { "name": hostname() },
        }))
        .into_response(),
        None => (
            StatusCode::UNAUTHORIZED,
            "pairing code is invalid or expired\n",
        )
            .into_response(),
    }
}

/// `GET /api/experimental/pairing` — an internal, loopback-only endpoint for
/// `antex pair`. It asks the running daemon for a fresh code instead of making
/// the user restart the service to read the startup banner.
async fn pairing_code(req: axum::extract::Request) -> Response {
    let loopback = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip().is_loopback())
        .unwrap_or(true);
    if !loopback {
        return unsupported_route("Pairing codes are only issued to loopback clients.");
    }
    let pairing = pairing();
    if !pairing.enabled() {
        return unsupported_route("Pairing is not enabled on this antex instance.");
    }
    let Some(code) = pairing.issue_code() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Could not issue a pairing code.\n")
            .into_response();
    };
    let port = SERVER_PORT.get().copied().unwrap_or(41999);
    Json(json!({ "code": code, "urls": pairing_origins(port) })).into_response()
}

/// `POST /api/pair` — the upstream route behind the TUI's `/pair` and the
/// `opencode pair` CLI. The caller builds links from `GET /api/info.urls`.
async fn official_pair_code() -> Response {
    let pairing = pairing();
    if !pairing.enabled() {
        return unsupported_route("Pairing is not enabled on this antex instance.");
    }
    let Some(code) = pairing.issue_code() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Could not issue a pairing code.\n")
            .into_response();
    };
    Json(json!({
        "code": code,
        "expires_in": PAIRING_CODE_TTL_MS / 1000,
    }))
    .into_response()
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            let output = std::process::Command::new("hostname").output().ok()?;
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!name.is_empty()).then_some(name)
        })
        .unwrap_or_else(|| "antex".to_string())
}

fn origin_for_host(host: &str, port: u16) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

fn is_usable_lan_ipv4(address: std::net::Ipv4Addr) -> bool {
    !address.is_loopback()
        && !address.is_link_local()
        && !address.is_unspecified()
        && !(address.octets()[0] == 198 && matches!(address.octets()[1], 18 | 19))
}

/// IPv4 addresses a phone could plausibly dial. The default route is not enough:
/// a TUN proxy often owns it (`198.18.0.0/15` here), while the real LAN and the
/// overlay networks sit on other interfaces. Returns private/RFC1918 and CGNAT
/// (Tailscale/ZeroTier) addresses first, deduplicated.
fn lan_ips() -> Vec<std::net::Ipv4Addr> {
    let mut addresses: Vec<std::net::Ipv4Addr> = Vec::new();
    if let Ok(output) = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show"])
        .output()
        && output.status.success()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut fields = line.split_whitespace();
            while let Some(field) = fields.next() {
                if field != "inet" {
                    continue;
                }
                if let Some(raw) = fields.next()
                    && let Some(address) = raw.split('/').next()
                    && let Ok(address) = address.parse::<std::net::Ipv4Addr>()
                    && is_usable_lan_ipv4(address)
                {
                    addresses.push(address);
                }
            }
        }
    }
    if addresses.is_empty()
        && let Ok(output) = std::process::Command::new("ifconfig").output()
        && output.status.success()
    {
        // macOS/BSD: `inet 192.168.1.5 netmask …`.
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.first() == Some(&"inet")
                && let Some(raw) = fields.get(1)
                && let Ok(address) = raw.parse::<std::net::Ipv4Addr>()
                && is_usable_lan_ipv4(address)
            {
                addresses.push(address);
            }
        }
    }
    if addresses.is_empty()
        && let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0")
        && socket.connect("8.8.8.8:80").is_ok()
        && let Ok(local) = socket.local_addr()
        && let std::net::IpAddr::V4(address) = local.ip()
        && is_usable_lan_ipv4(address)
    {
        addresses.push(address);
    }
    fn rank(address: &std::net::Ipv4Addr) -> u8 {
        let [first, second, ..] = address.octets();
        match (first, second) {
            (192, 168) => 0,
            (10, _) => 1,
            (172, 16..=31) => 2,
            (100, 64..=127) => 3,
            _ => 4,
        }
    }
    addresses.sort_by_key(|address| (rank(address), address.octets()));
    addresses.dedup();
    addresses
}

fn pairing_origins(port: u16) -> Vec<String> {
    let mut origins = Vec::new();
    if let Ok(advertised) = std::env::var("ANTEX_ADVERTISE_URL") {
        for origin in advertised.split(',') {
            let origin = origin.trim().trim_end_matches('/');
            if !origin.is_empty() {
                origins.push(origin.to_string());
            }
        }
    }
    let host = bind_host();
    match host.as_str() {
        "127.0.0.1" | "localhost" | "::1" | "[::1]" => {}
        "0.0.0.0" | "::" | "[::]" | "*" => {
            for address in lan_ips() {
                origins.push(origin_for_host(&address.to_string(), port));
            }
            origins.push(origin_for_host("127.0.0.1", port));
        }
        _ => origins.push(origin_for_host(&host, port)),
    }
    origins.sort();
    origins.dedup();
    if origins.is_empty() {
        origins.push(origin_for_host("127.0.0.1", port));
    }
    origins
}

fn request_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(axum::http::header::HOST))?
        .to_str()
        .ok()?
        .trim();
    if host.is_empty() {
        return None;
    }
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|scheme| !scheme.is_empty())
        .unwrap_or("http");
    Some(format!("{scheme}://{host}"))
}

/// Every origin this request could be reached at: the one it used (which lets a
/// phone learn the LAN/tailnet address it just dialed), an explicit advertised
/// URL, and the local fallback. Deduplicated in that order.
fn advertised_urls(headers: &HeaderMap) -> Vec<String> {
    let mut urls = Vec::new();
    if let Ok(advertised) = std::env::var("ANTEX_ADVERTISE_URL") {
        for url in advertised.split(',') {
            let url = url.trim().trim_end_matches('/');
            if !url.is_empty() {
                urls.push(url.to_string());
            }
        }
    }
    if let Some(origin) = request_origin(headers) {
        urls.push(origin);
    }
    if let Some(url) = SERVER_URL.get() {
        urls.push(url.clone());
    }
    let mut seen = std::collections::HashSet::new();
    urls.retain(|url| seen.insert(url.clone()));
    urls
}

/// The host part of an `Origin`/URL, without scheme, userinfo or port.
fn origin_host(origin: &str) -> Option<&str> {
    let rest = origin.split("://").nth(1).unwrap_or(origin);
    let authority = rest.split('/').next()?;
    let host = authority.rsplit('@').next()?;
    if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next()
    } else {
        host.split(':').next()
    }
}

fn origin_is_loopback(origin: &str) -> bool {
    origin_host(origin).is_some_and(|host| {
        host == "localhost"
            || host == "::1"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    })
}

/// Browser requests carry an `Origin`. A page on a public site must not be
/// able to drive a loopback-bound shim (DNS rebinding / CSRF), so only loopback,
/// private-network, the machine's own hostname, and explicitly allowed origins
/// pass. Non-browser clients (TUI, phone, curl) send no Origin and are
/// unaffected.
fn origin_allowed(origin: &str) -> bool {
    if origin_is_loopback(origin) {
        return true;
    }
    let Some(host) = origin_host(origin) else {
        return false;
    };
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        match address {
            std::net::IpAddr::V4(v4) => {
                if v4.is_private() || v4.is_link_local() {
                    return true;
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_unique_local() {
                    return true;
                }
            }
        }
    }
    if host.eq_ignore_ascii_case(&hostname()) {
        return true;
    }
    std::env::var("ANTEX_ALLOWED_ORIGINS").is_ok_and(|allowed| {
        allowed.split(',').any(|entry| {
            let entry = entry.trim();
            !entry.is_empty()
                && (entry == origin
                    || origin_host(entry).is_some_and(|allowed| allowed.eq_ignore_ascii_case(host)))
        })
    })
}

/// The official pairing payload: a JSON object so a scanner can carry several
/// reachable origins at once. Loopback addresses are omitted when there is a
/// real one; a phone could never use them.
fn pairing_qr_payload(code: &str, origins: &[String]) -> String {
    let remote: Vec<&String> = origins
        .iter()
        .filter(|origin| !origin_is_loopback(origin))
        .collect();
    let urls = if remote.is_empty() {
        origins.iter().collect::<Vec<_>>()
    } else {
        remote
    };
    json!({ "code": code, "urls": urls }).to_string()
}

/// A terminal QR with light modules drawn as blocks (the convention opencode
/// uses, so it reads correctly on a dark terminal).
fn render_pairing_qr(payload: &str) -> Option<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::new(payload.as_bytes()).ok()?;
    Some(
        code.render::<Dense1x2>()
            .quiet_zone(true)
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .build(),
    )
}

fn print_pairing(code: &str, origins: &[String]) {
    println!("手机配对（10 分钟内有效）：");
    for origin in origins {
        println!("  {origin}/auth/connect/{code}");
    }
    let payload = pairing_qr_payload(code, origins);
    if let Some(qr) = render_pairing_qr(&payload) {
        println!("扫码配对（手机对准终端）：");
        println!("{qr}");
    }
    println!("在 App 里粘贴链接或扫上面的码；令牌会保存在 ~/.ante/.antex-pairing.json。");
}
/// The pair to fall back on when Ante's own `settings.json` records no
/// provider/model yet, so the composer still shows something. It has to name an
/// entry in *your* catalog (provider-scoped), or the first turn comes back as an
/// HTTP 400 from the provider — so it is a placeholder here, and meant to be
/// pointed at your own pair with `ANTEX_PROVIDER` / `ANTEX_MODEL`.
const MODEL: &str = "example/example-model";
const PROVIDER: &str = "example";

/// `ANTEX_PROVIDER` / `ANTEX_MODEL` when set, else the placeholder above.
fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn ante_home() -> std::path::PathBuf {
    std::env::var_os("ANTE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default()
                .join(".ante")
        })
}

/// Per-user, non-session state: the message ledger and the push registry live
/// here. `ANTEX_STATE_DIR` keeps tests and portable installs off the real one.
fn state_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("ANTEX_STATE_DIR") {
        return std::path::PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return std::path::PathBuf::from(dir).join("antex");
    }
    std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".local/state/antex"))
        .unwrap_or_else(|| std::env::temp_dir().join("antex"))
}

/// Prompts the client submitted but Ante has not read yet. They used to live
/// only in memory, so a service restart silently dropped a queued message while
/// the client kept drawing it as pending. The file is private user data.
fn pending_file() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    if let Ok(path) = std::env::var("ANTEX_PENDING_LEDGER") {
        if path == "off" {
            return None;
        }
        if !path.is_empty() {
            return Some(std::path::PathBuf::from(path));
        }
    }
    Some(state_dir().join("pending.json"))
}

fn load_pending(path: Option<&std::path::Path>) -> HashMap<String, Vec<Value>> {
    let Some(path) = path else {
        return HashMap::new();
    };
    let Ok(bytes) = std::fs::read(path) else {
        return HashMap::new();
    };
    let parsed: HashMap<String, Vec<Value>> = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(err) => {
            let bad = path.with_extension(format!("json.bad.{}", now_ms()));
            let _ = std::fs::rename(path, &bad);
            log_line(&format!(
                "pending: {} 解析失败（{err}），已移到 {}",
                path.display(),
                bad.display()
            ));
            return HashMap::new();
        }
    };
    // Any turn that was live at the previous shutdown is gone with the old
    // process. A `sent` entry means Ante had already echoed it back and owns it
    // in the resumed transcript; re-queueing it would run the prompt twice.
    // Queued/steer entries were never accepted, so they come back as queued work.
    parsed
        .into_iter()
        .filter_map(|(session, mut queue)| {
            queue.retain(|item| {
                item["delivery"] != "sent"
                    && item.get("id").and_then(Value::as_str).is_some()
                    && item
                        .get("payload")
                        .and_then(|payload| payload.get("text"))
                        .and_then(Value::as_str)
                        .is_some()
            });
            for item in &mut queue {
                item["delivery"] = json!("queue");
            }
            (!queue.is_empty()).then_some((session, queue))
        })
        .collect()
}

fn write_pending(
    path: &std::path::Path,
    queues: &HashMap<String, Vec<Value>>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(queues)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!("json.tmp.{}.{stamp}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Ante's catalog is the source of truth for what can actually be run, so the
/// picker is fed from it: every provider Ante can *reach* (see
/// [`integrations::connected_providers`]) shows up, instead of the one the shim
/// used to hard-code. The user's own `catalog.json` is only part of that list —
/// the built-ins, and anything `/connect` signs into, live in the merge.
fn settings() -> Value {
    std::fs::read_to_string(ante_home().join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}))
}

/// Serializes the read-modify-write below. Two sessions switching at once must
/// not both read the old file and then write, or one switch is lost.
static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// What a pick says about the level.
///
/// The three are not interchangeable. `/variants` → `Default` is the user
/// clearing their override, but a session create that carries no level only
/// means the client named none — reading that as a clear would wipe the level
/// they saved every time the app starts.
#[derive(Clone, Copy, Debug)]
enum EffortChoice<'a> {
    Keep,
    Clear,
    Set(&'a str),
}

/// Record the user's pick in Ante's own `settings.json`.
///
/// Ante persists this pair from its own TUI; nothing on the protocol side does,
/// so a pick made here lived only in the running session and a restart snapped
/// back to whatever the file still said — which reads as "the switch didn't
/// take". Four keys describe the choice, and only those are touched:
/// `provider`, `model`, the provider's entry in `provider_model` (the model last
/// used on it), and the model's entry in `model_effort`. Everything else in the
/// file belongs to somebody else and is written back as it came.
fn persist_choice(
    provider: &str,
    model: &str,
    effort: EffortChoice<'_>,
) -> std::io::Result<()> {
    let _guard = SETTINGS_WRITE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = ante_home().join("settings.json");
    // A file that does not parse is somebody's half-finished edit: refuse to
    // rewrite it rather than drop their keys on the floor. A missing one is just
    // a fresh install, and starts empty.
    let mut document = match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str::<Value>(&raw).map_err(std::io::Error::other)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err),
    };
    if !document.is_object() {
        return Err(std::io::Error::other("settings.json is not an object"));
    }
    let before = document.clone();
    record_choice(&mut document, provider, model, effort);
    // The client re-commits its model on every prompt; a repeat that lands here
    // is the same choice again and must not rewrite the file (or move its mtime).
    if document == before {
        return Ok(());
    }
    let mut body = serde_json::to_string_pretty(&document).map_err(std::io::Error::other)?;
    body.push('\n');
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, body)?;
    // Keep the mode the file had: a 0600 settings file must not come back 0644.
    if let Ok(metadata) = std::fs::metadata(&path) {
        let _ = std::fs::set_permissions(&temp, metadata.permissions());
    }
    std::fs::rename(&temp, &path)
}

/// The keys `persist_choice` owns, applied to a settings document: the pair
/// Ante is configured on, the model remembered for that provider, and this
/// model's effort override. `Keep` leaves the override alone; `Clear` drops it
/// so the catalog default applies again; `Set` names one. Every other key is
/// left untouched.
fn record_choice(document: &mut Value, provider: &str, model: &str, effort: EffortChoice<'_>) {
    let Some(settings) = document.as_object_mut() else {
        return;
    };
    settings.insert("provider".to_string(), json!(provider));
    settings.insert("model".to_string(), json!(model));
    if let Some(per_provider) =
        settings.entry("provider_model").or_insert_with(|| json!({})).as_object_mut()
    {
        per_provider.insert(provider.to_string(), json!(model));
    }
    if matches!(effort, EffortChoice::Keep) {
        return;
    }
    if let Some(per_model) =
        settings.entry("model_effort").or_insert_with(|| json!({})).as_object_mut()
    {
        match effort {
            EffortChoice::Set(level) => {
                per_model.insert(model.to_string(), json!(level));
            }
            EffortChoice::Clear => {
                per_model.remove(model);
            }
            EffortChoice::Keep => {}
        }
    }
}

/// The pair Ante itself is configured on: `provider` plus that provider's entry
/// in `provider_model`. The picker is ordered to lead with it, so the client's
/// default matches what Ante will actually run.
fn active_model() -> (String, String) {
    let settings = settings();
    let provider = settings
        .get("provider")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| env_or("ANTEX_PROVIDER", PROVIDER));
    let model = settings
        .get("provider_model")
        .and_then(|v| v.get(&provider))
        .and_then(|v| v.as_str())
        .or_else(|| settings.get("model").and_then(|v| v.as_str()))
        .map(str::to_string)
        .unwrap_or_else(|| env_or("ANTEX_MODEL", MODEL));
    (provider, model)
}

/// The directory a session was started in, as Ante recorded it in `meta.json`.
///
/// Only an archive that already has a summary can answer; a killed one has no
/// record of it at all (its log opens at the prompt), so the caller supplies the
/// fallback.
fn session_directory(id: &str) -> Option<String> {
    let archive = archive_for_id(id).unwrap_or_else(|| id.to_string());
    session_meta(&archive)?
        .get("dir")
        .and_then(|v| v.as_str())
        .filter(|dir| !dir.is_empty())
        .map(str::to_string)
}

/// Ante's effort ladder, ascending — the wire tokens of
/// `ante_protocol_shape`'s `Effort`, which are also the names the client shows.
///
/// opencode's `/variants` dialog (aliases `/thinking`, `/effort`) is an effort
/// picker: it lists the `variants` array of `GET /api/model` and hands the
/// chosen id back as `model.variant` on `POST /api/session/{id}/model`. Those
/// ids have to be Ante's own level names, or nothing downstream can resolve
/// them.
const EFFORT_LADDER: [&str; 6] = ["min", "low", "medium", "high", "xhigh", "max"];

/// The ladder to advertise for one catalog model entry.
///
/// A declared `supported_efforts` wins. Absent means Ante falls back to the
/// provider's built-in model profile — a ladder this shim cannot read, so the
/// full sweep is offered and Ante rounds a request it cannot honour down to
/// the nearest level it can. An empty list is a model that takes no effort
/// setting at all, and advertises nothing.
fn model_ladder(model: &Value) -> Vec<Value> {
    match model.get("supported_efforts").and_then(Value::as_array) {
        Some(declared) => declared
            .iter()
            .filter_map(Value::as_str)
            .filter(|level| EFFORT_LADDER.contains(level))
            .map(|level| json!({ "id": level }))
            .collect(),
        None => EFFORT_LADDER.iter().map(|level| json!({ "id": level })).collect(),
    }
}

/// The effort a client variant names.
///
/// `None` for an absent variant, the client's `default` entry, or a name Ante
/// does not know: all three mean "leave it to the catalog default" rather than
/// failing the switch. The client drops a variant its own model info does not
/// list, so an unknown name only reaches here from a hand-edited preference.
fn effort_for_variant(variant: Option<&str>) -> Option<ante_sdk::protocol::Effort> {
    let name = variant?.trim();
    if name.is_empty() || name == "default" {
        return None;
    }
    EFFORT_LADDER.iter().find(|level| **level == name).and_then(|level| level.parse().ok())
}

/// The variant a client model payload carries (`{"variant": "high"}`).
fn variant_of(model: &Value) -> Option<String> {
    model
        .get("variant")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|variant| effort_for_variant(Some(variant)).is_some())
}

fn model_capabilities(model: &Value) -> Value {
    let vision = model
        .get("support_vision")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "tools": true,
        "input": if vision { json!(["text", "image"]) } else { json!(["text"]) },
        "output": ["text"],
    })
}

async fn catalog_models() -> Vec<Value> {
    let (active_provider, active_model) = active_model();
    let mut providers: Vec<(String, Value)> = integrations::connected_providers()
        .await
        .into_iter()
        .filter_map(|spec| Some((spec.get("id")?.as_str()?.to_string(), spec)))
        .collect();
    // Active provider's models lead, and the active model leads among them.
    providers.sort_by_key(|(id, _)| if id == &active_provider { 0 } else { 1 });
    let mut out = Vec::new();
    for (provider, spec) in providers {
        let Some(models) = spec.get("preferred_models").and_then(|v| v.as_array()) else {
            continue;
        };
        for model in models {
            let Some(id) = model.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let name = model.get("description").and_then(|v| v.as_str()).unwrap_or(id);
            let context = model.get("context_limit").and_then(|v| v.as_u64()).unwrap_or(0);
            let limit = if context > 0 { json!({ "context": context }) } else { json!({}) };
            out.push(json!({
                "id": id,
                "modelID": id,
                "providerID": provider,
                "preferred": provider == active_provider && id == active_model,
                "name": name,
                "capabilities": model_capabilities(model),
                "variants": model_ladder(model),
                "time": { "created": now_ms() },
                "cost": [],
                "status": "active",
                "enabled": true,
                "limit": limit,
            }));
        }
    }
    // Stable, deterministic order for the picker; the active model first.
    out.sort_by_key(|model| {
        let is_active = model.get("preferred").and_then(|v| v.as_bool()).unwrap_or(false);
        let id = model.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        (if is_active { 0 } else { 1 }, id)
    });
    out
}

async fn catalog_providers() -> Vec<Value> {
    let (active_provider, _) = active_model();
    let mut providers: Vec<(String, Value)> = integrations::connected_providers()
        .await
        .into_iter()
        .filter_map(|spec| Some((spec.get("id")?.as_str()?.to_string(), spec)))
        .collect();
    providers.sort_by_key(|(id, _)| if id == &active_provider { 0 } else { 1 });
    providers
        .into_iter()
        .map(|(id, spec)| {
            let name = spec
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();
            json!({ "id": id, "name": name, "activation": "auto", "package": id })
        })
        .collect()
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn location() -> Value {
    location_for(&default_directory())
}

fn location_for(directory: &str) -> Value {
    json!({
        "directory": directory,
        "project": { "id": "prj_shim", "directory": directory, "canonical": directory },
    })
}

/// Every read that is scoped to a place answers in this envelope.
fn envelope(data: Value) -> Json<Value> {
    Json(json!({ "location": location(), "data": data }))
}

/// The directory the client asked about, or the shim's own fallback.
///
/// The client caches agent/model/skill catalogs per location and, for resources
/// without an alias, only reads the key the response names. Answering with
/// `$HOME` for a session opened in a project directory leaves that location
/// without an agent, and the composer then refuses every normal prompt.
fn requested_directory(params: &HashMap<String, String>) -> String {
    params
        .get("location[directory]")
        .or_else(|| params.get("directory"))
        .filter(|directory| !directory.is_empty())
        .cloned()
        .unwrap_or_else(default_directory)
}

/// The location-scoped envelope: echo the directory the request named.
fn envelope_at(directory: &str, data: Value) -> Json<Value> {
    Json(json!({ "location": location_for(directory), "data": data }))
}

fn uid(prefix: &str) -> String {
    // Monotonic enough for a session/message id; the client only needs stability.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}_{:016x}{:04x}", now_ms(), n)
}

/// What the agent is doing in one session, as the shim knows it. This is the
/// authoritative state a reconnecting client reads; the SSE execution events are
/// only the live notification of the same transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutionPhase {
    Idle,
    Running,
    WaitingApproval,
    WaitingInput,
    Retrying,
    Completed,
    Failed,
    Interrupted,
}

impl ExecutionPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::WaitingInput => "waiting_input",
            Self::Retrying => "retrying",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }

    /// A session the Home drawer should draw as active. Completed and failed
    /// turns are not active; waiting for the user still is.
    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Running | Self::WaitingApproval | Self::WaitingInput | Self::Retrying
        )
    }
}

/// The event schema only accepts four interruption reasons. Ante reports
/// free-form text (`"turn cancelled"` today), so normalize it while keeping the
/// original in the status detail. `superseded` is the one value clients use to
/// decide the session did *not* end.
fn interrupted_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("superseded") => "superseded",
        Some("shutdown") => "shutdown",
        Some("inactivity") => "inactivity",
        _ => "user",
    }
}

/// Ante reports a provider retry as a generic notice, not as a turn event. The
/// stable error kinds are the best signal; the headline is a fallback for
/// notices that carry none.
fn looks_like_retry(notice: &ante_sdk::protocol::Notice) -> bool {
    let kind = notice.kind.as_deref().unwrap_or("").to_ascii_lowercase();
    let headline = notice.headline.to_ascii_lowercase();
    matches!(
        kind.as_str(),
        "rate_limited"
            | "overloaded"
            | "server_error"
            | "transport"
            | "unexpected_eof"
            | "malformed_response"
    ) || headline.contains("retrying")
        || headline.contains("rate limit")
        || notice
            .details
            .iter()
            .any(|detail| detail.to_ascii_lowercase().contains("retry"))
}

#[derive(Clone, Debug)]
struct ExecutionStatus {
    phase: ExecutionPhase,
    turn: Option<String>,
    detail: Option<String>,
    updated: i64,
}

/// The Ante side of the shim: one connection, driven from two places — the
/// event pump reads it, request handlers write to it.
#[derive(Clone)]
struct Ante {
    /// Present once connected; ops reach Ante through it.
    ops: Arc<tokio::sync::Mutex<Option<OpSender>>>,
    /// The session the live connection is driving, as the *client* names it.
    /// Ante drives exactly one session per connection, so a prompt for any
    /// other id has to switch it over first.
    live: Arc<Mutex<Option<String>>>,
    /// Serializes "decide to switch → attach → send the op" on one connection.
    /// Without it two prompts for a non-live session can both pass the
    /// `live_id` check, arm the replay guard twice, and swallow the first turn.
    attach_gate: Arc<tokio::sync::Mutex<()>>,
    /// While a resume is in flight: the op id of the `UserInput` that will
    /// start the turn we are actually waiting for, which prompt that op carries,
    /// and when the guard was armed. Everything the pump sees until then is the
    /// replay. See [`Ante::dropping`].
    replay_turn: Arc<Mutex<Option<ReplayArm>>>,
    /// `turn id → the client's message id` for prompts this process handed over,
    /// per session, in the order they were sent.
    ///
    /// `Op::RewindSession` names its boundary with a *turn id* — the id of the op
    /// that submitted that input, which is what `Evt::TurnStart` reports.
    /// opencode's revert names it with a *message id*, and the two share no
    /// structure, so the id the client sends has to be translated here. Order
    /// matters: a successful rewind truncates this list at the boundary, the way
    /// Ante drops the turn from the conversation. Ante 0.3.5 keeps the old log
    /// lines and appends `SessionRewound`, so the replay applies it too.
    turns: Arc<Mutex<HashMap<String, Vec<(String, String)>>>>,
    /// `op id → the client's message id` for prompts just handed to Ante, waiting
    /// to be claimed by the `TurnStart` that op starts. That event's id *is* the
    /// turn id, so this is the join between "the prompt the client knows" and
    /// "the turn Ante names" — see [`Ante::turns`].
    turning: Arc<Mutex<HashMap<String, String>>>,
    /// A staged revert, by session: `(the client's message id, that turn's id)`.
    /// The client stages on `/undo` and commits on the *next* submit, so the pair
    /// survives in between.
    revert: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Who is waiting for `RewindSession`'s answer. `SessionRewound` closes it as
    /// `Ok`, an `Evt::Error` as `Err`; a dropped sender leaves the caller's
    /// timeout to report it.
    rewind_wait: Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<(), String>>>>>,
    /// Who is waiting for `ForkSession`'s new session id. `SessionForked`
    /// closes it; `Evt::Error` reports the refusal.
    fork_wait: Arc<Mutex<Option<tokio::sync::oneshot::Sender<Result<String, String>>>>>,
    /// `!command` runs in flight, by the op id Ante will answer with.
    ///
    /// `Op::ShellInput` is answered once, with `Evt::ShellOutput` carrying the
    /// command, its merged output and the exit code — and that event's `parent`
    /// is the op id, which is the only thing tying an answer to its request.
    /// The client's `POST …/shell` stays open until then, so this is where the
    /// stored answer is parked for a later read.
    shells: Arc<Mutex<HashMap<String, Value>>>,
    /// Shells awaiting their `ShellOutput`, by op id: what the answer has to be
    /// published under (`sessionID`, `shellID`, `started`). Removed when the
    /// output lands, or when the client gives up waiting.
    shell_waits: Arc<Mutex<HashMap<String, Value>>>,
    /// Which opencode session the events belong to. One Ante session is
    /// mirrored, so this is the most recent one the TUI opened.
    active: Arc<Mutex<Option<String>>>,
    /// A pause waiting for a decision: the Ante turn and tools, keyed by the
    /// request id the TUI will reply with.
    pending: Arc<Mutex<Option<PendingApproval>>>,
    /// The agent the client last created a session with. opencode's agents are
    /// permission configs, so this decides Ante's permission mode. It remains
    /// the default for a brand-new session; the per-session record below is
    /// what a prompt actually reads, so one client cannot change another
    /// session's permission mode.
    agent: Arc<Mutex<String>>,
    /// Agent chosen per session, keyed by the client's canonical id. Shared by
    /// every runtime; `None` falls back to the configured agent.
    agents: Arc<Mutex<HashMap<String, String>>>,
    /// Provider and model the client last picked, as Ante names them.
    model: Arc<Mutex<Option<(String, String)>>>,
    /// The effort level (`min`…`max`) the client last picked for that model —
    /// what the TUI's `/variants` dialog sets. Kept next to the pair because a
    /// model switch carries both, and the session list reports them together.
    effort: Arc<Mutex<Option<String>>>,
    /// Last prompt, used as the `recent` field compaction events require.
    last_user: Arc<Mutex<String>>,
    /// A client asked for `/compact` and Ante has not answered yet. Ante's
    /// compaction events carry no reason, so this is what separates a manual
    /// compaction from one Ante started on its own.
    compact_requested: Arc<std::sync::atomic::AtomicBool>,
    /// The reason of the compaction row currently open: written when
    /// `CompactStart` lands, read back when `CompactEnd` closes it.
    compaction_reason: Arc<Mutex<Option<&'static str>>>,
    /// A turn is running. Decides between handing text to Ante as a queued input
    /// and steering it into the turn already in flight.
    busy: Arc<std::sync::atomic::AtomicBool>,
    /// The last execution phase reported for each session. Unlike `busy` (one
    /// global turn for the single Ante connection), this is what survives a
    /// client reconnect and answers `/api/session/active` and `/api/session/{id}`.
    execution: Arc<Mutex<HashMap<String, ExecutionStatus>>>,
    /// What each session is running, per session, keyed by the client's id.
    ///
    /// `model`/`effort` above are process-wide — they answer "what did the client
    /// last commit anywhere", which is what `attach_session` needs for a brand-new
    /// session. That is a different question from "what is *this* session running",
    /// and only the second one can tell a genuine switch from the re-commit the
    /// client sends with every prompt. Restored sessions never pass through
    /// `store.sessions`, so they need a record of their own.
    running: Arc<Mutex<HashMap<String, RunningModel>>>,
    /// The archive name Ante gave each session, keyed by the id the *client*
    /// used. Ante mints its own id at `StartSession` and never reports it in
    /// response, so `Evt::SessionStart` is the only place the pair shows up —
    /// without it a delete aimed at a session the client just created names no
    /// directory at all.
    archives: Arc<Mutex<HashMap<String, String>>>,
    /// The skills Ante announced for the session it is driving, in the client's
    /// `Skill.Info` shape. `/skills` answers from here rather than off the disk:
    /// the announced list is already the one Ante can actually invoke (`no_skills`,
    /// project scope and all), so the dialog cannot offer a skill the session
    /// does not have.
    skills: Arc<Mutex<Vec<Value>>>,
    /// The MCP servers Ante announced for the session it is driving, in the
    /// client's `Mcp.Server` shape. Ante pushes these in `ExtensionRefreshed`:
    /// one carry-all at session start (empty servers) and another once warm-up
    /// finishes, so the later one replaces rather than merges. `/mcps` and the
    /// sidebar card answer from here — the shim never speaks MCP itself.
    mcp: Arc<Mutex<Vec<Value>>>,
    /// Where the connection to Ante stands. See [`Link`].
    link: Arc<Mutex<Link>>,
    /// When the last "backend is gone" row went into the transcript.
    notice_at: Arc<Mutex<Option<std::time::Instant>>>,
}

/// An Ante turn paused for approval, held until the TUI answers.
struct PendingApproval {
    request_id: String,
    turn_id: Id,
    tools: Vec<ToolUse>,
    /// The assistant message the tool call belongs to; the mobile client uses
    /// this pair to find the call behind the permission card.
    message_id: String,
}

/// Where the connection to Ante stands.
///
/// Ante is a separate program, so it can go away at any point: a crash, an
/// upgrade, a `pkill`, a host that never started. The shim is the only one who
/// can see that — the client only ever talks to the shim — so it is the shim's
/// job to say so (`health`, the transcript) and to get back on its feet.
#[derive(Clone, PartialEq, Eq)]
enum Link {
    /// The first connect, or a retry after a failure.
    Connecting,
    Up,
    /// Down. `since` is when it went down (not when it was last retried), so a
    /// flapping host still reports how long the outage really has been.
    Down { reason: String, since: i64, attempt: u32 },
}

fn link_is_down(link: &Link) -> bool {
    matches!(link, Link::Down { .. })
}

impl Link {
    fn reason(&self) -> String {
        match self {
            Link::Connecting => "not connected yet".to_string(),
            Link::Up => "connected".to_string(),
            Link::Down { reason, .. } => reason.clone(),
        }
    }

    fn json(&self) -> Value {
        match self {
            Link::Connecting => json!({ "connected": false, "state": "connecting" }),
            Link::Up => json!({ "connected": true, "state": "up" }),
            Link::Down { reason, since, attempt } => json!({
                "connected": false,
                "state": "down",
                "reason": reason,
                "since": since,
                "attempt": attempt,
            }),
        }
    }
}

/// How long a connection has to last before its failure stops counting towards
/// the backoff. A host that dies the moment it starts should keep slowing down
/// instead of retrying once a second forever.
const LINK_HEALTHY: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the replay guard waits for its own turn to appear. Ante replays a
/// resumed conversation in one burst, so a longer wait means the switch never
/// took effect.
const REPLAY_GUARD: std::time::Duration = std::time::Duration::from_secs(20);

/// Floor between two "the backend is gone" rows in the transcript. A host that
/// flaps must not stack one per retry on the user's screen.
const OFFLINE_NOTICE_FLOOR: std::time::Duration = std::time::Duration::from_secs(20);

/// Backoff between reconnect attempts, capped. The first retry is quick because
/// the common case by far is a host someone restarted by hand.
fn reconnect_delay(failures: u32) -> f32 {
    match failures {
        0 | 1 => 1.0,
        2 => 2.0,
        3 => 4.0,
        4 => 8.0,
        5 => 15.0,
        _ => 30.0,
    }
}

impl Ante {
    fn new() -> Self {
        Self {
            ops: Arc::new(tokio::sync::Mutex::new(None)),
            live: Arc::new(Mutex::new(None)),
            attach_gate: Arc::new(tokio::sync::Mutex::new(())),
            replay_turn: Arc::new(Mutex::new(None)),
            turns: Arc::new(Mutex::new(HashMap::new())),
            turning: Arc::new(Mutex::new(HashMap::new())),
            revert: Arc::new(Mutex::new(HashMap::new())),
            rewind_wait: Arc::new(Mutex::new(None)),
            fork_wait: Arc::new(Mutex::new(None)),
            shells: Arc::new(Mutex::new(HashMap::new())),
            shell_waits: Arc::new(Mutex::new(HashMap::new())),
            active: Arc::new(Mutex::new(None)),
            pending: Arc::new(Mutex::new(None)),
            agent: Arc::new(Mutex::new(reported_agent().to_string())),
            agents: Arc::new(Mutex::new(HashMap::new())),
            model: Arc::new(Mutex::new(None)),
            effort: Arc::new(Mutex::new(None)),
            last_user: Arc::new(Mutex::new(String::new())),
            compact_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            compaction_reason: Arc::new(Mutex::new(None)),
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            execution: Arc::new(Mutex::new(HashMap::new())),
            running: Arc::new(Mutex::new(HashMap::new())),
            archives: Arc::new(Mutex::new(HashMap::new())),
            skills: Arc::new(Mutex::new(Vec::new())),
            mcp: Arc::new(Mutex::new(Vec::new())),
            link: Arc::new(Mutex::new(Link::Connecting)),
            notice_at: Arc::new(Mutex::new(None)),
        }
    }

    fn link(&self) -> Link {
        self.link.lock().map(|link| link.clone()).unwrap_or(Link::Connecting)
    }

    fn link_up(&self) {
        if let Ok(mut link) = self.link.lock() {
            *link = Link::Up;
        }
    }

    /// Note that the link went down. `since` is kept from the previous failure,
    /// so a connection that keeps failing reports one outage rather than a
    /// stream of new ones.
    fn link_down(&self, reason: String, attempt: u32) {
        if let Ok(mut link) = self.link.lock() {
            let since = match &*link {
                Link::Down { since, .. } => *since,
                _ => now_ms(),
            };
            *link = Link::Down { reason, since, attempt };
        }
    }

    /// Drop everything that described the connection that just died: which
    /// session it drove, the replay guard it was waiting on, the approval it was
    /// sitting on, and the turn it was running. Anything left behind would be
    /// read as if it were still true of the *new* connection.
    fn forget_link_state(&self) {
        self.set_busy(false);
        if let Ok(mut live) = self.live.lock() {
            *live = None;
        }
        if let Ok(mut replay) = self.replay_turn.lock() {
            *replay = None;
        }
        if let Ok(mut pending) = self.pending.lock() {
            *pending = None;
        }
        if let Some(wait) = self.fork_wait.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = wait.send(Err("Ante connection ended before the fork answered".to_string()));
        }
        self.compact_requested.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut reason) = self.compaction_reason.lock() {
            *reason = None;
        }
    }

    /// The reason for the compaction row Ante is opening. A client `/compact`
    /// consumes its request; anything else is Ante's own auto-compaction.
    fn begin_compaction(&self) -> &'static str {
        let manual = self
            .compact_requested
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        let reason = if manual { "manual" } else { "auto" };
        if let Ok(mut slot) = self.compaction_reason.lock() {
            *slot = Some(reason);
        }
        reason
    }

    /// Close the row opened by [`Ante::begin_compaction`]. A missing start —
    /// a replayed stream that skipped it, say — falls back to `auto`, which is
    /// the only kind Ante can start without a client asking.
    ///
    /// Clears `compact_requested` too: a `CompactEnd` can arrive for a request
    /// whose `CompactStart` was dropped, and a stale request flag would make the
    /// timeout watchdog report a compaction that already finished.
    fn end_compaction(&self) -> &'static str {
        self.compact_requested
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.compaction_reason
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .unwrap_or("auto")
    }

    /// Whether a compaction the client asked for is still in flight. Ante may
    /// never answer (no `CompactEnd`, no failed `TurnEnd`), and the watchdog
    /// uses this to decide when to give up.
    fn compaction_pending(&self) -> bool {
        self.compact_requested
            .load(std::sync::atomic::Ordering::SeqCst)
            || self
                .compaction_reason
                .lock()
                .map(|slot| slot.is_some())
                .unwrap_or(false)
    }

    /// Whether a "backend is gone" row is due, and if so take the slot. Called
    /// once per notice, so the throttle cannot be fooled by two callers racing.
    fn notice_due(&self, floor: std::time::Duration) -> bool {
        let Ok(mut last) = self.notice_at.lock() else {
            return false;
        };
        let now = std::time::Instant::now();
        if last.is_some_and(|last| now.duration_since(last) < floor) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// Ante's archive name for a session the client knows under another id, or
    /// the id itself when they agree.
    fn archive_of(&self, id: &str) -> Option<String> {
        if stored_session(id) {
            return Some(id.to_string());
        }
        self.archives.lock().ok()?.get(id).cloned().filter(|name| stored_session(name))
    }

    fn remember_archive(&self, client_id: &str, archive: String) {
        if let Ok(mut archives) = self.archives.lock() {
            archives.insert(client_id.to_string(), archive.clone());
        }
        // The turn mapping is keyed by session, and which id the client asks
        // under is not known when the turn starts (`TurnStart` precedes
        // `SessionStart`). Re-key it here, once the archive name is known, so a
        // later `/undo` finds it under either name.
        if let Ok(mut turns) = self.turns.lock()
            && let Some(list) = turns.remove(client_id)
        {
            turns.entry(archive).or_insert(list);
        }
    }

    /// Keep the skills the session announced. Ante repeats the whole list on
    /// every announcement, so this replaces rather than merges.
    fn remember_skills(&self, skills: &[SkillMetadata]) {
        if let Ok(mut slot) = self.skills.lock() {
            *slot = skills.iter().map(skill_info).collect();
        }
    }

    fn announced_skills(&self) -> Vec<Value> {
        self.skills.lock().map(|slot| slot.clone()).unwrap_or_default()
    }

    /// Keep the MCP servers the session announced. Ante sends the whole set each
    /// time — at session start (before warm-up, so empty) and again once the
    /// servers settle — so this replaces rather than merges, and the second one
    /// is what the dialogs end up showing.
    fn remember_mcp(&self, servers: &[McpServerInfo]) {
        if let Ok(mut slot) = self.mcp.lock() {
            *slot = servers.iter().map(mcp_server_info).collect();
        }
    }

    fn announced_mcp(&self) -> Vec<Value> {
        self.mcp.lock().map(|slot| slot.clone()).unwrap_or_default()
    }

    /// Keep a finished `!command` output for the client's follow-up read,
    /// evicting an old one once the history is full.
    fn remember_shell(&self, shell_id: String, payload: Value) {
        if let Ok(mut shells) = self.shells.lock() {
            if shells.len() >= SHELL_HISTORY_LIMIT
                && let Some(oldest) = shells.keys().next().cloned()
            {
                shells.remove(&oldest);
            }
            shells.insert(shell_id, payload);
        }
    }

    /// The archive [`attach_session`] may hand to `ResumeSession`: the one Ante
    /// has, and can open.
    ///
    /// Ante writes `meta.json` and `dialog.json` only at `TurnEnd`, so a session
    /// killed mid-flight leaves its directory — and its log — without them, and
    /// `ResumeSession` on such a directory answers `Failed to resume session: No
    /// such file or directory (os error 2)`. The log is intact, so the missing
    /// pair is rebuilt from it (`repair::repair`) and the conversation continues
    /// instead of restarting under a new id. Only an archive that cannot be
    /// rebuilt — no log, or no prompt in it — stays unresumable.
    fn resumable_archive_of(&self, id: &str) -> Option<String> {
        let archive = self.archive_of(id)?;
        let dir = ante_home().join("sessions").join(&archive);
        // The log never records where the session ran or on which model — a killed
        // archive opens at the prompt itself — so both come from what this session
        // is running now. The directory is the session's own, which is what Ante
        // checks before it reads anything else.
        let (provider, model) = self
            .model
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(active_model);
        let context = repair::Context {
            cwd: session_directory(id).unwrap_or_else(default_directory),
            provider,
            model,
        };
        match repair::repair(&dir, &context) {
            repair::Repair::Intact => {}
            repair::Repair::MetaOnly => {
                log_line(&format!("ante: 补写 {archive} 的 meta.json（回合没跑完就被杀）"));
            }
            repair::Repair::Rebuilt => {
                log_line(&format!("ante: 从 events.jsonl 重建 {archive} 的存档（快照与摘要都缺）"));
            }
            repair::Repair::NoLog => return None,
        }
        Some(archive)
    }

    /// Whether a turn is in flight, so `steer` can mean what Ante means by it.
    fn busy(&self) -> bool {
        self.busy.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn set_busy(&self, value: bool) {
        self.busy.store(value, std::sync::atomic::Ordering::SeqCst);
    }

    /// Record the authoritative phase for one session. The phase is updated on
    /// the same Ante events that publish the live execution events, so a client
    /// that reconnects can read the current state instead of replaying a missed
    /// `execution.succeeded`/`interrupted`.
    fn set_execution(
        &self,
        session: &str,
        phase: ExecutionPhase,
        turn: Option<String>,
        detail: Option<String>,
    ) {
        if let Ok(mut states) = self.execution.lock() {
            states.insert(
                session.to_string(),
                ExecutionStatus { phase, turn, detail, updated: now_ms() },
            );
        }
    }

    fn execution(&self, session: &str) -> ExecutionStatus {
        self.execution
            .lock()
            .ok()
            .and_then(|states| states.get(session).cloned())
            .unwrap_or(ExecutionStatus {
                phase: ExecutionPhase::Idle,
                turn: None,
                detail: None,
                updated: 0,
            })
    }

    fn execution_json(&self, session: &str) -> Value {
        let state = self.execution(session);
        json!({
            "phase": state.phase.as_str(),
            "turnID": state.turn,
            "detail": state.detail,
            "updated": state.updated,
        })
    }

    /// Sessions the Home drawer should mark as active. Deliberately not the
    /// live session: `live` only says which conversation the connection is
    /// pointed at, while a completed turn still leaves it pointing there.
    fn active_execution_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .execution
            .lock()
            .ok()
            .map(|states| {
                states
                    .iter()
                    .filter(|(_, state)| state.phase.is_active())
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    fn execution_active(&self, session: &str) -> bool {
        self.execution(session).phase.is_active()
    }

    fn clear_execution(&self, session: &str) {
        if let Ok(mut states) = self.execution.lock() {
            states.remove(session);
        }
    }

    /// The session the live connection drives, as the client names it.
    fn live_id(&self) -> Option<String> {
        self.live.lock().ok().and_then(|slot| slot.clone())
    }

    /// A clone of the current connection's op sender. The lock is released
    /// inside this call: callers that write `if let Some(ops) = … { send().await }`
    /// would otherwise hold the guard across the send, stalling the reconnect
    /// path that needs the same lock to clear a dead connection.
    async fn current_ops(&self) -> Option<OpSender> {
        self.ops.lock().await.clone()
    }

    /// Arm the replay guard for a resume: the next turn this op id starts is
    /// ours, everything before it is history coming back. The arm names the
    /// prompt that op carries — Ante echoes it just before the turn it starts,
    /// and that echo is swallowed with the replay, so the guard is where the
    /// hand-over gets acknowledged instead (see [`Ante::dropping`]).
    fn expect_turn(&self, arm: ReplayArm) {
        if let Ok(mut slot) = self.replay_turn.lock() {
            *slot = Some(arm);
        }
    }

    /// Drop the replay guard if it is the one `turn` armed. A shell request that
    /// never gets its answer (send failure or timeout) must not leave the next
    /// turn's events classified as history.
    fn clear_replay_guard(&self, turn: &str) {
        if let Ok(mut slot) = self.replay_turn.lock()
            && slot.as_ref().is_some_and(|arm| arm.turn == turn)
        {
            *slot = None;
        }
    }

    /// Note that the turn now starting was started by `inbox_id`'s prompt, so a
    /// later undo naming that message can find the turn id Ante wants.
    fn remember_turn(&self, session: &str, turn: &str, inbox_id: &str) {
        // Keyed by whatever the *client* calls this session, and the transcript
        // list is what the TUI shows: it reports Ante's archive id there. So the
        // entry goes under both names — the one the prompt was sent for, and the
        // archive's, once that is known.
        let canonical = self.archive_of(session).unwrap_or_else(|| session.to_string());
        if let Ok(mut turns) = self.turns.lock() {
            let list = turns.entry(canonical).or_default();
            if list.iter().any(|(known, _)| known == turn) {
                return;
            }
            list.push((turn.to_string(), inbox_id.to_string()));
        }
    }

    /// Remember that this op's `UserInput`/`Steer` carries that client prompt, so
    /// the `TurnStart` naming the op can be tied back to the message. A steer
    /// folds into a running turn and starts none of its own, so its entry is
    /// simply never claimed; the map is small and re-written per send.
    fn note_turning(&self, op_id: &str, inbox_id: &str) {
        if let Ok(mut turning) = self.turning.lock() {
            turning.insert(op_id.to_string(), inbox_id.to_string());
        }
    }

    /// Drop a mapping whose `op` never reached Ante, so a later id reuse cannot
    /// claim it.
    fn forget_turning(&self, op_id: &str) {
        if let Ok(mut turning) = self.turning.lock() {
            turning.remove(op_id);
        }
    }

    fn take_pending_turn(&self, turn: &str) -> Option<String> {
        self.turning.lock().ok()?.remove(turn)
    }

    /// The turn id for a client message id, if this process sent the prompt that
    /// started it. Older turns of a resumed session are not in here: Ante was
    /// handed those by an earlier process, and it refuses to rewind to them too.
    fn turn_of(&self, session: &str, inbox_id: &str) -> Option<String> {
        let canonical = self.archive_of(session).unwrap_or_else(|| session.to_string());
        let turns = self.turns.lock().ok()?;
        for key in [session, canonical.as_str()] {
            if let Some(found) = turns
                .get(key)
                .and_then(|list| list.iter().find(|(_, message)| message == inbox_id))
            {
                return Some(found.0.clone());
            }
        }
        None
    }

    /// The client message id for a turn id, under whichever name this session
    /// is known by. `remember_turn` re-keys the list from the client id to the
    /// archive id once `SessionStart` arrives, while the pump keeps addressing
    /// the session by the client id, so both spellings have to be checked.
    fn message_of_turn(&self, session: &str, turn: &str) -> Option<String> {
        let canonical = self.archive_of(session).unwrap_or_else(|| session.to_string());
        let turns = self.turns.lock().ok()?;
        for key in [session, canonical.as_str()] {
            if let Some(found) = turns
                .get(key)
                .and_then(|list| list.iter().find(|(known, _)| known == turn))
            {
                return Some(found.1.clone());
            }
        }
        None
    }

    /// Drop every turn at or after `turn`, mirroring what Ante did to its own
    /// log. The conversation continues from there, so those prompts are gone and
    /// must not be offered as undo boundaries again.
    fn forget_turns_from(&self, session: &str, turn: &str) {
        let canonical = self.archive_of(session).unwrap_or_else(|| session.to_string());
        if let Ok(mut turns) = self.turns.lock() {
            for key in [session, canonical.as_str()] {
                if let Some(list) = turns.get_mut(key)
                    && let Some(position) = list.iter().position(|(known, _)| known == turn)
                {
                    list.truncate(position);
                }
            }
        }
    }

    fn stage_revert(&self, session: &str, message: &str, turn: &str) {
        if let Ok(mut revert) = self.revert.lock() {
            revert.insert(session.to_string(), (message.to_string(), turn.to_string()));
        }
    }

    fn staged_revert(&self, session: &str) -> Option<(String, String)> {
        self.revert.lock().ok()?.get(session).cloned()
    }

    fn clear_revert(&self, session: &str) -> Option<(String, String)> {
        self.revert.lock().ok()?.remove(session)
    }

    /// Whether this event is part of a resume's replay and must not reach the
    /// client — it already has that history from `/message`. The guard lifts on
    /// the turn it was armed for; a refusal or a timeout lifts it too, and
    /// drops the session binding so the next prompt resolves again rather than
    /// talking into the wrong session.
    ///
    /// Lifting on our own turn also settles the prompt that turn was started by:
    /// Ante echoes the text back (`Evt::UserInput`) immediately *before*
    /// `TurnStart`, so the echo is always swallowed by the replay. Waiting for it
    /// was why a prompt handed over on a resume stayed un-acknowledged for the
    /// whole turn — and the turn-end sweep then announced `delivered` after the
    /// reply, which the client answers by moving that prompt to the end of the
    /// transcript: under its own answer.
    fn dropping(&self, event: &Evt, parent: Option<&str>) -> Replay {
        let Ok(mut slot) = self.replay_turn.lock() else {
            return Replay::Pass;
        };
        let Some(arm) = slot.as_ref() else {
            return Replay::Pass;
        };
        let (expected, armed, kind) = (arm.turn.clone(), arm.armed, arm.kind);
        // A shell resume is waiting for one answer, not for a turn. Its own
        // `ShellOutput` ends the replay; every other event before that is
        // history. Without this the guard stayed armed for the full timeout and
        // swallowed the next real turn.
        if kind == ReplayKind::Shell {
            if let Evt::ShellOutput { .. } = event {
                if parent == Some(expected.as_str()) {
                    *slot = None;
                    return Replay::Pass;
                }
                return Replay::Replay;
            }
            // A turn this process handed over means the replay is over too; a
            // historical `TurnStart` has no `turning` entry and is dropped.
            if let Evt::TurnStart { turn_id } = event {
                let ours = self
                    .turning
                    .lock()
                    .is_ok_and(|turning| turning.contains_key(&turn_id.to_string()));
                if ours {
                    *slot = None;
                    return Replay::Pass;
                }
                return Replay::Replay;
            }
            if matches!(event, Evt::Error(_)) || armed.elapsed() > REPLAY_GUARD {
                *slot = None;
                return Replay::Pass;
            }
            return Replay::Replay;
        }
        if matches!(event, Evt::TurnStart { turn_id } if turn_id.to_string() == expected) {
            let arm = slot.take();
            return match arm {
                Some(arm) => Replay::Ours { session: arm.session, inbox: arm.inbox },
                None => Replay::Pass,
            };
        }
        // A resume replays the conversation, shell results included: the client
        // already drew those from its own read, so a replayed one must not come
        // through again. A `!command` sent *after* the switch, though, runs while
        // this guard is still armed — and its output is the answer that request
        // is waiting on, not history. `parent` tells them apart: the one we are
        // waiting for names an op this process minted.
        if let Evt::ShellOutput { .. } = event {
            let awaited = parent.is_some_and(|parent| {
                self.shell_waits.lock().is_ok_and(|waits| waits.contains_key(parent))
            });
            return if awaited { Replay::Pass } else { Replay::Replay };
        }
        let refused = matches!(event, Evt::Error(_));
        if refused || armed.elapsed() > REPLAY_GUARD {
            *slot = None;
            if let Ok(mut live) = self.live.lock() {
                *live = None;
            }
            log_line(&format!(
                "ante: 恢复会话没生效（{}），这次重放已放行——下一条消息会重新定位会话",
                if refused { "Ante 拒绝了这个 id" } else { "等不到它自己的 turn" }
            ));
            return Replay::Unresumed;
        }
        Replay::Replay
    }
}

/// What a replay guard is waiting for: the turn a resumed prompt starts, or the
/// single answer to a resumed `!command`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ReplayKind {
    Turn,
    Shell,
}

/// A resume in flight: the op id of the `UserInput` we handed over, the prompt
/// that op carries (as the client names it), and when the guard was armed.
struct ReplayArm {
    kind: ReplayKind,
    turn: String,
    session: String,
    inbox: String,
    armed: std::time::Instant,
}

/// What [`Ante::dropping`] decided about an event that arrived while a resume
/// was in flight.
#[derive(PartialEq, Eq, Debug)]
enum Replay {
    /// No resume in flight: ordinary traffic.
    Pass,
    /// Part of the conversation Ante replayed — the client already has it, and
    /// drawing it again would double the transcript.
    Replay,
    /// The turn we were waiting for has started, so the resume took: that turn is
    /// the prompt we handed over being read, and it is owed its acknowledgement.
    Ours { session: String, inbox: String },
    /// The resume never took: Ante refused it, or its own turn never came. This
    /// is not a replay, and whatever was handed to that connection is still
    /// owed to the user.
    Unresumed,
}

/// What one session is running.
///
/// The effort level used to be a single string, which conflated two different
/// things and made the no-op guard fire on every prompt:
///
/// * `wanted` is what the client asked for — it re-sends this same value with
///   every prompt, so this is what a repeat has to be compared against.
/// * `resolved` is what Ante actually settled on. A provider that cannot honour
///   a level rounds it *down* (`max` → `xhigh`), and that rounded value is what
///   the session list, `GET /session/{id}` and the TUI's variant picker must
///   show.
///
/// Keeping them apart is what lets `max` be both "already applied, ignore the
/// re-commit" and "showing as xhigh, because that is what runs".
#[derive(Clone, PartialEq, Eq, Debug)]
struct RunningModel {
    provider: String,
    model: String,
    wanted: String,
    resolved: String,
}

/// How long the message-id ledger survives a restart. A retry happens within
/// seconds; a day is a generous ceiling and keeps the file from growing.
const LEDGER_TTL_MS: i64 = 86_400_000;
/// How many handed prompt records to keep. A transcript read only needs the
/// recent prompts to map Ante's log back to the client's message ids; without
/// a cap this grows for the life of the service.
const HANDED_LIMIT: usize = 4096;
/// How many finished `!command` outputs to keep for later shell reads. The
/// client reads one right after it finishes; older entries only waste memory.
const SHELL_HISTORY_LIMIT: usize = 256;
/// A flood of prompts must not turn the ledger into a leak.
const LEDGER_MAX_ENTRIES: usize = 4_096;

#[derive(Serialize, Deserialize)]
struct LedgerEntry {
    at: i64,
    item: Value,
}

/// Accepted-prompt receipts, persisted so the mobile client's retry of a timed
/// out POST cannot enqueue the same text again after a shim restart.
struct DeliveryLedger {
    path: Option<std::path::PathBuf>,
    entries: HashMap<String, LedgerEntry>,
}

impl DeliveryLedger {
    fn from_env() -> Self {
        if cfg!(test) {
            return Self::memory();
        }
        let path = std::env::var_os("ANTEX_MESSAGE_LEDGER")
            .map(std::path::PathBuf::from)
            .or_else(|| Some(state_dir().join("message-ledger.json")));
        match path {
            Some(path) if path.to_string_lossy() != "off" => Self::load(path),
            _ => Self::memory(),
        }
    }

    fn memory() -> Self {
        Self { path: None, entries: HashMap::new() }
    }

    fn load(path: std::path::PathBuf) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        let mut ledger = Self {
            path: Some(path.clone()),
            entries: std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default(),
        };
        ledger.prune();
        ledger
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(parent) = path.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            log_line(&format!("ledger: cannot create {}: {err}", parent.display()));
            return;
        }
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let bytes = match serde_json::to_vec_pretty(&self.entries) {
            Ok(bytes) => bytes,
            Err(err) => {
                log_line(&format!("ledger: cannot serialize: {err}"));
                return;
            }
        };
        if let Err(err) = std::fs::write(&tmp, bytes) {
            log_line(&format!("ledger: cannot write {}: {err}", tmp.display()));
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            log_line(&format!("ledger: cannot replace {}: {err}", path.display()));
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn prune(&mut self) {
        let now = now_ms();
        self.entries.retain(|_, entry| entry.at > now - LEDGER_TTL_MS);
        if self.entries.len() > LEDGER_MAX_ENTRIES {
            let mut keys: Vec<(String, i64)> =
                self.entries.iter().map(|(key, entry)| (key.clone(), entry.at)).collect();
            keys.sort_by_key(|(_, at)| *at);
            for (key, _) in keys.into_iter().take(self.entries.len() - LEDGER_MAX_ENTRIES) {
                self.entries.remove(&key);
            }
        }
    }

    fn insert(&mut self, key: String, item: Value) {
        self.entries.insert(key, LedgerEntry { at: now_ms(), item });
        self.prune();
        self.save();
    }

    fn receipt(&self, key: &str) -> Option<Value> {
        self.entries
            .get(key)
            .filter(|entry| entry.at > now_ms() - LEDGER_TTL_MS)
            .map(|entry| entry.item.clone())
    }
}

#[derive(Clone)]
struct Store {
    ante: Ante,
    sessions: Arc<Mutex<Vec<Value>>>,
    /// What the shim handed Ante, as (staged text, the client's message id,
    /// client session id). The transcript is read back from Ante's log and    /// opencode reconciles it by id, so a prompt submitted here has to come back
    /// under the id the client is already holding a row for. The session key
    /// matters once several sessions share the same prompt text.
    handed: Arc<Mutex<Vec<(String, String, String)>>>,
    /// Prompts the client queued instead of steering. opencode's inbox lives on
    /// the server, so ours does too: the shim holds them and hands each one over
    /// at the turn boundary (or right away when the user steers it). Ante cannot
    /// withdraw a queued input, so holding them here is also what makes the
    /// queue's delete/steer honest.
    pending: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    /// Where the hold queue is mirrored so a restart keeps queued prompts.
    pending_path: Option<std::path::PathBuf>,
    /// Serializes `pending.json` writes. The queue lock is separate: a slow
    /// disk must not block a prompt submission just because it wants to save.
    pending_save: Arc<Mutex<()>>,
    /// Prompts Ante has taken but the model has not read yet, by session.
    /// `Evt::UserInput` only means Ante accepted the text — the fold happens at
    /// the *next* step — so `delivered` waits for that step. The client keeps
    /// drawing the marker until then, which is the whole point: "did the model
    /// see what I just said" is the question being answered.
    acked: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// The text actually handed to Ante, per held prompt. The client's copy is
    /// what the user typed; ours carries the `@` mentions staged for pasted
    /// images, and Ante echoes *that* back — plus the folder listing it loaded
    /// for the mention — so acknowledging a prompt has to compare against this.
    sent: Arc<Mutex<HashMap<String, String>>>,
    /// Inbox ids the client has already been told are delivered. The turn-end
    /// sweep exists to clear a marker for a prompt Ante never reported — but a
    /// steered prompt is *still* held there after its step boundary, so without
    /// this the sweep would send a second `delivered` for it. That matters: the
    /// client answers `delivered` by moving the prompt to the end of the
    /// transcript, so the repeat would shove it past the reply it had just been
    /// placed in front of.
    delivered: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Accepted prompts, keyed by the client's message id. A POST that times out
    /// is retried by the mobile client with the same id; returning the stored
    /// item makes that retry idempotent instead of enqueueing the text twice.
    /// Persisted across restarts so a tunnel retry after a service restart is
    /// still answered by the receipt instead of running the prompt again.
    deliveries: Arc<Mutex<DeliveryLedger>>,
    /// Questions Ante asked and is still waiting on, keyed by the form id the
    /// client was given. A call shows up in the tool cell as "Asked N questions"
    /// — the options live in opencode's *form* prompt — so the call is mirrored
    /// into one and held here until the user picks something.
    forms: Arc<Mutex<HashMap<String, Value>>>,
    /// The directory a session was created in, keyed by the client's id. Ante
    /// fixes the cwd at `StartSession`; mobile clients choose it in the new
    /// session sheet, so the choice has to survive until the first prompt
    /// actually starts the session.
    dirs: Arc<Mutex<HashMap<String, String>>>,
    /// The session this Store drives. `None` on the service's shared store;
    /// `Some(id)` on a per-session runtime. Runtimes share the fields above but
    /// own their Ante connection and event pump.
    session: Option<String>,
    /// Per-session runtimes, keyed by the client session id. Empty on a runtime
    /// so the map cannot hold a cycle back to itself.
    runtimes: Arc<Mutex<HashMap<String, Store>>>,
    /// Client id ↔ Ante archive id aliases, shared by every runtime. A session
    /// created by the client gets its archive id only at `SessionStart`; both
    /// spellings must resolve to the same worker.
    runtime_aliases: Arc<Mutex<HashMap<String, String>>>,
    /// Sessions whose delete is in progress. A prompt or a fresh runtime must
    /// not slip in between the archive lookup and the unlink.
    deleting: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Set when `session_delete` retires a runtime; its reconnect loop exits.
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// Fires when the runtime's `spawn_ante` task has returned. Deleting a
    /// session waits on this before unlinking its directory, so Ante cannot
    /// write a final snapshot into a path that is already gone.
    exited: Arc<tokio::sync::watch::Sender<bool>>,
    /// Frames fan out to every connected `/api/event` feed.
    events: broadcast::Sender<Value>,
    /// Monotonic sequence and the ring buffer that lets a reconnecting SSE
    /// client replay what it missed. Shared by every runtime through `clone`.
    event_seq: Arc<std::sync::atomic::AtomicU64>,
    event_log: Arc<Mutex<std::collections::VecDeque<(u64, Value, bool)>>>,
    event_index: Arc<Mutex<HashMap<String, u64>>>,
    /// Serializes seq allocation, ring insertion and the live broadcast. Without
    /// it two publishers can broadcast seq 10 before seq 9; the live cursor
    /// advances to 10 and drops 9 as "already seen".
    publish_gate: Arc<Mutex<()>>,
    /// The mobile push registry. Empty in tests; loaded from `state_dir` in a
    /// real serve.
    push: Arc<push::PushState>,
    /// Last request or event this runtime handled, for idle reclamation.
    last_used: Arc<std::sync::atomic::AtomicI64>,
}

impl Store {
    fn new() -> Self {
        let (events, _) = broadcast::channel(1024);
        let pending_path = pending_file();
        let pending = load_pending(pending_path.as_deref());
        Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            handed: Arc::new(Mutex::new(Vec::new())),
            pending: Arc::new(Mutex::new(pending)),
            pending_path,
            pending_save: Arc::new(Mutex::new(())),
            acked: Arc::new(Mutex::new(HashMap::new())),
            sent: Arc::new(Mutex::new(HashMap::new())),
            delivered: Arc::new(Mutex::new(std::collections::HashSet::new())),
            deliveries: Arc::new(Mutex::new(DeliveryLedger::from_env())),
            forms: Arc::new(Mutex::new(HashMap::new())),
            dirs: Arc::new(Mutex::new(HashMap::new())),
            session: None,
            runtimes: Arc::new(Mutex::new(HashMap::new())),
            runtime_aliases: Arc::new(Mutex::new(HashMap::new())),
            deleting: Arc::new(Mutex::new(std::collections::HashSet::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            exited: Arc::new(tokio::sync::watch::channel(false).0),
            events,
            event_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            event_log: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            event_index: Arc::new(Mutex::new(HashMap::new())),
            publish_gate: Arc::new(Mutex::new(())),
            push: Arc::new(push::PushState::from_env()),
            last_used: Arc::new(std::sync::atomic::AtomicI64::new(now_ms())),
            ante: Ante::new(),
        }
    }

    fn canonical_session(&self, session: &str) -> String {
        self.runtime_aliases
            .lock()
            .ok()
            .and_then(|aliases| aliases.get(session).cloned())
            .unwrap_or_else(|| session.to_string())
    }

    fn is_deleting(&self, session: &str) -> bool {
        let canonical = self.canonical_session(session);
        self.deleting
            .lock()
            .map(|deleting| deleting.contains(&canonical) || deleting.contains(session))
            .unwrap_or(true)
    }

    fn begin_deleting(&self, session: &str) -> bool {
        let canonical = self.canonical_session(session);
        self.deleting
            .lock()
            .map(|mut deleting| deleting.insert(canonical))
            .unwrap_or(false)
    }

    /// Tombstone the archive spelling without canonicalizing it back to the
    /// client id. `close_runtime` removes the alias; the raw entry covers the
    /// window before that.
    fn begin_deleting_raw(&self, session: &str) -> bool {
        self.deleting
            .lock()
            .map(|mut deleting| deleting.insert(session.to_string()))
            .unwrap_or(false)
    }

    fn end_deleting(&self, session: &str) {
        let canonical = self.canonical_session(session);
        if let Ok(mut deleting) = self.deleting.lock() {
            deleting.remove(&canonical);
            deleting.remove(session);
        }
    }

    fn remember_runtime_alias(&self, client: &str, archive: &str) {
        if client == archive {
            return;
        }
        let canonical = {
            let Ok(aliases) = self.runtime_aliases.lock() else {
                return;
            };
            aliases
                .get(client)
                .or_else(|| aliases.get(archive))
                .cloned()
                .unwrap_or_else(|| client.to_string())
        };
        if let Ok(mut aliases) = self.runtime_aliases.lock() {
            aliases.insert(client.to_string(), canonical.clone());
            aliases.insert(archive.to_string(), canonical);
        }
    }

    fn existing_runtime(&self, session: &str) -> Option<Store> {
        let canonical = self.canonical_session(session);
        let runtime = self
            .runtimes
            .lock()
            .ok()
            .and_then(|runtimes| runtimes.get(&canonical).cloned());
        if let Some(runtime) = &runtime {
            runtime.touch();
        }
        runtime
    }

    fn touch(&self) {
        self.last_used
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
    }

    fn new_runtime(&self, canonical: &str) -> Store {
        let mut runtime = self.clone();
        runtime.session = Some(canonical.to_string());
        // A runtime must not point at the parent's registry: that would keep the
        // whole map alive through a cycle and make nested runtimes possible.
        runtime.runtimes = Arc::new(Mutex::new(HashMap::new()));
        runtime.closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        runtime.exited = Arc::new(tokio::sync::watch::channel(false).0);
        runtime.last_used = Arc::new(std::sync::atomic::AtomicI64::new(now_ms()));
        runtime.ante = Ante::new();
        // These are session-indexed or process-wide records; a runtime should
        // see the same archive/turn/model facts as the service.
        runtime.ante.archives = self.ante.archives.clone();
        runtime.ante.running = self.ante.running.clone();
        runtime.ante.turns = self.ante.turns.clone();
        runtime.ante.turning = self.ante.turning.clone();
        runtime.ante.revert = self.ante.revert.clone();
        runtime.ante.model = self.ante.model.clone();
        runtime.ante.effort = self.ante.effort.clone();
        runtime.ante.agent = self.ante.agent.clone();
        runtime.ante.agents = self.ante.agents.clone();
        runtime.ante.skills = self.ante.skills.clone();
        runtime.ante.mcp = self.ante.mcp.clone();
        runtime
    }

    /// Return the runtime that owns `session`, starting one Ante connection and
    /// event pump on first use. A runtime shares transcripts, queues and the SSE
    /// bus with the service, but has its own `Ante` state so another session can
    /// run concurrently instead of being queued behind the global `busy` flag.
    ///
    /// At `ANTEX_MAX_RUNTIMES` the least-recently-used idle runtime is retired
    /// first. If every slot is busy, the prompt is refused instead of silently
    /// exceeding the limit.
    /// The infallible form used by the prompt path: a full registry falls back
    /// to the shared connection, which serializes work instead of dropping it.
    fn runtime_for(&self, session: &str) -> Store {
        self.try_runtime_for(session).unwrap_or_else(|message| {
            log_line(&format!("runtime: {message}; 这条请求改用共享连接"));
            self.clone()
        })
    }

    fn try_runtime_for(&self, session: &str) -> Result<Store, String> {
        let canonical = self.canonical_session(session);
        if self.is_deleting(&canonical) {
            return Err("session is being deleted".to_string());
        }
        if let Some(runtime) = self.existing_runtime(&canonical) {
            return Ok(runtime);
        }
        let max = max_runtimes();
        loop {
            let mut runtimes = self
                .runtimes
                .lock()
                .map_err(|_| "the runtime registry lock is poisoned".to_string())?;
            if let Some(existing) = runtimes.get(&canonical).cloned() {
                existing.touch();
                return Ok(existing);
            }
            if runtimes.len() < max {
                let runtime = self.new_runtime(&canonical);
                runtimes.insert(canonical.clone(), runtime.clone());
                drop(runtimes);
                if let Ok(mut aliases) = self.runtime_aliases.lock() {
                    aliases.entry(canonical.clone()).or_insert_with(|| canonical.clone());
                    aliases.entry(session.to_string()).or_insert_with(|| canonical.clone());
                }
                tokio::spawn(spawn_ante(runtime.clone()));
                return Ok(runtime);
            }
            let victim = runtimes
                .iter()
                .filter(|(_, runtime)| {
                    !runtime.ante.busy()
                        && runtime
                            .pending
                            .try_lock()
                            .map(|queues| {
                                !session_has_queued(&queues, runtime.session.as_deref())
                            })
                            .unwrap_or(false)
                        && runtime
                            .ante
                            .shells
                            .try_lock()
                            .map(|shells| shells.is_empty())
                            .unwrap_or(false)
                })
                .min_by_key(|(_, runtime)| {
                    runtime
                        .last_used
                        .load(std::sync::atomic::Ordering::Relaxed)
                })
                .map(|(id, _)| id.clone());
            drop(runtimes);
            let Some(victim) = victim else {
                return Err(format!(
                    "too many concurrent sessions ({max}); finish one or raise ANTEX_MAX_RUNTIMES"
                ));
            };
            log_line(&format!("runtime: 并发已到上限 {max}，回收最久空闲的 {victim}"));
            self.close_runtime(&victim);
        }
    }

    /// Read-only handlers use the live runtime when one exists, otherwise the
    /// shared store (which still owns the archived-session view).
    fn session_store(&self, session: &str) -> Store {
        self.existing_runtime(session).unwrap_or_else(|| self.clone())
    }

    fn all_stores(&self) -> Vec<Store> {
        let mut stores = vec![self.clone()];
        if let Ok(runtimes) = self.runtimes.lock() {
            stores.extend(runtimes.values().cloned());
        }
        stores
    }

    fn store_with_shell(&self, shell_id: &str) -> Option<Store> {
        self.all_stores().into_iter().find(|store| {
            store
                .ante
                .shells
                .lock()
                .ok()
                .is_some_and(|shells| shells.contains_key(shell_id))
        })
    }

    fn close_runtime(&self, session: &str) {
        let canonical = self.canonical_session(session);
        let runtime = self
            .runtimes
            .lock()
            .ok()
            .and_then(|mut runtimes| runtimes.remove(&canonical));
        if let Some(runtime) = runtime {
            runtime.closed.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Ok(mut ops) = runtime.ante.ops.try_lock() {
                *ops = None;
            } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
                // The pump holds the sender; wait for it asynchronously rather
                // than leaving the child alive after a reclamation.
                let ops = runtime.ante.ops.clone();
                handle.spawn(async move {
                    *ops.lock().await = None;
                });
            }
        }
        if let Ok(mut aliases) = self.runtime_aliases.lock() {
            aliases.retain(|key, value| key != &canonical && value != &canonical);
        }
    }
}

fn max_runtimes() -> usize {
    std::env::var("ANTEX_MAX_RUNTIMES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit >= 1)
        .unwrap_or(8)
}

fn runtime_idle() -> Option<std::time::Duration> {
    let seconds = std::env::var("ANTEX_RUNTIME_IDLE_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1_800);
    (seconds > 0).then(|| std::time::Duration::from_secs(seconds))
}

/// Whether `session` itself has queued prompts. `pending` is shared by every
/// runtime; looking at the whole map made one session's queue keep every idle
/// runtime alive and blocked its eviction.
fn session_has_queued(
    queues: &HashMap<String, Vec<Value>>,
    session: Option<&str>,
) -> bool {
    session.is_some_and(|session| {
        queues
            .get(session)
            .is_some_and(|items| !items.is_empty())
    })
}

/// Retire runtimes that have been idle for `ANTEX_RUNTIME_IDLE_SECS` (default
/// 30 minutes). A running turn, a queued prompt or a live shell keeps its
/// runtime; everything else can be rebuilt on the next request.
async fn runtime_reaper(store: Store) {
    let Some(idle) = runtime_idle() else { return };
    let idle_ms = idle.as_millis() as i64;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let runtimes: Vec<(String, Store)> = store
            .runtimes
            .lock()
            .map(|runtimes| {
                runtimes
                    .iter()
                    .map(|(id, runtime)| (id.clone(), runtime.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (id, runtime) in runtimes {
            if runtime.closed.load(std::sync::atomic::Ordering::Relaxed) || runtime.ante.busy() {
                continue;
            }
            let queued = runtime
                .pending
                .lock()
                .map(|queues| session_has_queued(&queues, runtime.session.as_deref()))
                .unwrap_or(true);
            if queued {
                continue;
            }
            let shells = runtime
                .ante
                .shells
                .lock()
                .map(|shells| !shells.is_empty())
                .unwrap_or(true);
            if shells {
                continue;
            }
            let idle_for = now_ms() - runtime.last_used.load(std::sync::atomic::Ordering::Relaxed);
            if idle_for >= idle_ms {
                log_line(&format!(
                    "runtime: {id} 空闲 {}s，回收 Ante 连接",
                    idle_for / 1000
                ));
                store.close_runtime(&id);
            }
        }
    }
}

impl Store {
    fn save_pending(&self) {
        let Some(path) = &self.pending_path else {
            return;
        };
        // Serialize the whole snapshot+write: two handlers saving at once used
        // to interleave writes to the same temp file, and the older snapshot
        // could overwrite the newer one. The queue lock is released before the
        // disk write so prompt submission never waits on it.
        let _save = self
            .pending_save
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut snapshot = self
            .pending
            .lock()
            .ok()
            .map(|queues| queues.clone())
            .unwrap_or_default();
        // Inline files are base64 and can be tens of megabytes; the staged text
        // already carries the @mention Ante needs. Keep the queue file textual
        // and small.
        for queue in snapshot.values_mut() {
            for item in queue {
                if let Some(payload) = item.get_mut("payload").and_then(Value::as_object_mut) {
                    payload.insert("files".to_string(), json!([]));
                }
            }
        }
        if let Err(err) = write_pending(path, &snapshot) {
            log_line(&format!("pending: 写入 {} 失败：{err}", path.display()));
        }
    }

    /// The queued prompt with this inbox id, removed from the queue.
    fn take_queued(&self, session: &str, inbox_id: &str) -> Option<Value> {
        let key = self.canonical_session(session);
        let mut queues = self.pending.lock().ok()?;
        let queue = queues.get_mut(&key)?;
        let position = queue.iter().position(|item| item["id"] == inbox_id)?;
        let item = queue.remove(position);
        drop(queues);
        self.forget_sent(inbox_id);
        self.save_pending();
        Some(item)
    }

    /// The step boundary already told the client this prompt was delivered, so
    /// it must not survive in `pending.json`: a restart rewrites held entries to
    /// `queue` and would run the same prompt again.
    fn forget_pending(&self, session: &str, inbox_id: &str) {
        let key = self.canonical_session(session);
        let removed = self
            .pending
            .lock()
            .map(|mut queues| {
                queues.get_mut(&key).is_some_and(|queue| {
                    let before = queue.len();
                    queue.retain(|item| item["id"] != inbox_id);
                    queue.len() != before
                })
            })
            .unwrap_or(false);
        if removed {
            self.forget_sent(inbox_id);
            self.save_pending();
        }
    }

    /// What Ante will be handed for this prompt: the text we staged, which is
    /// the user's own plus a mention per pasted image. `None` for a prompt we
    /// never staged, which the caller reads off the payload instead.
    fn sent_text(&self, inbox_id: &str) -> Option<String> {
        self.sent.lock().ok()?.get(inbox_id).cloned()
    }

    fn remember_sent(&self, inbox_id: &str, text: &str) {
        if let Ok(mut sent) = self.sent.lock() {
            sent.insert(inbox_id.to_string(), text.to_string());
        }
    }

    /// Record a prompt this process handed Ante, so the transcript read back from
    /// Ante's log can give it the id the client already has a row under. Unlike
    /// `sent`, this survives the hand-over: the row the client holds is read back
    /// long after the prompt stopped being queued.
    fn remember_handed(&self, session: &str, inbox_id: &str, staged: &str) {
        if let Ok(mut handed) = self.handed.lock() {
            if handed.len() >= HANDED_LIMIT {
                let drop = handed.len() - HANDED_LIMIT + 1;
                handed.drain(0..drop);
            }
            handed.push((staged.to_string(), inbox_id.to_string(), session.to_string()));
        }
    }

    /// Only the prompts handed over by this session. A transcript is read back
    /// under the archive id, while the prompt was recorded under the client id,
    /// and the runtime alias map may not know the pair yet — the alias is only
    /// learned when Ante opens the archive, which can happen after the prompt
    /// was recorded. `archive_of` is the durable spelling of that pair, so both
    /// sides are resolved through it before they are compared. Without this a
    /// transcript falls back to a log-derived id, and the client keeps its
    /// pending card for the client id next to the row it just read: the same
    /// prompt drawn twice until the next snapshot rebuild.
    fn handed_for(&self, session: &str) -> Vec<(String, String)> {
        let wanted = self.ante.archive_of(session).unwrap_or_else(|| session.to_string());
        let belongs = |owner: &str| {
            owner == session
                || owner == wanted
                || self.ante.archive_of(owner).as_deref() == Some(wanted.as_str())
        };
        let mut handed = self
            .handed
            .lock()
            .map(|handed| {
                handed
                    .iter()
                    .filter(|(_, _, owner)| belongs(owner))
                    .map(|(staged, id, _)| (staged.clone(), id.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // The in-memory list dies with the process; the delivery ledger does
        // not. A reconnect after a restart replays the Ante log with the log's
        // own ids unless we bring the client ids back, and the client then
        // keeps its optimistic row at the bottom as a second, unanswered copy.
        // The ledger keys are `<session>\0<client message id>`, and that session
        // is whichever spelling was canonical when the prompt was recorded.
        let mut seen: std::collections::HashSet<String> =
            handed.iter().map(|(_, id)| id.clone()).collect();
        if let Ok(ledger) = self.deliveries.lock() {
            for (key, entry) in &ledger.entries {
                let Some((owner, id)) = key.split_once('\0') else {
                    continue;
                };
                if !belongs(owner) || seen.contains(id) {
                    continue;
                }
                let Some(text) = entry
                    .item
                    .get("payload")
                    .and_then(|payload| payload.get("text"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                handed.push((text.to_string(), id.to_string()));
                seen.insert(id.to_string());
            }
        }
        handed
    }


    fn forget_sent(&self, inbox_id: &str) {
        if let Ok(mut sent) = self.sent.lock() {
            sent.remove(inbox_id);
        }
    }

    fn queued(&self, session: &str) -> Vec<Value> {
        let key = self.canonical_session(session);
        self.pending
            .lock()
            .ok()
            .and_then(|queues| queues.get(&key).cloned())
            .unwrap_or_default()
    }

    /// The client-visible inbox. `sent` is an internal state: Ante already
    /// echoed the prompt and owns it in the transcript, while the wire schema
    /// only knows `queue` / `steer`. Exposing `sent` makes strict clients drop
    /// the whole item (Rune's `Delivery::parse` returns None).
    fn inbox(&self, session: &str) -> Vec<Value> {
        self.queued(session)
            .into_iter()
            .filter(|item| item["delivery"] != "sent")
            .collect()
    }

    fn delivery(&self, session: &str, inbox_id: &str) -> Option<Value> {
        let canonical = self.canonical_session(session);
        let mut keys = vec![format!("{canonical}\0{inbox_id}")];
        if canonical != session {
            keys.push(format!("{session}\0{inbox_id}"));
        }
        self.deliveries
            .lock()
            .ok()
            .and_then(|ledger| keys.iter().find_map(|key| ledger.receipt(key)))
    }

    fn remember_delivery(&self, session: &str, inbox_id: &str, mut item: Value) {
        // The receipt is for idempotency, not the attachment cache: inline
        // base64 can be tens of megabytes and would make the ledger grow
        // without bound. The client already holds its own copy of the files.
        if let Some(payload) = item.get_mut("payload").and_then(Value::as_object_mut) {
            payload.insert("files".to_string(), json!([]));
        }
        let key = format!("{}\0{inbox_id}", self.canonical_session(session));
        if let Ok(mut ledger) = self.deliveries.lock() {
            ledger.insert(key, item);
        }
    }

    /// Atomically reserve an id before the prompt is staged. The placeholder is
    /// what a concurrent retry sees; the full receipt replaces it once the
    /// message has been published. Without this, two requests could both pass a
    /// separate lookup and enqueue the same text twice. A placeholder is kept
    /// in memory only: persisting it would strand a retry if the process died
    /// before the receipt was written.
    fn claim_delivery(&self, session: &str, inbox_id: &str, placeholder: Value) -> bool {
        let key = format!("{}\0{inbox_id}", self.canonical_session(session));
        let Ok(mut ledger) = self.deliveries.lock() else {
            return false;
        };
        if ledger.entries.contains_key(&key) {
            return false;
        }
        ledger.entries.insert(key, LedgerEntry { at: now_ms(), item: placeholder });
        true
    }

    fn forget_deliveries(&self, session: &str) {
        let canonical = self.canonical_session(session);
        if let Ok(mut ledger) = self.deliveries.lock() {
            let before = ledger.entries.len();
            ledger.entries.retain(|_, entry| {
                entry.item["sessionID"]
                    .as_str()
                    .is_none_or(|owner| self.canonical_session(owner) != canonical)
            });
            if ledger.entries.len() != before {
                ledger.save();
            }
        }
    }

    /// Put prompts back into this session's hold queue, preserving their place
    /// by creation time. Used when a turn ends before a steer ever reached a
    /// step boundary: the client must keep drawing it as pending, not as a
    /// delivered message that jumped below the reply.
    fn requeue_items(&self, session: &str, mut items: Vec<Value>) {
        if items.is_empty() {
            return;
        }
        let key = self.canonical_session(session);
        if let Ok(mut queues) = self.pending.lock() {
            let queue = queues.entry(key).or_default();
            queue.append(&mut items);
            queue.sort_by_key(|item| item["time"]["created"].as_i64().unwrap_or(0));
        }
        self.save_pending();
    }

    /// Re-label a held prompt. Steering one does not deliver it — it moves it from
    /// the queue to Ante's inbox, and the pump clears it when Ante says it took it.
    fn set_delivery(&self, session: &str, inbox_id: &str, delivery: &str) {
        let key = self.canonical_session(session);
        if let Ok(mut queues) = self.pending.lock()
            && let Some(queue) = queues.get_mut(&key)
            && let Some(item) = queue.iter_mut().find(|item| item["id"] == inbox_id)
        {
            item["delivery"] = json!(delivery);
        }
        self.save_pending();
    }

    /// A prompt whose op never reached Ante goes back to the queue. Without the
    /// event the client keeps drawing it as steered; without the label change a
    /// reconnect never picks it up.
    fn requeue_failed_prompt(&self, session: &str, inbox_id: &str, why: &str) {
        self.set_delivery(session, inbox_id, "queue");
        self.publish_durable(
            "session.inbox.delivery.changed",
            json!({ "sessionID": session, "inboxID": inbox_id, "delivery": "queue" }),
            session,
        );
        log_line(&format!("ante: {why}；{inbox_id} 放回队列等重连"));
    }

    /// Take back every prompt this session holds that was handed to a session
    /// which never opened. Handing one over relabels it (see [`Self::steer_head`])
    /// and only an ack from Ante clears the marker, so a hand-over into a
    /// connection that refused the session leaves it looking taken when the text
    /// went nowhere. Returns how many came back.
    fn requeue_undelivered(&self, session: &str) -> usize {
        let key = self.canonical_session(session);
        let Ok(mut queues) = self.pending.lock() else {
            return 0;
        };
        let Some(queue) = queues.get_mut(&key) else {
            return 0;
        };
        let mut back = 0;
        for item in queue.iter_mut() {
            if item["delivery"] == "steer" {
                item["delivery"] = json!("queue");
                back += 1;
            }
        }
        drop(queues);
        if back > 0 {
            self.save_pending();
        }
        back
    }

    /// The oldest prompt the client *queued*, relabelled `steer`: it is being
    /// handed to Ante now, so it must stop looking queued (a later turn boundary
    /// must not offer the same text again) without being called delivered — the
    /// model only reads it at the next step. The text is the staged one, since
    /// that is what has to reach Ante; `None` when nothing is queued.
    fn steer_head(&self, session: &str) -> Option<(String, String)> {
        let key = self.canonical_session(session);
        let mut queues = self.pending.lock().ok()?;
        let queue = queues.get_mut(&key)?;
        let item = queue.iter_mut().find(|item| item["delivery"] == "queue")?;
        item["delivery"] = json!("steer");
        let id = item["id"].as_str()?.to_string();
        let display = item["payload"]["text"].as_str().unwrap_or("").to_string();
        let staged = item["payload"]["staged_text"].as_str().map(str::to_string);
        let result = Some((id.clone(), self.sent_text(&id).or(staged).unwrap_or(display)));
        drop(queues);
        self.save_pending();
        result
    }

    /// Ante took this text. Remember which held prompt it was and leave it held:
    /// the model has not read it yet, and the next step boundary is when it will.
    fn ack_text(&self, session: &str, echoed: &str) -> Option<String> {
        // What Ante echoes is the text we sent, with whatever it loaded for a
        // mention appended — so a staged prompt comes back longer than it went.
        let stripped = attachments::strip_expansion(echoed);
        let id = {
            let mut queues = self.pending.lock().ok()?;
            let queue = queues.get_mut(&self.canonical_session(session))?;
            let position = queue.iter().position(|item| {
                if item["delivery"] == "sent" {
                    return false;
                }
                let id = item["id"].as_str().unwrap_or("");
                let display = item["payload"]["text"].as_str().unwrap_or("");
                let staged = self.sent_text(id);
                let sent = staged.as_deref().unwrap_or(display);
                sent == echoed || sent == stripped || stripped.starts_with(sent)
            })?;
            // Keep the entry until the step boundary. Removing it here was what
            // made an accepted-but-unread prompt vanish across a restart: the
            // in-memory `acked` note died with the process, while `pending`
            // no longer had the item to settle.
            let id = queue[position]["id"].as_str()?.to_string();
            queue[position]["delivery"] = json!("sent");
            id
        };
        self.save_pending();
        if let Ok(mut acked) = self.acked.lock() {
            acked
                .entry(self.canonical_session(session))
                .or_default()
                .push(id.clone());
        }
        Some(id)
    }

    /// The prompt a session still holds, by its inbox id. A resume's guard needs
    /// it after the echo was swallowed: the client reconnected its event stream
    /// to make the switch, so the `message.updated` sent when the prompt was
    /// accepted went out while it was gone, and the replayed `UserInput` is
    /// dropped with the rest of the history. Republishing from the held copy is
    /// what keeps the transcript from starting at the answer.
    fn pending_item(&self, session: &str, inbox_id: &str) -> Option<Value> {
        let key = self.canonical_session(session);
        let queues = self.pending.lock().ok()?;
        queues.get(&key)?
            .iter()
            .find(|item| item["id"] == inbox_id)
            .cloned()
    }

    /// Put a prompt the resume guard swallowed back on the live stream. The
    /// client reconnected to make the switch, so the `message.updated` sent when
    /// the prompt was accepted went out while it was gone; the echo that would
    /// have redrawn it is dropped with the replay. Returns whether the prompt
    /// was still held — once it is gone the client already has the row.
    fn republish_handed(&self, session: &str, inbox_id: &str) -> bool {
        let Some(item) = self.pending_item(session, inbox_id) else {
            return false;
        };
        let user = json!({
            "id": inbox_id,
            "type": "user",
            "text": item["payload"]["text"],
            "files": item["payload"]["files"],
            "agents": item["payload"]["agents"],
            "skills": item["payload"]["skills"],
            "time": item["time"],
        });
        self.publish("message.updated", json!({ "sessionID": session, "info": user }));
        self.publish_durable(
            "session.inbox.enqueued",
            json!({ "inboxID": inbox_id, "sessionID": session, "item": item }),
            session,
        );
        // Ante already accepted this prompt (the guard is lifting on its own
        // `UserInput`), so it is no longer queued. Leaving it in `pending` makes
        // `/inbox` report a delivered prompt as pending and lets a restart
        // replay it as a fresh queued prompt.
        self.take_queued(session, inbox_id);
        true
    }

    /// Note a prompt *we* handed over as taken, without waiting for Ante's echo
    /// of the text. The one caller is a resume's guard lifting on its own turn:
    /// the echo arrives just before that turn and is swallowed with the replay,
    /// so the text never gets a chance to match. `delivered` goes out at the step
    /// boundary like any other acknowledgement.
    fn ack_handed(&self, session: &str, inbox_id: &str) {
        let key = self.canonical_session(session);
        if let Ok(mut acked) = self.acked.lock() {
            acked.entry(key).or_default().push(inbox_id.to_string());
        }
    }

    /// Prompts whose step boundary has arrived (or whose turn is over), cleared
    /// out so the caller can publish `delivered` for them.
    fn take_acked(&self, session: &str) -> Vec<String> {
        let key = self.canonical_session(session);
        let Ok(mut acked) = self.acked.lock() else {
            return Vec::new();
        };
        let mut ids = acked.remove(&key).unwrap_or_default();
        ids.sort();
        ids.dedup();
        for id in &ids {
            self.forget_sent(id);
        }
        ids
    }

    /// Note a prompt whose `delivered` just went out at a step boundary.
    fn mark_delivered(&self, inbox_id: &str) {
        if let Ok(mut delivered) = self.delivered.lock() {
            delivered.insert(inbox_id.to_string());
        }
    }

    /// Whether this prompt already had a `delivered`, and drop the note: the
    /// turn-end sweep is the last caller that asks.
    fn claim_delivered(&self, inbox_id: &str) -> bool {
        match self.delivered.lock() {
            Ok(mut delivered) => delivered.remove(inbox_id),
            Err(_) => false,
        }
    }

    /// The steered prompts still held, taken off the queue; queued ones stay for
    /// `flush_queue`. Called at the turn boundary — a steer Ante never reported
    /// has no step left to fold into, and a marker that stays on for good would
    /// be worse than the rare prompt a turn genuinely dropped.
    fn take_steers(&self, session: &str) -> Vec<Value> {
        let key = self.canonical_session(session);
        let Ok(mut queues) = self.pending.lock() else {
            return Vec::new();
        };
        let Some(queue) = queues.get_mut(&key) else {
            return Vec::new();
        };
        let mut steers = Vec::new();
        queue.retain(|item| {
            if item["delivery"] == "steer" || item["delivery"] == "sent" {
                steers.push(item.clone());
                return false;
            }
            true
        });
        drop(queues);
        for item in &steers {
            if let Some(id) = item["id"].as_str() {
                self.forget_sent(id);
            }
        }
        if !steers.is_empty() {
            self.save_pending();
        }
        steers
    }

    /// Hold a question form until it is answered or its call is over.
    fn hold_form(&self, form: Value) {
        let Some(id) = form["id"].as_str().map(str::to_string) else {
            return;
        };
        if let Ok(mut forms) = self.forms.lock() {
            forms.insert(id, form);
        }
    }

    fn take_form(&self, form_id: &str) -> Option<Value> {
        self.forms.lock().ok()?.remove(form_id)
    }

    /// The questions still open in this session, for the client's form list.
    fn held_forms(&self, session: &str) -> Vec<Value> {
        let canonical = self.canonical_session(session);
        self.forms
            .lock()
            .map(|forms| {
                forms
                    .values()
                    .filter(|form| {
                        form["sessionID"]
                            .as_str()
                            .is_some_and(|owner| self.canonical_session(owner) == canonical)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every held question, for the server-wide `/api/form` list mobile clients
    /// read before they know which session to show. Sorted by id so two reads
    /// of the same state answer in the same order.
    fn all_forms(&self) -> Vec<Value> {
        let mut forms: Vec<Value> = self
            .forms
            .lock()
            .map(|forms| forms.values().cloned().collect())
            .unwrap_or_default();
        forms.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        forms
    }

    /// One held question, for `GET …/form/{id}` after a reply whose response
    /// was lost.
    fn form(&self, form_id: &str) -> Option<Value> {
        self.forms.lock().ok()?.get(form_id).cloned()
    }

    /// Remember the folder a client asked a new session to run in. Ante only
    /// reads `cwd` at `StartSession`, which happens on the first prompt.
    fn remember_dir(&self, session: &str, directory: &str) {
        if directory.is_empty() {
            return;
        }
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.insert(self.canonical_session(session), directory.to_string());
        }
    }

    fn dir_for(&self, session: &str) -> Option<String> {
        self.dirs.lock().ok()?.get(&self.canonical_session(session)).cloned()
    }

    /// Forget the forms a finished tool call was holding, by the call's id.
    fn drop_tool_forms(&self, session: &str, tool_call: &str) -> Vec<String> {
        let Ok(mut forms) = self.forms.lock() else {
            return Vec::new();
        };
        let done: Vec<String> = forms
            .iter()
            .filter(|(_, form)| {
                form["sessionID"] == session && form["metadata"]["tool"]["id"] == tool_call
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &done {
            forms.remove(id);
        }
        done
    }

    /// Ephemeral event: no durable envelope.
    fn publish(&self, name: &str, data: Value) {
        self.publish_inner(name, data, None, None);
    }

    /// An event the client routes *by location*. Its handler for these sits
    /// behind `if (!event.location) return` in the client's store, so an event
    /// published without one is read and thrown away — silently, with no error
    /// anywhere. `form.*` is such a family (`permission.*`, which works, is
    /// handled before that gate).
    fn publish_located(&self, name: &str, data: Value) {
        self.publish_inner(name, data, None, Some(loc_plain()));
    }

    /// Durable event. `Payload` for a durable definition requires the
    /// `{aggregateID, seq, version}` envelope on top of the common fields.
    fn publish_durable(&self, name: &str, data: Value, aggregate: &str) {
        self.publish_inner(name, data, Some(aggregate.to_string()), None);
    }

    fn publish_inner(
        &self,
        name: &str,
        data: Value,
        aggregate: Option<String>,
        location: Option<Value>,
    ) {
        self.touch();
        // The whole publish is one transaction: seq allocation, ring insertion
        // and the broadcast must reach live subscribers in the same order.
        let _publish = self
            .publish_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut event = json!({
            "id": uid("evt"),
            "type": name,
            "created": now_ms(),
            "data": data,
        });
        if let Some(place) = location {
            event["location"] = place;
        }
        if let Some(aggregate_id) = aggregate {
            event["durable"] = json!({
                "aggregateID": aggregate_id,
                "seq": SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                "version": 1,
            });
        }
        if let Some(path) = std::env::var_os("ANTE_SHIM_TRACE") {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path)
            {
                let _ = file.write_all(format!("PUB {name} {data}\n").as_bytes());
            }
        }
        // The SSE cursor is assigned here, once, so a reconnecting client can
        // name the last frame it saw and get everything newer from the ring.
        let seq = self
            .event_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if let Some(id) = event["id"].as_str() {
            if let Ok(mut index) = self.event_index.lock() {
                index.insert(id.to_string(), seq);
            }
            // `session.inbox.delivered` and `.enqueued` are live-only: replaying
            // an old `enqueued` without its matching `delivered` re-adds an
            // already-answered prompt to the client's pending list. Deltas are
            // reconstructible from the matching `.ended` event (which carries
            // the full text). Keeping every token in the replay
            // ring let one long answer evict the step/tool/durable events a
            // reconnecting client actually needs.
            let replayable = name != "session.inbox.delivered"
                && name != "session.inbox.enqueued"
                && !name.ends_with(".delta")
                && name != "session.tool.progress";
            if let Ok(mut log) = self.event_log.lock() {
                log.push_back((seq, event.clone(), replayable));
                while log.len() > 1024 {
                    // Evict the oldest non-replayable frame first; never the
                    // frame that just filled the ring. If every older frame is
                    // durable, drop the oldest durable one instead.
                    let last = log.len().saturating_sub(1);
                    let victim = log
                        .iter()
                        .take(last)
                        .enumerate()
                        .find(|(_, (_, _, replayable))| !*replayable)
                        .map(|(index, _)| index)
                        .unwrap_or(0);
                    let Some((_, old, _)) = log.remove(victim) else {
                        break;
                    };
                    if let Some(old_id) = old["id"].as_str()
                        && let Ok(mut index) = self.event_index.lock()
                    {
                        index.remove(old_id);
                    }
                }
            }
        }
        let _ = self.events.send(event.clone());
        drop(_publish);
        // Push notifications read the same event stream the clients do, so a
        // turn end or a permission is never missed just because no phone is
        // holding an SSE connection. Keep this outside the publish gate: a slow
        // push disk write must not stall PTY/SSE publishers.
        push::observe(self, &event);
    }

    fn session(&self, id: &str) -> Option<Value> {
        let canonical = self.canonical_session(id);
        self.sessions.lock().ok()?.iter().find(|s| {
            s["id"]
                .as_str()
                .is_some_and(|known| self.canonical_session(known) == canonical)
        }).cloned()
    }

    /// The pair the client last committed (session create or a model switch),
    /// falling back to the one Ante itself is configured on. Reporting the
    /// configured pair instead is what made a session list show a model the
    /// session had never run.
    fn current_model(&self) -> (String, String) {
        self.ante
            .model
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(active_model)
    }

    /// The agent a session actually runs with. The list/get responses used to
    /// report the process default, which made a per-session `yolo` look like
    /// `auto` in the UI while the prompt still ran unrestricted.
    fn agent_for(&self, session: &str) -> String {
        let canonical = self.canonical_session(session);
        self.ante
            .agents
            .lock()
            .ok()
            .and_then(|agents| agents.get(&canonical).cloned())
            .or_else(|| {
                let archive = self.ante.archive_of(&canonical)?;
                session_meta(&archive)?
                    .get("permission_mode")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| reported_agent().to_string())
    }

    /// The variant the client last committed, in the client's own vocabulary
    /// (`default` when none is set). The session list and `GET /session/{id}`
    /// both report it, and the client reads it back to keep the `/variants`
    /// selection in step.
    ///
    /// This is the *committed* value only. Callers that describe a session use
    /// [`Store::shown_variant`], which also falls back to the level saved on
    /// disk — a freshly started session has committed nothing yet.
    fn current_variant(&self) -> String {
        self.ante
            .effort
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| "default".to_string())
    }

    /// The level to *show* for this session: what the client committed here, or
    /// else the level saved for the current model.
    ///
    /// Reporting `default` for a session that has committed nothing made a
    /// freshly started session look unset, and the client's next commit then
    /// dropped the saved level — the picker said Default while turns ran at the
    /// saved level.
    fn shown_variant(&self) -> String {
        let committed = self.ante.effort.lock().ok().and_then(|slot| slot.clone());
        pick_variant(committed, saved_effort(&self.current_model().1))
    }

    /// What *this* session is recorded as running, as
    /// `(provider, model, variant)`.
    ///
    /// The client re-sends its model on every submit (opencode's `commitModel`
    /// rides along with each prompt), so most switches name what the session
    /// already has. Only a per-session record can answer that — the slots above
    /// are the last commit of *any* session, which is a different question.
    fn recorded_model(&self, session_id: &str) -> Option<RunningModel> {
        let session_id = self.canonical_session(session_id);
        if let Ok(running) = self.ante.running.lock()
            && let Some(entry) = running.get(&session_id)
        {
            return Some(entry.clone());
        }
        // A session this process has not switched yet still has a record if it was
        // created here; restored sessions have neither, and answer `None`. Nothing
        // has resolved yet, so both levels start as what was asked for.
        let sessions = self.sessions.lock().ok()?;
        let model = sessions
            .iter()
            .find(|session| {
                session["id"]
                    .as_str()
                    .is_some_and(|known| self.canonical_session(known) == session_id)
            })?
            .get("model")?;
        let wanted = model.get("variant").and_then(Value::as_str).unwrap_or("default").to_string();
        Some(RunningModel {
            provider: model.get("providerID").and_then(Value::as_str)?.to_string(),
            model: model.get("id").and_then(Value::as_str)?.to_string(),
            resolved: wanted.clone(),
            wanted,
        })
    }

    /// Remember what a session asked for and what it settled on, so the client's
    /// per-prompt re-commit of the same request is recognized as a no-op.
    fn remember_model(&self, session_id: &str, provider: &str, model: &str, wanted: &str, resolved: &str) {
        let session_id = self.canonical_session(session_id);
        if let Ok(mut running) = self.ante.running.lock() {
            running.insert(
                session_id,
                RunningModel {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    wanted: wanted.to_string(),
                    resolved: resolved.to_string(),
                },
            );
        }
    }

    /// Ante settled on a level for a session already on record: keep the request
    /// as it was and move only what is shown. This is the rounding case, where
    /// `max` was asked for and `xhigh` is what runs.
    fn resolve_effort(&self, session_id: &str, provider: &str, model: &str, effort: &str) {
        let session_id = self.canonical_session(session_id);
        if let Ok(mut running) = self.ante.running.lock() {
            let entry = running.entry(session_id).or_insert_with(|| RunningModel {
                provider: provider.to_string(),
                model: model.to_string(),
                wanted: effort.to_string(),
                resolved: effort.to_string(),
            });
            entry.provider = provider.to_string();
            entry.model = model.to_string();
            entry.resolved = effort.to_string();
        }
    }
}

fn loc_plain() -> Value {
    json!({ "directory": default_directory() })
}

fn loc_for(directory: &str) -> Value {
    json!({ "directory": directory })
}

fn session_info_with_dir(
    id: &str,
    title: &str,
    model: (String, String),
    variant: &str,
    directory: &str,
) -> Value {
    json!({
        "id": id,
        "projectID": "prj_shim",
        "project": { "id": "prj_shim" },
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "agent": reported_agent(),
        "model": { "id": model.1, "providerID": model.0, "variant": variant },
        "time": { "created": now_ms(), "updated": now_ms(), "idle": now_ms(), "viewed": now_ms() },
        "location": loc_for(directory),
        "title": title,
    })
}

fn assistant_content(text: &str) -> Value {
    json!([{ "type": "text", "text": text }])
}

/// One announced skill in the client's `Skill.Info` shape.
///
/// `id` is Ante's own name for the skill, which is also what the client inserts
/// as `@<id>` — Ante resolves that mention itself from the listing it already
/// has in context. The dialog draws `name` and `description`; `path`/`content`
/// are carried for the type's sake, filled from the skill's own file when the
/// disk still has it.
fn skill_info(skill: &SkillMetadata) -> Value {
    let (path, content) = skill_file(&skill.name).unwrap_or_default();
    let mut info = json!({
        "id": skill.name,
        "name": skill.name,
        "path": path,
        "content": content,
        // Ante's listing is the model's menu as much as the user's, so a skill
        // is invocable both ways; the client only ever reads name/id/description.
        "autoinvoke": true,
    });
    if let Some(description) = skill.description.as_ref().filter(|text| !text.trim().is_empty()) {
        info["description"] = json!(description);
    }
    info
}

/// Ante's announcement as the client's `Mcp.Server`: `{name, status}`.
///
/// The two sides disagree on what "status" means. Ante is a one-shot report —
/// it only says which servers it configured and which tools each exposed, and a
/// server whose handshake failed shows up with an empty tool list (the reason
/// itself only ever reaches the transcript, via the warm-up info block). So a
/// server with tools is `connected` and one without is `failed`: that is the
/// whole truth available over the wire, and it is the distinction the dialog
/// draws differently.
///
/// There is no `disabled` and no `needs_auth` here on purpose — Ante has no
/// runtime switch and no per-server sign-in, so claiming either would offer the
/// user an action the backend cannot take (see [`mcp_runtime_unsupported`]).
fn mcp_server_info(server: &McpServerInfo) -> Value {
    let status = if server.tools.is_empty() {
        json!({ "status": "failed", "error": "Ante connected no tools for this server" })
    } else {
        json!({ "status": "connected" })
    };
    json!({ "name": server.name, "status": status })
}

/// Ante's `Evt::ShellOutput` as the client's `session.shell.ended` payload.
///
/// The two sides report different amounts: Ante gives the command, its merged
/// output (stdout and stderr in the order written, since protocol 0.5), and
/// the exit code — nothing else. The client's `Shell.Info` wants an id, a
/// status, a working directory and a combined-output size, and since `!cmd`
/// runs to completion inside one request there is no live tail to page: the
/// whole output is in this one answer, so `OutputOutput` reports it as a
/// single page with the cursor already at the end.
fn shell_ended(session: &str, shell_id: &str, command: &str, output: &str, exit_code: Option<i32>) -> Value {
    let size = output.len();
    let info = json!({
        "id": shell_id,
        "status": "exited",
        "command": command,
        "cwd": default_directory(),
        // Ante runs the command itself; the client only draws this string.
        "shell": "sh",
        // No file backstage: the output travels in the event, so this is a
        // label the client shows and never reads.
        "file": format!("shell:{shell_id}"),
        "exit": exit_code,
        "metadata": {},
        "time": { "started": now_ms(), "completed": now_ms() },
    });
    json!({
        "sessionID": session,
        "shell": info,
        "output": { "output": output, "cursor": size, "size": size, "truncated": false },
    })
}

/// An empty `Shell.Info` for a shell this shim never started (an id from a
/// previous run, or the client asking after the output of one it lost). Answering
/// an empty object keeps the schema check happy and reads as "nothing to show".
fn shell_unknown() -> Value {
    json!({})
}

/// The directories Ante discovers skills from: the user's own, its system scope,
/// and the working directory's. `/skills` reads the same three when a session has
/// not announced its list yet (nothing is announced until the first prompt).
fn skill_roots() -> Vec<std::path::PathBuf> {
    vec![
        ante_home().join("skills"),
        ante_home().join(".system").join("skills"),
        std::path::Path::new(&default_directory()).join(".ante").join("skills"),
    ]
}

/// A skill's file, as `(path, body)` with the frontmatter stripped: `<root>/<name>/SKILL.md`.
fn skill_file(name: &str) -> Option<(String, String)> {
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return None;
    }
    for root in skill_roots() {
        let file = root.join(name).join("SKILL.md");
        if let Ok(text) = std::fs::read_to_string(&file) {
            return Some((file.to_string_lossy().into_owned(), skill_body(&text)));
        }
    }
    None
}

/// `SKILL.md` opens with a `---` YAML block; the client wants the body, and the
/// two fields here are the ones its dialog draws.
fn skill_body(text: &str) -> String {
    let (_, body) = split_frontmatter(text);
    body
}

fn split_frontmatter(text: &str) -> (String, String) {
    let rest = text.strip_prefix("---").unwrap_or("");
    if rest.is_empty() {
        return (String::new(), text.to_string());
    }
    match rest.split_once("\n---") {
        Some((head, body)) => (head.to_string(), body.trim_start_matches(['\n', '\r']).to_string()),
        None => (String::new(), text.to_string()),
    }
}

/// One `key: value` field out of a frontmatter block, unquoted and unwrapped.
fn frontmatter_field(head: &str, key: &str) -> Option<String> {
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim() != key {
            continue;
        }
        let value = value.trim().trim_matches(['"', '\'']).trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Skills read off the disk, for the window before a session has announced any.
fn disk_skills() -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    for root in skill_roots() {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(text) = std::fs::read_to_string(entry.path().join("SKILL.md")) else {
                continue;
            };
            if found.iter().any(|skill| skill["id"] == json!(name)) {
                continue;
            }
            let (head, body) = split_frontmatter(&text);
            let skill = SkillMetadata {
                name: name.clone(),
                description: frontmatter_field(&head, "description"),
                scope: ante_sdk::protocol::Scope::User,
                argument_hint: None,
            };
            let mut info = skill_info(&skill);
            info["name"] = json!(frontmatter_field(&head, "name").unwrap_or(name));
            info["path"] = json!(entry.path().join("SKILL.md").to_string_lossy());
            info["content"] = json!(body);
            found.push(info);
        }
    }
    found.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    found
}

/// Every request, so the client's own behaviour is the specification.
/// One-command mode hands the terminal to the TUI, so request logs must not go to
/// stdout — they would scribble over the interface. `None` (serve mode) keeps
/// them on stdout, which is what a server-only run wants.
static LOG_FILE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
/// Rotate the one-command log once it reaches this size. One old file is kept.
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Report something about the shim itself. One-command mode hands the terminal
/// to the TUI, so a bare `eprintln!` there is scribbled over (and `pkill`-style
/// post-mortems get nothing) — which is exactly how a dead Ante connection
/// becomes "the interface is up but nothing happens". Everything goes through
/// here instead: the file in one-command mode, stdout in serve mode.
fn log_line(line: &str) {
    use std::io::Write as _;
    match LOG_FILE.get().and_then(|slot| slot.as_ref()) {
        Some(path) => {
            if std::fs::metadata(path).is_ok_and(|meta| meta.len() > LOG_MAX_BYTES) {
                let _ = std::fs::rename(path, path.with_extension("log.1"));
            }
            if let Ok(mut file) =
                std::fs::OpenOptions::new().create(true).append(true).open(path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
        None => {
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
    }
}

fn header_hint(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .chars()
                .filter(|ch| !ch.is_control())
                .take(160)
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// Diagnostic only: which client shape reached the shim. Never includes
/// Authorization, cookies or pairing tokens. Enable with `ANTEX_LOG_CLIENT=1`.
fn client_hint(headers: &HeaderMap) -> String {
    let via = ["cf-connecting-ip", "x-forwarded-for", "x-real-ip"]
        .iter()
        .find_map(|name| {
            headers
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.chars().filter(|ch| !ch.is_control()).take(80).collect::<String>())
        })
        .unwrap_or_default();
    format!(
        "ua=\"{}\" client=\"{}\" caps=\"{}\" via=\"{}\"",
        header_hint(headers, "user-agent"),
        header_hint(headers, "x-opencode-client"),
        header_hint(headers, "x-opencode-capabilities"),
        via
    )
}

fn client_logging() -> bool {
    std::env::var("ANTEX_LOG_CLIENT")
        .ok()
        .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
}

fn value_hint(value: &Value, max: usize) -> String {
    value
        .to_string()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

fn client_route(method: &Method, path: &str) -> bool {
    (method == Method::GET && path == "/api/event")
        || (method == Method::POST
            && (path == "/api/session"
                || path.ends_with("/prompt")
                || path.ends_with("/inbox")
                || path.ends_with("/shell")))
}

fn redact_uri(uri: &str) -> String {
    if uri.starts_with("/auth/connect/") {
        return "/auth/connect/<redacted>".to_string();
    }
    let Some((path, query)) = uri.split_once('?') else {
        return uri.to_string();
    };
    let query = query
        .split('&')
        .map(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            if matches!(key, "ticket" | "token" | "code") {
                format!("{key}=<redacted>")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{query}")
}

async fn log_request(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    // Pairing codes and PTY tickets are bearer credentials; neither may land
    // in `/tmp/antex.log`.
    let path = redact_uri(&req.uri().to_string());
    if client_logging() && client_route(req.method(), req.uri().path()) {
        log_line(&format!(
            "client: {} {} {}",
            req.method(),
            path,
            client_hint(req.headers())
        ));
    }
    log_line(&format!("{} {}", req.method(), path));
    next.run(req).await
}

/// Mutations answer 204 No Content; the client treats anything else as an
/// unexpected status.
async fn no_content() -> axum::http::StatusCode {
    axum::http::StatusCode::NO_CONTENT
}

/// Debug switch for bisecting which tool event the client rejects:
/// `SHIM_TOOL_EVENTS=session.tool.input.started,session.tool.called`.
/// Unset means every tool event is emitted.
fn tool_event_enabled(name: &str) -> bool {
    match std::env::var("SHIM_TOOL_EVENTS") {
        Ok(list) => list.split(',').any(|item| item.trim() == name),
        Err(_) => true,
    }
}

/// `SHIM_SKIP_EVENTS=session.reasoning.started,session.reasoning.delta` drops
/// the named opencode events, for bisecting a bad payload.
fn event_skipped(name: &str) -> bool {
    std::env::var("SHIM_SKIP_EVENTS")
        .map(|list| list.split(',').any(|item| item.trim() == name))
        .unwrap_or(false)
}

/// Ante names its tools (`Bash`, `Read`, `Agent`); the client draws its rich
/// per-tool cells only for the names it ships (`shell`, `read`, `subagent`, …)
/// and falls back to a generic key/value block for anything else. Renaming a
/// call to the client's spelling is what turns `Agent [description=…]` into the
/// client's own subagent cell. Tools without a counterpart there — `Edit` (its
/// cell wants a precomputed patch), `ViewImage` — keep Ante's name and stay
/// generic rather than degrade into an empty cell.
///
/// `TodoWrite` → `todowrite` is a plain name match, not a cell: the client's
/// `sessionTodos()` looks for the exact name to rebuild the current list, so
/// the unrenamed call left the sidebar's `Todo` block out and the transcript
/// showing a raw key/value dump. Ante's `todos` already carries the
/// `content`+`status` shape that `parseTodos()` reads.
fn client_tool_name(name: &str) -> &str {
    match name {
        "Bash" => "shell",
        "Read" => "read",
        "Write" => "write",
        "Glob" => "glob",
        "Grep" => "grep",
        "WebFetch" => "webfetch",
        "WebSearch" => "websearch",
        "Agent" => "subagent",
        "AskUser" => "question",
        "TodoWrite" => "todowrite",
        other => other,
    }
}

/// `Read` and `Write` pass `file_path`; the client's views read `path`. Every
/// other argument key agrees, so the rest goes through untouched.
fn client_tool_args(name: &str, args: &Value) -> Value {
    let mut args = args.clone();
    if (name == "Read" || name == "Write")
        && let Some(object) = args.as_object_mut()
        && let Some(path) = object.get("file_path").cloned()
    {
        object.insert("path".to_string(), path);
    }
    args
}

/// The client's name for the tool a permission is about. The app matches
/// `action == "shell"` to its shell permission panel; sending Ante's `Bash`
/// leaves the command preview and the push actions looking at an unknown tool.
fn permission_action(tool: &ToolUse) -> String {
    client_tool_name(&tool.name).to_string()
}

/// What the permission card shows. For the app's shell panel this must be the
/// command itself, not the JSON argument object; edit/read cards want the path,
/// and a tool with nothing better gets its arguments as a last resort.
fn permission_resources(tool: &ToolUse) -> Vec<String> {
    if let Some(command) = tool.args.get("command").and_then(Value::as_str).filter(|text| !text.is_empty()) {
        return vec![command.to_string()];
    }
    for key in ["file_path", "path", "file", "pattern", "url"] {
        if let Some(value) = tool.args.get(key).and_then(Value::as_str).filter(|text| !text.is_empty()) {
            return vec![value.to_string()];
        }
    }
    vec![tool.args.to_string()]
}

/// One `permission.asked` / `GET /api/permission/request` row. The two routes
/// share this shape so a reconnect sees exactly what the live event said.
fn approval_payload(request_id: &str, session: &str, tools: &[ToolUse], message_id: Option<&str>) -> Value {
    let first = tools.first();
    let action = first.map(permission_action).unwrap_or_default();
    let mut resources = Vec::new();
    for tool in tools {
        resources.extend(permission_resources(tool));
    }
    let mut payload = json!({
        "id": request_id,
        "sessionID": session,
        "action": action,
        "resources": resources,
    });
    if let (Some(message_id), Some(tool)) = (message_id, first) {
        payload["source"] = json!({ "messageID": message_id, "id": tool.id });
    }
    payload
}

/// Ante's `AskUser` as one of opencode's question forms.
///
/// The two sides do not agree on a shape: Ante sends
/// `{questions: [{header, question, options: [{label, description}], multiple}]}`
/// and the client draws *fields*. The option list is the whole point — the tool
/// cell can only say "Asked N questions" — so every question becomes a field: a
/// single pick a `string` carrying `options` (there is no enum field type), a
/// multiple one a `multiselect`.
fn askuser_form(args: &Value, session: &str, message_id: &str, tool_call: &str) -> Option<Value> {
    let questions = args["questions"].as_array().filter(|q| !q.is_empty())?;
    let mut fields = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        let header = question["header"].as_str().unwrap_or("");
        let ask = question["question"].as_str().unwrap_or("");
        // Ante has no field for a headline, so the header becomes the label and
        // the question itself the line under it.
        let label = if header.is_empty() { ask } else { header };
        // An option's label is also its value: the answer travels back to Ante as
        // the user's own message, so the words they saw are the words to send.
        let options: Vec<Value> = question["options"]
            .as_array()
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        let label = option["label"].as_str()?;
                        let mut mapped = json!({ "value": label, "label": label });
                        if let Some(description) = option["description"].as_str() {
                            mapped["description"] = json!(description);
                        }
                        Some(mapped)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let multiple = question["multiple"].as_bool().unwrap_or(false);
        let mut field = json!({
            "key": format!("q{index}"),
            "type": if multiple { "multiselect" } else { "string" },
            "title": if label.is_empty() { format!("q{index}") } else { label.to_string() },
            "required": true,
            // Writing an answer the model did not offer has to stay possible:
            // these are options, not the last word.
            "custom": question["custom"].as_bool().unwrap_or(true),
        });
        if !ask.is_empty() {
            field["description"] = json!(ask);
        }
        if !options.is_empty() {
            field["options"] = json!(options);
        }
        fields.push(field);
    }
    let title = match fields.len() {
        1 => short(fields[0]["title"].as_str().unwrap_or("Question"), 60),
        count => format!("{count} questions"),
    };
    Some(json!({
        // Derived from the call, so the same question never opens twice.
        "id": format!("frm_{tool_call}"),
        "sessionID": session,
        "title": title,
        "metadata": { "kind": "question", "tool": { "messageID": message_id, "id": tool_call } },
        "fields": fields,
    }))
}

/// What the user's answer becomes on the way back to Ante.
///
/// A plain message, because that is what settles the call there — Ante has no op
/// that answers an `AskUser` (a question is over when the next user input
/// arrives). The picked labels are the words the user saw in the prompt.
fn question_answer_text(form: &Value, answer: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    for field in form["fields"].as_array().into_iter().flatten() {
        let key = field["key"].as_str().unwrap_or_default();
        let picked = match &answer[key] {
            Value::Null => continue,
            Value::Array(values) => values
                .iter()
                .map(|value| value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let picked = picked.trim();
        if picked.is_empty() {
            continue;
        }
        let label = field["title"]
            .as_str()
            .or_else(|| field["description"].as_str())
            .unwrap_or(key);
        lines.push(format!("- {label}: {picked}"));
    }
    if lines.is_empty() {
        // The client allows skipping a question, and "nothing" is an answer the
        // model should not have to guess at.
        return "(the user skipped this question)".to_string();
    }
    format!("Answering the question:\n{}", lines.join("\n"))
}

/// The readable part of a tool result, for the tool cell.
fn result_text(result: &Value) -> String {
    match result {
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("stdout")
            .or_else(|| map.get("content"))
            .or_else(|| map.get("message"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| result.to_string()),
        other => other.to_string(),
    }
}

/// Clip to a character budget, for session titles.
fn short(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let head: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{head}…")
}

/// With `ANTE_SHIM_TRACE=<file>`, record every Ante event variant. It sits above
/// the active-session check on purpose: events that arrive with no open
/// opencode session are exactly the ones worth seeing.
fn trace_ante(event: &Evt) {
    let Some(path) = std::env::var_os("ANTE_SHIM_TRACE") else {
        return;
    };
    use std::io::Write as _;
    let debug = format!("{event:?}");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        // The payload matters when diagnosing a silent turn, so keep it whole.
        let _ = file.write_all(format!("{debug}\n").as_bytes());
    }
}

fn tokens_json(input: u32, output: u32) -> Value {
    tokens_json_cached(input, output, 0, 0)
}

/// Same shape, with the prompt-cache split Ante reports. `reasoning` stays 0:
/// Ante has no such breakdown, and the client adds it into the TPS numerator —
/// 0 is the honest value, not a missing one.
///
/// Ante's `input_tokens` already includes the tokens served from the prompt
/// cache, while opencode's context meter adds `input + cache.read`. Passing the
/// raw number makes the meter count the cached prefix twice: a 427k-token
/// request with 425k cached showed as 85% of a 1M window instead of 43%.
fn tokens_json_cached(input: u32, output: u32, cache_read: u32, cache_write: u32) -> Value {
    json!({ "input": input.saturating_sub(cache_read), "output": output, "reasoning": 0,
            "cache": { "read": cache_read, "write": cache_write } })
}

/// Ante reports cache counters as options. Android's transcript decoder requires
/// numbers, so a missing counter must become `0`, never `null`.
fn usage_tokens_json(
    input: u32,
    output: u32,
    cache_read: Option<u32>,
    cache_write: Option<u32>,
) -> Value {
    tokens_json_cached(
        input,
        output,
        cache_read.unwrap_or(0),
        cache_write.unwrap_or(0),
    )
}

/// Connect to Ante and pump its events into opencode's event shapes.
///
/// One Ante session is mirrored into whichever opencode session the TUI most
/// recently opened. The reply is not faked: this is Ante's own output.
/// The `ante` host to spawn: `$ANTE_BIN`, else `ante` on `PATH`, else Ante's own
/// install location. Without this the shim only worked if the caller had already
/// put `~/.ante/bin` on `PATH`.
fn ante_executable() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("ANTE_BIN") {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            return Some(path);
        }
    }
    if let Some(path) = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join("ante"))
            .find(|candidate| candidate.is_file())
    }) {
        return Some(path);
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    let fallback = home.join(".ante/bin/ante");
    fallback.is_file().then_some(fallback)
}

/// Start-up self-check.
///
/// The shim is useless without an `ante` it can speak to, and the failure the
/// user actually sees is not an error but silence: the TUI opens fine and every
/// prompt goes nowhere. So this runs before the TUI does and writes down what
/// it found, including the one thing that silently breaks across Ante releases
/// — a protocol/`ante-sdk` version mismatch.
///
/// Findings go to the log only. The TUI takes the terminal a moment later, so
/// anything printed here is noise the user cannot act on; a post-mortem reads
/// `/tmp/antex.log` anyway.
async fn ante_selfcheck() {
    let Some(bin) = ante_executable() else {
        let msg = format!(
            "自检：找不到 `ante` 可执行文件（找过 $ANTE_BIN、$PATH、~/.ante/bin/ante）。\n\
             没有它 TUI 照样能开，但每条消息都会石沉大海，所以这里直接退出。\n\
             装好 Ante，或用 ANTE_BIN 指到它的路径。\n\
             self-check: no `ante` executable found (looked at $ANTE_BIN, $PATH, ~/.ante/bin/ante).\n\
             Without it the TUI still opens and every message goes nowhere, so this exits here.\n\
             Install Ante, or point ANTE_BIN at it."
        );
        log_line(&msg);
        std::process::exit(1);
    };
    let built = env!("ANTE_SDK_VERSION");
    let found = ante_version(&bin).await;
    if let Some(found) = found.as_ref() {
        // Whatever `health` answers, it answers with this.
        let _ = ANTE_VERSION.set(found.clone());
    }
    match found {
        Some(found) if !same_series(&found, built) => {
            let msg = format!(
                "自检：协议可能对不上——antex 是按 ante-sdk {built} 编的，本机 {} 是 ante {found}。\n\
                 若发消息没反应，就是这个：改 Cargo.toml 的 ante-sdk 版本后 `cargo build --release`。\n\
                 self-check: the protocol may not match — antex was built against ante-sdk {built} while {} ships ante {found}.\n\
                 If prompts go unanswered, this is why: bump ante-sdk in Cargo.toml and `cargo build --release`.",
                bin.display(),
                bin.display()
            );
            log_line(&msg);
        }
        Some(found) => log_line(&format!(
            "自检：{} → ante {found}；antex 编译于 ante-sdk {built}，同一版本系列（协议按系列走）\n\
             self-check: {} → ante {found}; antex built against ante-sdk {built} — same version series (the protocol follows the series)",
            bin.display(),
            bin.display()
        )),
        None => log_line(&format!(
            "自检：{} --version 没给出可用版本号，无法核对协议版本（编译用的 ante-sdk {built}）\n\
             self-check: {} --version gave no usable version, so the protocol version cannot be checked (built against ante-sdk {built})",
            bin.display(),
            bin.display()
        )),
    }
}

/// Ante's own version and the `ante-sdk` it ships do not move in lockstep —
/// 0.2.8 ships `ante-sdk` 0.2.7 — and the protocol only changes between release
/// series, so compare the first two components and let the patch digit drift.
/// Anything unparsable counts as a mismatch: the warning is the safe answer.
fn same_series(left: &str, right: &str) -> bool {
    fn series(version: &str) -> Option<(&str, &str)> {
        let mut parts = version.split('.');
        Some((parts.next()?, parts.next()?))
    }
    matches!((series(left), series(right)), (Some(a), Some(b)) if a == b)
}

/// `ante --version` → `ante 0.2.5` → `0.2.5`.
async fn ante_version(bin: &std::path::Path) -> Option<String> {
    let out = tokio::process::Command::new(bin)
        .env("ANTE_TELEMETRY", "off")
        .arg("--version")
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().last().map(str::to_string)
}

/// Upstream plugins that front features Ante has no side for: VCS/diff, usage
/// stats, the opencode plugin system, `/btw`, the sidebar's MCP card. The client
/// takes `plugins` as an ordered list where an `-opencode.<id>` entry turns a
/// builtin off (`tui/plugin/context.tsx`), matching by exact id or `<prefix>.*`.
const DISABLED_PLUGINS: &[&str] = &["-opencode.diffs", "-opencode.plugins", "-opencode.btw"];
// `-opencode.stats` is gone from this list: `/stats` is served now, off Ante's own
// session summaries (`/api/experimental/session/stats`).
// `-opencode.sidebar.mcp` is gone too (2026-10-22): Ante announces its MCP servers
// and their tools, so the sidebar card and `/mcps` draw real data. It renders
// nothing while the list is empty, so a session with no servers is unchanged.

/// Binds that ship live for commands with nothing behind them
/// (`tui/config/keybind.ts`: `<leader>t`, `ctrl+b`). The command blacklist in
/// the keymap patch only keeps them out of the palette — the keys still fire
/// without this. `session.export` left this list: `/export` and `/copy` read the
/// shim's own export endpoint, so `<leader>x` is a working key again.
/// `session.undo`/`session.redo` left it too (2026-10-22): Ante can rewind a
/// conversation, so `/undo` and `/redo` reach the shim's revert routes.
const DEAD_KEYBINDS: &[&str] = &[
    "session.background",
    "terminal.toggle",
    "terminal.select",
    "terminal.close",
];

/// The client's own config has three answers we do not want: image previews off,
/// session tabs on (`tabs.mode` absent → `auto` → on), and live entries/keys for
/// commands with nothing behind them. The client rewrites `cli.json` wholesale,
/// so a key that is not in memory is gone with it, and an unreadable file counts
/// as an empty one — either way the defaults come back (2026-10-01: previews
/// vanished after a rewrite, tabs came back while the file was momentarily
/// missing, the `-opencode.*` list was gone too). The client reads
/// `OPENCODE_CLI_CONFIG_CONTENT` and merges it **over** the file
/// (`cli/config/config.ts`), so filling in just the keys the file leaves unsaid
/// is the durable fix: nothing the file does can flip them again.
fn client_config_override(file: Option<&str>, env_set: bool) -> Option<String> {
    if env_set {
        return None;
    }
    // Unreadable or hand-edited JSONC counts as no opinion — the injection is
    // additive, so the worst case is the same two defaults we started from.
    let config: Option<Value> = file.and_then(|text| serde_json::from_str(text).ok());
    fn said<'a>(config: Option<&'a Value>, keys: &[&str]) -> bool {
        let mut node = match config {
            Some(node) => node,
            None => return false,
        };
        for key in keys {
            match node.get(key) {
                Some(next) => node = next,
                None => return false,
            }
        }
        true
    }
    let mut fill = json!({});
    if !said(config.as_ref(), &["tabs", "mode"]) {
        fill["tabs"] = json!({ "mode": "off" });
    }
    for section in ["session", "prompt"] {
        if !said(config.as_ref(), &[section, "image_preview"]) {
            fill[section] = json!({ "image_preview": true });
        }
    }
    // `plugins` and `keybinds` are the "hide what Ante cannot serve" layers, and
    // both were dropped from this file once already, so pin them here too.
    let mut plugins: Vec<Value> = config
        .as_ref()
        .and_then(|config| config.get("plugins"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let carried = plugins.len();
    for entry in DISABLED_PLUGINS {
        if !plugins.iter().any(|existing| existing.as_str() == Some(entry)) {
            plugins.push(json!(entry));
        }
    }
    // The merge replaces arrays instead of appending to them, so the file's own
    // entries only survive because they were carried into this list by hand.
    if plugins.len() > carried {
        fill["plugins"] = json!(plugins);
    }
    let mut keybinds = serde_json::Map::new();
    for key in DEAD_KEYBINDS {
        if !said(config.as_ref(), &["keybinds", key]) {
            keybinds.insert((*key).to_string(), json!("none"));
        }
    }
    if !keybinds.is_empty() {
        fill["keybinds"] = Value::Object(keybinds);
    }
    if fill.as_object().is_some_and(serde_json::Map::is_empty) {
        return None;
    }
    Some(fill.to_string())
}

/// Where the client's `cli.json` lives, resolved the way the client resolves it:
/// `OPENCODE_CONFIG_DIR` **is** the config directory (the client hands it
/// straight to `Global.Path.config`), while the XDG/HOME fallbacks name its
/// parent. Reading a different file is not harmless — a miss looks like "no
/// opinion", which costs the file's own entries.
fn client_config_path(getenv: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    if let Some(dir) = getenv("OPENCODE_CONFIG_DIR") {
        return Some(std::path::PathBuf::from(dir).join("cli.json"));
    }
    getenv("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| getenv("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))
        .map(|base| base.join("opencode").join("cli.json"))
}

/// `client_config_override` against the real filesystem.
fn client_config_from_disk() -> Option<String> {
    if std::env::var_os("OPENCODE_CLI_CONFIG_CONTENT").is_some() {
        return None;
    }
    let text = client_config_path(|key| std::env::var_os(key))
        .and_then(|file| std::fs::read_to_string(file).ok());
    client_config_override(text.as_deref(), false)
}

/// Pasted images ride in the prompt body as a `data:` URL, and a screenshot's
/// base64 runs to several megabytes — past axum's 2 MB default, which answers
/// 413 `Failed to buffer the request body: length limit exceeded` and reaches
/// the user as a bare "发不出去" with nothing in the log (2026-10-01; small
/// pastes kept working, which is what made it look random). Only the wire limit
/// needs to be generous: `attachments::stage` still caps the decoded bytes at
/// 20 MB and says so in the log.
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// Omarchy's `omarchy-restart-opencode` signals a process named `opencode`.
/// Our client runs as `antex-tui`, so a theme switch would leave every explicit
/// palette colour — the assistant's reply background among them — at the values
/// probed when the TUI started. Omarchy runs `theme-set.d` hooks, and the TUI
/// already turns `SIGUSR2` into a palette re-read, so drop a hook of our own.
const OMARCHY_THEME_HOOK: &str = include_str!("../script/omarchy/theme-set.d/90-antex-tui");

/// Returns whether the hook was written. Best-effort: a missing or read-only
/// Omarchy config must not stop the client from starting.
fn install_omarchy_theme_hook(home: &std::path::Path) -> std::io::Result<bool> {
    if !home.join(".local/share/omarchy").is_dir() {
        return Ok(false);
    }
    let dir = home.join(".config/omarchy/hooks/theme-set.d");
    let path = dir.join("90-antex-tui");
    let unchanged =
        std::fs::read_to_string(&path).is_ok_and(|current| current == OMARCHY_THEME_HOOK);
    if !unchanged {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&path, OMARCHY_THEME_HOOK)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(!unchanged)
}

fn install_omarchy_theme_hook_best_effort() {
    let Some(home) = std::env::var_os("HOME") else { return };
    match install_omarchy_theme_hook(std::path::Path::new(&home)) {
        Ok(true) => log_line("omarchy: 已安装主题切换刷新 hook（90-antex-tui）"),
        Ok(false) => {}
        Err(err) => log_line(&format!("omarchy: 主题切换 hook 装不上：{err}")),
    }
}

/// Which opencode client to hand the terminal to. `~/.local/bin/antex-tui` is
/// **our** build (vendored source + the Ante logo) and wins when present; the
/// stock binary is the fallback.
fn client_executable() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("ANTEX_CLIENT") {
        return std::path::PathBuf::from(path);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let patched = std::path::PathBuf::from(home).join(".local/bin/antex-tui");
        if patched.is_file() {
            return patched;
        }
    }
    for name in ["opencode2", "opencode"] {
        if let Some(path) = std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        }) {
            return path;
        }
    }
    std::path::PathBuf::from("opencode2")
}

/// Herdr integration: the pane's program reporting what it is doing.
///
/// Herdr reads OSC 7501 from the pane's terminal, so the report is written
/// straight to our own tty: no subprocess, no Herdr CLI, and it works for both
/// the Herdr app (whose `herdr-core` reads the escape sequence) and the older
/// TUI. The older route, `herdr pane report-agent "$HERDR_PANE_ID"`, is gone:
/// the app hands out pane ids its own core owns (`wZ:p1`) and the standalone
/// `herdr` binary does not know them, so every report failed silently.
///
/// The shim is the right place for it: it already sees a turn start, end, or
/// stop for approval, so `working` / `idle` / `blocked` needs no guessing at
/// what the TUI happens to be drawing. Outside a Herdr pane (`HERDR_ENV`
/// unset) every call below does nothing. Herdr's built-in detection otherwise
/// sees the *client* — it reports the TUI as `opencode`.
mod herdr {
    use std::fs::OpenOptions;
    use std::io::Write;

    /// What the sidebar shows. The agent is Ante; the TUI is only its face.
    const AGENT: &str = "Ante";

    /// Inside a Herdr pane, the terminal reads status reports off our output.
    pub fn enabled() -> bool {
        std::env::var("HERDR_ENV").ok().as_deref() == Some("1")
    }

    /// One OSC 7501 report: `ESC ] 7501 ; <fields> BEL`. Fields are colon
    /// separated `key=value`; `state` is the only one Herdr requires.
    fn emit(fields: &[(&str, String)]) {
        if !enabled() {
            return;
        }
        let mut payload = String::new();
        for (key, value) in fields {
            if value.is_empty() {
                continue;
            }
            // The terminal drops a report carrying control characters, so a
            // message with a newline is flattened rather than losing the state.
            let clean: String = value
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            if !payload.is_empty() {
                payload.push(':');
            }
            payload.push_str(key);
            payload.push('=');
            payload.push_str(clean.trim());
        }
        if payload.is_empty() {
            return;
        }
        // Our own tty, not stdout: the TUI owns stdout, and a copy of the
        // report would land in the drawing area.
        let Ok(mut tty) = OpenOptions::new().write(true).open("/dev/tty") else {
            return;
        };
        let _ = tty.write_all(format!("\x1b]7501;{payload}\x07").as_bytes());
        let _ = tty.flush();
    }

    /// `state` is one of `idle`, `working`, `done`, `blocked`, `error`.
    /// `message` explains a block; `session` is Ante's id for the conversation.
    pub fn report(state: &str, message: Option<&str>, session: Option<&str>) {
        let mut fields: Vec<(&str, String)> = vec![
            ("app", AGENT.to_string()),
            ("state", state.to_string()),
        ];
        if let Some(message) = message {
            fields.push(("msg", message.to_string()));
        }
        if let Some(session) = session {
            fields.push(("session", session.to_string()));
        }
        emit(&fields);
    }

    /// Hand the pane back on the way out, so the sidebar does not keep a state
    /// for a program that is gone.
    pub async fn release() {
        emit(&[("state", "idle".to_string())]);
    }
}

/// Dial Ante. Success is transport-level — the child spawned, or the socket
/// dialed — so a host that dies on startup only shows up as a stream that
/// closes immediately, which the caller's backoff handles.
async fn connect_ante() -> Result<ante_sdk::Client, String> {
    let endpoint: ante_sdk::Endpoint = "stdio".parse().map_err(|err| format!("cannot parse the endpoint: {err}"))?;
    let bin = ante_executable();
    let mut options = ConnectOptions::default();
    options.executable = bin.clone();
    // Ante's telemetry is opt-out and on by default. antex is local plumbing,
    // not a telemetry client: force the switch on the host we spawn so neither
    // an inherited ANTE_TELEMETRY=on nor a launcher without the variable can
    // turn it back on. This is the process that would actually export.
    options.env.insert("ANTE_TELEMETRY".to_string(), "off".to_string());
    connect(endpoint, options).await.map_err(|err| {
        format!(
            "could not connect: {err}\n  ante = {}; antex built against ante-sdk {}",
            bin.map(|p| p.display().to_string()).unwrap_or_else(|| "(not found)".into()),
            env!("ANTE_SDK_VERSION"),
        )
    })
}

/// Keep Ante attached: connect, pump its events, and when the stream ends,
/// reconnect with backoff and pick the conversation back up.
///
/// It used to connect once and let the link die quietly — the interface stayed
/// up, `health` said `healthy`, and every later prompt went nowhere. The shim
/// cannot keep Ante alive, but it can say what happened and come back.
async fn spawn_ante(store: Store) {
    let mut failures: u32 = 0;
    while !store.closed.load(std::sync::atomic::Ordering::Relaxed) {
        let started = std::time::Instant::now();
        // 短句给界面和 `health`，细节给日志：一条断线说明塞进转录行里没人看。
        let (reason, detail) = match connect_ante().await {
            Ok(client) => {
                let (ops, rx) = client.into_parts();
                *store.ante.ops.lock().await = Some(ops);
                store.ante.link_up();
                log_line("ante: 已连接，开始转发事件");
                // Ante is up and waiting for input; that is what `idle` means
                // here. The session id lands with the first state change inside
                // a session.
                herdr::report("idle", None, None);
                // Anything the client queued while we were down goes out now —
                // a prompt typed during the outage is held, not dropped.
                flush_after_reconnect(&store).await;
                // A panic inside the pump used to skip every cleanup step
                // below, leaving the link reported as Up with no reader. Catch
                // it here so the reconnect loop always runs.
                let reason = match futures::FutureExt::catch_unwind(
                    std::panic::AssertUnwindSafe(pump_events(&store, rx)),
                )
                .await
                {
                    Ok(reason) => reason,
                    Err(_) => "the event pump panicked".to_string(),
                };

                (reason.clone(), reason)
            }
            Err(err) => ("cannot reach Ante".to_string(), err),
        };
        // The connection is gone. Drop the handle first: it is what makes a
        // later prompt take the "not connected" path instead of sending into a
        // dead pipe, and dropping the last `OpSender` closes the child's stdin,
        // which is how it learns to exit.
        *store.ante.ops.lock().await = None;
        // An input Ante echoed but no step consumed must go back to the queue
        // before the link state is forgotten. Leaving it in `acked` let the next
        // connection's first step mark it delivered without ever reading it.
        if let Some(session) = store.ante.live_id() {
            let acked = store.take_acked(&session);
            if !acked.is_empty() {
                let count = requeue_unread_steers(&store, &session, acked);
                log_line(&format!("ante: 断线时把 {count} 条未读 prompt 放回队列"));
            }
        }
        store.ante.forget_link_state();
        // 一连好过 5 秒的就算了结，退避从第一次重来（多数情况是主机刚被人
        // 重启）；紧接着又断才算「一直在失败」，退避才往上走。
        failures = if started.elapsed() >= LINK_HEALTHY { 0 } else { failures } + 1;
        store.ante.link_down(reason, failures);
        let delay = reconnect_delay(failures);
        log_line(&format!("ante: {detail}；{delay}s 后重连（第 {failures} 次）"));
        herdr::report("blocked", Some(&detail), None);
        if store.closed.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs_f32(delay)).await;
    }
    let _ = store.exited.send(true);
}

/// 重连之后把掉线期间排队的消息交出去。交之前会先把连接切回那条会话，所以
/// 这一步顺带把「会话回来了」做了；没有排队的消息就什么都不做——不为恢复而
/// 恢复，Ante 那份历史重放留给下一条真消息去挡（见 [`attach_session`]）。
async fn flush_after_reconnect(store: &Store) {
    let viewed = store
        .session
        .clone()
        .or_else(|| store.ante.active.lock().ok().and_then(|slot| slot.clone()));
    let mut sessions: Vec<String> = if let Some(only) = &store.session {
        vec![only.clone()]
    } else {
        let mut queued: Vec<String> = store
            .pending
            .lock()
            .map(|queues| {
                queues.iter().filter(|(_, queue)| !queue.is_empty()).map(|(id, _)| id.clone()).collect()
            })
            .unwrap_or_default();
        // Sessions with their own Ante connection are not the shared
        // connection's to flush; otherwise a runtime's queue would be attached
        // to the wrong Ante process on a reconnect.
        queued.retain(|id| store.existing_runtime(id).is_none());
        queued
    };
    // 用户正看着的那条先来：它多半就是刚断掉的那条。
    sessions.sort_by_key(|id| Some(id) == viewed.as_ref());
    for session in sessions {
        if flush_queue(store, &session).await {
            break;
        }
    }
}

/// Point the live connection at `id`: resume its archive when Ante has one on
/// disk, otherwise start a fresh session with the client's chosen model.
///
/// `expect` is the op id of the `UserInput` that follows, and `inbox` the prompt
/// it carries: a resume hands the whole conversation back, and the replay guard
/// drops that until the turn that op starts shows up — including the echo that
/// would acknowledge the prompt, so the guard carries it instead. Both the prompt
/// route and the reconnect path go through here, so a conversation survives the
/// backend dying.
async fn attach_session(
    store: &Store,
    ops: &OpSender,
    id: &str,
    mode: PermissionMode,
    expect: &Id,
    inbox: &str,
    kind: ReplayKind,
) {
    // The event pump resolves every event through `active`, so point it at the
    // session being attached before the resume/start goes out. The replay that
    // follows is this session's history, and after a switch it must not be
    // filed under the one that was live before. Callers only arrive here when
    // the old turn is over (or there is no live turn); `session_prompt` queues
    // instead of switching while Ante is busy.
    // Every id that reaches the connection is normalized first: the client id
    // and Ante's archive id are two names for one conversation, and mixing them
    // here is what made a prompt look like a switch to another session.
    let id = store.canonical_session(id);
    if let Ok(mut active) = store.ante.active.lock() {
        *active = Some(id.clone());
    }
    let id = id.as_str();
    // The client's id and Ante's archive name are not the same thing, so the
    // archive is looked up by mapping, not by guessing.
    let known = store.ante.archive_of(id);
    let archive = store.ante.resumable_archive_of(id).and_then(|archive| archive.parse::<Id>().ok());
    match archive {
        Some(session_id) => {
            store.ante.expect_turn(ReplayArm {
                kind,
                turn: expect.to_string(),
                session: id.to_string(),
                inbox: inbox.to_string(),
                armed: std::time::Instant::now(),
            });
            let op = Op::ResumeSession {
                session_id,
                unattended: false,
                terminal: false,
                // The snapshot pins the tool set, so no filters are needed; the
                // permission mode is not always pinned, and 0.3.5 accepts it here.
                tools: None,
                include_tools: None,
                exclude_tools: None,
                credential: None,
                permission_mode: Some(mode),
                max_steps_per_turn: None,
            };
            if let Err(err) = ops.send(ante_sdk::protocol::op_msg(op)).await {
                log_line(&format!("ante: 恢复会话 {id} 发送失败：{err}"));
            }
            log_line(&format!("ante: 切到旧会话 {id}（ResumeSession）"));
        }
        None => {
            // An archive is there and Ante still cannot open it — the turn that
            // was writing it was killed — so this starts a new conversation
            // under the client's id. Say so; the alternative is a reply that
            // quietly ignores everything above it.
            if known.is_some() {
                announce_unresumed(store, id);
            }
            // The client does not always name a model, and the compiled
            // placeholder is in nobody's catalog — starting on it fails the
            // first turn with a provider error while the picker shows the right
            // pair. Fall back to the chain the picker reads (`active_model`:
            // Ante's own settings.json, then `ANTEX_*`, then the placeholder),
            // so what the TUI displays and what Ante runs are the same thing.
            let chosen = store.ante.model.lock().ok().and_then(|slot| slot.clone());
            let (provider, model) = chosen.unwrap_or_else(active_model);
            // The effort comes along here, not only on a later `SessionUpdate`:
            // the client commits its model *and* variant before the first prompt,
            // but there is no live session yet for that switch to reach, so this
            // is the only place the first turn's effort can be set.
            let effort = store
                .ante
                .effort
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .and_then(|variant| effort_for_variant(Some(&variant)));
            let request = SessionRequest {
                permission_mode: Some(mode),
                provider: Some(provider),
                model: Some(model),
                effort,
                // The mobile new-session sheet's folder choice. Ante fixes this
                // at start; a session resumed from disk keeps its own cwd.
                cwd: store.dir_for(id).map(std::path::PathBuf::from),
                // Ante 0.3's default set is Bash/Read/Write/Edit/Glob/Grep/
                // WebFetch/Agent/AskUser — `TodoWrite` is not in it, so a
                // session started without this never offers the model a todo
                // list and the client's `Todo` sidebar block has nothing to
                // read. The tool exists in the binary and accepts the same
                // `{todos:[…]}` shape the client parses; this just asks for it.
                include_tools: Some(vec!["TodoWrite".to_string()]),
                ..Default::default()
            };
            if let Err(err) = ops.send(ante_sdk::protocol::op_msg(Op::StartSession(request))).await {
                log_line(&format!("ante: 新建会话发送失败：{err}"));
            }
        }
    }
    // Resume resolves the permission mode from the host's own settings, so the
    // TUI's `shift+tab` choice has to be put back on the session explicitly.
    //
    // The effort rides along for the same reason, and it has to be *this*
    // session's level: resuming drops Ante's in-memory level, and the picker
    // shows the level the session ran at last time. Leaving it out let the two
    // drift — the TUI said one level, the turn ran at another. A session with
    // nothing on record is left alone so Ante keeps its own default.
    let resumed_effort = effort_for_variant(Some(&session_variant(id, &effort_model(store, id))));
    let mut update = SessionUpdate { permission_mode: Some(mode), ..Default::default() };
    if resumed_effort.is_some() {
        // `SessionUpdate` carries effort as part of the model spec; a bare effort
        // with no model id would be rejected as a half-filled switch.
        update.model = Some(ante_sdk::protocol::ModelUpdate {
            id: effort_model(store, id),
            effort: resumed_effort,
        });
    }
    let _ = ops.send(ante_sdk::protocol::op_msg(Op::UpdateSession(update))).await;
    if let Ok(mut live) = store.ante.live.lock() {
        *live = Some(id.to_string());
    }
}

/// The model a session ran, for looking up its saved level. Falls back to the
/// one Ante is configured on when the session has no summary of its own.
fn effort_model(store: &Store, id: &str) -> String {
    let archive = store.ante.archive_of(id).unwrap_or_else(|| id.to_string());
    session_meta(&archive).map(|meta| meta_model(&meta).1).unwrap_or_else(|| store.current_model().1)
}

/// The permission mode this session should run with: an explicit
/// `SHIM_PERMISSION_MODE` wins (debugging), otherwise it follows the agent the
/// client picked.
fn current_permission_mode(store: &Store, session: &str) -> PermissionMode {
    match std::env::var("SHIM_PERMISSION_MODE").as_deref() {
        Ok("strict") => return PermissionMode::Strict,
        Ok("yolo") => return PermissionMode::Yolo,
        Ok("auto") => return PermissionMode::Auto,
        _ => {}
    }
    let key = store.canonical_session(session);
    let agent = store.agent_for(&key);
    permission_mode_for(&agent)
}

/// Put "the backend is gone" in front of the user, in the place they are
/// already looking.
fn announce_offline(store: &Store, session: &str, reason: &str, open_message: Option<&str>) {
    // The throttled row is cosmetic; the phase is authoritative and must settle
    // even when a second outage notice is suppressed.
    store.ante.set_execution(
        session,
        ExecutionPhase::Failed,
        None,
        Some(reason.to_string()),
    );
    if !store.ante.notice_due(OFFLINE_NOTICE_FLOOR) {
        return;
    }
    publish_failure(
        store,
        session,
        json!({
            "type": "ante_disconnected",
            "message": format!(
                "The connection to the Ante backend dropped ({reason}). antex is reconnecting automatically; queued messages will go out afterwards."
            ),
        }),
        open_message,
    );
}

/// The conversation cannot be picked back up, so it restarts. Said out loud,
/// because the transcript in front of the user still shows the old one and a
/// model that has forgotten it is not something to discover from a reply that
/// no longer fits.
fn announce_unresumed(store: &Store, session: &str) {
    publish_failure(
        store,
        session,
        json!({
            "type": "session_unresumed",
            "message": "Ante cannot reopen this session (the last turn was killed before its archive was written), so the previous stretch cannot be picked back up. Messages queued while offline are still here; the next one opens a new session and takes them along.",
        }),
        None,
    );
}

/// A failure in the transcript, plus the events that put the session back to
/// idle: without them the client keeps its spinner up, and it ignores a failure
/// for a message it never saw start. `open_message` is the assistant row a dead
/// turn left open — failing *that* row is better than appending another one —
/// and `None` opens a row to fail.
fn publish_failure(store: &Store, session: &str, error: Value, open_message: Option<&str>) {
    let message_id = match open_message {
        Some(message_id) => message_id.to_string(),
        None => {
            let id = format!("msg_offline_{}", now_ms());
            let (provider, model) = store.current_model();
            store.publish_durable(
                "session.step.started",
                json!({
                    "sessionID": session,
                    "assistantMessageID": id,
                    "agent": reported_agent(),
                    "model": { "id": model, "providerID": provider },
                    "started": now_ms(),
                }),
                session,
            );
            id
        }
    };
    store.publish_durable(
        "session.step.failed",
        json!({
            "sessionID": session,
            "assistantMessageID": message_id,
            "error": error,
            "executed": false,
        }),
        session,
    );
    // Also the thing that puts the session back to idle: without it the TUI
    // keeps its spinner up for a turn that will never end.
    store.publish_durable(
        "session.execution.failed",
        json!({ "sessionID": session, "error": error }),
        session,
    );
}

/// Ante's events, translated into opencode's. Returns why the stream ended —
/// Ante exited, or it dropped us.
async fn pump_events(store: &Store, mut rx: EventReceiver) -> String {
    let mut goodbye = false;
    // A turn is made of steps (one model call each): Ante starts a step, may
    // call tools, then starts another. opencode models each step as its own
    // assistant message, so the step is opened lazily on its first content
    // event and closed once a tool ends. The message id is derived from the turn
    // and the step, not minted: a transcript read back from Ante's log names the
    // same steps the same way, and opencode reconciles a fetched transcript by id.
    let mut turn = String::from("turn");
    let mut steps = 0u32;
    let mut message_id = String::new();
    let mut step_open = false;
    let mut text_started = false;
    let mut reasoning_open = false;
    // The thinking seen so far, so the block can be closed the moment the
    // answer starts. Ante's own `Thinking` aggregate only lands at the end of
    // the step, which left the row spinning through the whole reply.
    let mut reasoning_text = String::new();
    // Part identity in the client's row layer: `text:{ordinal}` addresses the
    // Nth text part of the message (`rows.ts`'s `resolvePart`), so an ordinal
    // belongs to a *part*, never to a delta — one per delta had the client
    // mint a row per token and then fail to resolve it.
    let mut text_part = 0u32;
    let mut text_ordinal = 0u32;
    let mut reasoning_part = 0u32;
    let mut reasoning_ordinal = 0u32;
    // One step == one model call, and the step is what the client hangs a
    // duration on. Ante describes a call as `[thinking] [answer] usage [tools …]`:
    // the usage lands *before* the tools the call asked for, and a call that only
    // asked for tools arrives as `usage [tools …]` with no content to open a step
    // at all.
    //
    // So a step takes its call's numbers when they land (`step_tokens`; the first
    // usage wins, because a subagent reports its own usage on this stream and
    // those arrive later, while its `Agent` tool holds the parent's step open),
    // and is marked `streamed` at that same moment. The client sums those marks
    // into its tok/s and needs one on *every* step, so a usage that had no step
    // yet waits in `pending_usage` for the tool that opens one.
    let mut step_tokens: Option<(u32, u32, u32, u32)> = None;
    let mut streamed_sent = false;
    let mut pending_usage: Option<(u32, u32, u32, u32)> = None;
    // Tool calls still running in this step: a call may ask for several at once,
    // and the step is not over until the last one is back.
    let mut open_tools = 0u32;
    // When the step now being written had its model call dispatched: the turn's
    // start, or the moment the previous step's last tool returned. Ante announces
    // a step's thinking and answer only once the call is *done* (its deltas are
    // not persisted, and the aggregates land in the same tick as the usage), so
    // the content's own timestamp is the end of the call, not its beginning.
    // Anchoring `started` here is what makes the client's `streamed - created` the
    // call's own generation time instead of 0 — the same thing the real server
    // reports `started` for (dispatch, before waiting on the provider).
    let mut step_anchor = now_ms();
    // The session Herdr was last told about, so a switch is reported once.
    let mut herdr_session: Option<String> = None;
    // Which session each turn belongs to. The pump resets its step state on
    // `TurnStart`, so a prompt may only switch the live session after the old
    // turn's `TurnEnd` has been handled. This map is the defensive half: a
    // `TurnEnd` that arrives after `active` moved must still close the session
    // that started the turn, not the one the client just opened.
    let mut turn_sessions: HashMap<String, String> = HashMap::new();

    while let Some(msg) = rx.recv().await {
        trace_ante(&msg.event);
        // A resume hands the whole persisted conversation back; the client
        // already fetched that history, so rendering it again would double it.
        let unresumed = match store.ante.dropping(&msg.event, msg.parent.as_ref().map(|id| id.to_string()).as_deref()) {
            Replay::Replay => continue,
            Replay::Pass => false,
            Replay::Unresumed => true,
            // Our own turn, which is the prompt we handed over being read: the
            // echo that would have said so was swallowed with the replay, so the
            // guard says it instead. The step boundary publishes `delivered`.
            Replay::Ours { session, inbox } => {
                log_line(&format!("ante: 消息 {inbox} 随恢复的回合被收下（回显被重放吞了）"));
                // The prompt's `message.updated` went out when it was accepted,
                // while the client was reconnecting to switch sessions; a cold
                // stream does not replay the ring, and the replayed echo is
                // dropped as history. Put the user's own row back on the live
                // stream here — after this the turn's first step follows, and
                // the client would otherwise show only the answer.
                store.republish_handed(&session, &inbox);
                store.ack_handed(&session, &inbox);
                false
            }
        };
        let Some(active_session) = store.ante.active.lock().ok().and_then(|s| s.clone()) else {
            continue;
        };
        // A turn names itself on both ends. If its `TurnStart` was seen under
        // one session and `active` has since moved, the end — and the pause or
        // resume in between — still belongs to the session that started the
        // turn; filing it under the new one leaves the old session's client
        // spinner up forever and can strand the new one in Waiting.
        let session = match &msg.event {
            Evt::TurnEnd { turn_id, .. } => {
                let key = turn_id.to_string();
                turn_sessions.remove(&key).unwrap_or(active_session)
            }
            Evt::TurnPause { turn_id, .. } | Evt::TurnResume { turn_id } => {
                let key = turn_id.to_string();
                turn_sessions.get(&key).cloned().unwrap_or(active_session)
            }
            _ => active_session,
        };
        // Ante 0.4.1 has no dedicated retry event; a provider retry is only a
        // notice. If one was recorded, the first real step content means the
        // retry worked, so put the status back to running before that content
        // reaches the client. The mobile client has no retrying label, but the
        // REST status (`/api/session/active`) is at least honest while it waits.
        if store.ante.execution(&session).phase == ExecutionPhase::Retrying
            && matches!(
                &msg.event,
                Evt::ThinkingDelta(_)
                    | Evt::Thinking(_)
                    | Evt::MessageDelta(_)
                    | Evt::AgentMessage(_)
                    | Evt::ToolStart(_)
                    | Evt::ToolUpdate(_)
                    | Evt::ToolEnd(_)
            )
        {
            let prior = store.ante.execution(&session);
            store.ante.set_execution(&session, ExecutionPhase::Running, prior.turn, prior.detail);
        }
        // The session this connection was switching to never opened, so the
        // prompts the flush just handed over went to a session that does not
        // exist: `Op::UserInput` is answered with `session not initialized` and
        // the text is dropped. Take them back, and say what happened — the next
        // prompt starts a new conversation, which is not something to find out
        // from a history that quietly stops matching.
        if unresumed {
            store.requeue_undelivered(&session);
            announce_unresumed(store, &session);
        }
        // A switch to another session is worth telling Herdr about on its own:
        // otherwise it only learns the id when a turn happens to run. `idle`
        // is right, because the point of a switch is to sit ready for input.
        if herdr_session.as_deref() != Some(session.as_str()) {
            herdr_session = Some(session.clone());
            herdr::report("idle", None, Some(&session));
        }
        // Open a step (a new assistant message) on demand.
        macro_rules! ensure_step {
            () => {
                if !step_open {
                    step_open = true;
                    text_started = false;
                    reasoning_open = false;
                    reasoning_text.clear();
                    text_part = 0;
                    reasoning_part = 0;
                    streamed_sent = false;
                    open_tools = 0;
                    // A usage published just before this step's tools belongs to
                    // this step: that call asked for the tools and nothing else.
                    step_tokens = pending_usage.take();
                    steps += 1;
                    message_id = step_message_id(&turn, steps);
                    let (provider, model) = store
                        .ante
                        .model
                        .lock()
                        .ok()
                        .and_then(|slot| slot.clone())
                        .unwrap_or_else(|| active_model());
                    // A step is the boundary Ante folds accepted prompts into, so
                    // anything it took before this one is being read now. Send
                    // `delivered` **before** `step.started`: the client answers it by
                    // moving that prompt to the end of the transcript, and the step
                    // appends the assistant message right after it. The other order
                    // prints the reply above the prompt it answers.
                    let acked = store.take_acked(&session);
                    for inbox_id in &acked {
                        log_line(&format!("ante: 消息 {inbox_id} 送达（模型开始读）"));
                        store.mark_delivered(inbox_id);
                        store.forget_pending(&session, inbox_id);
                        store.publish_durable(
                            "session.inbox.delivered",
                            json!({ "inboxID": inbox_id.as_str(), "sessionID": session }),
                            &session,
                        );
                    }
                    store.publish_durable(
                        "session.step.started",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "agent": reported_agent(),
                            "model": { "id": model, "providerID": provider },
                            // The call's dispatch time, not the moment its content
                            // showed up: the client derives the row's duration from
                            // `streamed - created`, and both markers are published
                            // at the step's end.
                            "started": step_anchor,
                        }),
                        &session,
                    );
                }
            };
        }
        // Publish the step's `streamed` marker, once per step. The client folds
        // this marker into `time.streamed` and needs it on *every* step of a turn
        // -- one step missing it and the whole turn's tok/s disappears (its check
        // is `durations.length !== steps.length`).
        macro_rules! mark_streamed {
            () => {
                if step_open && !streamed_sent {
                    streamed_sent = true;
                    store.publish_durable(
                        "session.step.streamed",
                        json!({ "sessionID": session, "assistantMessageID": message_id }),
                        &session,
                    );
                }
            };
        }
        // The real server sends the complete thinking block once (`reasoning.ended`
        // carries the text); Ante streams deltas and only repeats the whole block
        // when the step is over. Closing the block ourselves at the boundary keeps
        // the canonical order `reasoning.ended` → `text.started`: the row settles
        // into `Thought · Ns` as the answer starts, not seconds later.
        macro_rules! open_reasoning {
            () => {
                if !reasoning_open {
                    reasoning_open = true;
                    reasoning_ordinal = reasoning_part;
                    reasoning_part += 1;
                    store.publish_durable(
                        "session.reasoning.started",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "ordinal": reasoning_ordinal,
                        }),
                        &session,
                    );
                }
            };
        }
        macro_rules! close_reasoning {
            () => {
                if reasoning_open {
                    reasoning_open = false;
                    store.publish_durable(
                        "session.reasoning.ended",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "ordinal": reasoning_ordinal,
                            "text": std::mem::take(&mut reasoning_text),
                        }),
                        &session,
                    );
                }
            };
        }
        // End the step. Ante announces a step's usage (and its content) only once
        // its model call is done, so by the time its tools have settled the shim
        // has both the duration and the token count -- the two numbers the
        // client's tok/s is built from. `finish` distinguishes a call that asked
        // for tools from the one that answered: the client hangs its footer (the
        // row's `· N tok/s`) only on the latter, which is what keeps a multi-step
        // turn from printing one footer per step.
        //
        // The marker is forced out here too: a step can close without ever having
        // seen a usage of its own (an interrupted call, a tool-only call whose
        // usage went elsewhere), and one step missing the marker costs the *whole
        // turn* its tok/s. Such a step contributes 0 to the client's sum either
        // way, so this only keeps the rest of the turn on.
        macro_rules! close_step {
            ($finish:expr) => {
                if step_open {
                    close_reasoning!();
                    mark_streamed!();
                    let (input, output, read, write) = step_tokens.unwrap_or((0, 0, 0, 0));
                    store.publish_durable(
                        "session.step.ended",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "finish": $finish,
                            "cost": 0,
                            "tokens": tokens_json_cached(input, output, read, write),
                        }),
                        &session,
                    );
                    step_open = false;
                    step_tokens = None;
                }
            };
        }
        match msg.event {
            // The client named its session; Ante named the archive it writes to.
            // This is the one event that carries Ante's id, so remember the pair
            // while the client's id is the active one.
            Evt::SessionStart(info) => {
                store.ante.remember_skills(&info.skills);
                // A new session starts its own MCP set: whatever the last one
                // announced would otherwise be shown as this one's until the
                // first refresh lands.
                store.ante.remember_mcp(&[]);
                if let Some(client) = store.ante.active.lock().ok().and_then(|slot| slot.clone()) {
                    let archive = info.session_id.to_string();
                    if archive != client {
                        log_line(&format!("ante: 会话 {client} 的存档是 {archive}"));
                        store.ante.remember_archive(&client, archive.clone());
                        store.remember_runtime_alias(&client, &archive);
                        // The index lands now; the sidecar waits for Ante to
                        // create the archive directory, which has not happened
                        // at SessionStart.
                        write_client_index(&archive, &client);
                        write_client_id(&archive, &client);
                    }
                    // What the session actually runs, effort included. A restored
                    // conversation never passed through the create route, so this
                    // is the only place its model becomes known — and without it
                    // the client's per-prompt re-commit of the same request would
                    // look like a switch. Both levels start equal: nothing has
                    // rounded anything yet.
                    let effort =
                        info.model.effort.map(|effort| effort.as_str()).unwrap_or("default");
                    store.remember_model(
                        &client,
                        info.provider.id.as_str(),
                        &info.model.id,
                        effort,
                        effort,
                    );
                    // A title Ante already has — one set from its own front end, or
                    // by a rename this shim asked for — is what the picker should
                    // read back, so keep the shim's copy in step with it.
                    if let Some(title) = info
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(clean_title)
                    {
                        write_title(&archive, Some(title.as_str()));
                    }
                }
            }
            // Ante echoing a settings change back; for this shim the one that
            // matters is a title, since it is the only field the TUI can set here.
            Evt::SessionUpdated(info) => {
                store.ante.remember_skills(&info.skills);
                let archive = info.session_id.to_string();
                // Ante echoes the *resolved* model back, effort included: a level
                // the provider cannot honour comes home rounded down. That is the
                // authoritative answer, so it replaces what the client asked for
                // — the session list then shows the effort actually in force
                // rather than the one that was requested.
                if let Some(effort) = info.model.effort {
                    let effort = effort.as_str().to_string();
                    if let Ok(mut slot) = store.ante.effort.lock() {
                        *slot = Some(effort.clone());
                    }
                    // The list and `GET /session/{id}` answer from the stored
                    // copy, so the rounding has to land there too: the client
                    // remembers the variant it committed and would otherwise
                    // keep redrawing the level Ante just declined.
                    if let Some(client) = store.ante.active.lock().ok().and_then(|slot| slot.clone())
                        && let Ok(mut sessions) = store.sessions.lock()
                        && let Some(entry) = sessions
                            .iter_mut()
                            .find(|session| session["id"].as_str() == Some(client.as_str()))
                        && let Some(model) = entry.get_mut("model")
                    {
                        model["variant"] = json!(effort);
                    }
                    // The per-session record keeps the *request* untouched and moves
                    // only what is shown. That is what makes a rounded-down level
                    // stop re-announcing itself: the client keeps re-sending `max`,
                    // the guard compares against `max`, and the display still reads
                    // `xhigh` because that is what actually runs.
                    if let Some(client) = store.ante.active.lock().ok().and_then(|slot| slot.clone()) {
                        let provider = info.provider.id.as_str();
                        let model = store
                            .recorded_model(&client)
                            .map(|record| record.model)
                            .unwrap_or_else(|| info.model.id.clone());
                        store.resolve_effort(&client, provider, &model, &effort);
                    }
                }
                if let Some(title) = info
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(clean_title)
                {
                    write_title(&archive, Some(title.as_str()));
                    let client = store
                        .ante
                        .active
                        .lock()
                        .ok()
                        .and_then(|slot| slot.clone())
                        .unwrap_or_else(|| archive.clone());
                    if let Ok(mut sessions) = store.sessions.lock()
                        && let Some(entry) = sessions
                            .iter_mut()
                            .find(|session| session["id"].as_str() == Some(client.as_str()))
                    {
                        entry["title"] = json!(title);
                    }
                    store.publish_durable(
                        "session.renamed",
                        json!({ "sessionID": client, "title": title }),
                        &client,
                    );
                }
            }
            // MCP servers coming online. Ante announces them twice: an empty set
            // at session start, then the real one once warm-up settled. The
            // client only learns of a change from `mcp.status.changed`, which it
            // routes *by location* — publishing it without one is read and
            // dropped silently, so this goes out through `publish_located`.
            Evt::ExtensionRefreshed(refresh) => {
                store.ante.remember_skills(&refresh.skills);
                store.ante.remember_mcp(&refresh.mcp_servers);
                for server in &refresh.mcp_servers {
                    store.publish_located("mcp.status.changed", json!({ "server": server.name }));
                }
            }
            // Ante took an input. It is *not* delivered yet: `Op::UserInput` and
            // `Op::Steer` only offer the text, and the model reads it at the step
            // that starts next — which is when the pump publishes `delivered`.
            // Until then the client keeps the prompt marked as not delivered,
            // which is exactly the question a steered message raises.
            Evt::UserInput(text) => {
                if let Some(inbox_id) = store.ack_text(&session, &text) {
                    log_line(&format!("ante: 消息 {inbox_id} 已被 Ante 收下，等下一步"));
                }
            }
            Evt::TurnStart { turn_id } => {
                turn = turn_id.to_string();
                turn_sessions.insert(turn.clone(), session.clone());
                store.ante.set_execution(
                    &session,
                    ExecutionPhase::Running,
                    Some(turn.clone()),
                    None,
                );
                // Which prompt started this turn decides whether `/undo` can name
                // it later. Ante reports the turn's id, not the message's, and the
                // two are unrelated strings — so the pair is recorded here, where
                // both are known.
                if let Some(inbox) = store.ante.take_pending_turn(&turn) {
                    store.ante.remember_turn(&session, &turn, &inbox);
                }
                steps = 0;
                step_open = false;
                step_tokens = None;
                streamed_sent = false;
                pending_usage = None;
                open_tools = 0;
                // Nothing has run yet, so the first call is dispatched now.
                step_anchor = now_ms();
                store.ante.set_busy(true);
                herdr::report("working", None, Some(&session));
                store.publish_durable(
                    "session.execution.started",
                    json!({ "sessionID": session }),
                    &session,
                );
            }
            Evt::ThinkingDelta(delta) => {
                ensure_step!();
                open_reasoning!();
                reasoning_text.push_str(&delta);
                store.publish(
                    "session.reasoning.delta",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "ordinal": reasoning_ordinal,
                        "delta": delta,
                    }),
                );
            }
            Evt::Thinking(text) => {
                // A non-streaming block still has to reach the client (that is the
                // canonical shape: one `reasoning.ended` carrying the text). A
                // streamed one was already closed above, in which case this late
                // copy is only a duplicate — and opening a second reasoning part
                // for it would show the same thinking twice.
                if !text.trim().is_empty() && reasoning_part == 0 {
                    ensure_step!();
                    open_reasoning!();
                    reasoning_text = text;
                }
                close_reasoning!();
            }
            Evt::MessageDelta(delta) => {
                ensure_step!();
                // Thinking is over the moment the answer starts.
                close_reasoning!();
                if !text_started {
                    text_started = true;
                    text_ordinal = text_part;
                    text_part += 1;
                    store.publish_durable(
                        "session.text.started",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "ordinal": text_ordinal,
                        }),
                        &session,
                    );
                }
                store.publish(
                    "session.text.delta",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "ordinal": text_ordinal,
                        "delta": delta,
                    }),
                );
            }
            Evt::AgentMessage(text) => {
                ensure_step!();
                close_reasoning!();
                store.publish_durable(
                    "session.text.ended",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "ordinal": text_ordinal,
                        "text": text,
                    }),
                    &session,
                );
            }
            Evt::ToolStart(tool) => {
                ensure_step!();
                // A usage that arrived with no step open was this call's: it asked
                // for the tool and produced no text to open a step with, so its
                // numbers are already in `step_tokens` and its marker goes out
                // here -- the client needs one on *every* step of the turn.
                mark_streamed!();
                open_tools += 1;
                close_reasoning!();
                let name = client_tool_name(&tool.name);
                let args = client_tool_args(&tool.name, &tool.args);
                store.publish_durable(
                    "session.tool.input.started",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "id": tool.id,
                        "name": name,
                    }),
                    &session,
                );
                store.publish_durable(
                    "session.tool.input.ended",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "id": tool.id,
                        "text": args.to_string(),
                    }),
                    &session,
                );
                store.publish_durable(
                    "session.tool.called",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "id": tool.id,
                        "executed": false,
                        "input": args,
                    }),
                    &session,
                );
                // The cell can only say "Asked N questions" — the options are the
                // client's form prompt, so the call is mirrored into one. The
                // location has to ride both the event and the form itself: the
                // client's `form.created` branch sits behind a `location` gate,
                // and its `removeForm` keeps any form that carries none.
                if tool.name == "AskUser"
                    && let Some(mut form) = askuser_form(&tool.args, &session, &message_id, &tool.id)
                {
                    form["location"] = loc_plain();
                    store.hold_form(form.clone());
                    store.ante.set_execution(
                        &session,
                        ExecutionPhase::WaitingInput,
                        Some(turn.clone()),
                        Some("Waiting for the user's answer".to_string()),
                    );
                    store.publish_located("form.created", json!({ "form": form }));
                }
            }
            // A line the tool itself said while still running — for an `Agent`
            // call this is the subagent's own output as it arrives. The
            // client's `session.tool.progress` puts it in `state.metadata`,
            // which the subagent cell now renders under its header.
            Evt::ToolUpdate(update) => {
                store.publish(
                    "session.tool.progress",
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "id": update.tool_use_id,
                        "metadata": { "progress": update.message },
                    }),
                );
            }
            Evt::ToolEnd(end) => {
                let failed = !matches!(end.status, ante_sdk::protocol::ToolEndStatus::Completed);
                let text = result_text(&end.result_json);
                let payload = if failed {
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "id": end.tool_use_id,
                        // SessionError.Error is a struct, not a string; a bare
                        // string fails the codec and the whole event is dropped,
                        // which leaves the tool cell spinning forever.
                        "error": { "type": "tool_error", "message": text },
                        "metadata": {},
                        "content": [],
                        "executed": true,
                    })
                } else {
                    json!({
                        "sessionID": session,
                        "assistantMessageID": message_id,
                        "id": end.tool_use_id,
                        "metadata": {},
                        "content": [{ "type": "text", "text": text }],
                        "executed": true,
                    })
                };
                let name = if failed { "session.tool.failed" } else { "session.tool.success" };
                store.publish_durable(name, payload, &session);
                // A question stands only while its call does: answered (the reply
                // came back as the user's message) or overtaken, the prompt goes.
                for form in store.drop_tool_forms(&session, &end.tool_use_id) {
                    store.publish_located("form.cancelled", json!({ "sessionID": session, "id": form }));
                }
                // A call may ask for several tools at once; the step is over when
                // the last one is back, not the first.
                open_tools = open_tools.saturating_sub(1);
                if open_tools == 0 {
                    // Its usage already landed (Ante reports it before the tools
                    // the call asked for), so the step has both numbers.
                    close_step!("tool-calls");
                    // The next call is built on this result, so it is dispatched
                    // from here.
                    step_anchor = now_ms();
                }
            }
            // Ante 0.4.1 folded the old InfoBlockStart/Append pair into one
            // `Info` notice. The no-op compact path ("nothing to compact")
            // arrives here with no id to match on; its headline is the
            // discriminator. A real reduction still comes through
            // CompactStart/CompactEnd, handled below.
            Evt::Info(notice) => {
                if notice.headline.to_ascii_lowercase().contains("nothing to compact") {
                    let reason = store.ante.begin_compaction();
                    let recent = store.ante.last_user.lock().map(|s| s.clone()).unwrap_or_default();
                    store.publish_durable(
                        "session.compaction.started",
                        json!({ "sessionID": session, "reason": reason, "recent": recent }),
                        &session,
                    );
                    let text = notice.to_string();
                    let model_now = store
                        .ante
                        .model
                        .lock()
                        .ok()
                        .and_then(|slot| slot.clone())
                        .unwrap_or_else(active_model);
                    let recent = store.ante.last_user.lock().map(|s| s.clone()).unwrap_or_default();
                    store.publish_durable(
                        "session.compaction.ended",
                        json!({
                            "sessionID": session,
                            "reason": reason,
                            "text": text,
                            "recent": recent,
                            "model": { "id": model_now.1, "providerID": model_now.0 },
                        }),
                        &session,
                    );
                    store.ante.end_compaction();
                } else if looks_like_retry(&notice) {
                    let prior = store.ante.execution(&session);
                    store.ante.set_execution(
                        &session,
                        ExecutionPhase::Retrying,
                        prior.turn,
                        Some(notice.headline.clone()),
                    );
                    log_line(&format!("ante: provider 正在重试（{}）", notice.headline));
                } else {
                    // Other notices are for the log; the old InfoBlock path
                    // did not surface them either.
                    log_line(&format!("ante: {notice}"));
                }
            }
            // Ante compacts for real; mirror it as opencode's compaction events.
            Evt::CompactStart => {
                let reason = store.ante.begin_compaction();
                let recent = store.ante.last_user.lock().map(|s| s.clone()).unwrap_or_default();
                store.publish_durable(
                    "session.compaction.started",
                    json!({ "sessionID": session, "reason": reason, "recent": recent }),
                    &session,
                );
            }
            Evt::CompactEnd { summary } => {
                let reason = store.ante.end_compaction();
                let recent = store.ante.last_user.lock().map(|s| s.clone()).unwrap_or_default();
                let model_now = store
                    .ante
                    .model
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone())
                    .unwrap_or_else(active_model);
                match summary {
                    Some(text) => store.publish_durable(
                        "session.compaction.ended",
                        json!({
                            "sessionID": session,
                            "reason": reason,
                            "text": text,
                            "recent": recent,
                            "model": { "id": model_now.1, "providerID": model_now.0 },
                        }),
                        &session,
                    ),
                    None => store.publish_durable(
                        "session.compaction.failed",
                        json!({
                            "sessionID": session,
                            "reason": reason,
                            "recent": recent,
                            "error": { "type": "compaction_failed", "message": "Ante did not produce a summary" },
                        }),
                        &session,
                    ),
                }
            }
            Evt::UsageUpdate { usage, .. } => {
                // One usage per model call, delivered when the call is done. Ante
                // reports a call as `[thinking] [answer] usage [tools …]`: the
                // usage lands *before* the tools the call asked for, so it belongs
                // to the step those tools are in — the one being written.
                //
                // A subagent reports its own usage on this same stream, landing
                // while its `Agent` tool holds the parent's step open. Those come
                // after the step's own usage, and the check below keeps the first
                // one — the step's own numbers.
                let numbers = Some((
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens.unwrap_or(0),
                    usage.cache_write_tokens.unwrap_or(0),
                ));
                if step_open {
                    if step_tokens.is_none() {
                        step_tokens = numbers;
                        // The call is over, so this is the step's streaming end.
                        mark_streamed!();
                    }
                } else {
                    // No step yet: the call asked for tools and nothing else, so
                    // its step opens with the tool below. Hold the numbers for it.
                    pending_usage = numbers;
                }
            }
            Evt::TurnEnd { status, .. } => {
                let failed = matches!(status, ante_sdk::protocol::TurnEndStatus::Error(_));
                // A steer interrupts the current step with `superseded` and
                // starts the next one; that is not a terminal interruption.
                let interrupted = matches!(
                    &status,
                    ante_sdk::protocol::TurnEndStatus::Interrupted { .. }
                );
                let superseded = matches!(
                    &status,
                    ante_sdk::protocol::TurnEndStatus::Interrupted { reason: Some(reason) }
                        if reason == "superseded"
                );
                let terminal_interrupted = interrupted && !superseded;
                let interrupted_detail = match &status {
                    ante_sdk::protocol::TurnEndStatus::Interrupted { reason } => Some(
                        reason
                            .clone()
                            .filter(|reason| !reason.is_empty())
                            .unwrap_or_else(|| "turn interrupted".to_string()),
                    ),
                    _ => None,
                };
                // The turn is over either way — the TUI is taking input again.
                herdr::report("idle", None, Some(&session));
                // An interrupted turn used to close like a successful one, so a
                // half-written reasoning block looked like a finished answer. Put
                // the interruption on the step itself before closing it; the
                // transcript fold does the same for a reconnect read.
                if terminal_interrupted {
                    if !step_open {
                        step_anchor = now_ms();
                        ensure_step!();
                        mark_streamed!();
                    }
                    store.publish_durable(
                        "session.step.failed",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "error": {
                                "type": "aborted",
                                "message": "Step interrupted",
                            },
                            "executed": false,
                        }),
                        &session,
                    );
                }
                // Whatever is still open is the turn's last step -- the one the
                // client hangs `· N tok/s` on. A failure or interruption ends it
                // too, so the row shows what it managed instead of hanging on a
                // spinner.
                close_step!(if failed || terminal_interrupted { "error" } else { "stop" });
                // A turn can end on thinking alone (interrupted, or a step that
                // never answered); the block must not be left open.
                close_reasoning!();
                let mut failure = None;
                if let ante_sdk::protocol::TurnEndStatus::Error(notice) = &status {
                    let kind = &notice.kind;
                    let headline = &notice.headline;
                    let details = &notice.details;
                    // Without this the failure is invisible: the turn ends with no
                    // text, so the TUI just sits there looking idle.
                    //
                    // The anchor is reset first: this step is not a model call, it
                    // is the failure being reported, and leaving the old anchor on it
                    // would hand the client a long duration with no tokens behind it
                    // -- dragging down the turn's figure instead of adding to it.
                    step_anchor = now_ms();
                    ensure_step!();
                    // It is a step of the turn like any other, so it needs the mark
                    // too: `step.failed` completes it but carries no `streamed`, and
                    // one step without the mark costs the whole turn its tok/s.
                    mark_streamed!();
                    let message = if details.is_empty() {
                        headline.clone()
                    } else {
                        format!("{headline} — {}", details.join("; "))
                    };
                    let http_status = details
                        .iter()
                        .find_map(|detail| detail.strip_prefix("HTTP "))
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|code| code.parse::<i64>().ok())
                        .filter(|code| (100..=599).contains(code));
                    let mut error = json!({
                        "type": kind.clone().unwrap_or_else(|| "error".to_string()),
                        "message": message,
                    });
                    if let Some(code) = http_status {
                        error["status"] = json!(code);
                    }
                    store.publish_durable(
                        "session.step.failed",
                        json!({
                            "sessionID": session,
                            "assistantMessageID": message_id,
                            "error": error.clone(),
                            "executed": false,
                        }),
                        &session,
                    );
                    failure = Some(error);
                }
                if interrupted {
                    let reason = interrupted_detail
                        .clone()
                        .unwrap_or_else(|| "turn interrupted".to_string());
                    store.publish_durable(
                        "session.execution.interrupted",
                        json!({
                            "sessionID": session,
                            "reason": interrupted_reason(Some(reason.as_str())),
                        }),
                        &session,
                    );
                } else {
                    // `session.execution.failed` carries the error too — its schema
                    // requires it, and the client reads `error.message` off it.
                    store.publish_durable(
                        if failed { "session.execution.failed" } else { "session.execution.succeeded" },
                        match &failure {
                            Some(error) => json!({ "sessionID": session, "error": error }),
                            None => json!({ "sessionID": session }),
                        },
                        &session,
                    );
                }
                let detail = if failed {
                    failure
                        .as_ref()
                        .and_then(|error| error["message"].as_str())
                        .map(str::to_string)
                } else {
                    interrupted_detail.clone()
                };
                let phase = if failed {
                    ExecutionPhase::Failed
                } else if interrupted {
                    if superseded {
                        ExecutionPhase::Running
                    } else {
                        ExecutionPhase::Interrupted
                    }
                } else {
                    ExecutionPhase::Completed
                };
                store.ante.set_execution(&session, phase, Some(turn.clone()), detail);
                // The turn is over: a prompt the client queued belongs now, and a
                // steer Ante never reported is past the boundary it was waiting
                // for, so it stops being "pending" either way.
                store.ante.set_busy(false);
                // Clear the step-boundary delivery notes; delivered steers are
                // done. Anything still pending was never read by the model. Do
                // not publish `delivered` here: the client moves the prompt to
                // the end on that event, which puts it below the reply it just
                // received. Requeue it as the next turn instead.
                let acked = store.take_acked(&session);
                let requeued = requeue_unread_steers(&store, &session, acked);
                if requeued > 0 {
                    log_line(&format!(
                        "ante: 回合结束时 {requeued} 条未送达消息重新排队"
                    ));
                }
                flush_after_turn(&store, &session).await;
            }
            // Ante refused something — most often a `RewindSession` (it declines
            // while a turn runs, when the boundary predates a resume, or when a
            // compaction has rewritten that history). Whoever is waiting for the
            // rewind's answer turns this into the client's error toast; every
            // other refusal is left to the paths that already report it.
            Evt::Error(message) => {
                if let Some(wait) = store.ante.rewind_wait.lock().ok().and_then(|mut slot| slot.take()) {
                    log_line(&format!("ante: 回溯被拒：{message}"));
                    let _ = wait.send(Err(message.to_string()));
                }
                if let Some(wait) = store.ante.fork_wait.lock().ok().and_then(|mut slot| slot.take()) {
                    log_line(&format!("ante: 分叉被拒：{message}"));
                    let _ = wait.send(Err(message.to_string()));
                }
            }
            // The conversation was rewound: Ante keeps the old log lines and
            // appends `SessionRewound` (0.3.5+), so the prompts after the boundary
            // are gone from the conversation. Drop them from the mapping and
            // tell the client, whose handler splices every row at or after `to`
            // and clears the staged revert.
            Evt::SessionRewound { to } => {
                let turn = to.to_string();
                log_line(&format!("ante: 会话已回退到 {turn}"));
                // Look the boundary up *before* truncating: the mapping is what
                // knows which client message started this turn, and dropping the
                // turns from here on takes that entry with it.
                let boundary = store.ante.message_of_turn(&session, &turn);
                store.ante.forget_turns_from(&session, &turn);
                if let Some(wait) = store.ante.rewind_wait.lock().ok().and_then(|mut slot| slot.take()) {
                    let _ = wait.send(Ok(()));
                }
                if let Some(boundary) = boundary {
                    store.publish_durable(
                        "session.revert.committed",
                        json!({ "sessionID": session, "to": boundary }),
                        &session,
                    );
                }
            }
            // `ForkSession` answered: the copy is saved but not started. The
            // HTTP handler waiting for this turns the id into a session row.
            Evt::SessionForked { forked_from, session_id, .. } => {
                let forked = session_id.to_string();
                let parent = store.canonical_session(&forked_from.to_string());
                log_line(&format!("ante: 会话 {forked_from} 分叉为 {forked}"));
                if let Some(wait) = store.ante.fork_wait.lock().ok().and_then(|mut slot| slot.take()) {
                    let _ = wait.send(Ok(forked.clone()));
                }
                store.publish_durable(
                    "session.forked",
                    json!({ "sessionID": forked, "parentID": parent }),
                    &forked,
                );
            }
            // `!command` finished. Ante answers the `ShellInput` once, with the
            // merged result; the request that sent it is waiting on this.
            Evt::ShellOutput { command, output, exit_code } => {
                let waited = msg
                    .parent
                    .as_ref()
                    .and_then(|parent| store.ante.shell_waits.lock().ok()?.remove(&parent.to_string()));
                if let Some(waited) = waited {
                    let shell_id = waited["shellID"].as_str().unwrap_or_default().to_string();
                    let payload = shell_ended(&session, &shell_id, &command, &output, exit_code);
                    // Held for the request that is still waiting: the answer has
                    // to reach it, because it closes the client's call.
                    store.ante.remember_shell(shell_id.clone(), payload.clone());
                    store.publish_durable("session.shell.started", json!({ "sessionID": session, "shell": payload["shell"], "shellID": shell_id }), &session);
                    store.publish_durable("session.shell.ended", payload, &session);
                }
            }
            // The pause is over: approval answered, question answered, or a
            // steer folded in. The turn is working again.
            Evt::TurnResume { turn_id } => {
                store.ante.set_execution(
                    &session,
                    ExecutionPhase::Running,
                    Some(turn_id.to_string()),
                    None,
                );
                herdr::report("working", None, Some(&session));
            }
            // Ante pauses the turn for a decision; the TUI shows this as a
            // permission prompt and answers on the reply route.
            Evt::TurnPause {
                turn_id,
                reason: TurnPauseReason::Approval { tools, .. },
            } => {
                let request_id = uid("per");
                // `blocked`: the turn is waiting on the user, which is exactly
                // what Herdr wants to notify about and can wait on.
                let waiting = format!(
                    "Waiting for approval: {}",
                    tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>().join(", ")
                );
                let payload = approval_payload(&request_id, &session, &tools, Some(&message_id));
                *store.ante.pending.lock().unwrap() = Some(PendingApproval {
                    request_id: request_id.clone(),
                    turn_id: turn_id.clone(),
                    tools,
                    message_id: message_id.clone(),
                });
                store.ante.set_execution(
                    &session,
                    ExecutionPhase::WaitingApproval,
                    Some(turn_id.to_string()),
                    Some(waiting.clone()),
                );
                store.publish("permission.asked", payload);
                herdr::report("blocked", Some(&waiting), Some(&session));
            }
            // A structured question is a different pause from an approval: the
            // model may still have sibling tools running, but the turn is now
            // waiting on the user. The form itself is opened by the AskUser tool
            // event; this is the authoritative phase a reconnect reads.
            Evt::TurnPause {
                turn_id,
                reason: TurnPauseReason::Question { .. },
            } => {
                store.ante.set_execution(
                    &session,
                    ExecutionPhase::WaitingInput,
                    Some(turn_id.to_string()),
                    Some("Waiting for the user's answer".to_string()),
                );
                herdr::report(
                    "blocked",
                    Some("Waiting for the user's answer"),
                    Some(&session),
                );
            }
            // Ante answered `Shutdown`: this connection is ending on purpose
            // rather than dying, which is worth distinguishing in the log.
            Evt::Goodbye => goodbye = true,
            _ => {}
        }
    }
    // The stream ended. A turn that was running will never get its `TurnEnd`,
    // so if one was open, fail it here — otherwise the TUI spins forever over a
    // reply that Ante never had the chance to send.
    if let Some(session) = store.ante.active.lock().ok().and_then(|slot| slot.clone()) {
        let open = step_open.then(|| message_id.clone());
        announce_offline(
            store,
            &session,
            if goodbye { "Ante closed the connection" } else { "the event stream ended" },
            open.as_deref(),
        );
    }
    if goodbye {
        "Ante closed the connection".to_string()
    } else {
        "the event stream ended".to_string()
    }
}

/// What the TUI polls to learn about a pending permission prompt.
fn pending_request_values(store: &Store, only: Option<&str>) -> Vec<Value> {
    let mut requests = Vec::new();
    let only = only.map(|id| store.canonical_session(id));
    for runtime in store.all_stores() {
        if let Some(only) = &only
            && runtime.session.as_deref() != Some(only.as_str())
        {
            continue;
        }
        let session = runtime
            .session
            .clone()
            .or_else(|| runtime.ante.active.lock().ok().and_then(|s| s.clone()))
            .unwrap_or_default();
        let Ok(guard) = runtime.ante.pending.lock() else {
            continue;
        };
        for pending in guard.iter() {
            requests.push(approval_payload(
                &pending.request_id,
                &session,
                &pending.tools,
                Some(&pending.message_id),
            ));
        }
    }
    requests
}

fn pending_requests(store: &Store) -> Json<Value> {
    envelope(json!(pending_request_values(store, None)))
}

async fn permission_request(State(store): State<Store>) -> Json<Value> {
    pending_requests(&store)
}

async fn session_permissions(State(store): State<Store>, Path(id): Path<String>) -> Json<Value> {
    Json(json!({ "data": pending_request_values(&store, Some(&id)) }))
}

/// The TUI's answer. `once`/`always`/`reject` map onto Ante's review decisions.
async fn permission_reply(
    State(store): State<Store>,
    Path((session, request_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::http::StatusCode {
    let store = store.session_store(&session);
    let session = store.canonical_session(&session);
    let decision = match body.get("decision").and_then(|v| v.as_str()) {
        Some("once") => ReviewDecision::Accept,
        Some("always") => ReviewDecision::AcceptAlways,
        Some("reject") => ReviewDecision::Deny,
        other => {
            eprintln!("permission: unknown decision {other:?}");
            return axum::http::StatusCode::BAD_REQUEST;
        }
    };
    let taken = store
        .ante
        .pending
        .lock()
        .ok()
        .and_then(|mut guard| match guard.as_ref() {
            Some(pending) if pending.request_id == request_id => guard.take(),
            _ => None,
        });
    let Some(pending) = taken else {
        eprintln!("permission: no pending request {request_id}");
        return axum::http::StatusCode::NOT_FOUND;
    };

    let responses: Vec<ToolDecision> = pending
        .tools
        .iter()
        .map(|tool| ToolDecision {
            tool_use_id: tool.id.clone(),
            decision: decision.clone(),
            message: None,
        })
        .collect();
    if let Some(ops) = store.ante.current_ops().await {
        let op = Op::ApprovalResponse { turn_id: pending.turn_id, responses };
        if let Err(err) = ops.send(ante_sdk::protocol::op_msg(op)).await {
            eprintln!("permission: send failed: {err}");
        }
    }
    store.publish(
        "permission.replied",
        json!({ "sessionID": session, "requestID": request_id, "reply": body.get("decision") }),
    );
    axum::http::StatusCode::NO_CONTENT
}

/// Esc in the TUI. The client owns the gesture; this just relays it to Ante.
/// `/compact` — Ante has a real compaction op, so this forwards rather than fakes
/// it. The response shape is the inbox item the client expects to get back.
async fn session_compact(
    State(store): State<Store>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, (axum::http::StatusCode, String)> {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    // `Op::Compact` acts on the one live Ante session. Refuse a target that is
    // not live, and never move `active` under a running turn: both would file
    // the compaction/pause events under the wrong session.
    if store.ante.busy() {
        return Err((
            axum::http::StatusCode::CONFLICT,
            "Wait for the running turn before compacting".to_string(),
        ));
    }
    if store.ante.live_id().as_deref() != Some(id.as_str()) {
        return Err((
            axum::http::StatusCode::CONFLICT,
            "Switch to this session before compacting".to_string(),
        ));
    }
    // Ante's compaction events carry no reason, so remember that this one came
    // from a client. The pump consumes it when `CompactStart` (or the no-op
    // notice) lands and labels the row `manual`.
    store
        .ante
        .compact_requested
        .store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(ops) = store.ante.current_ops().await {
        let op = Op::Compact { instructions: None };
        if let Err(err) = ops.send(ante_sdk::protocol::op_msg(op)).await {
            store
                .ante
                .compact_requested
                .store(false, std::sync::atomic::Ordering::SeqCst);
            eprintln!("compact: send failed: {err}");
            return Err((
                axum::http::StatusCode::BAD_GATEWAY,
                format!("Compaction request failed: {err}"),
            ));
        }
    } else {
        store
            .ante
            .compact_requested
            .store(false, std::sync::atomic::Ordering::SeqCst);
        eprintln!("compact: not connected; request dropped");
        return Err((
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "Not connected to Ante".to_string(),
        ));
    }
    let input_id = body
        .as_ref()
        .and_then(|Json(value)| value.get("id"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| uid("msg"));
    // Point the event pump here, then run the inbox handshake the client needs to
    // move the item out of "queued" and into the transcript.
    if let Ok(mut active) = store.ante.active.lock() {
        *active = Some(id.clone());
    }
    let item = json!({
        "id": input_id,
        "sessionID": id,
        "time": { "created": now_ms() },
        "type": "compaction",
        "payload": {},
        "delivery": {},
    });
    store.publish_durable(
        "session.inbox.enqueued",
        json!({ "inboxID": input_id, "sessionID": id, "item": item }),
        &id,
    );
    store.publish_durable(
        "session.inbox.delivered",
        json!({ "inboxID": input_id, "sessionID": id }),
        &id,
    );
    // Ante 的压缩在摘要请求无回执时既不报错也不结束，客户端会一直停在
    // “压缩中”。看门狗超时后补发 failed，把状态收回来。
    spawn_compact_watchdog(store.clone(), id.clone());
    Ok(Json(json!({ "data": item })))
}

/// 手动 `/compact` 的兜底时间。大上下文的摘要本来就要几分钟，超过这个
/// 时间还没有任何结束事件，就当 Ante 卡死并通知客户端。
const COMPACT_TIMEOUT_SECS: u64 = 600;

/// 守着一次客户端发起的压缩：`session_compact` 只负责把请求交给 Ante，
/// Ante 若一直不回答（既没有 `CompactEnd`，也没有失败），这里在超时后
/// 补发 `session.compaction.failed`，不让 UI 无限等待。
fn spawn_compact_watchdog(store: Store, session: String) {
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_secs(COMPACT_TIMEOUT_SECS);
        loop {
            if !store.ante.compaction_pending() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
        }
        if !store.ante.compaction_pending() {
            return;
        }
        let reason = store.ante.end_compaction();
        let recent = store.ante.last_user.lock().map(|s| s.clone()).unwrap_or_default();
        let model_now = store
            .ante
            .model
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(active_model);
        store.publish_durable(
            "session.compaction.failed",
            json!({
                "sessionID": session,
                "reason": reason,
                "recent": recent,
                "error": {
                    "type": "compaction_failed",
                    "message": format!("Ante did not finish compaction within {COMPACT_TIMEOUT_SECS}s"),
                },
            }),
            &session,
        );
        log_line(&format!(
            "ante: 压缩超过 {COMPACT_TIMEOUT_SECS}s 没有结束，已按失败通知客户端"
        ));
    });
}

/// A route the shim knows it cannot serve. A 404 is the client's own
/// "unsupported" signal; a 200 with an empty body is a lie it acts on.
fn unsupported_route(message: impl Into<String>) -> Response {
    (StatusCode::NOT_FOUND, message.into()).into_response()
}

/// `POST /api/session/{id}/command` — the mobile client's slash commands.
///
/// Ante has no general command registry (the TUI expands slash commands in its
/// own client), so the only one that can be mapped honestly is compaction. The
/// rest are refused instead of falling through to the old catch-all 200, which
/// made the phone believe a command ran when nothing happened.
async fn session_command(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches('/')
        .to_string();
    if name == "compact" {
        return match session_compact(State(store), Path(id), Some(Json(body))).await {
            Ok(json) => json.into_response(),
            Err((status, message)) => (status, message).into_response(),
        };
    }
    unsupported_route(format!(
        "Command /{name} is not implemented by antex; ask in plain text instead."
    ))
}

/// `POST /api/session/{id}/background` — no Ante op moves a running shell to the
/// background, so refuse it rather than answering 200 and doing nothing.
async fn session_background(Path(_id): Path<String>) -> Response {
    unsupported_route("Background shells are not supported by antex.")
}

async fn job_cancel_unsupported(Path(_id): Path<String>) -> Response {
    unsupported_route("Background jobs are not supported by antex.")
}

async fn media_unsupported(Path(_id): Path<String>) -> Response {
    unsupported_route("Server media references are not supported by antex.")
}

/// `POST /api/session/{id}/fork` — Ante's `ForkSession` on the live session.
///
/// Ante forks the conversation it is currently driving; the copy is saved but
/// not started. The mobile client forks the session it has open, so requiring it
/// to be the live one is honest: a session that has never been sent to Ante has
/// nothing to fork from.
async fn session_fork(
    State(store): State<Store>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    if store.ante.busy() {
        return refused(
            StatusCode::CONFLICT,
            "Ante is still working on this session; stop it before forking.".to_string(),
        );
    }
    if store.ante.live_id().as_deref() != Some(id.as_str()) {
        return refused(
            StatusCode::CONFLICT,
            "Send one message in this session before forking it.".to_string(),
        );
    }
    // The desktop/TUI client names a boundary with a message id; Ante wants the
    // turn id that message started. Only turns this process sent are knowable.
    let at_message = body
        .as_ref()
        .and_then(|Json(value)| value.get("before").or_else(|| value.get("at")))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty());
    let at = match at_message {
        Some(message) => match store.ante.turn_of(&id, message).and_then(|turn| turn.parse::<Id>().ok()) {
            Some(turn) => Some(turn),
            None => {
                return refused(
                    StatusCode::CONFLICT,
                    format!("Ante cannot fork at {message}: that turn was not sent by this process."),
                );
            }
        },
        None => None,
    };
    let Some(ops) = store.ante.current_ops().await else {
        return refused(
            StatusCode::CONFLICT,
            "Ante is not connected right now; try again in a moment.".to_string(),
        );
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    {
        let Ok(mut slot) = store.ante.fork_wait.lock() else {
            return refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not record the fork request.".to_string(),
            );
        };
        if slot.is_some() {
            return refused(
                StatusCode::CONFLICT,
                "Another fork is already waiting for Ante.".to_string(),
            );
        }
        *slot = Some(tx);
    }
    if let Err(err) = ops
        .send(ante_sdk::protocol::op_msg(Op::ForkSession { at }))
        .await
    {
        log_line(&format!("ante: 分叉发送失败：{err}"));
        store.ante.fork_wait.lock().ok().map(|mut slot| slot.take());
        return refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not reach Ante: {err}"),
        );
    }
    match tokio::time::timeout(std::time::Duration::from_secs(30), rx).await {
        Ok(Ok(Ok(forked))) => {
            let directory = store
                .dir_for(&id)
                .or_else(|| {
                    ante_session_info(&id)
                        .and_then(|info| info["location"]["directory"].as_str().map(str::to_string))
                })
                .unwrap_or_else(default_directory);
            let info = ante_session_info(&forked).unwrap_or_else(|| {
                session_info_with_dir(
                    &forked,
                    "Forked session",
                    store.current_model(),
                    &store.shown_variant(),
                    &directory,
                )
            });
            if let Ok(mut sessions) = store.sessions.lock() {
                sessions.push(info.clone());
            }
            Json(json!({ "data": info })).into_response()
        }
        Ok(Ok(Err(message))) => refused(StatusCode::CONFLICT, message),
        Ok(Err(_)) => refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Ante stopped before answering the fork.".to_string(),
        ),
        Err(_) => {
            store.ante.fork_wait.lock().ok().map(|mut slot| slot.take());
            refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Ante did not answer the fork in time.".to_string(),
            )
        }
    }
}

async fn empty_jobs() -> Json<Value> {
    envelope(json!([]))
}

/// The model picker lands here (`{model:{id,providerID,variant}}`); Ante takes
/// the pair directly, so the switch is real. `variant` is the effort level the
/// TUI's `/variants` dialog set, and rides along on the same `SessionUpdate`.
async fn session_model(
    State(store): State<Store>,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> axum::http::StatusCode {
    let store = store.session_store(&session_id);
    let session_id = store.canonical_session(&session_id);
    let model = body.get("model").cloned().unwrap_or_default();
    // A half-filled switch (or none at all) keeps Ante's own pair rather than
    // the compiled placeholder — see `attach_session` for why the placeholder
    // is never a runnable fallback.
    let (fallback_provider, fallback_model) = active_model();
    let id = model
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or(fallback_model);
    let provider = model
        .get("providerID")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or(fallback_provider);
    // The client's `default` (and an absent key) both mean "catalog default", so
    // only a named level moves the stored effort.
    let variant = variant_of(&model);
    // The client commits its model on *every* submit — opencode's `commitModel`
    // rides along with each prompt — so most of these name exactly what was
    // already asked for. Announcing those fills the transcript with "Switched …"
    // rows for a switch nobody made, which reads as the effort level changing
    // itself mid-conversation. An unchanged request is answered and dropped here.
    //
    // The comparison is against what was *asked for*, not what Ante settled on:
    // a provider rounds `max` down to `xhigh`, and the client keeps re-sending
    // `max` forever, so comparing against the resolved level would let every
    // prompt announce the same switch again.
    let wanted = variant.clone().unwrap_or_else(|| "default".to_string());
    if let Some(path) = std::env::var_os("ANTE_SHIM_TRACE") {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(
                format!("MODEL {session_id} provider={provider} model={id} wanted={wanted}\n")
                    .as_bytes(),
            );
        }
    }
    let recorded = store.recorded_model(&session_id);
    if let Some(known) = recorded.as_ref()
        && known.provider == provider
        && known.model == id
        && known.wanted == wanted
    {
        return axum::http::StatusCode::NO_CONTENT;
    }
    // The pick outlives this process: without it, the next launch came back on
    // whatever `settings.json` still recorded, which reads as "the switch didn't
    // take". Written before the switch goes out so the file never describes a
    // pair this shim has already moved past.
    if let Err(err) = persist_choice(
        &provider,
        &id,
        variant.as_deref().map_or(EffortChoice::Clear, EffortChoice::Set),
    ) {
        log_line(&format!("model: settings.json 写入失败：{err}"));
    }
    // Read the outgoing triple before overwriting anything, or `previous` ends up
    // reporting the new selection back as the old one. Only the session's own
    // record is trustworthy here: the process-wide slot may name another session,
    // which would make the client label the row with a model this conversation
    // never ran. Unknown means no `previous`, and the client falls back to what it
    // already has. It reports what actually ran, which is the honest "previous".
    let previous = recorded.as_ref().map(|known| {
        json!({ "id": known.model, "providerID": known.provider, "variant": known.resolved })
    });
    if let Ok(mut slot) = store.ante.model.lock() {
        *slot = Some((provider.clone(), id.clone()));
    }
    // The client's selection wins outright, including its absence: picking
    // `Default` in the dialog sends the same keyless payload as a plain model
    // switch, and both mean "no override" — carrying the previous level over
    // would leave an old `high` in force after the user cleared it.
    if let Ok(mut slot) = store.ante.effort.lock() {
        *slot = variant.clone();
    }
    // The session list and `GET /session/{id}` answer from the stored copy, so
    // the switch has to land there too — otherwise they keep reporting the pair
    // the session was created with. What it reports is the level that runs: for a
    // fresh switch nothing has resolved yet, so that is the requested level, and
    // Ante's echo corrects it if a provider rounds it down.
    if let Ok(mut sessions) = store.sessions.lock()
        && let Some(info) = sessions.iter_mut().find(|s| {
            s["id"]
                .as_str()
                .is_some_and(|known| store.canonical_session(known) == session_id)
        })
    {
        info["model"] = json!({
            "id": id.clone(),
            "providerID": provider.clone(),
            "variant": wanted.clone(),
        });
    }
    store.remember_model(&session_id, &provider, &id, &wanted, &wanted);
    // The switch belongs to the session the client named, not to whichever one
    // the event pump happens to be pointed at: a model picked in a session that
    // is not the live one used to be announced under the live one's id, so the
    // row appeared in the wrong transcript.
    let mut payload = json!({
        "sessionID": session_id,
        "model": { "id": id.clone(), "providerID": provider.clone(), "variant": wanted },
    });
    if let Some(previous) = previous {
        payload["previous"] = previous;
    }
    store.publish_durable("session.model.selected", payload, &session_id);
    // Ante drives exactly one session per connection, so an `UpdateSession` for
    // any other id would land on the live session and change *its* model. A
    // switch for a session that is not attached only lands in the records above;
    // `attach_session` carries the recorded pair when that session comes back.
    if store.ante.live_id().as_deref() == Some(session_id.as_str())
        && let Some(ops) = store.ante.current_ops().await
    {
        let update = ante_sdk::protocol::SessionUpdate {
            provider: Some(provider),
            model: Some(ante_sdk::protocol::ModelUpdate {
                id,
                effort: effort_for_variant(variant.as_deref()),
            }),
            ..Default::default()
        };
        if let Err(err) = ops.send(ante_sdk::protocol::op_msg(Op::UpdateSession(update))).await {
            eprintln!("model: send failed: {err}");
        }
    }
    axum::http::StatusCode::NO_CONTENT
}

/// `shift+tab` lands here; the agent picks Ante's permission mode.
async fn session_agent(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> axum::http::StatusCode {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let agent = body.get("agent").and_then(|v| v.as_str()).unwrap_or_else(|| reported_agent()).to_string();
    let mode = permission_mode_for(&agent);
    if let Ok(mut slot) = store.ante.agent.lock() {
        *slot = agent.clone();
    }
    if let Ok(mut agents) = store.ante.agents.lock() {
        agents.insert(id.clone(), agent.clone());
    }
    if store.ante.live_id().as_deref() == Some(id.as_str())
        && let Some(ops) = store.ante.current_ops().await
    {
        let update = ante_sdk::protocol::SessionUpdate {
            permission_mode: Some(mode),
            ..Default::default()
        };
        if let Err(err) = ops.send(ante_sdk::protocol::op_msg(Op::UpdateSession(update))).await {
            eprintln!("agent: send failed: {err}");
        }
    }
    axum::http::StatusCode::NO_CONTENT
}

async fn session_interrupt(State(store): State<Store>, Path(id): Path<String>) -> Json<Value> {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let mut interrupted = false;
    // `Interrupt` reaches whichever session the one connection is driving; a
    // request for another spelling of it must not stop an unrelated turn.
    if store.ante.live_id().as_deref() == Some(id.as_str())
        && let Some(ops) = store.ante.current_ops().await
    {
        match ops.send(ante_sdk::protocol::op_msg(Op::Interrupt)).await {
            Ok(()) => interrupted = true,
            Err(err) => eprintln!("interrupt: send failed: {err}"),
        }
    }
    Json(json!({ "interrupted": interrupted }))
}

/// The shim's own health is not in question — it is up, that is how you got
/// here. What the client (and a human with `curl`) cannot otherwise see is
/// whether the *backend* is: `ante` carries that, and `healthy` stays true on
/// purpose, because the client reads it as "is this server usable". A dead
/// per-session runtime shows up in `ante.state = "degraded"` and in the
/// `runtimes` list instead of being hidden behind the shared connection.
/// `/pair` builds its links from this field, so a loopback TUI must still see
/// the LAN/overlay origins the service advertises.
fn info_urls(headers: &HeaderMap) -> Vec<String> {
    let mut urls = advertised_urls(headers);
    if pairing().enabled() {
        let port = SERVER_PORT.get().copied().unwrap_or(41999);
        let mut origins = pairing_origins(port);
        let has_remote = origins.iter().any(|origin| !origin_is_loopback(origin));
        if has_remote {
            origins.retain(|origin| !origin_is_loopback(origin));
            urls.retain(|url| !origin_is_loopback(url));
        }
        for origin in origins {
            if !urls.contains(&origin) {
                urls.push(origin);
            }
        }
    }
    urls
}

/// What this server can actually do, for clients that negotiate instead of
/// probing every route. Keep the keys stable and truthful: an installed client
/// may cache them, and a false capability is better than an empty panel that
/// looks like real data.
fn capabilities() -> Value {
    json!({
        // Session terminals: a persistent shell PTY with snapshots and an
        // attach WebSocket. Handoff/shutdown and the `/read` route are absent.
        "persistentPty": true,
        "worktree": false,
        "vcs": true,
        "artifacts": false,
        "media": false,
        "jobs": false,
        "automations": false,
        "fsRead": true,
        // `/api/experimental/fs/write` only accepts the uploads directory; it
        // is not the upstream "write any path under the location" route.
        "fsWrite": false,
        "fsWriteUploads": true,
        "inbox": true,
        "forms": true,
        "permissions": true,
    })
}

async fn health(State(store): State<Store>, headers: HeaderMap) -> Json<Value> {
    let shared = store.ante.link();
    let mut runtimes = Vec::new();
    let mut links = vec![shared.clone()];
    for runtime in store.all_stores() {
        let Some(session) = runtime.session.as_deref() else { continue };
        let link = runtime.ante.link();
        runtimes.push(json!({ "session": session, "ante": link.json() }));
        links.push(link);
    }
    let all_up = links.iter().all(|link| matches!(link, Link::Up));
    let any_up = links.iter().any(|link| matches!(link, Link::Up));
    let down = links.iter().filter(|link| link_is_down(link)).count();
    let state = if all_up {
        "up"
    } else if any_up {
        "degraded"
    } else if down > 0 {
        "down"
    } else {
        "connecting"
    };
    let mut ante = json!({
        "connected": all_up,
        "state": state,
        "degraded": !all_up,
        "shared": shared.json(),
        "runtimes": runtimes,
    });
    if let Some(Link::Down { reason, since, attempt }) =
        links.iter().find(|link| link_is_down(link))
    {
        ante["reason"] = json!(reason);
        ante["since"] = json!(since);
        ante["attempt"] = json!(attempt);
    }
    Json(json!({
        "healthy": true,
        "degraded": !all_up,
        // `version` is the Ante backend's — the shim stands in for Ante, so the
        // client's own version here told the user nothing about either end.
        "version": ANTE_VERSION.get().map(String::as_str).unwrap_or("unknown"),
        "antex": ANTEX_VERSION,
        "capabilities": capabilities(),
        "pid": std::process::id(),
        "urls": info_urls(&headers),
        "paths": { "tmp": std::env::temp_dir().to_string_lossy() },
        // `{connected, state, reason, since, attempt}` — the aggregate of the
        // shared connection and every live per-session runtime.
        "ante": ante,
    }))
}

async fn location_get(Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    let directory = params
        .get("location[directory]")
        .or_else(|| params.get("directory"))
        .map(String::as_str)
        .filter(|directory| !directory.is_empty());
    match directory {
        Some(directory) => Json(location_for(directory)),
        None => Json(location()),
    }
}

/// `@` completion walks the working tree, so this reads the real filesystem —
/// Ante has no file API of its own to proxy.
fn fs_entries(
    dir: &std::path::Path,
    limit: usize,
    relative_to: Option<&std::path::Path>,
) -> Vec<Value> {
    let mut entries: Vec<Value> = Vec::new();
    if let Ok(read) = std::fs::read_dir(dir) {
        for entry in read.flatten() {
            let path = entry.path();
            let kind = if path.is_dir() { "directory" } else { "file" };
            let shown = relative_to
                .and_then(|root| path.strip_prefix(root).ok())
                .unwrap_or(path.as_path());
            entries.push(json!({
                "path": shown.to_string_lossy(),
                "type": kind,
            }));
            if entries.len() >= limit {
                break;
            }
        }
    }
    entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    entries
}

/// `read_dir` on a directory owned by a stalled file provider (macOS
/// Documents/iCloud, a dead network mount) can block in the kernel forever.
/// One such call used to park a tokio worker; a handful of retries parked every
/// worker and the whole shim stopped answering. Run each listing on the
/// blocking pool, and claim the path first: while one listing is still stuck,
/// retries for that same path answer "busy" instead of spawning more stuck
/// threads. The guard travels into the blocking thread, so the path stays
/// claimed for as long as the kernel call needs — a retry storm cannot stack
/// threads behind one stuck folder — and is released when that call finally
/// returns (a permission granted, a mount back), without a restart.
static FS_LIST_INFLIGHT: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn fs_list_claim(path: &str) -> Option<FsListClaim> {
    let inflight = FS_LIST_INFLIGHT.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let mut inflight = inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if inflight.insert(path.to_string()) {
        Some(FsListClaim(path.to_string()))
    } else {
        None
    }
}

struct FsListClaim(String);

impl Drop for FsListClaim {
    fn drop(&mut self) {
        let inflight =
            FS_LIST_INFLIGHT.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
        let mut inflight = inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        inflight.remove(&self.0);
    }
}

/// A listing that takes longer than this is not going to make the picker feel
/// responsive even if it does return; answer a timeout, not an empty folder.
const FS_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// A stalled mount can park one blocking thread per path. Keep the listing
/// category bounded so a pile of dead mounts cannot consume the shared blocking
/// pool used by session replay and attachments. The slot bounds requests in
/// flight, not threads: a request that times out answers the picker and returns
/// its slot with the response, so one dead folder cannot drain the picker for
/// every other folder.
fn fs_list_slots() -> &'static Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
}

/// The same bound for the other heavy reads (`events.jsonl`, session info,
/// stats, delete, attachment staging). A timed-out blocking task keeps its
/// permit until it actually returns, so a permanently stuck read can only ever
/// consume a fixed number of slots.
fn heavy_slots() -> &'static Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(32)))
}

/// Reading a session's event log is synchronous and its size is unbounded. Ten
/// clients opening one long transcript used to park every tokio worker in
/// `serde_json`, which made `/api/health` time out with the rest of the server.
/// Run these reads on the blocking pool; the timeout only bounds how long the
/// request waits, not the OS thread already inside the read.
const HEAVY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn run_blocking<T: Send + 'static>(
    label: &'static str,
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<T, StatusCode> {
    run_blocking_for(label, HEAVY_READ_TIMEOUT, task).await
}

async fn run_blocking_for<T: Send + 'static>(
    label: &'static str,
    limit: std::time::Duration,
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<T, StatusCode> {
    let slots = heavy_slots().clone();
    let permit = match tokio::time::timeout(
        std::time::Duration::from_millis(100),
        slots.acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        Err(_) => {
            log_line(&format!("{label}: 阻塞池配额已满，先拒绝"));
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task()
    }))
    .await
    {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => {
            log_line(&format!("{label}: 阻塞任务失败：{err}"));
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Err(_) => {
            log_line(&format!("{label}: {}s 内没有返回", limit.as_secs()));
            Err(StatusCode::GATEWAY_TIMEOUT)
        }
    }
}

/// Landing points for panels Ante has nothing to fill: the shape still has to
/// match the schema, or the client validates the response away and the panel
/// degrades silently instead of showing up empty.
async fn empty_object() -> Json<Value> {
    envelope(json!({}))
}

async fn bare_empty_array() -> Json<Value> {
    // `/api/project` answers a bare array, like `/api/config`.
    Json(json!([]))
}

async fn mcp_resources_empty() -> Json<Value> {
    envelope(json!({ "resources": [], "templates": [] }))
}

/// `GET /api/mcp` — `/mcps` and the sidebar card.
///
/// The list is whatever Ante last announced for the live session, so it is empty
/// until a session has started and warm-up has reported. That is honest: the
/// shim has no MCP of its own and cannot discover servers outside a session.
async fn mcp_servers(
    State(store): State<Store>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    envelope_at(
        &requested_directory(&params),
        json!(store.ante.announced_mcp()),
    )
}

/// `PUT`/`DELETE /api/experimental/mcp/{server}` and its `connect`/`disconnect`
/// pair: the client's "toggle" action in the `/mcps` dialog.
///
/// Ante has no runtime switch — its servers are fixed by `mcp_servers` in
/// `settings.json` and connected once per session, and the protocol carries no
/// op to start or stop one. Answering 200 with an empty body (what the shim used
/// to do for the whole family) would leave the dialog toggling a status that
/// never changes, so this refuses in the shape the client decodes: a declared
/// status carrying a `message` it puts straight into a toast.
async fn mcp_runtime_unsupported(Path(server): Path<String>) -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(json!({
            "server": server,
            "message": "Ante connects MCP servers per session from mcp_servers in \
                        ~/.ante/settings.json and cannot start or stop one at runtime. \
                        Edit that file, then start a new session.",
        })),
    )
        .into_response()
}

/// `POST /api/experimental/session/{id}/wait` — "block until the session is idle".
///
/// The client calls this between interrupting and staging a revert. Ante has no
/// wait op, so the shim polls its own busy flag: the interrupt was already sent,
/// and a turn that is still shutting down must settle before the rewind is
/// allowed (Ante refuses one while a turn runs). The wait is bounded — a
/// background job can keep the flag up far longer than a person will wait.
async fn session_wait(State(store): State<Store>, Path(id): Path<String>) -> Response {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        // Keep the global turn check scoped to this session: a wait for B must
        // not inherit A's busy flag when B has no runtime. A queued prompt only
        // keeps the wait alive when this session actually has a runtime that
        // can flush it; otherwise a queue-only session would burn the full 20s.
        let live_here = store.ante.live_id().as_deref() == Some(id.as_str());
        let has_runtime = store.existing_runtime(&id).is_some();
        let queued = has_runtime
            && store
                .pending
                .lock()
                .map(|queues| {
                    queues.get(&id).is_some_and(|items| {
                        items.iter().any(|item| item["delivery"] == json!("queue"))
                    })
                })
                .unwrap_or(true);
        let active = (store.ante.busy() && live_here) || store.ante.execution_active(&id) || queued;
        if !active {
            return axum::http::StatusCode::NO_CONTENT.into_response();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    log_line("ante: 等回合停下超时（20s），照旧继续");
    axum::http::StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/session/{id}/shell` — `!command` in the composer.
///
/// This one blocks on purpose, because that is the contract the client expects:
/// its transport treats the HTTP response as the completion signal and reads the
/// live rows from the shell events. Ante's `Op::ShellInput` has the matching
/// shape — one op in, one `Evt::ShellOutput` out — so the shim sends the op, waits
/// for the pump to park the answer, and replies with nothing.
///
/// **The session has to be the one Ante is driving.** `ShellInput` carries no
/// session of its own: Ante runs the command in whatever session the connection
/// has open. So a shell aimed elsewhere switches the connection over first, the
/// same way a prompt does — and leaves it there, because that is where the user
/// just ran something.
async fn session_shell(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let store = match store.try_runtime_for(&id) {
        Ok(store) => store,
        Err(message) => return refused(axum::http::StatusCode::TOO_MANY_REQUESTS, message),
    };
    let id = store.canonical_session(&id);
    let Some(command) = body.get("command").and_then(Value::as_str).map(str::to_string) else {
        return refused(axum::http::StatusCode::BAD_REQUEST, "command is required".to_string());
    };
    if command.trim().is_empty() {
        return axum::http::StatusCode::NO_CONTENT.into_response();
    }
    if store.ante.busy() {
        // Ante drives one turn at a time; a shell sent into a running turn is not
        // refused by the protocol but it does compete with it, and the turn's own
        // events would arrive interleaved. Say so instead of guessing.
        return refused(
            axum::http::StatusCode::CONFLICT,
            "Ante is in the middle of a turn; finish or stop it before running a command."
                .to_string(),
        );
    }
    // The op id is minted here: `ShellOutput` names it as `parent`, which is how
    // the answer finds its request.
    let input = ante_sdk::protocol::op_msg(Op::ShellInput(command));
    let op_id = input.id.to_string();
    let shell_id = format!("sh_{}", op_id.trim_start_matches("op_"));
    let hot = store.ante.current_ops().await;
    let Some(ops) = hot else {
        return refused(
            axum::http::StatusCode::CONFLICT,
            "Ante is not connected right now; try again in a moment.".to_string(),
        );
    };
    // Same transaction as a prompt: decide the switch, attach, and send before
    // another request can move the connection under this shell.
    let _attach = store.ante.attach_gate.lock().await;
    // Point the pump at this session before the op goes out: it publishes nothing
    // for an event it cannot attribute, and the output is the answer this request
    // is waiting on. A prompt does the same thing for the same reason.
    if let Ok(mut active) = store.ante.active.lock() {
        *active = Some(id.clone());
    }
    if store.ante.live_id().as_deref() != Some(id.as_str()) {
        // Switching runs through a resume, whose replay the guard drops; the
        // shell op follows, and its output is what this call is waiting on.
        attach_session(&store, &ops, &id, current_permission_mode(&store, &id), &input.id, &op_id, ReplayKind::Shell).await;
    }
    if let Ok(mut waits) = store.ante.shell_waits.lock() {
        waits.insert(op_id.clone(), json!({ "sessionID": id, "shellID": shell_id }));
    }
    if let Err(err) = ops.send(input).await {
        store.ante.clear_replay_guard(&op_id);
        if let Ok(mut waits) = store.ante.shell_waits.lock() {
            waits.remove(&op_id);
        }
        return refused(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not reach Ante: {err}"),
        );
    }
    // The op is out; the answer may take minutes, so do not hold the switch
    // gate while waiting for it.
    drop(_attach);
    // Ante answers once. A host that dies mid-command never does, so the wait is
    // bounded — and the command itself may legitimately run for a while.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    while std::time::Instant::now() < deadline {
        if store.ante.shells.lock().ok().is_some_and(|shells| shells.contains_key(&shell_id)) {
            return axum::http::StatusCode::NO_CONTENT.into_response();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    if let Ok(mut waits) = store.ante.shell_waits.lock() {
        waits.remove(&op_id);
    }
    store.ante.clear_replay_guard(&op_id);
    refused(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "Ante did not report the command's result in time.".to_string(),
    )
}

/// `GET /api/shell/{id}/output` — the whole of what `!command` printed.
///
/// There is nothing to page through: the run is over before the client ever asks,
/// and the text came back in one `ShellOutput`. So this answers the single page
/// that holds all of it, with the cursor already at the end — which is also what
/// tells the client it has caught up.
async fn shell_output(State(store): State<Store>, Path(shell_id): Path<String>) -> Json<Value> {
    let store = store.store_with_shell(&shell_id).unwrap_or(store);
    let payload = store
        .ante
        .shells
        .lock()
        .ok()
        .and_then(|shells| shells.get(&shell_id).cloned());
    match payload {
        Some(payload) => envelope(payload["output"].clone()),
        None => envelope(json!({ "output": "", "cursor": 0, "size": 0, "truncated": false })),
    }
}

/// `GET /api/shell/{id}` — what `/shell`'s output dialog reads before paging.
async fn shell_get(State(store): State<Store>, Path(shell_id): Path<String>) -> Json<Value> {
    let store = store.store_with_shell(&shell_id).unwrap_or(store);
    let payload = store
        .ante
        .shells
        .lock()
        .ok()
        .and_then(|shells| shells.get(&shell_id).cloned());
    match payload {
        Some(payload) => envelope(payload["shell"].clone()),
        None => envelope(json!(null)),
    }
}

/// A refusal in one of the client's declared error shapes, so it reaches the
/// user as a toast instead of an opaque status code. 409 is "busy" (Ante
/// declines a rewind while a turn runs), 400 is "cannot be done here".
fn refused(status: axum::http::StatusCode, message: String) -> Response {
    let message = json!({ "message": message });
    (status, Json(message)).into_response()
}

/// `POST /api/session/{id}/revert/stage` — `/undo`.
///
/// opencode's undo is two-step: this picks the boundary and the edits are made
/// when the client *commits*, which it does on the next submit. Ante's
/// `Op::RewindSession` is a single move, so the shim only records the
/// translation here and performs it on the commit. The reply is the staged
/// revert the dialog and the "nothing to undo" checks read back.
async fn session_revert_stage(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let Some(message_id) = body.get("messageID").and_then(Value::as_str) else {
        return refused(axum::http::StatusCode::BAD_REQUEST, "messageID is required".to_string());
    };
    let Some(turn) = store.ante.turn_of(&id, message_id) else {
        // The common case is a resumed session: Ante was handed those prompts by
        // an earlier process, and it refuses to rewind into them as well.
        return refused(
            axum::http::StatusCode::BAD_REQUEST,
            "This message is from a resumed conversation: Ante can only rewind to a \
             prompt this session sent. Undo works on the current conversation."
                .to_string(),
        );
    };
    store.ante.stage_revert(&id, message_id, &turn);
    // The dialog reads the staged boundary off `session.revert.staged`: it hides
    // that message and everything after it and draws the "N messages will be
    // reverted" strip. Without the event the stage looks like a no-op on screen
    // even though the commit would work. `files` stays empty on purpose — Ante
    // rewinds the conversation, never the working tree, and the dialog prints
    // the file list it is given.
    store.publish_durable(
        "session.revert.staged",
        json!({ "sessionID": id, "revert": { "messageID": message_id, "files": [] } }),
        &id,
    );
    Json(json!({
        "data": { "messageID": message_id },
    }))
    .into_response()
}

/// `DELETE /api/session/{id}/revert` — `/redo`.
///
/// The stage is the shim's own bookkeeping (Ante has not been told anything
/// yet), so dropping it is all a redo needs.
async fn session_revert_clear(State(store): State<Store>, Path(id): Path<String>) -> Response {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    store.ante.clear_revert(&id);
    // Same reason as the stage: the dialog only stops hiding rows and drops its
    // "N messages will be reverted" strip when this event arrives.
    store.publish_durable(
        "session.revert.cleared",
        json!({ "sessionID": id }),
        &id,
    );
    axum::http::StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/session/{id}/revert/commit` — the client submitting after `/undo`.
///
/// This is the one that reaches Ante. It truncates the conversation, so it can
/// be refused (a turn in flight, a boundary Ante cannot restore); the answer is
/// held until `Evt::SessionRewound` or `Evt::Error` comes back, and the
/// client-side truncation rides on that event rather than on this reply.
async fn session_revert_commit(State(store): State<Store>, Path(id): Path<String>) -> Response {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let Some((_, turn)) = store.ante.staged_revert(&id) else {
        // Nothing staged: the client commits unconditionally before submits.
        return axum::http::StatusCode::NO_CONTENT.into_response();
    };
    if store.ante.busy() {
        return refused(
            axum::http::StatusCode::CONFLICT,
            "Ante is still working on this session; stop it before undoing.".to_string(),
        );
    }
    if store.ante.live_id().as_deref() != Some(id.as_str()) {
        return refused(
            axum::http::StatusCode::CONFLICT,
            "Switch to this session before undoing.".to_string(),
        );
    }
    let Ok(turn_id) = turn.parse::<Id>() else {
        store.ante.clear_revert(&id);
        return refused(
            axum::http::StatusCode::BAD_REQUEST,
            format!("Ante cannot rewind to {turn}"),
        );
    };
    let Some(ops) = store.ante.current_ops().await else {
        return refused(
            axum::http::StatusCode::CONFLICT,
            "Ante is not connected right now; try again in a moment.".to_string(),
        );
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Ok(mut slot) = store.ante.rewind_wait.lock() {
        *slot = Some(tx);
    }
    if let Err(err) = ops.send(ante_sdk::protocol::op_msg(Op::RewindSession { to: turn_id })).await {
        log_line(&format!("ante: 回溯发送失败：{err}"));
        store.ante.rewind_wait.lock().ok().map(|mut slot| slot.take());
        return refused(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not reach Ante: {err}"),
        );
    }
    store.ante.clear_revert(&id);
    // Ante answers with `SessionRewound` or `Evt::Error`; the pump settles this.
    // A host that dies mid-rewind never answers, so the wait is bounded.
    match tokio::time::timeout(std::time::Duration::from_secs(30), rx).await {
        Ok(Ok(Ok(()))) => axum::http::StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(Err(message))) => refused(axum::http::StatusCode::CONFLICT, message),
        Ok(Err(_)) => refused(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Ante stopped before answering the rewind.".to_string(),
        ),
        Err(_) => refused(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Ante did not answer the rewind in time.".to_string(),
        ),
    }
}
#[derive(Debug, PartialEq)]
enum FsListFailure {
    NoSlot,
    Read(String),
    Timeout,
}

/// One bounded listing: take a slot for this request, hand the path claim to the
/// blocking thread, and answer within `limit`. A read that overruns `limit` is
/// abandoned on purpose — the picker needs an answer, not a thread parked behind
/// a permission prompt — and its slot goes back with the timeout so the rest of
/// the picker keeps working.
async fn fs_list_within<F>(
    root: String,
    claim: FsListClaim,
    limit: std::time::Duration,
    list: F,
) -> Result<Vec<Value>, FsListFailure>
where
    F: FnOnce(&std::path::Path) -> Vec<Value> + Send + 'static,
{
    let slots = fs_list_slots().clone();
    let permit = match tokio::time::timeout(
        std::time::Duration::from_millis(100),
        slots.acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(FsListFailure::NoSlot),
        Err(_) => return Err(FsListFailure::NoSlot),
    };
    let _permit = permit;
    let path = std::path::PathBuf::from(&root);
    let listing = tokio::time::timeout(
        limit,
        tokio::task::spawn_blocking(move || {
            let _claim = claim;
            list(&path)
        }),
    )
    .await;
    match listing {
        Ok(Ok(entries)) => Ok(entries),
        Ok(Err(err)) => Err(FsListFailure::Read(err.to_string())),
        Err(_) => Err(FsListFailure::Timeout),
    }
}

/// The directory a file-picker request names. Rune sends
/// `location[directory]` plus a relative `path`; the TUI sends an absolute
/// `path` and no location. Both spellings have to land in the same place.
fn fs_root(params: &HashMap<String, String>) -> String {
    let location = params
        .get("location[directory]")
        .or_else(|| params.get("directory"))
        .filter(|value| !value.is_empty())
        .cloned();
    let path = params
        .get("path")
        .filter(|value| !value.is_empty())
        .cloned();
    match (path, location) {
        (Some(path), Some(location)) if !std::path::Path::new(&path).is_absolute() => {
            std::path::Path::new(&location)
                .join(path)
                .to_string_lossy()
                .into_owned()
        }
        (Some(path), _) => path,
        (None, Some(location)) => location,
        (None, None) => default_directory().to_string(),
    }
}

async fn fs_list(
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let base = fs_root(&params);
    let relative_to = params
        .get("location[directory]")
        .or_else(|| params.get("directory"))
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    // The picker retries the same directory while it is open. If the first read
    // is stuck in `read_dir`, do not stack more blocked threads behind it, and
    // do not pretend the folder is empty: an empty array is a valid listing.
    let claim = match fs_list_claim(&base) {
        Some(claim) => claim,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": format!("fs/list is busy reading {base}; retry") })),
            )
                .into_response();
        }
    };
    let listing = fs_list_within(base.clone(), claim, FS_LIST_TIMEOUT, move |path| {
        fs_entries(path, 500, relative_to.as_deref())
    })
    .await;
    match listing {
        Ok(entries) => {
            Json(json!({ "location": location_for(&base), "data": entries })).into_response()
        }
        Err(FsListFailure::NoSlot) => {
            log_line("fs/list: 阻塞池配额已满，先拒绝");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "fs/list has no free blocking slot" })),
            )
                .into_response()
        }
        Err(FsListFailure::Read(err)) => {
            log_line(&format!("fs/list: {base} 读取任务失败：{err}"));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": format!("fs/list failed for {base}") })),
            )
                .into_response()
        }
        Err(FsListFailure::Timeout) => {
            log_line(&format!(
                "fs/list: {base} 在 {}s 内没有返回，返回超时",
                FS_LIST_TIMEOUT.as_secs()
            ));
            // The claim stays with the abandoned read, so retries answer "busy"
            // instead of parking another thread on the same folder; the slot was
            // returned above, so other folders keep listing.
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({ "message": format!("fs/list timed out for {base}") })),
            )
                .into_response()
        }
    }
}

fn upload_path_allowed(path: &std::path::Path) -> bool {
    let root = std::env::temp_dir().join("uploads");
    let has_parent_component = path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir));
    !has_parent_component && path.starts_with(&root)
}

/// Create the upload parent one component at a time, refusing to follow a
/// symlink. `upload_path_allowed` is the lexical half; this is the filesystem
/// half, so a symlink planted inside `uploads` cannot redirect the write.
fn create_upload_parent(
    parent: &std::path::Path,
    root: &std::path::Path,
) -> std::io::Result<()> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "upload root is not a real directory",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(root)?;
        }
        Err(err) => return Err(err),
    }
    let relative = parent.strip_prefix(root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "upload path is outside the upload root",
        )
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symlink in upload path",
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "upload path component is not a directory",
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// `POST /api/experimental/fs/write?path=…` — mobile attachments.
///
/// The Android composer streams a picked file here before sending the prompt,
/// then puts the returned absolute path in the message text. Only the upload
/// directory the shim advertises through `/api/info` (`paths.tmp`) is writable:
/// a path with `..` or one outside `tmp/uploads` is refused, so the route can
/// never be turned into an arbitrary file write.
async fn fs_write(
    Query(params): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(raw_path) = params.get("path").filter(|path| !path.is_empty()) else {
        return bad_request("fs/write needs a path".to_string());
    };
    let path = std::path::PathBuf::from(raw_path);
    if !upload_path_allowed(&path) {
        return bad_request(format!(
            "refusing to write outside {}: {}",
            std::env::temp_dir().join("uploads").display(),
            path.display()
        ));
    }
    if body.len() > MAX_REQUEST_BYTES {
        return bad_request(format!(
            "upload is over {} MB",
            MAX_REQUEST_BYTES / 1024 / 1024
        ));
    }
    let bytes = body.to_vec();
    let write_path = path.clone();
    let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let root = std::env::temp_dir().join("uploads");
        let parent = write_path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "upload path has no parent")
        })?;
        create_upload_parent(parent, &root)?;
        if let Ok(meta) = std::fs::symlink_metadata(&write_path)
            && meta.file_type().is_symlink()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "upload target is a symlink",
            ));
        }
        std::fs::write(&write_path, &bytes)
    })
    .await;
    match written {
        Ok(Ok(())) => Json(json!({ "data": { "path": path.to_string_lossy() } })).into_response(),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            bad_request(format!("refusing upload: {err}"))
        }
        Ok(Err(err)) => {
            log_line(&format!("fs/write: {} 写入失败：{err}", path.display()));
            (StatusCode::INTERNAL_SERVER_ERROR, "upload could not be written\n").into_response()
        }
        Err(err) => {
            log_line(&format!("fs/write: 写入任务失败：{err}"));
            (StatusCode::INTERNAL_SERVER_ERROR, "upload could not be written\n").into_response()
        }
    }
}

/// A tree walk is heavier than a directory listing, but it must not park the
/// shared blocking pool when a mount stalls.
const FS_FIND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Depth-limited search so a stray `@` does not walk the whole disk.
async fn fs_find(
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let query = params.get("query").cloned().unwrap_or_default().to_lowercase();
    let limit: usize = params
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50)
        .min(500);
    let root = fs_root(&params);
    let relative_to = params
        .get("location[directory]")
        .or_else(|| params.get("directory"))
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    // Reuse the file-reader's slot and claim: a stuck walk keeps its permit
    // until the blocking call actually returns, so retries cannot stack threads.
    let permit = match tokio::time::timeout(
        std::time::Duration::from_millis(100),
        fs_list_slots().clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        _ => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "message": "fs/find has no free blocking slot" })),
            )
                .into_response();
        }
    };
    let Some(claim) = fs_list_claim(&root) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "message": format!("fs/find is busy reading {root}; retry") })),
        )
            .into_response();
    };
    // Walking a tree is blocking work; keep it off the async worker.
    let task_root = root.clone();
    let found = tokio::time::timeout(
        FS_FIND_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _claim = claim;
            fs_find_scan(
                std::path::Path::new(&task_root),
                &query,
                limit,
                relative_to.as_deref(),
            )
        }),
    )
    .await;
    match found {
        Ok(Ok(found)) => envelope(json!(found)).into_response(),
        Ok(Err(err)) => {
            log_line(&format!("fs/find: 阻塞任务失败：{err}"));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "message": "fs/find task failed" })),
            )
                .into_response()
        }
        Err(_) => {
            log_line(&format!(
                "fs/find: {root} 在 {}s 内没有返回，返回超时",
                FS_FIND_TIMEOUT.as_secs()
            ));
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({ "message": format!("fs/find timed out for {root}") })),
            )
                .into_response()
        }
    }
}

/// Depth- and entry-bounded search. The caps are what keep a stray `@` from
/// walking the whole disk; `fs_find` runs this on the blocking pool.
fn fs_find_scan(
    root: &std::path::Path,
    query: &str,
    limit: usize,
    relative_to: Option<&std::path::Path>,
) -> Vec<Value> {
    const MAX_DEPTH: usize = 6;
    const MAX_VISITED: usize = 50_000;
    let mut found: Vec<Value> = Vec::new();
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    let mut visited = 0usize;
    while let Some((dir, depth)) = queue.pop_front() {
        if depth > MAX_DEPTH || found.len() >= limit || visited >= MAX_VISITED {
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            visited += 1;
            if visited >= MAX_VISITED {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "node_modules" || name == ".git" {
                continue;
            }
            let is_dir = path.is_dir();
            if name.to_lowercase().contains(query) {
                let shown = relative_to
                    .and_then(|root| path.strip_prefix(root).ok())
                    .unwrap_or(path.as_path());
                found.push(json!({
                    "path": shown.to_string_lossy(),
                    "type": if is_dir { "directory" } else { "file" },
                }));
                if found.len() >= limit {
                    break;
                }
            }
            if is_dir {
                queue.push_back((path, depth + 1));
            }
        }
    }
    found
}

/// Agents, providers and models are not Ante concepts, but the composer needs
/// one of each before it will send: without them the prompt has no model and
/// the client silently refuses to submit.
/// opencode's agents are configs with permissions; Ante's nearest equivalent is
/// the permission mode, so each agent here *is* one — switching is real, not
/// cosmetic. Names are Ante's own (`strict`/`auto`/`yolo`) so the label needs no
/// translation. `shift+tab` cycles them.
const AGENTS: [&str; 3] = ["strict", "auto", "yolo"];

fn agent_description(agent: &str) -> &'static str {
    match agent {
        "strict" => "Ask unless provably safe (Ante's default)",
        "yolo" => "Never ask (skip every check)",
        _ => "Act unless provably dangerous",
    }
}

/// The agent a session reports. It **must** be one of `AGENTS`: the client looks
/// it up, and `submit.ts` silently returns when it cannot resolve one.
fn reported_agent() -> &'static str {
    let configured = configured_permission_mode();
    AGENTS.iter().find(|id| **id == configured).copied().unwrap_or("auto")
}

fn permission_mode_for(agent: &str) -> ante_sdk::protocol::PermissionMode {
    match agent {
        "strict" => ante_sdk::protocol::PermissionMode::Strict,
        "yolo" => ante_sdk::protocol::PermissionMode::Yolo,
        _ => ante_sdk::protocol::PermissionMode::Auto,
    }
}

/// The mode Ante is configured with leads, so a bare `shift+tab` first lands on
/// what the user already expects.
fn configured_permission_mode() -> String {
    match settings().get("permission_mode").and_then(|v| v.as_str()) {
        Some(name) => name.to_string(),
        None => "auto".to_string(),
    }
}

async fn agents(Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    let configured = configured_permission_mode();
    let (provider, model) = active_model();
    let mut order: Vec<&str> = AGENTS.iter().copied().collect();
    order.sort_by_key(|id| if *id == configured { 0 } else { 1 });
    let list: Vec<Value> = order
        .iter()
        .map(|id| {
            let description = agent_description(id);
            json!({
                "id": id,
                "name": id,
                "description": description,
                "mode": "primary",
                "hidden": false,
                "request": { "settings": {}, "headers": {}, "body": {} },
                "permissions": [{ "action": "*", "resource": "*", "effect": "allow" }],
                // The picker shows the model each agent would use; the compiled
                // placeholder is in nobody's catalog, so answer the live pair.
                "model": { "id": model, "providerID": provider },
            })
        })
        .collect();
    envelope_at(&requested_directory(&params), json!(list))
}

async fn models(Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    let mut list = catalog_models().await;
    if list.is_empty() {
        // No readable catalog: still show the model Ante is actually on.
        let (provider, model) = active_model();
        list.push(json!({
            "id": model, "modelID": model, "providerID": provider,
            "name": model.clone(),
            "capabilities": model_capabilities(&Value::Null),
            "variants": EFFORT_LADDER.iter().map(|level| json!({ "id": level })).collect::<Vec<_>>(),
            "time": { "created": now_ms() },
            "cost": [],
            "status": "active",
            "enabled": true,
            "limit": {},
        }));
    }
    envelope_at(&requested_directory(&params), json!(list))
}

/// `GET /api/model/default` — the model a new session starts on.
///
/// Mobile clients preselect this before the first prompt; older shims had no
/// route, so their composer opened with no model chip. Ante's active pair is
/// the honest answer, and the variants are the same ladder `/api/model` reports
/// for it.
async fn model_default() -> Json<Value> {
    let (provider, model) = active_model();
    Json(json!({
        "data": {
            "id": model,
            "modelID": model,
            "providerID": provider,
            "name": model,
            "capabilities": {},
            "variants": EFFORT_LADDER.iter().map(|level| json!({ "id": level })).collect::<Vec<_>>(),
            "time": { "created": now_ms() },
            "cost": [],
            "status": "active",
            "enabled": true,
            "limit": {},
        }
    }))
}

async fn config() -> Json<Value> {
    // Bare array: the client calls findLast on it.
    Json(json!([]))
}

async fn config_providers() -> Json<Value> {
    envelope(json!({ "providers": [], "default": {} }))
}

async fn providers(Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    let mut list = catalog_providers().await;
    if list.is_empty() {
        let provider = env_or("ANTEX_PROVIDER", PROVIDER);
        list.push(json!({
            "id": provider, "name": provider, "activation": "auto", "package": provider,
        }));
    }
    envelope_at(&requested_directory(&params), json!(list))
}

async fn migration() -> Json<Value> {
    Json(json!({ "status": "completed" }))
}

/// `GET /api/experimental/flag` — the client caches feature flags by location.
/// The object (not the fallback's array) is what its `flags.flag(key)` reads.
async fn experimental_flag(Query(params): Query<HashMap<String, String>>) -> Json<Value> {
    envelope_at(&requested_directory(&params), json!({}))
}

/// `GET /api/experimental/client-mcp` — a bare boolean, not an envelope.
async fn experimental_client_mcp() -> Json<Value> {
    Json(json!(false))
}

/// `GET /api/experimental/voice/models` — no voice models on this backend.
async fn experimental_voice_models() -> Json<Value> {
    Json(json!({ "data": { "models": [] } }))
}

async fn plugins() -> Json<Value> {
    envelope(json!([]))
}

/// `/api/form` — the server-wide pending-question list.
///
/// The TUI asks per session (`/api/session/{id}/form`), but the Android client's
/// request dock reads this global route after `form.created` and filters the
/// rows by its own session family. Serving only the per-session route left that
/// dock empty, so an `AskUser` call looked like it had no options.
///
/// The shim deliberately does not filter by `location[directory]`: Ante is one
/// backend serving sessions in several folders, and the form's own location is
/// the shim's default. The client's family filter is the authoritative one.
async fn forms_all(State(store): State<Store>) -> Json<Value> {
    Json(json!({ "data": store.all_forms() }))
}

async fn empty_reads() -> Json<Value> {
    envelope(json!([]))
}

/// `/api/experimental/usage/limits`: OpenCode Console's budgets.
///
/// The client types this as `UsageLimitsInfo | null` and reads `info.budgets`
/// straight through, so the generic fallback's `data: []` (an array where an
/// object is expected) left `budgets` undefined and crashed the model picker
/// with `undefined is not an object (evaluating 't.budgets.flatMap')`.
/// `null` is the client's own "not signed in to Console" answer: it unsets the
/// budget rows and the `▼ Limit` card without asking any further questions.
/// Ante has no Console workspace, so that is the honest reply.
async fn usage_limits() -> Json<Value> {
    envelope(json!(null))
}

/// `/api/session/active` and friends: the client's submit path reads
/// `.info.project.id`, and the phone's home screen uses the keys to draw live
/// indicators. The shim drives one session at a time, so that session is the
/// map's only entry.
async fn active_session(State(store): State<Store>) -> Json<Value> {
    let mut data = serde_json::Map::new();
    for runtime in store.all_stores() {
        let label = runtime.session.clone();
        for id in runtime.ante.active_execution_ids() {
            data.insert(
                id.clone(),
                json!({
                    "type": "root",
                    "status": runtime.ante.execution_json(&id)["phase"],
                }),
            );
        }
        if let Some(id) = label
            && runtime.ante.busy()
            && !data.contains_key(&id)
        {
            data.insert(id, json!({ "type": "root" }));
        }
    }
    Json(json!({ "data": data }))
}

/// The title a rename wrote, and the file it lives in.
///
/// Ante has titles of its own (`SessionUpdate.title`, echoed back in `SessionInfo`),
/// but it only tells us about them while it is driving the session — the session
/// *picker* is built off the directory, so a rename writes this file next to
/// Ante's own. Ante neither reads nor rewrites it: it owns `meta.json`,
/// `events.jsonl` and its snapshot, and this is not one of those.
fn title_file(dir: &str) -> std::path::PathBuf {
    ante_home().join("sessions").join(dir).join("title.txt")
}

fn title_override(dir: &str) -> Option<String> {
    let text = std::fs::read_to_string(title_file(dir)).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| clean_title(text))
}

/// Set the title, or (`None`) drop the override so the derived one shows again.
///
/// Nothing is written for a session Ante has not opened yet: a directory holding
/// only `title.txt` would show up as an archive with nothing in it, while a rename
/// before the first prompt has nothing to persist anyway (the name shows in the
/// open session either way).
fn write_title(dir: &str, title: Option<&str>) {
    let dir = ante_home().join("sessions").join(dir);
    if !dir.is_dir() {
        log_line(&format!("rename: {} 还没有存档目录，标题只留在内存里", dir.display()));
        return;
    }
    let path = dir.join("title.txt");
    match title.map(str::trim).filter(|text| !text.is_empty()) {
        Some(title) => {
            let _ = std::fs::write(&path, format!("{title}\n"));
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// What the session is called with no rename to go on: Ante's own summary of the
/// first thing asked, or the same fact read back off the log when the turn that
/// would have written the summary never ended.
fn derived_title(dir: &str) -> String {
    if let Some(title) = title_override(dir) {
        return title;
    }
    if let Some(title) = session_meta(dir)
        .and_then(|meta| meta.get("first_user_message").and_then(|v| v.as_str()).map(str::to_string))
    {
        return clean_title(&title);
    }
    log_title(dir).unwrap_or_else(|| "untitled".into())
}

/// A title fit for a terminal: one line, no control characters, at most 60 chars.
///
/// Titles reach the client as OSC window titles. OpenTUI's native control
/// rejects C0/DEL/C1 with `InvalidArgument`, and a throw from the title effect
/// used to kill the session — while Ante's own title can be a slice of the first
/// prompt, newlines included. Flatten them before anything stores or publishes it.
fn clean_title(text: &str) -> String {
    short(
        &text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>(),
        60,
    )
}

/// When a session started and what was first asked, read off its event log.
///
/// `meta.json` is Ante's own summary and Ante writes it when a turn *ends* — so a
/// session that never finished one (paused on a question, then the process was
/// killed) has `events.jsonl` and nothing else. Skipping those directories is why
/// such a session reads as deleted when nothing touched it; the log carries the
/// same two facts.
fn events_head(id: &str) -> Option<(i64, String)> {
    let raw = std::fs::read_to_string(ante_home().join("sessions").join(id).join("events.jsonl")).ok()?;
    let mut created = None;
    for line in raw.lines() {
        let Ok(wrapper) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        created = wrapper
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|when| when.timestamp_millis());
        if created.is_some() {
            break;
        }
    }
    Some((created.unwrap_or_else(now_ms), derived_title(id)))
}

/// The title the *log* implies: the first thing the user asked.
fn log_title(id: &str) -> Option<String> {
    let raw = std::fs::read_to_string(ante_home().join("sessions").join(id).join("events.jsonl")).ok()?;
    // (turn id, text), in log order. A rewind removes the input that started the
    // turn it names and every input after it — Ante 0.3.5 appends the rewind
    // record instead of rewriting the log, so the first prompt in the file may be
    // one the user already undid.
    let mut inputs: Vec<(Option<String>, String)> = Vec::new();
    for line in raw.lines() {
        let Ok(wrapper) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(event) = wrapper.get("event") else {
            continue;
        };
        if let Some(text) = event.get("UserInput").and_then(|v| v.as_str()) {
            inputs.push((
                wrapper.get("parent").and_then(|v| v.as_str()).map(str::to_string),
                text.to_string(),
            ));
            continue;
        }
        let Some(to) = event.get("SessionRewound").and_then(|v| v.get("to")).and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(index) = inputs.iter().position(|(parent, _)| parent.as_deref() == Some(to)) {
            inputs.truncate(index);
        }
    }
    let (_, text) = inputs.first()?;
    // The log keeps the staged mentions and Ante's expansion of them; a title is
    // the message, not the paths.
    let (shown, _) = attachments::from_log(text);
    let shown = if shown.trim().is_empty() { text.clone() } else { shown };
    Some(short(&shown.replace(['\n', '\r'], " "), 60))
}

/// Whether Ante has this session on disk. `meta.json` is the stricter test and
/// the wrong one: it only appears at `TurnEnd`, so a session killed mid-turn has
/// its log and no summary — and treating that as "not a real session" both hides
/// it from the picker and makes the next prompt start a *fresh* Ante session
/// instead of continuing it.
fn stored_session(id: &str) -> bool {
    safe_id(id) && ante_home().join("sessions").join(id).is_dir()
}

/// Session ids are a single path component. Anything else (a slash, `..`) would
/// let a request name a directory outside `~/.ante/sessions`.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The id opencode minted for a session, written next to Ante's archive so the
/// mapping survives a restart. The public id is this one when it exists: the
/// creating client already uses it, and the list hands it to every other client
/// — one id for one conversation, instead of a client id and an archive id that
/// each client can pick independently.
const CLIENT_ID_FILE: &str = "client_id.txt";

/// The durable alias index: client id → Ante archive id, one plain JSON object
/// under `sessions/`. It is written at `SessionStart`, before Ante has created
/// the archive directory, so it does not depend on the sidecar's timing. It is
/// also the file to edit by hand when a mapping has to be repaired.
const CLIENT_INDEX_FILE: &str = "client_ids.json";

/// Serializes the read-modify-write of the index across runtimes. The sidecar
/// writes are per-directory and need no lock.
static CLIENT_INDEX_LOCK: Mutex<()> = Mutex::new(());

fn client_id_file(archive: &str) -> std::path::PathBuf {
    ante_home().join("sessions").join(archive).join(CLIENT_ID_FILE)
}

fn client_index_file() -> std::path::PathBuf {
    ante_home().join("sessions").join(CLIENT_INDEX_FILE)
}

/// The index as stored. A missing file is empty; a corrupt one is treated as
/// empty rather than overwritten, so a hand-edit with a typo cannot silently
/// erase every other pair. The sidecars still answer in that case.
fn read_client_index() -> std::collections::BTreeMap<String, String> {
    let Ok(raw) = std::fs::read(client_index_file()) else {
        return std::collections::BTreeMap::new();
    };
    serde_json::from_slice(&raw).unwrap_or_default()
}

fn write_client_index_file(map: &std::collections::BTreeMap<String, String>) {
    let path = client_index_file();
    // A hand-edited file with a typo must survive: overwriting it would erase
    // every other pair while the user is trying to repair one.
    if let Ok(existing) = std::fs::read(&path)
        && serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&existing).is_err()
    {
        log_line(&format!(
            "session: {CLIENT_INDEX_FILE} 解析失败，保留原文件等手工修复"
        ));
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(parent);
    let tmp = parent.join(format!(".{CLIENT_INDEX_FILE}.{}.tmp", std::process::id()));
    let Ok(raw) = serde_json::to_vec_pretty(map) else {
        return;
    };
    if std::fs::write(&tmp, raw).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if let Err(err) = std::fs::rename(&tmp, &path) {
            log_line(&format!("session: 写入 {CLIENT_INDEX_FILE} 失败：{err}"));
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Record the pair in the durable index. Unlike the sidecar this needs no
/// archive directory, so it lands while the session is first announced. One
/// public id names one archive; a stale entry whose archive is gone is pruned
/// so a deleted session does not block the id forever.
fn write_client_index(archive: &str, client: &str) {
    if !safe_id(archive) || !safe_id(client) || client == archive || stored_session(client) {
        return;
    }
    let _guard = CLIENT_INDEX_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut map = read_client_index();
    // Do not prune entries whose archive directory is missing: Ante creates
    // it after SessionStart, and another session starting in that window used
    // to delete the first one's pair.
    if let Some(owner) = map.get(client) {
        if owner == archive {
            return;
        }
        log_line(&format!(
            "session: 公开 id {client} 已属于另一条会话，忽略 {archive}"
        ));
        return;
    }
    if let Some((existing, _)) = map.iter().find(|(_, owner)| owner.as_str() == archive) {
        if existing != client {
            log_line(&format!(
                "session: {archive} 已有公开 id {existing}，忽略新的 {client}"
            ));
            return;
        }
        return;
    }
    map.insert(client.to_string(), archive.to_string());
    write_client_index_file(&map);
}

/// Drop the archive's entry when the session itself is deleted.
fn remove_client_index(archive: &str) {
    let _guard = CLIENT_INDEX_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut map = read_client_index();
    let before = map.len();
    map.retain(|_, owner| owner != archive);
    if map.len() != before {
        write_client_index_file(&map);
    }
}

fn read_client_id(archive: &str) -> Option<String> {
    let raw = std::fs::read_to_string(client_id_file(archive)).ok()?;
    let id = raw.trim();
    // A sidecar that points at a directory of its own would make two sessions
    // share one public id; refuse it and fall back to the archive name.
    (safe_id(id) && id != archive && !stored_session(id)).then(|| id.to_string())
}

/// The id the session list and the clients should use. The archive name is the
/// fallback for sessions created directly by Ante, which have no client id.
fn public_id_for(archive: &str) -> String {
    if let Some(client) = read_client_id(archive) {
        return client;
    }
    let client = read_client_index().into_iter().find_map(|(client, owner)| {
        (owner == archive && safe_id(&client) && !stored_session(&client)).then_some(client)
    });
    match client {
        Some(client) => {
            // The archive directory exists now (the list only sees real
            // directories), so put the sidecar next to it as well. The index is
            // what survives the window before Ante creates the directory.
            write_client_id(archive, &client);
            client
        }
        None => archive.to_string(),
    }
}

/// Persist the client id → archive pair atomically. First writer wins: if the
/// file already names a different client, keep it and log the conflict rather
/// than silently re-pointing a live conversation.
fn write_client_id(archive: &str, client: &str) {
    if !safe_id(client) || client == archive || stored_session(client) {
        return;
    }
    // One public id may name only one archive; a second sidecar claiming it
    // would make the session list show two rows with the same id.
    if archive_for_id(client).is_some_and(|owner| owner != archive) {
        log_line(&format!(
            "session: 公开 id {client} 已属于另一条会话，忽略 {archive}"
        ));
        return;
    }
    let dir = ante_home().join("sessions").join(archive);
    if !dir.is_dir() {
        return;
    }
    let path = dir.join(CLIENT_ID_FILE);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let existing = existing.trim();
        if existing == client {
            return;
        }
        if !existing.is_empty() {
            log_line(&format!(
                "session: {archive} 已有公开 id {existing}，忽略新的 {client}"
            ));
            return;
        }
    }
    let tmp = dir.join(format!(".{CLIENT_ID_FILE}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, format!("{client}\n")).is_ok() {
        if let Err(err) = std::fs::rename(&tmp, &path) {
            log_line(&format!("session: 写入 {archive}/{CLIENT_ID_FILE} 失败：{err}"));
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Resolve any spelling of a session to the archive directory on disk. The
/// index and the sidecars are the durable halves of the alias map; the runtime's
/// in-memory map covers a session that started before either was written.
fn archive_for_id(id: &str) -> Option<String> {
    if stored_session(id) {
        return Some(id.to_string());
    }
    if let Some(archive) = read_client_index().get(id).cloned()
        && stored_session(&archive)
    {
        return Some(archive);
    }
    let entries = std::fs::read_dir(ante_home().join("sessions")).ok()?;
    entries.flatten().find_map(|entry| {
        let dir = entry.file_name().to_string_lossy().into_owned();
        (read_client_id(&dir).as_deref() == Some(id)).then_some(dir)
    })
}

/// Load every persisted client id into the alias maps at startup, so a session
/// opened by its public id can still be resumed after a restart.
fn hydrate_aliases(store: &Store) {
    let Ok(entries) = std::fs::read_dir(ante_home().join("sessions")) else {
        return;
    };
    for entry in entries.flatten() {
        let archive = entry.file_name().to_string_lossy().into_owned();
        let Some(client) = read_client_id(&archive) else {
            continue;
        };
        if let Ok(mut archives) = store.ante.archives.lock() {
            archives.insert(client.clone(), archive.clone());
        }
        if let Ok(mut aliases) = store.runtime_aliases.lock() {
            aliases.insert(client.clone(), client.clone());
            aliases.insert(archive, client);
        }
    }
    // The index covers sessions whose archive directory did not exist when the
    // sidecar would have been written — the normal case for a fresh session.
    for (client, archive) in read_client_index() {
        if !safe_id(&client)
            || !safe_id(&archive)
            || client == archive
            || stored_session(&client)
            || !stored_session(&archive)
        {
            continue;
        }
        if let Ok(mut archives) = store.ante.archives.lock() {
            archives.insert(client.clone(), archive.clone());
        }
        if let Ok(mut aliases) = store.runtime_aliases.lock() {
            aliases.insert(client.clone(), client.clone());
            aliases.insert(archive, client);
        }
    }
}

/// Ante keeps its sessions on disk; opencode wants a session list, so this reads
/// that directory and maps it into `Session.Info`.
///
/// The expensive part is the effort lookup: every session's answer lives in its
/// `events.jsonl`, and those logs total hundreds of megabytes. Do that pass in
/// parallel before the mapping loop; the loop then reads every answer from
/// [`EFFORT_CACHE`]. The order of the finished list is still fixed by the sort
/// below, so the worker count cannot change the response.
fn ante_sessions(store: &Store) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(ante_home().join("sessions")) else {
        return Vec::new();
    };
    let entries: Vec<_> = entries.flatten().collect();
    let dirs: Vec<String> = entries
        .iter()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    warm_efforts(&dirs);
    // One snapshot for the whole list: `settings()` parses the file every time it
    // is called, and the old loop asked for it once per session (agent and saved
    // level each).
    let settings = settings();

    let mut sessions: Vec<(i64, Value)> = entries
        .into_iter()
        .filter_map(|entry| {
            let dir = entry.file_name().to_string_lossy().into_owned();
            let meta = session_meta(&dir);
            let (created, title, tokens, model, provider) = match meta.as_ref() {
                Some(meta) => {
                    let created = meta
                        .get("started_time")
                        .and_then(|v| v.as_str())
                        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                        .map(|when| when.timestamp_millis())
                        .unwrap_or_else(now_ms);
                    let title = derived_title(&dir);
                    let usage = meta.get("usage").cloned().unwrap_or_else(|| json!({}));
                    let tokens = tokens_json(
                        usage.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                        usage.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                    );
                    let model = meta
                        .get("model")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| env_or("ANTEX_MODEL", MODEL));
                    let provider = meta
                        .get("provider")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| env_or("ANTEX_PROVIDER", PROVIDER));
                    (created, title, tokens, model, provider)
                }
                // No summary yet: the session is still real. Its own turn never
                // ended, so the model has to come from what Ante is configured
                // on now — the log does not record it.
                None => {
                    let (created, title) = events_head(&dir)?;
                    let (provider, model) = active_model();
                    (created, title, tokens_json(0, 0), model, provider)
                }
            };
            // The public id is the client's own id when the sidecar has one,
            // so every client opening this row uses the same spelling as the
            // runtime's key. The archive name is only the fallback.
            let id = public_id_for(&dir);
            let directory = meta
                .as_ref()
                .and_then(|meta| meta.get("dir"))
                .and_then(Value::as_str)
                .filter(|directory| !directory.is_empty())
                .map(str::to_string)
                .unwrap_or_else(default_directory);
            let updated = session_updated_ms(&dir, created);
            let agent = store.agent_for(&id);
            let info = json!({
                "id": id,
                "projectID": "prj_shim",
                "agent": agent,
                "model": {
                    "id": model,
                    "providerID": provider,
                    // The picker draws its `/variants` selection from this, so it
                    // has to answer with the level that will run even before the
                    // session has a log of its own.
                    "variant": session_variant_in(&dir, &model, &settings),
                },
                "cost": 0,
                "tokens": tokens,
                "time": { "created": created, "updated": updated },
                "title": title,
                // `/api/location` echoes the directory the client asks about,
                // so real per-session directories are safe to report now.
                "location": loc_for(&directory),
            });
            Some((created, info))
        })
        .collect();

    // Newest first, which is the order the picker shows.
    sessions.sort_by(|a, b| b.0.cmp(&a.0));
    let sessions = sessions.into_iter().map(|(_, info)| info).collect();
    // The first list after a restart may have had to read logs that were not in
    // the on-disk cache yet; persist those answers so the next start does not
    // repeat the walk.
    save_effort_cache();
    sessions
}

/// Fill [`EFFORT_CACHE`] for every session before the list is built. On a warm
/// cache this is just one `stat` per log; on a cold one it spreads the reads over
/// the available cores instead of walking half a gigabyte on one thread.
fn warm_efforts(dirs: &[String]) {
    if dirs.is_empty() {
        return;
    }
    let workers = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        .clamp(1, 8);
    if workers == 1 || dirs.len() < 2 {
        for dir in dirs {
            let _ = recorded_effort(dir);
        }
        return;
    }
    let chunk = dirs.len().div_ceil(workers);
    std::thread::scope(|scope| {
        for part in dirs.chunks(chunk) {
            scope.spawn(move || {
                for dir in part {
                    let _ = recorded_effort(dir);
                }
            });
        }
    });
}

/// Clears delete tombstones even when the handler returns early.
struct DeletingGuard {
    store: Store,
    sessions: Vec<String>,
}

impl Drop for DeletingGuard {
    fn drop(&mut self) {
        for session in &self.sessions {
            self.store.end_deleting(session);
        }
    }
}

/// `DELETE /api/session/{id}` — what `ctrl+d` (pressed twice) in the sessions
/// picker calls. The archive is Ante's, so removing the directory is what makes
/// the delete real for every front end rather than only hiding the row here.
async fn session_delete(State(store): State<Store>, Path(id): Path<String>) -> Response {
    let shared = store.clone();
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    if !safe_id(&id) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({ "message": format!("unknown session id: {id}") })),
        )
            .into_response();
    }
    let canonical = shared.canonical_session(&id);
    if !shared.begin_deleting(&canonical) {
        return (
            axum::http::StatusCode::CONFLICT,
            Json(json!({ "message": "this session is already being deleted" })),
        )
            .into_response();
    }
    let mut _deleting = DeletingGuard {
        store: shared.clone(),
        sessions: vec![canonical.clone()],
    };
    // A shell, rewind or fork holds an `OpSender` and waits for an answer that
    // can take minutes. Unlinking the archive under it lets Ante write its final
    // snapshot into a path that is already gone (or rebuild the directory).
    let shell_waiting = store
        .ante
        .shell_waits
        .lock()
        .map(|waits| !waits.is_empty())
        .unwrap_or(true);
    let rewind_waiting = store
        .ante
        .rewind_wait
        .lock()
        .map(|wait| wait.is_some())
        .unwrap_or(true);
    let fork_waiting = store
        .ante
        .fork_wait
        .lock()
        .map(|wait| wait.is_some())
        .unwrap_or(true);
    if shell_waiting || rewind_waiting || fork_waiting {
        return (
            axum::http::StatusCode::CONFLICT,
            Json(json!({
                "message": "this session has a shell, rewind or fork in flight; finish it before deleting"
            })),
        )
            .into_response();
    }
    // The client's own new sessions carry the id *it* invented, while the
    // archive on disk is named after Ante's id; `SessionStart` gave us the pair.
    // Tombstone the archive spelling too before `close_runtime` drops the alias.
    let Some(archive) = store.ante.archive_of(&id) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({ "message": format!("no archive for session {id}") })),
        )
            .into_response();
    };
    if archive != canonical {
        if !shared.begin_deleting_raw(&archive) {
            return (
                axum::http::StatusCode::CONFLICT,
                Json(json!({ "message": "this session is already being deleted" })),
            )
                .into_response();
        }
        _deleting.sessions.push(archive.clone());
    }
    let dir = ante_home().join("sessions").join(&archive);
    // Ante appends to the log while a turn runs; pulling the directory out from
    // under the live turn would leave it writing into a path that is gone.
    if store.ante.busy() && store.ante.live_id().as_deref() == Some(canonical.as_str()) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({ "message": "this session is running; interrupt it (Esc) before deleting" })),
        )
            .into_response();
    }
    // Stop the worker before unlinking its log; otherwise the Ante child can
    // write a final meta/dialog snapshot into a directory that is already gone.
    let runtime = shared.existing_runtime(&id);
    shared.close_runtime(&id);
    if let Some(runtime) = runtime {
        let mut exited = runtime.exited.subscribe();
        // The child learns to exit from its closed stdin; give it a moment to
        // finish its final write. A wedged child must not block the delete.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            exited.wait_for(|exited| *exited),
        )
        .await;
    }
    let removed = run_blocking_for(
        "session delete",
        std::time::Duration::from_secs(10),
        move || std::fs::remove_dir_all(&dir),
    )
    .await;
    match removed {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "message": format!("cannot delete {id}: {err}") })),
            )
                .into_response();
        }
        Err(status) => {
            return (
                status,
                Json(json!({ "message": format!("cannot delete {id}: timed out") })),
            )
                .into_response();
        }
    }
    // The index outlives the directory; a stale pair would let a later lookup
    // resolve the deleted id to an archive that is no longer there.
    remove_client_index(&archive);
    if let Ok(mut sessions) = store.sessions.lock() {
        sessions.retain(|session| session["id"] != id.as_str() && session["id"] != archive.as_str());
    }
    let _ = store
        .pending
        .lock()
        .map(|mut queues| queues.remove(&store.canonical_session(&id)));
    store.save_pending();
    if let Ok(mut archives) = store.ante.archives.lock() {
        archives.retain(|client, name| client != &id && name != &archive);
    }
    // The runtime aliases are the other half of the pair; leaving them behind
    // would make a later request for the deleted id resolve to a runtime that
    // no longer has an archive.
    if let Ok(mut aliases) = store.runtime_aliases.lock() {
        aliases.remove(&id);
        aliases.remove(&archive);
    }
    // The next prompt for this id has to resolve from scratch: the archive it
    // would have resumed is the one just removed.
    if store.ante.live_id().as_deref() == Some(id.as_str())
        && let Ok(mut live) = store.ante.live.lock()
    {
        *live = None;
    }
    log_line(&format!("session: 删除会话 {id}（存档 {archive}，即 ~/.ante/sessions/{archive}/）"));
    store.ante.clear_execution(&id);
    store.forget_deliveries(&id);
    crate::features::pty::remove_session(&id);
    crate::features::pty::remove_session(&archive);
    store.publish_durable("session.deleted", json!({ "sessionID": id }), &id);
    axum::http::StatusCode::NO_CONTENT.into_response()
}

async fn sessions_list(
    State(store): State<Store>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let mut sessions = run_blocking("session list", move || ante_sessions(&store)).await?;
    // Search is a title filter, as upstream's `?search=` is.
    if let Some(search) = params
        .get("search")
        .map(|search| search.trim().to_lowercase())
        .filter(|search| !search.is_empty())
    {
        sessions.retain(|session| {
            session["title"]
                .as_str()
                .map(|title| title.to_lowercase().contains(&search))
                .unwrap_or(false)
        });
    }
    // Ante does not record a parent relationship on disk, so the shim cannot
    // produce a child list; `parentID=null` (what the home screen asks for) is
    // every session it knows, and any concrete parent is honestly empty.
    if params
        .get("parentID")
        .map(|parent| !parent.is_empty() && parent != "null")
        .unwrap_or(false)
    {
        sessions.clear();
    }
    // Ante has no archive concept either; `archived=true` is empty, `false`
    // leaves the list alone.
    if params.get("archived").map(|archived| archived == "true").unwrap_or(false) {
        sessions.clear();
    }
    let ascending = params.get("order").map(|order| order == "asc").unwrap_or(false);
    if ascending {
        sessions.reverse();
    }
    // Cursors are the last row's id, not an offset: a live list grows at the
    // newest end, so an offset would skip rows as the conversation moves.
    if let Some(cursor) = params.get("cursor").filter(|cursor| !cursor.is_empty()) {
        match sessions.iter().position(|session| session["id"] == cursor.as_str()) {
            Some(index) => {
                sessions.drain(..=index);
            }
            None => sessions.clear(),
        }
    }
    let limit = params
        .get("limit")
        .and_then(|limit| limit.parse::<usize>().ok())
        .filter(|limit| *limit > 0);
    let next = if let Some(limit) = limit {
        if sessions.len() > limit {
            sessions.truncate(limit);
            sessions
                .last()
                .and_then(|session| session["id"].as_str())
                .map(str::to_string)
        } else {
            None
        }
    } else {
        None
    };
    let cursor = next
        .map(|next| json!({ "next": next }))
        .unwrap_or_else(|| json!({}));
    Ok(Json(json!({ "data": sessions, "cursor": cursor })))
}

async fn session_create(
    State(store): State<Store>,
    Query(params): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> Json<Value> {
    if let Some(path) = std::env::var_os("ANTE_SHIM_TRACE") {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(
                format!("CREATE {:?}\n", body.as_ref().map(|Json(v)| v)).as_bytes(),
            );
        }
    }
    // The client picks the session id and the agent; honour both. Ignoring the
    // id made the two sides disagree about which session was open.
    let id = body
        .as_ref()
        .and_then(|Json(value)| value.get("id"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| uid("ses"));
    // OpenCode v2 has no device field; its only client-supplied identity hook is
    // the opaque `metadata`. Log it (and the UA from `log_request`) only when the
    // diagnostic switch is on, so we can see what the phone actually sends.
    if client_logging()
        && let Some(metadata) = body.as_ref().and_then(|Json(value)| value.get("metadata"))
    {
        log_line(&format!(
            "client: POST /api/session metadata={}",
            value_hint(metadata, 400)
        ));
    }
    // The mobile client retries a create whose answer was lost with the same
    // id. Answering from the existing row keeps the list single and avoids a
    // second `session.created`.
    if let Some(existing) = store.session(&id) {
        return Json(json!({ "data": existing }));
    }
    let agent = body
        .as_ref()
        .and_then(|Json(value)| value.get("agent"))
        .and_then(|value| value.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| reported_agent().to_string());
    if let Ok(mut slot) = store.ante.agent.lock() {
        *slot = agent.clone();
    }
    if let Ok(mut agents) = store.ante.agents.lock() {
        agents.insert(id.clone(), agent);
    }
    if let Some(model) = body.as_ref().and_then(|Json(value)| value.get("model"))
        && let (Some(id), Some(provider)) = (
            model.get("id").and_then(|value| value.as_str()),
            model.get("providerID").and_then(|value| value.as_str()),
        )
        && let Ok(mut slot) = store.ante.model.lock()
    {
        *slot = Some((provider.to_string(), id.to_string()));
    }
    // A variant on the create payload is the same effort pick the model switch
    // carries, with the same meaning: the payload's choice wins outright. A
    // create that names *no* level says nothing, though — the client sends that
    // on startup — so the slot keeps whatever was already in force instead of
    // being cleared. Clearing it made the live session answer `default`, the
    // client re-commit that "no level", and `persist_choice` drop the saved one.
    if let Some(model) = body.as_ref().and_then(|Json(value)| value.get("model"))
        && let Some(picked) = variant_of(model)
        && let Ok(mut slot) = store.ante.effort.lock()
    {
        *slot = Some(picked);
    }
    // The first prompt of a session carries the pick the home screen made, so a
    // choice can arrive here without ever passing through the model switch. It
    // outlives the process the same way, and a repeat of the stored pair is a
    // no-op inside `persist_choice`.
    if let Some(model) = body.as_ref().and_then(|Json(value)| value.get("model"))
        && let (Some(provider), Some(id)) = (
            model.get("providerID").and_then(|value| value.as_str()),
            model.get("id").and_then(|value| value.as_str()),
        )
    {
        let picked = variant_of(model);
        let effort = match picked.as_deref() {
            Some(level) => EffortChoice::Set(level),
            // The client creates a session at startup without naming a level;
            // that says nothing about the stored one, so it must survive.
            None => EffortChoice::Keep,
        };
        if let Err(err) = persist_choice(provider, id, effort) {
            log_line(&format!("session: settings.json 写入失败：{err}"));
        }
    }
    // The mobile new-session sheet picks a folder; Ante reads the cwd at
    // `StartSession`, which waits for the first prompt. Remember it now so the
    // session actually starts there, and report it in the create response.
    let directory = body
        .as_ref()
        .and_then(|Json(value)| value.get("location"))
        .and_then(|location| location.get("directory"))
        .and_then(Value::as_str)
        .or_else(|| {
            body.as_ref()
                .and_then(|Json(value)| value.get("directory"))
                .and_then(Value::as_str)
        })
        .or_else(|| params.get("location[directory]").map(String::as_str))
        .or_else(|| params.get("directory").map(String::as_str))
        .map(str::to_string)
        .filter(|directory| !directory.is_empty());
    let directory = match directory {
        Some(directory) => {
            let probe = directory.clone();
            match run_blocking_for(
                "session directory",
                std::time::Duration::from_secs(2),
                move || std::path::Path::new(&probe).is_dir(),
            )
            .await
            {
                Ok(true) => Some(directory),
                Ok(false) => {
                    log_line(&format!(
                        "session: 忽略不存在的目录 {directory}，使用默认目录"
                    ));
                    None
                }
                Err(_) => {
                    log_line(&format!(
                        "session: 目录 {directory} 无法在 2s 内确认，使用默认目录"
                    ));
                    None
                }
            }
        }
        None => None,
    };
    if let Some(directory) = &directory {
        store.remember_dir(&id, directory);
    }
    let info_directory = directory.clone().unwrap_or_else(default_directory);
    let mut info = session_info_with_dir(
        &id,
        "Ante session",
        store.current_model(),
        &store.shown_variant(),
        &info_directory,
    );
    info["agent"] = json!(store.agent_for(&id));
    if let Ok(mut sessions) = store.sessions.lock() {
        sessions.retain(|session| session["id"] != id.as_str());
        sessions.push(info.clone());
    }
    store.publish_durable("session.created", json!({ "sessionID": id }), &id);
    store.ante.set_execution(&id, ExecutionPhase::Idle, None, None);
    Json(json!({ "data": info }))
}

fn session_meta(id: &str) -> Option<Value> {
    let raw = std::fs::read_to_string(ante_home().join("sessions").join(id).join("meta.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// The last write to a session's log is the best cheap "updated" timestamp:
/// Ante only writes `meta.json` at turn end, and the phone sorts by this field.
fn session_updated_ms(id: &str, created: i64) -> i64 {
    std::fs::metadata(ante_home().join("sessions").join(id).join("events.jsonl"))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(created)
}

/// The pair a session actually ran, as Ante recorded it — not the one Ante is
/// configured on now, which says nothing about an old session.
fn meta_model(meta: &Value) -> (String, String) {
    match (
        meta.get("provider").and_then(|v| v.as_str()),
        meta.get("model").and_then(|v| v.as_str()),
    ) {
        (Some(provider), Some(model)) => (provider.to_string(), model.to_string()),
        _ => active_model(),
    }
}

/// The session's own metadata, read back from Ante. Returning a synthesized one
/// loses the real directory, and the client uses that to decide whether the
/// session belongs to the location it is showing.
/// The level a session should *show*, which is not always one Ante echoed back.
///
/// Order matters:
/// 1. what Ante last resolved for this session (the log) — the truth for a
///    session that has run;
/// 2. the level saved for this model in `settings.json` — a fresh session has no
///    log yet, but the user's saved pick is what will actually run;
/// 3. `default`, meaning nothing overrides the catalog.
///
/// Skipping step 2 is what made a restart show `Default` while the turn ran at
/// the saved level: the picker drew an unset override and the client, seeing
/// nothing, re-committed "no level" and wiped it for real.
fn session_variant(id: &str, model: &str) -> String {
    // The effort log lives next to Ante's archive, not under the client id.
    let archive = archive_for_id(id).unwrap_or_else(|| id.to_string());
    session_variant_in(&archive, model, &settings())
}

/// [`session_variant`] against a settings snapshot, for a caller building many
/// rows: parsing `settings.json` once beats parsing it once per session.
fn session_variant_in(id: &str, model: &str, settings: &Value) -> String {
    pick_variant(recorded_effort(id), saved_effort_in(settings, model))
}

/// The level saved for one model in `settings.json`, as a JSON value so
/// [`pick_variant`] can reject a non-string.
fn saved_effort(model: &str) -> Option<Value> {
    saved_effort_in(&settings(), model)
}

fn saved_effort_in(settings: &Value, model: &str) -> Option<Value> {
    settings.get("model_effort").and_then(|per_model| per_model.get(model)).cloned()
}

/// [`session_variant`] with both sources passed in, so the precedence can be
/// tested without a home directory.
fn pick_variant(recorded: Option<String>, saved: Option<Value>) -> String {
    recorded
        .or_else(|| saved.as_ref().and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "default".to_string())
}

/// The level a session is running, as Ante last reported it back.
///
/// `meta.json` records the provider and model but never the effort — an
/// `UpdateSession` stays in memory — so the only durable answer is the last
/// `SessionUpdated` in the session's own log. It reports what Ante *resolved* to,
/// which is what the client should draw.
///
/// The answer depends only on the log file, so it is cached against its length
/// and mtime. `ante_sessions` asks for every session, and the logs here total
/// hundreds of megabytes; re-reading them for each list request is what made the
/// picker take half a second.
fn recorded_effort(id: &str) -> Option<String> {
    let path = ante_home().join("sessions").join(id).join("events.jsonl");
    let (len, modified_ms) = effort_stamp(&path)?;
    let key = path.to_string_lossy().into_owned();
    {
        let cache = EFFORT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(stamp) = cache.entries.get(&key)
            && stamp.len == len
            && stamp.modified_ms == modified_ms
        {
            return stamp.effort.clone();
        }
    }
    let effort = recorded_effort_at(&path);
    let mut cache = EFFORT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.entries.insert(key, EffortStamp { len, modified_ms, effort: effort.clone() });
    cache.dirty = true;
    effort
}

/// One cached `recorded_effort` answer, tied to the file version it came from.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct EffortStamp {
    len: u64,
    modified_ms: u64,
    effort: Option<String>,
}

#[derive(Default)]
struct EffortCache {
    entries: HashMap<String, EffortStamp>,
    dirty: bool,
}

/// The shim's own state, not Ante's: Ante owns `sessions/`, `settings.json` and
/// the snapshot, and never reads this file.
fn effort_cache_path() -> std::path::PathBuf {
    ante_home().join(".antex-cache").join("effort.json")
}

static EFFORT_CACHE: std::sync::LazyLock<Mutex<EffortCache>> =
    std::sync::LazyLock::new(|| Mutex::new(load_effort_cache()));

fn load_effort_cache() -> EffortCache {
    let entries = std::fs::read_to_string(effort_cache_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<HashMap<String, EffortStamp>>(&raw).ok())
        .unwrap_or_default();
    EffortCache { entries, dirty: false }
}

/// Persist the cache after a list build. Failure is not fatal: the in-memory
/// answers remain valid for this process, and the next start simply rebuilds.
fn save_effort_cache() {
    let body = {
        let mut cache = EFFORT_CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !cache.dirty {
            return;
        }
        cache.dirty = false;
        match serde_json::to_vec(&cache.entries) {
            Ok(body) => body,
            Err(_) => return,
        }
    };
    let path = effort_cache_path();
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let temp = path.with_extension("json.tmp");
    if std::fs::write(&temp, body).is_ok() && std::fs::rename(&temp, &path).is_ok() {
        return;
    }
    // Let a later list retry the write instead of leaving the cache permanently
    // marked clean after a transient permission or disk error.
    if let Ok(mut cache) = EFFORT_CACHE.lock() {
        cache.dirty = true;
    }
}

fn effort_stamp(path: &std::path::Path) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|when| when.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    Some((metadata.len(), modified_ms))
}

/// [`recorded_effort`] on an explicit log path, so it can be tested without
/// pointing the whole process at a temporary home.
///
/// Every line is a JSON object, and a log can be tens of megabytes. Parsing each
/// line from the end just to throw most of them away is the slow part, so this
/// finds the last `"SessionUpdated"` occurrence first and parses only the line it
/// lands on. A user message that happens to contain that text parses as a
/// non-event and the search moves on.
fn recorded_effort_at(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut end = raw.len();
    while let Some(pos) = raw[..end].rfind("\"SessionUpdated\"") {
        let start = raw[..pos].rfind('\n').map_or(0, |index| index + 1);
        let stop = raw[pos..].find('\n').map_or(raw.len(), |index| pos + index);
        if let Ok(entry) = serde_json::from_str::<Value>(&raw[start..stop])
            && let Some(effort) = entry
                .get("event")
                .and_then(|event| event.get("SessionUpdated"))
                .and_then(|updated| updated.get("model"))
                .and_then(|model| model.get("effort"))
                .and_then(Value::as_str)
        {
            return Some(effort.to_string());
        }
        end = start;
    }
    None
}

/// The session's own metadata, read back from Ante. Returning a synthesized one
/// loses the real directory, and the client uses that to decide whether the
/// session belongs to the location it is showing.
///
/// `variant` has to travel with the model: the client reads it back to draw its
/// `/variants` selection, and a model without one shows as `Default` however hard
/// the session is actually thinking.
fn ante_session_info(id: &str) -> Option<Value> {
    // `id` may be the public (client) id; the summary and the log live under
    // Ante's archive name.
    let archive = archive_for_id(id).unwrap_or_else(|| id.to_string());
    let meta = session_meta(&archive)?;
    let (provider, model) = meta_model(&meta);
    let variant = session_variant(&archive, &model);
    let created = meta
        .get("started_time")
        .and_then(|v| v.as_str())
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|when| when.timestamp_millis())
        .unwrap_or_else(now_ms);
    let usage = meta.get("usage").cloned().unwrap_or_else(|| json!({}));
    let directory = meta
        .get("dir")
        .and_then(Value::as_str)
        .filter(|directory| !directory.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_directory);
    let updated = session_updated_ms(&archive, created);
    let title = {
        let derived = derived_title(&archive);
        if derived == "untitled" { "Ante session".to_string() } else { derived }
    };
    Some(json!({
        "id": id,
        "projectID": "prj_shim",
        "agent": reported_agent(),
        "model": { "id": model, "providerID": provider, "variant": variant },
        "cost": 0,
        "tokens": tokens_json(
            usage.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            usage.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        ),
        "time": { "created": created, "updated": updated },
        "title": title,
        // The real directory, now that `/api/location` echoes whatever
        // `location[directory]` the client asks about; the old shim answered
        // only its own default and the picker could not resolve any other.
        "location": loc_for(&directory),
    }))
}

async fn session_get(
    State(store): State<Store>,
    Path(id): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    if !safe_id(&id) {
        return Err(StatusCode::NOT_FOUND);
    }
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let mut info = if let Some(info) = store.session(&id) {
        info
    } else {
        let fallback_id = id.clone();
        match run_blocking("session info", move || ante_session_info(&fallback_id)).await? {
            Some(info) => info,
            None => {
                let directory = store.dir_for(&id).unwrap_or_else(default_directory);
                session_info_with_dir(
                    &id,
                    "Ante session",
                    store.current_model(),
                    &store.shown_variant(),
                    &directory,
                )
            }
        }
    };
    // The caller asked for this spelling; answer with it even when the info
    // came from an in-memory row created under the other alias.
    info["id"] = json!(id);
    info["agent"] = json!(store.agent_for(&id));
    // A staged undo lives in this process, and the client only learns about it
    // from the event that announced it — which is gone after a restart. Reporting
    // it here is what keeps `/redo` (and the "N messages will be reverted" strip)
    // working across one.
    if let Some((message_id, _)) = store.ante.staged_revert(&id) {
        info["revert"] = json!({ "messageID": message_id, "files": [] });
    }
    // The execution phase is separate from the transcript: it is what tells a
    // reconnecting client whether the turn is still running, waiting, or ended
    // interrupted. Unknown fields are ignored by the current clients.
    info["status"] = store.ante.execution_json(&id);
    // The route's schema is `{data: Session.Info}` with additionalProperties:false;
    // a bare object makes the client read `.id` off undefined.
    Ok(Json(json!({ "data": info })))
}

/// The assistant message a step writes into. Both halves of the shim need the
/// same id: the pump streams a live step under it, and a transcript read back from
/// Ante's log rebuilds that step under it too. opencode reconciles a fetched
/// transcript by id, so without this a re-read of a session this process is
/// driving doubles every step it already has on screen.
fn step_message_id(turn: &str, step: u32) -> String {
    format!("msg_{turn}_{step}")
}

/// Ante persists every session event to `events.jsonl`; replaying it rebuilds the
/// transcript opencode asks for when a session is opened.
///
/// Each line is `{timestamp, id, event: {<variant>: <payload>}, parent}`, and the
/// `event` field is exactly Ante's `Evt` in serde form, so this fold is the shape
/// the live pump publishes: one assistant message per *step* (one model call),
/// carrying that step's thinking, its answer and its tool calls as parts. Folding
/// a whole turn into a single text message is what lost the thinking blocks — and,
/// once a steered prompt had landed mid-turn, every answer after it.
///
/// `handed` is what this process gave Ante, as (staged text, the client's message
/// id), so a prompt submitted here keeps the row the client already has.
fn replay_session(id: &str, handed: &[(String, String)]) -> Vec<Value> {
    let Ok(raw) = std::fs::read_to_string(ante_home().join("sessions").join(id).join("events.jsonl")) else {
        return Vec::new();
    };
    let (provider, model) = session_meta(id).map(|meta| meta_model(&meta)).unwrap_or_else(active_model);

    /// The step being written: the assistant message it belongs to, and the parts
    /// already open in it.
    struct Step {
        message: usize,
        /// The open reasoning part, and how many this step has had: Ante repeats
        /// the whole block at the end of a streamed one, and that copy must not
        /// open a second part.
        reasoning: Option<usize>,
        blocks: u32,
        /// The step's answer is one text part; a later `AgentMessage` fills it.
        text: Option<usize>,
        /// The call's token counts, reported once the call is done. Held here so
        /// the step's close can write them, as the live path does.
        tokens: Option<Value>,
    }

    let mut messages: Vec<Value> = Vec::new();
    let mut ordinal = 0u64;
    let mut turn = String::from("turn");
    let mut steps = 0u32;
    let mut step: Option<Step> = None;
    // When the step being written was dispatched: the turn's start, or the moment
    // the tools it was built on came back. Ante stamps a call's content with the
    // time the call *finished*, so the log has no record of when it started --
    // this anchor, taken from the event before it, is the closest thing to it, and
    // it is what makes `streamed - created` a generation time rather than zero.
    let mut anchor = 0i64;
    // A call that asks only for tools reports its usage before the tools exist, so
    // there is no step to hold the numbers yet. They wait here for the step the
    // tool opens -- the same hand-off the live pump does.
    let mut pending_usage: Option<Value> = None;
    // A call can ask for several tools at once; the step is over when the last one
    // is back, not the first.
    let mut open_tools = 0u32;
    // Tool parts by call id, so `ToolEnd` can close the part `ToolStart` opened.
    let mut calls: std::collections::HashMap<String, (usize, usize)> = std::collections::HashMap::new();
    let mut claimed: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Ante 0.3.5 appends a `SessionRewound` record instead of rewriting the log,
    // so a replay has to apply it: the turn it names and everything after it are
    // no longer part of the conversation. A turn is named by the op that started
    // it, which is the `parent` of the prompt it answered.
    let mut user_of_turn: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut first_of_turn: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut last_user: Option<usize> = None;

    for line in raw.lines() {
        let Ok(wrapper) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(event) = wrapper.get("event") else {
            continue;
        };
        // A turn id is the op that submitted the prompt, and the `UserInput` line
        // carries that op as its parent. Keep it before the typed parse below.
        let parent = wrapper.get("parent").and_then(|value| value.as_str()).map(str::to_string);
        // Ante before 0.5 split a shell's output into `stdout` and `stderr`;
        // 0.5 merges them into `output` in write order. Logs written by the
        // older host still carry only the two old fields, which the new event
        // would read as an empty `output` — fold them the way the old shim did.
        let mut event = event.clone();
        if let Some(shell) = event.get_mut("ShellOutput").and_then(Value::as_object_mut)
            && !shell.contains_key("output")
        {
            let mut text = shell
                .get("stdout")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let stderr = shell.get("stderr").and_then(Value::as_str).unwrap_or_default();
            if !stderr.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(stderr);
            }
            shell.insert("output".to_string(), Value::String(text));
        }
        let Ok(event) = serde_json::from_value::<Evt>(event) else {
            continue;
        };
        let created = wrapper
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|when| when.timestamp_millis())
            .unwrap_or_else(now_ms);
        ordinal += 1;
        // Only rows with no better identity of their own are keyed by position.
        let log_id = format!("msg_{:016x}{:04x}", created as u64, ordinal);

        // A step is one model call: these open it on the first content event and
        // close it when a tool ends, exactly as the live pump does.
        //
        // `created` is the anchor, not the event's own time: Ante stamps a call's
        // content with the moment the call came back, so using it here would make
        // every step's duration zero. `streamed` is written by the call's usage,
        // which lands at that same moment -- the two together are the client's
        // tok/s.
        macro_rules! ensure_step {
            () => {
                if step.is_none() {
                    // Opening the next step is what closes the one before it — the
                    // same way the client's own fold closes the assistant message
                    // it was streaming into. A prompt steered in mid-turn sits in
                    // between, so this looks back for it rather than at the tail.
                    if let Some(last) = messages.iter_mut().rev().find(|message| {
                        message["type"] == "assistant" && message["time"].get("completed").is_none()
                    }) {
                        last["time"]["completed"] = json!(created);
                    }
                    steps += 1;
                    messages.push(json!({
                        "id": step_message_id(&turn, steps),
                        "type": "assistant",
                        "agent": reported_agent(),
                        "model": { "id": model, "providerID": provider },
                        "content": [],
                        "cost": 0,
                        // The dispatch anchor, or this event's own time when the log
                        // gives no earlier one (a session whose first event is not a
                        // `TurnStart`).
                        "time": { "created": if anchor != 0 { anchor } else { created } },
                    }));
                    step = Some(Step {
                        message: messages.len() - 1,
                        reasoning: None,
                        blocks: 0,
                        text: None,
                        tokens: pending_usage.take(),
                    });
                }
            };
        }
        // Mark the step as having finished streaming. The client derives the row's
        // duration from `streamed - created` and needs the mark on *every* step of
        // a turn -- one missing and the whole turn's tok/s disappears (its check is
        // `durations.length !== steps.length`). Set once, from the first event that
        // proves the call is done.
        macro_rules! mark_streamed {
            () => {
                if let Some(fold) = step.as_ref()
                    && messages[fold.message]["time"].get("streamed").is_none()
                {
                    messages[fold.message]["time"]["streamed"] = json!(created);
                }
            };
        }
        macro_rules! close_reasoning {
            () => {
                if let Some(fold) = step.as_mut()
                    && let Some(index) = fold.reasoning.take()
                    && let Some(part) = messages.get_mut(fold.message).and_then(|m| m["content"].get_mut(index))
                {
                    part["time"]["completed"] = json!(created);
                }
            };
        }
        macro_rules! open_reasoning {
            () => {
                ensure_step!();
                if let Some(fold) = step.as_mut()
                    && fold.reasoning.is_none()
                {
                    let content = messages[fold.message]["content"].as_array_mut().expect("content");
                    content.push(json!({ "type": "reasoning", "text": "", "time": { "created": created } }));
                    fold.reasoning = Some(content.len() - 1);
                    fold.blocks += 1;
                }
            };
        }
        macro_rules! ensure_text {
            () => {
                ensure_step!();
                let fold = step.as_mut().expect("step");
                if fold.text.is_none() {
                    let content = messages[fold.message]["content"].as_array_mut().expect("content");
                    content.push(json!({ "type": "text", "text": "" }));
                    fold.text = Some(content.len() - 1);
                }
            };
        }

        match event {
            Evt::UserInput(recorded) => {
                // A recorded input is what we staged — the user's own text plus a
                // mention per pasted image — with whatever Ante loaded for that
                // mention appended, hence the same comparison the ack uses.
                let expanded = attachments::strip_expansion(&recorded);
                // Exact matches go first. The prefix comparison exists only for a
                // staged text Ante expanded with the mentions it loaded; used as a
                // free-for-all it lets a short prompt claim a longer one, and the
                // longer one's id is gone by the time its own row is written
                // ("提交" took the row of an older "提交和推送").
                let pick = |exact: bool| {
                    handed
                        .iter()
                        .find(|(staged, id)| {
                            !claimed.contains(id)
                                && if exact {
                                    staged == &recorded || staged == &expanded
                                } else {
                                    !staged.is_empty() && expanded.starts_with(staged.as_str())
                                }
                        })
                        .map(|(_, id)| id.clone())
                };
                let id = pick(true)
                    .or_else(|| pick(false))
                    .map(|id| {
                        claimed.insert(id.clone());
                        id
                    })
                    .unwrap_or_else(|| log_id.clone());
                // The transcript wants the message back, with the images.
                let (text, files) = attachments::from_log(&recorded);
                messages.push(json!({
                    "id": id,
                    "type": "user",
                    "text": text,
                    "files": files,
                    "agents": [],
                    "skills": [],
                    "time": { "created": created },
                }));
                let index = messages.len() - 1;
                if let Some(parent) = parent {
                    user_of_turn.insert(parent, index);
                }
                last_user = Some(index);
            }
            Evt::TurnStart { turn_id } => {
                turn = turn_id.to_string();
                if !user_of_turn.contains_key(&turn)
                    && let Some(index) = last_user
                {
                    user_of_turn.insert(turn.clone(), index);
                }
                first_of_turn.insert(turn.clone(), messages.len());
                last_user = None;
                steps = 0;
                step = None;
                open_tools = 0;
                pending_usage = None;
                // Nothing has run yet, so the first call is dispatched now.
                anchor = created;
            }
            // A `!command` Ante ran in this conversation. It is not part of a step
            // — it belongs to no model call — so it goes straight into the
            // transcript at the point it happened, under its own shell id. The
            // live path publishes the same row from the same fields.
            Evt::ShellOutput { command, output, exit_code } => {
                let shell_id = format!("sh_{:016x}{:04x}", created as u64, ordinal);
                let payload = shell_ended(id, &shell_id, &command, &output, exit_code);
                let mut row = payload["shell"].clone();
                row["output"] = payload["output"].clone();
                row["type"] = json!("shell");
                row["shellID"] = json!(shell_id);
                row["time"] = json!({ "created": created, "completed": created });
                messages.push(row);
            }
            Evt::ThinkingDelta(delta) => {
                open_reasoning!();
                if let Some(fold) = step.as_ref()
                    && let Some(index) = fold.reasoning
                    && let Some(part) = messages.get_mut(fold.message).and_then(|m| m["content"].get_mut(index))
                {
                    let text = part["text"].as_str().unwrap_or("").to_string();
                    part["text"] = json!(format!("{text}{delta}"));
                }
            }
            Evt::Thinking(text) => {
                // The aggregate only opens a part when this step never streamed
                // one; otherwise it is the same block, already closed.
                if !text.trim().is_empty() && step.as_ref().is_none_or(|fold| fold.blocks == 0) {
                    open_reasoning!();
                    if let Some(fold) = step.as_mut()
                        && let Some(index) = fold.reasoning
                    {
                        messages[fold.message]["content"][index]["text"] = json!(text);
                    }
                }
                close_reasoning!();
            }
            Evt::MessageDelta(delta) => {
                ensure_text!();
                close_reasoning!();
                if let Some(fold) = step.as_ref()
                    && let Some(index) = fold.text
                    && let Some(part) = messages.get_mut(fold.message).and_then(|m| m["content"].get_mut(index))
                {
                    let text = part["text"].as_str().unwrap_or("").to_string();
                    part["text"] = json!(format!("{text}{delta}"));
                }
            }
            Evt::AgentMessage(text) => {
                ensure_text!();
                close_reasoning!();
                if let Some(fold) = step.as_ref()
                    && let Some(index) = fold.text
                {
                    messages[fold.message]["content"][index]["text"] = json!(text);
                }
            }
            Evt::ToolStart(tool) => {
                ensure_step!();
                // A call that asked only for tools got no content event, so its
                // `streamed` mark comes from here -- it is over; the tools are what
                // it produced.
                mark_streamed!();
                open_tools += 1;
                close_reasoning!();
                if let Some(fold) = step.as_mut() {
                    let content = messages[fold.message]["content"].as_array_mut().expect("content");
                    let name = client_tool_name(&tool.name);
                    let input = client_tool_args(&tool.name, &tool.args);
                    content.push(json!({
                        "type": "tool",
                        "id": tool.id,
                        "name": name,
                        "executed": false,
                        "state": { "status": "running", "input": input, "metadata": {} },
                        "time": { "created": created, "ran": created },
                    }));
                    calls.insert(tool.id.clone(), (fold.message, content.len() - 1));
                }
            }
            Evt::ToolEnd(end) => {
                let failed = !matches!(end.status, ante_sdk::protocol::ToolEndStatus::Completed);
                let text = result_text(&end.result_json);
                if let Some((message, index)) = calls.remove(&end.tool_use_id)
                    && let Some(part) = messages.get_mut(message).and_then(|m| m["content"].get_mut(index))
                {
                    let input = part["state"]["input"].clone();
                    part["state"] = if failed {
                        json!({
                            "status": "error",
                            "input": input,
                            "error": { "type": "tool_error", "message": text },
                            "metadata": {},
                            "content": [],
                        })
                    } else {
                        json!({
                            "status": "completed",
                            "input": input,
                            "metadata": {},
                            "content": [{ "type": "text", "text": text }],
                        })
                    };
                    part["executed"] = json!(true);
                    part["time"]["completed"] = json!(created);
                }
                // The next content begins a fresh step (and message) -- once every
                // tool this step asked for has come back.
                open_tools = open_tools.saturating_sub(1);
                if open_tools == 0 {
                    if let Some(fold) = step.as_mut()
                        && let Some(tokens) = fold.tokens.take()
                    {
                        messages[fold.message]["tokens"] = tokens;
                    }
                    step = None;
                    // The next call is built on this result, so it is dispatched
                    // from here.
                    anchor = created;
                }
            }
            Evt::UsageUpdate { usage, .. } => {
                let numbers = usage_tokens_json(
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                );
                // Ante reports a call between its content and the tools it asked
                // for, so this is the step's own numbers when a step is open (a
                // subagent's usage lands later, while the parent's `Agent` tool
                // runs, and the first one wins). With no step open the call asked
                // for tools and nothing else; the step the tool opens takes them.
                match step.as_mut() {
                    Some(fold) => {
                        if fold.tokens.is_none() {
                            fold.tokens = Some(numbers);
                        }
                        // The call is done, so this is the instant the step finished
                        // streaming -- one half of the duration the client reads.
                        mark_streamed!();
                    }
                    None => pending_usage = Some(numbers),
                }
            }
            Evt::TurnEnd { status, .. } => {
                close_reasoning!();
                // A step can end without ever proving it streamed (interrupted, or a
                // call that produced nothing at all). The mark is filled here, while
                // the step is still open, so the turn's other steps keep their
                // figure: the client drops the *whole turn* when one step lacks it.
                // This step adds no duration of its own.
                mark_streamed!();
                let failed = matches!(&status, ante_sdk::protocol::TurnEndStatus::Error(_));
                let interrupted = matches!(
                    &status,
                    ante_sdk::protocol::TurnEndStatus::Interrupted { .. }
                );
                let superseded = matches!(
                    &status,
                    ante_sdk::protocol::TurnEndStatus::Interrupted { reason: Some(reason) }
                        if reason == "superseded"
                );
                let terminal_interrupted = interrupted && !superseded;
                // A cancelled turn can consist of reasoning alone. Open its step
                // here so the error has a row to land on instead of leaving a
                // half-sentence that looks like a complete answer.
                if terminal_interrupted && step.is_none() {
                    ensure_step!();
                    mark_streamed!();
                }
                if let Some(fold) = step.take() {
                    if let Some(tokens) = fold.tokens {
                        messages[fold.message]["tokens"] = tokens;
                    }
                    messages[fold.message]["finish"] =
                        json!(if failed || terminal_interrupted { "error" } else { "stop" });
                    messages[fold.message]["time"]["completed"] = json!(created);
                    if terminal_interrupted {
                        messages[fold.message]["error"] = json!({
                            "type": "aborted",
                            "message": "Step interrupted",
                        });
                    }
                }
                // A failed turn ends with no answer at all; the log is the only
                // place the reason survives, so it lands as its own message.
                if let ante_sdk::protocol::TurnEndStatus::Error(notice) = &status {
                    let kind = &notice.kind;
                    let headline = &notice.headline;
                    let details = &notice.details;
                    let message = if details.is_empty() {
                        headline.clone()
                    } else {
                        format!("{headline} — {}", details.join("; "))
                    };
                    messages.push(json!({
                        "id": log_id.clone(),
                        "type": "assistant",
                        "agent": reported_agent(),
                        "model": { "id": model, "providerID": provider },
                        "content": [],
                        "cost": 0,
                        "error": { "type": kind.clone().unwrap_or_else(|| "error".to_string()), "message": message },
                        "finish": "error",
                        // Marked too: it is an assistant row of the turn, and the
                        // client skips the turn's tok/s when any row of it lacks
                        // the mark.
                        "time": { "created": created, "streamed": created, "completed": created },
                    }));
                }
            }
            // Ante 0.3.5 keeps the old lines and appends this record; drop the
            // turn it names (and everything after it) so a re-read does not bring
            // back a prompt the user already undid. The client's own revert
            // splices at or after the boundary, so the boundary prompt goes too.
            Evt::SessionRewound { to } => {
                let boundary = to.to_string();
                let index = user_of_turn
                    .get(&boundary)
                    .copied()
                    .or_else(|| first_of_turn.get(&boundary).copied());
                if let Some(index) = index {
                    messages.truncate(index);
                    user_of_turn.retain(|_, at| *at < index);
                    first_of_turn.retain(|_, at| *at < index);
                    step = None;
                    open_tools = 0;
                    pending_usage = None;
                    calls.clear();
                    steps = 0;
                    turn.clear();
                    anchor = 0;
                    last_user = None;
                }
            }
            _ => {}
        }
    }
    messages
}

async fn session_messages(
    State(store): State<Store>,
    Path(id): Path<String>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    if !safe_id(&id) {
        return Err(StatusCode::NOT_FOUND);
    }
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    // Ante's log is the transcript, live session or not: it holds every step and
    // every part of the conversation, where the shim's own store only ever held
    // the prompts it submitted. A session the client named itself lives under the
    // archive Ante opened for it, so that is what gets read back.
    let archive = store.ante.archive_of(&id).unwrap_or_else(|| id.clone());
    let handed = store.handed_for(&archive);
    let mut data =
        run_blocking("session transcript", move || replay_session(&archive, &handed)).await?;
    let cursor_arg = params.get("cursor").map(String::as_str);
    let limit = params.get("limit").and_then(|value| value.parse::<usize>().ok());
    // The ordering has to be recovered from the cursor, not from `order`, because
    // the client sends it only on the first request: it opens a session with
    // `limit=20&order=desc`, then walks history with `limit=20&cursor=…` and no
    // `order` at all (`client/src/solid/data.ts`, `loadMore`). Ordering by the
    // request alone therefore flipped the list from newest-first to oldest-first
    // on the second page, so the cursor — an id from the *newest* end — matched a
    // row near the *oldest* end, the page came back full of rows already shown,
    // and `next` was absent. Paging died on page two: measured 2026-11-13,
    // scrolling stopped after 39 of 311 rows.
    let descending = match cursor_arg.filter(|value| !value.is_empty()) {
        Some(anchor) => cursor_is_descending(anchor),
        None => params.get("order").map(|value| value == "desc").unwrap_or(false),
    };
    if descending {
        data.reverse();
    }
    let (data, cursor) = paginate_messages(data, cursor_arg, limit, descending);
    Ok(Json(json!({ "data": data, "cursor": cursor })))
}

/// `GET /api/session/{id}/message/{messageID}` — one authoritative message.
///
/// The Android client reads this after a durable message event settles (and to
/// reconcile a prompt whose POST answer was lost). The transcript route already
/// rebuilds every row from Ante's log, so this is the same fold filtered by id;
/// a missing row is a real 404, never an empty `data`, which the client would
/// try to decode as a message object.
async fn session_message(
    State(store): State<Store>,
    Path((id, message_id)): Path<(String, String)>,
) -> Result<Json<Value>, StatusCode> {
    if !safe_id(&id) {
        return Err(StatusCode::NOT_FOUND);
    }
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let archive = store.ante.archive_of(&id).unwrap_or_else(|| id.clone());
    let handed = store.handed_for(&archive);
    let messages =
        run_blocking("session message", move || replay_session(&archive, &handed)).await?;
    if let Some(message) = messages
        .into_iter()
        .find(|message| message["id"] == message_id.as_str())
    {
        return Ok(Json(json!({ "data": message })));
    }
    // The POST can be accepted before Ante writes the `UserInput` line. Answer
    // the idempotent client's reconciliation read with the accepted row instead
    // of a 404, which it would treat as "the server never got it" and retry.
    if let Some(item) = store.delivery(&id, &message_id)
        && item["sessionID"]
            .as_str()
            .is_some_and(|owner| store.canonical_session(owner) == id)
    {
        let payload = &item["payload"];
        return Ok(Json(json!({
            "data": {
                "id": item["id"].clone(),
                "type": "user",
                "text": payload["text"].clone(),
                "files": payload["files"].clone(),
                "agents": payload["agents"].clone(),
                "skills": payload["skills"].clone(),
                "time": item["time"].clone(),
            }
        })));
    }
    Err(StatusCode::NOT_FOUND)
}

/// The direction a cursor was minted under, read back from its own text.
///
/// Cursors are `<flag>:<row id>`, where the flag is `d` for newest-first and `a`
/// for oldest-first. A bare id (what this shim emitted before the direction was
/// carried, and what a hand-written curl still sends) is read as descending,
/// because that is how the client opens every session and the only ordering a
/// reader pages back through.
fn cursor_is_descending(cursor: &str) -> bool {
    match cursor.split_once(':') {
        Some((flag, _)) => flag != "a",
        None => true,
    }
}

/// Split a cursor into its direction flag and the row id it anchors to.
fn cursor_anchor(cursor: &str) -> &str {
    match cursor.split_once(':') {
        Some((_, anchor)) => anchor,
        None => cursor,
    }
}

/// One page of a transcript, plus the cursor that asks for the next one.
///
/// Paging has to actually work, or long conversations lose their beginning: the
/// client opens a session with `limit=20&order=desc` and only ever asks for more
/// when the previous answer carried `cursor.next` (`client/src/solid/data.ts`,
/// `loadMore`). This used to answer a bare `{}` for every request, so `more()`
/// stayed false forever and scrolling to the top simply stopped — a 1358-row
/// session showed its newest 20 rows and nothing older, which reads as "my
/// earlier messages are gone".
///
/// The cursor is the **id of the last row handed out**, not an offset, and that
/// distinction is load-bearing: a live conversation grows at the newest end
/// while the reader is walking back through it, so an offset would keep pointing
/// at a different row each time — rows shift forward by however many arrived in
/// between, and the reader silently skips that many (measured 2026-11-13: the
/// cursor jumped from 220 to 260 in a session that had 258 rows, the page came
/// back empty, `messageCursor` became undefined, and scrolling stayed dead for
/// the rest of the session). Anchoring on an id makes the page boundary follow
/// the row itself, so arrivals at the newest end cannot move it.
///
/// The client never parses the cursor; it only echoes it back. An unknown or
/// unparsable one starts from the top rather than failing, because the honest
/// fallback for "where was I" is "the beginning", and a dead session view is
/// worse than a repeated page.
fn paginate_messages(
    mut data: Vec<Value>,
    cursor: Option<&str>,
    limit: Option<usize>,
    descending: bool,
) -> (Vec<Value>, Value) {
    // Rows after the cursor's row, in the same ordering the caller is reading.
    // The cursor names a row this shim already handed out, so the next page
    // starts at the one following it; a cursor that no longer matches anything
    // (the log was rewritten, or it came from another session) degrades to "start
    // over" instead of an empty page that would end paging for good.
    let mut rest: Vec<Value> = match cursor.filter(|value| !value.is_empty()) {
        Some(raw) => {
            let anchor = cursor_anchor(raw);
            let position = data
                .iter()
                .position(|row| row.get("id").and_then(Value::as_str) == Some(anchor));
            match position {
                Some(index) => data.split_off(index + 1),
                None => data,
            }
        }
        None => data,
    };
    // Whether a further page exists has to be decided from the full list, before
    // truncation, not from the page being returned.
    let more = limit.map(|limit| rest.len() > limit).unwrap_or(false);
    if let Some(limit) = limit {
        rest.truncate(limit);
    }
    let flag = if descending { "d" } else { "a" };
    let cursor = match rest.last().and_then(|row| row.get("id")).and_then(Value::as_str) {
        Some(last) if more => json!({ "next": format!("{flag}:{last}") }),
        _ => json!({}),
    };
    (rest, cursor)
}

/// A refusal the client shows verbatim: `message` is what it puts in the toast.
fn bad_request(message: String) -> Response {
    (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "message": message }))).into_response()
}

/// `PATCH /api/session/{id}` — the client's `/rename`, and the only one of the
/// route's three body keys Ante has a field for.
///
/// The title is Ante's own (`SessionUpdate.title`): it travels with the session,
/// so a resume brings it back and Ante's other front ends show it too. Only the
/// session Ante is *driving* can be renamed through it — there is no "rename that
/// one over there" op, and resuming a session merely to rename it would hijack the
/// connection the TUI is watching, replay and all. So a rename aimed elsewhere
/// lands in the shim's own `title.txt` and is honoured by the picker, which is
/// where the client reads titles from anyway.
async fn session_update(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    if !safe_id(&id) {
        return bad_request(format!("unknown session id: {id}"));
    }
    // `metadata` and `permissions` are the route's other two keys: neither is
    // something Ante has, and the client only ever sends them beside a title.
    let Some(title) = body.get("title").and_then(Value::as_str) else {
        return axum::http::StatusCode::NO_CONTENT.into_response();
    };
    let title = title.trim().to_string();
    let archive = store.ante.archive_of(&id).unwrap_or_else(|| id.clone());
    let shown = if title.is_empty() {
        // Empty clears it, as Ante's own contract says; the derived title is what
        // both sides fall back to.
        write_title(&archive, None);
        derived_title(&archive)
    } else {
        write_title(&archive, Some(&title));
        title
    };
    if let Ok(mut sessions) = store.sessions.lock()
        && let Some(info) = sessions.iter_mut().find(|session| {
            session["id"]
                .as_str()
                .is_some_and(|known| store.canonical_session(known) == id)
        })
    {
        info["title"] = json!(shown);
    }
    if store.ante.live_id().as_deref() == Some(id.as_str())
        && let Some(ops) = store.ante.current_ops().await
    {
        let update = SessionUpdate { title: Some(shown.clone()), ..Default::default() };
        if let Err(err) = ops.send(ante_sdk::protocol::op_msg(Op::UpdateSession(update))).await {
            log_line(&format!("rename: 发送失败：{err}"));
        }
    } else {
        log_line(&format!("rename: {id} 不是当前会话，标题只落在 title.txt"));
    }
    store.publish_durable("session.renamed", json!({ "sessionID": id, "title": shown }), &id);
    axum::http::StatusCode::NO_CONTENT.into_response()
}

/// `POST /api/session/{id}/move` — the client's in-session `/cd`.
///
/// Ante fixes a session's directory at `StartSession` (`SessionRequest.cwd`) and
/// `SessionUpdate` carries none, so there is nothing to move *to*: the honest
/// answer is a refusal that says so. The generic fallback used to answer 200 here,
/// which the client reports as `UnexpectedStatus: 200` — true, but unreadable.
async fn session_move(Path(_id): Path<String>, Json(_body): Json<Value>) -> Response {
    bad_request(
        "Ante fixes a session's directory when the session is created and has no op to change it. To work elsewhere, start a new session (/new)."
            .to_string(),
    )
}

/// `GET /api/experimental/session/{id}/export` — what `/copy` and `/export` read.
///
/// The same transcript the message route serves, wrapped with the session it
/// belongs to. Upstream's `sanitize` flag strips sensitive fields; this shim does
/// not implement that, so it refuses the request instead of returning the
/// unredacted log under a "sanitized" label.
async fn session_export(
    State(store): State<Store>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !safe_id(&id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if params
        .get("sanitize")
        .is_some_and(|value| value == "true" || value == "1")
    {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "message": "sanitized export is not implemented; uncheck Sanitize sensitive data"
            })),
        )
            .into_response();
    }
    let store = store.session_store(&id);
    let id = store.canonical_session(&id);
    let archive = store.ante.archive_of(&id).unwrap_or_else(|| id.clone());
    let mut info = if let Some(info) = store.session(&id) {
        info
    } else {
        let fallback_id = id.clone();
        match run_blocking("session info", move || ante_session_info(&fallback_id)).await {
            Ok(Some(info)) => info,
            Ok(None) => {
                let directory = store.dir_for(&id).unwrap_or_else(default_directory);
                let model = store.current_model();
                let variant = store.shown_variant();
                let fallback_archive = archive.clone();
                let fallback_id = id.clone();
                match run_blocking("session info", move || {
                    session_info_with_dir(
                        &fallback_id,
                        &derived_title(&fallback_archive),
                        model,
                        &variant,
                        &directory,
                    )
                })
                .await
                {
                    Ok(info) => info,
                    Err(status) => return status.into_response(),
                }
            }
            Err(status) => return status.into_response(),
        }
    };
    info["id"] = json!(id);
    let handed = store.handed_for(&archive);
    let messages = match run_blocking("session export", move || replay_session(&archive, &handed)).await
    {
        Ok(messages) => messages,
        Err(status) => return status.into_response(),
    };
    Json(json!({ "data": { "info": info, "messages": messages } })).into_response()
}

/// One session as the stats fold wants it: when it started, Ante's own summary of
/// it, and how many prompts its log recorded.
struct SessionRow {
    created: i64,
    meta: Value,
    prompts: u64,
}

/// How many prompts Ante's log recorded (`Evt::UserInput` is written per input).
fn count_prompts(dir: &str) -> u64 {
    let Ok(raw) = std::fs::read_to_string(ante_home().join("sessions").join(dir).join("events.jsonl"))
    else {
        return 0;
    };
    raw.lines().filter(|line| line.contains("\"UserInput\"")).count() as u64
}

/// The local calendar day of a millisecond timestamp, which is what the client's
/// activity calendar buckets by.
fn day_of(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|when| when.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Fold Ante's session summaries into the client's `SessionStatsInfo`.
///
/// Every number is Ante's own: sessions and tokens out of `usage`, activity by the
/// day each session started, prompts by counting the inputs its log recorded.
/// Anything Ante does not write down is reported as zero rather than guessed —
/// there is no cost accounting (the protocol carries no prices) and no subagent
/// tally (a subagent is a tool call inside its parent's turn).
fn stats_from_rows(rows: &[SessionRow], from: Option<i64>, to: i64) -> Value {
    let mut sessions = 0u64;
    let mut prompts = 0u64;
    let mut steps = 0u64;
    let mut input = 0u64;
    let mut output = 0u64;
    let mut cache_read = 0u64;
    let mut cache_write = 0u64;
    let mut earliest = None;
    let mut days: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    let mut models: Vec<(String, String, u64, u64, u64, u64, u64)> = Vec::new();

    for row in rows {
        if from.is_some_and(|from| row.created < from) || row.created > to {
            continue;
        }
        sessions += 1;
        prompts += row.prompts;
        earliest = Some(earliest.map_or(row.created, |first: i64| first.min(row.created)));
        let count = row.meta.get("message_count").and_then(Value::as_u64).unwrap_or(0);
        steps += count;
        *days.entry(day_of(row.created)).or_default() += count;
        let usage = row.meta.get("usage").cloned().unwrap_or_else(|| json!({}));
        let field = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        let (cue, coutput, cread, cwrite) = (
            field("input_tokens"),
            field("output_tokens"),
            field("cache_read_tokens"),
            // Ante renamed this in 0.3.8; sessions written before that keep the
            // old key, and both count toward the same total.
            field("cache_write_tokens").max(field("cache_creation_tokens")),
        );
        input += cue;
        output += coutput;
        cache_read += cread;
        cache_write += cwrite;
        let (provider, model) = meta_model(&row.meta);
        match models
            .iter_mut()
            .find(|entry| entry.0 == provider && entry.1 == model)
        {
            Some(entry) => {
                entry.2 += count;
                entry.3 += cue;
                entry.4 += coutput;
                entry.5 += cread;
                entry.6 += cwrite;
            }
            None => models.push((provider, model, count, cue, coutput, cread, cwrite)),
        }
    }

    // Best streak: the longest run of consecutive days that saw a session.
    let mut streak = 0u64;
    let mut run = 0u64;
    let mut previous: Option<chrono::NaiveDate> = None;
    for date in days.keys().filter_map(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()) {
        run = match previous {
            Some(last) if last.succ_opt() == Some(date) => run + 1,
            _ => 1,
        };
        streak = streak.max(run);
        previous = Some(date);
    }

    models.sort_by(|a, b| b.2.cmp(&a.2));
    let activity: Vec<Value> =
        days.iter().map(|(date, steps)| json!({ "date": date, "steps": steps })).collect();
    let models: Vec<Value> = models
        .into_iter()
        .map(|(provider, model, steps, input, output, cache_read, cache_write)| {
            json!({
                "model": { "id": model, "providerID": provider, "variant": "default" },
                "steps": steps,
                "tokens": { "input": input, "output": output, "reasoning": 0,
                            "cache": { "read": cache_read, "write": cache_write } },
                "cost": 0,
            })
        })
        .collect();

    json!({
        "range": { "from": from.or(earliest).unwrap_or(to), "to": to },
        "sessions": sessions,
        "subagents": 0,
        "prompts": prompts,
        "steps": steps,
        "tokens": { "input": input, "output": output, "reasoning": 0,
                    "cache": { "read": cache_read, "write": cache_write } },
        "cost": 0,
        "tools": { "mode": "none" },
        "activeDays": days.len(),
        "streak": streak,
        "activity": activity,
        "models": models,
    })
}

/// `GET /api/experimental/session/stats` — `/stats`.
async fn session_stats(
    axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let from = params.get("from").and_then(|value| value.parse::<i64>().ok());
    let to = now_ms();
    let data = run_blocking("session stats", move || {
        let mut rows = Vec::new();
        if let Ok(entries) = std::fs::read_dir(ante_home().join("sessions")) {
            for entry in entries.flatten() {
                let dir = entry.file_name().to_string_lossy().into_owned();
                // Only sessions Ante wrote a summary for carry numbers at all.
                let Some(meta) = session_meta(&dir) else {
                    continue;
                };
                let created = meta
                    .get("started_time")
                    .and_then(Value::as_str)
                    .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                    .map(|when| when.timestamp_millis())
                    .unwrap_or_else(now_ms);
                // Out of range sessions are skipped before their log is read: this is
                // one file per session, and the client asks for a year at a time.
                if from.is_some_and(|from| created < from) {
                    continue;
                }
                rows.push(SessionRow { created, prompts: count_prompts(&dir), meta });
            }
        }
        stats_from_rows(&rows, from, to)
    })
    .await?;
    Ok(Json(json!({ "data": data })))
}

/// `GET /api/skill` — `/skills`.
///
/// Ante announces the skills a session has, so that list is the answer: it is
/// already the set that can actually be invoked (`no_skills`, project scope and
/// all). The disk is read only before a session has announced anything, which is
/// the window between opening the TUI and sending the first prompt.
async fn skills(
    State(store): State<Store>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Value> {
    let announced = store.ante.announced_skills();
    let list = if announced.is_empty() { disk_skills() } else { announced };
    envelope_at(&requested_directory(&params), json!(list))
}

/// Hand the oldest queued prompt to Ante. A queued prompt belongs at the turn
/// boundary, so a running turn keeps it waiting. If the connection is not on
/// this session — after a disconnect, say — the switch happens here first, which
/// is also what puts the conversation back on its feet; anything else would land
/// in whichever session the connection happens to be driving.
async fn flush_queue(store: &Store, session: &str) -> bool {
    let session = store.canonical_session(session);
    let session = session.as_str();
    if store.ante.busy() {
        return false;
    }
    let Some((inbox_id, text)) = store.steer_head(session) else {
        return false;
    };
    let Some(ops) = store.ante.current_ops().await else {
        store.set_delivery(session, &inbox_id, "queue");
        return false;
    };
    let _attach = store.ante.attach_gate.lock().await;
    let input = ante_sdk::protocol::op_msg(Op::UserInput(text));
    let input_id = input.id.to_string();
    store.ante.note_turning(&input_id, &inbox_id);
    if store.ante.live_id().as_deref() != Some(session) {
        attach_session(store, &ops, session, current_permission_mode(store, session), &input.id, &inbox_id, ReplayKind::Turn)
            .await;
    }
    if let Err(err) = ops.send(input).await {
        store.ante.clear_replay_guard(&input_id);
        store.ante.forget_turning(&input_id);
        store.requeue_failed_prompt(session, &inbox_id, &format!("排队消息发送失败：{err}"));
        return false;
    }
    log_line(&format!("ante: 排队消息 {inbox_id} 交给 Ante"));
    true
}

/// A turn ended: hand its own queue over first; if it had none, start the
/// oldest queue another session is holding. One connection can only run one
/// turn, so this starts at most one and lets that turn's end take the next.
/// This is what makes a prompt submitted while A was running start B after A
/// closes, instead of leaving B queued forever.
async fn flush_after_turn(store: &Store, finished: &str) {
    if store.session.is_some() {
        // Each session now has its own connection; another session's queue is
        // not this runtime's to start.
        let _ = flush_queue(store, finished).await;
        return;
    }
    if flush_queue(store, finished).await {
        return;
    }
    let next = store.pending.lock().ok().and_then(|queues| {
        queues
            .iter()
            .filter(|(session, queue)| {
                session.as_str() != finished
                    && store.existing_runtime(session).is_none()
                    && queue.iter().any(|item| item["delivery"] == "queue")
            })
            .map(|(session, _)| session.clone())
            .min()
    });
    if let Some(session) = next {
        let _ = flush_queue(store, &session).await;
    }
}

/// A turn ended before these steers reached a step boundary, so the model never
/// read them. Publishing `delivered` now would make the client move each prompt
/// below the reply already on screen; put them back in the queue instead. The
/// next turn's first step publishes `delivered` before `step.started`, which is
/// the order the transcript needs. Prompts already delivered at a step are
/// dropped from the hold queue.
fn requeue_unread_steers(store: &Store, session: &str, acked: Vec<String>) -> usize {
    let mut unread = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // `ack_text` marks an accepted prompt `sent` and keeps it until the step
    // boundary; the delivery ledger is the surviving copy if the turn ends
    // before that boundary.
    for id in acked {
        if !seen.insert(id.clone()) {
            continue;
        }
        if store.claim_delivered(&id) {
            continue;
        }
        match store.delivery(session, &id) {
            Some(mut item) => {
                item["delivery"] = json!("queue");
                unread.push(item);
            }
            None => log_line(&format!(
                "ante: 回合结束时 {id} 已收下但没有回执，无法重新排队"
            )),
        }
    }
    for mut item in store.take_steers(session) {
        let Some(id) = item["id"].as_str().map(str::to_string) else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        if store.claim_delivered(&id) {
            continue;
        }
        item["delivery"] = json!("queue");
        unread.push(item);
    }
    let count = unread.len();
    store.requeue_items(session, unread);
    count
}

/// `GET /api/session/{id}/inbox` — what the client queued and we are holding.
async fn session_inbox(State(store): State<Store>, Path(id): Path<String>) -> Json<Value> {
    let id = store.canonical_session(&id);
    Json(json!({ "data": store.inbox(&id) }))
}

/// `PATCH /api/session/{id}/inbox/{inbox_id}` — steer a queued prompt into the
/// turn in flight (`{"delivery": "steer"}`) or leave it queued.
async fn session_inbox_update(
    State(store): State<Store>,
    Path((id, inbox_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::http::StatusCode {
    let store = match store.try_runtime_for(&id) {
        Ok(store) => store,
        Err(message) => {
            log_line(&format!("inbox: 无法为 {id} 启动 runtime：{message}"));
            return axum::http::StatusCode::TOO_MANY_REQUESTS;
        }
    };
    let id = store.canonical_session(&id);
    let delivery = body.get("delivery").and_then(|v| v.as_str()).unwrap_or("queue").to_string();
    let Some(item) = store.inbox(&id).into_iter().find(|item| item["id"] == inbox_id.as_str()) else {
        // Already handed over: the real server answers 409 for that.
        return axum::http::StatusCode::CONFLICT;
    };
    if item["delivery"] == "steer" {
        // `steer` in the held list means Ante already has the text — pulling it
        // back to the queue would only put it into the session a second time.
        log_line(&format!("ante: {inbox_id} 已经交给 Ante，改不回去了"));
        return axum::http::StatusCode::CONFLICT;
    }
    if delivery == "queue" {
        store.publish_durable(
            "session.inbox.delivery.changed",
            json!({ "sessionID": id, "inboxID": inbox_id, "delivery": "queue" }),
            &id,
        );
        return axum::http::StatusCode::NO_CONTENT;
    }
    // The text Ante gets is the staged one — the user's own plus the mentions for
    // any pasted images — while the payload keeps what the client displays.
    let display = item["payload"]["text"].as_str().unwrap_or("").to_string();
    let text = store
        .sent_text(&inbox_id)
        .or_else(|| item["payload"]["staged_text"].as_str().map(str::to_string))
        .unwrap_or(display);
    // It stops being *queued* but is not delivered either: it stays held, now
    // labelled `steer`, and the pump clears it when Ante reports the input. The
    // client keeps drawing it as pending in the meantime — which is the truth
    // until Ante folds it into the turn.
    store.set_delivery(&id, &inbox_id, "steer");
    match store.ante.current_ops().await {
        Some(ops) => {
            let _attach = store.ante.attach_gate.lock().await;
            let live = store.ante.live_id().as_deref() == Some(id.as_str());
            if !live && store.ante.busy() {
                store.set_delivery(&id, &inbox_id, "queue");
                store.publish_durable(
                    "session.inbox.delivery.changed",
                    json!({ "sessionID": id, "inboxID": inbox_id, "delivery": "queue" }),
                    &id,
                );
                log_line(&format!(
                    "ante: {} 仍在跑，{} 的排队消息留在队列里",
                    store.ante.live_id().unwrap_or_default(),
                    id
                ));
                return axum::http::StatusCode::NO_CONTENT;
            }
            if !live {
                // `UserInput` has no session id of its own: without attaching
                // first, it lands in whatever session the connection currently
                // drives. Attach the target, then send the prompt.
                let input = ante_sdk::protocol::op_msg(Op::UserInput(text.clone()));
                let input_id = input.id.to_string();
                store.ante.note_turning(&input_id, &inbox_id);
                attach_session(
                    &store,
                    &ops,
                    &id,
                    current_permission_mode(&store, &id),
                    &input.id,
                    &inbox_id,
                    ReplayKind::Turn,
                )
                .await;
                if let Err(err) = ops.send(input).await {
                    store.ante.clear_replay_guard(&input_id);
                    store.ante.forget_turning(&input_id);
                    store.requeue_failed_prompt(&id, &inbox_id, &format!("排队消息发送失败：{err}"));
                    return axum::http::StatusCode::NO_CONTENT;
                }
                store.publish_durable(
                    "session.inbox.delivery.changed",
                    json!({ "sessionID": id, "inboxID": inbox_id, "delivery": "steer" }),
                    &id,
                );
                return axum::http::StatusCode::NO_CONTENT;
            }
            // Steering only means something in the live session's running turn.
            let op = if store.ante.busy() {
                log_line("ante: 插嘴（Steer）——把排队的那条并进正在跑的这一轮");
                Op::Steer(text)
            } else {
                log_line("ante: 排队的那条现在交给 Ante（当前没有正在跑的回合）");
                Op::UserInput(text)
            };
            let input = ante_sdk::protocol::op_msg(op);
            let input_id = input.id.to_string();
            store.ante.note_turning(&input_id, &inbox_id);
            if let Err(err) = ops.send(input).await {
                store.ante.forget_turning(&input_id);
                store.requeue_failed_prompt(&id, &inbox_id, &format!("排队消息插嘴失败：{err}"));
                return axum::http::StatusCode::NO_CONTENT;
            }
            store.publish_durable(
                "session.inbox.delivery.changed",
                json!({ "sessionID": id, "inboxID": inbox_id, "delivery": "steer" }),
                &id,
            );
        }
        None => {
            store.requeue_failed_prompt(&id, &inbox_id, "与 Ante 未连接，排队消息没送出去");
        }
    }
    axum::http::StatusCode::NO_CONTENT
}

/// `DELETE /api/session/{id}/inbox/{inbox_id}` — drop a prompt we are holding. A
/// steered one is not ours to drop (Ante already has the text), so it answers 409
/// like the steer route does.
async fn session_inbox_cancel(
    State(store): State<Store>,
    Path((id, inbox_id)): Path<(String, String)>,
) -> axum::http::StatusCode {
    let id = store.canonical_session(&id);
    if store
        .queued(&id)
        .iter()
        .any(|item| item["id"] == inbox_id.as_str() && matches!(item["delivery"].as_str(), Some("steer" | "sent")))
    {
        log_line(&format!("ante: {inbox_id} 已经交给 Ante，删不掉了"));
        return axum::http::StatusCode::CONFLICT;
    }
    if store.take_queued(&id, &inbox_id).is_some() {
        store.publish_durable(
            "session.inbox.cancelled",
            json!({ "sessionID": id, "inboxID": inbox_id }),
            &id,
        );
    }
    axum::http::StatusCode::NO_CONTENT
}

/// `GET /api/session/{id}/form` — the questions still open in this session. The
/// client reads it when a session is opened, so answering has to survive a tab
/// switch; a question that is over is gone from here, not left as a stale prompt.
/// Like `/inbox`, the schema is strict (`additionalProperties: false`), so the
/// answer is a bare `{data: […]}` — a `location` field fails the whole read and
/// the session view then refuses to open.
async fn session_forms(State(store): State<Store>, Path(id): Path<String>) -> Json<Value> {
    let id = store.canonical_session(&id);
    Json(json!({ "data": store.held_forms(&id) }))
}

fn form_matches_session(store: &Store, form: &Value, session: &str) -> bool {
    form["sessionID"]
        .as_str()
        .is_some_and(|owner| store.canonical_session(owner) == store.canonical_session(session))
}

/// `GET /api/session/{id}/form/{form_id}` — the form's current state.
///
/// The mobile client reads this only after a reply whose response may have been
/// lost. A form still held is `pending`; one already answered or gone is a 404,
/// which the client reads as settled rather than retrying a second answer.
async fn session_form_get(
    State(store): State<Store>,
    Path((id, form_id)): Path<(String, String)>,
) -> Result<Json<Value>, StatusCode> {
    let form = store.form(&form_id).ok_or(StatusCode::NOT_FOUND)?;
    if !form_matches_session(&store, &form, &id) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(json!({ "data": { "state": { "status": "pending" } } })))
}

/// `DELETE /api/session/{id}/form/{form_id}` — the user dismissed the question.
/// Nothing goes to Ante: it cannot withdraw the call, and the next message the
/// user sends settles it either way.
async fn session_form_cancel(
    State(store): State<Store>,
    Path((id, form_id)): Path<(String, String)>,
) -> axum::http::StatusCode {
    let id = store.canonical_session(&id);
    if store
        .form(&form_id)
        .is_none_or(|form| !form_matches_session(&store, &form, &id))
    {
        return axum::http::StatusCode::NOT_FOUND;
    }
    if store.take_form(&form_id).is_none() {
        return axum::http::StatusCode::NOT_FOUND;
    }
    store.publish_located("form.cancelled", json!({ "sessionID": id, "id": form_id }));
    axum::http::StatusCode::NO_CONTENT
}

/// `POST /api/session/{id}/form/{form_id}/reply` — the user picked an option.
///
/// The answer goes to Ante as the user's next message, which is the only thing
/// that settles an `AskUser` there (see `askuser_form`) — so the reply rides the
/// ordinary prompt route instead of a channel of its own, and the picked label
/// lands in the transcript as what it is: what the user said.
async fn session_form_reply(
    State(store): State<Store>,
    Path((id, form_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::http::StatusCode {
    let id = store.canonical_session(&id);
    if store
        .form(&form_id)
        .is_none_or(|form| !form_matches_session(&store, &form, &id))
    {
        return axum::http::StatusCode::NOT_FOUND;
    }
    let Some(form) = store.take_form(&form_id) else {
        return axum::http::StatusCode::NOT_FOUND;
    };
    let answer = body.get("answer").cloned().unwrap_or(json!({}));
    let text = question_answer_text(&form, &answer);
    store.publish_located("form.replied", json!({ "sessionID": id, "id": form_id, "answer": answer }));
    let prompt = json!({ "text": text, "id": uid("msg"), "delivery": "steer" });
    let _ = session_prompt(State(store.clone()), Path(id), Json(prompt)).await;
    axum::http::StatusCode::NO_CONTENT
}

/// Fire-and-forget card in the corner of the shell — the same channel the
/// clipboard shim uses, and the one surface a notice reaches the user through
/// without the client having to draw it. `omarchy-osd` only exists on Omarchy:
/// a spawn that fails is simply no card, and the log line is the whole record.
fn osd_notice(message: &str) {
    const DURATION_MS: &str = "6000";
    let args = ["-m", message, "-d", DURATION_MS];
    let run = |bin: std::path::PathBuf| -> std::io::Result<()> {
        let mut child = std::process::Command::new(bin)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        // Reap the child; dropping it without waiting leaves a zombie for the
        // lifetime of this long-running shim.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    };
    if run(std::path::PathBuf::from("omarchy-osd")).is_ok() {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else { return };
    let bin = std::path::PathBuf::from(home).join(".local/share/omarchy/bin/omarchy-osd");
    if let Err(err) = run(bin) {
        log_line(&format!("attachments: 卡片弹不出来：{err}"));
    }
}

/// HTTP entrypoint for a prompt. The cap is checked here so a full registry
/// answers 429; the inner path keeps its infallible form for the form-reply
/// caller and the existing tests.
async fn session_prompt_route(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if store.is_deleting(&id) {
        return refused(
            StatusCode::CONFLICT,
            "session is being deleted".to_string(),
        );
    }
    if let Err(message) = store.try_runtime_for(&id) {
        return refused(StatusCode::TOO_MANY_REQUESTS, message);
    }
    session_prompt(State(store), Path(id), Json(body)).await.into_response()
}

/// The prompt the user typed. opencode has two deliveries for it — `steer` (into
/// the turn in flight, or a new turn when idle) and `queue` (held here until the
/// turn boundary) — and Ante has the matching ops: `Steer` and `UserInput`.
async fn session_prompt(
    State(store): State<Store>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    // One Ante connection per session: a prompt for B gets B's own runtime and
    // event pump, so it does not queue behind A's global busy flag.
    let store = store.runtime_for(&id);
    // Normalize before anything is keyed or published: the client id and the
    // archive id name one conversation, and a raw comparison here is what made
    // the same session queue itself as if it were a switch.
    let canonical = store.canonical_session(&id);
    let id = canonical.as_str();
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // `steer` is what the client sends by default: typed while a turn is running
    // it goes *into* that turn (Ante's own `Ctrl+S`), otherwise it starts one.
    // `queue` is held by the shim until the turn boundary — see `Store::pending`.
    let mut delivery = match body.get("delivery").and_then(|v| v.as_str()) {
        Some("queue") => "queue",
        _ => "steer",
    };
    // The client sends its own message id; reusing it keeps its optimistic copy
    // and the inbox item the same entry instead of rendering the message twice.
    let user_id = body
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| uid("msg"));
    // The mobile client treats the prompt POST as idempotent and retries it with
    // the same message id after a tunnel/HTTP timeout. Reserve the id atomically
    // before attachment staging; a concurrent retry gets the placeholder or the
    // finished receipt, never a second queue entry.
    let claim = json!({
        "id": user_id,
        "sessionID": id,
        "time": { "created": now_ms() },
        "type": "user",
        "payload": { "text": text, "files": [], "agents": [], "skills": [] },
        "delivery": delivery,
    });
    if !store.claim_delivery(&id, &user_id, claim.clone()) {
        let previous = store.delivery(&id, &user_id).unwrap_or(claim);
        log_line(&format!("ante: 重复的 prompt {user_id}，返回已受理状态"));
        return Json(json!({ "data": previous }));
    }
    // Pasted images: the client sends inline `data:` URLs, Ante only reads
    // mentions — so the body becomes a staged copy in Ante's paste cache plus an
    // `@path` appended to the text we hand over. The client keeps its own text;
    // the attachments it draws come from the echo below.
    let attachments_in = body.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    // A `file://` attachment is a local read the client can trigger; keep it
    // inside the session's directory and the temp/paste cache unless the
    // operator explicitly widens the roots. Sensitive directories are denied
    // by the attachments module even when they sit under a root.
    let mut roots = vec![std::env::temp_dir()];
    let session_dir = store.dir_for(id).or_else(|| {
        let archive = store.ante.archive_of(id).unwrap_or_else(|| id.to_string());
        session_meta(&archive).and_then(|meta| {
            meta.get("dir").and_then(Value::as_str).map(str::to_string)
        })
    });
    if let Some(directory) = session_dir {
        roots.push(std::path::PathBuf::from(directory));
    }
    if let Ok(extra) = std::env::var("ANTEX_ATTACHMENT_ROOTS") {
        roots.extend(
            extra
                .split(':')
                .filter(|root| !root.is_empty())
                .map(std::path::PathBuf::from),
        );
    }
    let allow_any = std::env::var("ANTEX_ALLOW_ANY_FILE_ATTACHMENT")
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    // Staging decodes images and reads every attachment; keep it off the async
    // workers. A file on a stalled mount must not take the whole server with it.
    // With no attachments there is nothing to stage, and the extra yield would
    // change the ordering the busy/queue path (and its tests) rely on.
    let (staged, files, dropped) = if attachments_in.is_empty() {
        (text.clone(), Vec::new(), Vec::new())
    } else {
        let stage_text = text.clone();
        let staged = run_blocking_for(
            "attachments",
            std::time::Duration::from_secs(30),
            move || {
                attachments::stage_with_roots(&stage_text, &attachments_in, &roots, allow_any)
            },
        )
        .await;
        match staged {
            Ok(staged) => staged,
            Err(code) => {
                log_line(&format!(
                    "attachments: 暂存失败（HTTP {}）",
                    code.as_u16()
                ));
                (
                    text.clone(),
                    Vec::new(),
                    vec![format!("attachment processing failed ({})", code.as_u16())],
                )
            }
        }
    };
    let (mut text, mut staged) = (text, staged);
    if !dropped.is_empty() {
        // An attachment that could not be staged has no channel of its own: the
        // client turns a failed send into a bare status code, and a pushed
        // transcript row is not drawn. So the sentence rides in the message —
        // Ante is told the image never arrived instead of guessing — and the
        // user gets a card in the corner.
        for reason in &dropped {
            let note = format!("\n[attachment not sent: {reason}]");
            text.push_str(&note);
            staged.push_str(&note);
        }
        osd_notice(&format!("Attachment not sent: {}", dropped.join("; ")));
    }
    if !files.is_empty() {
        log_line(&format!("attachments: 暂存 {} 个附件，随消息提及给 Ante", files.len()));
    }
    // Ante drives one live session. A prompt for another one may only switch
    // after the running turn has closed: changing `active` first is what filed
    // A's `TurnEnd` under B and left A's spinner running on the phone. Hold the
    // prompt as a queue item; the turn-end sweep starts it once A is settled.
    let live = store.ante.live_id();
    let switching = live.as_deref() != Some(id);
    if switching && store.ante.busy() {
        if delivery != "queue" {
            log_line(&format!(
                "ante: {} 还在跑，{} 的消息先排队，等这一轮收尾再切",
                live.as_deref().unwrap_or("当前会话"),
                id
            ));
        }
        delivery = "queue";
    }
    let user = json!({
        "id": user_id,
        "type": "user",
        "text": text,
        "files": files,
        "agents": [],
        "skills": [],
        "time": { "created": now_ms() },
    });
    store.publish("message.updated", json!({ "sessionID": id, "info": user }));

    // Tell the client about the user's message: `inbox.enqueued` admits it into
    // the transcript, and `delivered` moves it into place. Without these the
    // client only has its own optimistic copy and the order comes out wrong.
    let mut item = json!({
        "id": user_id,
        "sessionID": id,
        "time": { "created": now_ms() },
        "type": "user",
        "payload": {
            "text": text,
            "staged_text": staged.clone(),
            "files": files,
            "agents": [],
            "skills": [],
        },
        "delivery": delivery,
    });
    store.publish_durable(
        "session.inbox.enqueued",
        json!({ "inboxID": user_id, "sessionID": id, "item": item }),
        &id,
    );
    // Held either way until Ante reports the input (`Evt::UserInput` → the pump
    // publishes `delivered`): `queue` waits for the turn boundary, `steer` for
    // Ante to fold it into the running step. Both are what the client draws a
    // pending prompt from, so neither may claim delivery here.
    if let Ok(mut queues) = store.pending.lock() {
        queues
            .entry(store.canonical_session(id))
            .or_default()
            .push(item.clone());
    }
    store.save_pending();
    store.remember_sent(&user_id, &staged);
    store.remember_handed(&id, &user_id, &staged);
    store.remember_delivery(&id, &user_id, item.clone());
    if delivery == "queue" {
        // Held, not handed over: it leaves the queue at the turn boundary — or
        // because the user steered/deleted it.
        return Json(json!({ "data": item }));
    }

    // The client carries the chosen agent in the prompt body (it does not call
    // the switch route for a plain `shift+tab`), so the agent is applied here.
    let mode = current_permission_mode(&store, &id);

    let ops = store.ante.current_ops().await;
    match ops {
        Some(ops) => {
            // The live check, the attach and the send are one transaction: two
            // prompts for a non-live session must not both decide to switch.
            let _attach = store.ante.attach_gate.lock().await;
            // Ante drives one session per connection, so a prompt aimed at a
            // session other than the live one switches it over first.
            // `attach_session` points the pump at the target; a same-session
            // prompt points it here because there is no attach to do it.
            let switch = store.ante.live_id().as_deref() != Some(id);
            if !switch && let Ok(mut active) = store.ante.active.lock() {
                *active = Some(id.to_string());
            }
            if switch {
                // A turn may have started between the check above and here.
                // Never move `active` under a running turn: put the prompt back
                // into the queue and let the turn-end sweep retry the switch.
                if store.ante.busy() {
                    item["delivery"] = json!("queue");
                    store.set_delivery(&id, &user_id, "queue");
                    store.publish_durable(
                        "session.inbox.delivery.changed",
                        json!({ "sessionID": id, "inboxID": user_id, "delivery": "queue" }),
                        &id,
                    );
                    log_line(&format!(
                        "ante: {} 仍在跑，{} 的消息留在队列里",
                        store.ante.live_id().unwrap_or_default(),
                        id
                    ));
                    return Json(json!({ "data": item }));
                }
                // What our own turn will be answered with: Ante replays a
                // resumed conversation before it gets to this `UserInput`, and
                // the guard drops that replay until the turn this op id starts.
                let input = ante_sdk::protocol::op_msg(Op::UserInput(staged.clone()));
                let input_id = input.id.to_string();
                store.ante.note_turning(&input_id, &user_id);
                let fresh = store.ante.resumable_archive_of(&id).is_none();
                attach_session(&store, &ops, id, mode, &input.id, &user_id, ReplayKind::Turn).await;
                if fresh {
                    // The real server announces the title once; Ante titles from
                    // the first message too, so mirror it here.
                    let title: String = text.chars().take(60).collect();
                    let title = title.trim().to_string();
                    if !title.is_empty() {
                        store.publish_durable(
                            "session.renamed",
                            json!({ "sessionID": id, "title": title }),
                            &id,
                        );
                    }
                }
                if let Err(err) = ops.send(input).await {
                    store.ante.clear_replay_guard(&input_id);
                    store.ante.forget_turning(&input_id);
                    store.requeue_failed_prompt(&id, &user_id, &format!("消息发送失败：{err}"));
                }
            } else if delivery == "steer" && store.ante.busy() {
                // `Ctrl+S` / plain Enter while a turn is running: Ante's `Steer`
                // folds the text into that turn instead of queueing it behind.
                match ops.send(ante_sdk::protocol::op_msg(Op::Steer(staged.clone()))).await {
                    Ok(()) => log_line("ante: 插嘴（Steer）——并进正在跑的这一轮"),
                    Err(err) => {
                        store.requeue_failed_prompt(&id, &user_id, &format!("插嘴发送失败：{err}"));
                    }
                }
            } else {
                // Same session, nothing to switch: the agent may still have
                // changed, since `shift+tab` never calls the switch route.
                let update = SessionUpdate { permission_mode: Some(mode), ..Default::default() };
                let _ = ops.send(ante_sdk::protocol::op_msg(Op::UpdateSession(update))).await;
                let input = ante_sdk::protocol::op_msg(Op::UserInput(staged.clone()));
                let input_id = input.id.to_string();
                store.ante.note_turning(&input_id, &user_id);
                if let Err(err) = ops.send(input).await {
                    store.ante.clear_replay_guard(&input_id);
                    store.ante.forget_turning(&input_id);
                    store.requeue_failed_prompt(&id, &user_id, &format!("消息发送失败：{err}"));
                }
            }
            if let Ok(mut slot) = store.ante.last_user.lock() {
                *slot = text.clone();
            }
        }
        None => {
            // 与 Ante 没连上。这条消息不进 Ante，但也不丢：它留在队列里，重连
            // 之后由 `flush_after_reconnect` 交出去。同时把断线摆到界面上——
            // 只写日志的话，用户看到的是一条永远 Pending 的消息。
            // 没有连接就没有正在跑的回合，`active` 可以先指向这条会话；
            // 重连后的 `attach_session` 会再确认一次。
            if let Ok(mut active) = store.ante.active.lock() {
                *active = Some(id.to_string());
            }
            let reason = store.ante.link().reason();
            store.set_delivery(&id, &user_id, "queue");
            store.publish_durable(
                "session.inbox.delivery.changed",
                json!({ "sessionID": id, "inboxID": user_id, "delivery": "queue" }),
                &id,
            );
            // A runtime that was just created starts in `Connecting`; the first
            // prompt can land before its Ante child has finished the handshake.
            // That is not an outage: the queued prompt is flushed moments later
            // by `flush_after_reconnect`. Only announce a failure once the link
            // has actually gone down, otherwise every new session flashes a
            // "backend dropped" error at the user.
            if link_is_down(&store.ante.link()) {
                log_line(&format!("ante: 与 Ante 未连接（{reason}），这条消息排进队列等重连"));
                announce_offline(&store, &id, &reason, None);
            } else {
                log_line("ante: 首次连接中，消息先排队，连上就发");
            }
        }
    }
    // A session that just became live may still carry a queue from before.
    let _ = flush_queue(&store, &id).await;

    Json(json!({ "data": { "id": user_id, "sessionID": id, "type": "user", "time": { "created": now_ms() }, "payload": { "text": text, "files": files, "agents": [], "skills": [] }, "delivery": delivery } }))
}

/// The server-scoped feed. Frames are `{id, type, data}` and the first one must
/// be `server.connected`, or the client gives up on the stream.
///
/// Each real frame gets a monotonic SSE id and is kept in a small ring. A client
/// that reconnects with `Last-Event-ID` gets the frames after it before the live
/// feed resumes — the mobile EventSource sends that header, and the desktop
/// client's REST snapshot still covers the case where the ring has rolled over.
/// The replayable frames after `last`, oldest first. The ring is appended under
/// separate locks, so concurrent publishers can interleave; sorting here keeps
/// both the replay and the live cursor monotonic.
fn replay_frames(
    log: &std::collections::VecDeque<(u64, Value, bool)>,
    last: u64,
) -> (Vec<(u64, Value)>, u64) {
    let mut replayed: Vec<(u64, Value)> = log
        .iter()
        .filter(|(seq, _, replayable)| *replayable && *seq > last)
        .map(|(seq, event, _)| (*seq, event.clone()))
        .collect();
    replayed.sort_by_key(|(seq, _)| *seq);
    let cursor = replayed.last().map(|(seq, _)| *seq).unwrap_or(last);
    (replayed, cursor)
}

async fn events(
    State(store): State<Store>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = store.events.subscribe();
    let last = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|last| {
            let latest = store.event_seq.load(std::sync::atomic::Ordering::Relaxed);
            let cursor = resume_cursor(last, latest);
            if cursor != last {
                log_line(&format!(
                    "sse: Last-Event-ID {last} 比本进程的游标 {latest} 还新，按新连接重放环形缓冲"
                ));
            }
            cursor
        });
    let index = store.event_index.clone();
    let mut replayed: Vec<(u64, Value)> = Vec::new();
    let mut cursor = last.unwrap_or(0);
    if let Some(last) = last
        && let Ok(log) = store.event_log.lock()
    {
        if let Some((oldest, _, _)) = log.front()
            && last + 1 < *oldest
        {
            log_line(&format!(
                "sse: Last-Event-ID {last} 已在环形缓冲之外，客户端需要走 REST 快照"
            ));
        }
        (replayed, cursor) = replay_frames(&log, last);
    }
    let connected = json!({
        "id": "evt_0", "type": "server.connected", "created": now_ms(), "data": {},
    });
    let first = stream::once(async move {
        Ok::<Event, Infallible>(
            Event::default()
                .event("server.connected")
                .data(connected.to_string()),
        )
    });
    let replay = stream::iter(
        replayed
            .into_iter()
            .map(|(seq, event)| Ok::<Event, Infallible>(frame(&event, seq))),
    );
    // A lagged broadcast receiver has already lost events. End this SSE rather
    // than pretending the stream is still complete: the client reconnects with
    // its last id and replays from the ring, or performs its REST snapshot when
    // the gap is older than the ring. A missing index entry means the ring
    // evicted the event while it was still in the broadcast queue; that is the
    // same gap and must end the stream, not silently drop the frame.
    let live = tokio_stream::StreamExt::filter_map(
        futures::stream::StreamExt::scan(
            tokio_stream::StreamExt::map_while(
                tokio_stream::wrappers::BroadcastStream::new(rx),
                |item| item.ok(),
            ),
            cursor,
            move |cursor, event| futures::future::ready(live_frame(&event, cursor, &index)),
        ),
        |item| item,
    );
    Sse::new(first.chain(replay).chain(live)).keep_alive(KeepAlive::default())
}

/// One live frame, or a reason to skip/end the stream:
/// `None` ends it (the index no longer has the id), `Some(None)` skips an
/// already-seen frame, `Some(Some(frame))` emits it.
fn live_frame(
    event: &Value,
    cursor: &mut u64,
    index: &std::sync::Mutex<HashMap<String, u64>>,
) -> Option<Option<Result<Event, Infallible>>> {
    let seq = index
        .lock()
        .ok()
        .and_then(|index| event["id"].as_str().and_then(|id| index.get(id).copied()));
    let Some(seq) = seq else {
        return None;
    };
    if seq <= *cursor {
        return Some(None);
    }
    *cursor = seq;
    Some(Some(Ok(frame(event, seq))))
}

/// The sequence restarts at 1 with every process, so a `Last-Event-ID` above
/// the newest cursor cannot belong to this one. Trusting it would filter every
/// live frame until the sequence caught up — after a restart that is silence.
/// Treat it as a cold connection: replay the ring from its first frame.
fn resume_cursor(last: u64, latest: u64) -> u64 {
    if last > latest { 0 } else { last }
}

fn frame(event: &Value, seq: u64) -> Event {
    let name = event["type"].as_str().unwrap_or("");
    Event::default()
        .id(seq.to_string())
        .event(name.to_string())
        .data(event.to_string())
}

const USAGE: &str = "\
antex — drive Ante through opencode's own TUI

USAGE
  antex                  Attach the TUI to the persistent 42100 service
                         (start it if needed; falls back to a temporary shim)
  antex PORT             Run an independent temporary shim on PORT and attach
  antex --session <id> [PORT]
                         Resume that session (the id the session list shows),
                         instead of the directory's last one
  antex --continue [PORT]
                         Resume the directory's last session (`-c`)
  antex --prompt <text> [PORT]
                         Same, with a first message the TUI submits once ready
                         (combine with --session/--continue to send into it)
  antex serve [PORT]     Start only the shim, stay in the foreground
  antex pair [PORT] [--origin URL]
                         Print a fresh pairing link and terminal QR from a
                         running serve (default PORT: 42100); repeat --origin
                         to choose the addresses in the QR
  antex -h | --help      Show this help
  antex -v | --version   Show backend, client and shim versions

CONNECTING A CLIENT
  opencode2 --server http://127.0.0.1:42100
  Android App: run `antex pair`, then scan the QR or paste the link.

CLIENT SUBCOMMANDS STAY WITH THE CLIENT
  antex-tui --help       The client this shim hands the terminal to
                         (upstream opencode v2 CLI). antex forwards
                         --prompt, --session and --continue.
  serve / service / upgrade / uninstall belong to stock opencode: they start
  its server and install its packages, not this shim.

ENVIRONMENT
  ANTE_BIN       Path to the `ante` binary (default: $PATH, then ~/.ante/bin/ante)
  ANTEX_CLIENT   Client to run (default: ~/.local/bin/antex-tui, then opencode2 → opencode)
  ANTEX_BIND     Address to listen on (default: 127.0.0.1; 0.0.0.0 exposes to the LAN)
  ANTEX_TOKEN    Optional token remote clients must send (loopback stays exempt)
  ANTEX_PAIRING  `1` enables one-time pairing codes even on loopback (default: on when exposed)
  ANTEX_PAIR_URL Base URL `antex pair` talks to (default: http://127.0.0.1:<PORT>)
  ANTEX_PAIR_ORIGIN
                 Comma-separated origins for the QR/links (e.g. the LAN URL only)
  ANTEX_ADVERTISE_URL
                 Public origin used in pairing links and /api/info (e.g. a Tailscale URL)
";

/// The three versions that get confused with each other. `backend` and
/// `client` are probed live, because both can be swapped under us ($ANTE_BIN,
/// $ANTEX_CLIENT) and a compiled-in answer would then be a lie.
fn print_version() {
    println!("antex {ANTEX_PKG_VERSION}");
    println!(
        "  shim      built {ANTEX_VERSION} · ante-sdk {}",
        env!("ANTE_SDK_VERSION")
    );

    match ante_executable() {
        Some(exe) => match probe_version(&exe) {
            Some(line) => println!("  backend   {line}"),
            None => println!("  backend   ante ({}) — version unavailable", exe.display()),
        },
        None => println!("  backend   ante — not found"),
    }

    let client = client_executable();
    match probe_version(&client) {
        // A stock opencode answers with its own real version.
        Some(line) => println!("  client    {line}  ({})", client.display()),
        // Our build prints a PKGBUILD placeholder (`opencode v0.0.0-makepkg-…`),
        // so fall back to the upstream release it was compiled from.
        None => println!(
            "  client    opencode {ANTEX_CLIENT_VERSION}  ({}, built from that release)",
            client.display()
        ),
    }
}

/// The first line of `<exe> --version`, or `None` when it cannot run or only
/// prints a placeholder that names no release.
fn probe_version(exe: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new(exe)
        .env("ANTE_TELEMETRY", "off")
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim().to_string();
    let placeholder = line.contains("0.0.0") || line.contains("makepkg");
    (!line.is_empty() && !placeholder).then_some(line)
}

struct Args {
    port: u16,
    port_explicit: bool,
    /// `serve` 子命令：只起服务，不接管终端。
    serve_only: bool,
    /// 交给客户端 TUI 的首条消息；模型就绪后自动提交。
    prompt: Option<String>,
    /// 直接恢复指定会话；值是 TUI 会话列表里的 id。
    session: Option<String>,
    /// 恢复当前目录的最后一个会话（客户端 `--continue` / `-c`）。
    continue_session: bool,
    /// `pair` 子命令：向已运行的 serve 要一张新的配对码/二维码。
    pair: bool,
    pair_url: Option<String>,
    /// `pair --origin`：只把这些 origin 放进链接和二维码（可重复）。
    pair_origins: Vec<String>,
}

/// `Ok(Some(args))` 正常，`Ok(None)` 已打印帮助并应退出，`Err` 是用法错误。
fn parse_args(args: Vec<String>) -> Result<Option<Args>, String> {
    let mut parsed = Args {
        port: 41999,
        port_explicit: false,
        serve_only: false,
        prompt: None,
        session: None,
        continue_session: false,
        pair: false,
        pair_url: None,
        pair_origins: Vec::new(),
    };
    let mut rest = args.into_iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-v" | "-V" | "--version" => {
                print_version();
                return Ok(None);
            }
            "serve" => parsed.serve_only = true,
            "pair" => parsed.pair = true,
            "--prompt" => {
                let value = rest.next().ok_or("--prompt needs a prompt")?;
                parsed.prompt = Some(value);
            }
            "--session" | "-s" => {
                let value = rest.next().ok_or("--session needs a session id")?;
                parsed.session = Some(value);
            }
            "--continue" | "-c" => parsed.continue_session = true,
            "--url" => {
                let value = rest.next().ok_or("--url needs a URL")?;
                parsed.pair_url = Some(value);
            }
            "--origin" => {
                let value = rest.next().ok_or("--origin needs a URL")?;
                parsed.pair_origins.push(value);
            }
            "--port" => {
                let value = rest.next().ok_or("--port needs a port number")?;
                parsed.port = value.parse().map_err(|_| format!("not a port number: {value}"))?;
                parsed.port_explicit = true;
            }
            other => match other.parse::<u16>() {
                Ok(value) => {
                    parsed.port = value;
                    parsed.port_explicit = true;
                }
                Err(_) => return Err(format!("unknown argument: {other}")),
            },
        }
    }
    if parsed.serve_only && parsed.prompt.is_some() {
        return Err("--prompt starts the TUI prompt; it cannot be used with `serve`".into());
    }
    if parsed.serve_only && (parsed.session.is_some() || parsed.continue_session) {
        return Err("--session/--continue start the TUI; they cannot be used with `serve`".into());
    }
    if parsed.session.is_some() && parsed.continue_session {
        return Err("--session and --continue pick different sessions; use one".into());
    }
    if parsed.pair
        && (parsed.serve_only
            || parsed.prompt.is_some()
            || parsed.session.is_some()
            || parsed.continue_session)
    {
        return Err("`pair` only talks to a running serve; it cannot start one".into());
    }
    if parsed.pair_url.is_some() && !parsed.pair {
        return Err("--url only applies to `pair`".into());
    }
    if !parsed.pair_origins.is_empty() && !parsed.pair {
        return Err("--origin only applies to `pair`".into());
    }
    if parsed.pair && !parsed.port_explicit {
        // The packaged user unit listens here, not on the TUI's 41999.
        parsed.port = 42100;
    }
    Ok(Some(parsed))
}

/// No explicit port means the persistent 42100 service, not a fresh shim.
fn attaches_by_default(args: &Args) -> bool {
    !args.port_explicit && !args.serve_only && !args.pair
}

/// The arguments the TUI client gets: the shim's URL, the session to open, a
/// first prompt, then the working directory.
///
/// `--session` and `--continue` are the client's own resume switches; the shim
/// only knows the archive name it stored, so passing them through is what makes
/// `antex --session <archive>` work after a client crash. They travel before
/// the positional directory because clap reads that position last.
fn client_args(
    args: &Args,
    server_url: &str,
    directory: &std::path::Path,
) -> Vec<std::ffi::OsString> {
    let mut out: Vec<std::ffi::OsString> = vec![
        "--server".into(),
        server_url.into(),
    ];
    if let Some(session) = &args.session {
        out.push("--session".into());
        out.push(session.into());
    }
    if args.continue_session {
        out.push("--continue".into());
    }
    if let Some(prompt) = &args.prompt {
        out.push("--prompt".into());
        out.push(prompt.into());
    }
    out.push(directory.as_os_str().to_os_string());
    out
}

/// `antex pair`: ask a running `antex serve` for a fresh code, then print the
/// links and a terminal QR. This is the daemon-friendly form — no service
/// restart needed, and the startup journal is only a fallback.
/// The origins a pairing QR/links may use. CLI `--origin` wins over the
/// environment, which wins over every address the service reports. This is what
/// lets a phone on Wi-Fi ignore a broken ZeroTier/Tailscale route.
fn selected_pair_origins(served: &[String], cli: &[String]) -> Result<Vec<String>, String> {
    let from_env: Vec<String> = std::env::var("ANTEX_PAIR_ORIGIN")
        .ok()
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut origins = if !cli.is_empty() {
        cli.to_vec()
    } else if !from_env.is_empty() {
        from_env
    } else {
        served.to_vec()
    };
    let mut seen = std::collections::HashSet::new();
    origins.retain_mut(|origin| {
        *origin = origin.trim().trim_end_matches('/').to_string();
        !origin.is_empty()
            && (origin.starts_with("http://") || origin.starts_with("https://"))
            && seen.insert(origin.clone())
    });
    if origins.is_empty() {
        return Err("no pairing origin: pass --origin http://<host>:<port>".to_string());
    }
    Ok(origins)
}

async fn pair_command(
    port: u16,
    url: Option<String>,
    chosen_origins: Vec<String>,
) -> Result<(), String> {
    let base = url
        .or_else(|| std::env::var("ANTEX_PAIR_URL").ok())
        .filter(|base| !base.trim().is_empty())
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let endpoint = format!("{}/api/experimental/pairing", base.trim_end_matches('/'));
    let response = reqwest::Client::new()
        .get(&endpoint)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .map_err(|err| format!("cannot reach antex at {base}: {err}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "antex at {base} answered {status}: {}",
            body.trim()
        ));
    }
    let value: Value =
        serde_json::from_str(&body).map_err(|err| format!("bad pairing response: {err}"))?;
    let code = value["code"]
        .as_str()
        .ok_or_else(|| "pairing response has no code".to_string())?;
    let served: Vec<String> = value["urls"]
        .as_array()
        .map(|urls| {
            urls.iter()
                .filter_map(|url| url.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let origins = selected_pair_origins(&served, &chosen_origins)?;
    print_pairing(code, &origins);
    Ok(())
}

/// The command that reopens the session the client just left.
///
/// `antex --session` takes the name the session list shows, which is Ante's
/// archive name. The live connection may still be keyed by the client's own id,
/// so map it back before writing the hint.
fn resume_hint(store: &Store) -> Option<String> {
    let live = store.ante.live_id()?;
    let archive = store.ante.archive_of(&live)?;
    Some(format!("antex --session {archive}"))
}

/// Put the resume command on the shell the user lands in after the TUI goes.
fn print_resume_hint(store: &Store) {
    if let Some(hint) = resume_hint(store) {
        log_line(&format!("resume: {hint}"));
        eprintln!("会话已保存，继续：{hint}");
    }
}

/// The shell exit code a child's status maps to (128 + signal for a kill).
#[cfg(unix)]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

#[cfg(not(unix))]
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

async fn service_is_up(port: u16) -> bool {
    reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/api/health"))
        .timeout(std::time::Duration::from_millis(800))
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

/// No-argument `antex` is a client of the packaged user service: use it if it
/// answers, otherwise start it and wait. `None` falls back to the old temporary
/// shim on 41999 (source builds without a systemd unit, macOS, etc.).
async fn attach_to_service() -> Option<String> {
    let url = format!("http://127.0.0.1:{SERVICE_PORT}");
    if service_is_up(SERVICE_PORT).await {
        return Some(url);
    }
    let started = std::process::Command::new("systemctl")
        .args(["--user", "start", "antex.service"])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !started {
        return None;
    }
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if service_is_up(SERVICE_PORT).await {
            return Some(url);
        }
    }
    None
}

/// Hand the terminal to the real opencode TUI. `exit_store` is set only when
/// this process owns the shim; an attach-mode client has no live store to make
/// a resume hint from.
async fn launch_tui(server_url: String, args: &Args, exit_store: Option<Store>) -> ! {
    let directory =
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(default_directory()));
    install_omarchy_theme_hook_best_effort();
    let client = client_executable();
    // Taken before the client runs: it is the client that switches the tty to
    // raw mode, and these are the modes worth putting back (see `terminal`).
    let terminal = terminal::Terminal::capture();
    let mut command = std::process::Command::new(&client);
    command.args(client_args(args, &server_url, &directory));
    // The client must not outlive us: an orphan TUI keeps the terminal in raw
    // mode, where even Ctrl+C produces no signal to get out with.
    terminal::die_with_parent(&mut command);
    // Pin the client's update check off. It compares the version the client
    // reports against opencode.ai's release for its channel; this package's
    // build reports `0.0.0-makepkg-<timestamp>` (`antex-tui --version`), a
    // version no release channel knows. Measured 2026-11-12: the endpoint for
    // that channel answers 404 "Artifact not found", so nothing is shown today
    // — but that is the network's answer, not a guarantee, and the client would
    // render a "/update to install v…" line on the home screen the moment it
    // changed. Pinning it here makes that impossible regardless.
    // `/update` could never work on this package anyway: its install paths only
    // know the curl/Homebrew/winget/npm layouts (`cli/src/services/updater.ts`,
    // `method()`), not a pacman-owned file, so it only ever answers "Could not
    // detect the installation method". Updating means a new package from CI,
    // not self-modifying `/usr/bin`. Set unconditionally, so the outcome does
    // not depend on the caller's environment.
    command.env("OPENCODE_DISABLE_AUTOUPDATE", "1");
    if let Some(config) = client_config_from_disk() {
        command.env("OPENCODE_CLI_CONFIG_CONTENT", config);
    }
    // Spawn here, on the thread that lives as long as the process: the Linux
    // parent-death signal fires when *the spawning thread* exits, so spawning
    // from a short-lived thread would kill the TUI immediately.
    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            terminal.restore();
            eprintln!("起不了 opencode 客户端（{}）：{err}", client.display());
            eprintln!("用 ANTEX_CLIENT 指定它的路径；或只起服务：antex serve {}", args.port);
            herdr::release().await;
            std::process::exit(1);
        }
    };
    // A `kill` on us must reach the client too, or it outlives us holding the
    // terminal in raw mode. Stopped as soon as the client is gone, so a late
    // signal cannot land on a recycled pid.
    let (forwarder, forwarded) = terminal::forward_death_signals(child.id());

    // The TUI owns the terminal; when it exits, so do we. Waiting on a blocking
    // thread keeps the signal forwarder (a runtime task) alive to do its job.
    enum Ended {
        Exited(std::io::Result<std::process::ExitStatus>),
        /// Waiting itself failed (the blocking task panicked or was cancelled).
        Lost(tokio::task::JoinError),
        /// A signal was forwarded and the client still has not gone in 5s.
        Wedged,
    }
    let mut wait_task = tokio::task::spawn_blocking(move || {
        let mut child = child;
        child.wait()
    });
    // No timeout while the user is working — the TUI runs for hours. Only once a
    // signal has been forwarded does the wait become bounded, so a client that
    // ignores it cannot keep the shim (and the tty) hostage.
    let ended = tokio::select! {
        joined = &mut wait_task => match joined {
            Ok(status) => Ended::Exited(status),
            Err(err) => Ended::Lost(err),
        },
        _ = forwarded => match tokio::time::timeout(std::time::Duration::from_secs(5), &mut wait_task).await {
            Ok(Ok(status)) => Ended::Exited(status),
            Ok(Err(err)) => Ended::Lost(err),
            Err(_) => Ended::Wedged,
        },
    };
    forwarder.abort();

    match ended {
        Ended::Exited(Ok(status)) => {
            // It restores the terminal itself on a clean exit, but not when it
            // was killed — do it unconditionally, it is a no-op otherwise.
            terminal.restore();
            log_line(&format!("client exited: {status}"));
            if status.success() {
                eprintln!("antex: 客户端已退出。");
            } else {
                eprintln!("antex: 客户端异常退出（{status}）。");
            }
            if let Some(store) = &exit_store { print_resume_hint(store); }
            // Hand the pane back before we go. Herdr would clear it anyway once
            // the shell is back, but that takes a second or two.
            herdr::release().await;
            std::process::exit(exit_code(status))
        }
        Ended::Exited(Err(err)) => {
            terminal.restore();
            log_line(&format!("client wait failed: {err}"));
            eprintln!("opencode 客户端异常退出：{err}");
            if let Some(store) = &exit_store { print_resume_hint(store); }
            herdr::release().await;
            std::process::exit(1)
        }
        Ended::Lost(err) => {
            terminal.restore();
            log_line(&format!("waiting for the client failed: {err}"));
            eprintln!("等客户端退出时出错：{err}");
            if let Some(store) = &exit_store { print_resume_hint(store); }
            herdr::release().await;
            std::process::exit(1)
        }
        // The forwarded signal did not stop it. Put the terminal back and go,
        // rather than hang with the tty in whatever mode the client left it.
        Ended::Wedged => {
            log_line(&format!("terminal: 客户端 {} 收到信号后 5s 内没有退出，垫片自己收尾", client.display()));
            terminal.restore();
            eprintln!("antex: 客户端 5s 内没有退出，垫片自己收尾。");
            if let Some(store) = &exit_store { print_resume_hint(store); }
            herdr::release().await;
            std::process::exit(128 + libc::SIGTERM)
        }
    }
}

#[tokio::main]
async fn main() {
    let args = match parse_args(std::env::args().skip(1).collect()) {
        Ok(Some(args)) => args,
        Ok(None) => return,
        Err(err) => {
            eprintln!("error: {err}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    if args.pair {
        if let Err(err) = pair_command(args.port, args.pair_url, args.pair_origins).await {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
        return;
    }
    // Where our own messages go, decided before anything can report a problem:
    // one-command mode hands the terminal to the TUI, so a file is the only
    // place they survive being printed. Serve mode keeps them on stdout.
    let _ = LOG_FILE.set(if args.serve_only {
        None
    } else {
        Some(std::env::temp_dir().join("antex.log"))
    });

    // No explicit port means "use the persistent server": 42100 if it is up,
    // otherwise start the packaged user service and attach. Only when no
    // service can be reached do we fall back to the old temporary shim.
    let attach_default = attaches_by_default(&args);
    if attach_default {
        if let Some(url) = attach_to_service().await {
            log_line(&format!("client: attaching to {url}"));
            launch_tui(url, &args, None).await;
        }
        log_line("client: persistent service unavailable; using temporary shim");
    }

    // `ANTEX_BIND=0.0.0.0` (or a LAN/tailnet address) is what lets a phone
    // reach the shim; the default stays local so existing TUI use is unchanged.
    let bind_host = std::env::var("ANTEX_BIND")
        .ok()
        .map(|host| host.trim().to_string())
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let _ = BIND_HOST.set(bind_host.clone());

    // Inside a Herdr pane, report what this pane's agent is doing; elsewhere
    // this is inert (see `mod herdr`). Reports go out with every turn, so
    // there is nothing to set up here.

    // Write down what we found instead of turning into an interface that does
    // nothing. The log is the only reader: the TUI owns the terminal next.
    ante_selfcheck().await;

    let store = Store::new();
    // Restore client id ↔ archive pairs written by earlier runs before the
    // first client asks for anything.
    hydrate_aliases(&store);
    features::pty::bind_store(store.clone());
    let exit_store = store.clone();
    // Ante is connected lazily at startup; its events feed every opencode
    // session this shim serves.
    tokio::spawn(spawn_ante(store.clone()));
    tokio::spawn(runtime_reaper(store.clone()));
    let app = Router::new()
        .route("/auth/connect/{code}", get(auth_connect))
        .route("/api/health", get(health))
        // `server.info` is what the client's version check calls.
        .route("/api/info", get(health))
        .route("/api/pair", post(official_pair_code))
        .route("/health", get(health))
        .route("/api/location", get(location_get))
        .route("/api/form", get(forms_all))
        .route("/api/shell", get(empty_reads).post(empty_reads))
        .route("/api/reference", get(empty_reads))
        .route("/api/integration", get(integrations::list))
        .route("/api/integration/{id}", get(integrations::get))
        .route("/api/integration/{id}/connect/key", post(integrations::connect_key))
        .route("/api/integration/{id}/connect/oauth", post(integrations::connect_oauth))
        .route(
            "/api/integration/{id}/connect/oauth/{attempt}",
            get(integrations::oauth_status).delete(integrations::oauth_cancel),
        )
        .route(
            "/api/integration/{id}/connect/oauth/{attempt}/complete",
            post(integrations::oauth_complete),
        )
        .route("/api/credential", get(integrations::credentials))
        .route(
            "/api/credential/{id}",
            patch(integrations::credential_update).delete(integrations::credential_delete),
        )
        .route("/api/credential/{id}/activate", post(integrations::credential_activate))
        .route("/api/project", get(bare_empty_array))
        .route("/api/mcp/resource", get(mcp_resources_empty))
        .route("/api/fs/list", get(fs_list))
        .route("/api/fs/find", get(fs_find))
        .route("/api/experimental/fs/write", post(fs_write))
        .route("/api/agent", get(agents))
        .route("/api/config", get(config))
        .route("/api/config/shell", get(bare_empty_array))
        .route("/api/config/providers", get(config_providers))
        .route("/api/provider", get(providers))
        .route("/api/model", get(models))
        .route("/api/model/default", get(model_default))
        .route("/api/plugin", get(plugins))
        // The sidebar's quota panel asks over the plugin RPC route: it is the one
        // "any id, any method" door in the client's generated client, so the client
        // patch needs no generated-code change (`src/quota.rs`).
        .route("/api/rpc/{rpc_id}/{method}", post(quota::rpc))
        .route("/api/skill", get(skills))
        .route("/api/command", get(empty_reads))
        .route("/api/mcp", get(mcp_servers))
        .route(
            "/api/experimental/mcp/{server}",
            axum::routing::put(mcp_runtime_unsupported).delete(mcp_runtime_unsupported),
        )
        .route(
            "/api/experimental/mcp/{server}/connect",
            post(mcp_runtime_unsupported),
        )
        .route(
            "/api/experimental/mcp/{server}/disconnect",
            post(mcp_runtime_unsupported),
        )
        .route("/api/experimental/migration/v1", get(migration))
        .route("/api/experimental/capabilities", get(empty_reads))
        .route("/api/experimental/flag", get(experimental_flag))
        .route("/api/experimental/client-mcp", get(experimental_client_mcp))
        .route("/api/experimental/voice/models", get(experimental_voice_models))
        .route("/api/experimental/pairing", get(pairing_code))
        .route("/api/experimental/usage/limits", get(usage_limits))
        .route("/api/experimental/job", get(empty_jobs))
        .route("/api/experimental/job/{id}/cancel", post(job_cancel_unsupported))
        .route("/api/experimental/media/{id}", get(media_unsupported))
        .route("/api/experimental/session/stats", get(session_stats))
        .route("/api/experimental/session/{id}/export", get(session_export))
        .route("/api/session", get(sessions_list).post(session_create))
        .route("/api/session/active", get(active_session))
        .route("/api/session/{id}", get(session_get).delete(session_delete).patch(session_update))
        .route(
            "/api/experimental/session/{id}/wait",
            post(session_wait),
        )
        .route(
            "/api/session/{id}/revert/stage",
            post(session_revert_stage),
        )
        .route(
            "/api/session/{id}/revert",
            delete(session_revert_clear),
        )
        .route(
            "/api/session/{id}/revert/commit",
            post(session_revert_commit),
        )
        .route("/api/session/{id}/move", post(session_move))
        .route("/api/session/{id}/message", get(session_messages))
        .route("/api/session/{id}/message/{message_id}", get(session_message))
        .route("/api/session/{id}/prompt", post(session_prompt_route))
        .route("/api/session/{id}/shell", post(session_shell))
        .route("/api/shell/{id}", get(shell_get))
        .route("/api/shell/{id}/output", get(shell_output))
        .route("/api/session/{id}/interrupt", post(session_interrupt))
        .route("/api/session/{id}/permission", get(session_permissions))
        .route("/api/session/{id}/permission/{request_id}/reply", post(permission_reply))
        .route("/api/permission/request", get(permission_request))
        .route("/api/session/{id}/inbox", get(session_inbox))
        .route(
            "/api/session/{id}/inbox/{inbox_id}",
            patch(session_inbox_update).delete(session_inbox_cancel),
        )
        .route("/api/session/{id}/form", get(session_forms))
        .route(
            "/api/session/{id}/form/{form_id}",
            get(session_form_get).delete(session_form_cancel),
        )
        .route("/api/session/{id}/form/{form_id}/reply", post(session_form_reply))
        .route("/api/session/{id}/model", post(session_model))
        .route("/api/session/{id}/compact", post(session_compact))
        .route("/api/session/{id}/command", post(session_command))
        .route("/api/session/{id}/background", post(session_background))
        .route("/api/session/{id}/fork", post(session_fork))
        .route("/api/session/{id}/agent", post(session_agent))
        .route("/api/session/{id}/view", post(no_content))
        .route("/api/event", get(events))
        .merge(push::router())
        .fallback(fallback);
    let app = features::fs::routes(app);
    let app = features::pty::routes(app);
    let app = features::vcs::routes(app);
    let app = adapters::rune::routes(app)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(axum::middleware::from_fn(require_auth))
        .layer(axum::middleware::from_fn(log_request))
        .with_state(store);

    // 一体化模式可以多开：端口被占就往后找，不是错误。`serve` 模式按你给的端口，
    // 占了就明确报错（那是「我只起服务」的意思，换端口会让人连错）。
    let mut listener = None;
    let mut bound_port = args.port;
    for offset in 0..20u16 {
        let candidate = args.port.saturating_add(offset);
        match tokio::net::TcpListener::bind((bind_host.as_str(), candidate)).await {
            Ok(l) => {
                listener = Some(l);
                bound_port = candidate;
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && !args.serve_only => continue,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                eprintln!(
                    "端口 {candidate} 已被占用。换一个端口，或先停掉占用它的进程：\n  fuser -k {candidate}/tcp"
                );
                std::process::exit(1);
            }
            Err(err) => {
                eprintln!("监听 {bind_host}:{candidate} 失败：{err}");
                std::process::exit(1);
            }
        }
    }
    let Some(listener) = listener else {
        eprintln!("从 {} 起连续 20 个端口都被占用，换个起点：antex {}", args.port, args.port + 50);
        std::process::exit(1);
    };

    let port = bound_port;
    let _ = SERVER_PORT.set(port);
    let _ = SERVER_URL.set(format!("http://127.0.0.1:{port}"));
    if args.serve_only {
        println!("antex 服务已起在 http://127.0.0.1:{port}");
        if !bind_is_loopback() {
            println!("监听 {bind_host}:{port}（手机用这一台机器的 LAN/Tailscale 地址）");
        }
        println!("客户端这样连：opencode2 --server http://127.0.0.1:{port}");
        if pairing().enabled() {
            let origins = pairing_origins(port);
            if let Some(code) = pairing().issue_code() {
                print_pairing(&code, &origins);
            }
            if origins.iter().all(|origin| origin_is_loopback(origin)) {
                println!("⚠ 配对链接只有回环地址，手机不可达；设置 ANTEX_BIND=0.0.0.0 或 ANTEX_ADVERTISE_URL。");
            }
        } else if auth_required() {
            println!("远程客户端需要 token：Authorization Bearer <ANTEX_TOKEN>（或 Basic opencode:<token>）。");
        } else if !bind_is_loopback() {
            println!("⚠ 正在监听非回环地址，但没有 ANTEX_TOKEN / 配对；同网段任何人都能驱动这台机器。");
        }
        // A manual client misses the override the one-command mode adds, so hand
        // it over as a paste-ready prefix when the user has no opinion of their own.
        if let Some(config) = client_config_from_disk() {
            println!("（贴图预览、标签栏、以及做不了的那些入口与键位，都在这一份里：在前面加上 OPENCODE_CLI_CONFIG_CONTENT='{config}'）");
        }
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("serve");
        return;
    }

    // Default mode: serve in the background, then hand the terminal to the real
    // opencode TUI — one command instead of two.
    tokio::spawn(async move {
        if let Err(err) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        {
            eprintln!("antex: 服务结束：{err}");
        }
    });
    if port != args.port {
        println!("port {} is taken, using {port} instead", args.port);
    }
    // The TUI owns the terminal here, so pairing links go to `/tmp/antex.log`.
    if pairing().enabled()
        && let Some(code) = pairing().issue_code()
    {
        for origin in pairing_origins(port) {
            log_line(&format!("pair: {origin}/auth/connect/{code}"));
        }
    }
    launch_tui(format!("http://127.0.0.1:{port}"), &args, Some(exit_store)).await;
}


/// Unknown reads answer with the envelope so list-shaped reads do not blow up;
/// the client's next error names the shape that is actually wanted.
async fn fallback(req: axum::extract::Request) -> Response {
    // Every read that is legitimately empty now has an explicit route (for
    // example `/api/config/shell` answers `[]`). An unknown path is not a
    // feature: answering 200 with an empty envelope made probes believe a
    // Browser/Terminal/VCS panel existed and hid real client bugs. Say 404.
    unsupported_route(format!(
        "{} {} is not implemented by antex.",
        req.method(),
        req.uri().path()
    ))
}

#[cfg(test)]
/// Serializes the tests that swap `ANTE_HOME`. They keep their temp homes after
/// the test ends: `ante_home()` is process-global, so a parallel test can stage a
/// file into whichever home is current, and deleting it would pull that file out
/// from under the other test.
pub(crate) static ANTE_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fs_find_serves_relative_paths_from_the_location() {
        let root = std::env::temp_dir().join(format!("antex-fs-find-http-{}", std::process::id()));
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).expect("temp dir");
        std::fs::write(sub.join("hit.txt"), b"x").expect("file");
        let mut params = HashMap::new();
        params.insert(
            "location[directory]".to_string(),
            root.to_string_lossy().into_owned(),
        );
        params.insert("query".to_string(), "hit".to_string());
        let response = fs_find(Query(params)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["data"][0]["path"], json!("sub/hit.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fs_entries_are_relative_to_the_location() {
        let root = std::env::temp_dir().join(format!("antex-fs-rel-{}", std::process::id()));
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).expect("temp dir");
        std::fs::write(sub.join("file.txt"), b"x").expect("file");
        let entries = fs_entries(&sub, 10, Some(&root));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["path"], json!("sub/file.txt"));
        assert_eq!(entries[0]["type"], json!("file"));
    }

    #[test]
    fn fs_root_joins_a_relative_path_under_the_location() {
        let mut params = HashMap::new();
        params.insert("location[directory]".to_string(), "/repo".to_string());
        params.insert("path".to_string(), "src".to_string());
        assert_eq!(fs_root(&params), "/repo/src");
        params.remove("path");
        assert_eq!(fs_root(&params), "/repo");
        params.insert("path".to_string(), "/absolute".to_string());
        assert_eq!(fs_root(&params), "/absolute");
        params.clear();
        params.insert("path".to_string(), "relative".to_string());
        assert_eq!(fs_root(&params), "relative");
    }

    #[test]
    fn fs_list_claim_is_exclusive_until_the_guard_drops() {
        let path = format!("/tmp/antex-claim-test-{}", std::process::id());
        let claim = fs_list_claim(&path).expect("first claim");
        assert!(fs_list_claim(&path).is_none(), "a second read must wait");
        drop(claim);
        assert!(
            fs_list_claim(&path).is_some(),
            "the path frees after the read"
        );
    }

    #[tokio::test]
    async fn fs_list_timeout_keeps_the_path_claimed_but_returns_the_slot() {
        let slow = format!("/tmp/antex-slow-{}", std::process::id());
        let claim = fs_list_claim(&slow).expect("first claim");
        let failed = fs_list_within(
            slow.clone(),
            claim,
            std::time::Duration::from_millis(50),
            |_| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                Vec::new()
            },
        )
        .await;
        assert_eq!(failed, Err(FsListFailure::Timeout));

        // The abandoned read still owns the path: retries must not stack.
        assert!(
            fs_list_claim(&slow).is_none(),
            "a stuck read keeps its path claimed"
        );

        // Its slot came back with the timeout, so other folders still list.
        let fast = format!("/tmp/antex-fast-{}", std::process::id());
        let claim = fs_list_claim(&fast).expect("claim for another folder");
        let listed = fs_list_within(
            fast,
            claim,
            std::time::Duration::from_millis(500),
            |_| Vec::new(),
        )
        .await;
        assert_eq!(listed, Ok(Vec::new()));

        // Once the stuck read returns, the path frees itself without a restart.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            fs_list_claim(&slow).is_some(),
            "the path frees when the read returns"
        );
    }

    #[test]
    fn prompt_reaches_the_client_and_defaults_to_none() {
        let plain = parse_args(vec![]).unwrap().unwrap();
        assert!(plain.prompt.is_none());

        let prompted = parse_args(vec![
            "--prompt".into(),
            "diagnose the crash".into(),
            "42000".into(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(prompted.port, 42000);
        assert_eq!(prompted.prompt.as_deref(), Some("diagnose the crash"));
    }

    #[test]
    fn prompt_needs_a_value_and_serve_rejects_it() {
        assert!(matches!(
            parse_args(vec!["--prompt".into()]),
            Err(err) if err.contains("--prompt")
        ));
        assert!(matches!(
            parse_args(vec!["serve".into(), "--prompt".into(), "x".into()]),
            Err(err) if err.contains("serve")
        ));
    }

    #[test]
    fn session_and_continue_reach_the_client() {
        let resumed = parse_args(vec!["--session".into(), "ses_abc".into(), "42000".into()])
            .unwrap()
            .unwrap();
        assert_eq!(resumed.session.as_deref(), Some("ses_abc"));
        assert!(!resumed.continue_session);
        assert_eq!(resumed.port, 42000);

        let short = parse_args(vec!["-s".into(), "ses_short".into()]).unwrap().unwrap();
        assert_eq!(short.session.as_deref(), Some("ses_short"));

        let continued = parse_args(vec!["--continue".into()]).unwrap().unwrap();
        assert!(continued.continue_session);
        assert!(continued.session.is_none());

        let short_continued = parse_args(vec!["-c".into()]).unwrap().unwrap();
        assert!(short_continued.continue_session);
    }

    #[test]
    fn session_flags_are_rejected_where_they_cannot_apply() {
        assert!(matches!(
            parse_args(vec!["--session".into()]),
            Err(err) if err.contains("--session")
        ));
        assert!(matches!(
            parse_args(vec!["serve".into(), "--session".into(), "x".into()]),
            Err(err) if err.contains("serve")
        ));
        assert!(matches!(
            parse_args(vec!["pair".into(), "--continue".into()]),
            Err(err) if err.contains("pair")
        ));
        assert!(matches!(
            parse_args(vec![
                "--session".into(),
                "x".into(),
                "--continue".into()
            ]),
            Err(err) if err.contains("--session")
        ));
    }

    #[test]
    fn the_client_gets_the_resume_flags_before_the_directory() {
        let args = parse_args(vec![
            "--session".into(),
            "ses_abc".into(),
            "--prompt".into(),
            "hello".into(),
        ])
        .unwrap()
        .unwrap();
        let out: Vec<String> = client_args(
            &args,
            "http://127.0.0.1:42000",
            std::path::Path::new("/tmp/x"),
        )
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            out,
            [
                "--server",
                "http://127.0.0.1:42000",
                "--session",
                "ses_abc",
                "--prompt",
                "hello",
                "/tmp/x",
            ]
        );
    }

    #[test]
    fn the_resume_hint_names_antes_archive_not_the_client_id() {
        let dir = std::env::temp_dir().join(format!("antex-resume-hint-{}", std::process::id()));
        let archive = "ses_archive_hint";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let store = Store::new();
        *store.ante.live.lock().unwrap() = Some("ses_client_hint".to_string());
        store
            .ante
            .archives
            .lock()
            .unwrap()
            .insert("ses_client_hint".to_string(), archive.to_string());
        let hint = resume_hint(&store);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(hint.as_deref(), Some("antex --session ses_archive_hint"));

    }

    #[test]
    fn location_scoped_envelopes_echo_the_requested_directory() {
        let params = HashMap::from([(
            "location[directory]".to_string(),
            "/home/someone/Projects/antex".to_string(),
        )]);
        assert_eq!(
            requested_directory(&params),
            "/home/someone/Projects/antex"
        );
        let body = envelope_at("/home/someone/Projects/antex", json!([])).0;
        assert_eq!(
            body["location"]["directory"],
            json!("/home/someone/Projects/antex")
        );
    }

    #[test]
    fn session_titles_carry_no_control_characters() {
        // 2026-11-14: Ante titled a session with the first prompt and the client
        // died setting the window title — OpenTUI's native control rejects C0/DEL/C1
        // with InvalidArgument. Titles are OSC strings, so nothing control-shaped
        // may reach the store or the wire.
        assert_eq!(
            clean_title("#工作报告\n\n天河\t私厨"),
            "#工作报告  天河 私厨"
        );
        assert_eq!(clean_title("a\u{7f}b\u{85}c"), "a b c");
        assert!(clean_title(&"字".repeat(80)).chars().count() <= 60);
    }

    #[test]
    fn a_transcript_pages_back_to_its_beginning_without_losing_or_repeating_a_row() {
        // The client reads a session newest-first and stops asking the moment an
        // answer has no `cursor.next`, so a transcript longer than one page used
        // to be its newest page and nothing else (2026-11-12: a 1358-row session
        // showed 20 rows and scrolling up just stopped).
        let all: Vec<Value> = (0..1358).map(|index| json!({ "id": format!("m{index}") })).collect();
        let mut seen: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let (page, next) = paginate_messages(all.clone(), cursor.as_deref(), Some(20), true);
            pages += 1;
            assert!(pages < 100, "paging never reached the end");
            seen.extend(
                page.iter()
                    .map(|row| row["id"].as_str().unwrap().to_string()),
            );
            match next.get("next").and_then(Value::as_str) {
                Some(value) => cursor = Some(value.to_string()),
                None => break,
            }
        }
        assert_eq!(pages, 68); // 1358 rows at 20 per page, last page short
        assert_eq!(seen.len(), all.len(), "a row went missing between pages");
        // In order and unique: no page repeated the one before it.
        assert_eq!(
            seen,
            (0..1358).map(|index| format!("m{index}")).collect::<Vec<_>>()
        );
    }

    #[test]
    fn rows_arriving_mid_paging_do_not_shift_the_page_boundary() {
        // The bug this guards (2026-11-13): the cursor used to be an offset, so a
        // reply arriving while the reader walked backwards slid every older row
        // forward by one. The boundary stopped naming a row and started naming a
        // position, and the reader skipped exactly as many rows as arrived —
        // while the client, seeing pages it had already read, could also decide
        // history had run out and stop for good.
        let mut all: Vec<Value> = (0..100)
            .map(|index| json!({ "id": format!("m{index:03}") }))
            .collect();
        let (first, next) = paginate_messages(all.clone(), None, Some(20), true);
        assert_eq!(first.len(), 20);
        let anchor = next["next"].as_str().unwrap().to_string();

        // Three new rows land at the newest end while the reader is paging back.
        // With an id cursor they cannot move the page boundary; with an offset
        // they would push the next page three rows along.
        let mut fresh: Vec<Value> = (0..3).map(|index| json!({ "id": format!("new{index}") })).collect();
        fresh.extend(all);
        all = fresh;

        let (second, _) = paginate_messages(all, Some(&anchor), Some(20), true);
        let ids: Vec<&str> = second.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids[0], "m020",
            "the page after m019 must still start at m020, not skip rows that arrived"
        );
        assert_eq!(ids.len(), 20);
    }

    #[test]
    fn paging_survives_the_client_dropping_the_order_parameter() {
        // The client sends `order=desc` on the first request and then walks history
        // with `limit=20&cursor=…` and no `order` at all. Ordering used to follow
        // the request, so page two flipped to oldest-first while the cursor still
        // named a row near the newest end; the page came back full of rows already
        // on screen and carried no `next`, and scrolling died on page two. Measured
        // 2026-11-13: 39 of 311 rows, then nothing for the rest of the session.
        let last = 60;
        let ascending: Vec<Value> = (0..last).map(|index| json!({ "id": format!("m{index}") })).collect();
        // The first request: newest first, exactly what the shim serves for
        // `order=desc` before pagination.
        let mut page_input = ascending.clone();
        page_input.reverse();
        let (first, next) = paginate_messages(page_input, None, Some(20), true);
        assert_eq!(first.len(), 20);
        let mut cursor = next["next"].as_str().unwrap().to_string();
        // 60 rows newest-first: the first page is m59..m40, so the boundary is m40.
        assert_eq!(cursor, "d:m40", "the cursor must record the direction it came from");

        // Every later request: no `order`, ordering recovered from the cursor.
        let mut seen: Vec<String> = first
            .iter()
            .map(|row| row["id"].as_str().unwrap().to_string())
            .collect();
        let mut pages = 1;
        while !cursor.is_empty() {
            let descending = cursor_is_descending(&cursor);
            assert!(descending, "a bare page walk stays newest-first");
            let mut input = ascending.clone();
            if descending {
                input.reverse();
            }
            let (page, next) = paginate_messages(input, Some(&cursor), Some(20), descending);
            pages += 1;
            assert!(pages < 20, "paging never reached the end");
            assert!(!page.is_empty(), "page {pages} came back empty, which ends paging");
            let ids: Vec<String> = page
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_string())
                .collect();
            assert!(
                ids.iter().all(|id| !seen.contains(id)),
                "page {pages} repeated rows already on screen"
            );
            seen.extend(ids);
            cursor = next["next"].as_str().unwrap_or("").to_string();
        }
        assert_eq!(seen.len(), last as usize, "the walk must reach every row");
        assert_eq!(seen.last().unwrap(), "m0", "and end on the oldest one");
    }

    #[test]
    fn a_short_transcript_answers_with_no_next_cursor() {
        let all: Vec<Value> = (0..5).map(|index| json!({ "id": format!("m{index}") })).collect();
        let (page, cursor) = paginate_messages(all.clone(), None, Some(20), true);
        assert_eq!(page.len(), 5);
        assert_eq!(cursor, json!({}), "an exhausted transcript must not ask for more");
        // No limit at all (the shim's own curl-friendly default) is one page too.
        let (page, cursor) = paginate_messages(all, None, None, true);
        assert_eq!(page.len(), 5);
        assert_eq!(cursor, json!({}));
    }

    #[test]
    fn the_last_page_does_not_hand_back_a_cursor() {
        // Exactly one page, and one page plus one row: the cursor must appear only
        // when a further page actually exists, or the client keeps asking.
        let exact: Vec<Value> = (0..20).map(|index| json!({ "id": format!("m{index}") })).collect();
        let (page, cursor) = paginate_messages(exact, None, Some(20), true);
        assert_eq!(page.len(), 20);
        assert_eq!(cursor, json!({}), "an exactly-full last page has nothing after it");

        let one_more: Vec<Value> = (0..21).map(|index| json!({ "id": format!("m{index}") })).collect();
        let (page, cursor) = paginate_messages(one_more, None, Some(20), true);
        assert_eq!(page.len(), 20);
        assert_eq!(cursor["next"], json!("d:m19"));
    }

    #[test]
    fn an_unusable_cursor_starts_over_instead_of_failing() {
        // A stale or hand-mangled cursor must not blank the session view: an empty
        // page would tell the client there is no older history and freeze the view.
        let all: Vec<Value> = (0..30).map(|index| json!({ "id": format!("m{index}") })).collect();
        for bad in ["not-an-id", "", "gone"] {
            let (page, cursor) = paginate_messages(all.clone(), Some(bad), Some(20), true);
            assert_eq!(page[0]["id"], json!("m0"), "cursor {bad:?} should restart at the top");
            assert_eq!(cursor["next"], json!("d:m19"));
        }
    }

    #[test]
    fn tools_the_client_draws_get_its_name() {
        assert_eq!(client_tool_name("Bash"), "shell");
        assert_eq!(client_tool_name("Agent"), "subagent");
        assert_eq!(client_tool_name("AskUser"), "question");
        // No counterpart on the client side: Ante's own name, generic cell.
        assert_eq!(client_tool_name("Edit"), "Edit");
        // The client's todo list is built by matching this exact lowercase
        // name, so the rename is what makes the sidebar block and the
        // transcript's `# Todos` cell appear at all.
        assert_eq!(client_tool_name("TodoWrite"), "todowrite");
    }

    #[test]
    fn read_and_write_gain_the_path_key_the_client_reads() {
        let read = client_tool_args("Read", &json!({ "file_path": "/tmp/a", "limit": 10 }));
        assert_eq!(read["path"], json!("/tmp/a"));
        assert_eq!(read["limit"], json!(10));
        // Keys the two sides already agree on stay as they are.
        let grep = client_tool_args("Grep", &json!({ "pattern": "x", "path": "/tmp" }));
        assert_eq!(grep["path"], json!("/tmp"));
        assert_eq!(grep.get("file_path"), None);
    }

    #[test]
    fn only_a_down_link_counts_as_an_outage() {
        assert!(!link_is_down(&Link::Connecting));
        assert!(!link_is_down(&Link::Up));
        assert!(link_is_down(&Link::Down {
            reason: "gone".to_string(),
            since: 1,
            attempt: 1,
        }));
    }

    #[test]
    fn reconnect_backoff_grows_then_holds() {
        // The first retry is quick — a host restarted by hand comes back at once.
        assert_eq!(reconnect_delay(1), 1.0);
        let delays: Vec<f32> = (1..=8).map(reconnect_delay).collect();
        for pair in delays.windows(2) {
            assert!(pair[1] >= pair[0], "backoff must not shrink: {delays:?}");
        }
        assert_eq!(delays.last(), Some(&30.0), "and it must stop growing: {delays:?}");
    }

    #[test]
    fn a_failing_link_reports_one_outage_not_one_per_retry() {
        let ante = Ante::new();
        assert!(!ante.link().json()["connected"].as_bool().unwrap());
        assert_eq!(ante.link().json()["state"], json!("connecting"));

        ante.link_down("第一次".to_string(), 1);
        let first = ante.link().json()["attempt"].clone();
        assert_eq!(first, json!(1));

        ante.link_up();
        assert_eq!(ante.link().json()["state"], json!("up"));
        assert_eq!(ante.link().json()["connected"], json!(true));

        ante.link_down("第二次".to_string(), 3);
        assert_eq!(ante.link().json()["reason"], json!("第二次"));
        assert_eq!(ante.link().json()["attempt"], json!(3));

        // 同一次断线里的重试不重置起点，否则「断了多久」永远只有几秒。
        let since = ante.link().json()["since"].clone();
        ante.link_down("第二次，又试了一遍".to_string(), 4);
        assert_eq!(ante.link().json()["since"], since);
    }

    /// Drive the live pump with a scripted event stream, the way Ante delivers
    /// one, and read back what it published. The `store.events` broadcast is the
    /// same channel the HTTP layer consumes, so this is the live path's real
    /// output, not a re-implementation of it.
    ///
    /// The stream always ends (that is how the pump returns), and its end is
    /// itself an event: a dropped connection makes the shim report the outage as
    /// a row of its own. Those rows are a different concern, so they are filtered
    /// out -- these tests are about the turn.
    fn run_pump(events: Vec<ante_sdk::protocol::Evt>) -> Vec<Value> {
        run_pump_with(events, false)
    }

    /// Drive the pump with a scripted event stream; `manual` seeds the
    /// `/compact` request the HTTP route would have set, so the row can be
    /// labelled the way that path is.
    fn run_pump_with(events: Vec<ante_sdk::protocol::Evt>, manual: bool) -> Vec<Value> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        runtime.block_on(async move {
            let store = Store::new();
            // The pump addresses every event by the session the connection is
            // driving; without one it drops them all.
            *store.ante.active.lock().unwrap() = Some("ses_test".to_string());
            if manual {
                store
                    .ante
                    .compact_requested
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let mut feed = store.events.subscribe();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            for event in events {
                tx.send(ante_sdk::protocol::event_msg(event, None)).expect("queue event");
            }
            drop(tx);
            pump_events(&store, rx).await;
            drop(store);
            let mut seen = Vec::new();
            while let Ok(event) = feed.try_recv() {
                let notice = event["data"]["assistantMessageID"]
                    .as_str()
                    .map(|id| id.starts_with("msg_offline"))
                    .unwrap_or(false);
                if !notice {
                    seen.push(event);
                }
            }
            seen
        })
    }

    fn step_events(seen: &[Value], kind: &str) -> Vec<Value> {
        seen.iter().filter(|event| event["type"] == json!(kind)).cloned().collect()
    }

    fn usage(input: u32, output: u32) -> ante_sdk::protocol::Evt {
        ante_sdk::protocol::Evt::UsageUpdate {
            usage: ante_sdk::protocol::Usage {
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: None,
                cache_write_tokens: None,
            },
            context: None,
        }
    }

    fn tool(id: &str) -> ante_sdk::protocol::Evt {
        ante_sdk::protocol::Evt::ToolStart(ante_sdk::protocol::ToolUse {
            id: id.to_string(),
            name: "Read".to_string(),
            args: json!({ "file_path": "/tmp/a" }),
            malformed_args: None,
            signature: None,
        })
    }

    fn tool_done(id: &str) -> ante_sdk::protocol::Evt {
        ante_sdk::protocol::Evt::ToolEnd(ante_sdk::protocol::ToolEnd {
            tool_use_id: id.to_string(),
            tool_name: "Read".to_string(),
            status: ante_sdk::protocol::ToolEndStatus::Completed,
            result_json: json!("ok"),
        })
    }

    fn turn_start() -> ante_sdk::protocol::Evt {
        ante_sdk::protocol::Evt::TurnStart { turn_id: ante_sdk::protocol::Id::new("op_t") }
    }

    fn turn_end() -> ante_sdk::protocol::Evt {
        ante_sdk::protocol::Evt::TurnEnd {
            turn_id: ante_sdk::protocol::Id::new("op_t"),
            status: ante_sdk::protocol::TurnEndStatus::Completed,
            steps: 1,
        }
    }

    #[test]
    fn a_late_turn_end_is_filed_under_the_session_that_started_it() {
        // The regression: A is running, the client opens B, and A's TurnEnd
        // arrives afterwards. The end has to close A; filing it under B leaves
        // A in the phone's busy set with a spinner that never stops.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            *store.ante.active.lock().unwrap() = Some("ses_a".to_string());
            let mut feed = store.events.subscribe();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let pump_store = store.clone();
            let pump = tokio::spawn(async move { pump_events(&pump_store, rx).await });
            let turn_id = ante_sdk::protocol::Id::new("op_t");

            tx.send(ante_sdk::protocol::event_msg(
                Evt::TurnStart { turn_id },
                None,
            ))
            .expect("queue turn start");
            let mut started = false;
            while !started {
                let event = tokio::time::timeout(std::time::Duration::from_secs(2), feed.recv())
                    .await
                    .expect("turn start should be processed")
                    .expect("event feed alive");
                started = event["type"] == json!("session.execution.started");
            }
            // The client switches to B while A is still open.
            *store.ante.active.lock().unwrap() = Some("ses_b".to_string());
            tx.send(ante_sdk::protocol::event_msg(
                Evt::TurnEnd {
                    turn_id,
                    status: ante_sdk::protocol::TurnEndStatus::Completed,
                    steps: 1,
                },
                None,
            ))
            .expect("queue turn end");
            drop(tx);
            pump.await.expect("pump task");

            let mut seen = Vec::new();
            while let Ok(event) = feed.try_recv() {
                seen.push(event);
            }
            let ended = step_events(&seen, "session.execution.succeeded");
            assert_eq!(ended.len(), 1, "A's turn must close exactly once");
            assert_eq!(ended[0]["data"]["sessionID"], json!("ses_a"));
            assert!(
                step_events(&seen, "session.execution.succeeded")
                    .iter()
                    .all(|event| event["data"]["sessionID"] != json!("ses_b")),
                "B must not inherit A's turn end"
            );
        });
    }

    #[test]
    fn a_switch_while_busy_queues_and_keeps_the_live_session() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            *store.ante.active.lock().unwrap() = Some("ses_a".to_string());
            *store.ante.live.lock().unwrap() = Some("ses_a".to_string());
            store.ante.set_busy(true);
            let (op_tx, mut op_rx) = tokio::sync::mpsc::channel(8);
            *store.ante.ops.lock().await = Some(OpSender::new(op_tx));

            let prompt = json!({
                "text": "B 的消息",
                "id": "msg_b",
                "delivery": "steer",
            });
            let _ = session_prompt(
                State(store.clone()),
                Path("ses_b".to_string()),
                Json(prompt),
            )
            .await;

            assert_eq!(store.ante.active.lock().unwrap().as_deref(), Some("ses_a"));
            assert_eq!(store.ante.live_id().as_deref(), Some("ses_a"));
            assert!(op_rx.try_recv().is_err(), "a busy switch must not send an op");
            let queued = store.queued("ses_b");
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0]["delivery"], json!("queue"));
        });
    }

    #[test]
    fn a_queued_prompt_survives_a_reload_as_queued_work() {
        let dir = std::env::temp_dir().join(format!("antex-pending-{}", std::process::id()));
        let path = dir.join("pending.json");
        let mut queues = HashMap::new();
        queues.insert(
            "ses_a".to_string(),
            vec![
                json!({
                    "id": "msg_queued", "sessionID": "ses_a", "delivery": "steer",
                    "time": { "created": 1 }, "payload": { "text": "queued text" },
                }),
                json!({
                    "id": "msg_sent", "sessionID": "ses_a", "delivery": "sent",
                    "time": { "created": 2 }, "payload": { "text": "already accepted" },
                }),
            ],
        );
        write_pending(&path, &queues).expect("write pending");
        let loaded = load_pending(Some(&path));
        assert_eq!(loaded["ses_a"].len(), 1);
        assert_eq!(loaded["ses_a"][0]["id"], json!("msg_queued"));
        assert_eq!(loaded["ses_a"][0]["delivery"], json!("queue"));
        assert_eq!(loaded["ses_a"][0]["payload"]["text"], json!("queued text"));

    }

    #[test]
    fn pending_saves_are_serialized_and_drop_inline_files() {
        let dir = std::env::temp_dir().join(format!("antex-pending-save-{}", std::process::id()));
        let path = dir.join("pending.json");
        let mut store = Store::new();
        store.pending_path = Some(path.clone());
        {
            let mut queues = store.pending.lock().unwrap();
            let queue = queues.entry("ses_a".to_string()).or_default();
            queue.push(json!({
                "id": "msg_one", "sessionID": "ses_a", "delivery": "queue",
                "time": { "created": 1 },
                "payload": {
                    "text": "one", "staged_text": "one @file",
                    "files": [{ "data": "aGVsbG8=" }],
                },
            }));
            queue.push(json!({
                "id": "msg_two", "sessionID": "ses_a", "delivery": "queue",
                "time": { "created": 2 },
                "payload": { "text": "two", "staged_text": "two" },
            }));
        }
        let a = store.clone();
        let b = store.clone();
        let first = std::thread::spawn(move || a.save_pending());
        let second = std::thread::spawn(move || b.save_pending());
        first.join().expect("first save");
        second.join().expect("second save");
        let loaded = load_pending(Some(&path));
        let queue = &loaded["ses_a"];
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0]["payload"]["staged_text"], json!("one @file"));
        assert_eq!(queue[0]["payload"]["files"], json!([]));
        assert_eq!(queue[1]["payload"]["files"], json!([]));

    }

    #[test]
    fn turn_end_requeues_unread_steers_instead_of_delivering_them() {
        let store = Store::new();
        {
            let mut queues = store.pending.lock().unwrap();
            queues
                .entry("ses_a".to_string())
                .or_default()
                .extend([
                    json!({
                        "id": "msg_done", "sessionID": "ses_a", "delivery": "steer",
                        "time": { "created": 1 }, "payload": { "text": "done" },
                    }),
                    json!({
                        "id": "msg_new", "sessionID": "ses_a", "delivery": "steer",
                        "time": { "created": 3 }, "payload": { "text": "new" },
                    }),
                    json!({
                        "id": "msg_later", "sessionID": "ses_a", "delivery": "queue",
                        "time": { "created": 4 }, "payload": { "text": "later" },
                    }),
                ]);
        }
        store.remember_delivery(
            "ses_a",
            "msg_acked",
            json!({
                "id": "msg_acked", "sessionID": "ses_a", "delivery": "steer",
                "time": { "created": 2 }, "payload": { "text": "acked" },
            }),
        );
        store.mark_delivered("msg_done");
        assert_eq!(
            requeue_unread_steers(
                &store,
                "ses_a",
                vec!["msg_done".to_string(), "msg_acked".to_string()],
            ),
            2
        );
        let queued = store.queued("ses_a");
        assert_eq!(queued.len(), 3);
        assert_eq!(queued[0]["id"], json!("msg_acked"));
        assert_eq!(queued[1]["id"], json!("msg_new"));
        assert_eq!(queued[2]["id"], json!("msg_later"));
        assert!(
            queued.iter().all(|item| item["id"] != json!("msg_done")),
            "a steer delivered at a step must not be requeued"
        );
    }

    #[test]
    fn a_fresh_runtime_queues_without_announcing_an_outage() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            let mut rt = store.clone();
            rt.session = Some("ses_fresh".to_string());
            rt.runtimes = Arc::new(Mutex::new(HashMap::new()));
            rt.closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            rt.ante = Ante::new();
            store.runtimes.lock().unwrap().insert("ses_fresh".to_string(), rt);

            let mut feed = store.events.subscribe();
            let prompt = json!({ "text": "第一条", "id": "msg_fresh", "delivery": "steer" });
            let _ = session_prompt(
                State(store.clone()),
                Path("ses_fresh".to_string()),
                Json(prompt),
            )
            .await;

            assert_eq!(store.queued("ses_fresh")[0]["delivery"], json!("queue"));
            let mut kinds = Vec::new();
            while let Ok(event) = feed.try_recv() {
                kinds.push(event["type"].as_str().unwrap_or("").to_string());
            }
            assert!(
                !kinds.iter().any(|kind| kind == "session.execution.failed"),
                "a first connection must not be reported as an outage: {kinds:?}"
            );
            assert!(
                kinds.iter().any(|kind| kind == "session.inbox.delivery.changed"),
                "the queued receipt should still be visible: {kinds:?}"
            );
        });
    }

    #[test]
    fn a_runtime_flushes_its_own_queued_prompt_without_touching_shared_a() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            *store.ante.active.lock().unwrap() = Some("ses_a".to_string());
            *store.ante.live.lock().unwrap() = Some("ses_a".to_string());
            store.ante.set_busy(true);
            let (main_tx, mut main_rx) = tokio::sync::mpsc::channel(8);
            *store.ante.ops.lock().await = Some(OpSender::new(main_tx));

            let mut rt = store.clone();
            rt.session = Some("ses_b".to_string());
            rt.runtimes = Arc::new(Mutex::new(HashMap::new()));
            rt.closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            rt.ante = Ante::new();
            *rt.ante.active.lock().unwrap() = None;
            *rt.ante.live.lock().unwrap() = None;
            rt.ante.set_busy(true);
            let (rt_tx, mut rt_rx) = tokio::sync::mpsc::channel(8);
            *rt.ante.ops.lock().await = Some(OpSender::new(rt_tx));
            store.runtimes.lock().unwrap().insert("ses_b".to_string(), rt.clone());

            let prompt = json!({
                "text": "B 的消息",
                "id": "msg_b",
                "delivery": "steer",
            });
            let _ = session_prompt(
                State(store.clone()),
                Path("ses_b".to_string()),
                Json(prompt),
            )
            .await;
            assert_eq!(store.queued("ses_b")[0]["delivery"], json!("queue"));
            assert!(main_rx.try_recv().is_err(), "shared A must not receive B's prompt");

            // B's own turn boundary flushes B; shared A's boundary never does.
            let runtime_b = store.existing_runtime("ses_b").expect("runtime B");
            runtime_b.ante.set_busy(false);
            flush_after_turn(&runtime_b, "ses_b").await;

            assert_eq!(runtime_b.ante.live_id().as_deref(), Some("ses_b"));
            assert_eq!(store.queued("ses_b")[0]["delivery"], json!("steer"));
            let mut sent = 0;
            while rt_rx.try_recv().is_ok() {
                sent += 1;
            }
            assert!(sent >= 3, "StartSession + UpdateSession + UserInput, got {sent}");
            assert!(main_rx.try_recv().is_err(), "shared A must remain untouched");
        });
    }

    #[test]
    fn session_start_persists_the_client_id_next_to_the_archive() {
        let dir = std::env::temp_dir().join(format!("antex-session-start-sidecar-{}", std::process::id()));
        let archive = "ses_01M9577KYYWB7B5WY9YBGVTW6D";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            *store.ante.active.lock().unwrap() = Some("ses_client_sidecar".to_string());
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let pump_store = store.clone();
            let pump = tokio::spawn(async move { pump_events(&pump_store, rx).await });
            let event = serde_json::from_value(json!({
                "SessionStart": {
                    "model": { "id": "m" },
                    "provider": { "id": "p", "display_name": "P", "base_url": "http://localhost" },
                    "session_id": archive,
                    "cwd": "/tmp",
                    "permission_mode": "auto",
                }
            }))
            .expect("SessionStart event");
            tx.send(ante_sdk::protocol::event_msg(event, None)).expect("queue start");
            drop(tx);
            pump.await.expect("pump task");
        });
        let stored = read_client_id(archive);
        let indexed = read_client_index().get("ses_client_sidecar").cloned();
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(stored.as_deref(), Some("ses_client_sidecar"));
        assert_eq!(indexed.as_deref(), Some(archive));

    }

    #[test]
    fn a_client_id_is_indexed_before_the_archive_directory_exists() {
        // The live failure: `SessionStart` arrives before Ante creates
        // `sessions/<archive>/`, so the sidecar write has nowhere to land. The
        // index is written at that moment and must already answer both ways.
        let dir = std::env::temp_dir().join(format!("antex-client-index-early-{}", std::process::id()));
        let archive = "ses_01M9577KYYWB7B5WY9YBGVTW6E";
        let client = "ses_client_early";
        std::fs::create_dir_all(dir.join("sessions")).expect("temp sessions dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };

        write_client_index(archive, client);
        let indexed = read_client_index().get(client).cloned();
        let public_before = public_id_for(archive);
        let resolved_before = archive_for_id(client);

        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("archive dir");
        let resolved_after = archive_for_id(client);
        let public_after = public_id_for(archive);
        let sidecar = read_client_id(archive);

        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(indexed.as_deref(), Some(archive));
        assert_eq!(public_before, client, "the index answers before the directory exists");
        assert_eq!(resolved_before, None, "nothing to resume until the archive is on disk");
        assert_eq!(resolved_after.as_deref(), Some(archive));
        assert_eq!(public_after, client);
        assert_eq!(sidecar.as_deref(), Some(client), "the list backfills the sidecar");

    }

    #[test]
    fn a_hand_written_index_resolves_a_client_id_after_a_restart() {
        // The manual-repair path: the JSON is the source of truth when the
        // sidecar is missing, and `hydrate_aliases` must load it at startup.
        let dir = std::env::temp_dir().join(format!("antex-client-index-manual-{}", std::process::id()));
        let archive = "ses_01M9577KYYWB7B5WY9YBGVTW6F";
        let client = "ses_client_manual";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp archive dir");
        std::fs::write(
            dir.join("sessions").join(CLIENT_INDEX_FILE),
            format!(r#"{{"{client}":"{archive}"}}"#),
        )
        .expect("hand-written index");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };

        let resolved = archive_for_id(client);
        let public = public_id_for(archive);
        let store = Store::new();
        hydrate_aliases(&store);
        let hydrated = store.ante.archive_of(client);
        let canonical = store.canonical_session(archive);

        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(resolved.as_deref(), Some(archive));
        assert_eq!(public, client);
        assert_eq!(hydrated.as_deref(), Some(archive));
        assert_eq!(canonical, client, "both spellings share one runtime key");

    }

    #[test]
    fn a_second_session_does_not_prune_a_pending_index_entry() {
        // Ante creates the archive directory after SessionStart, so a second
        // session can start while the first pair is still pending. Writing the
        // second must not treat the first as stale.
        let dir = std::env::temp_dir().join(format!("antex-client-index-pending-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sessions")).expect("temp sessions dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };

        let archive_a = "ses_archive_pending_a";
        let archive_b = "ses_archive_pending_b";
        write_client_index(archive_a, "ses_client_pending_a");
        write_client_index(archive_b, "ses_client_pending_b");
        let map = read_client_index();

        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(
            map.get("ses_client_pending_a").map(String::as_str),
            Some(archive_a)
        );
        assert_eq!(
            map.get("ses_client_pending_b").map(String::as_str),
            Some(archive_b)
        );

    }

    #[test]
    fn a_corrupt_index_is_left_for_manual_repair() {
        let dir = std::env::temp_dir().join(format!("antex-client-index-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sessions")).expect("temp sessions dir");
        let raw = "{ this is not json";
        std::fs::write(dir.join("sessions").join(CLIENT_INDEX_FILE), raw).expect("corrupt index");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };

        write_client_index("ses_archive_corrupt", "ses_client_corrupt");
        let after = std::fs::read_to_string(client_index_file()).expect("index still there");

        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(after, raw, "a typo must not erase the other pairs");

    }

    #[test]
    fn the_archive_spelling_of_the_live_session_is_not_a_switch() {
        // The regression behind the missing phone message: the phone addressed
        // the session by Ante's archive id while the runtime was keyed by the
        // client id. The old raw `live != id` comparison treated that as a
        // switch and queued the prompt behind itself for minutes.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            store.remember_runtime_alias("ses_client", "ses_archive");
            let mut rt = store.clone();
            rt.session = Some("ses_client".to_string());
            rt.runtimes = Arc::new(Mutex::new(HashMap::new()));
            rt.ante = Ante::new();
            *rt.ante.active.lock().unwrap() = Some("ses_client".to_string());
            *rt.ante.live.lock().unwrap() = Some("ses_client".to_string());
            rt.ante.set_busy(true);
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            *rt.ante.ops.lock().await = Some(OpSender::new(tx));
            store
                .runtimes
                .lock()
                .unwrap()
                .insert("ses_client".to_string(), rt);

            let mut feed = store.events.subscribe();
            let _ = session_prompt(
                State(store.clone()),
                Path("ses_archive".to_string()),
                Json(json!({
                    "text": "手机插嘴",
                    "id": "msg_archive_spelling",
                    "delivery": "steer",
                })),
            )
            .await;

            let sent = rx.try_recv().expect("the prompt must reach Ante");
            assert!(
                matches!(sent.op, ante_sdk::protocol::Op::Steer(ref text) if text == "手机插嘴"),
                "the archive spelling must steer the live turn, got {:?}",
                sent.op
            );
            assert_eq!(
                store.queued("ses_client")[0]["delivery"],
                json!("steer"),
                "the prompt is held as a pending steer, not queued as another session"
            );

            let mut saw_user = false;
            while let Ok(event) = feed.try_recv() {
                if event["type"] == json!("message.updated") {
                    assert_eq!(event["data"]["sessionID"], json!("ses_client"));
                    saw_user = true;
                }
            }
            assert!(saw_user, "the prompt should be announced under the live id");
        });
    }

    #[test]
    fn every_step_of_a_turn_gets_its_streamed_marker() {
        // A turn of three steps, in the shape Ante really uses: content and usage
        // come together, the usage sits *before* the tools the call asked for, and
        // one call asks for tools only (no content at all).
        let seen = run_pump(vec![
            turn_start(),
            ante_sdk::protocol::Evt::Thinking("想想".to_string()),
            ante_sdk::protocol::Evt::AgentMessage("第一步".to_string()),
            usage(100, 50),
            tool("t1"),
            tool_done("t1"),
            // Tools only: no content, so its usage arrives with no step open.
            usage(200, 60),
            tool("t2"),
            tool_done("t2"),
            ante_sdk::protocol::Evt::Thinking("再想想".to_string()),
            ante_sdk::protocol::Evt::AgentMessage("最后".to_string()),
            usage(300, 70),
            turn_end(),
        ]);

        let started = step_events(&seen, "session.step.started");
        let streamed = step_events(&seen, "session.step.streamed");
        let ended = step_events(&seen, "session.step.ended");
        assert_eq!(started.len(), 3, "three model calls, three steps");
        // The client drops the *whole turn's* tok/s when one step lacks this mark,
        // so every step must carry one -- including the tool-only step.
        assert_eq!(streamed.len(), 3, "one marker per step, no misses");
        assert_eq!(ended.len(), 3);

        // Each step's own numbers, in order: a subagent's or a neighbour's must not
        // leak into it.
        let outputs: Vec<u64> = ended.iter().map(|e| e["data"]["tokens"]["output"].as_u64().unwrap()).collect();
        assert_eq!(outputs, vec![50, 60, 70]);

        // The one step that asked only for tools still carries its own numbers --
        // it took them through `pending_usage`.
        assert_eq!(ended[1]["data"]["tokens"]["input"], json!(200));
        assert_eq!(ended[1]["data"]["finish"], json!("tool-calls"));
        assert_eq!(ended[2]["data"]["finish"], json!("stop"));
    }

    #[test]
    fn a_step_draws_its_duration_from_the_dispatch_anchor() {
        // `created` is the dispatch anchor and `streamed` is the moment the call
        // reported its usage: the gap between them is the generation time the
        // client turns into tok/s. Anchoring `created` on the content's own
        // timestamp instead would make every step zero-length.
        let seen = run_pump(vec![
            turn_start(),
            ante_sdk::protocol::Evt::AgentMessage("答".to_string()),
            usage(100, 50),
            turn_end(),
        ]);
        let started = step_events(&seen, "session.step.started");
        let streamed = step_events(&seen, "session.step.streamed");
        assert_eq!(started.len(), 1);
        let created = started[0]["data"]["started"].as_i64().expect("an anchor");
        let done = streamed[0]["created"].as_i64().expect("a timestamp");
        assert!(created <= done, "the anchor must not postdate the mark");
    }

    #[test]
    fn a_step_that_never_reports_is_still_marked() {
        // An interrupted call: the turn ends with the step still open and nothing
        // ever streamed. The mark is forced at the close, because one step without
        // it costs every other step of the turn its figure.
        let seen = run_pump(vec![
            turn_start(),
            ante_sdk::protocol::Evt::Thinking("被打断了".to_string()),
            turn_end(),
        ]);
        assert_eq!(step_events(&seen, "session.step.streamed").len(), 1);
        assert_eq!(step_events(&seen, "session.step.ended").len(), 1);
    }

    #[test]
    fn an_interrupted_turn_is_not_reported_as_success() {
        // A cancelled turn used to hit the `not Error` branch and publish
        // `execution.succeeded`. That clears the spinner but erases the fact that
        // the reply was cut off; the transcript then shows a half reasoning block
        // as if it were a complete answer.
        let seen = run_pump(vec![
            turn_start(),
            ante_sdk::protocol::Evt::Thinking("half an answer".to_string()),
            ante_sdk::protocol::Evt::TurnEnd {
                turn_id: ante_sdk::protocol::Id::new("op_interrupted"),
                status: ante_sdk::protocol::TurnEndStatus::Interrupted {
                    reason: Some("turn cancelled".to_string()),
                },
                steps: 1,
            },
        ]);
        let interrupted = step_events(&seen, "session.execution.interrupted");
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0]["data"]["reason"], json!("user"));
        assert!(step_events(&seen, "session.execution.succeeded").is_empty());
        let failed = step_events(&seen, "session.step.failed");
        assert_eq!(failed.len(), 1, "the interrupted step must carry its error");
        assert_eq!(failed[0]["data"]["error"]["type"], json!("aborted"));
        assert_eq!(failed[0]["data"]["error"]["message"], json!("Step interrupted"));
    }

    #[test]
    fn active_sessions_follow_execution_phases_not_the_live_pointer() {
        let store = Store::new();
        store.ante.set_execution(
            "ses_running",
            ExecutionPhase::Running,
            Some("turn_1".to_string()),
            None,
        );
        store.ante.set_execution("ses_done", ExecutionPhase::Completed, None, None);
        assert_eq!(store.ante.active_execution_ids(), vec!["ses_running".to_string()]);

        store.ante.set_execution(
            "ses_running",
            ExecutionPhase::Interrupted,
            Some("turn_1".to_string()),
            Some("turn cancelled".to_string()),
        );
        assert!(store.ante.active_execution_ids().is_empty());
        let status = store.ante.execution_json("ses_running");
        assert_eq!(status["phase"], json!("interrupted"));
        assert_eq!(status["detail"], json!("turn cancelled"));
    }

    #[test]
    fn client_and_archive_ids_resolve_to_one_runtime() {
        let store = Store::new();
        let mut runtime = store.clone();
        runtime.session = Some("ses_client".to_string());
        runtime.runtimes = Arc::new(Mutex::new(HashMap::new()));
        runtime.ante = Ante::new();
        store
            .runtimes
            .lock()
            .unwrap()
            .insert("ses_client".to_string(), runtime);
        store.remember_runtime_alias("ses_client", "ses_archive");

        let by_client = store.existing_runtime("ses_client").expect("client runtime");
        let by_archive = store.existing_runtime("ses_archive").expect("archive alias");
        assert_eq!(by_client.session, by_archive.session);
        assert_eq!(by_archive.session.as_deref(), Some("ses_client"));

        store.close_runtime("ses_archive");
        assert!(store.runtimes.lock().unwrap().is_empty());
        assert!(store.existing_runtime("ses_client").is_none());
    }

    #[test]
    fn a_persisted_client_id_is_the_sessions_public_id() {
        let dir = std::env::temp_dir().join(format!("antex-public-id-{}", std::process::id()));
        let archive = "ses_archive_public";
        let client = "ses_client_public";
        let session = dir.join("sessions").join(archive);
        std::fs::create_dir_all(&session).expect("temp session dir");
        std::fs::write(
            session.join("meta.json"),
            json!({
                "id": archive,
                "started_time": "2026-12-06T00:00:00Z",
                "dir": "/tmp",
                "model": "m",
                "provider": "p",
            })
            .to_string(),
        )
        .expect("meta");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        write_client_id(archive, client);
        let listed = ante_sessions(&Store::new());
        let info = ante_session_info(client).expect("client info");
        let restored = {
            let store = Store::new();
            hydrate_aliases(&store);
            (
                store.canonical_session(archive),
                store.ante.archive_of(client),
            )
        };
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert!(listed.iter().any(|session| session["id"] == json!(client)));
        assert!(!listed.iter().any(|session| session["id"] == json!(archive)));
        assert_eq!(info["id"], json!(client));
        assert_eq!(restored.0, client);
        assert_eq!(restored.1.as_deref(), Some(archive));

    }

    #[test]
    fn a_client_id_sidecar_keeps_the_first_client() {
        let dir = std::env::temp_dir().join(format!("antex-client-sidecar-{}", std::process::id()));
        let archive = "ses_archive_sidecar";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        write_client_id(archive, "ses_client_first");
        write_client_id(archive, "ses_client_second");
        let stored = read_client_id(archive);
        let public = public_id_for(archive);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(stored.as_deref(), Some("ses_client_first"));
        assert_eq!(public, "ses_client_first");

    }

    #[test]
    fn handed_prompts_are_scoped_to_their_session() {
        let store = Store::new();
        store.remember_handed("ses_a", "msg_a", "same text");
        store.remember_handed("ses_b", "msg_b", "same text");
        assert_eq!(store.handed_for("ses_a"), vec![("same text".to_string(), "msg_a".to_string())]);
        assert_eq!(store.handed_for("ses_b"), vec![("same text".to_string(), "msg_b".to_string())]);
    }

    #[test]
    fn a_persisted_delivery_receipt_keeps_the_client_id_after_a_restart() {
        // The in-memory `handed` map is empty after a restart; the receipt is
        // what still ties Ante's recorded UserInput back to the id the client
        // is holding. Without this fallback the transcript grows a second copy
        // under a log-derived id and the optimistic row sinks to the bottom.
        let store = Store::new();
        store.remember_delivery(
            "ses_a",
            "msg_client",
            json!({
                "id": "msg_client",
                "sessionID": "ses_a",
                "payload": { "text": "hello" },
            }),
        );
        assert_eq!(
            store.handed_for("ses_a"),
            vec![("hello".to_string(), "msg_client".to_string())]
        );
        assert!(store.handed_for("ses_b").is_empty());
    }

    #[test]
    fn handed_prompts_are_found_under_the_archive_id() {
        // The prompt is recorded under the id the client sent, while a
        // transcript is read back under Ante's archive id. Without resolving
        // both sides through `archive_of`, the read falls back to a log-derived
        // id and the client draws the same prompt twice: its pending card for
        // the client id stays next to the row it just read.
        let _guard = ANTE_HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("antex-handed-{}", std::process::id()));

        std::fs::create_dir_all(dir.join("sessions").join("ses_archive")).unwrap();
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };

        let store = Store::new();
        store
            .ante
            .archives
            .lock()
            .unwrap()
            .insert("ses_client".to_string(), "ses_archive".to_string());
        store.remember_handed("ses_client", "msg_client", "hello");
        store.remember_delivery(
            "ses_client",
            "msg_ledger",
            json!({ "id": "msg_ledger", "payload": { "text": "from the ledger" } }),
        );

        assert_eq!(
            store.handed_for("ses_archive"),
            vec![
                ("hello".to_string(), "msg_client".to_string()),
                ("from the ledger".to_string(), "msg_ledger".to_string()),
            ]
        );

        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

    }

    #[test]
    fn session_wait_does_not_inherit_another_sessions_busy_turn() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            store.ante.set_busy(true);
            let started = std::time::Instant::now();
            let status = session_wait(State(store), Path("ses_b".to_string()))
                .await
                .status();
            assert_eq!(status, axum::http::StatusCode::NO_CONTENT);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "B has no runtime; A's busy flag must not hold B for 20s"
            );
        });
    }

    #[test]
    fn a_repeated_prompt_id_is_accepted_once_and_reads_back_before_the_log() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let store = Store::new();
            let mut rt = store.clone();
            rt.session = Some("ses_idem".to_string());
            rt.runtimes = Arc::new(Mutex::new(HashMap::new()));
            rt.closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            rt.ante = Ante::new();
            *rt.ante.active.lock().unwrap() = Some("ses_idem".to_string());
            *rt.ante.live.lock().unwrap() = Some("ses_idem".to_string());
            let (op_tx, mut op_rx) = tokio::sync::mpsc::channel(8);
            *rt.ante.ops.lock().await = Some(OpSender::new(op_tx));
            store
                .runtimes
                .lock()
                .unwrap()
                .insert("ses_idem".to_string(), rt);

            let prompt = json!({
                "text": "only once",
                "id": "msg_idem",
                "delivery": "steer",
            });
            let first = session_prompt(
                State(store.clone()),
                Path("ses_idem".to_string()),
                Json(prompt.clone()),
            )
            .await;
            assert_eq!(first.0["data"]["id"], json!("msg_idem"));
            let mut sent = 0;
            while op_rx.try_recv().is_ok() {
                sent += 1;
            }
            assert_eq!(sent, 2, "same-session prompt: update + input");

            let second = session_prompt(
                State(store.clone()),
                Path("ses_idem".to_string()),
                Json(prompt),
            )
            .await;
            assert_eq!(second.0["data"]["id"], json!("msg_idem"));
            assert!(op_rx.try_recv().is_err(), "the retry must not send another op");

            // The accepted row is visible even before Ante has logged it.
            let message = session_message(
                State(store.clone()),
                Path(("ses_idem".to_string(), "msg_idem".to_string())),
            )
            .await
            .expect("accepted row");
            assert_eq!(message.0["data"]["id"], json!("msg_idem"));
            assert_eq!(message.0["data"]["text"], json!("only once"));
        });
    }

    #[test]
    fn a_failed_turn_marks_its_error_step_too() {
        // The failure row is an assistant step of the turn like any other: the
        // client counts it, so it needs the mark or the turn shows no tok/s at all.
        let seen = run_pump(vec![
            turn_start(),
            ante_sdk::protocol::Evt::TurnEnd {
                turn_id: ante_sdk::protocol::Id::new("op_t"),
                status: ante_sdk::protocol::TurnEndStatus::Error(
                    ante_sdk::protocol::Notice {
                        kind: Some("rate_limited".to_string()),
                        headline: "限流了".to_string(),
                        details: Vec::new(),
                    },
                ),
                steps: 1,
            },
        ]);
        let started = step_events(&seen, "session.step.started");
        let streamed = step_events(&seen, "session.step.streamed");
        assert_eq!(started.len(), 1, "the failure is reported as its own step");
        assert_eq!(streamed.len(), 1, "and carries the mark every step needs");

        // Two `step.failed` land on that one row: the failure itself, then the
        // stream ending, which the shim reports as an outage against the row still
        // open. The client folds both into the same message, so the second is not a
        // second step -- the count above is what says so.
        let failed = step_events(&seen, "session.step.failed");
        assert_eq!(failed.len(), 2);
        assert_eq!(
            failed[0]["data"]["assistantMessageID"],
            failed[1]["data"]["assistantMessageID"],
            "the outage is attached to the failed row, not a new one"
        );
    }

    #[test]
    fn a_no_op_compact_notice_settles_the_compaction_row() {
        // Ante 0.4.1 sends the no-op path as one Info notice with neither an
        // id nor a kind; the old InfoBlock pair is gone, so the headline is
        // the only discriminator. The row still has to be opened and closed.
        let seen = run_pump_with(
            vec![ante_sdk::protocol::Evt::Info(
                "Context is already within budget; nothing to compact.".into(),
            )],
            true,
        );
        let started = step_events(&seen, "session.compaction.started");
        let ended = step_events(&seen, "session.compaction.ended");
        assert_eq!(started.len(), 1);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0]["data"]["reason"], json!("manual"));
        assert_eq!(
            ended[0]["data"]["text"],
            json!("Context is already within budget; nothing to compact.")
        );
    }

    #[test]
    fn an_auto_compaction_is_labelled_auto() {
        // Ante starts this one itself; no client `/compact` came first.
        let seen = run_pump(vec![
            ante_sdk::protocol::Evt::CompactStart,
            ante_sdk::protocol::Evt::CompactEnd { summary: Some("summary".into()) },
        ]);
        let started = step_events(&seen, "session.compaction.started");
        let ended = step_events(&seen, "session.compaction.ended");
        assert_eq!(started.len(), 1);
        assert_eq!(ended.len(), 1);
        assert_eq!(started[0]["data"]["reason"], json!("auto"));
        assert_eq!(ended[0]["data"]["reason"], json!("auto"));
    }

    #[test]
    fn a_requested_compaction_is_labelled_manual_only_once() {
        // One `/compact` request labels one row; a later auto compaction is
        // not allowed to inherit it.
        let seen = run_pump_with(
            vec![
                ante_sdk::protocol::Evt::CompactStart,
                ante_sdk::protocol::Evt::CompactEnd { summary: Some("first".into()) },
                ante_sdk::protocol::Evt::CompactStart,
                ante_sdk::protocol::Evt::CompactEnd { summary: Some("second".into()) },
            ],
            true,
        );
        let started = step_events(&seen, "session.compaction.started");
        let ended = step_events(&seen, "session.compaction.ended");
        assert_eq!(started.len(), 2);
        assert_eq!(ended.len(), 2);
        assert_eq!(started[0]["data"]["reason"], json!("manual"));
        assert_eq!(ended[0]["data"]["reason"], json!("manual"));
        assert_eq!(started[1]["data"]["reason"], json!("auto"));
        assert_eq!(ended[1]["data"]["reason"], json!("auto"));
    }

    #[test]
    fn the_offline_row_is_throttled() {        let ante = Ante::new();
        let floor = std::time::Duration::from_secs(20);
        assert!(ante.notice_due(floor), "第一条要放行");
        assert!(!ante.notice_due(floor), "紧接着的第二条要被挡住");
        // 门槛为零就等于不限流，测试和调试要的就是这个。
        assert!(ante.notice_due(std::time::Duration::ZERO));
    }

    #[test]
    fn ask_user_becomes_a_form_with_its_options() {
        // The shape Ante sends, verbatim.
        let args = json!({ "questions": [
            { "header": "发版", "question": "这两个改动要现在发版装上吗？", "options": [
                { "label": "发，走 CI（推荐）", "description": "改 pkgver → 提交 → tag → 推" },
                { "label": "先不发，攒着" },
            ]},
            { "header": "Checks", "question": "Pick previews", "multiple": true, "options": [
                { "label": "Diff" }, { "label": "Subagent" },
            ]},
        ]});
        let form = askuser_form(&args, "ses_1", "msg_1", "call_9").unwrap();
        assert_eq!(form["id"], json!("frm_call_9"));
        assert_eq!(form["sessionID"], json!("ses_1"));
        assert_eq!(form["metadata"]["kind"], json!("question"));
        assert_eq!(form["metadata"]["tool"]["id"], json!("call_9"));
        assert_eq!(form["metadata"]["tool"]["messageID"], json!("msg_1"));
        let fields = form["fields"].as_array().unwrap();
        assert_eq!(fields.len(), 2);
        // One pick is a `string` carrying options — the client has no enum field.
        assert_eq!(fields[0]["type"], json!("string"));
        assert_eq!(fields[0]["title"], json!("发版"));
        assert_eq!(fields[0]["description"], json!("这两个改动要现在发版装上吗？"));
        // The label is also the value: the answer travels back as the words the
        // user saw.
        assert_eq!(fields[0]["options"][0]["value"], json!("发，走 CI（推荐）"));
        assert_eq!(fields[0]["options"][1]["description"], Value::Null);
        // A multi pick is a `multiselect`, and free text stays possible either
        // way: these are options, not the last word.
        assert_eq!(fields[1]["type"], json!("multiselect"));
        assert_eq!(fields[1]["options"][1]["value"], json!("Subagent"));
        assert_eq!(fields[0]["custom"], json!(true));
        // Nothing to ask is not a form.
        assert!(askuser_form(&json!({ "questions": [] }), "s", "m", "c").is_none());
        assert!(askuser_form(&json!({}), "s", "m", "c").is_none());
    }

    #[test]
    fn the_answer_reads_back_as_the_user_would_say_it() {
        let form = json!({ "fields": [
            { "key": "q0", "title": "发版" },
            { "key": "q1", "title": "Checks" },
        ]});
        let answer = json!({ "q0": "先不发，攒着", "q1": ["Diff", "Subagent"] });
        assert_eq!(
            question_answer_text(&form, &answer),
            "Answering the question:\n- 发版: 先不发，攒着\n- Checks: Diff, Subagent"
        );
        // A question left blank is not an answer, and a fully blank form is still
        // worth saying out loud — "nothing" is not something to guess at.
        assert!(question_answer_text(&form, &json!({ "q0": "" })).contains("skipped"));
        assert_eq!(question_answer_text(&form, &json!({})), "(the user skipped this question)");
    }

    #[test]
    fn a_form_event_carries_the_location_the_client_routes_by() {
        // Without it the client reads the frame and throws it away — no error, no
        // form. Both the event and the form itself need it: the client's
        // `removeForm` keeps a form that carries none, so a reply would never
        // clear the prompt.
        let store = Store::new();
        let mut feed = store.events.subscribe();
        let mut form = json!({ "id": "frm_1", "sessionID": "ses_1", "fields": [] });
        form["location"] = loc_plain();
        store.publish_located("form.created", json!({ "form": form }));
        let event = feed.try_recv().expect("the frame reaches the feed");
        assert_eq!(event["type"], json!("form.created"));
        assert_eq!(event["location"]["directory"], json!(default_directory()));
        assert_eq!(event["data"]["form"]["location"]["directory"], json!(default_directory()));
        assert!(event.get("durable").is_none(), "form events are not durable");

        // Everything else stays location-free on purpose: the client's catalog
        // branch is behind that gate too, and it must not start firing.
        store.publish("message.updated", json!({ "sessionID": "ses_1" }));
        assert!(feed.try_recv().expect("the second frame").get("location").is_none());
    }

    #[test]
    fn the_client_override_fills_in_only_what_the_file_leaves_unsaid() {
        // Injected keys are merged *over* `cli.json`, so a deliberate choice in
        // the file has to win — otherwise the fix would be as bad as the bug.
        let filled = client_config_override(Some("{}"), false).expect("an empty file gets both");
        let value: Value = serde_json::from_str(&filled).expect("valid JSON");
        assert_eq!(value["tabs"]["mode"], json!("off"));
        assert_eq!(value["session"]["image_preview"], json!(true));
        assert_eq!(value["prompt"]["image_preview"], json!(true));

        // An unreadable or JSONC file is no opinion at all: same two defaults.
        assert!(client_config_override(None, false).is_some());
        assert!(client_config_override(Some("{ // comment\n}"), false).is_some());

        // Every key can be spoken for, and then there is nothing to inject.
        let mine = r#"{"tabs":{"mode":"on"},"session":{"image_preview":false},"prompt":{"image_preview":false},
            "plugins":["-opencode.diffs","-opencode.plugins","-opencode.btw"],
            "keybinds":{"session.background":"none",
                        "terminal.toggle":"none","terminal.select":"none","terminal.close":"none"}}"#;
        assert_eq!(client_config_override(Some(mine), false), None);

        // …and one key being theirs does not silence the others.
        let partial = client_config_override(Some(r#"{"tabs":{"mode":"on"}}"#), false)
            .expect("the preview keys are still unsaid");
        let value: Value = serde_json::from_str(&partial).expect("valid JSON");
        assert!(value.get("tabs").is_none(), "an explicit mode is left alone");
        assert_eq!(value["session"]["image_preview"], json!(true));

        assert_eq!(client_config_override(Some("{}"), true), None, "the variable itself wins");
    }

    #[test]
    fn the_config_path_follows_the_clients_own_lookup() {
        let env = |pairs: Vec<(&'static str, &'static str)>| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| std::ffi::OsString::from(*value))
            }
        };
        let path = |path: Option<std::path::PathBuf>| path.map(|path| path.to_string_lossy().into_owned());

        // The variable names the directory itself; the fallbacks name its parent.
        assert_eq!(
            path(client_config_path(env(vec![("OPENCODE_CONFIG_DIR", "/cfg")]))),
            Some("/cfg/cli.json".to_string())
        );
        assert_eq!(
            path(client_config_path(env(vec![("XDG_CONFIG_HOME", "/xdg")]))),
            Some("/xdg/opencode/cli.json".to_string())
        );
        assert_eq!(
            path(client_config_path(env(vec![("HOME", "/home/u")]))),
            Some("/home/u/.config/opencode/cli.json".to_string())
        );
        assert_eq!(path(client_config_path(env(vec![]))), None);
        assert_eq!(
            path(client_config_path(env(vec![("OPENCODE_CONFIG_DIR", "/cfg"), ("HOME", "/home/u")]))),
            Some("/cfg/cli.json".to_string()),
            "the most specific one wins"
        );
    }

    #[test]
    fn the_plugin_list_keeps_the_files_own_entries_and_gains_the_disables() {
        // An array is replaced, not merged, so the file's plugin has to be
        // carried through by hand or the injection would be what breaks it.
        let kept = client_config_override(Some(r#"{"plugins":["./herdr-opencode"]}"#), false)
            .expect("the disables are missing");
        let value: Value = serde_json::from_str(&kept).expect("valid JSON");
        let plugins: Vec<&str> = value["plugins"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|entry| entry.as_str().expect("a string"))
            .collect();
        assert_eq!(plugins[0], "./herdr-opencode");
        for entry in ["-opencode.diffs", "-opencode.plugins", "-opencode.btw"] {
            assert!(plugins.contains(&entry), "{entry} is pinned");
        }
        assert!(
            !plugins.contains(&"-opencode.sidebar.mcp"),
            "the MCP card is live now: Ante announces its servers"
        );

        // A file that already says them is left alone: no duplicates, no key.
        let mine = r#"{"plugins":["-opencode.diffs","-opencode.plugins","-opencode.btw"]}"#;
        let filled = client_config_override(Some(mine), false).expect("the keybinds are still unsaid");
        let value: Value = serde_json::from_str(&filled).expect("valid JSON");
        assert!(value.get("plugins").is_none(), "nothing to add means nothing to inject");
    }

    #[test]
    fn the_dead_keybinds_are_switched_off_unless_the_file_binds_them() {
        let filled = client_config_override(Some("{}"), false).expect("both layers");
        let value: Value = serde_json::from_str(&filled).expect("valid JSON");
        assert_eq!(value["keybinds"]["terminal.toggle"], json!("none"));
        assert_eq!(value["keybinds"]["session.background"], json!("none"));

        // `/undo` and `/redo` reach real revert routes now, so neither layer may
        // keep their binds (or their commands) switched off.
        assert!(value["keybinds"].get("session.undo").is_none());
        assert!(value["keybinds"].get("session.redo").is_none());
        assert!(!DEAD_KEYBINDS.contains(&"session.undo"));
        assert!(!DEAD_KEYBINDS.contains(&"session.redo"));

        // A deliberate bind in the file wins, and the rest are still filled in.
        let filled = client_config_override(Some(r#"{"keybinds":{"terminal.toggle":"<leader>t"}}"#), false)
            .expect("the other keys are unsaid");
        let value: Value = serde_json::from_str(&filled).expect("valid JSON");
        assert!(value["keybinds"].get("terminal.toggle").is_none());
        assert_eq!(value["keybinds"]["terminal.select"], json!("none"));
    }

    #[test]
    fn the_commands_that_got_an_endpoint_are_no_longer_hidden() {
        // `/stats` was dark only because its plugin was switched off, `/export`
        // because its key was; `/rename` while `session.update` answered 200 with
        // nothing. All three are served now, so the layers that hid them must not
        // come back — this is the regression that would silently undo the work.
        assert!(!DISABLED_PLUGINS.contains(&"-opencode.stats"));
        assert!(!DEAD_KEYBINDS.contains(&"session.export"));
        assert!(!DEAD_KEYBINDS.contains(&"session.rename"));
    }

    #[test]
    fn the_stats_fold_counts_only_what_ante_wrote_down() {
        let row = |created: i64, prompts: u64, messages: u64| SessionRow {
            created,
            prompts,
            meta: json!({
                "provider": "example",
                "model": "example-model",
                "message_count": messages,
                "usage": { "input_tokens": 10, "output_tokens": 4,
                           "cache_read_tokens": 2, "cache_write_tokens": 1 },
            }),
        };
        let day = 86_400_000i64;
        let rows = vec![row(day * 10, 2, 3), row(day * 11, 1, 5), row(day * 20, 9, 9)];
        let stats = stats_from_rows(&rows, Some(day * 10), day * 12);
        assert_eq!(stats["sessions"], json!(2), "the third row is out of range");
        assert_eq!(stats["prompts"], json!(3));
        assert_eq!(stats["steps"], json!(8));
        assert_eq!(stats["tokens"]["input"], json!(20));
        assert_eq!(stats["tokens"]["cache"]["write"], json!(2));
        assert_eq!(stats["activeDays"], json!(2));
        assert_eq!(stats["streak"], json!(2), "two days in a row");
        assert_eq!(stats["range"]["from"], json!(day * 10));
        assert_eq!(stats["models"][0]["model"]["id"], json!("example-model"));
        assert_eq!(stats["models"][0]["steps"], json!(8));
        // Ante has no prices and no subagent tally, so those read as zero.
        assert_eq!(stats["cost"], json!(0));
        assert_eq!(stats["subagents"], json!(0));
        assert_eq!(stats["tools"], json!({ "mode": "none" }));

        // An empty range still answers the shape the client validates.
        let empty = stats_from_rows(&[], None, day);
        assert_eq!(empty["sessions"], json!(0));
        assert_eq!(empty["range"]["from"], json!(day), "no sessions, so now");
        assert_eq!(empty["activity"], json!([]));

        // Sessions written before Ante 0.3.8 spelled the cache-write key the old way.
        let legacy = vec![SessionRow {
            created: day * 12,
            prompts: 0,
            meta: json!({ "usage": { "cache_creation_tokens": 7 } }),
        }];
        let stats = stats_from_rows(&legacy, None, day * 13);
        assert_eq!(stats["tokens"]["cache"]["write"], json!(7));
    }

    #[test]
    fn an_announced_skill_becomes_the_shape_the_client_reads() {
        let skill = SkillMetadata {
            name: "no-such-skill-on-disk".into(),
            description: Some("一句话说明".into()),
            scope: ante_sdk::protocol::Scope::User,
            argument_hint: None,
        };
        let info = skill_info(&skill);
        assert_eq!(info["id"], json!("no-such-skill-on-disk"));
        assert_eq!(info["name"], json!("no-such-skill-on-disk"));
        assert_eq!(info["description"], json!("一句话说明"));
        assert_eq!(info["autoinvoke"], json!(true));
        assert_eq!(info["path"], json!(""), "no file on disk, so nothing to point at");

        // A skill with no description leaves the key out rather than sending null.
        let bare = SkillMetadata { description: None, ..skill };
        assert!(skill_info(&bare).get("description").is_none());
    }

    #[test]
    fn skill_frontmatter_is_split_from_the_body() {
        let text = "---\nname: writing-docs\ndescription: \"记下来\"\n---\n\n# 正文\n";
        let (head, body) = split_frontmatter(text);
        assert_eq!(frontmatter_field(&head, "name").as_deref(), Some("writing-docs"));
        assert_eq!(frontmatter_field(&head, "description").as_deref(), Some("记下来"));
        assert!(body.starts_with("# 正文"));

        // No frontmatter at all: the whole file is the body.
        let (head, body) = split_frontmatter("# 没有 frontmatter\n");
        assert!(head.is_empty());
        assert!(body.starts_with("# 没有"));
    }

    #[test]
    fn a_session_with_no_name_at_all_still_has_one() {
        // The title chain ends here: a rename that clears the title falls back to
        // the derived one, and a session with nothing to derive from gets this.
        assert_eq!(derived_title("no-such-session-dir"), "untitled");
        assert_eq!(title_override("no-such-session-dir"), None);
    }

    #[test]
    fn the_self_check_tolerates_the_version_the_backend_ships() {
        // Ante 0.2.8 ships `ante-sdk` 0.2.7 — its own version and the SDK's never
        // move in lockstep, so the check is on the release series. Comparing the
        // whole string would warn on every launch about a protocol that matches.
        assert!(same_series("0.2.8", "0.2.7"));
        assert!(same_series("0.2.7", "0.2.7"));
        // Two components are enough to name a series; more than the patch digit
        // being absent is not a mismatch.
        assert!(same_series("0.2", "0.2.7"));
        assert!(!same_series("0.3.0", "0.2.7"));
        // Unparsable reads as a mismatch: the warning is the safe answer.
        assert!(!same_series("unknown", "0.2.7"));
    }

    /// The `/variants` dialog lists whatever the model info advertises, so the
    /// advertised ladder decides what the user can pick.
    #[test]
    fn a_declared_effort_ladder_is_advertised_as_it_stands() {
        let ladder = model_ladder(&json!({ "id": "m", "supported_efforts": ["low", "high", "max"] }));
        assert_eq!(ladder, json!([{ "id": "low" }, { "id": "high" }, { "id": "max" }]).as_array().unwrap().clone());
    }

    /// An empty ladder is a model that takes no effort setting — advertising
    /// the full sweep would offer levels Ante cannot honour.
    #[test]
    fn a_model_that_takes_no_effort_advertises_nothing() {
        assert!(model_ladder(&json!({ "id": "m", "supported_efforts": [] })).is_empty());
    }

    /// No declaration means the provider's built-in profile supplies the
    /// ladder, which this shim cannot read; the full sweep is offered and Ante
    /// rounds down. Names outside the six levels are dropped.
    #[test]
    fn an_undeclared_ladder_falls_back_to_the_full_sweep() {
        let sweep = model_ladder(&json!({ "id": "m" }));
        assert_eq!(sweep.len(), EFFORT_LADDER.len());
        assert_eq!(sweep.first(), Some(&json!({ "id": "min" })));
        assert_eq!(sweep.last(), Some(&json!({ "id": "max" })));
        let filtered = model_ladder(&json!({ "supported_efforts": ["low", "bogus", "max"] }));
        assert_eq!(filtered, json!([{ "id": "low" }, { "id": "max" }]).as_array().unwrap().clone());
    }

    /// The client's `default` entry clears the override rather than naming a
    /// level, and anything outside the ladder is left to the catalog default.
    #[test]
    fn variant_names_map_onto_antes_effort_levels() {
        use ante_sdk::protocol::Effort;
        assert_eq!(effort_for_variant(Some("high")), Some(Effort::High));
        assert_eq!(effort_for_variant(Some("xhigh")), Some(Effort::XHigh));
        assert_eq!(effort_for_variant(Some("min")), Some(Effort::Min));
        for clearing in [None, Some("default"), Some(""), Some("  "), Some("bogus")] {
            assert_eq!(effort_for_variant(clearing), None, "{clearing:?} should clear");
        }
        // A payload only carries a variant the client could have picked.
        assert_eq!(variant_of(&json!({ "id": "m", "variant": "high" })), Some("high".to_string()));
        assert_eq!(variant_of(&json!({ "id": "m", "variant": "default" })), None);
        assert_eq!(variant_of(&json!({ "id": "m" })), None);
    }

    /// A pick has to outlive the process, so it is written into Ante's own
    /// `settings.json` — but only the keys that describe it. Anything else in
    /// that file belongs to the user and must come back untouched.
    #[test]
    fn a_pick_is_recorded_without_disturbing_the_rest_of_the_file() {
        let mut document = json!({
            "provider": "old-provider",
            "model": "old-model",
            "provider_model": { "old-provider": "old-model" },
            "model_effort": { "old-model": "low", "keep-me": "high" },
            "theme": "nord",
            "permissions": { "allow": ["Bash(ls)"] },
        });
        record_choice(&mut document, "new-provider", "new-model", EffortChoice::Set("max"));
        assert_eq!(document["provider"], json!("new-provider"));
        assert_eq!(document["model"], json!("new-model"));
        // The previous provider's model is remembered, not replaced: the picker
        // puts you back where you left off when you hop between providers.
        assert_eq!(document["provider_model"]["old-provider"], json!("old-model"));
        assert_eq!(document["provider_model"]["new-provider"], json!("new-model"));
        assert_eq!(document["model_effort"]["new-model"], json!("max"));
        assert_eq!(document["model_effort"]["old-model"], json!("low"));
        assert_eq!(document["model_effort"]["keep-me"], json!("high"));
        assert_eq!(document["theme"], json!("nord"));
        assert_eq!(document["permissions"]["allow"], json!(["Bash(ls)"]));
    }

    /// `Default` clears the level rather than naming one, and a document with no
    /// effort map at all must still take the write.
    #[test]
    fn recording_a_cleared_level_drops_the_override() {
        let mut document = json!({ "model_effort": { "m": "max", "other": "low" } });
        record_choice(&mut document, "p", "m", EffortChoice::Clear);
        assert!(document["model_effort"].get("m").is_none());
        assert_eq!(document["model_effort"]["other"], json!("low"));
        let mut fresh = json!({});
        record_choice(&mut fresh, "p", "m", EffortChoice::Set("high"));
        assert_eq!(fresh["model_effort"]["m"], json!("high"));
        assert_eq!(fresh["provider_model"]["p"], json!("m"));
    }

    /// The client creates a session at startup without naming a level, and that
    /// must not be read as the user clearing theirs — it would wipe the saved
    /// level every launch, which is the bug this whole path exists to fix.
    #[test]
    fn a_create_without_a_level_keeps_the_stored_override() {
        let mut document = json!({ "model_effort": { "m": "max" } });
        record_choice(&mut document, "p", "m", EffortChoice::Keep);
        assert_eq!(document["model_effort"]["m"], json!("max"));
        assert_eq!(document["provider_model"]["p"], json!("m"));
    }

    /// A session's level lives only in its event log, so it is read back from
    /// the last `SessionUpdated`. Missing, empty, and truncated-but-unparsable
    /// logs all mean "nothing recorded", never a panic.
    #[test]
    fn the_recorded_effort_is_the_last_one_ante_reported() {
        let home = std::env::temp_dir().join(format!("antex-effort-{}", std::process::id()));
        let dir = home.join("sessions").join("ses_test");
        std::fs::create_dir_all(&dir).unwrap();
        let line = |effort: &str| {
            format!(
                r#"{{"timestamp":"t","id":"e","event":{{"SessionUpdated":{{"model":{{"id":"m","effort":"{effort}"}}}}}}}}"#
            )
        };
        let log = dir.join("events.jsonl");
        std::fs::write(&log, format!("{}\n{}\n", line("high"), line("max"))).unwrap();
        assert_eq!(recorded_effort_at(&log), Some("max".to_string()));
        // A long line before the last report must not force a parse of every
        // line in the file; the byte search goes straight to the event name.
        let filler = "x".repeat(200_000);
        std::fs::write(
            &log,
            format!(
                "{{\"event\":{{\"UserInput\":\"{filler}\"}}}}\n{}\n{}\n",
                line("high"),
                line("max")
            ),
        )
        .unwrap();
        assert_eq!(recorded_effort_at(&log), Some("max".to_string()));
        // A later line that only mentions the event name must not hide the real
        // report before it.
        std::fs::write(
            &log,
            format!(
                "{}\n{{\"event\":{{\"UserInput\":\"mentions SessionUpdated\"}}}}\n",
                line("high")
            ),
        )
        .unwrap();
        assert_eq!(recorded_effort_at(&log), Some("high".to_string()));
        // A log with no `SessionUpdated` at all, and one that does not exist,
        // both answer "unknown" rather than inventing a level.
        std::fs::write(&log, "{\"event\":{\"TurnStart\":{}}}\n").unwrap();
        assert_eq!(recorded_effort_at(&log), None);
        assert_eq!(recorded_effort_at(&dir.join("missing.jsonl")), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A session's own log wins, because it records what Ante *resolved* to. With
    /// no log, the level saved for the model answers instead — that is what a
    /// turn will run at, and reporting `default` there makes the client re-commit
    /// "no level" and wipe the saved one.
    #[test]
    fn the_shown_variant_prefers_the_log_then_the_saved_level() {
        let saved = json!("max");
        assert_eq!(pick_variant(Some("high".into()), Some(saved.clone())), "high");
        assert_eq!(pick_variant(None, Some(saved.clone())), "max");
        assert_eq!(pick_variant(None, None), "default");
        // A non-string in the file is not a level; it must not leak through.
        assert_eq!(pick_variant(None, Some(json!(3))), "default");
    }

    /// Picking `Default` sends a keyless payload, the same shape as a plain
    /// model switch, so the stored effort has to be cleared rather than kept —
    /// otherwise an old level stays in force after the user cleared it.
    #[test]
    fn clearing_the_variant_clears_the_stored_effort() {
        let store = Store::new();
        let switch = |model: Value| {
            if let Ok(mut slot) = store.ante.effort.lock() {
                *slot = variant_of(&model);
            }
        };
        switch(json!({ "id": "m", "variant": "high" }));
        assert_eq!(store.current_variant(), "high");
        switch(json!({ "id": "m" }));
        assert_eq!(store.current_variant(), "default");
    }

    /// opencode re-commits its model on every submit, so the same request arrives
    /// over and over. Each of those used to be announced as a switch, which is
    /// what made the effort level look like it was changing itself mid-sentence:
    /// the transcript grew a `Switched variant to …` row per prompt.
    #[test]
    fn a_repeated_model_commit_is_recognized_as_no_change() {
        let store = Store::new();
        store.remember_model("ses_1", "p", "m", "high", "high");

        let same = store.recorded_model("ses_1").expect("the session was recorded");
        assert_eq!((same.provider.as_str(), same.model.as_str(), same.wanted.as_str()), ("p", "m", "high"));

        // A different level is a real switch, and must not be swallowed.
        store.remember_model("ses_1", "p", "m", "max", "max");
        assert_eq!(store.recorded_model("ses_1").map(|record| record.wanted), Some("max".to_string()));

        // The record is per session: one session's model says nothing about another.
        assert!(store.recorded_model("ses_other").is_none());
    }

    /// Clearing the level is a state of its own, not an absence of information:
    /// `default` has to compare equal to a `default` the client re-sends, or the
    /// guard would fire a switch on every prompt.
    #[test]
    fn the_default_level_is_its_own_recorded_state() {
        let store = Store::new();
        store.remember_model("ses_1", "p", "m", "default", "medium");
        let record = store.recorded_model("ses_1").expect("recorded");
        // The guard compares the request, which is still `default` …
        assert_eq!(record.wanted, "default");
        // … while the display shows what Ante settled on.
        assert_eq!(record.resolved, "medium");
    }

    /// A provider that cannot honour a level rounds it down, and Ante reports the
    /// rounded value back. The client keeps re-sending what it asked for, so only
    /// the request can decide whether this is a new switch. Comparing the resolved
    /// level instead made every prompt re-announce the same switch — the exact
    /// symptom this guards against.
    #[test]
    fn a_rounded_down_level_does_not_reannounce_itself() {
        let store = Store::new();
        store.remember_model("ses_1", "p", "m", "max", "max");
        store.resolve_effort("ses_1", "p", "m", "xhigh");

        let record = store.recorded_model("ses_1").expect("recorded");
        assert_eq!(record.wanted, "max", "the request is what repeat submissions match");
        assert_eq!(record.resolved, "xhigh", "what runs is what gets displayed");
    }

    /// A session this process never switched still knows what it runs when it was
    /// created here — the guard reads that copy rather than the process-wide slot,
    /// which may name a different session entirely.
    #[test]
    fn a_created_session_supplies_its_own_model_before_any_switch() {
        let store = Store::new();
        if let Ok(mut sessions) = store.sessions.lock() {
            sessions.push(json!({
                "id": "ses_1",
                "model": { "id": "m", "providerID": "p", "variant": "high" },
            }));
        }
        // The process-wide slot belongs to some other session and must be ignored.
        if let Ok(mut slot) = store.ante.model.lock() {
            *slot = Some(("other".to_string(), "other-model".to_string()));
        }
        assert_eq!(
            store.recorded_model("ses_1"),
            Some(RunningModel {
                provider: "p".to_string(),
                model: "m".to_string(),
                wanted: "high".to_string(),
                resolved: "high".to_string(),
            })
        );
    }

    /// A server Ante reported without tools is the only failure signal the wire
    /// carries, and the dialog draws `failed` differently from `connected`.
    #[test]
    fn an_mcp_server_with_no_tools_reads_as_failed() {
        let connected = mcp_server_info(&McpServerInfo {
            name: "probe".to_string(),
            command: "npx".to_string(),
            args: vec!["-y".to_string()],
            url: None,
            tools: vec![ante_sdk::protocol::McpToolInfo {
                name: "echo".to_string(),
                qualified_name: "mcp__probe__echo".to_string(),
                description: "Echoes back the input string".to_string(),
                parameters: Vec::new(),
            }],
        });
        assert_eq!(connected["name"], json!("probe"));
        assert_eq!(connected["status"]["status"], json!("connected"));

        let failed = mcp_server_info(&McpServerInfo {
            name: "broken".to_string(),
            command: "/nonexistent/mcp-bin".to_string(),
            args: Vec::new(),
            url: None,
            tools: Vec::new(),
        });
        assert_eq!(failed["status"]["status"], json!("failed"));
        assert!(failed["status"]["error"].as_str().is_some_and(|text| !text.is_empty()));
    }

    /// Ante's later announcement is the whole set, so a session whose warm-up
    /// came back empty must not keep showing the previous session's servers.
    #[test]
    fn the_mcp_list_is_replaced_not_merged() {
        let store = Store::new();
        store.ante.remember_mcp(&[McpServerInfo {
            name: "first".to_string(),
            command: "a".to_string(),
            args: Vec::new(),
            url: None,
            tools: Vec::new(),
        }]);
        assert_eq!(store.ante.announced_mcp().len(), 1);
        store.ante.remember_mcp(&[]);
        assert!(store.ante.announced_mcp().is_empty());
    }

    /// The client names an undo boundary with a message id; Ante wants the id of
    /// the turn that prompt started. Both are joined through the op the prompt
    /// was sent as, which is what `TurnStart` reports back.
    #[test]
    fn an_undo_boundary_translates_from_a_message_to_its_turn() {
        let store = Store::new();
        store.ante.note_turning("op_first", "msg_first");
        let claimed = store.ante.take_pending_turn("op_first").expect("the op is claimed");
        store.ante.remember_turn("ses_a", "op_first", &claimed);
        assert_eq!(store.ante.turn_of("ses_a", "msg_first").as_deref(), Some("op_first"));
        // Claiming is once only: a second TurnStart for the same op gets nothing.
        assert!(store.ante.take_pending_turn("op_first").is_none());
        // A message this process never sent has no turn, which is the refusal.
        assert!(store.ante.turn_of("ses_a", "msg_other").is_none());
        assert!(store.ante.turn_of("ses_elsewhere", "msg_first").is_none());
    }

    /// `SessionStart` re-keys the turn list under Ante's archive id while the
    /// pump keeps addressing the session by the client id. The undo boundary
    /// lookup has to follow both names, or a successful rewind publishes no
    /// `session.revert.committed` and the client keeps the old rows on screen.
    #[test]
    fn an_undo_boundary_is_found_after_the_archive_rename() {
        let dir = std::env::temp_dir().join(format!("antex-undo-archive-{}", std::process::id()));
        let archive = "ses_archive_undo";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let store = Store::new();
        store
            .ante
            .archives
            .lock()
            .unwrap()
            .insert("ses_client_undo".to_string(), archive.to_string());
        store.ante.turns.lock().unwrap().insert(
            archive.to_string(),
            vec![("op_a".to_string(), "msg_a".to_string())],
        );
        assert_eq!(
            store.ante.message_of_turn("ses_client_undo", "op_a").as_deref(),
            Some("msg_a")
        );
        assert_eq!(store.ante.message_of_turn(archive, "op_a").as_deref(), Some("msg_a"));
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

    }

    /// Session ids are a single path component; the transcript routes must not
    /// let a percent-decoded `../` reach the filesystem.
    #[test]
    fn a_session_id_is_one_path_component() {
        assert!(safe_id("ses_abc-123"));
        assert!(!safe_id(""));
        assert!(!safe_id("../etc"));
        assert!(!safe_id("..%2F.."));
        assert!(!safe_id("a/b"));
    }

    /// A rewind on a session the client named must still publish its boundary
    /// after `SessionStart` re-keyed the turn list under the archive id.
    #[test]
    fn a_rewind_on_a_client_named_session_publishes_its_boundary() {
        let dir = std::env::temp_dir().join(format!("antex-rewind-client-{}", std::process::id()));
        let archive = "ses_archive_rewind";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let seen = runtime.block_on(async {
            let store = Store::new();
            store
                .ante
                .archives
                .lock()
                .unwrap()
                .insert("ses_client_rewind".to_string(), archive.to_string());
            *store.ante.active.lock().unwrap() = Some("ses_client_rewind".to_string());
            let mut feed = store.events.subscribe();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let turn = ante_sdk::protocol::Id::new("op_a");
            store.ante.turns.lock().unwrap().insert(
                archive.to_string(),
                vec![(turn.to_string(), "msg_a".to_string())],
            );
            tx.send(ante_sdk::protocol::event_msg(
                Evt::SessionRewound { to: turn },
                None,
            ))
            .expect("queue rewind");
            drop(tx);
            pump_events(&store, rx).await;
            let mut seen = Vec::new();
            while let Ok(event) = feed.try_recv() {
                seen.push(event);
            }
            seen
        });
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }


        let committed = seen
            .iter()
            .find(|event| event["type"] == json!("session.revert.committed"))
            .expect("the client must learn the rewind boundary");
        assert_eq!(committed["data"]["to"], json!("msg_a"));
    }

    /// A rewind truncates Ante's own log, so the prompts past the boundary are
    /// gone — they must stop being offered as undo targets as well.
    #[test]
    fn a_rewind_forgets_the_turns_from_its_boundary_on() {
        let store = Store::new();
        for (turn, message) in [("op_a", "msg_a"), ("op_b", "msg_b"), ("op_c", "msg_c")] {
            store.ante.remember_turn("ses_a", turn, message);
        }
        store.ante.forget_turns_from("ses_a", "op_b");
        assert_eq!(store.ante.turn_of("ses_a", "msg_a").as_deref(), Some("op_a"));
        assert!(store.ante.turn_of("ses_a", "msg_b").is_none());
        assert!(store.ante.turn_of("ses_a", "msg_c").is_none());
    }

    /// Staging and clearing are the two halves of `/undo` then `/redo`.
    #[test]
    fn a_staged_revert_survives_until_it_is_cleared() {
        let store = Store::new();
        store.ante.stage_revert("ses_a", "msg_a", "op_a");
        assert_eq!(
            store.ante.staged_revert("ses_a"),
            Some(("msg_a".to_string(), "op_a".to_string()))
        );
        assert_eq!(
            store.ante.clear_revert("ses_a"),
            Some(("msg_a".to_string(), "op_a".to_string()))
        );
        assert!(store.ante.staged_revert("ses_a").is_none());
    }

    /// Ante 0.5 hands back stdout and stderr already merged in write order, so
    /// the cell draws exactly what the event carried.
    #[test]
    fn a_shell_result_passes_the_merged_output_through() {
        let payload = shell_ended("ses_a", "sh_1", "false", "out\nerr\n", Some(1));
        assert_eq!(payload["output"]["output"], json!("out\nerr\n"));
        assert_eq!(payload["shell"]["command"], json!("false"));
        assert_eq!(payload["shell"]["exit"], json!(1));
        // A complete answer: the cursor is already at the end, which is what
        // tells the client it has caught up.
        assert_eq!(payload["output"]["cursor"], payload["output"]["size"]);
        assert_eq!(payload["sessionID"], json!("ses_a"));
    }

    /// An empty result still has to be a well-formed page.
    #[test]
    fn a_shell_result_leaves_empty_output_alone() {
        let payload = shell_ended("ses_a", "sh_1", "true", "only\n", Some(0));
        assert_eq!(payload["output"]["output"], json!("only\n"));

        let empty = shell_ended("ses_a", "sh_2", "true", "", Some(0));
        assert_eq!(empty["output"]["output"], json!(""));
        assert_eq!(empty["output"]["size"], json!(0));
        assert_eq!(empty["output"]["cursor"], json!(0));
    }

    /// A `!command` sent after a session switch runs while the resume guard can
    /// still be armed; its output is the answer that request is waiting on, not
    /// history. Anything else that looks like a shell result is a replay.
    #[test]
    fn only_an_awaited_shell_result_survives_the_replay_guard() {
        let store = Store::new();
        store.ante.expect_turn(ReplayArm {
            kind: ReplayKind::Turn,
            turn: "op_expected".to_string(),
            session: "ses_a".to_string(),
            inbox: "msg_a".to_string(),
            armed: std::time::Instant::now(),
        });
        // Without a matching wait entry there is no request to answer: this is a
        // replayed row and must be dropped.
        let replay = store.ante.dropping(
            &Evt::ShellOutput { command: "ls".into(), output: "x".into(), exit_code: Some(0) },
            Some("op_old"),
        );
        assert!(matches!(replay, Replay::Replay));

        // The awaited op id gets through.
        store.ante.shell_waits.lock().unwrap().insert("op_new".to_string(), json!({}));
        let fresh = store.ante.dropping(
            &Evt::ShellOutput { command: "ls".into(), output: "x".into(), exit_code: Some(0) },
            Some("op_new"),
        );
        assert!(matches!(fresh, Replay::Pass));
    }

    /// A prompt accepted just before a resume is put back on the live stream
    /// when the guard lifts: the client's stream was reconnecting when the
    /// prompt went out, and the replayed echo is dropped as history. Without
    /// this the transcript starts at the answer.
    #[test]
    fn a_resumed_prompt_is_put_back_on_the_live_stream() {
        let store = Store::new();
        let mut feed = store.events.subscribe();
        store.pending.lock().unwrap().insert(
            "ses_a".to_string(),
            vec![json!({
                "id": "msg_a",
                "sessionID": "ses_a",
                "time": { "created": 1 },
                "type": "user",
                "payload": {
                    "text": "hello",
                    "staged_text": "hello",
                    "files": [],
                    "agents": [],
                    "skills": [],
                },
                "delivery": "steer",
            })],
        );

        assert!(store.republish_handed("ses_a", "msg_a"));

        let mut seen = Vec::new();
        while let Ok(event) = feed.try_recv() {
            seen.push(event);
        }
        let message = seen
            .iter()
            .find(|event| event["type"] == json!("message.updated"))
            .expect("the user's own row must come back");
        assert_eq!(message["data"]["info"]["id"], json!("msg_a"));
        assert_eq!(message["data"]["info"]["text"], json!("hello"));
        assert!(
            seen.iter()
                .any(|event| event["type"] == json!("session.inbox.enqueued")),
            "the inbox entry tells the client where the row belongs"
        );
        assert!(
            store.queued("ses_a").is_empty(),
            "a prompt Ante has accepted must not stay queued for a restart to replay"
        );
        // Nothing held means the client already has the row.
        assert!(!store.republish_handed("ses_a", "msg_other"));
    }

    /// A prompt whose op never reached Ante must become queued again, with the
    /// event that tells the client the delivery label changed. Otherwise it is
    /// stuck as `steer`: not delivered, not retried, and not cancelable.
    #[test]
    fn a_failed_send_puts_the_prompt_back_in_the_queue() {
        let store = Store::new();
        let mut feed = store.events.subscribe();
        store.pending.lock().unwrap().insert(
            "ses_a".to_string(),
            vec![json!({
                "id": "msg_a",
                "sessionID": "ses_a",
                "time": { "created": 1 },
                "type": "user",
                "payload": { "text": "hello" },
                "delivery": "steer",
            })],
        );

        store.requeue_failed_prompt("ses_a", "msg_a", "pipe closed");

        assert_eq!(store.queued("ses_a")[0]["delivery"], json!("queue"));
        let mut seen = Vec::new();
        while let Ok(event) = feed.try_recv() {
            seen.push(event);
        }
        let changed = seen
            .iter()
            .find(|event| event["type"] == json!("session.inbox.delivery.changed"))
            .expect("the client must learn that the prompt is queued again");
        assert_eq!(changed["data"]["delivery"], json!("queue"));
    }

    /// A shell switch arms a shell guard, not a turn guard: its own output lifts
    /// it, and the next real turn must not be classified as replay.
    #[test]
    fn a_shell_resume_guard_lifts_when_its_output_arrives() {
        let store = Store::new();
        store.ante.expect_turn(ReplayArm {
            kind: ReplayKind::Shell,
            turn: "op_shell".to_string(),
            session: "ses_a".to_string(),
            inbox: "sh_1".to_string(),
            armed: std::time::Instant::now(),
        });
        // History replayed by the resume is still dropped.
        let old_turn = store.ante.dropping(
            &Evt::TurnStart { turn_id: ante_sdk::protocol::Id::new("op_old") },
            None,
        );
        assert!(matches!(old_turn, Replay::Replay));

        // Our shell's answer lifts the guard and passes through.
        let output = store.ante.dropping(
            &Evt::ShellOutput {
                command: "ls".into(),
                output: "x".into(),
                exit_code: Some(0),
            },
            Some("op_shell"),
        );
        assert!(matches!(output, Replay::Pass));

        // The guard is gone: the next turn is ordinary traffic.
        let next = store.ante.dropping(
            &Evt::TurnStart { turn_id: ante_sdk::protocol::Id::new("op_next") },
            None,
        );
        assert!(matches!(next, Replay::Pass));
    }

    /// A `!command` Ante ran belongs to no model call, so it must survive the
    /// transcript read as its own row — reopening a session that ran one used to
    /// come back without it.
    #[test]
    fn a_shell_row_reads_back_with_its_output() {
        let dir = std::env::temp_dir().join(format!("antex-shell-replay-{}", std::process::id()));
        let archive = "ses_shell_replay";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");
        let log = dir.join("sessions").join(archive).join("events.jsonl");
        let line = json!({
            "timestamp": "2026-10-22T00:00:00Z",
            "id": "evt_shell",
            "event": { "ShellOutput": { "command": "echo hi", "output": "hi\n", "exit_code": 0 } },
        });
        std::fs::write(&log, format!("{line}\n")).expect("write log");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; the suite runs on
        // one thread per test and nothing else reads ANTE_HOME concurrently here.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let rows = replay_session(archive, &[]);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(rows.len(), 1, "one shell row");
        assert_eq!(rows[0]["type"], json!("shell"));
        assert_eq!(rows[0]["command"], json!("echo hi"));
        assert_eq!(rows[0]["output"]["output"], json!("hi\n"));
        assert!(rows[0]["shellID"].as_str().is_some_and(|id| id.starts_with("sh_")));

    }

    /// Logs written before Ante 0.5 keep a shell's stdout and stderr in two
    /// fields; reopening an old session must still show what the command said.
    #[test]
    fn an_old_shell_row_folds_stdout_and_stderr_into_output() {
        let dir = std::env::temp_dir().join(format!("antex-shell-replay-old-{}", std::process::id()));
        let archive = "ses_shell_replay_old";
        std::fs::create_dir_all(dir.join("sessions").join(archive)).expect("temp session dir");
        let log = dir.join("sessions").join(archive).join("events.jsonl");
        let line = json!({
            "timestamp": "2026-10-22T00:00:00Z",
            "id": "evt_shell_old",
            "event": { "ShellOutput": { "command": "echo hi", "stdout": "hi\n", "stderr": "", "exit_code": 0 } },
        });
        std::fs::write(&log, format!("{line}\n")).expect("write log");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; the suite runs on
        // one thread per test and nothing else reads ANTE_HOME concurrently here.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let rows = replay_session(archive, &[]);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(rows.len(), 1, "one shell row");
        assert_eq!(rows[0]["type"], json!("shell"));
        assert_eq!(rows[0]["output"]["output"], json!("hi\n"));
    }

    /// A cancelled turn can end with only a `Thinking` block. The transcript
    /// read must mark that row as interrupted instead of letting a half-sentence
    /// look like a complete assistant answer.
    #[test]
    fn a_short_prompt_does_not_claim_a_longer_one() {
        // "提交" is a prefix of "提交和推送", and the ledger's order is a hash
        // map's. The prefix rule is for a staged text Ante expanded with loaded
        // mentions; without the exact pass first, the short prompt claims the
        // longer row's id and the longer row falls back to a log id.
        let dir = std::env::temp_dir().join(format!("antex-prefix-replay-{}", std::process::id()));
        let archive = "ses_prefix_replay";
        let sessions = dir.join("sessions").join(archive);
        std::fs::create_dir_all(&sessions).expect("temp session dir");
        let events = [
            json!({"timestamp":"2026-12-10T12:20:00Z","id":"evt_1","parent":"op_long","event":{"UserInput":"提交和推送"}}),
            json!({"timestamp":"2026-12-10T12:21:00Z","id":"evt_2","parent":"op_short","event":{"UserInput":"提交"}}),
        ];
        let body: String = events.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(sessions.join("events.jsonl"), body).expect("write log");

        let _guard = ANTE_HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: this test owns the variable for its duration; see the lock note.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let handed = vec![
            ("提交".to_string(), "msg_short".to_string()),
            ("提交和推送".to_string(), "msg_long".to_string()),
        ];
        let rows = replay_session(archive, &handed);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        let ids: Vec<String> = rows
            .iter()
            .filter(|row| row["type"] == json!("user"))
            .map(|row| row["id"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(ids, vec!["msg_long".to_string(), "msg_short".to_string()]);


    }

    #[test]
    fn an_interrupted_turn_reads_back_with_an_error() {
        let dir = std::env::temp_dir().join(format!("antex-interrupted-replay-{}", std::process::id()));
        let archive = "ses_interrupted_replay";
        let sessions = dir.join("sessions").join(archive);
        std::fs::create_dir_all(&sessions).expect("temp session dir");
        let log = sessions.join("events.jsonl");
        let turn = "op_01M9381WYCKCY29F4HG2TD8F31";
        let events = [
            json!({"timestamp":"2026-12-05T13:59:45Z","id":"evt_1","parent":turn,"event":{"UserInput":"我这边看不全内容"}}),
            json!({"timestamp":"2026-12-05T13:59:45Z","id":"evt_2","parent":turn,"event":{"TurnStart":{"turn_id":turn}}}),
            json!({"timestamp":"2026-12-05T13:59:51Z","id":"evt_3","parent":turn,"event":{"Thinking":"If the cursor is wrong,"}}),
            json!({"timestamp":"2026-12-05T13:59:51Z","id":"evt_4","parent":turn,"event":{"TurnEnd":{"turn_id":turn,"status":{"Interrupted":{"reason":"turn cancelled"}},"steps":1}}}),
        ];
        let body = events.iter().map(|event| format!("{event}\n")).collect::<String>();
        std::fs::write(&log, body).expect("write log");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: the lock above serialises the tests that change this variable.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let rows = replay_session(archive, &[]);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(rows.len(), 2, "one prompt and one interrupted assistant row");
        let assistant = &rows[1];
        assert_eq!(assistant["type"], json!("assistant"));
        assert_eq!(assistant["finish"], json!("error"));
        assert_eq!(assistant["error"]["type"], json!("aborted"));
        assert_eq!(assistant["error"]["message"], json!("Step interrupted"));
        assert_eq!(assistant["content"][0]["type"], json!("reasoning"));
        assert_eq!(assistant["content"][0]["text"], json!("If the cursor is wrong,"));

    }

    /// Ante 0.3.5 appends `SessionRewound` instead of rewriting the log; the
    /// replay must drop the turn it names or reopening a session shows the prompt
    /// and answer the user already undid.
    #[test]
    fn a_rewind_record_drops_the_turn_it_names() {
        let dir = std::env::temp_dir().join(format!("antex-rewind-replay-{}", std::process::id()));
        let archive = "ses_rewind_replay";
        let sessions = dir.join("sessions").join(archive);
        std::fs::create_dir_all(&sessions).expect("temp session dir");
        let log = sessions.join("events.jsonl");
        let events = [
            json!({"timestamp":"2026-11-14T00:00:00Z","id":"evt_1","parent":"op_01M7CG9JY9B231801RPGFAN1CA","event":{"UserInput":"first"}}),
            json!({"timestamp":"2026-11-14T00:00:01Z","id":"evt_2","parent":"op_01M7CG9JY9B231801RPGFAN1CA","event":{"TurnStart":{"turn_id":"op_01M7CG9JY9B231801RPGFAN1CA"}}}),
            json!({"timestamp":"2026-11-14T00:00:02Z","id":"evt_3","parent":"op_01M7CG9JY9B231801RPGFAN1CA","event":{"AgentMessage":"one"}}),
            json!({"timestamp":"2026-11-14T00:00:03Z","id":"evt_4","parent":"op_01M7CG9JY9B231801RPGFAN1CA","event":{"TurnEnd":{"turn_id":"op_01M7CG9JY9B231801RPGFAN1CA","status":"Completed","steps":1}}}),
            json!({"timestamp":"2026-11-14T00:00:04Z","id":"evt_5","parent":"op_01M7CG9JY9B231801RPGFAN1CB","event":{"UserInput":"second"}}),
            json!({"timestamp":"2026-11-14T00:00:05Z","id":"evt_6","parent":"op_01M7CG9JY9B231801RPGFAN1CB","event":{"TurnStart":{"turn_id":"op_01M7CG9JY9B231801RPGFAN1CB"}}}),
            json!({"timestamp":"2026-11-14T00:00:06Z","id":"evt_7","parent":"op_01M7CG9JY9B231801RPGFAN1CB","event":{"AgentMessage":"two"}}),
            json!({"timestamp":"2026-11-14T00:00:07Z","id":"evt_8","parent":"op_01M7CG9JY9B231801RPGFAN1CB","event":{"TurnEnd":{"turn_id":"op_01M7CG9JY9B231801RPGFAN1CB","status":"Completed","steps":1}}}),
            json!({"timestamp":"2026-11-14T00:00:08Z","id":"evt_9","parent":"op_01M7CG9JY9B231801RPGFAN1CC","event":{"SessionRewound":{"to":"op_01M7CG9JY9B231801RPGFAN1CB"}}}),
        ];
        let body = events.iter().map(|event| format!("{event}\n")).collect::<String>();
        std::fs::write(&log, body).expect("write log");

        let _guard = ANTE_HOME_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("ANTE_HOME");
        // SAFETY: the lock above serialises the tests that change this variable.
        unsafe { std::env::set_var("ANTE_HOME", &dir) };
        let rows = replay_session(archive, &[]);
        let title = log_title(archive);
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTE_HOME", value) },
            None => unsafe { std::env::remove_var("ANTE_HOME") },
        }

        assert_eq!(rows.len(), 2, "the rewound turn and everything after it are gone");
        assert_eq!(rows[0]["text"], json!("first"));
        assert_eq!(rows[1]["content"][0]["text"], json!("one"));
        assert_eq!(title.as_deref(), Some("first"));

    }

    /// Omarchy's own hook only signals `opencode`; ours has to reach the client
    /// we actually launch. A second launch must not rewrite the hook every time.
    #[cfg(unix)]
    #[test]
    fn the_omarchy_hook_signals_our_client_and_is_left_alone_afterwards() {
        use std::os::unix::fs::PermissionsExt;

        let home = std::env::temp_dir().join(format!("antex-omarchy-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".local/share/omarchy")).unwrap();

        assert!(install_omarchy_theme_hook(&home).unwrap());
        let path = home.join(".config/omarchy/hooks/theme-set.d/90-antex-tui");
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("pkill -SIGUSR2 -x antex-tui"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!install_omarchy_theme_hook(&home).unwrap());

        let _ = std::fs::remove_dir_all(&home);
    }

    /// A non-Omarchy machine must not get an Omarchy config tree just by
    /// launching antex.
    #[test]
    fn the_omarchy_hook_is_not_installed_elsewhere() {
        let home = std::env::temp_dir().join(format!("antex-no-omarchy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();

        assert!(!install_omarchy_theme_hook(&home).unwrap());
        assert!(!home.join(".config/omarchy/hooks/theme-set.d/90-antex-tui").exists());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn every_held_question_reaches_the_global_form_list() {
        // The Android request dock reads `/api/form` (all sessions) rather than
        // the TUI's per-session route. Both forms must be listed, in stable order.
        let store = Store::new();
        store.hold_form(json!({ "id": "frm_b", "sessionID": "ses_2" }));
        store.hold_form(json!({ "id": "frm_a", "sessionID": "ses_1" }));
        let forms = store.all_forms();
        assert_eq!(forms.len(), 2);
        assert_eq!(forms[0]["id"], json!("frm_a"));
        assert_eq!(forms[1]["id"], json!("frm_b"));
        assert_eq!(store.held_forms("ses_1").len(), 1, "the per-session read still works");
    }

    #[test]
    fn a_held_form_reports_pending_and_a_missing_one_is_404() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let store = Store::new();
        store.hold_form(json!({
            "id": "frm_1",
            "sessionID": "ses_1",
            "title": "Lunch?",
            "fields": [],
        }));
        let pending = runtime
            .block_on(session_form_get(
                State(store.clone()),
                Path(("ses_1".to_string(), "frm_1".to_string())),
            ))
            .expect("held form");
        assert_eq!(pending.0["data"]["state"]["status"], json!("pending"));
        let missing = runtime.block_on(session_form_get(
            State(store),
            Path(("ses_1".to_string(), "frm_gone".to_string())),
        ));
        assert!(missing.is_err());
    }

    #[test]
    fn pairing_codes_are_single_use_and_expire() {
        let state = PairingState {
            enabled: true,
            token: Mutex::new(Some(PairingToken {
                token: "token-1".to_string(),
                expires_at: now_ms() as u64 + 30 * 24 * 60 * 60 * 1000,
            })),
            codes: Mutex::new(HashMap::new()),
        };
        let code = state.issue_code().expect("a code");
        assert_eq!(state.redeem(&code).as_deref(), Some("token-1"));
        assert_eq!(state.redeem(&code), None, "a code is spent on first use");

        state.codes.lock().unwrap().insert(
            "expired".to_string(),
            PairingCode {
                token: "token-1".to_string(),
                expires_at: now_ms() as u64 - 1,
            },
        );
        assert_eq!(state.redeem("expired"), None);
        assert!(state.accepts("token-1"));
        assert!(!state.accepts("token-2"));
    }

    #[test]
    fn authorization_headers_accept_basic_and_bearer() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer secret".parse().unwrap(),
        );
        assert_eq!(header_token(&headers).as_deref(), Some("secret"));

        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode("opencode:pair-token");
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Basic {encoded}").parse().unwrap(),
        );
        assert_eq!(header_token(&headers).as_deref(), Some("pair-token"));
    }

    #[test]
    fn uploads_stay_inside_the_advertised_tmp_uploads_directory() {
        let root = std::env::temp_dir().join("uploads");
        assert!(upload_path_allowed(&root.join("abc/file.txt")));
        assert!(!upload_path_allowed(&root.join("../escape.txt")));
        assert!(!upload_path_allowed(std::path::Path::new("/etc/passwd")));
    }

    #[cfg(unix)]
    #[test]
    fn uploads_refuse_a_symlink_escape() {
        let root = std::env::temp_dir().join("uploads");
        let inside = root.join(format!("antex-test-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("antex-upload-outside-{}", std::process::id()));
        std::fs::create_dir_all(&inside).expect("inside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, inside.join("link")).expect("symlink");

        let target = inside.join("link").join("file.txt");
        assert!(upload_path_allowed(&target), "the lexical check still passes");
        assert!(
            create_upload_parent(target.parent().unwrap(), &root).is_err(),
            "the filesystem check must refuse the symlink"
        );
        assert!(
            create_upload_parent(inside.join("nested").as_path(), &root).is_ok(),
            "ordinary upload directories still work"
        );
        let _ = std::fs::remove_dir_all(&inside);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn location_echoes_the_directory_the_client_asks_about() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut query = HashMap::new();
        query.insert("location[directory]".to_string(), "/tmp/project".to_string());
        let answer = runtime.block_on(location_get(Query(query)));
        assert_eq!(answer.0["directory"], json!("/tmp/project"));
        assert_eq!(answer.0["project"]["canonical"], json!("/tmp/project"));
    }

    #[test]
    fn info_reports_the_host_the_client_used() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            "10.0.0.5:42100".parse().unwrap(),
        );
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        let store = Store::new();
        let answer = runtime.block_on(health(State(store), headers));
        let urls = answer.0["urls"].as_array().expect("urls");
        assert!(
            urls.iter().any(|url| url == "https://10.0.0.5:42100"),
            "{urls:?}"
        );
    }

    #[test]
    fn info_advertises_only_the_capabilities_it_has() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let store = Store::new();
        let answer = runtime.block_on(health(State(store), HeaderMap::new()));
        assert_eq!(answer.0["capabilities"]["persistentPty"], json!(true));
        assert_eq!(answer.0["capabilities"]["worktree"], json!(false));
        assert_eq!(answer.0["capabilities"]["vcs"], json!(true));
        assert_eq!(answer.0["capabilities"]["fsRead"], json!(true));
        assert_eq!(answer.0["capabilities"]["fsWrite"], json!(false));
        assert_eq!(answer.0["capabilities"]["fsWriteUploads"], json!(true));
        assert_eq!(answer.0["capabilities"]["inbox"], json!(true));
        assert_eq!(answer.0["capabilities"]["forms"], json!(true));
    }

    #[test]
    fn the_default_model_answers_in_the_catalog_shape() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let answer = runtime.block_on(model_default());
        assert_eq!(answer.0["data"]["enabled"], json!(true));
        assert_eq!(answer.0["data"]["status"], json!("active"));
        assert!(answer.0["data"]["modelID"].is_string());
        assert!(answer.0["data"]["variants"].is_array());
    }

    #[test]
    fn model_capabilities_follow_support_vision() {
        let vision = model_capabilities(&json!({ "support_vision": true }));
        assert_eq!(vision["input"], json!(["text", "image"]));
        assert_eq!(vision["tools"], json!(true));
        assert_eq!(vision["output"], json!(["text"]));
        let text = model_capabilities(&json!({ "support_vision": false }));
        assert_eq!(text["input"], json!(["text"]));
    }

    #[test]
    fn the_pairing_qr_keeps_remote_origins_and_drops_loopback() {
        let origins = vec![
            "http://127.0.0.1:42100".to_string(),
            "http://192.168.1.5:42100".to_string(),
            "https://box.ts.net".to_string(),
        ];
        assert!(origin_is_loopback(&origins[0]));
        assert!(!origin_is_loopback(&origins[1]));
        let payload = pairing_qr_payload("code-1", &origins);
        assert!(!payload.contains("127.0.0.1"), "{payload}");
        assert!(payload.contains("192.168.1.5"), "{payload}");
        assert!(payload.contains("box.ts.net"), "{payload}");
        let qr = render_pairing_qr(&payload).expect("QR");
        assert!(qr.contains('█') || qr.contains('▀') || qr.contains('▄'));
    }

    #[test]
    fn pairing_qr_falls_back_to_loopback_when_that_is_all_there_is() {
        let origins = vec!["http://127.0.0.1:42100".to_string()];
        let payload = pairing_qr_payload("code-1", &origins);
        assert!(payload.contains("127.0.0.1"), "{payload}");
    }

    /// A browser on a public site must not be able to drive a loopback shim.
    #[test]
    fn client_hint_reports_identity_without_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", "opencode-android/1.2".parse().unwrap());
        headers.insert("x-opencode-client", "android".parse().unwrap());
        headers.insert("authorization", "Bearer secret-token".parse().unwrap());
        headers.insert("x-forwarded-for", "203.0.113.5".parse().unwrap());
        let hint = client_hint(&headers);
        assert!(hint.contains("opencode-android/1.2"));
        assert!(hint.contains("android"));
        assert!(hint.contains("203.0.113.5"));
        assert!(!hint.contains("secret-token"));
        assert!(client_route(&Method::POST, "/api/session"));
        assert!(client_route(&Method::GET, "/api/event"));
        assert!(!client_route(&Method::GET, "/api/info"));
    }

    #[test]
    fn ticket_queries_are_redacted_from_logs() {
        assert_eq!(
            redact_uri("/api/experimental/persistent-pty/pty_1/connect?ticket=secret"),
            "/api/experimental/persistent-pty/pty_1/connect?ticket=<redacted>"
        );
        assert_eq!(
            redact_uri("/auth/connect/code-secret"),
            "/auth/connect/<redacted>"
        );
        assert!(!redact_uri("/api/x?ticket=secret&keep=1").contains("secret"));
    }

    #[test]
    fn only_local_origins_may_drive_the_shim() {
        assert!(origin_is_loopback("http://localhost:42100"));
        assert!(origin_is_loopback("http://[::1]:42100"));
        assert!(origin_allowed("http://127.0.0.1:42100"));
        assert!(origin_allowed("http://192.168.1.5:42100"));
        assert!(origin_allowed("http://[fd00::1]:42100"));
        assert!(!origin_allowed("http://evil.example:42100"));
        assert!(!origin_allowed("null"));
    }

    #[test]
    fn a_proxy_in_front_of_loopback_is_not_auth_by_itself() {
        assert!(loopback_allowed(true, false, false));
        assert!(!loopback_allowed(true, true, false));
        assert!(loopback_allowed(true, true, true));
        assert!(!loopback_allowed(false, false, true));

        let mut headers = HeaderMap::new();
        assert!(!proxied_request(&headers));
        headers.insert("x-forwarded-for", "203.0.113.5".parse().unwrap());
        assert!(proxied_request(&headers));
    }

    #[test]
    fn only_a_ticketed_pty_connect_skips_outer_auth() {
        assert!(pty_connect_ticket_uri(
            &"/api/experimental/persistent-pty/pty_a/connect?ticket=abc"
                .parse()
                .unwrap()
        ));
        assert!(!pty_connect_ticket_uri(
            &"/api/experimental/persistent-pty/pty_a/connect"
                .parse()
                .unwrap()
        ));
        assert!(!pty_connect_ticket_uri(
            &"/api/experimental/persistent-pty/pty_a/connect-token?ticket=abc"
                .parse()
                .unwrap()
        ));
    }

    #[test]
    fn the_pair_command_defaults_to_the_service_port() {
        let args = parse_args(vec!["pair".to_string()]).unwrap().unwrap();
        assert!(args.pair);
        assert_eq!(args.port, 42100);
        let explicit = parse_args(vec!["pair".to_string(), "41999".to_string()])
            .unwrap()
            .unwrap();
        assert_eq!(explicit.port, 41999);
    }

    #[test]
    fn pair_origin_can_narrow_the_qr_to_one_network() {
        let served = vec![
            "http://10.251.143.20:42100".to_string(),
            "http://192.168.1.109:42100".to_string(),
        ];
        let chosen = selected_pair_origins(
            &served,
            &["http://192.168.1.109:42100/".to_string()],
        )
        .expect("one origin");
        assert_eq!(chosen, vec!["http://192.168.1.109:42100"]);
        assert!(selected_pair_origins(&served, &["192.168.1.109:42100".to_string()]).is_err());

        let args = parse_args(vec![
            "pair".to_string(),
            "--origin".to_string(),
            "http://192.168.1.109:42100".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(args.port, 42100);
        assert_eq!(args.pair_origins, vec!["http://192.168.1.109:42100"]);
    }

    #[test]
    fn missing_cache_counters_serialize_as_zero_not_null() {
        // Android's `TokensPayload.Cache.read/write` are non-nullable; a null
        // here makes the whole transcript fail its contract check.
        let tokens = usage_tokens_json(10, 20, None, Some(7));
        assert_eq!(tokens["cache"]["read"], json!(0));
        assert_eq!(tokens["cache"]["write"], json!(7));
        assert_eq!(tokens["input"], json!(10));
        assert_eq!(tokens["output"], json!(20));
    }

    #[test]
    fn cached_input_is_not_counted_twice() {
        // Ante's input already includes the cached prefix; the client's context
        // meter adds input + cache.read, so the shim must hand over the
        // uncached part or the meter reads roughly double.
        let tokens = usage_tokens_json(100, 10, Some(80), Some(5));
        assert_eq!(tokens["input"], json!(20));
        assert_eq!(tokens["cache"]["read"], json!(80));
        assert_eq!(tokens["output"], json!(10));
    }

    #[test]
    fn no_arguments_attach_to_the_persistent_service() {
        let plain = parse_args(vec![]).unwrap().unwrap();
        assert!(attaches_by_default(&plain));
        let prompted = parse_args(vec!["--prompt".into(), "hi".into()]).unwrap().unwrap();
        assert!(attaches_by_default(&prompted));
        let explicit = parse_args(vec!["42000".into()]).unwrap().unwrap();
        assert!(!attaches_by_default(&explicit));
        let serve = parse_args(vec!["serve".into()]).unwrap().unwrap();
        assert!(!attaches_by_default(&serve));
        let pair = parse_args(vec!["pair".into()]).unwrap().unwrap();
        assert!(!attaches_by_default(&pair));
    }

    #[test]
    fn the_delivery_ledger_survives_a_reload() {
        let dir = std::env::temp_dir().join(format!(
            "antex-ledger-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let path = dir.join("ledger.json");
        let mut ledger = DeliveryLedger { path: Some(path.clone()), entries: HashMap::new() };
        ledger.insert(
            "ses\0msg".to_string(),
            json!({ "sessionID": "ses", "id": "msg" }),
        );
        let loaded = DeliveryLedger::load(path);
        assert_eq!(loaded.receipt("ses\0msg").unwrap()["id"], json!("msg"));
        assert!(loaded.receipt("ses\0missing").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn published_events_get_a_monotonic_cursor() {
        let store = Store::new();
        store.publish("test.one", json!({ "n": 1 }));
        store.publish("test.two", json!({ "n": 2 }));
        let log = store.event_log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log[0].0 < log[1].0);
        assert!(log[0].2 && log[1].2);
        assert_eq!(store.event_index.lock().unwrap().len(), 2);
    }

    /// A long stream of token deltas must not evict the step/tool/durable
    /// frames a reconnecting client needs. Deltas are rebuilt from `.ended`.
    #[test]
    fn token_deltas_do_not_evict_durable_frames() {
        let store = Store::new();
        for n in 0..1100 {
            store.publish("session.text.delta", json!({ "delta": n }));
        }
        store.publish_durable(
            "session.text.ended",
            json!({ "text": "done", "sessionID": "ses_a" }),
            "ses_a",
        );
        let log = store.event_log.lock().unwrap();
        assert_eq!(log.len(), 1024);
        assert!(
            log.iter()
                .any(|(_, event, _)| event["type"] == json!("session.text.ended")),
            "the durable frame must survive the delta flood"
        );
        assert!(
            log.iter()
                .filter(|(_, event, _)| event["type"] == json!("session.text.delta"))
                .all(|(_, _, replayable)| !*replayable),
            "deltas are live-only"
        );
    }

    /// A full ring of durable frames must not let the next live-only frame
    /// evict itself: `live_frame` looks it up by id and would end the SSE stream.
    #[test]
    fn a_full_durable_ring_keeps_the_next_live_frame() {
        let store = Store::new();
        for n in 0..1024 {
            store.publish("durable.frame", json!({ "n": n }));
        }
        store.publish("session.text.delta", json!({ "delta": "live" }));
        let log = store.event_log.lock().unwrap();
        assert_eq!(log.len(), 1024);
        let live = log
            .iter()
            .find(|(_, event, _)| event["type"] == json!("session.text.delta"))
            .expect("the live delta must survive its own ring insertion");
        assert!(
            store
                .event_index
                .lock()
                .unwrap()
                .contains_key(live.1["id"].as_str().unwrap()),
            "live_frame resolves the frame through this index"
        );
    }

    /// Concurrent publishers can append out of sequence order; spawn appends
    /// under one lock, then a second lock. Replay must still be monotonic, or a
    /// reconnect sends a frame twice and the client appends its delta again.
    #[test]
    fn replay_frames_follow_the_sequence_not_the_ring_order() {
        let mut log = std::collections::VecDeque::new();
        log.push_back((2, json!({ "type": "two" }), true));
        log.push_back((1, json!({ "type": "one" }), true));
        log.push_back((3, json!({ "type": "skip" }), false));
        let (frames, cursor) = replay_frames(&log, 0);
        assert_eq!(
            frames.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(cursor, 2, "the live cursor follows the highest replayed frame");
    }

    /// The client moves a prompt to the transcript's end when it sees
    /// `session.inbox.delivered`. Replaying an old one after a reconnect would
    /// pull every already-answered prompt below its answer, so it must stay out
    /// of the SSE ring; live delivery is unaffected.
    #[test]
    fn a_delivered_event_is_not_replayed_after_a_reconnect() {
        let store = Store::new();
        store.publish_durable(
            "session.inbox.delivered",
            json!({ "inboxID": "msg_a", "sessionID": "ses_a" }),
            "ses_a",
        );
        store.publish("test.after", json!({ "n": 1 }));
        let log = store.event_log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(!log[0].2, "delivered must not enter the replay ring");
        assert!(log[1].2, "ordinary events still replay");
    }

    /// Two prompts with the same text must acknowledge one queue entry each;
    /// matching by text alone used to resolve both to the first one.
    #[test]
    fn identical_prompts_are_acknowledged_one_at_a_time() {
        let store = Store::new();
        store.pending.lock().unwrap().insert(
            "ses_a".to_string(),
            vec![
                json!({ "id": "msg_1", "delivery": "steer", "payload": { "text": "same" } }),
                json!({ "id": "msg_2", "delivery": "steer", "payload": { "text": "same" } }),
            ],
        );
        assert_eq!(store.ack_text("ses_a", "same").as_deref(), Some("msg_1"));
        assert_eq!(store.ack_text("ses_a", "same").as_deref(), Some("msg_2"));
        {
            let queues = store.pending.lock().unwrap();
            let queue = queues.get("ses_a").expect("both accepted prompts are held");
            assert_eq!(queue.len(), 2);
            assert!(queue.iter().all(|item| item["delivery"] == json!("sent")));
        }
        let acked = store.take_acked("ses_a");
        assert_eq!(acked, vec!["msg_1".to_string(), "msg_2".to_string()]);
        for id in acked {
            store.forget_pending("ses_a", &id);
        }
        assert!(store.queued("ses_a").is_empty());
    }

    #[test]
    fn sent_prompts_are_hidden_from_the_client_inbox() {
        let store = Store::new();
        store.pending.lock().unwrap().insert(
            "ses_a".to_string(),
            vec![
                json!({ "id": "msg_queue", "delivery": "queue", "payload": { "text": "q" } }),
                json!({ "id": "msg_steer", "delivery": "steer", "payload": { "text": "s" } }),
                json!({ "id": "msg_sent", "delivery": "sent", "payload": { "text": "x" } }),
            ],
        );
        let visible: Vec<_> = store
            .inbox("ses_a")
            .into_iter()
            .map(|item| item["id"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(visible, vec!["msg_queue".to_string(), "msg_steer".to_string()]);
    }

    /// The hand-over record is only useful for recent prompts; it must not grow
    /// with every prompt the service has ever seen.
    #[test]
    fn handed_prompts_are_capped() {
        let store = Store::new();
        for index in 0..HANDED_LIMIT + 5 {
            store.remember_handed("ses_a", &format!("msg_{index}"), "text");
        }
        let handed = store.handed.lock().unwrap();
        assert_eq!(handed.len(), HANDED_LIMIT);
        assert_eq!(handed.first().unwrap().1, "msg_5");
        assert_eq!(handed.last().unwrap().1, format!("msg_{}", HANDED_LIMIT + 4));
    }

    /// Finished `!command` outputs are read once; the history must stay bounded.
    #[test]
    fn finished_shell_outputs_are_capped() {
        let store = Store::new();
        for index in 0..SHELL_HISTORY_LIMIT + 5 {
            store.ante.remember_shell(format!("sh_{index}"), json!({ "n": index }));
        }
        assert_eq!(store.ante.shells.lock().unwrap().len(), SHELL_HISTORY_LIMIT);
    }

    /// The filesystem walk is capped; a query that matches everything must not
    /// return more rows than the caller asked for.
    #[test]
    fn fs_find_respects_its_limit() {
        let dir = std::env::temp_dir().join(format!("antex-fs-find-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        for index in 0..3 {
            std::fs::write(dir.join(format!("hit-{index}.txt")), b"x").expect("file");
        }
        let found = fs_find_scan(&dir, "hit", 2, Some(&dir));
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|item| !item["path"].as_str().unwrap_or("").starts_with('/')),
            "Rune expects paths relative to the workspace root"
        );

    }

    /// If the ring evicted an event while it was still queued for broadcast,
    /// the live stream must end rather than silently skip the frame.
    #[test]
    fn a_missing_index_entry_ends_the_live_stream() {
        let index = std::sync::Mutex::new(HashMap::new());
        let event = json!({ "id": "evt_1", "type": "test" });
        let mut cursor = 0;
        assert!(live_frame(&event, &mut cursor, &index).is_none());

        index.lock().unwrap().insert("evt_1".to_string(), 5);
        assert!(matches!(
            live_frame(&event, &mut cursor, &index),
            Some(Some(Ok(_)))
        ));
        assert_eq!(cursor, 5);
        assert!(matches!(live_frame(&event, &mut cursor, &index), Some(None)));
    }

    #[test]
    fn a_cursor_from_a_previous_process_does_not_silence_the_new_one() {
        // A restarted shim starts its sequence over; the phone still carries
        // the old process's last id. It must not filter the new process's
        // frames until the sequence catches up.
        assert_eq!(resume_cursor(42, 0), 0);
        assert_eq!(resume_cursor(42, 7), 0);
        // Same-process cursors are honoured, including the current one.
        assert_eq!(resume_cursor(7, 42), 7);
        assert_eq!(resume_cursor(42, 42), 42);
    }

    #[tokio::test]
    async fn health_names_a_dead_runtime_instead_of_hiding_it() {
        let store = Store::new();
        store.ante.link_up();
        let runtime = store.new_runtime("ses_dead");
        runtime.ante.link_down("gone".to_string(), 2);
        runtime.touch();
        store
            .runtimes
            .lock()
            .unwrap()
            .insert("ses_dead".to_string(), runtime);
        let body = health(State(store), HeaderMap::new()).await.0;
        assert_eq!(body["healthy"], json!(true));
        assert_eq!(body["degraded"], json!(true));
        assert_eq!(body["ante"]["state"], json!("degraded"));
        assert_eq!(body["ante"]["runtimes"][0]["session"], json!("ses_dead"));
        assert_eq!(body["ante"]["runtimes"][0]["ante"]["state"], json!("down"));
    }

    #[test]
    fn retry_notices_are_recognized_without_a_dedicated_event() {
        let retry = ante_sdk::protocol::Notice {
            kind: Some("rate_limited".to_string()),
            headline: "provider is busy".to_string(),
            details: Vec::new(),
        };
        assert!(looks_like_retry(&retry));
        let plain = ante_sdk::protocol::Notice {
            kind: None,
            headline: "nothing to compact".to_string(),
            details: Vec::new(),
        };
        assert!(!looks_like_retry(&plain));
    }

    fn permission_tool(id: &str, name: &str, args: Value) -> ToolUse {
        ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            args,
            malformed_args: None,
            signature: None,
        }
    }

    #[tokio::test]
    async fn experimental_reads_use_the_schema_shapes() {
        let mut params = HashMap::new();
        params.insert("location[directory]".to_string(), "/tmp".to_string());
        let flag = experimental_flag(Query(params)).await.0;
        assert!(flag["data"].is_object());
        assert_eq!(flag["location"]["directory"], json!("/tmp"));

        let client_mcp = experimental_client_mcp().await.0;
        assert_eq!(client_mcp, json!(false));

        let voice = experimental_voice_models().await.0;
        assert_eq!(voice["data"]["models"], json!([]));
    }

    #[tokio::test]
    async fn unknown_reads_are_404_not_fake_success() {
        let request = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/api/experimental/browser/state")
            .body(axum::body::Body::empty())
            .expect("request");
        assert_eq!(
            fallback(request).await.status(),
            axum::http::StatusCode::NOT_FOUND
        );

        let legacy = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/api/legacy/panel")
            .body(axum::body::Body::empty())
            .expect("request");
        assert_eq!(
            fallback(legacy).await.status(),
            axum::http::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn config_shells_is_an_explicit_empty_array() {
        assert_eq!(bare_empty_array().await.0, json!([]));
    }

    #[tokio::test]
    async fn sanitized_export_is_refused_instead_of_leaking() {
        let store = Store::new();
        let mut query = HashMap::new();
        query.insert("sanitize".to_string(), "true".to_string());
        let response = session_export(
            State(store),
            Path("ses_a".to_string()),
            Query(query),
        )
        .await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::NOT_IMPLEMENTED
        );
    }

    #[tokio::test]
    async fn deleting_a_session_with_a_live_shell_is_refused() {
        let store = Store::new();
        store
            .ante
            .shell_waits
            .lock()
            .unwrap()
            .insert("op_shell".to_string(), json!({ "sessionID": "ses_a" }));
        let response = session_delete(State(store), Path("ses_a".to_string())).await;
        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    }

    #[test]
    fn a_deleting_session_cannot_start_a_runtime() {
        let store = Store::new();
        assert!(store.begin_deleting("ses_a"));
        assert!(store.is_deleting("ses_a"));
        assert!(store.try_runtime_for("ses_a").is_err());
        store.end_deleting("ses_a");
        assert!(!store.is_deleting("ses_a"));
    }

    #[test]
    fn archive_tombstone_is_not_canonicalized_back_to_the_client() {
        let store = Store::new();
        store.remember_runtime_alias("ses_client", "ses_archive");
        assert!(store.begin_deleting("ses_client"));
        assert!(
            store.begin_deleting_raw("ses_archive"),
            "the raw archive tombstone must not collide with the client one"
        );
        assert!(store.is_deleting("ses_archive"));
        store.end_deleting("ses_archive");
        assert!(!store.is_deleting("ses_client"));
        assert!(!store.is_deleting("ses_archive"));
    }

    #[test]
    fn a_delivered_prompt_leaves_the_hold_queue() {
        let store = Store::new();
        store.pending.lock().unwrap().insert(
            "ses_a".to_string(),
            vec![json!({
                "id": "msg_a",
                "sessionID": "ses_a",
                "delivery": "steer",
                "payload": { "text": "hello" },
            })],
        );
        store.forget_pending("ses_a", "msg_a");
        assert!(store.queued("ses_a").is_empty());
    }

    #[test]
    fn a_queue_belongs_to_its_own_session() {
        let mut queues = HashMap::new();
        queues.insert("ses_a".to_string(), vec![json!({ "id": "msg_a" })]);
        assert!(session_has_queued(&queues, Some("ses_a")));
        assert!(!session_has_queued(&queues, Some("ses_b")));
        assert!(!session_has_queued(&queues, None));
    }

    #[test]
    fn each_session_keeps_its_own_permission_mode() {
        let store = Store::new();
        store
            .ante
            .agents
            .lock()
            .unwrap()
            .insert("ses_a".to_string(), "strict".to_string());
        store
            .ante
            .agents
            .lock()
            .unwrap()
            .insert("ses_b".to_string(), "yolo".to_string());
        assert!(matches!(
            current_permission_mode(&store, "ses_a"),
            PermissionMode::Strict
        ));
        assert!(matches!(
            current_permission_mode(&store, "ses_b"),
            PermissionMode::Yolo
        ));
        let runtime = store.new_runtime("ses_a");
        assert!(matches!(
            current_permission_mode(&runtime, "ses_a"),
            PermissionMode::Strict
        ));
    }

    #[test]
    fn a_bash_permission_reads_like_the_client_shell_call() {
        let payload = approval_payload(
            "per_1",
            "ses_1",
            &[permission_tool(
                "tool_1",
                "Bash",
                json!({ "command": "rm -rf /tmp/antex-approval-probe" }),
            )],
            Some("msg_1"),
        );
        assert_eq!(payload["action"], json!("shell"));
        assert_eq!(payload["resources"], json!(["rm -rf /tmp/antex-approval-probe"]));
        assert_eq!(payload["source"], json!({ "messageID": "msg_1", "id": "tool_1" }));
    }

    #[test]
    fn a_read_permission_names_the_file_not_the_json_arguments() {
        let payload = approval_payload(
            "per_2",
            "ses_1",
            &[permission_tool("tool_2", "Read", json!({ "file_path": "/tmp/a" }))],
            None,
        );
        assert_eq!(payload["action"], json!("read"));
        assert_eq!(payload["resources"], json!(["/tmp/a"]));
        assert!(payload.get("source").is_none());
    }
}
