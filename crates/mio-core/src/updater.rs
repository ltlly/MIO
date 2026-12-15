use std::{
    cmp::Ordering,
    fs,
    io::{BufWriter, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use crate::{Header, HttpRequest, HttpResponse, HttpVersion};
use mio_proxy::{
    DownloadConfig, DownloadRouteResolver, DownloadSink, ProxyCredentials, ProxyEndpoint,
    ProxyError, SendConfig, UpstreamRoute, UpstreamTls,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/ltlly/MIO/releases/latest";
pub const ENV_UPDATE_API_URL: &str = "MIO_UPDATE_API_URL";
pub const ENV_UPDATE_CACHE_DIR: &str = "MIO_UPDATE_CACHE_DIR";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
const MAX_REDIRECTS: usize = 5;
const API_MAX_BYTES: usize = 2 * 1024 * 1024;
const ASSET_MAX_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_notes: String,
    pub html_url: String,
    pub asset_name: String,
    pub asset_url: String,
    pub checksums_url: Option<String>,
    pub asset_sha256: Option<String>,
    pub asset_size: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate {
        current_version: String,
    },
    Available(UpdateInfo),
    Downloading {
        version: String,
        received_bytes: u64,
        total_bytes: Option<u64>,
        #[serde(default)]
        attempt: u8,
        #[serde(default)]
        max_attempts: u8,
    },
    Verifying {
        version: String,
    },
    Installing {
        version: String,
    },
    ReadyToInstall {
        info: UpdateInfo,
        #[serde(default)]
        auto_restart: bool,
    },
    RestartRequired {
        version: String,
        relaunched: bool,
    },
    Error(String),
}

#[derive(Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreId {
    Num(u64),
    Text(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Num(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Num(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(raw: &str) -> Result<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let (core, pre_str) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts
        .next()
        .context("版本号缺少主版本号")?
        .parse::<u64>()
        .context("主版本号无效")?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().context("次版本号无效")?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().context("修订号无效")?;
    ensure!(parts.next().is_none(), "版本号包含过多段：{raw}");
    let pre = match pre_str {
        Some(p) if !p.is_empty() => p
            .split('.')
            .map(|seg| match seg.parse::<u64>() {
                Ok(num) => PreId::Num(num),
                Err(_) => PreId::Text(seg.to_owned()),
            })
            .collect(),
        _ => Vec::new(),
    };
    Ok(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

/// Returns `true` when `candidate` is strictly newer than `current` per SemVer.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Ok(cur), Ok(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    cand > cur
}

pub fn normalized_version(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed)
        .to_owned()
}

pub fn resolved_api_url() -> String {
    std::env::var(ENV_UPDATE_API_URL)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_API_URL.to_owned())
}

pub fn platform_asset_suffixes_for(os: &str, arch: &str) -> Vec<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") | ("macos", "arm64") => vec!["-macos-arm64.zip", "-macos-aarch64.zip"],
        ("macos", "x86_64") | ("macos", "amd64") => vec!["-macos-x86_64.zip"],
        ("linux", "aarch64") | ("linux", "arm64") => {
            vec!["-linux-aarch64.tar.gz", "-linux-arm64.tar.gz"]
        }
        ("linux", "x86_64") | ("linux", "amd64") => vec!["-linux-x86_64.tar.gz"],
        ("windows", "aarch64") | ("windows", "arm64") => {
            vec!["-windows-aarch64.zip", "-windows-arm64.zip"]
        }
        ("windows", "x86_64") | ("windows", "amd64") => vec!["-windows-x86_64.zip"],
        _ => Vec::new(),
    }
}

pub fn current_platform_asset_suffixes() -> Vec<&'static str> {
    platform_asset_suffixes_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Parses a `SHA256SUMS.txt` file (`<hex>  <filename>`) for `target_asset`.
pub fn parse_sha256_sums(sums_text: &str, target_asset: &str) -> Option<String> {
    let target_base = target_asset.rsplit(['/', '\\']).next().unwrap_or(target_asset);
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let cleaned = name_raw.trim_start_matches('*');
        let base = cleaned.rsplit(['/', '\\']).next().unwrap_or(cleaned);
        if base.eq_ignore_ascii_case(target_base) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn header_value(resp: &HttpResponse, name: &str) -> Option<String> {
    resp.headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .and_then(|h| std::str::from_utf8(&h.value).ok())
        .map(|s| s.trim().to_owned())
}

fn percent_decode_component(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_proxy_url_to_route(raw: &str) -> Option<UpstreamRoute> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&normalized).ok()?;
    let host = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .trim()
        .to_owned();
    if host.is_empty() {
        return None;
    }
    let default_port = match parsed.scheme() {
        "http" => 80,
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => return None,
    };
    let port = parsed.port().unwrap_or(default_port);
    if port == 0 {
        return None;
    }
    let credentials = if !parsed.username().is_empty() || parsed.password().is_some() {
        Some(ProxyCredentials {
            username: percent_decode_component(parsed.username()),
            password: percent_decode_component(parsed.password().unwrap_or_default()),
        })
    } else {
        None
    };
    let endpoint = ProxyEndpoint {
        host,
        port,
        credentials,
    };
    match parsed.scheme() {
        "http" => Some(UpstreamRoute::Http(endpoint)),
        "https" => Some(UpstreamRoute::Https {
            endpoint,
            tls: UpstreamTls::System,
        }),
        "socks5" | "socks5h" => Some(UpstreamRoute::Socks5(endpoint)),
        _ => None,
    }
}

fn ipv4_in_cidr(pattern: &str, ip: std::net::Ipv4Addr) -> bool {
    let Some((net_str, prefix_str)) = pattern.split_once('/') else {
        return false;
    };
    let (Ok(net_ip), Ok(prefix)) = (
        net_str.trim().parse::<std::net::Ipv4Addr>(),
        prefix_str.trim().parse::<u32>(),
    ) else {
        return false;
    };
    if prefix > 32 {
        return false;
    }
    let mask = if prefix == 0 {
        0u32
    } else {
        u32::MAX << (32 - prefix)
    };
    (u32::from(ip) & mask) == (u32::from(net_ip) & mask)
}

fn host_matches_bypass_entry(raw_pattern: &str, host: &str) -> bool {
    let mut pattern = raw_pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if !pattern.starts_with('[')
        && !pattern.contains('/')
        && pattern.matches(':').count() == 1
        && let Some((h, _port)) = pattern.split_once(':')
    {
        pattern = h;
    }
    let pattern = pattern.trim_matches(['[', ']']);
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>()
        && ipv4_in_cidr(pattern, ip)
    {
        return true;
    }
    if mio_proxy::matches_bypass_host(pattern, host) {
        return true;
    }
    if !pattern.starts_with('.') && !pattern.contains('*') && !pattern.contains('?') {
        let dot_suffix = format!(".{}", pattern.to_ascii_lowercase());
        return host.to_ascii_lowercase().ends_with(&dot_suffix);
    }
    false
}

pub(crate) fn is_loopback_or_no_proxy_with(url: &url::Url, no_proxy: Option<&str>) -> bool {
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let host = raw_host.trim().trim_matches(['[', ']']);
    if host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return true;
    }
    no_proxy.is_some_and(|list| {
        list.split(',')
            .any(|entry| host_matches_bypass_entry(entry, host))
    })
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_scutil_proxy_output(
    output: &str,
    is_https: bool,
    host: &str,
) -> Option<UpstreamRoute> {
    let mut http_enabled = false;
    let mut http_host = None::<String>;
    let mut http_port = None::<u16>;
    let mut https_enabled = false;
    let mut https_host = None::<String>;
    let mut https_port = None::<u16>;
    let mut socks_enabled = false;
    let mut socks_host = None::<String>;
    let mut socks_port = None::<u16>;
    let mut in_exceptions = false;

    for line in output.lines() {
        let trimmed = line.trim();
        if in_exceptions {
            if trimmed == "}" {
                in_exceptions = false;
                continue;
            }
            if let Some((_, val)) = trimmed.split_once(':')
                && host_matches_bypass_entry(val.trim(), host)
            {
                return None;
            }
            continue;
        }
        if trimmed.starts_with("ExceptionsList") && trimmed.contains('{') {
            in_exceptions = true;
            continue;
        }
        let Some((key, val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "HTTPEnable" => http_enabled = val == "1",
            "HTTPProxy" => http_host = (!val.is_empty()).then(|| val.to_owned()),
            "HTTPPort" => http_port = val.parse::<u16>().ok().filter(|p| *p > 0),
            "HTTPSEnable" => https_enabled = val == "1",
            "HTTPSProxy" => https_host = (!val.is_empty()).then(|| val.to_owned()),
            "HTTPSPort" => https_port = val.parse::<u16>().ok().filter(|p| *p > 0),
            "SOCKSEnable" => socks_enabled = val == "1",
            "SOCKSProxy" => socks_host = (!val.is_empty()).then(|| val.to_owned()),
            "SOCKSPort" => socks_port = val.parse::<u16>().ok().filter(|p| *p > 0),
            _ => {}
        }
    }

    if is_https
        && https_enabled
        && let (Some(h), Some(p)) = (https_host, https_port)
    {
        return Some(UpstreamRoute::Http(ProxyEndpoint {
            host: h,
            port: p,
            credentials: None,
        }));
    }
    if !is_https
        && http_enabled
        && let (Some(h), Some(p)) = (http_host, http_port)
    {
        return Some(UpstreamRoute::Http(ProxyEndpoint {
            host: h,
            port: p,
            credentials: None,
        }));
    }
    if socks_enabled
        && let (Some(h), Some(p)) = (socks_host, socks_port)
    {
        return Some(UpstreamRoute::Socks5(ProxyEndpoint {
            host: h,
            port: p,
            credentials: None,
        }));
    }
    None
}

struct UpdateRouteContext {
    fallback: UpstreamRoute,
    #[cfg(target_os = "macos")]
    scutil_output: Option<Option<String>>,
}

impl UpdateRouteContext {
    fn new(fallback: UpstreamRoute) -> Self {
        Self {
            fallback,
            #[cfg(target_os = "macos")]
            scutil_output: None,
        }
    }

    #[cfg(target_os = "macos")]
    async fn resolve_macos_system_proxy(&mut self, is_https: bool, host: &str) -> Option<UpstreamRoute> {
        if self.scutil_output.is_none() {
            let output = tokio::process::Command::new("/usr/sbin/scutil")
                .arg("--proxy")
                .output()
                .await
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
            self.scutil_output = Some(output);
        }
        let text = self.scutil_output.as_ref()?.as_deref()?;
        parse_scutil_proxy_output(text, is_https, host)
    }

    async fn resolve(&mut self, target_url: &str) -> UpstreamRoute {
        let Ok(parsed) = url::Url::parse(target_url) else {
            return self.fallback.clone();
        };
        let no_proxy = std::env::var("NO_PROXY")
            .ok()
            .or_else(|| std::env::var("no_proxy").ok());
        if is_loopback_or_no_proxy_with(&parsed, no_proxy.as_deref()) {
            return UpstreamRoute::Direct;
        }
        let is_https = parsed.scheme().eq_ignore_ascii_case("https");
        let keys: &[&str] = if is_https {
            &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        } else {
            &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        };
        if let Some(route) = env_proxy_var(keys) {
            return route;
        }
        #[cfg(target_os = "macos")]
        if let Some(host) = parsed.host_str()
            && let Some(route) = self
                .resolve_macos_system_proxy(is_https, host.trim_matches(['[', ']']))
                .await
        {
            return route;
        }
        self.fallback.clone()
    }
}

fn env_proxy_var(keys: &[&str]) -> Option<UpstreamRoute> {
    for key in keys {
        if let Ok(raw) = std::env::var(key)
            && let Some(route) = parse_proxy_url_to_route(&raw)
        {
            return Some(route);
        }
    }
    None
}

async fn http_get_bytes(
    initial_url: &str,
    accept: &str,
    timeout: Duration,
    max_body_bytes: usize,
    route_ctx: &mut UpdateRouteContext,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut current_url = initial_url.to_owned();
    for _hop in 0..=MAX_REDIRECTS {
        if cancel.is_cancelled() {
            bail!("更新操作已取消");
        }
        let mut headers = vec![
            Header {
                name: "User-Agent".into(),
                value: format!("MIO/{CURRENT_VERSION}").into_bytes(),
            },
            Header {
                name: "Accept".into(),
                value: accept.as_bytes().to_vec(),
            },
        ];
        if let Ok(parsed) = url::Url::parse(&current_url)
            && let Some(host) = parsed.host_str()
        {
            let host_hdr = match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            };
            headers.push(Header {
                name: "Host".into(),
                value: host_hdr.into_bytes(),
            });
        }
        let upstream_route = route_ctx.resolve(&current_url).await;
        let req = HttpRequest {
            method: "GET".into(),
            url: current_url.clone(),
            version: HttpVersion::Http11,
            headers,
            body: Vec::new(),
            trailers: Vec::new(),
        };
        let mut cfg = SendConfig::default();
        cfg.network.upstream_route = upstream_route;
        cfg.limits.timeout = timeout;
        cfg.limits.max_body_bytes = max_body_bytes;
        cfg.http.use_connection_pool = false;
        let resp = mio_proxy::send(req, cfg, cancel.clone())
            .await
            .map_err(|e| anyhow!("请求更新服务器失败：{e}"))?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let loc = header_value(&resp, "location")
                .context("更新服务器返回重定向响应，但缺少 Location 响应头")?;
            let prev = url::Url::parse(&current_url)
                .with_context(|| format!("无效的请求 URL：{current_url}"))?;
            let next = prev
                .join(&loc)
                .with_context(|| format!("无效的重定向地址：{loc}"))?;
            ensure!(
                matches!(next.scheme(), "http" | "https"),
                "重定向目标仅支持 http 或 https：{next}"
            );
            ensure!(
                !(prev.scheme().eq_ignore_ascii_case("https")
                    && next.scheme().eq_ignore_ascii_case("http")),
                "拒绝从 HTTPS 重定向降级至 HTTP：{next}"
            );
            current_url = next.to_string();
            continue;
        }
        if !(200..300).contains(&resp.status) {
            let snippet = String::from_utf8_lossy(&resp.body[..resp.body.len().min(200)]);
            bail!(
                "更新服务器返回 HTTP {}：{}",
                resp.status,
                snippet.trim()
            );
        }
        return Ok(resp.body);
    }
    bail!("更新请求重定向次数过多（超过 {MAX_REDIRECTS} 次）")
}

struct DownloadedAsset {
    file: NamedTempFile,
    received_bytes: u64,
    sha256_hex: String,
}

const PROGRESS_EMIT_BYTES_STEP: u64 = 64 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug)]
struct DownloadRetryPolicy {
    max_attempts: u8,
    base_backoff: Duration,
}

impl DownloadRetryPolicy {
    const DEFAULT: Self = Self {
        max_attempts: 4,
        base_backoff: Duration::from_millis(500),
    };
}

impl DownloadRouteResolver for UpdateRouteContext {
    async fn resolve_route(&mut self, target_url: &str) -> UpstreamRoute {
        self.resolve(target_url).await
    }
}

fn header_value_from_slice(headers: &[Header], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .and_then(|h| std::str::from_utf8(&h.value).ok())
        .map(|s| s.trim().to_owned())
}

fn parse_content_range(raw: &str) -> Result<(u64, u64, Option<u64>)> {
    let trimmed = raw.trim();
    let prefix = trimmed.get(..6).unwrap_or("");
    ensure!(
        prefix.eq_ignore_ascii_case("bytes "),
        "不支持的 Content-Range 单位：{raw}"
    );
    let rest = trimmed[6..].trim();
    let (range_part, total_part) = rest
        .split_once('/')
        .context("Content-Range 缺少总长度分隔符")?;
    let (start_str, end_str) = range_part
        .split_once('-')
        .context("Content-Range 缺少区间分隔符")?;
    let start = start_str
        .trim()
        .parse::<u64>()
        .context("Content-Range 起始偏移无效")?;
    let end = end_str
        .trim()
        .parse::<u64>()
        .context("Content-Range 结束偏移无效")?;
    ensure!(start <= end, "Content-Range 区间无效：{raw}");
    let total = if total_part.trim() == "*" {
        None
    } else {
        let total = total_part
            .trim()
            .parse::<u64>()
            .context("Content-Range 总长度无效")?;
        ensure!(end < total, "Content-Range 结束偏移超出总长度：{raw}");
        Some(total)
    };
    Ok((start, end, total))
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

enum WriteOp {
    Reset,
    Chunk(Vec<u8>),
}

struct ResumableDownloadSink<'a, F> {
    hasher: Sha256,
    tx: tokio::sync::mpsc::Sender<WriteOp>,
    received_so_far: u64,
    expected_total: Option<u64>,
    expected_slice_end: Option<u64>,
    reset_on_retry: bool,
    hint_total_bytes: Option<u64>,
    max_body_bytes: usize,
    etag: Option<String>,
    attempt: u8,
    max_attempts: u8,
    last_reported_bytes: u64,
    last_reported_at: Option<Instant>,
    on_progress: &'a mut F,
}

impl<F> ResumableDownloadSink<'_, F>
where
    F: FnMut(u64, Option<u64>, u8, u8) + Send,
{
    fn maybe_emit_progress(&mut self, force: bool) {
        let should_emit = force
            || self
                .received_so_far
                .saturating_sub(self.last_reported_bytes)
                >= PROGRESS_EMIT_BYTES_STEP
            || self
                .last_reported_at
                .is_none_or(|t| t.elapsed() >= PROGRESS_EMIT_INTERVAL);
        if should_emit {
            let total = self.expected_total.or(self.hint_total_bytes);
            (self.on_progress)(self.received_so_far, total, self.attempt, self.max_attempts);
            self.last_reported_bytes = self.received_so_far;
            self.last_reported_at = Some(Instant::now());
        }
    }
}

impl<F> DownloadSink for ResumableDownloadSink<'_, F>
where
    F: FnMut(u64, Option<u64>, u8, u8) + Send,
{
    async fn on_response_head(
        &mut self,
        status: u16,
        headers: &[Header],
        content_length: Option<u64>,
    ) -> std::result::Result<(), ProxyError> {
        self.expected_slice_end = None;
        let incoming_etag =
            header_value_from_slice(headers, "etag").filter(|s| !s.is_empty());
        if status == 206 {
            if self.received_so_far == 0 {
                return Err(ProxyError::InvalidMessage(
                    "未发送 Range 请求但收到 206 Partial Content".into(),
                ));
            }
            if let (Some(prev), Some(curr)) = (&self.etag, &incoming_etag)
                && prev != curr
            {
                self.reset_on_retry = true;
                return Err(ProxyError::Network(format!(
                    "断点续传 ETag 不匹配：期望 {prev}，实际 {curr}"
                )));
            }
            if let Some(etag) = incoming_etag {
                self.etag = Some(etag);
            }
            let raw_range = header_value_from_slice(headers, "content-range")
                .ok_or_else(|| ProxyError::InvalidMessage("206 响应缺少 Content-Range 头".into()))?;
            let (start, end, range_total) = parse_content_range(&raw_range)
                .map_err(|e| ProxyError::InvalidMessage(e.to_string()))?;
            if start != self.received_so_far {
                self.reset_on_retry = true;
                return Err(ProxyError::Network(format!(
                    "断点续传起始偏移不匹配：期望 {}，实际 {start}",
                    self.received_so_far
                )));
            }
            self.expected_slice_end = Some(end);
            if let Some(total) = range_total {
                if total > self.max_body_bytes as u64 {
                    return Err(ProxyError::BodyLimit {
                        limit: self.max_body_bytes,
                    });
                }
                self.expected_total = Some(total);
            } else if let Some(cl) = content_length {
                if start.saturating_add(cl) > self.max_body_bytes as u64 {
                    return Err(ProxyError::BodyLimit {
                        limit: self.max_body_bytes,
                    });
                }
            } else if end.saturating_add(1) > self.max_body_bytes as u64 {
                return Err(ProxyError::BodyLimit {
                    limit: self.max_body_bytes,
                });
            }
            return Ok(());
        }

        if let Some(etag) = incoming_etag {
            self.etag = Some(etag);
        }
        if let Some(cl) = content_length {
            if cl > self.max_body_bytes as u64 {
                return Err(ProxyError::BodyLimit {
                    limit: self.max_body_bytes,
                });
            }
            self.expected_total = Some(cl);
        } else if self.received_so_far > 0 {
            self.expected_total = None;
        }
        if self.received_so_far > 0 {
            self.tx
                .send(WriteOp::Reset)
                .await
                .map_err(|_| ProxyError::Network("更新包磁盘写入任务意外退出".into()))?;
            self.received_so_far = 0;
            self.hasher = Sha256::new();
            self.last_reported_bytes = 0;
            self.last_reported_at = None;
        }
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        chunk: &[u8],
        _attempt_received: u64,
        _content_length: Option<u64>,
    ) -> std::result::Result<(), ProxyError> {
        let Some(next) = self
            .received_so_far
            .checked_add(chunk.len() as u64)
            .filter(|&n| n <= self.max_body_bytes as u64)
        else {
            return Err(ProxyError::BodyLimit {
                limit: self.max_body_bytes,
            });
        };
        self.tx
            .send(WriteOp::Chunk(chunk.to_vec()))
            .await
            .map_err(|_| ProxyError::Network("更新包磁盘写入任务意外退出".into()))?;
        self.hasher.update(chunk);
        self.received_so_far = next;
        self.maybe_emit_progress(false);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn http_download_to_temp_file<F>(
    initial_url: &str,
    accept: &str,
    timeout: Duration,
    max_body_bytes: usize,
    hint_total_bytes: Option<u64>,
    route_ctx: &mut UpdateRouteContext,
    mut on_progress: F,
    cancel: &CancellationToken,
) -> Result<DownloadedAsset>
where
    F: FnMut(u64, Option<u64>, u8, u8) + Send,
{
    http_download_to_temp_file_with_policy(
        initial_url,
        accept,
        timeout,
        max_body_bytes,
        hint_total_bytes,
        route_ctx,
        DownloadRetryPolicy::DEFAULT,
        &mut on_progress,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn http_download_to_temp_file_with_policy<F>(
    initial_url: &str,
    accept: &str,
    timeout: Duration,
    max_body_bytes: usize,
    hint_total_bytes: Option<u64>,
    route_ctx: &mut UpdateRouteContext,
    policy: DownloadRetryPolicy,
    on_progress: &mut F,
    cancel: &CancellationToken,
) -> Result<DownloadedAsset>
where
    F: FnMut(u64, Option<u64>, u8, u8) + Send,
{
    if cancel.is_cancelled() {
        bail!("更新操作已取消");
    }

    let max_attempts = policy.max_attempts.max(1);
    let mut temp_file = NamedTempFile::new().context("无法创建更新包临时文件")?;
    let mut received_so_far: u64 = 0;
    let mut expected_total: Option<u64> = hint_total_bytes;
    let mut etag: Option<String> = None;
    let mut hasher = Sha256::new();

    for attempt in 1..=max_attempts {
        if cancel.is_cancelled() {
            bail!("更新操作已取消");
        }
        on_progress(
            received_so_far,
            expected_total.or(hint_total_bytes),
            attempt,
            max_attempts,
        );

        let attempt_offset = received_so_far;
        let mut staged_file = temp_file;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<WriteOp>(8);
        let writer_handle =
            tokio::task::spawn_blocking(move || -> (NamedTempFile, Result<()>) {
                let res = (|| -> Result<()> {
                    staged_file
                        .as_file_mut()
                        .seek(SeekFrom::Start(attempt_offset))
                        .context("定位更新包临时文件偏移失败")?;
                    let mut writer = BufWriter::with_capacity(64 * 1024, &mut staged_file);
                    while let Some(op) = rx.blocking_recv() {
                        match op {
                            WriteOp::Reset => {
                                writer.flush().context("刷新更新包缓冲失败")?;
                                let file = writer.get_mut();
                                file.as_file_mut()
                                    .set_len(0)
                                    .and_then(|()| file.as_file_mut().seek(SeekFrom::Start(0)))
                                    .context("清空重写更新包临时文件失败")?;
                            }
                            WriteOp::Chunk(chunk) => {
                                writer.write_all(&chunk).context("写入更新包临时文件失败")?;
                            }
                        }
                    }
                    writer.flush().context("刷新更新包临时文件缓冲失败")?;
                    Ok(())
                })();
                (staged_file, res)
            });

        let mut headers = vec![
            Header {
                name: "User-Agent".into(),
                value: format!("MIO/{CURRENT_VERSION}").into_bytes(),
            },
            Header {
                name: "Accept".into(),
                value: accept.as_bytes().to_vec(),
            },
        ];
        if received_so_far > 0 {
            headers.push(Header {
                name: "Range".into(),
                value: format!("bytes={received_so_far}-").into_bytes(),
            });
            if let Some(ref tag) = etag {
                headers.push(Header {
                    name: "If-Range".into(),
                    value: tag.as_bytes().to_vec(),
                });
            }
        }

        let cfg = DownloadConfig {
            max_body_bytes,
            timeout,
            max_redirects: MAX_REDIRECTS,
            headers,
            ..Default::default()
        };

        let mut sink = ResumableDownloadSink {
            hasher,
            tx,
            received_so_far,
            expected_total,
            expected_slice_end: None,
            reset_on_retry: false,
            hint_total_bytes,
            max_body_bytes,
            etag: etag.clone(),
            attempt,
            max_attempts,
            last_reported_bytes: received_so_far,
            last_reported_at: Some(Instant::now()),
            on_progress,
        };

        let download_result = mio_proxy::download_to_sink(
            initial_url,
            cfg,
            &mut *route_ctx,
            &mut sink,
            cancel.clone(),
        )
        .await;
        let ResumableDownloadSink {
            hasher: next_hasher,
            tx,
            received_so_far: next_received,
            expected_total: next_total,
            expected_slice_end,
            reset_on_retry,
            etag: next_etag,
            ..
        } = sink;
        drop(tx);

        let (returned_file, writer_res) = writer_handle
            .await
            .map_err(|e| anyhow!("更新包写入线程异常退出：{e}"))?;
        temp_file = returned_file;
        writer_res?;
        hasher = next_hasher;
        received_so_far = next_received;
        expected_total = next_total;
        etag = next_etag;

        if reset_on_retry {
            temp_file
                .as_file_mut()
                .set_len(0)
                .and_then(|()| temp_file.as_file_mut().seek(SeekFrom::Start(0)))
                .context("重置更新包临时文件失败")?;
            received_so_far = 0;
            expected_total = hint_total_bytes;
            hasher = Sha256::new();
            etag = None;
        }

        let retry_reason: String = match download_result {
            Ok(outcome) if (200..300).contains(&outcome.status) => {
                let slice_truncated = outcome
                    .content_length
                    .is_some_and(|cl| outcome.bytes_written < cl)
                    || expected_slice_end.is_some_and(|end| received_so_far <= end);
                let total_truncated = expected_total.is_some_and(|total| received_so_far < total);
                if !slice_truncated && !total_truncated {
                    temp_file
                        .as_file()
                        .sync_all()
                        .context("同步更新包临时文件到磁盘失败")?;
                    on_progress(
                        received_so_far,
                        Some(received_so_far),
                        attempt,
                        max_attempts,
                    );
                    let digest = hasher.finalize();
                    let mut sha256_hex = String::with_capacity(64);
                    for byte in digest {
                        use std::fmt::Write as _;
                        let _ = write!(sha256_hex, "{byte:02x}");
                    }
                    return Ok(DownloadedAsset {
                        file: temp_file,
                        received_bytes: received_so_far,
                        sha256_hex,
                    });
                }
                format!(
                    "更新包传输中断（已接收 {received_so_far} 字节，期望 {} 字节）",
                    expected_total.or(outcome.content_length).unwrap_or(0)
                )
            }
            Ok(outcome) if outcome.status == 416 => {
                if expected_total.is_some_and(|t| t > 0 && received_so_far == t) {
                    temp_file
                        .as_file()
                        .sync_all()
                        .context("同步更新包临时文件到磁盘失败")?;
                    let digest = hasher.finalize();
                    let mut sha256_hex = String::with_capacity(64);
                    for byte in digest {
                        use std::fmt::Write as _;
                        let _ = write!(sha256_hex, "{byte:02x}");
                    }
                    return Ok(DownloadedAsset {
                        file: temp_file,
                        received_bytes: received_so_far,
                        sha256_hex,
                    });
                }
                temp_file
                    .as_file_mut()
                    .set_len(0)
                    .and_then(|()| temp_file.as_file_mut().seek(SeekFrom::Start(0)))
                    .context("重置更新包临时文件失败")?;
                received_so_far = 0;
                expected_total = hint_total_bytes;
                hasher = Sha256::new();
                etag = None;
                "服务器拒绝 Range 请求（HTTP 416），将从头重新下载".to_owned()
            }
            Ok(outcome) => {
                let text = String::from_utf8_lossy(&outcome.error_snippet);
                let msg = format!("更新服务器返回 HTTP {}：{}", outcome.status, text.trim());
                if !is_retryable_status(outcome.status) {
                    bail!("{msg}");
                }
                msg
            }
            Err(ProxyError::Cancelled) => bail!("更新操作已取消"),
            Err(ProxyError::BodyLimit { limit }) => bail!("安装包超过 {limit} 字节上限"),
            Err(ProxyError::Timeout) => "下载更新包超时".to_owned(),
            Err(err @ ProxyError::Network(_)) => format!("请求更新服务器失败：{err}"),
            Err(err) => bail!("请求更新服务器失败：{err}"),
        };

        if attempt >= max_attempts {
            bail!("{retry_reason}（已重试 {max_attempts} 次）");
        }
        let backoff = policy
            .base_backoff
            .saturating_mul(1u32.checked_shl(u32::from(attempt - 1)).unwrap_or(16));
        if !backoff.is_zero() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("更新操作已取消"),
                _ = tokio::time::sleep(backoff) => {}
            }
        }
    }

    unreachable!("loop returns on final attempt")
}

/// Parses a GitHub Releases JSON payload into either `UpToDate` or `Available(UpdateInfo)`.
pub fn parse_release_response(
    json_bytes: &[u8],
    current_version: &str,
    asset_suffixes: &[&str],
) -> Result<UpdateStatus> {
    let release: GitHubRelease =
        serde_json::from_slice(json_bytes).context("无法解析更新元数据 JSON")?;
    if release.draft || release.tag_name.trim().is_empty() {
        return Ok(UpdateStatus::UpToDate {
            current_version: current_version.to_owned(),
        });
    }
    let latest_version = normalized_version(&release.tag_name);
    if !is_newer_version(current_version, &latest_version) {
        return Ok(UpdateStatus::UpToDate {
            current_version: current_version.to_owned(),
        });
    }
    let asset = asset_suffixes
        .iter()
        .find_map(|suffix| {
            release
                .assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()))
        })
        .with_context(|| {
            format!(
                "最新 Release {} 未包含当前平台 ({}/{}) 的安装包",
                release.tag_name,
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })?;
    let parsed_asset_url = url::Url::parse(&asset.browser_download_url)
        .with_context(|| format!("更新安装包 URL 无效：{}", asset.browser_download_url))?;
    ensure!(
        matches!(parsed_asset_url.scheme(), "http" | "https"),
        "更新安装包 URL 仅支持 http 或 https：{}",
        asset.browser_download_url
    );
    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME))
        .map(|a| a.browser_download_url.clone());
    if let Some(raw_checksums_url) = &checksums_url {
        let parsed_checksums_url = url::Url::parse(raw_checksums_url)
            .with_context(|| format!("校验文件 URL 无效：{raw_checksums_url}"))?;
        ensure!(
            matches!(parsed_checksums_url.scheme(), "http" | "https"),
            "校验文件 URL 仅支持 http 或 https：{raw_checksums_url}"
        );
    }

    Ok(UpdateStatus::Available(UpdateInfo {
        current_version: current_version.to_owned(),
        latest_version,
        tag_name: release.tag_name,
        release_notes: release.body.unwrap_or_default(),
        html_url: release.html_url,
        asset_name: asset.name.clone(),
        asset_url: asset.browser_download_url.clone(),
        checksums_url,
        asset_sha256: None,
        asset_size: asset.size,
    }))
}

/// Resolves the local update cache directory without mutating the user's home directory
/// when running in an isolated test runtime (`user_preferences_path == None`).
pub fn resolve_update_cache_dir(user_preferences_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os(ENV_UPDATE_CACHE_DIR).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    user_preferences_path
        .and_then(Path::parent)
        .map(|dir| dir.join("updates"))
}

fn sanitized_cache_filename(asset_name: &str, expected_sha256: &str) -> Result<String> {
    let digest = expected_sha256.trim().to_ascii_lowercase();
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "更新包 SHA-256 校验和格式无效"
    );
    let base = Path::new(asset_name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let safe_name: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    ensure!(
        !safe_name.is_empty() && safe_name != "." && safe_name != "..",
        "更新包文件名无效"
    );
    Ok(format!("{digest}-{safe_name}"))
}

fn sha256_file_hex(path: &Path, max_bytes: usize) -> Result<(String, u64)> {
    let meta = fs::symlink_metadata(path).context("读取缓存更新包元数据失败")?;
    ensure!(
        meta.file_type().is_file() && !meta.file_type().is_symlink(),
        "缓存更新包不是普通文件"
    );
    let size = meta.len();
    ensure!(
        size <= max_bytes as u64,
        "缓存更新包体积超过安全上限"
    );
    let mut file = fs::File::open(path).context("打开缓存更新包失败")?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).context("读取缓存更新包失败")?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        ensure!(total <= max_bytes as u64, "缓存更新包体积超过安全上限");
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn find_verified_cached_archive(
    cache_dir: &Path,
    asset_name: &str,
    expected_sha256: &str,
) -> Option<(PathBuf, u64)> {
    let filename = sanitized_cache_filename(asset_name, expected_sha256).ok()?;
    let path = cache_dir.join(filename);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return None;
    }
    match sha256_file_hex(&path, ASSET_MAX_BYTES) {
        Ok((actual, size)) if actual.eq_ignore_ascii_case(expected_sha256) => Some((path, size)),
        _ => {
            let _ = fs::remove_file(&path);
            None
        }
    }
}

fn store_verified_cached_archive(
    cache_dir: &Path,
    asset_name: &str,
    expected_sha256: &str,
    src_path: &Path,
) -> Result<PathBuf> {
    let filename = sanitized_cache_filename(asset_name, expected_sha256)?;
    fs::create_dir_all(cache_dir).context("创建更新缓存目录失败")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(cache_dir, fs::Permissions::from_mode(0o700));
    }
    let dst_path = cache_dir.join(&filename);
    let mut temp = tempfile::Builder::new()
        .prefix(".tmp-mio-update-")
        .tempfile_in(cache_dir)
        .context("创建更新缓存临时文件失败")?;
    {
        let mut src = fs::File::open(src_path).context("打开已下载更新包失败")?;
        std::io::copy(&mut src, temp.as_file_mut()).context("写入更新缓存文件失败")?;
        temp.as_file_mut().sync_all().context("刷新更新缓存文件失败")?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o600));
    }
    temp.persist(&dst_path)
        .map_err(|err| anyhow!("保存更新缓存文件失败：{}", err.error))?;
    if let Ok(entries) = fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let entry_name = entry.file_name();
            let name = entry_name.to_string_lossy();
            if name == filename || name.starts_with(".tmp-mio-update-") {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    let _ = fs::remove_dir_all(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    Ok(dst_path)
}

fn clear_cached_updates(cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".tmp-mio-update-") {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn copy_file_to_temp(path: &Path) -> Result<NamedTempFile> {
    let mut temp = NamedTempFile::new().context("无法创建更新临时副本")?;
    let mut src = fs::File::open(path).context("无法读取缓存更新包")?;
    std::io::copy(&mut src, temp.as_file_mut()).context("复制缓存更新包失败")?;
    temp.as_file_mut().flush()?;
    temp.as_file_mut().seek(SeekFrom::Start(0))?;
    Ok(temp)
}

#[derive(Clone, Debug)]
struct PreparedUpdate {
    version: String,
    asset_name: String,
    sha256_hex: String,
    staging_dir: PathBuf,
    platform: PlatformPreparedUpdate,
}

#[derive(Clone, Debug)]
enum PlatformPreparedUpdate {
    #[cfg(target_os = "macos")]
    MacOs {
        src: PathBuf,
        dst: PathBuf,
        relaunch: PathBuf,
        use_open: &'static str,
    },
    #[cfg(target_os = "linux")]
    Linux {
        new_bin: PathBuf,
        current_exe: PathBuf,
    },
    #[cfg(target_os = "windows")]
    Windows {
        new_exe: PathBuf,
        current_exe: PathBuf,
    },
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    Unsupported,
}

impl PreparedUpdate {
    fn matches_info(&self, info: &UpdateInfo) -> bool {
        if self.version != info.latest_version || self.asset_name != info.asset_name {
            return false;
        }
        match info.asset_sha256.as_deref() {
            Some(expected) => self.sha256_hex.eq_ignore_ascii_case(expected),
            None => false,
        }
    }

    fn payload_exists(&self) -> bool {
        if !self.staging_dir.is_dir() {
            return false;
        }
        match &self.platform {
            #[cfg(target_os = "macos")]
            PlatformPreparedUpdate::MacOs { src, .. } => src.exists(),
            #[cfg(target_os = "linux")]
            PlatformPreparedUpdate::Linux { new_bin, .. } => new_bin.is_file(),
            #[cfg(target_os = "windows")]
            PlatformPreparedUpdate::Windows { new_exe, .. } => new_exe.is_file(),
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            PlatformPreparedUpdate::Unsupported => false,
        }
    }
}

static PREPARED_UPDATE: OnceLock<Mutex<Option<PreparedUpdate>>> = OnceLock::new();

fn prepared_update_slot() -> &'static Mutex<Option<PreparedUpdate>> {
    PREPARED_UPDATE.get_or_init(|| Mutex::new(None))
}

fn store_prepared_update(next: PreparedUpdate) {
    let mut guard = prepared_update_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(prev) = guard.replace(next) {
        let _ = fs::remove_dir_all(&prev.staging_dir);
    }
}

/// Clears any staged update directory held in memory.
pub fn clear_prepared_update() {
    let mut guard = prepared_update_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(prev) = guard.take() {
        let _ = fs::remove_dir_all(&prev.staging_dir);
    }
}

/// Returns `true` when `info` already has an extracted, verified staged update ready to apply on exit.
pub fn has_prepared_update(info: &UpdateInfo) -> bool {
    let guard = prepared_update_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .as_ref()
        .is_some_and(|prepared| prepared.matches_info(info) && prepared.payload_exists())
}

/// Verifies that the staged update matching `info` is still present and ready to apply.
pub fn verify_prepared_update(info: &UpdateInfo) -> Result<()> {
    ensure!(
        has_prepared_update(info),
        "已暂存的更新包已被外部清理，请重新点击安装（缓存安装包会自动复用）"
    );
    Ok(())
}

/// Applies the staged update for `info` and schedules relaunch; intended to be called once exit is committed.
pub fn apply_prepared_update(info: &UpdateInfo) -> Result<bool> {
    let prepared = {
        let mut guard = prepared_update_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some(p) if p.matches_info(info) && p.payload_exists() => guard.take().unwrap(),
            _ => bail!("已暂存的更新包不可用，请重试安装"),
        }
    };
    apply_prepared_update_inner(prepared)
}

/// Queries the GitHub Releases API (or `api_url`) and reports update status.
pub async fn check_for_updates(
    api_url: &str,
    current_version: &str,
    cancel: &CancellationToken,
) -> UpdateStatus {
    check_for_updates_with_route(api_url, current_version, UpstreamRoute::Direct, cancel).await
}

/// Queries the GitHub Releases API using explicit `fallback_route` when env/system proxies are absent.
pub async fn check_for_updates_with_route(
    api_url: &str,
    current_version: &str,
    fallback_route: UpstreamRoute,
    cancel: &CancellationToken,
) -> UpdateStatus {
    check_for_updates_with_route_and_cache(api_url, current_version, fallback_route, None, cancel)
        .await
}

/// Queries the GitHub Releases API using `fallback_route` and detects already-cached verified packages in `cache_dir`.
pub async fn check_for_updates_with_route_and_cache(
    api_url: &str,
    current_version: &str,
    fallback_route: UpstreamRoute,
    cache_dir: Option<&Path>,
    cancel: &CancellationToken,
) -> UpdateStatus {
    let suffixes = current_platform_asset_suffixes();
    if suffixes.is_empty() {
        return UpdateStatus::Error(format!(
            "当前平台 ({}/{}) 暂不支持自动更新",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    }
    let mut route_ctx = UpdateRouteContext::new(fallback_route);
    let json_bytes = match http_get_bytes(
        api_url,
        "application/vnd.github+json",
        Duration::from_secs(20),
        API_MAX_BYTES,
        &mut route_ctx,
        cancel,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };
    let mut status = match parse_release_response(&json_bytes, current_version, &suffixes) {
        Ok(status) => status,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };
    match status {
        UpdateStatus::UpToDate { .. } => {
            clear_prepared_update();
            if let Some(dir) = cache_dir.map(Path::to_path_buf) {
                let _ = tokio::task::spawn_blocking(move || clear_cached_updates(&dir)).await;
            }
            status
        }
        UpdateStatus::Available(ref mut info) => {
            if let Some(sums_url) = info.checksums_url.clone()
                && let Ok(sums_bytes) = http_get_bytes(
                    &sums_url,
                    "text/plain, */*",
                    Duration::from_secs(15),
                    API_MAX_BYTES,
                    &mut route_ctx,
                    cancel,
                )
                .await
            {
                let sums_text = String::from_utf8_lossy(&sums_bytes);
                info.asset_sha256 = parse_sha256_sums(&sums_text, &info.asset_name);
            }
            let already_ready = if has_prepared_update(info) {
                true
            } else if let (Some(dir), Some(expected)) =
                (cache_dir.map(Path::to_path_buf), info.asset_sha256.clone())
            {
                let asset_name = info.asset_name.clone();
                tokio::task::spawn_blocking(move || {
                    find_verified_cached_archive(&dir, &asset_name, &expected).is_some()
                })
                .await
                .unwrap_or(false)
            } else {
                false
            };
            if already_ready {
                UpdateStatus::ReadyToInstall {
                    info: info.clone(),
                    auto_restart: false,
                }
            } else {
                status
            }
        }
        _ => status,
    }
}

/// Verifies `archive_bytes` against either cached hash or downloaded `SHA256SUMS.txt`.
pub async fn verify_archive_checksum(
    info: &UpdateInfo,
    archive_bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<String> {
    let mut route_ctx = UpdateRouteContext::new(UpstreamRoute::Direct);
    let actual = sha256_hex(archive_bytes);
    verify_digest_with_route(info, &actual, &mut route_ctx, cancel).await
}

async fn resolve_expected_sha256_with_route(
    info: &UpdateInfo,
    route_ctx: &mut UpdateRouteContext,
    cancel: &CancellationToken,
) -> Result<String> {
    let expected = if let Some(expected) = info.asset_sha256.clone() {
        expected
    } else if let Some(sums_url) = &info.checksums_url {
        let sums_bytes = http_get_bytes(
            sums_url,
            "text/plain, */*",
            Duration::from_secs(20),
            API_MAX_BYTES,
            route_ctx,
            cancel,
        )
        .await
        .context("下载 SHA256SUMS.txt 校验文件失败")?;
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        parse_sha256_sums(&sums_text, &info.asset_name).with_context(|| {
            format!("SHA256SUMS.txt 中缺少 {} 的校验和", info.asset_name)
        })?
    } else {
        bail!("Release 缺少 SHA256SUMS.txt 校验文件，已拒绝安装未校验的更新包");
    };
    let normalized = expected.trim().to_ascii_lowercase();
    ensure!(
        normalized.len() == 64 && normalized.bytes().all(|b| b.is_ascii_hexdigit()),
        "Release 校验和格式无效"
    );
    Ok(normalized)
}

async fn verify_digest_with_route(
    info: &UpdateInfo,
    actual_sha256: &str,
    route_ctx: &mut UpdateRouteContext,
    cancel: &CancellationToken,
) -> Result<String> {
    let expected = resolve_expected_sha256_with_route(info, route_ctx, cancel).await?;
    ensure!(
        actual_sha256.eq_ignore_ascii_case(&expected),
        "安装包 SHA-256 校验失败：期望 {expected}，实际 {actual_sha256}"
    );
    Ok(actual_sha256.to_owned())
}

struct VerifiedUpdateArchive {
    file: NamedTempFile,
    sha256_hex: String,
    #[cfg_attr(not(test), allow(dead_code))]
    from_cache: bool,
}

async fn download_or_load_cached_archive_with_route<F>(
    info: &UpdateInfo,
    route_ctx: &mut UpdateRouteContext,
    cache_dir: Option<&Path>,
    mut on_status: F,
    cancel: &CancellationToken,
) -> Result<VerifiedUpdateArchive>
where
    F: FnMut(UpdateStatus) + Send,
{
    let version = info.latest_version.clone();
    let expected_sha256 = resolve_expected_sha256_with_route(info, route_ctx, cancel).await?;

    if let Some(dir) = cache_dir {
        let dir_owned = dir.to_path_buf();
        let asset_name = info.asset_name.clone();
        let expected_owned = expected_sha256.clone();
        on_status(UpdateStatus::Verifying {
            version: version.clone(),
        });
        let cached = tokio::task::spawn_blocking(move || -> Result<Option<NamedTempFile>> {
            let Some((cached_path, _)) =
                find_verified_cached_archive(&dir_owned, &asset_name, &expected_owned)
            else {
                return Ok(None);
            };
            Ok(Some(copy_file_to_temp(&cached_path)?))
        })
        .await
        .map_err(|e| anyhow!("校验本地缓存更新包任务异常中止：{e}"))??;
        if let Some(file) = cached {
            return Ok(VerifiedUpdateArchive {
                file,
                sha256_hex: expected_sha256,
                from_cache: true,
            });
        }
    }

    let hint_total = (info.asset_size > 0).then_some(info.asset_size);
    on_status(UpdateStatus::Downloading {
        version: version.clone(),
        received_bytes: 0,
        total_bytes: hint_total,
        attempt: 1,
        max_attempts: DownloadRetryPolicy::DEFAULT.max_attempts,
    });

    let downloaded = http_download_to_temp_file(
        &info.asset_url,
        "application/octet-stream, */*",
        Duration::from_secs(300),
        ASSET_MAX_BYTES,
        hint_total,
        route_ctx,
        |received_bytes, total_bytes, attempt, max_attempts| {
            on_status(UpdateStatus::Downloading {
                version: version.clone(),
                received_bytes,
                total_bytes,
                attempt,
                max_attempts,
            });
        },
        cancel,
    )
    .await?;

    on_status(UpdateStatus::Downloading {
        version: version.clone(),
        received_bytes: downloaded.received_bytes,
        total_bytes: Some(downloaded.received_bytes),
        attempt: 1,
        max_attempts: DownloadRetryPolicy::DEFAULT.max_attempts,
    });
    on_status(UpdateStatus::Verifying {
        version: version.clone(),
    });

    ensure!(
        downloaded.sha256_hex.eq_ignore_ascii_case(&expected_sha256),
        "安装包 SHA-256 校验失败：期望 {expected_sha256}，实际 {}",
        downloaded.sha256_hex
    );

    if let Some(dir) = cache_dir {
        let dir_owned = dir.to_path_buf();
        let asset_name = info.asset_name.clone();
        let expected_owned = expected_sha256.clone();
        let src_path = downloaded.file.path().to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = store_verified_cached_archive(&dir_owned, &asset_name, &expected_owned, &src_path);
        })
        .await;
    }

    Ok(VerifiedUpdateArchive {
        file: downloaded.file,
        sha256_hex: expected_sha256,
        from_cache: false,
    })
}

/// Downloads (or reuses verified local cache), verifies SHA-256, extracts and validates the
/// update bundle, and stages it so the UI can safely prompt for unsaved changes before applying.
pub async fn download_and_prepare_update_with_route_and_cache<F>(
    info: &UpdateInfo,
    fallback_route: UpstreamRoute,
    cache_dir: Option<&Path>,
    mut on_status: F,
    cancel: &CancellationToken,
) -> UpdateStatus
where
    F: FnMut(UpdateStatus) + Send,
{
    let mut resolved_info = info.clone();
    let version = resolved_info.latest_version.clone();
    let mut route_ctx = UpdateRouteContext::new(fallback_route);

    let expected_sha256 = match resolve_expected_sha256_with_route(&resolved_info, &mut route_ctx, cancel).await {
        Ok(hash) => hash,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };
    resolved_info.asset_sha256 = Some(expected_sha256.clone());

    if has_prepared_update(&resolved_info) {
        return UpdateStatus::ReadyToInstall {
            info: resolved_info,
            auto_restart: true,
        };
    }

    let archive = match download_or_load_cached_archive_with_route(
        &resolved_info,
        &mut route_ctx,
        cache_dir,
        &mut on_status,
        cancel,
    )
    .await
    {
        Ok(asset) => asset,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };

    on_status(UpdateStatus::Installing {
        version: version.clone(),
    });

    let info_for_stage = resolved_info.clone();
    let prepare_result = tokio::task::spawn_blocking(move || {
        prepare_staged_update_from_file(archive.file, &info_for_stage, &archive.sha256_hex)
    })
    .await
    .map_err(|e| anyhow!("暂存更新任务异常中止：{e}"))
    .and_then(|res| res);

    match prepare_result {
        Ok(prepared) => {
            store_prepared_update(prepared);
            UpdateStatus::ReadyToInstall {
                info: resolved_info,
                auto_restart: true,
            }
        }
        Err(err) => UpdateStatus::Error(err.to_string()),
    }
}

/// Downloads, verifies SHA-256, extracts, swaps, and schedules relaunch.
pub async fn download_and_install_update<F>(
    info: &UpdateInfo,
    on_status: F,
    cancel: &CancellationToken,
) -> UpdateStatus
where
    F: FnMut(UpdateStatus) + Send,
{
    download_and_install_update_with_route(info, UpstreamRoute::Direct, on_status, cancel).await
}

/// Downloads, verifies SHA-256, extracts, swaps, and schedules relaunch using `fallback_route`.
pub async fn download_and_install_update_with_route<F>(
    info: &UpdateInfo,
    fallback_route: UpstreamRoute,
    mut on_status: F,
    cancel: &CancellationToken,
) -> UpdateStatus
where
    F: FnMut(UpdateStatus) + Send,
{
    let prepared_status = download_and_prepare_update_with_route_and_cache(
        info,
        fallback_route,
        None,
        &mut on_status,
        cancel,
    )
    .await;
    match prepared_status {
        UpdateStatus::ReadyToInstall { info, .. } => {
            let version = info.latest_version.clone();
            let apply_result = tokio::task::spawn_blocking(move || apply_prepared_update(&info))
                .await
                .map_err(|e| anyhow!("安装更新任务异常中止：{e}"))
                .and_then(|res| res);
            match apply_result {
                Ok(relaunched) => UpdateStatus::RestartRequired {
                    version,
                    relaunched,
                },
                Err(err) => UpdateStatus::Error(err.to_string()),
            }
        }
        other => other,
    }
}

fn find_named_entry_recursive(root: &Path, name: &str, want_dir: bool) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let file_name = entry.file_name();
        let is_dir = meta.is_dir();
        if file_name.to_str().is_some_and(|s| s == name) && is_dir == want_dir {
            return Some(path);
        }
        if is_dir
            && let Some(found) = find_named_entry_recursive(&path, name, want_dir)
        {
            return Some(found);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn resolve_macos_app_bundle(exe_path: &Path) -> Option<PathBuf> {
    for ancestor in exe_path.ancestors() {
        if ancestor.extension().is_some_and(|ext| ext == "app") && ancestor.is_dir() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn stage_archive_file(archive: NamedTempFile, target: &Path) -> Result<()> {
    if let Err(err) = archive.persist(target) {
        fs::copy(err.file.path(), target).context("复制更新包至临时目录失败")?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn remove_path_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            }
            .with_context(|| format!("清理路径失败：{}", path.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("检查路径失败：{}", path.display())),
    }
}

/// Atomically swaps `src` into `dst` with a sibling backup, restoring the previous
/// target if moving or `verify_and_launch(dst)` fails.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn swap_path_with_rollback<F>(
    src: &Path,
    dst: &Path,
    verify_and_launch: F,
) -> Result<()>
where
    F: FnOnce(&Path) -> Result<()>,
{
    ensure!(src.exists(), "新版本源文件不存在：{}", src.display());
    let parent = dst.parent().context("目标路径缺少父目录")?;
    let file_name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mio");
    let backup = parent.join(format!(".{file_name}.update-backup-{}", std::process::id()));
    remove_path_if_exists(&backup)?;

    let had_dst = dst.exists();
    if had_dst {
        fs::rename(dst, &backup).context("备份旧版本失败")?;
    }
    if let Err(err) = fs::rename(src, dst) {
        if had_dst && backup.exists() {
            let _ = fs::rename(&backup, dst);
        }
        return Err(err).context("替换新版本失败，已恢复原版本");
    }
    if let Err(err) = verify_and_launch(dst) {
        let rollback_err = (|| -> Result<()> {
            remove_path_if_exists(dst)?;
            if had_dst && backup.exists() {
                fs::rename(&backup, dst)?;
            }
            Ok(())
        })()
        .err();
        return match rollback_err {
            Some(re) => {
                Err(err).context(format!("新版本校验或启动失败，回滚旧版本时发生错误：{re}"))
            }
            None => Err(err).context("新版本校验或启动失败，已自动回滚至旧版本"),
        };
    }
    let _ = remove_path_if_exists(&backup);
    Ok(())
}

const UPDATE_ARCHIVE_MAX_ENTRIES: usize = 4096;
const UPDATE_ARCHIVE_MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
const UPDATE_ZIP_MAX_CD_BYTES: usize = 32 * 1024 * 1024;

fn validate_update_archive_entry_path(raw: &str) -> Result<()> {
    ensure!(!raw.is_empty(), "更新包包含空路径条目");
    ensure!(
        !raw.contains('\0') && !raw.contains('\\') && !raw.contains(':'),
        "更新包条目路径包含非法字符：{raw}"
    );
    ensure!(!raw.starts_with('/'), "更新包包含绝对路径条目：{raw}");
    for segment in raw.split('/') {
        ensure!(segment != "..", "更新包包含父目录跳转路径：{raw}");
    }
    Ok(())
}

#[allow(dead_code)]
fn validate_zip_update_archive(path: &Path) -> Result<()> {
    let mut file = fs::File::open(path).context("无法打开待校验 ZIP 更新包")?;
    let file_len = file.metadata()?.len();
    ensure!(file_len >= 22 && file_len <= ASSET_MAX_BYTES as u64, "ZIP 更新包大小异常");
    let tail_len = file_len.min(65_557) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let eocd_pos = (0..=tail.len().saturating_sub(22))
        .rev()
        .find(|&pos| tail[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06])
        .context("ZIP 更新包缺少中央目录结束标记")?;
    let eocd = &tail[eocd_pos..];
    let disk_no = u16::from_le_bytes([eocd[4], eocd[5]]);
    let cd_disk = u16::from_le_bytes([eocd[6], eocd[7]]);
    let entry_count = u16::from_le_bytes([eocd[10], eocd[11]]);
    let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]);
    let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]);
    ensure!(disk_no == 0 && cd_disk == 0, "不支持分卷 ZIP 更新包");
    ensure!(
        entry_count != u16::MAX && cd_size != u32::MAX && cd_offset != u32::MAX,
        "ZIP 更新包超出标准大小范围"
    );
    ensure!(
        (entry_count as usize) <= UPDATE_ARCHIVE_MAX_ENTRIES,
        "ZIP 更新包条目数超过安全上限"
    );
    ensure!(
        (cd_size as usize) <= UPDATE_ZIP_MAX_CD_BYTES,
        "ZIP 更新包中央目录超过安全上限"
    );
    let cd_end = u64::from(cd_offset)
        .checked_add(u64::from(cd_size))
        .context("ZIP 更新包中央目录偏移溢出")?;
    ensure!(cd_end <= file_len, "ZIP 更新包中央目录越界");

    file.seek(SeekFrom::Start(u64::from(cd_offset)))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)?;

    let mut pos = 0usize;
    let mut seen = 0usize;
    let mut total_unpacked = 0u64;
    while pos < cd.len() {
        ensure!(
            pos + 46 <= cd.len() && cd[pos..pos + 4] == [0x50, 0x4b, 0x01, 0x02],
            "ZIP 更新包中央目录条目损坏"
        );
        let version_made_by = u16::from_le_bytes([cd[pos + 4], cd[pos + 5]]);
        let uncompressed_size = u32::from_le_bytes([
            cd[pos + 24],
            cd[pos + 25],
            cd[pos + 26],
            cd[pos + 27],
        ]);
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let ext_attr = u32::from_le_bytes([
            cd[pos + 38],
            cd[pos + 39],
            cd[pos + 40],
            cd[pos + 41],
        ]);
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let next = name_end + extra_len + comment_len;
        ensure!(next <= cd.len(), "ZIP 更新包条目边界越界");
        let name = std::str::from_utf8(&cd[name_start..name_end])
            .context("ZIP 更新包条目名称不是有效 UTF-8")?;
        validate_update_archive_entry_path(name)?;
        if (version_made_by >> 8) == 3 {
            let unix_mode = (ext_attr >> 16) & 0o170000;
            ensure!(
                !matches!(unix_mode, 0o120000 | 0o010000 | 0o020000 | 0o060000),
                "ZIP 更新包包含符号链接或特殊设备条目：{name}"
            );
        }
        total_unpacked = total_unpacked
            .checked_add(u64::from(uncompressed_size))
            .context("ZIP 更新包解压体积溢出")?;
        ensure!(
            total_unpacked <= UPDATE_ARCHIVE_MAX_UNPACKED_BYTES,
            "ZIP 更新包解压总大小超过安全上限"
        );
        seen += 1;
        ensure!(
            seen <= UPDATE_ARCHIVE_MAX_ENTRIES,
            "ZIP 更新包条目数超过安全上限"
        );
        pos = next;
    }
    ensure!(seen == entry_count as usize, "ZIP 更新包条目数与目录声明不一致");
    Ok(())
}

#[allow(dead_code)]
fn validate_targz_update_archive(path: &Path) -> Result<()> {
    let file = fs::File::open(path).context("无法打开待校验 tar.gz 更新包")?;
    let mut gz = flate2::read::GzDecoder::new(file);
    let mut header = [0u8; 512];
    let mut entries = 0usize;
    let mut total_unpacked = 0u64;
    let mut next_long_name: Option<String> = None;
    let mut next_pax_path: Option<String> = None;

    loop {
        let mut read = 0usize;
        while read < 512 {
            let n = gz.read(&mut header[read..])?;
            if n == 0 {
                if read == 0 {
                    return Ok(());
                }
                bail!("tar.gz 更新包头截断");
            }
            read += n;
        }
        if header.iter().all(|&b| b == 0) {
            return Ok(());
        }
        let size_raw = std::str::from_utf8(&header[124..136])
            .context("tar.gz 条目大小编码无效")?
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = if size_raw.is_empty() {
            0u64
        } else {
            u64::from_str_radix(size_raw, 8).context("tar.gz 条目大小无效")?
        };
        let typeflag = header[156];
        let raw_name = {
            let end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
            let name = std::str::from_utf8(&header[..end])
                .context("tar.gz 条目名称不是有效 UTF-8")?;
            let prefix_end = header[345..500]
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(155);
            let prefix = std::str::from_utf8(&header[345..345 + prefix_end])
                .context("tar.gz 条目前缀不是有效 UTF-8")?;
            if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            }
        };
        let padded = size.div_ceil(512).saturating_mul(512);
        match typeflag {
            b'1' | b'2' | b'3' | b'4' | b'6' | b'K' => {
                bail!("tar.gz 更新包包含不允许的链接或特殊文件条目：{raw_name}");
            }
            b'L' => {
                ensure!(size <= 64 * 1024, "tar.gz 长路径头过大");
                let mut buf = vec![0u8; padded as usize];
                gz.read_exact(&mut buf)?;
                let name = std::str::from_utf8(&buf[..size as usize])
                    .context("tar.gz 长路径不是有效 UTF-8")?
                    .trim_end_matches('\0')
                    .to_owned();
                next_long_name = Some(name);
                continue;
            }
            b'x' | b'g' => {
                ensure!(size <= 256 * 1024, "tar.gz PAX 扩展头过大");
                let mut buf = vec![0u8; padded as usize];
                gz.read_exact(&mut buf)?;
                let pax = std::str::from_utf8(&buf[..size as usize])
                    .context("tar.gz PAX 头不是有效 UTF-8")?;
                for line in pax.lines() {
                    if let Some((_, kv)) = line.split_once(' ') {
                        if kv.starts_with("linkpath=") {
                            bail!("tar.gz 更新包 PAX 头包含链接路径");
                        }
                        if let Some(p) = kv.strip_prefix("path=") {
                            ensure!(typeflag == b'x', "tar.gz 更新包不允许全局 PAX path");
                            next_pax_path = Some(p.to_owned());
                        }
                    }
                }
                continue;
            }
            0 | b'0' | b'5' => {
                let effective_name = next_pax_path
                    .take()
                    .or_else(|| next_long_name.take())
                    .unwrap_or(raw_name);
                validate_update_archive_entry_path(&effective_name)?;
                entries += 1;
                ensure!(
                    entries <= UPDATE_ARCHIVE_MAX_ENTRIES,
                    "tar.gz 更新包条目数超过安全上限"
                );
                total_unpacked = total_unpacked
                    .checked_add(size)
                    .context("tar.gz 更新包解压体积溢出")?;
                ensure!(
                    total_unpacked <= UPDATE_ARCHIVE_MAX_UNPACKED_BYTES,
                    "tar.gz 更新包解压总大小超过安全上限"
                );
                let mut remaining = padded;
                let mut sink = [0u8; 8192];
                while remaining > 0 {
                    let want = remaining.min(sink.len() as u64) as usize;
                    gz.read_exact(&mut sink[..want])?;
                    remaining -= want as u64;
                }
            }
            other => {
                bail!("tar.gz 更新包包含未知条目类型 {other}：{raw_name}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn prepare_staged_update_from_file(
    archive: NamedTempFile,
    info: &UpdateInfo,
    sha256_hex: &str,
) -> Result<PreparedUpdate> {
    let current_exe = std::env::current_exe().context("无法定位当前可执行文件路径")?;
    let staging_dir = tempfile::Builder::new()
        .prefix("mio-update-")
        .tempdir()
        .context("无法创建更新临时目录")?;
    let zip_path = staging_dir.path().join("update.zip");
    let extract_dir = staging_dir.path().join("extracted");
    fs::create_dir_all(&extract_dir)?;
    stage_archive_file(archive, &zip_path)?;
    validate_zip_update_archive(&zip_path)?;

    let status = std::process::Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&zip_path)
        .arg(&extract_dir)
        .status()
        .context("无法执行 /usr/bin/ditto 解压更新包")?;
    ensure!(status.success(), "/usr/bin/ditto 解压失败：{status}");
    let _ = fs::remove_file(&zip_path);

    let new_app = find_named_entry_recursive(&extract_dir, "MIO.app", true)
        .context("更新包中缺少 MIO.app")?;
    let new_exe = new_app.join("Contents/MacOS/mio");
    ensure!(
        fs::symlink_metadata(&new_exe)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file()),
        "更新包中的 MIO.app 缺少可执行文件 Contents/MacOS/mio"
    );

    let verify_sig = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(&new_app)
        .status()
        .context("无法调用 /usr/bin/codesign 校验新版本签名")?;
    ensure!(
        verify_sig.success(),
        "新版本 MIO.app 签名校验失败，已终止替换"
    );

    let (src, dst, relaunch, use_open) = if let Some(bundle) = resolve_macos_app_bundle(&current_exe) {
        let relaunch = bundle.clone();
        (new_app, bundle, relaunch, "1")
    } else {
        (new_exe, current_exe.clone(), current_exe, "0")
    };
    let parent = dst.parent().context("无法确定更新目标所在目录")?;
    let probe = tempfile::NamedTempFile::new_in(parent)
        .context("更新目标目录不可写，无法安装更新（请检查权限或应用位置）")?;
    drop(probe);

    let kept_staging = staging_dir.keep();
    Ok(PreparedUpdate {
        version: info.latest_version.clone(),
        asset_name: info.asset_name.clone(),
        sha256_hex: sha256_hex.to_owned(),
        staging_dir: kept_staging,
        platform: PlatformPreparedUpdate::MacOs {
            src,
            dst,
            relaunch,
            use_open,
        },
    })
}

#[cfg(target_os = "macos")]
fn apply_prepared_update_inner(prepared: PreparedUpdate) -> Result<bool> {
    let PlatformPreparedUpdate::MacOs {
        src,
        dst,
        relaunch,
        use_open,
    } = prepared.platform;
    let staging = prepared.staging_dir;
    ensure!(src.exists(), "暂存的更新包已被移除，请重试安装");
    let parent = dst.parent().context("无法确定更新目标所在目录")?;
    let probe = tempfile::NamedTempFile::new_in(parent)
        .context("更新目标目录不可写，无法安装更新（请检查权限或应用位置）")?;
    drop(probe);

    let bak = parent.join(format!(
        ".{}.update-backup.{}",
        dst.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("MIO"),
        std::process::id()
    ));
    let pid = std::process::id().to_string();
    let script = r#"
pid="$1"; src="$2"; dst="$3"; bak="$4"; relaunch="$5"; use_open="$6"; stage="$7"
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 240 ]; do
  sleep 0.25
  i=$((i + 1))
done
if kill -0 "$pid" 2>/dev/null; then
  rm -rf "$stage"
  exit 1
fi
rm -rf "$bak"
if [ -e "$dst" ]; then
  mv "$dst" "$bak" || exit 1
fi
if ! mv "$src" "$dst"; then
  rm -rf "$dst"
  [ -e "$bak" ] && mv "$bak" "$dst"
  rm -rf "$stage"
  exit 1
fi
launch_ok=0
if [ "$use_open" = "1" ]; then
  if open -n "$relaunch"; then
    launch_ok=1
  fi
else
  nohup "$relaunch" >/dev/null 2>&1 &
  child=$!
  sleep 0.5
  if kill -0 "$child" 2>/dev/null; then
    launch_ok=1
  fi
fi
if [ "$launch_ok" != "1" ]; then
  printf 'update launch failed, rolling back %s\n' "$dst" >"$stage/rollback.log" 2>/dev/null || true
  rm -rf "$dst"
  if [ -e "$bak" ]; then
    mv "$bak" "$dst"
    if [ "$use_open" = "1" ]; then
      open -n "$relaunch" || true
    else
      nohup "$relaunch" >/dev/null 2>&1 &
    fi
  fi
  exit 1
fi
rm -rf "$bak" "$stage"
"#;
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("mio-self-update")
        .arg(&pid)
        .arg(&src)
        .arg(&dst)
        .arg(&bak)
        .arg(&relaunch)
        .arg(use_open)
        .arg(&staging)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("无法启动 macOS 自替换升级脚本")?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn prepare_staged_update_from_file(
    archive: NamedTempFile,
    info: &UpdateInfo,
    sha256_hex: &str,
) -> Result<PreparedUpdate> {
    use std::os::unix::fs::PermissionsExt as _;

    let current_exe = std::env::current_exe().context("无法定位当前可执行文件路径")?;
    let staging_dir = tempfile::Builder::new()
        .prefix("mio-update-")
        .tempdir()
        .context("无法创建更新临时目录")?;
    let extract_dir = staging_dir.path().join("extracted");
    fs::create_dir_all(&extract_dir)?;

    validate_targz_update_archive(archive.path())?;
    let tar_bin = ["/usr/bin/tar", "/bin/tar"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .unwrap_or("/usr/bin/tar");
    let status = std::process::Command::new(tar_bin)
        .arg("-xzf")
        .arg(archive.path())
        .arg("-C")
        .arg(&extract_dir)
        .status()
        .context("无法执行 tar 解压更新包")?;
    ensure!(status.success(), "tar 解压更新包失败：{status}");

    let bin_candidate = extract_dir.join("bin/mio");
    let new_bin = fs::symlink_metadata(&bin_candidate)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
        .then_some(bin_candidate)
        .or_else(|| find_named_entry_recursive(&extract_dir, "mio", false))
        .context("更新包中缺少 mio 可执行文件")?;

    let mut perms = fs::metadata(&new_bin)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&new_bin, perms)?;

    let parent = current_exe.parent().context("无法确定可执行文件目录")?;
    let probe = tempfile::NamedTempFile::new_in(parent)
        .context("安装目录不可写，无法安装更新（请确认安装目录具有写权限）")?;
    drop(probe);

    let kept_staging = staging_dir.keep();
    Ok(PreparedUpdate {
        version: info.latest_version.clone(),
        asset_name: info.asset_name.clone(),
        sha256_hex: sha256_hex.to_owned(),
        staging_dir: kept_staging,
        platform: PlatformPreparedUpdate::Linux {
            new_bin,
            current_exe,
        },
    })
}

#[cfg(target_os = "linux")]
fn apply_prepared_update_inner(prepared: PreparedUpdate) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt as _;

    let PlatformPreparedUpdate::Linux {
        new_bin,
        current_exe,
    } = prepared.platform;
    let staging_dir = prepared.staging_dir;
    ensure!(new_bin.is_file(), "暂存的更新二进制已被移除，请重试安装");

    let parent = current_exe.parent().context("无法确定可执行文件目录")?;
    let staged_new = parent.join(".mio-update-new");
    remove_path_if_exists(&staged_new)?;

    fs::copy(&new_bin, &staged_new).context("写入新版二进制失败，请确认安装目录具有写权限")?;
    let mut dst_perms = fs::metadata(&staged_new)?.permissions();
    dst_perms.set_mode(0o755);
    fs::set_permissions(&staged_new, dst_perms)?;

    let swap_res = swap_path_with_rollback(&staged_new, &current_exe, |installed| {
        std::process::Command::new(installed)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("无法重启更新后的 MIO 进程")?;
        Ok(())
    });
    let _ = fs::remove_dir_all(&staging_dir);
    swap_res?;
    Ok(true)
}

#[cfg(target_os = "windows")]
fn prepare_staged_update_from_file(
    archive: NamedTempFile,
    info: &UpdateInfo,
    sha256_hex: &str,
) -> Result<PreparedUpdate> {
    let current_exe = std::env::current_exe().context("无法定位当前可执行文件路径")?;
    let staging_dir = tempfile::Builder::new()
        .prefix("mio-update-")
        .tempdir()
        .context("无法创建更新临时目录")?;
    let zip_path = staging_dir.path().join("update.zip");
    let extract_dir = staging_dir.path().join("extracted");
    fs::create_dir_all(&extract_dir)?;
    stage_archive_file(archive, &zip_path)?;

    validate_zip_update_archive(&zip_path)?;
    let expand_script = staging_dir.path().join("expand.ps1");
    fs::write(
        &expand_script,
        "param([string]$Zip, [string]$Dest)\nExpand-Archive -LiteralPath $Zip -DestinationPath $Dest -Force\n",
    )?;
    let ps_exe = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let status = std::process::Command::new(ps_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&expand_script)
        .arg("-Zip")
        .arg(&zip_path)
        .arg("-Dest")
        .arg(&extract_dir)
        .status()
        .context("无法调用 PowerShell 解压更新包")?;
    ensure!(status.success(), "PowerShell 解压失败：{status}");
    let _ = fs::remove_file(&zip_path);

    let new_exe = find_named_entry_recursive(&extract_dir, "mio.exe", false)
        .context("更新包中缺少 mio.exe")?;
    let parent = current_exe.parent().context("无法确定更新目标所在目录")?;
    let probe = tempfile::NamedTempFile::new_in(parent)
        .context("更新目标目录不可写，无法安装更新（请检查权限或应用位置）")?;
    drop(probe);

    let kept_staging = staging_dir.keep();
    Ok(PreparedUpdate {
        version: info.latest_version.clone(),
        asset_name: info.asset_name.clone(),
        sha256_hex: sha256_hex.to_owned(),
        staging_dir: kept_staging,
        platform: PlatformPreparedUpdate::Windows {
            new_exe,
            current_exe,
        },
    })
}

#[cfg(target_os = "windows")]
fn apply_prepared_update_inner(prepared: PreparedUpdate) -> Result<bool> {
    let PlatformPreparedUpdate::Windows {
        new_exe,
        current_exe,
    } = prepared.platform;
    let staging = prepared.staging_dir;
    ensure!(new_exe.is_file(), "暂存的更新可执行文件已被移除，请重试安装");
    let parent = current_exe.parent().context("无法确定更新目标所在目录")?;
    let bak = parent.join(format!("mio.exe.update-backup-{}", std::process::id()));
    let ps_script = staging.join("apply-update.ps1");
    fs::write(
        &ps_script,
        r#"param([int]$OldPid, [string]$Src, [string]$Dst, [string]$Bak, [string]$Stage)
for ($i = 0; $i -lt 240; $i++) {
    if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 250
}
if (Get-Process -Id $OldPid -ErrorAction SilentlyContinue) {
    Remove-Item -LiteralPath $Stage -Recurse -Force -ErrorAction SilentlyContinue
    exit 1
}
try {
    if (Test-Path -LiteralPath $Bak) {
        Remove-Item -LiteralPath $Bak -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $Dst) {
        Move-Item -LiteralPath $Dst -Destination $Bak -Force
    }
    Move-Item -LiteralPath $Src -Destination $Dst -Force
    Start-Process -FilePath $Dst | Out-Null
    if (Test-Path -LiteralPath $Bak) {
        Remove-Item -LiteralPath $Bak -Force -ErrorAction SilentlyContinue
    }
} catch {
    if (Test-Path -LiteralPath $Bak) {
        if (Test-Path -LiteralPath $Dst) {
            Remove-Item -LiteralPath $Dst -Force -ErrorAction SilentlyContinue
        }
        Move-Item -LiteralPath $Bak -Destination $Dst -Force -ErrorAction SilentlyContinue
        Start-Process -FilePath $Dst -ErrorAction SilentlyContinue | Out-Null
    }
    throw
} finally {
    Remove-Item -LiteralPath $Stage -Recurse -Force -ErrorAction SilentlyContinue
}
"#,
    )?;
    let pid = std::process::id().to_string();
    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&ps_script)
        .args([
            "-OldPid",
            &pid,
            "-Src",
            &new_exe.to_string_lossy(),
            "-Dst",
            &current_exe.to_string_lossy(),
            "-Bak",
            &bak.to_string_lossy(),
            "-Stage",
            &staging.to_string_lossy(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("无法启动 Windows 自替换升级脚本")?;
    Ok(true)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn prepare_staged_update_from_file(
    _archive: NamedTempFile,
    _info: &UpdateInfo,
    _sha256_hex: &str,
) -> Result<PreparedUpdate> {
    bail!("当前操作系统暂不支持自动安装更新")
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn apply_prepared_update_inner(_prepared: PreparedUpdate) -> Result<bool> {
    bail!("当前操作系统暂不支持自动安装更新")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn semver_and_checksums_parsing_behave_accurately() {
        assert!(is_newer_version("0.2.0", "v0.2.1"));
        assert!(is_newer_version("0.2.0", "0.3.0"));
        assert!(is_newer_version("0.2.0-rc.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.3.0", "v0.2.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-beta.1"));

        let sums = format!(
            "# comment\n{}  MIO-v0.3.0-macos-arm64.zip\n{} *dist/MIO-v0.3.0-linux-x86_64.tar.gz\n",
            "A".repeat(64),
            "b".repeat(64)
        );
        assert_eq!(
            parse_sha256_sums(&sums, "MIO-v0.3.0-macos-arm64.zip").as_deref(),
            Some("a".repeat(64).as_str())
        );
        assert_eq!(
            parse_sha256_sums(&sums, "MIO-v0.3.0-linux-x86_64.tar.gz").as_deref(),
            Some("b".repeat(64).as_str())
        );
        assert_eq!(parse_sha256_sums(&sums, "missing.zip"), None);
    }

    #[tokio::test]
    async fn updater_checks_follows_redirects_and_enforces_sha256() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let suffix = current_platform_asset_suffixes()[0];
        let asset_name = format!("MIO-v9.9.9{suffix}");
        let good_payload = b"synthetic-mio-release-archive".to_vec();
        let good_hash = sha256_hex(&good_payload);
        let release_json = serde_json::json!({
            "tag_name": "v9.9.9",
            "html_url": "https://example.invalid/releases/v9.9.9",
            "body": "Bug fixes and polish.",
            "draft": false,
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("{base}/redirect-asset"),
                    "size": good_payload.len(),
                },
                {
                    "name": CHECKSUMS_ASSET_NAME,
                    "browser_download_url": format!("{base}/SHA256SUMS.txt"),
                    "size": 128,
                }
            ]
        })
        .to_string();
        let sums_body = format!("{good_hash}  {asset_name}\n");

        let server_good_payload = good_payload.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let release_json = release_json.clone();
                let sums_body = sums_body.clone();
                let good_payload = server_good_payload.clone();
                let base = base.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, extra_hdr, body): (&str, String, Vec<u8>) = match path {
                        "/latest" => ("200 OK", String::new(), release_json.into_bytes()),
                        "/redirect-asset" => (
                            "302 Found",
                            format!("Location: {base}/real-asset\r\n"),
                            Vec::new(),
                        ),
                        "/real-asset" => ("200 OK", String::new(), good_payload),
                        "/SHA256SUMS.txt" => ("200 OK", String::new(), sums_body.into_bytes()),
                        "/tampered-asset" => ("200 OK", String::new(), b"corrupted".to_vec()),
                        _ => ("404 Not Found", String::new(), b"not found".to_vec()),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra_hdr}Connection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let cancel = CancellationToken::new();
        let status = check_for_updates(&format!("http://{addr}/latest"), "0.2.0", &cancel).await;
        let UpdateStatus::Available(info) = status else {
            panic!("expected Available, got {status:?}");
        };
        assert_eq!(info.latest_version, "9.9.9");
        assert_eq!(info.asset_name, asset_name);
        assert_eq!(info.asset_sha256.as_deref(), Some(good_hash.as_str()));

        let mut route_ctx = UpdateRouteContext::new(UpstreamRoute::Direct);
        let mut progress_updates = Vec::new();
        let downloaded = http_download_to_temp_file(
            &info.asset_url,
            "*/*",
            Duration::from_secs(10),
            ASSET_MAX_BYTES,
            Some(info.asset_size),
            &mut route_ctx,
            |received, total, _, _| progress_updates.push((received, total)),
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(downloaded.received_bytes, good_payload.len() as u64);
        assert_eq!(downloaded.sha256_hex, good_hash);
        assert_eq!(fs::read(downloaded.file.path()).unwrap(), good_payload);
        assert!(!progress_updates.is_empty());
        verify_digest_with_route(&info, &downloaded.sha256_hex, &mut route_ctx, &cancel)
            .await
            .expect("redirected streaming download must pass SHA-256 verification");

        let mut tampered_info = info.clone();
        tampered_info.asset_url = format!("http://{addr}/tampered-asset");
        let tampered_downloaded = http_download_to_temp_file(
            &tampered_info.asset_url,
            "*/*",
            Duration::from_secs(10),
            ASSET_MAX_BYTES,
            None,
            &mut route_ctx,
            |_, _, _, _| {},
            &cancel,
        )
        .await
        .unwrap();
        let err = verify_digest_with_route(
            &tampered_info,
            &tampered_downloaded.sha256_hex,
            &mut route_ctx,
            &cancel,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 校验失败"));

        let oversized_err = http_download_to_temp_file(
            &info.asset_url,
            "*/*",
            Duration::from_secs(10),
            4,
            None,
            &mut route_ctx,
            |_, _, _, _| {},
            &cancel,
        )
        .await
        .err()
        .unwrap();
        assert!(oversized_err.to_string().contains("字节上限"));

        server.abort();
    }

    #[test]
    fn proxy_url_and_scutil_parsing_and_loopback_bypass_work() {
        assert!(matches!(
            parse_proxy_url_to_route("http://127.0.0.1:7897").unwrap(),
            UpstreamRoute::Http(ep) if ep.host == "127.0.0.1" && ep.port == 7897 && ep.credentials.is_none()
        ));
        assert!(matches!(
            parse_proxy_url_to_route("socks5h://user%40a:p%3Ass@10.0.0.2:1081").unwrap(),
            UpstreamRoute::Socks5(ep)
                if ep.host == "10.0.0.2"
                    && ep.port == 1081
                    && ep.credentials.as_ref().is_some_and(|c| c.username == "user@a" && c.password == "p:ss")
        ));
        assert!(parse_proxy_url_to_route("").is_none());

        let local = url::Url::parse("http://127.0.0.1:18080/latest").unwrap();
        assert!(is_loopback_or_no_proxy_with(&local, None));

        let github = url::Url::parse("https://api.github.com/repos/ltlly/MIO/releases/latest").unwrap();
        assert!(!is_loopback_or_no_proxy_with(&github, Some("localhost,10.0.0.0/8,.internal")));
        assert!(is_loopback_or_no_proxy_with(&github, Some("github.com")));
        let lan = url::Url::parse("http://192.168.12.34:8080/pkg.zip").unwrap();
        assert!(is_loopback_or_no_proxy_with(&lan, Some("192.168.0.0/16")));

        let sample_scutil = "\
<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 169.254/16
  }
  HTTPEnable : 1
  HTTPPort : 7897
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7898
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 0
}
";
        assert!(matches!(
            parse_scutil_proxy_output(sample_scutil, true, "api.github.com").unwrap(),
            UpstreamRoute::Http(ep) if ep.host == "127.0.0.1" && ep.port == 7898
        ));
        assert!(matches!(
            parse_scutil_proxy_output(sample_scutil, false, "api.github.com").unwrap(),
            UpstreamRoute::Http(ep) if ep.host == "127.0.0.1" && ep.port == 7897
        ));
        assert!(parse_scutil_proxy_output(sample_scutil, true, "printer.local").is_none());
    }

    #[ignore]
    #[tokio::test]
    async fn live_release_check_and_download_verify() {
        let current = std::env::var("MIO_LIVE_UPDATE_CURRENT_VERSION")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0.2.0".to_owned());
        let cancel = CancellationToken::new();
        let status = check_for_updates(&resolved_api_url(), &current, &cancel).await;
        let UpdateStatus::Available(info) = status else {
            panic!("expected live update Available over {current}, got {status:?}");
        };
        let mut route_ctx = UpdateRouteContext::new(UpstreamRoute::Direct);
        let downloaded = http_download_to_temp_file(
            &info.asset_url,
            "application/octet-stream, */*",
            Duration::from_secs(120),
            ASSET_MAX_BYTES,
            None,
            &mut route_ctx,
            |_, _, _, _| {},
            &cancel,
        )
        .await
        .expect("downloading live release asset must succeed");
        let actual_sha = verify_digest_with_route(&info, &downloaded.sha256_hex, &mut route_ctx, &cancel)
            .await
            .expect("live release asset must match SHA256SUMS.txt");

        #[cfg(target_os = "macos")]
        {
            let tmp = tempfile::tempdir().unwrap();
            let out_dir = tmp.path().join("extracted");
            fs::create_dir_all(&out_dir).unwrap();
            let status = std::process::Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(downloaded.file.path())
                .arg(&out_dir)
                .status()
                .unwrap();
            assert!(status.success(), "ditto extraction must succeed");
            let app = find_named_entry_recursive(&out_dir, "MIO.app", true)
                .expect("extracted archive must contain MIO.app");
            assert!(app.join("Contents/MacOS/mio").is_file());
            let cs = std::process::Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict"])
                .arg(&app)
                .status()
                .unwrap();
            assert!(cs.success(), "downloaded MIO.app must pass codesign --verify --strict");
        }

        println!(
            "LIVE_UPDATE_OK current={current} latest={} asset={} size={} sha256={actual_sha}",
            info.latest_version,
            info.asset_name,
            downloaded.received_bytes
        );
    }

    #[tokio::test]
    async fn updater_resumes_interrupted_download_with_range_and_verifies_sha256() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
        let expected_hash = sha256_hex(&payload);
        let server_payload = payload.clone();
        let seen_ranges = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let seen_ranges_srv = std::sync::Arc::clone(&seen_ranges);

        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let range_hdr = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .map(str::to_owned);
                seen_ranges_srv.lock().unwrap().push(range_hdr.clone());

                if attempt == 0 {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                        server_payload.len()
                    );
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(&server_payload[..20]).await.unwrap();
                    sock.flush().await.unwrap();
                } else {
                    assert!(
                        range_hdr
                            .as_deref()
                            .is_some_and(|h| h.to_ascii_lowercase().contains("bytes=20-")),
                        "unexpected Range header: {range_hdr:?}"
                    );
                    let tail = &server_payload[20..];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 20-{}/{}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                        server_payload.len() - 1,
                        server_payload.len(),
                        tail.len()
                    );
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(tail).await.unwrap();
                    sock.flush().await.unwrap();
                }
            }
        });

        let mut route_ctx = UpdateRouteContext::new(UpstreamRoute::Direct);
        let cancel = CancellationToken::new();
        let mut events = Vec::new();
        let downloaded = http_download_to_temp_file_with_policy(
            &format!("http://{addr}/asset.zip"),
            "*/*",
            Duration::from_secs(10),
            ASSET_MAX_BYTES,
            Some(payload.len() as u64),
            &mut route_ctx,
            DownloadRetryPolicy {
                max_attempts: 3,
                base_backoff: Duration::from_millis(5),
            },
            &mut |received, total, attempt, max| events.push((received, total, attempt, max)),
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(downloaded.received_bytes, payload.len() as u64);
        assert_eq!(downloaded.sha256_hex, expected_hash);
        assert_eq!(fs::read(downloaded.file.path()).unwrap(), payload);
        assert!(events.iter().any(|(_, _, attempt, _)| *attempt == 2));
        assert_eq!(seen_ranges.lock().unwrap().len(), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn updater_resets_cleanly_when_server_ignores_range_and_returns_200() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = b"full-payload-after-200-fallback".to_vec();
        let expected_hash = sha256_hex(&payload);
        let server_payload = payload.clone();

        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                if attempt == 0 {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        server_payload.len()
                    );
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(&server_payload[..10]).await.unwrap();
                    sock.flush().await.unwrap();
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        server_payload.len()
                    );
                    sock.write_all(head.as_bytes()).await.unwrap();
                    sock.write_all(&server_payload).await.unwrap();
                    sock.flush().await.unwrap();
                }
            }
        });

        let mut route_ctx = UpdateRouteContext::new(UpstreamRoute::Direct);
        let cancel = CancellationToken::new();
        let downloaded = http_download_to_temp_file_with_policy(
            &format!("http://{addr}/fallback.zip"),
            "*/*",
            Duration::from_secs(10),
            ASSET_MAX_BYTES,
            Some(payload.len() as u64),
            &mut route_ctx,
            DownloadRetryPolicy {
                max_attempts: 3,
                base_backoff: Duration::from_millis(5),
            },
            &mut |_, _, _, _| {},
            &cancel,
        )
        .await
        .unwrap();

        assert_eq!(downloaded.received_bytes, payload.len() as u64);
        assert_eq!(downloaded.sha256_hex, expected_hash);
        assert_eq!(fs::read(downloaded.file.path()).unwrap(), payload);
        server.await.unwrap();
    }

    #[test]
    fn updater_swap_path_with_rollback_restores_previous_file_on_launch_failure() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("mio");
        let new_src = dir.path().join("mio-new");
        fs::write(&dst, b"old-binary-v1").unwrap();
        fs::write(&new_src, b"new-binary-v2").unwrap();

        let err = swap_path_with_rollback(&new_src, &dst, |installed| {
            assert_eq!(fs::read(installed).unwrap(), b"new-binary-v2");
            bail!("simulated launch crash")
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("自动回滚"));
        assert_eq!(fs::read(&dst).unwrap(), b"old-binary-v1");

        // Second swap succeeds and removes backup.
        let good_src = dir.path().join("mio-good");
        fs::write(&good_src, b"new-binary-v3").unwrap();
        swap_path_with_rollback(&good_src, &dst, |installed| {
            assert_eq!(fs::read(installed).unwrap(), b"new-binary-v3");
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new-binary-v3");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn updater_reuses_verified_cached_archive_without_redownloading_and_recovers_corrupt_cache() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let suffixes = current_platform_asset_suffixes();
        if suffixes.is_empty() {
            return;
        }
        let asset_name = format!("MIO-v9.9.9-{}", suffixes[0]);
        let payload = b"synthetic-verified-update-archive-payload-v9.9.9".to_vec();
        let expected_sha = sha256_hex(&payload);
        let sums_body = format!("{expected_sha}  {asset_name}\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let release_json = serde_json::json!({
            "tag_name": "v9.9.9",
            "body": "Synthetic release",
            "html_url": format!("http://{addr}/releases/v9.9.9"),
            "draft": false,
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("http://{addr}/download/{asset_name}"),
                    "size": payload.len()
                },
                {
                    "name": CHECKSUMS_ASSET_NAME,
                    "browser_download_url": format!("http://{addr}/download/{CHECKSUMS_ASSET_NAME}"),
                    "size": sums_body.len()
                }
            ]
        })
        .to_string();

        let download_hits = Arc::new(AtomicUsize::new(0));
        let download_hits_srv = Arc::clone(&download_hits);
        let server_payload = payload.clone();
        let server_sums = sums_body.clone();
        let server_release = release_json.clone();
        let asset_path = format!("/download/{asset_name}");
        let sums_path = format!("/download/{CHECKSUMS_ASSET_NAME}");
        let stop = CancellationToken::new();
        let stop_srv = stop.clone();

        let server = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_srv.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((mut sock, _)) = accepted else { break };
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let target = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("");
                        let (content_type, body): (&str, &[u8]) = if target == "/release" {
                            ("application/json", server_release.as_bytes())
                        } else if target == sums_path {
                            ("text/plain", server_sums.as_bytes())
                        } else if target == asset_path {
                            download_hits_srv.fetch_add(1, Ordering::SeqCst);
                            ("application/octet-stream", &server_payload)
                        } else {
                            ("text/plain", b"not found")
                        };
                        let status = if target == "/release" || target == sums_path || target == asset_path {
                            "200 OK"
                        } else {
                            "404 Not Found"
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        let _ = sock.flush().await;
                    }
                }
            }
        });

        let cache_dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let api_url = format!("http://{addr}/release");

        // 1. Initial check finds Available (not yet cached).
        let first_check = check_for_updates_with_route_and_cache(
            &api_url,
            "0.3.14",
            UpstreamRoute::Direct,
            Some(cache_dir.path()),
            &cancel,
        )
        .await;
        let UpdateStatus::Available(info) = first_check else {
            panic!("expected Available before caching, got {first_check:?}");
        };
        assert_eq!(info.asset_sha256.as_deref(), Some(expected_sha.as_str()));

        // 2. First download fetches from server once and populates verified cache.
        let mut route_ctx = UpdateRouteContext::new(UpstreamRoute::Direct);
        let first_dl = download_or_load_cached_archive_with_route(
            &info,
            &mut route_ctx,
            Some(cache_dir.path()),
            |_| {},
            &cancel,
        )
        .await
        .unwrap();
        assert!(!first_dl.from_cache);
        assert_eq!(download_hits.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(first_dl.file.path()).unwrap(), payload);

        // 3. Re-checking updates after an interrupted exit reports ReadyToInstall without downloading.
        let second_check = check_for_updates_with_route_and_cache(
            &api_url,
            "0.3.14",
            UpstreamRoute::Direct,
            Some(cache_dir.path()),
            &cancel,
        )
        .await;
        assert!(
            matches!(
                second_check,
                UpdateStatus::ReadyToInstall {
                    info: ref ready_info,
                    auto_restart: false,
                } if ready_info == &info
            ),
            "re-checking updates with verified cache must return ReadyToInstall(auto_restart=false), got {second_check:?}"
        );

        // 4. Retrying install hits verified local cache with zero network downloads.
        let mut saw_downloading = false;
        let second_dl = download_or_load_cached_archive_with_route(
            &info,
            &mut route_ctx,
            Some(cache_dir.path()),
            |status| {
                if matches!(status, UpdateStatus::Downloading { .. }) {
                    saw_downloading = true;
                }
            },
            &cancel,
        )
        .await
        .unwrap();
        assert!(second_dl.from_cache);
        assert!(!saw_downloading, "cache hit must not emit Downloading");
        assert_eq!(
            download_hits.load(Ordering::SeqCst),
            1,
            "cache hit must not hit the download server again"
        );
        assert_eq!(fs::read(second_dl.file.path()).unwrap(), payload);

        // 5. Corrupting the cached file invalidates it and safely re-downloads.
        let cached_name = sanitized_cache_filename(&info.asset_name, &expected_sha).unwrap();
        fs::write(cache_dir.path().join(&cached_name), b"corrupted-bytes").unwrap();
        let third_dl = download_or_load_cached_archive_with_route(
            &info,
            &mut route_ctx,
            Some(cache_dir.path()),
            |_| {},
            &cancel,
        )
        .await
        .unwrap();
        assert!(!third_dl.from_cache);
        assert_eq!(download_hits.load(Ordering::SeqCst), 2);
        assert_eq!(fs::read(third_dl.file.path()).unwrap(), payload);

        stop.cancel();
        server.await.unwrap();
    }

    #[test]
    fn prepared_update_matches_info_rejects_missing_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let prepared = PreparedUpdate {
            version: "9.9.9".into(),
            asset_name: "MIO-v9.9.9-macos-arm64.zip".into(),
            sha256_hex: "a".repeat(64),
            staging_dir: dir.path().to_path_buf(),
            #[cfg(target_os = "macos")]
            platform: PlatformPreparedUpdate::MacOs {
                src: dir.path().join("MIO.app"),
                dst: dir.path().join("dst"),
                relaunch: dir.path().join("dst"),
                use_open: "1",
            },
            #[cfg(target_os = "linux")]
            platform: PlatformPreparedUpdate::Linux {
                new_bin: dir.path().join("mio"),
                current_exe: dir.path().join("cur"),
            },
            #[cfg(target_os = "windows")]
            platform: PlatformPreparedUpdate::Windows {
                new_exe: dir.path().join("mio.exe"),
                current_exe: dir.path().join("cur.exe"),
            },
            #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
            platform: PlatformPreparedUpdate::Unsupported,
        };
        let mut info = UpdateInfo {
            current_version: "0.3.16".into(),
            latest_version: "9.9.9".into(),
            tag_name: "v9.9.9".into(),
            release_notes: String::new(),
            html_url: String::new(),
            asset_name: "MIO-v9.9.9-macos-arm64.zip".into(),
            asset_url: String::new(),
            checksums_url: None,
            asset_sha256: None,
            asset_size: 100,
        };
        assert!(!prepared.matches_info(&info));
        info.asset_sha256 = Some("A".repeat(64));
        assert!(prepared.matches_info(&info));
    }

    #[test]
    fn update_archive_validators_reject_traversal_and_symlinks() {
        fn build_single_entry_zip(name: &str, unix_mode: u32) -> Vec<u8> {
            let name_bytes = name.as_bytes();
            let mut out = Vec::new();
            // Local file header
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            let cd_offset = out.len() as u32;
            // Central directory header
            out.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            out.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes()); // Unix
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra_len
            out.extend_from_slice(&0u16.to_le_bytes()); // comment_len
            out.extend_from_slice(&0u16.to_le_bytes()); // disk_start
            out.extend_from_slice(&0u16.to_le_bytes()); // internal_attr
            out.extend_from_slice(&(unix_mode << 16).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(name_bytes);
            let cd_size = (out.len() as u32) - cd_offset;
            // EOCD
            out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out
        }

        let dir = tempfile::tempdir().unwrap();
        let ok_zip = dir.path().join("ok.zip");
        fs::write(&ok_zip, build_single_entry_zip("MIO.app/Contents/MacOS/mio", 0o100755)).unwrap();
        validate_zip_update_archive(&ok_zip).unwrap();

        let slip_zip = dir.path().join("slip.zip");
        fs::write(&slip_zip, build_single_entry_zip("../escape", 0o100644)).unwrap();
        assert!(validate_zip_update_archive(&slip_zip).is_err());

        let sym_zip = dir.path().join("sym.zip");
        fs::write(&sym_zip, build_single_entry_zip("MIO.app/link", 0o120777)).unwrap();
        assert!(validate_zip_update_archive(&sym_zip).is_err());

        fn build_single_entry_targz(name: &str, typeflag: u8) -> Vec<u8> {
            let mut tar = vec![0u8; 1536];
            let nb = name.as_bytes();
            tar[..nb.len()].copy_from_slice(nb);
            tar[100..107].copy_from_slice(b"0000755");
            tar[124..135].copy_from_slice(b"00000000000");
            tar[156] = typeflag;
            tar[257..263].copy_from_slice(b"ustar\0");
            tar[263..265].copy_from_slice(b"00");
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            enc.write_all(&tar).unwrap();
            enc.finish().unwrap()
        }

        let ok_tgz = dir.path().join("ok.tar.gz");
        fs::write(&ok_tgz, build_single_entry_targz("bin/mio", b'0')).unwrap();
        validate_targz_update_archive(&ok_tgz).unwrap();

        let slip_tgz = dir.path().join("slip.tar.gz");
        fs::write(&slip_tgz, build_single_entry_targz("../evil", b'0')).unwrap();
        assert!(validate_targz_update_archive(&slip_tgz).is_err());

        let sym_tgz = dir.path().join("sym.tar.gz");
        fs::write(&sym_tgz, build_single_entry_targz("bin/link", b'2')).unwrap();
        assert!(validate_targz_update_archive(&sym_tgz).is_err());
    }
}
