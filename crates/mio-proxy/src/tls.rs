use crate::ProxyError;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rama::crypto::{
    cert::{
        CertificateAuthorityData, CertificateIdentity, CertificateSubject, SelfSignedCaConfig,
    },
    dep::{
        rcgen,
        x509_parser::{self, extensions::GeneralName},
    },
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
};
use rama::net::address::Host;
use rama::tls::{
    KeyLogIntent, ProtocolVersion,
    client::{ServerVerifyMode, TlsClientConfig},
    rustls::{
        client::RustlsClientConfigExt,
        dep::rustls::{self, ServerConfig},
        server::{DynamicConfigProvider, RustlsServerConfigExt},
    },
    server::TlsServerConfig,
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Mutex, Notify};

const CERTIFICATE_CACHE_LIMIT: usize = 1024;
const CLIENT_TLS_CACHE_LIMIT: usize = 64;
const CERTIFICATE_CACHE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_CUSTOM_CERT_CHAIN_LEN: usize = 16;
const CA_CERT_NOT_BEFORE_SKEW: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const LEAF_CERT_LIFETIME: Duration = Duration::from_secs(180 * 24 * 60 * 60);
const LEAF_CERT_NOT_BEFORE_SKEW: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// RFC 5280 Appendix A.1 `ub-common-name` upper bound (64 characters).
const MAX_COMMON_NAME_LEN: usize = 64;
const CERTIFICATE_CACHE_EXPIRY_MARGIN: Duration = Duration::from_secs(60 * 60);
const CA_FUTURE_CLOCK_SKEW_TOLERANCE: Duration = Duration::from_secs(5 * 60);
const AUTO_CA_CLIENT_CACHE_LIMIT: usize = 256;
const AUTO_CA_HOST_CACHE_LIMIT: usize = 512;
const AUTO_CA_EXHAUSTED_COOLDOWN: Duration = Duration::from_secs(60);
const AUTO_CA_PROMOTE_HOST_THRESHOLD: usize = 2;
const MAX_AUTO_CA_POOL: usize = 64;

pub(crate) fn shared_crypto_provider() -> &'static Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    PROVIDER.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ListenerTlsProtocols {
    #[default]
    Default,
    Tls13Only,
    Tls12Only,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListenerCertMode {
    #[default]
    PerHostCaSigned,
    SelfSigned,
    SpecificHostname(String),
    CustomPem {
        cert_pem: String,
        key_pem: String,
    },
}

impl ListenerCertMode {
    pub fn validate(&self) -> Result<(), ProxyError> {
        match self {
            Self::PerHostCaSigned | Self::SelfSigned => Ok(()),
            Self::SpecificHostname(hostname) => {
                let normalized = crate::route::normalize_host(hostname);
                if normalized.is_empty() {
                    return Err(ProxyError::Tls("固定证书主机名不能为空".into()));
                }
                let host: Host = normalized.parse().map_err(ProxyError::tls)?;
                let _ = CertificateIdentity::try_from_host(&host).map_err(ProxyError::tls)?;
                Ok(())
            }
            Self::CustomPem { cert_pem, key_pem } => {
                let (certs, key) = parse_server_pem_pair(cert_pem, key_pem)?;
                let provider = shared_crypto_provider();
                let certified =
                    rustls::sign::CertifiedKey::from_der(certs, key, provider).map_err(|err| {
                        ProxyError::Tls(format!("监听器自定义 PEM 证书与私钥加载失败：{err}"))
                    })?;
                certified.keys_match().map_err(|err| {
                    ProxyError::Tls(format!("监听器自定义 PEM 证书与私钥不匹配：{err}"))
                })?;
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ListenerTlsOptions {
    pub enable_http2: bool,
    pub protocol_filter: ListenerTlsProtocols,
    pub cert_mode: ListenerCertMode,
}

impl Default for ListenerTlsOptions {
    fn default() -> Self {
        Self {
            enable_http2: true,
            protocol_filter: ListenerTlsProtocols::Default,
            cert_mode: ListenerCertMode::PerHostCaSigned,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObservedCertInfo {
    pub host: String,
    pub port: u16,
    pub subject: String,
    pub issuer: String,
    pub valid_from: String,
    pub valid_to: String,
    pub sans: Vec<String>,
    pub sha256_fingerprint: String,
    pub pem: String,
}

pub fn parse_observed_cert(
    host: &str,
    port: u16,
    leaf_der: &[u8],
) -> Result<ObservedCertInfo, ProxyError> {
    let (remaining, parsed) = x509_parser::parse_x509_certificate(leaf_der)
        .map_err(|err| ProxyError::Tls(format!("上游服务器证书无法解析：{err}")))?;
    if !remaining.is_empty() {
        return Err(ProxyError::Tls("上游服务器证书包含额外尾随字节".into()));
    }
    let subject = parsed.subject().to_string();
    let issuer = parsed.issuer().to_string();
    let validity = parsed.validity();
    let valid_from = validity
        .not_before
        .to_rfc2822()
        .unwrap_or_else(|_| validity.not_before.to_string());
    let valid_to = validity
        .not_after
        .to_rfc2822()
        .unwrap_or_else(|_| validity.not_after.to_string());
    let mut sans = Vec::new();
    if let Ok(Some(san_ext)) = parsed.subject_alternative_name() {
        for name in &san_ext.value.general_names {
            match name {
                GeneralName::DNSName(dns) => sans.push((*dns).to_owned()),
                GeneralName::IPAddress(bytes) => {
                    if let Ok(octets) = <[u8; 4]>::try_from(*bytes) {
                        sans.push(Ipv4Addr::from(octets).to_string());
                    } else if let Ok(octets) = <[u8; 16]>::try_from(*bytes) {
                        sans.push(Ipv6Addr::from(octets).to_string());
                    }
                }
                GeneralName::URI(uri) => sans.push((*uri).to_owned()),
                GeneralName::RFC822Name(mail) => sans.push((*mail).to_owned()),
                _ => {}
            }
        }
    }
    let digest = Sha256::digest(leaf_der);
    let mut sha256_fingerprint = String::with_capacity(digest.len() * 3 - 1);
    for (idx, byte) in digest.iter().enumerate() {
        if idx > 0 {
            sha256_fingerprint.push(':');
        }
        let _ = write!(sha256_fingerprint, "{byte:02X}");
    }
    Ok(ObservedCertInfo {
        host: crate::route::normalize_host(host),
        port,
        subject,
        issuer,
        valid_from,
        valid_to,
        sans,
        sha256_fingerprint,
        pem: der_to_pem(leaf_der, "CERTIFICATE"),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TlsVersion {
    Tls12,
    Tls13,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlsCipherSuiteSpec {
    pub name: &'static str,
    pub protocol: TlsVersion,
}

pub const SUPPORTED_TLS_CIPHER_SUITES: &[TlsCipherSuiteSpec] = &[
    TlsCipherSuiteSpec {
        name: "TLS13_AES_256_GCM_SHA384",
        protocol: TlsVersion::Tls13,
    },
    TlsCipherSuiteSpec {
        name: "TLS13_AES_128_GCM_SHA256",
        protocol: TlsVersion::Tls13,
    },
    TlsCipherSuiteSpec {
        name: "TLS13_CHACHA20_POLY1305_SHA256",
        protocol: TlsVersion::Tls13,
    },
    TlsCipherSuiteSpec {
        name: "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        protocol: TlsVersion::Tls12,
    },
    TlsCipherSuiteSpec {
        name: "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        protocol: TlsVersion::Tls12,
    },
    TlsCipherSuiteSpec {
        name: "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        protocol: TlsVersion::Tls12,
    },
    TlsCipherSuiteSpec {
        name: "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        protocol: TlsVersion::Tls12,
    },
    TlsCipherSuiteSpec {
        name: "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        protocol: TlsVersion::Tls12,
    },
    TlsCipherSuiteSpec {
        name: "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
        protocol: TlsVersion::Tls12,
    },
];

fn resolve_ring_cipher_suite(
    name: &str,
) -> Option<(TlsVersion, rustls::SupportedCipherSuite)> {
    use rustls::crypto::ring::cipher_suite;
    match name {
        "TLS13_AES_256_GCM_SHA384" => {
            Some((TlsVersion::Tls13, cipher_suite::TLS13_AES_256_GCM_SHA384))
        }
        "TLS13_AES_128_GCM_SHA256" => {
            Some((TlsVersion::Tls13, cipher_suite::TLS13_AES_128_GCM_SHA256))
        }
        "TLS13_CHACHA20_POLY1305_SHA256" => Some((
            TlsVersion::Tls13,
            cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        )),
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384" => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        )),
        "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256" => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        )),
        "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256" => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        )),
        "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384" => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        )),
        "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256" => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        )),
        "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256" => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        )),
        _ => None,
    }
}

fn ring_cipher_suite_by_id(id: u16) -> Option<(TlsVersion, rustls::SupportedCipherSuite)> {
    use rustls::crypto::ring::cipher_suite;
    match id {
        0x1301 => Some((TlsVersion::Tls13, cipher_suite::TLS13_AES_128_GCM_SHA256)),
        0x1302 => Some((TlsVersion::Tls13, cipher_suite::TLS13_AES_256_GCM_SHA384)),
        0x1303 => Some((
            TlsVersion::Tls13,
            cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        )),
        0xc02b => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        )),
        0xc02c => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        )),
        0xcca9 => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        )),
        0xc02f => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        )),
        0xc030 => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        )),
        0xcca8 => Some((
            TlsVersion::Tls12,
            cipher_suite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        )),
        _ => None,
    }
}

fn ring_kx_group_by_id(id: u16) -> Option<&'static dyn rustls::crypto::SupportedKxGroup> {
    use rustls::crypto::ring::kx_group;
    match id {
        0x001d => Some(kx_group::X25519),
        0x0017 => Some(kx_group::SECP256R1),
        0x0018 => Some(kx_group::SECP384R1),
        _ => None,
    }
}

/// Relative TLS cipher suite, key-exchange group, and protocol-version preferences
/// observed from the incoming client's `ClientHello`, used to mirror preferences
/// onto outbound upstream TLS handshakes within `rustls + ring`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ClientTlsFingerprintHint {
    pub(crate) cipher_suites: Vec<u16>,
    pub(crate) kx_groups: Vec<u16>,
    pub(crate) offers_tls13: bool,
    pub(crate) offers_tls12: bool,
}

impl ClientTlsFingerprintHint {
    pub(crate) fn from_client_hello(hello: &rustls::server::ClientHello<'_>) -> Option<Self> {
        let mut cipher_suites = Vec::new();
        let mut offers_tls13 = false;
        let mut offers_tls12 = false;
        for suite in hello.cipher_suites() {
            let code = u16::from(*suite);
            if is_grease_u16(code) || matches!(code, 0x00ff | 0x5600) {
                continue;
            }
            if (0x1301..=0x1305).contains(&code) {
                offers_tls13 = true;
            } else {
                offers_tls12 = true;
            }
            if ring_cipher_suite_by_id(code).is_some() && !cipher_suites.contains(&code) {
                cipher_suites.push(code);
            }
        }
        let mut kx_groups = Vec::new();
        if let Some(groups) = hello.named_groups() {
            for group in groups {
                let code = u16::from(*group);
                if ring_kx_group_by_id(code).is_some() && !kx_groups.contains(&code) {
                    kx_groups.push(code);
                }
            }
        }
        if cipher_suites.is_empty() && kx_groups.is_empty() && !offers_tls13 && !offers_tls12 {
            return None;
        }
        Some(Self {
            cipher_suites,
            kx_groups,
            offers_tls13,
            offers_tls12,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UpstreamTlsProtocolMode {
    #[default]
    Default,
    AllSupported,
    Tls12Only,
    Tls13Only,
    Custom,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct UpstreamTlsOptions {
    pub disable_session_resume: bool,
    pub protocol_mode: UpstreamTlsProtocolMode,
    pub tls_min_version: Option<TlsVersion>,
    pub tls_max_version: Option<TlsVersion>,
    pub custom_protocols: Vec<TlsVersion>,
    pub custom_cipher_suites: Vec<String>,
}

impl UpstreamTlsOptions {
    pub fn validate(&self) -> Result<(), ProxyError> {
        let versions = self.resolved_tls_versions()?;
        let _ = self.resolved_cipher_suites(versions.as_deref())?;
        Ok(())
    }

    fn resolved_tls_versions(&self) -> Result<Option<Vec<TlsVersion>>, ProxyError> {
        if let (Some(min), Some(max)) = (self.tls_min_version, self.tls_max_version)
            && min > max
        {
            return Err(ProxyError::Tls("TLS 最低版本不能高于最高版本".into()));
        }
        match self.protocol_mode {
            UpstreamTlsProtocolMode::Tls12Only => Ok(Some(vec![TlsVersion::Tls12])),
            UpstreamTlsProtocolMode::Tls13Only => Ok(Some(vec![TlsVersion::Tls13])),
            UpstreamTlsProtocolMode::Custom => {
                if self.custom_protocols.is_empty() {
                    return Err(ProxyError::Tls("自定义 TLS 至少需启用一个协议版本".into()));
                }
                let mut list = Vec::with_capacity(self.custom_protocols.len());
                for proto in &self.custom_protocols {
                    if !list.contains(proto) {
                        list.push(*proto);
                    }
                }
                if let Some(min) = self.tls_min_version {
                    list.retain(|v| *v >= min);
                }
                if let Some(max) = self.tls_max_version {
                    list.retain(|v| *v <= max);
                }
                if list.is_empty() {
                    return Err(ProxyError::Tls("自定义 TLS 至少需启用一个协议版本".into()));
                }
                Ok(Some(list))
            }
            UpstreamTlsProtocolMode::Default | UpstreamTlsProtocolMode::AllSupported => {
                match (self.tls_min_version, self.tls_max_version) {
                    (Some(TlsVersion::Tls13), _) => Ok(Some(vec![TlsVersion::Tls13])),
                    (_, Some(TlsVersion::Tls12)) => Ok(Some(vec![TlsVersion::Tls12])),
                    (Some(TlsVersion::Tls12), Some(TlsVersion::Tls13))
                    | (Some(TlsVersion::Tls12), None)
                    | (None, Some(TlsVersion::Tls13)) => {
                        Ok(Some(vec![TlsVersion::Tls13, TlsVersion::Tls12]))
                    }
                    (None, None) => Ok(None),
                }
            }
        }
    }

    pub(crate) fn resolved_protocol_versions(
        &self,
    ) -> Result<Option<Vec<ProtocolVersion>>, ProxyError> {
        Ok(self.resolved_tls_versions()?.map(|list| {
            list.into_iter()
                .map(|v| match v {
                    TlsVersion::Tls12 => ProtocolVersion::TLSv1_2,
                    TlsVersion::Tls13 => ProtocolVersion::TLSv1_3,
                })
                .collect()
        }))
    }

    fn resolved_cipher_suites(
        &self,
        enabled_versions: Option<&[TlsVersion]>,
    ) -> Result<Vec<rustls::SupportedCipherSuite>, ProxyError> {
        if self.custom_cipher_suites.is_empty() {
            return Ok(Vec::new());
        }
        let mut suites = Vec::with_capacity(self.custom_cipher_suites.len());
        let mut suite_protocols = Vec::with_capacity(self.custom_cipher_suites.len());
        for raw_name in &self.custom_cipher_suites {
            let trimmed = raw_name.trim();
            let Some((proto, suite)) = resolve_ring_cipher_suite(trimmed) else {
                return Err(ProxyError::Tls(format!("不支持的 TLS 密码套件：{trimmed}")));
            };
            if !suites.contains(&suite) {
                suites.push(suite);
                suite_protocols.push(proto);
            }
        }
        if self.protocol_mode == UpstreamTlsProtocolMode::Custom {
            let active = enabled_versions.unwrap_or(&[TlsVersion::Tls13, TlsVersion::Tls12]);
            let mut compatible = Vec::with_capacity(suites.len());
            for (suite, proto) in suites.into_iter().zip(suite_protocols) {
                if active.contains(&proto) {
                    compatible.push(suite);
                }
            }
            if compatible.is_empty() {
                return Err(ProxyError::Tls(
                    "自定义密码套件与启用的 TLS 协议版本不兼容".into(),
                ));
            }
            return Ok(compatible);
        }
        Ok(suites)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CertCacheKey {
    identity: String,
    enable_http2: bool,
    protocol_filter: ListenerTlsProtocols,
}

struct CachedCertificate {
    key: CertCacheKey,
    issued: Instant,
    not_after: Option<SystemTime>,
    config: Arc<ServerConfig>,
}

struct InFlightCertGuard {
    in_flight: Arc<Mutex<HashMap<CertCacheKey, Arc<Notify>>>>,
    key: Option<CertCacheKey>,
    notify: Arc<Notify>,
}

impl InFlightCertGuard {
    async fn finish(mut self) {
        if let Some(key) = self.key.take() {
            self.in_flight.lock().await.remove(&key);
        }
        self.notify.notify_waiters();
    }
}

impl Drop for InFlightCertGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            if let Ok(mut guard) = self.in_flight.try_lock() {
                guard.remove(&key);
            } else {
                let in_flight = Arc::clone(&self.in_flight);
                let notify = Arc::clone(&self.notify);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        in_flight.lock().await.remove(&key);
                        notify.notify_waiters();
                    });
                    return;
                }
            }
            self.notify.notify_waiters();
        }
    }
}

fn extract_chain_subject_dn_ders(issuer: &CertificateAuthorityData) -> Arc<[Vec<u8>]> {
    let mut dns = Vec::new();
    for cert in issuer.certificate_chain() {
        if let Ok((_, parsed)) = x509_parser::parse_x509_certificate(cert.as_ref()) {
            let raw = parsed.subject().as_raw().to_vec();
            if !raw.is_empty() && !dns.iter().any(|existing| existing == &raw) {
                dns.push(raw);
            }
        }
    }
    Arc::from(dns)
}

/// A private issuing identity. Exporting its public certificate does not trust it.
#[derive(Clone)]
pub struct MitmAuthority {
    issuer: Arc<CertificateAuthorityData>,
    subject_dn_ders: Arc<[Vec<u8>]>,
    cache: Arc<Mutex<VecDeque<CachedCertificate>>>,
    in_flight: Arc<Mutex<HashMap<CertCacheKey, Arc<Notify>>>>,
}

impl std::fmt::Debug for MitmAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MitmAuthority").finish_non_exhaustive()
    }
}

impl MitmAuthority {
    /// Performs key generation; call from a blocking task, never the UI thread.
    pub fn generate() -> Result<Self, ProxyError> {
        let mut validity = SelfSignedCaConfig::default().validity;
        validity.not_before_skew = CA_CERT_NOT_BEFORE_SKEW;
        let config = SelfSignedCaConfig {
            subject: CertificateSubject {
                organisation_name: Some("MIO local interception".into()),
                common_name: Some("MIO local CA".into()),
            },
            validity,
            ..SelfSignedCaConfig::default()
        };
        let issuer = CertificateAuthorityData::generate(config).map_err(ProxyError::tls)?;
        let subject_dn_ders = extract_chain_subject_dn_ders(&issuer);
        Ok(Self {
            issuer: Arc::new(issuer),
            subject_dn_ders,
            cache: Arc::new(Mutex::new(VecDeque::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn from_der(certificate: Vec<u8>, private_key: Vec<u8>) -> Result<Self, ProxyError> {
        Self::from_der_chain(vec![certificate], private_key)
    }

    pub fn from_der_chain(
        certificates: Vec<Vec<u8>>,
        private_key: Vec<u8>,
    ) -> Result<Self, ProxyError> {
        if certificates.is_empty() {
            return Err(ProxyError::Tls("CA 证书链不能为空".into()));
        }
        if certificates.len() > MAX_CUSTOM_CERT_CHAIN_LEN {
            return Err(ProxyError::Tls(format!(
                "CA 证书链超过 {MAX_CUSTOM_CERT_CHAIN_LEN} 张上限"
            )));
        }
        let certs: Vec<CertificateDer<'static>> =
            certificates.into_iter().map(CertificateDer::from).collect();
        let private_key = PrivateKeyDer::try_from(private_key).map_err(ProxyError::tls)?;
        let issuer =
            CertificateAuthorityData::try_new(certs, private_key).map_err(ProxyError::tls)?;
        let subject_dn_ders = extract_chain_subject_dn_ders(&issuer);
        Ok(Self {
            issuer: Arc::new(issuer),
            subject_dn_ders,
            cache: Arc::new(Mutex::new(VecDeque::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Imports an issuing CA certificate (or issuer-first chain) and private key from PEM strings.
    /// If `key_pem` is blank, the private key is searched inside `cert_pem`.
    pub fn from_pem_pair(cert_pem: &str, key_pem: &str) -> Result<Self, ProxyError> {
        let (certs, key) = parse_server_pem_pair(cert_pem, key_pem)?;
        let issuer = CertificateAuthorityData::try_new(certs, key).map_err(ProxyError::tls)?;
        let subject_dn_ders = extract_chain_subject_dn_ders(&issuer);
        let authority = Self {
            issuer: Arc::new(issuer),
            subject_dn_ders,
            cache: Arc::new(Mutex::new(VecDeque::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        };
        // Verify up front that this CA can actually mint and sign a valid leaf whose Issuer DN
        // matches the CA Subject DN (catches expired CAs, unsupported keys, and RDN mismatches).
        let _ = authority.issue_leaf_chain_der("localhost")?;
        Ok(authority)
    }

    pub(crate) fn matches_chain(&self, other: &Self) -> bool {
        let a = self.issuer.certificate_chain();
        let b = other.issuer.certificate_chain();
        a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.as_ref() == y.as_ref())
    }

    pub(crate) fn subject_dn_ders(&self) -> &[Vec<u8>] {
        &self.subject_dn_ders
    }

    pub fn certificate_der(&self) -> Vec<u8> {
        self.issuer.certificate_chain()[0].as_ref().to_vec()
    }

    pub fn certificate_chain_der(&self) -> Vec<Vec<u8>> {
        self.issuer
            .certificate_chain()
            .iter()
            .map(|cert| cert.as_ref().to_vec())
            .collect()
    }

    /// Issue the per-host TLS certificate chain presented to clients under this CA
    /// (omitting trailing self-signed root anchors per RFC 8446 §4.4.2) and
    /// cryptographically verify every signature link from the leaf up to the top
    /// embedded CA certificate.
    pub fn issue_leaf_chain_der(&self, host: &str) -> Result<Vec<Vec<u8>>, ProxyError> {
        let normalized = crate::route::normalize_host(host);
        let (chain, _) = issue_ca_signed_leaf(&self.issuer, &normalized)?;
        let verification_chain: Vec<&[u8]> = std::iter::once(chain[0].as_ref())
            .chain(self.issuer.certificate_chain().iter().map(AsRef::as_ref))
            .collect();
        for pair in verification_chain.windows(2) {
            let (_, child) = x509_parser::parse_x509_certificate(pair[0])
                .map_err(|error| ProxyError::Tls(format!("签发证书解析失败：{error}")))?;
            let (_, parent) = x509_parser::parse_x509_certificate(pair[1])
                .map_err(|error| ProxyError::Tls(format!("上级 CA 证书解析失败：{error}")))?;
            if child.issuer() != parent.subject() {
                return Err(ProxyError::Tls("签发证书链 issuer/subject 不匹配".into()));
            }
            child
                .verify_signature(Some(parent.public_key()))
                .map_err(|error| ProxyError::Tls(format!("签发证书链签名校验失败：{error}")))?;
        }
        Ok(chain.into_iter().map(|cert| cert.as_ref().to_vec()).collect())
    }

    pub fn certificate_pem(&self) -> String {
        der_to_pem(&self.certificate_der(), "CERTIFICATE")
    }

    /// Sensitive: the caller must keep this in a private, mode-0600 local file.
    pub fn private_key_der(&self) -> Vec<u8> {
        self.issuer.private_key().secret_der().to_vec()
    }

    /// Sensitive: PEM representation of the CA private key.
    pub fn private_key_pem(&self) -> String {
        let label = match self.issuer.private_key() {
            PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
            PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
            PrivateKeyDer::Pkcs8(_) => "PRIVATE KEY",
            _ => "PRIVATE KEY",
        };
        der_to_pem(self.issuer.private_key().secret_der(), label)
    }

    pub async fn clear_cache(&self) {
        self.cache.lock().await.clear();
    }

    pub fn spki_sha256_base64(&self) -> Result<String, ProxyError> {
        let cert_der = self.certificate_der();
        let (remaining, parsed) = x509_parser::parse_x509_certificate(&cert_der)
            .map_err(|error| ProxyError::Tls(format!("CA 证书 SPKI 无法解析：{error}")))?;
        if !remaining.is_empty() {
            return Err(ProxyError::Tls("CA 证书包含额外尾随字节".into()));
        }
        let digest = Sha256::digest(parsed.public_key().raw);
        Ok(STANDARD.encode(digest))
    }

    pub(crate) async fn resolve_rustls_server_config(
        &self,
        host: &str,
        options: &ListenerTlsOptions,
    ) -> Result<Arc<ServerConfig>, ProxyError> {
        let name = crate::route::normalize_host(host);
        let cache_identity = match &options.cert_mode {
            ListenerCertMode::PerHostCaSigned => format!("ca:{name}"),
            ListenerCertMode::SelfSigned => {
                let effective = if name.is_empty() { "localhost" } else { &name };
                format!("self:{effective}")
            }
            ListenerCertMode::SpecificHostname(specific) => {
                let normalized = crate::route::normalize_host(specific);
                if normalized.is_empty() {
                    return Err(ProxyError::Tls("固定证书主机名不能为空".into()));
                }
                format!("fixed:{normalized}")
            }
            ListenerCertMode::CustomPem { cert_pem, key_pem } => {
                let mut hasher = Sha256::new();
                hasher.update(cert_pem.as_bytes());
                hasher.update(b"\0");
                hasher.update(key_pem.as_bytes());
                let digest = hasher.finalize();
                format!("pem:{}", STANDARD.encode(digest))
            }
        };
        let cache_key = CertCacheKey {
            identity: cache_identity,
            enable_http2: options.enable_http2,
            protocol_filter: options.protocol_filter,
        };
        let is_entry_fresh = |entry: &CachedCertificate, now_mono: Instant, now_wall: SystemTime| {
            now_mono.saturating_duration_since(entry.issued) < CERTIFICATE_CACHE_LIFETIME
                && entry.not_after.is_none_or(|exp| {
                    now_wall
                        .checked_add(CERTIFICATE_CACHE_EXPIRY_MARGIN)
                        .is_some_and(|cutoff| cutoff < exp)
                })
        };
        let in_flight_guard = loop {
            {
                let now_mono = Instant::now();
                let now_wall = SystemTime::now();
                let mut cache = self.cache.lock().await;
                cache.retain(|entry| is_entry_fresh(entry, now_mono, now_wall));
                if let Some(index) = cache.iter().position(|entry| entry.key == cache_key) {
                    let entry = cache.remove(index).expect("position came from this cache");
                    let config = entry.config.clone();
                    cache.push_back(entry);
                    return Ok(config);
                }
            }
            let waiter = {
                let mut in_flight = self.in_flight.lock().await;
                if let Some(existing) = in_flight.get(&cache_key) {
                    Some(Arc::clone(existing))
                } else {
                    let notify = Arc::new(Notify::new());
                    in_flight.insert(cache_key.clone(), Arc::clone(&notify));
                    break InFlightCertGuard {
                        in_flight: Arc::clone(&self.in_flight),
                        key: Some(cache_key.clone()),
                        notify,
                    };
                }
            };
            if let Some(notify) = waiter {
                notify.notified().await;
            }
        };

        let issuer = self.issuer.clone();
        let cert_mode = options.cert_mode.clone();
        let enable_http2 = options.enable_http2;
        let protocol_filter = options.protocol_filter;
        let name_for_signing = name.clone();
        let minted = tokio::task::spawn_blocking(move || {
            let (chain, key) = match cert_mode {
                ListenerCertMode::PerHostCaSigned => {
                    issue_ca_signed_leaf(&issuer, &name_for_signing)?
                }
                ListenerCertMode::SelfSigned => {
                    let effective = if name_for_signing.is_empty() {
                        "localhost"
                    } else {
                        &name_for_signing
                    };
                    issue_self_signed_leaf(effective)?
                }
                ListenerCertMode::SpecificHostname(specific) => {
                    let normalized = crate::route::normalize_host(&specific);
                    issue_ca_signed_leaf(&issuer, &normalized)?
                }
                ListenerCertMode::CustomPem { cert_pem, key_pem } => {
                    parse_server_pem_pair(&cert_pem, &key_pem)?
                }
            };
            let not_after = chain
                .first()
                .and_then(|leaf| cert_not_after_system_time(leaf.as_ref()));
            let config = build_rustls_server_config(chain, key, enable_http2, protocol_filter)?;
            Ok::<_, ProxyError>((config, not_after))
        })
        .await
        .map_err(|error| ProxyError::Tls(error.to_string()));
        let (config, not_after) = match minted {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => {
                in_flight_guard.finish().await;
                return Err(error);
            }
            Err(error) => {
                in_flight_guard.finish().await;
                return Err(error);
            }
        };

        let resolved = {
            let now_mono = Instant::now();
            let now_wall = SystemTime::now();
            let mut cache = self.cache.lock().await;
            cache.retain(|entry| is_entry_fresh(entry, now_mono, now_wall));
            if let Some(index) = cache.iter().position(|entry| entry.key == cache_key) {
                let entry = cache.remove(index).expect("position came from this cache");
                let existing = entry.config.clone();
                cache.push_back(entry);
                existing
            } else {
                while cache.len() >= CERTIFICATE_CACHE_LIMIT {
                    cache.pop_front();
                }
                cache.push_back(CachedCertificate {
                    key: cache_key,
                    issued: now_mono,
                    not_after,
                    config: config.clone(),
                });
                config
            }
        };
        in_flight_guard.finish().await;
        Ok(resolved)
    }
}

pub(crate) fn append_pem_block_b64(out: &mut String, label: &str, b64: &str) {
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
}

pub(crate) fn der_to_pem(der: &[u8], label: &str) -> String {
    let encoded = STANDARD.encode(der);
    let mut pem = String::with_capacity(encoded.len() + label.len() * 2 + 48);
    append_pem_block_b64(&mut pem, label, &encoded);
    pem
}

pub(crate) fn parse_pem_cert_chain_and_key(
    cert_pem: &[u8],
    key_pem: &[u8],
    max_chain_len: usize,
    subject_label: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), ProxyError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| ProxyError::Tls(format!("{subject_label} PEM 证书解析失败：{err}")))?;
    if certs.is_empty() {
        return Err(ProxyError::Tls(format!("未找到 {subject_label} PEM 证书")));
    }
    if certs.len() > max_chain_len {
        return Err(ProxyError::Tls(format!(
            "{subject_label}证书链超过 {max_chain_len} 张上限"
        )));
    }
    let mut keys: Vec<PrivateKeyDer<'static>> = PrivateKeyDer::pem_slice_iter(key_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| ProxyError::Tls(format!("{subject_label} PEM 私钥解析失败：{err}")))?;
    if keys.is_empty() {
        return Err(ProxyError::Tls(format!(
            "未找到受支持的未加密 {subject_label} PEM 私钥"
        )));
    }
    if keys.len() > 1 {
        return Err(ProxyError::Tls(format!(
            "{subject_label}证书材料包含多把私钥，请仅提供一把私钥"
        )));
    }
    Ok((certs, keys.pop().expect("checked single key")))
}

fn parse_server_pem_pair(
    cert_pem: &str,
    key_pem: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), ProxyError> {
    let cert_bytes = cert_pem.as_bytes();
    let key_bytes = if key_pem.trim().is_empty() {
        cert_bytes
    } else {
        key_pem.as_bytes()
    };
    parse_pem_cert_chain_and_key(cert_bytes, key_bytes, MAX_CUSTOM_CERT_CHAIN_LEN, "服务端")
}

fn build_leaf_cert_params(normalized_host: &str) -> Result<rcgen::CertificateParams, ProxyError> {
    let host: Host = normalized_host.parse().map_err(ProxyError::tls)?;
    let identity = CertificateIdentity::try_from_host(&host).map_err(ProxyError::tls)?;
    let (san, common_name) = match &identity {
        CertificateIdentity::Dns(domain) => {
            let dns = domain.as_str();
            let san = rcgen::SanType::DnsName(dns.try_into().map_err(ProxyError::tls)?);
            let cn = (dns.len() <= MAX_COMMON_NAME_LEN).then(|| dns.to_owned());
            (san, cn)
        }
        CertificateIdentity::Ip(ip) => {
            let ip_str = ip.to_string();
            let cn = (ip_str.len() <= MAX_COMMON_NAME_LEN).then_some(ip_str);
            (rcgen::SanType::IpAddress(*ip), cn)
        }
    };

    let mut params = rcgen::CertificateParams::new(Vec::new()).map_err(ProxyError::tls)?;
    // Keep leaf Subject clean: set CN for hosts within RFC 5280's 64-char limit,
    // never inherit the issuing CA's Organization (O=). For longer hostnames the
    // empty Subject causes rcgen to mark SAN critical per RFC 5280 §4.1.2.6.
    params.distinguished_name = rcgen::DistinguishedName::new();
    if let Some(cn) = common_name {
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
    }
    params.subject_alt_names = vec![san];
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];

    let now = SystemTime::now();
    let not_before = now
        .checked_sub(LEAF_CERT_NOT_BEFORE_SKEW)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let not_after = not_before
        .checked_add(LEAF_CERT_LIFETIME)
        .ok_or_else(|| ProxyError::Tls("叶子证书有效期超出时间戳范围".into()))?;
    params.not_before = not_before.into();
    params.not_after = not_after.into();
    Ok(params)
}

fn is_self_signed_root_cert(cert_der: &[u8]) -> bool {
    let Ok((remaining, cert)) = x509_parser::parse_x509_certificate(cert_der) else {
        return false;
    };
    if !remaining.is_empty() || !cert.is_ca() || cert.subject() != cert.issuer() {
        return false;
    }
    match cert.verify_signature(Some(cert.public_key())) {
        Ok(()) => true,
        Err(x509_parser::error::X509Error::SignatureUnsupportedAlgorithm) => {
            use x509_parser::extensions::ParsedExtension;

            let mut aki = None;
            let mut ski = None;
            for ext in cert.iter_extensions() {
                match ext.parsed_extension() {
                    ParsedExtension::AuthorityKeyIdentifier(ext_aki) => {
                        aki = ext_aki.key_identifier.as_ref().map(|id| id.0);
                    }
                    ParsedExtension::SubjectKeyIdentifier(ext_ski) => {
                        ski = Some(ext_ski.0);
                    }
                    _ => {}
                }
            }
            match (aki, ski) {
                (Some(aki), Some(ski)) => aki == ski,
                _ => false,
            }
        }
        Err(_) => false,
    }
}

/// Returns the issuer certificates to send in a TLS `Certificate` message,
/// omitting any trailing self-signed trust-anchor root per RFC 8446 §4.4.2.
fn presented_issuer_chain<'a>(
    ca_chain: &'a [CertificateDer<'static>],
) -> &'a [CertificateDer<'static>] {
    let mut end = ca_chain.len();
    while end > 0 && is_self_signed_root_cert(ca_chain[end - 1].as_ref()) {
        end -= 1;
    }
    &ca_chain[..end]
}

fn issue_self_signed_leaf(
    normalized_host: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), ProxyError> {
    let params = build_leaf_cert_params(normalized_host)?;
    let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(ProxyError::tls)?;
    let cert = params.self_signed(&leaf_key).map_err(ProxyError::tls)?;
    Ok((
        vec![CertificateDer::from(cert)],
        PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    ))
}

fn issue_ca_signed_leaf(
    issuer: &CertificateAuthorityData,
    normalized_host: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), ProxyError> {
    let ca_chain = issuer.certificate_chain();
    let issuer_cert = ca_chain
        .first()
        .ok_or_else(|| ProxyError::Tls("CA 证书链不能为空".into()))?;

    let mut params = build_leaf_cert_params(normalized_host)?;
    let (_, parsed_ca) = x509_parser::parse_x509_certificate(issuer_cert.as_ref())
        .map_err(|error| ProxyError::Tls(format!("CA 证书解析失败：{error}")))?;
    let ca_not_before = parsed_ca.validity().not_before.to_datetime();
    let ca_not_after = parsed_ca.validity().not_after.to_datetime();
    let now_wall = SystemTime::now();
    let future_cutoff = now_wall
        .checked_add(CA_FUTURE_CLOCK_SKEW_TOLERANCE)
        .unwrap_or(now_wall);
    if ca_not_after <= now_wall {
        return Err(ProxyError::Tls("CA 证书已过期，无法签发叶子证书".into()));
    }
    if ca_not_before > future_cutoff {
        return Err(ProxyError::Tls("CA 证书尚未生效，无法签发叶子证书".into()));
    }
    params.not_before = params.not_before.max(ca_not_before);
    params.not_after = params.not_after.min(ca_not_after);
    if params.not_before >= params.not_after {
        return Err(ProxyError::Tls("CA 证书有效期无法覆盖签发叶子证书".into()));
    }
    params.use_authority_key_identifier_extension = true;

    let issuer_key = rcgen::KeyPair::try_from(issuer.private_key()).map_err(ProxyError::tls)?;
    let rcgen_issuer =
        rcgen::Issuer::from_ca_cert_der(issuer_cert, issuer_key).map_err(ProxyError::tls)?;
    let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(ProxyError::tls)?;
    let leaf = params
        .signed_by(&leaf_key, &rcgen_issuer)
        .map_err(ProxyError::tls)?;

    let presented_ca_certs = presented_issuer_chain(ca_chain);
    let mut chain = Vec::with_capacity(1 + presented_ca_certs.len());
    chain.push(CertificateDer::from(leaf));
    for ca_cert in presented_ca_certs {
        if !chain
            .iter()
            .any(|existing| existing.as_ref() == ca_cert.as_ref())
        {
            chain.push(ca_cert.clone());
        }
    }
    Ok((
        chain,
        PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
    ))
}

fn cert_not_after_system_time(cert_der: &[u8]) -> Option<SystemTime> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert_der).ok()?;
    let ts = cert.validity().not_after.timestamp();
    u64::try_from(ts)
        .ok()
        .and_then(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
}

fn build_rustls_server_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    enable_http2: bool,
    protocol_filter: ListenerTlsProtocols,
) -> Result<Arc<ServerConfig>, ProxyError> {
    let provider = Arc::clone(shared_crypto_provider());
    let builder = ServerConfig::builder_with_provider(provider);
    let builder = match protocol_filter {
        ListenerTlsProtocols::Default => builder.with_safe_default_protocol_versions(),
        ListenerTlsProtocols::Tls13Only => builder.with_protocol_versions(&[&rustls::version::TLS13]),
        ListenerTlsProtocols::Tls12Only => builder.with_protocol_versions(&[&rustls::version::TLS12]),
    }
    .map_err(ProxyError::tls)?;
    let mut config = builder
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(ProxyError::tls)?;
    config.alpn_protocols = if enable_http2 {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Ok(Arc::new(config))
}

#[inline]
fn is_grease_u16(value: u16) -> bool {
    (value & 0x0f0f) == 0x0a0a && (value >> 8) == (value & 0xff)
}

#[inline]
fn all_candidates_mask(len: usize) -> u64 {
    if len >= 64 {
        u64::MAX
    } else if len == 0 {
        0
    } else {
        (1u64 << len) - 1
    }
}

fn client_hello_profile_hash(hello: &rustls::server::ClientHello<'_>) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"cs:");
    for suite in hello.cipher_suites() {
        let raw = u16::from(*suite);
        if !is_grease_u16(raw) {
            hasher.update(raw.to_be_bytes());
        }
    }
    hasher.update(b"|ss:");
    for scheme in hello.signature_schemes() {
        let raw = u16::from(*scheme);
        if !is_grease_u16(raw) {
            hasher.update(raw.to_be_bytes());
        }
    }
    hasher.update(b"|ng:");
    if let Some(groups) = hello.named_groups() {
        for group in groups {
            let raw = u16::from(*group);
            if !is_grease_u16(raw) {
                hasher.update(raw.to_be_bytes());
            }
        }
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn match_certificate_authorities_hint(
    authorities: &[MitmAuthority],
    hello: &rustls::server::ClientHello<'_>,
) -> Option<usize> {
    let advertised = hello.certificate_authorities()?;
    if advertised.is_empty() {
        return None;
    }
    for (idx, ca) in authorities.iter().enumerate() {
        let dns = ca.subject_dn_ders();
        if advertised
            .iter()
            .any(|hint| dns.iter().any(|dn| dn.as_slice() == hint.as_ref()))
        {
            return Some(idx);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ClientCaKey {
    peer_ip: IpAddr,
    tls_profile_hash: [u8; 16],
}

#[derive(Clone, Debug)]
pub(crate) struct SelectedCaAttempt {
    pub(crate) generation: u64,
    pub(crate) client_key: ClientCaKey,
    pub(crate) target_host: String,
    pub(crate) candidate_index: usize,
    pub(crate) candidate_count: usize,
}

#[derive(Clone, Debug, Default)]
struct ClientCaEntry {
    verified_idx: Option<usize>,
    rejected_mask: u64,
    exhausted_at: Option<Instant>,
    host_switch_votes: Vec<(String, usize)>,
}

#[derive(Clone, Debug, Default)]
struct HostCaEntry {
    verified_idx: Option<usize>,
    rejected_mask: u64,
    exhausted_at: Option<Instant>,
}

#[derive(Debug)]
struct AutoCaSelectorState {
    generation: u64,
    clients: VecDeque<(ClientCaKey, ClientCaEntry)>,
    hosts: VecDeque<((ClientCaKey, String), HostCaEntry)>,
}

impl AutoCaSelectorState {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            clients: VecDeque::new(),
            hosts: VecDeque::new(),
        }
    }

    fn get_client_mut(&mut self, key: ClientCaKey) -> Option<&mut ClientCaEntry> {
        let pos = self.clients.iter().position(|(k, _)| *k == key)?;
        let item = self.clients.remove(pos)?;
        self.clients.push_back(item);
        self.clients.back_mut().map(|(_, entry)| entry)
    }

    fn upsert_client(&mut self, key: ClientCaKey) -> &mut ClientCaEntry {
        if let Some(pos) = self.clients.iter().position(|(k, _)| *k == key) {
            let item = self.clients.remove(pos).expect("position valid");
            self.clients.push_back(item);
            return &mut self.clients.back_mut().expect("just pushed").1;
        }
        while self.clients.len() >= AUTO_CA_CLIENT_CACHE_LIMIT {
            self.clients.pop_front();
        }
        self.clients.push_back((key, ClientCaEntry::default()));
        &mut self.clients.back_mut().expect("just pushed").1
    }

    fn get_host_mut(&mut self, key: ClientCaKey, host: &str) -> Option<&mut HostCaEntry> {
        let pos = self
            .hosts
            .iter()
            .position(|((k, h), _)| *k == key && h == host)?;
        let item = self.hosts.remove(pos)?;
        self.hosts.push_back(item);
        self.hosts.back_mut().map(|(_, entry)| entry)
    }

    fn upsert_host(&mut self, key: ClientCaKey, host: &str) -> &mut HostCaEntry {
        if let Some(pos) = self
            .hosts
            .iter()
            .position(|((k, h), _)| *k == key && h == host)
        {
            let item = self.hosts.remove(pos).expect("position valid");
            self.hosts.push_back(item);
            return &mut self.hosts.back_mut().expect("just pushed").1;
        }
        while self.hosts.len() >= AUTO_CA_HOST_CACHE_LIMIT {
            self.hosts.pop_front();
        }
        self.hosts
            .push_back(((key, host.to_owned()), HostCaEntry::default()));
        &mut self.hosts.back_mut().expect("just pushed").1
    }

    fn remove_host(&mut self, key: ClientCaKey, host: &str) {
        if let Some(pos) = self
            .hosts
            .iter()
            .position(|((k, h), _)| *k == key && h == host)
        {
            self.hosts.remove(pos);
        }
    }

    fn verified_for_peer_ip(&self, peer_ip: IpAddr, count: usize) -> Option<usize> {
        self.clients
            .iter()
            .rev()
            .find(|(k, entry)| {
                k.peer_ip == peer_ip && entry.verified_idx.is_some_and(|idx| idx < count)
            })
            .and_then(|(_, entry)| entry.verified_idx)
    }
}

fn first_untried_candidate(len: usize, rejected_mask: u64, hint: Option<usize>) -> usize {
    if let Some(idx) = hint
        && idx < len
        && (rejected_mask & (1u64 << idx)) == 0
    {
        return idx;
    }
    for idx in 0..len {
        if (rejected_mask & (1u64 << idx)) == 0 {
            return idx;
        }
    }
    0
}

/// Ordered pool of issuing CAs with automatic per-client selection.
///
/// Index `0` is the primary CA; indices `1..` are automatic fallback CAs tried
/// transparently when a client rejects the primary CA during TLS handshakes.
#[derive(Clone, Debug)]
pub struct MitmAuthorityPool {
    authorities: Arc<[MitmAuthority]>,
    selector: Arc<std::sync::Mutex<AutoCaSelectorState>>,
}

impl MitmAuthorityPool {
    pub fn new(primary: MitmAuthority, fallbacks: Vec<MitmAuthority>) -> Self {
        Self::with_generation(primary, fallbacks, 1)
    }

    pub fn single(primary: MitmAuthority) -> Self {
        Self::new(primary, Vec::new())
    }

    fn with_generation(
        primary: MitmAuthority,
        fallbacks: Vec<MitmAuthority>,
        generation: u64,
    ) -> Self {
        let mut list = Vec::with_capacity(1 + fallbacks.len());
        list.push(primary);
        for candidate in fallbacks {
            if list.len() >= MAX_AUTO_CA_POOL {
                break;
            }
            if !list.iter().any(|existing| existing.matches_chain(&candidate)) {
                list.push(candidate);
            }
        }
        Self {
            authorities: Arc::from(list),
            selector: Arc::new(std::sync::Mutex::new(AutoCaSelectorState::new(generation))),
        }
    }

    /// Replaces the primary CA while retaining existing fallbacks (deduplicated)
    /// and resetting learned per-client trust mappings.
    pub fn with_primary(&self, primary: MitmAuthority) -> Self {
        let next_gen = crate::lock_unpoison(&self.selector)
            .generation
            .wrapping_add(1)
            .max(1);
        let fallbacks = self.authorities.iter().skip(1).cloned().collect();
        Self::with_generation(primary, fallbacks, next_gen)
    }

    pub fn primary(&self) -> &MitmAuthority {
        &self.authorities[0]
    }

    pub fn len(&self) -> usize {
        self.authorities.len()
    }

    pub fn is_empty(&self) -> bool {
        self.authorities.is_empty()
    }

    pub(crate) fn select_for_client(
        &self,
        peer_ip: IpAddr,
        hello: &rustls::server::ClientHello<'_>,
        target_host: &str,
    ) -> (MitmAuthority, SelectedCaAttempt) {
        let count = self.authorities.len();
        let host_key = crate::route::normalize_host(target_host);
        if count <= 1 {
            return (
                self.authorities[0].clone(),
                SelectedCaAttempt {
                    generation: 0,
                    client_key: ClientCaKey {
                        peer_ip,
                        tls_profile_hash: [0u8; 16],
                    },
                    target_host: host_key,
                    candidate_index: 0,
                    candidate_count: count,
                },
            );
        }
        let client_key = ClientCaKey {
            peer_ip,
            tls_profile_hash: client_hello_profile_hash(hello),
        };
        let ca_hint = match_certificate_authorities_hint(&self.authorities, hello);
        self.select_for_client_key(client_key, ca_hint, &host_key)
    }

    fn select_for_client_key(
        &self,
        client_key: ClientCaKey,
        ca_hint: Option<usize>,
        host_key: &str,
    ) -> (MitmAuthority, SelectedCaAttempt) {
        let count = self.authorities.len();
        let now = Instant::now();
        let mut state = crate::lock_unpoison(&self.selector);
        let generation = state.generation;
        let chosen = if let Some(host_entry) = state.get_host_mut(client_key, host_key) {
            if host_entry
                .exhausted_at
                .is_some_and(|t| now.saturating_duration_since(t) >= AUTO_CA_EXHAUSTED_COOLDOWN)
            {
                host_entry.verified_idx = None;
                host_entry.rejected_mask = 0;
                host_entry.exhausted_at = None;
            }
            if let Some(idx) = host_entry.verified_idx.filter(|&i| i < count) {
                idx
            } else {
                first_untried_candidate(count, host_entry.rejected_mask, ca_hint)
            }
        } else if let Some(client_entry) = state.get_client_mut(client_key) {
            if client_entry
                .exhausted_at
                .is_some_and(|t| now.saturating_duration_since(t) >= AUTO_CA_EXHAUSTED_COOLDOWN)
            {
                client_entry.verified_idx = None;
                client_entry.rejected_mask = 0;
                client_entry.exhausted_at = None;
            }
            if let Some(idx) = client_entry.verified_idx.filter(|&i| i < count) {
                idx
            } else {
                first_untried_candidate(count, client_entry.rejected_mask, ca_hint)
            }
        } else {
            ca_hint
                .or_else(|| {
                    (!client_key.peer_ip.is_loopback())
                        .then(|| state.verified_for_peer_ip(client_key.peer_ip, count))
                        .flatten()
                })
                .unwrap_or(0)
        };
        drop(state);
        (
            self.authorities[chosen].clone(),
            SelectedCaAttempt {
                generation,
                client_key,
                target_host: host_key.to_owned(),
                candidate_index: chosen,
                candidate_count: count,
            },
        )
    }

    pub(crate) fn record_handshake_success(&self, attempt: &SelectedCaAttempt) {
        let count = self.authorities.len();
        if attempt.candidate_count <= 1 || attempt.candidate_index >= count {
            return;
        }
        let mut state = crate::lock_unpoison(&self.selector);
        if state.generation != attempt.generation {
            return;
        }
        let bit = 1u64 << attempt.candidate_index;
        let existing_verified = state
            .get_client_mut(attempt.client_key)
            .and_then(|entry| entry.verified_idx)
            .filter(|&i| i < count);
        match existing_verified {
            None => {
                let entry = state.upsert_client(attempt.client_key);
                entry.verified_idx = Some(attempt.candidate_index);
                entry.exhausted_at = None;
                entry.rejected_mask &= !bit;
                entry.host_switch_votes.clear();
                state.remove_host(attempt.client_key, &attempt.target_host);
            }
            Some(prev) if prev == attempt.candidate_index => {
                let entry = state.upsert_client(attempt.client_key);
                entry.exhausted_at = None;
                entry.rejected_mask &= !bit;
                state.remove_host(attempt.client_key, &attempt.target_host);
            }
            Some(_) => {
                {
                    let host_entry = state.upsert_host(attempt.client_key, &attempt.target_host);
                    host_entry.verified_idx = Some(attempt.candidate_index);
                    host_entry.exhausted_at = None;
                    host_entry.rejected_mask &= !bit;
                }
                let should_promote = {
                    let entry = state.upsert_client(attempt.client_key);
                    if let Some((_, vote)) = entry
                        .host_switch_votes
                        .iter_mut()
                        .find(|(h, _)| h == &attempt.target_host)
                    {
                        *vote = attempt.candidate_index;
                    } else {
                        if entry.host_switch_votes.len() >= 16 {
                            entry.host_switch_votes.remove(0);
                        }
                        entry
                            .host_switch_votes
                            .push((attempt.target_host.clone(), attempt.candidate_index));
                    }
                    entry
                        .host_switch_votes
                        .iter()
                        .filter(|(_, idx)| *idx == attempt.candidate_index)
                        .count()
                        >= AUTO_CA_PROMOTE_HOST_THRESHOLD
                };
                if should_promote {
                    let entry = state.upsert_client(attempt.client_key);
                    entry.verified_idx = Some(attempt.candidate_index);
                    entry.exhausted_at = None;
                    entry.rejected_mask &= !bit;
                    entry.host_switch_votes.clear();
                    state.hosts.retain(|((k, _), h_entry)| {
                        *k != attempt.client_key
                            || h_entry.verified_idx != Some(attempt.candidate_index)
                    });
                }
            }
        }
    }

    /// Records that the client rejected the certificate issued by `attempt.candidate_index`.
    /// Returns `true` when every candidate in the pool has now been rejected for this target.
    pub(crate) fn record_handshake_rejection(&self, attempt: &SelectedCaAttempt) -> bool {
        let count = self.authorities.len();
        if attempt.candidate_count <= 1 || attempt.candidate_index >= count {
            return true;
        }
        let mut state = crate::lock_unpoison(&self.selector);
        if state.generation != attempt.generation {
            return false;
        }
        let bit = 1u64 << attempt.candidate_index;
        let all_mask = all_candidates_mask(count);
        let now = Instant::now();
        let client_has_verified = state
            .get_client_mut(attempt.client_key)
            .and_then(|entry| entry.verified_idx)
            .is_some_and(|i| i < count);
        if !client_has_verified {
            let entry = state.upsert_client(attempt.client_key);
            if entry
                .exhausted_at
                .is_some_and(|t| now.saturating_duration_since(t) >= AUTO_CA_EXHAUSTED_COOLDOWN)
            {
                entry.rejected_mask = 0;
                entry.exhausted_at = None;
            }
            entry.rejected_mask |= bit;
            if (entry.rejected_mask & all_mask) == all_mask {
                entry.exhausted_at = Some(now);
                return true;
            }
            return false;
        }
        let host_entry = state.upsert_host(attempt.client_key, &attempt.target_host);
        if host_entry
            .exhausted_at
            .is_some_and(|t| now.saturating_duration_since(t) >= AUTO_CA_EXHAUSTED_COOLDOWN)
        {
            host_entry.verified_idx = None;
            host_entry.rejected_mask = 0;
            host_entry.exhausted_at = None;
        }
        if host_entry.verified_idx == Some(attempt.candidate_index) {
            host_entry.verified_idx = None;
        }
        host_entry.rejected_mask |= bit;
        if (host_entry.rejected_mask & all_mask) == all_mask {
            host_entry.exhausted_at = Some(now);
            return true;
        }
        false
    }

    pub(crate) fn connect_server_config(
        &self,
        host: &str,
        peer_ip: IpAddr,
        options: &ListenerTlsOptions,
        observed_sni: Arc<std::sync::Mutex<Option<String>>>,
        observed_client_tls: Arc<std::sync::Mutex<Option<ClientTlsFingerprintHint>>>,
        selected_attempt: Arc<std::sync::Mutex<Option<SelectedCaAttempt>>>,
    ) -> TlsServerConfig {
        let name = crate::route::normalize_host(host);
        let is_ip = name.parse::<IpAddr>().is_ok();
        let enforce_sni_match =
            !is_ip && matches!(options.cert_mode, ListenerCertMode::PerHostCaSigned);
        TlsServerConfig::new().with_dynamic_config(Arc::new(DynamicMitmCertificate {
            pool: self.clone(),
            options: options.clone(),
            peer_ip,
            connect_host: (!is_ip).then(|| name.clone()),
            fallback_host: name,
            enforce_sni_match,
            observed_sni,
            observed_client_tls,
            selected_attempt,
        }))
    }

    pub(crate) fn invisible_server_config(
        &self,
        peer_ip: IpAddr,
        options: ListenerTlsOptions,
        fallback_host: String,
        observed_sni: Arc<std::sync::Mutex<Option<String>>>,
        observed_client_tls: Arc<std::sync::Mutex<Option<ClientTlsFingerprintHint>>>,
        selected_attempt: Arc<std::sync::Mutex<Option<SelectedCaAttempt>>>,
    ) -> TlsServerConfig {
        TlsServerConfig::new().with_dynamic_config(Arc::new(DynamicMitmCertificate {
            pool: self.clone(),
            options,
            peer_ip,
            connect_host: None,
            fallback_host: crate::route::normalize_host(&fallback_host),
            enforce_sni_match: false,
            observed_sni,
            observed_client_tls,
            selected_attempt,
        }))
    }
}

fn classify_fatal_alert_message(msg: &str) -> Option<bool> {
    let rest = msg.split_once("received fatal alert: ")?.1;
    let alert_name = rest
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or("");
    Some(matches!(
        alert_name,
        "UnknownCA"
            | "BadCertificate"
            | "CertificateUnknown"
            | "CertificateRevoked"
            | "CertificateExpired"
            | "UnsupportedCertificate"
            | "CertificateUnobtainable"
            | "BadCertificateStatusResponse"
            | "AccessDenied"
            | "DecryptError"
            | "HandshakeFailure"
            | "InternalError"
    ))
}

pub(crate) fn is_client_cert_rejection_error(
    err: &(dyn std::error::Error + 'static),
    attempt_recorded: bool,
) -> bool {
    use rustls::AlertDescription;

    let mut saw_abrupt_close = false;
    let mut saw_invalid_input = false;
    let mut saw_proxy_non_cert = false;
    let mut cur = Some(err);
    while let Some(e) = cur {
        if let Some(tls_err) = e.downcast_ref::<rustls::Error>() {
            return matches!(
                tls_err,
                rustls::Error::AlertReceived(
                    AlertDescription::UnknownCA
                        | AlertDescription::BadCertificate
                        | AlertDescription::CertificateUnknown
                        | AlertDescription::CertificateRevoked
                        | AlertDescription::CertificateExpired
                        | AlertDescription::UnsupportedCertificate
                        | AlertDescription::CertificateUnobtainable
                        | AlertDescription::BadCertificateStatusResponse
                        | AlertDescription::AccessDenied
                        | AlertDescription::DecryptError
                        | AlertDescription::HandshakeFailure
                        | AlertDescription::InternalError
                )
            );
        }
        if let Some(proxy_err) = e.downcast_ref::<ProxyError>()
            && matches!(
                proxy_err,
                ProxyError::Cancelled | ProxyError::Timeout | ProxyError::Tls(_)
            )
        {
            saw_proxy_non_cert = true;
        }
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            match io_err.kind() {
                std::io::ErrorKind::InvalidInput => {
                    saw_invalid_input = true;
                }
                std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted => {
                    saw_abrupt_close = true;
                }
                _ => {}
            }
        }
        // `rama::error::OpaqueError` erases inner error types behind `Box<dyn Error>` while
        // preserving `Display`; match rustls's canonical fatal-alert formatting as fallback.
        if let Some(is_cert_alert) = classify_fatal_alert_message(&e.to_string()) {
            return is_cert_alert;
        }
        cur = e.source();
    }
    if saw_proxy_non_cert || saw_invalid_input {
        return false;
    }
    attempt_recorded && saw_abrupt_close
}

struct DynamicMitmCertificate {
    pool: MitmAuthorityPool,
    options: ListenerTlsOptions,
    peer_ip: IpAddr,
    connect_host: Option<String>,
    fallback_host: String,
    enforce_sni_match: bool,
    observed_sni: Arc<std::sync::Mutex<Option<String>>>,
    observed_client_tls: Arc<std::sync::Mutex<Option<ClientTlsFingerprintHint>>>,
    selected_attempt: Arc<std::sync::Mutex<Option<SelectedCaAttempt>>>,
}

impl DynamicConfigProvider for DynamicMitmCertificate {
    async fn get_config(
        &self,
        hello: rustls::server::ClientHello<'_>,
    ) -> Result<Arc<ServerConfig>, rama::error::BoxError> {
        *crate::lock_unpoison(&self.observed_client_tls) =
            ClientTlsFingerprintHint::from_client_hello(&hello);
        let sni = hello
            .server_name()
            .map(crate::route::normalize_host)
            .filter(|name| !name.is_empty());
        if let Some(host) = &sni {
            *crate::lock_unpoison(&self.observed_sni) = Some(host.clone());
            if self.enforce_sni_match
                && let Some(expected) = &self.connect_host
                && host != expected
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "TLS SNI does not match CONNECT authority",
                )
                .into());
            }
        }
        let target_host = if let Some(expected) = &self.connect_host {
            expected.as_str()
        } else if let Some(host) = &sni {
            host.as_str()
        } else if !self.fallback_host.is_empty() {
            self.fallback_host.as_str()
        } else {
            "localhost"
        };
        let uses_ca_pool = matches!(
            self.options.cert_mode,
            ListenerCertMode::PerHostCaSigned | ListenerCertMode::SpecificHostname(_)
        );
        if !uses_ca_pool {
            return self
                .pool
                .primary()
                .resolve_rustls_server_config(target_host, &self.options)
                .await
                .map_err(Into::into);
        }
        let (ca, attempt) = self.pool.select_for_client(self.peer_ip, &hello, target_host);
        *crate::lock_unpoison(&self.selected_attempt) = Some(attempt);
        ca.resolve_rustls_server_config(target_host, &self.options)
            .await
            .map_err(Into::into)
    }
}

#[derive(Clone, Debug, Default)]
pub enum UpstreamTls {
    #[default]
    System,
    Insecure,
    CustomRoots {
        certificates_der: Vec<Vec<u8>>,
        include_system: bool,
    },
}

pub type ServerCertObservedCallback = Arc<dyn Fn(ObservedCertInfo) + Send + Sync>;

#[derive(Clone)]
pub struct UpstreamTlsConfig {
    pub trust: UpstreamTls,
    pub options: UpstreamTlsOptions,
    pub client_certificates: Arc<[(crate::ClientCertificateRule, crate::ParsedClientIdentity)]>,
    pub on_server_cert_observed: Option<ServerCertObservedCallback>,
}

impl Default for UpstreamTlsConfig {
    fn default() -> Self {
        Self {
            trust: UpstreamTls::System,
            options: UpstreamTlsOptions::default(),
            client_certificates: Arc::from([]),
            on_server_cert_observed: None,
        }
    }
}

impl std::fmt::Debug for UpstreamTlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamTlsConfig")
            .field("trust", &self.trust)
            .field("options", &self.options)
            .field("client_certificates_len", &self.client_certificates.len())
            .field(
                "on_server_cert_observed_configured",
                &self.on_server_cert_observed.is_some(),
            )
            .finish()
    }
}

impl UpstreamTls {
    pub fn certificate_display_name(certificate: &[u8]) -> Result<String, ProxyError> {
        Self::CustomRoots {
            certificates_der: vec![certificate.to_vec()],
            include_system: false,
        }
        .validate()?;
        let (remaining, parsed) = x509_parser::parse_x509_certificate(certificate)
            .map_err(|error| ProxyError::Tls(format!("证书名称无法解析：{error}")))?;
        if !remaining.is_empty() {
            return Err(ProxyError::Tls("证书包含额外字节，未忽略".into()));
        }
        if let Some(common_name) = parsed.subject().iter_common_name().next() {
            return common_name
                .as_str()
                .map(str::to_owned)
                .map_err(|error| ProxyError::Tls(format!("证书 Common Name 无法显示：{error}")));
        }
        Ok(parsed.subject().to_string())
    }

    pub fn validate(&self) -> Result<(), ProxyError> {
        let Self::CustomRoots {
            certificates_der, ..
        } = self
        else {
            return Ok(());
        };
        if certificates_der.is_empty() || certificates_der.len() > 32 {
            return Err(ProxyError::Tls(
                "自定义信任根列表须包含 1 到 32 个证书".into(),
            ));
        }
        let mut roots = rustls::RootCertStore::empty();
        for (index, certificate) in certificates_der.iter().enumerate() {
            if certificate.is_empty() || certificate.len() > 64 * 1024 {
                return Err(ProxyError::Tls(
                    "自定义根证书须为非空且不超过 64 KiB 的 DER 编码".into(),
                ));
            }
            roots
                .add(CertificateDer::from(certificate.as_slice()))
                .map_err(|error| {
                    ProxyError::Tls(format!("第 {} 个自定义根证书 DER 无效：{error}", index + 1))
                })?;
        }
        Ok(())
    }

    pub fn validate_with_options(&self, options: &UpstreamTlsOptions) -> Result<(), ProxyError> {
        self.validate()?;
        options.validate()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn config(
        &self,
        version: Option<mio_plugin_api::HttpVersion>,
    ) -> Result<TlsClientConfig, ProxyError> {
        self.config_with_options(version, &UpstreamTlsOptions::default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ClientAlpnMode {
    Auto,
    Http1,
    Http2,
}

impl ClientAlpnMode {
    pub(crate) fn from_http_version(version: Option<mio_plugin_api::HttpVersion>) -> Self {
        match version {
            Some(mio_plugin_api::HttpVersion::Http2) => Self::Http2,
            Some(_) => Self::Http1,
            None => Self::Auto,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TrustModeKey {
    System,
    Insecure,
    CustomRoots {
        include_system: bool,
        certs_sha256: [u8; 32],
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ClientTlsCacheKey {
    pub(crate) trust: TrustModeKey,
    pub(crate) alpn: ClientAlpnMode,
    pub(crate) options: UpstreamTlsOptions,
    pub(crate) client_cert_sha256: Option<[u8; 32]>,
    pub(crate) store_server_cert_chain: bool,
    pub(crate) client_tls_hint: Option<ClientTlsFingerprintHint>,
}

struct CachedClientTls {
    key: ClientTlsCacheKey,
    tls_config: TlsClientConfig,
}

fn hash_cert_ders(certificates_der: &[Vec<u8>]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((certificates_der.len() as u64).to_le_bytes());
    for cert in certificates_der {
        hasher.update((cert.len() as u64).to_le_bytes());
        hasher.update(cert.as_slice());
    }
    hasher.finalize().into()
}

fn hash_client_identity(identity: &crate::ParsedClientIdentity) -> [u8; 32] {
    let mut hasher = Sha256::new();
    let chain = identity.certificate_chain();
    hasher.update((chain.len() as u64).to_le_bytes());
    for cert in chain {
        let bytes = cert.as_ref();
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let key = identity.private_key();
    let key_bytes = key.secret_der();
    hasher.update((key_bytes.len() as u64).to_le_bytes());
    hasher.update(key_bytes);
    hasher.finalize().into()
}

#[derive(Debug)]
struct InsecureCustomCertVerifier(Vec<rustls::SignatureScheme>);

impl rustls::client::danger::ServerCertVerifier for InsecureCustomCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.clone()
    }
}

fn build_custom_root_store(
    trust: &UpstreamTls,
) -> Result<Arc<rustls::RootCertStore>, ProxyError> {
    if matches!(trust, UpstreamTls::System) {
        static SYSTEM_ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
        return Ok(Arc::clone(SYSTEM_ROOTS.get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let anchors = rama::crypto::native_certs::shared_native_trust_anchors();
            let (_, _) = roots.add_parsable_certificates(anchors.iter().cloned());
            Arc::new(roots)
        })));
    }
    let mut roots = rustls::RootCertStore::empty();
    let include_system = match trust {
        UpstreamTls::System => true,
        UpstreamTls::Insecure => false,
        UpstreamTls::CustomRoots {
            certificates_der,
            include_system,
        } => {
            for der in certificates_der {
                roots
                    .add(CertificateDer::from(der.clone()))
                    .map_err(ProxyError::tls)?;
            }
            *include_system
        }
    };
    if include_system {
        let anchors = rama::crypto::native_certs::shared_native_trust_anchors();
        let (_, _) = roots.add_parsable_certificates(anchors.iter().cloned());
    }
    Ok(Arc::new(roots))
}

fn resolve_mirrored_ring_provider(
    explicit_versions: Option<&[TlsVersion]>,
    hint: &ClientTlsFingerprintHint,
) -> Option<(
    rustls::crypto::CryptoProvider,
    Vec<&'static rustls::SupportedProtocolVersion>,
)> {
    use rustls::crypto::ring::cipher_suite;

    let mut versions = if let Some(explicit) = explicit_versions {
        explicit.to_vec()
    } else {
        match (hint.offers_tls13, hint.offers_tls12) {
            (true, true) | (false, false) => vec![TlsVersion::Tls13, TlsVersion::Tls12],
            (true, false) => vec![TlsVersion::Tls13],
            (false, true) => vec![TlsVersion::Tls12],
        }
    };
    let mut suites = Vec::with_capacity(hint.cipher_suites.len());
    let mut has_tls13 = false;
    let mut has_tls12 = false;
    for &id in &hint.cipher_suites {
        if let Some((proto, suite)) = ring_cipher_suite_by_id(id)
            && versions.contains(&proto)
            && !suites.contains(&suite)
        {
            match proto {
                TlsVersion::Tls13 => has_tls13 = true,
                TlsVersion::Tls12 => has_tls12 = true,
            }
            suites.push(suite);
        }
    }
    if versions.contains(&TlsVersion::Tls13)
        && !has_tls13
        && (hint.offers_tls13 || explicit_versions.is_some())
    {
        suites.extend_from_slice(&[
            cipher_suite::TLS13_AES_128_GCM_SHA256,
            cipher_suite::TLS13_AES_256_GCM_SHA384,
            cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        ]);
        has_tls13 = true;
    }
    if versions.contains(&TlsVersion::Tls12)
        && !has_tls12
        && (hint.offers_tls12 || explicit_versions.is_some())
    {
        suites.extend_from_slice(&[
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            cipher_suite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            cipher_suite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        ]);
        has_tls12 = true;
    }
    versions.retain(|version| match version {
        TlsVersion::Tls13 => has_tls13,
        TlsVersion::Tls12 => has_tls12,
    });
    if suites.is_empty() || versions.is_empty() {
        return None;
    }
    let mut provider = rustls::crypto::ring::default_provider();
    provider.cipher_suites = suites;
    let mirrored_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup> = hint
        .kx_groups
        .iter()
        .filter_map(|&id| ring_kx_group_by_id(id))
        .collect();
    if !mirrored_groups.is_empty() {
        provider.kx_groups = mirrored_groups;
    }
    let rustls_versions = versions
        .into_iter()
        .map(|v| match v {
            TlsVersion::Tls13 => &rustls::version::TLS13,
            TlsVersion::Tls12 => &rustls::version::TLS12,
        })
        .collect();
    Some((provider, rustls_versions))
}

fn apply_ring_provider_override(
    config: TlsClientConfig,
    trust: &UpstreamTls,
    provider: rustls::crypto::CryptoProvider,
    rustls_versions: Vec<&'static rustls::SupportedProtocolVersion>,
    disable_resumption: bool,
) -> Result<TlsClientConfig, ProxyError> {
    let provider = Arc::new(provider);
    let verifier: Arc<dyn rustls::client::danger::ServerCertVerifier> = match trust {
        UpstreamTls::Insecure => Arc::new(InsecureCustomCertVerifier(
            provider
                .signature_verification_algorithms
                .supported_schemes(),
        )),
        UpstreamTls::System | UpstreamTls::CustomRoots { .. } => {
            let roots = build_custom_root_store(trust)?;
            rustls::client::WebPkiServerVerifier::builder_with_provider(roots, provider.clone())
                .build()
                .map_err(ProxyError::tls)?
        }
    };
    Ok(config.with_modify_rustls_config(move |incoming| {
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&rustls_versions)
            .map_err(rama::error::BoxError::from)?;
        let mut next = builder
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_client_cert_resolver(incoming.client_auth_cert_resolver);
        next.alpn_protocols = incoming.alpn_protocols;
        next.key_log = incoming.key_log;
        next.enable_sni = incoming.enable_sni;
        next.enable_secret_extraction = incoming.enable_secret_extraction;
        if disable_resumption {
            next.resumption = rustls::client::Resumption::disabled();
        } else {
            next.resumption = incoming.resumption;
        }
        Ok(next)
    }))
}

fn build_tls_client_config(
    trust: &UpstreamTls,
    alpn: ClientAlpnMode,
    options: &UpstreamTlsOptions,
    client_identity: Option<&crate::ParsedClientIdentity>,
    store_server_cert_chain: bool,
    client_tls_hint: Option<&ClientTlsFingerprintHint>,
) -> Result<TlsClientConfig, ProxyError> {
    trust.validate()?;
    let tls_versions = options.resolved_tls_versions()?;
    let supported_versions = options.resolved_protocol_versions()?;
    let custom_suites = options.resolved_cipher_suites(tls_versions.as_deref())?;
    let mut config = match alpn {
        ClientAlpnMode::Http2 => TlsClientConfig::new().with_alpn_http_2(),
        ClientAlpnMode::Http1 => TlsClientConfig::new().with_alpn_http_1(),
        ClientAlpnMode::Auto => TlsClientConfig::new().with_alpn_http_auto(),
    }
    .with_keylog(KeyLogIntent::Disabled)
    .with_store_server_cert_chain(store_server_cert_chain);

    if let Some(versions) = supported_versions {
        config = config.with_supported_versions(versions);
    }

    config = match trust {
        UpstreamTls::System => config.with_server_verify(ServerVerifyMode::Auto),
        UpstreamTls::Insecure => config.with_server_verify(ServerVerifyMode::Disable),
        UpstreamTls::CustomRoots {
            certificates_der,
            include_system,
        } => {
            let anchors: Vec<CertificateDer<'static>> = certificates_der
                .iter()
                .map(|cert| CertificateDer::from(cert.clone()))
                .collect();
            let config = config.with_server_verify(ServerVerifyMode::Auto);
            if *include_system {
                config
                    .try_with_extra_server_trust_anchors(anchors)
                    .map_err(ProxyError::tls)?
            } else {
                config
                    .try_with_server_trust_anchors(anchors)
                    .map_err(ProxyError::tls)?
            }
        }
    };

    if let Some(identity) = client_identity {
        config = identity.apply_to_tls_config(config);
    }

    if options.protocol_mode == UpstreamTlsProtocolMode::Custom && !custom_suites.is_empty() {
        let mut provider = rustls::crypto::ring::default_provider();
        provider.cipher_suites = custom_suites;
        let rustls_versions: Vec<&'static rustls::SupportedProtocolVersion> = tls_versions
            .unwrap_or_else(|| vec![TlsVersion::Tls13, TlsVersion::Tls12])
            .into_iter()
            .map(|v| match v {
                TlsVersion::Tls13 => &rustls::version::TLS13,
                TlsVersion::Tls12 => &rustls::version::TLS12,
            })
            .collect();
        config = apply_ring_provider_override(
            config,
            trust,
            provider,
            rustls_versions,
            options.disable_session_resume,
        )?;
    } else if matches!(
        options.protocol_mode,
        UpstreamTlsProtocolMode::Default | UpstreamTlsProtocolMode::AllSupported
    ) && let Some(hint) = client_tls_hint
        && let Some((provider, rustls_versions)) =
            resolve_mirrored_ring_provider(tls_versions.as_deref(), hint)
    {
        config = apply_ring_provider_override(
            config,
            trust,
            provider,
            rustls_versions,
            options.disable_session_resume,
        )?;
    } else if options.disable_session_resume {
        config = config.with_modify_rustls_config(|mut cfg| {
            cfg.resumption = rustls::client::Resumption::disabled();
            Ok(cfg)
        });
    }

    Ok(config)
}

fn client_tls_cache() -> &'static std::sync::Mutex<VecDeque<CachedClientTls>> {
    static CACHE: OnceLock<std::sync::Mutex<VecDeque<CachedClientTls>>> = OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(VecDeque::with_capacity(CLIENT_TLS_CACHE_LIMIT)))
}

impl UpstreamTls {
    pub(crate) fn config_with_options(
        &self,
        version: Option<mio_plugin_api::HttpVersion>,
        options: &UpstreamTlsOptions,
    ) -> Result<TlsClientConfig, ProxyError> {
        self.config_and_key(version, options, None, false)
            .map(|(config, _)| config)
    }

    pub(crate) fn config_and_key(
        &self,
        version: Option<mio_plugin_api::HttpVersion>,
        options: &UpstreamTlsOptions,
        client_identity: Option<&crate::ParsedClientIdentity>,
        store_server_cert_chain: bool,
    ) -> Result<(TlsClientConfig, ClientTlsCacheKey), ProxyError> {
        self.config_and_key_with_hint(
            version,
            options,
            client_identity,
            store_server_cert_chain,
            None,
        )
    }

    pub(crate) fn config_and_key_with_hint(
        &self,
        version: Option<mio_plugin_api::HttpVersion>,
        options: &UpstreamTlsOptions,
        client_identity: Option<&crate::ParsedClientIdentity>,
        store_server_cert_chain: bool,
        client_tls_hint: Option<&ClientTlsFingerprintHint>,
    ) -> Result<(TlsClientConfig, ClientTlsCacheKey), ProxyError> {
        options.validate()?;
        let alpn = ClientAlpnMode::from_http_version(version);
        let effective_hint = matches!(
            options.protocol_mode,
            UpstreamTlsProtocolMode::Default | UpstreamTlsProtocolMode::AllSupported
        )
        .then(|| client_tls_hint.cloned())
        .flatten();
        let trust_key = match self {
            Self::System => TrustModeKey::System,
            Self::Insecure => TrustModeKey::Insecure,
            Self::CustomRoots {
                certificates_der,
                include_system,
            } => {
                self.validate()?;
                TrustModeKey::CustomRoots {
                    include_system: *include_system,
                    certs_sha256: hash_cert_ders(certificates_der),
                }
            }
        };
        let key = ClientTlsCacheKey {
            trust: trust_key,
            alpn,
            options: options.clone(),
            client_cert_sha256: client_identity.map(hash_client_identity),
            store_server_cert_chain,
            client_tls_hint: effective_hint.clone(),
        };
        {
            let mut cache = crate::lock_unpoison(client_tls_cache());
            if let Some(index) = cache.iter().position(|entry| entry.key == key) {
                let entry = cache.remove(index).expect("position came from this cache");
                let config = entry.tls_config.clone();
                cache.push_back(entry);
                return Ok((config, key));
            }
        }
        let tls_config = build_tls_client_config(
            self,
            alpn,
            options,
            client_identity,
            store_server_cert_chain,
            effective_hint.as_ref(),
        )?;
        {
            let mut cache = crate::lock_unpoison(client_tls_cache());
            if let Some(index) = cache.iter().position(|entry| entry.key == key) {
                let entry = cache.remove(index).expect("position came from this cache");
                let existing = entry.tls_config.clone();
                cache.push_back(entry);
                return Ok((existing, key));
            }
            while cache.len() >= CLIENT_TLS_CACHE_LIMIT {
                cache.pop_front();
            }
            cache.push_back(CachedClientTls {
                key: key.clone(),
                tls_config: tls_config.clone(),
            });
        }
        Ok((tls_config, key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rama::crypto::cert::{GeneratedServerAuthConfig, LeafCertRequest, generate_server_auth};
    use rama::tls::rustls::client::RustlsTlsConnectorConfig;

    #[test]
    fn certificate_name_comes_from_validated_subject() {
        let certificate = MitmAuthority::generate().unwrap().certificate_der();
        assert_eq!(
            UpstreamTls::certificate_display_name(&certificate).unwrap(),
            "MIO local CA"
        );
        let authority = MitmAuthority::generate().unwrap();
        let spki = authority.spki_sha256_base64().unwrap();
        assert_eq!(spki.len(), 44);
        assert!(UpstreamTls::certificate_display_name(&[0x30, 0]).is_err());
        let mut trailing = certificate;
        trailing.push(0);
        assert!(UpstreamTls::certificate_display_name(&trailing).is_err());
    }

    #[test]
    fn ca_generate_and_pem_pair_import_roundtrip() {
        let first = MitmAuthority::generate().unwrap();
        let second = MitmAuthority::generate().unwrap();
        assert_ne!(first.certificate_der(), second.certificate_der());

        let cert_pem = first.certificate_pem();
        let key_pem = first.private_key_pem();
        let imported = MitmAuthority::from_pem_pair(&cert_pem, &key_pem).unwrap();
        assert_eq!(imported.certificate_der(), first.certificate_der());
        assert_eq!(imported.private_key_der(), first.private_key_der());

        let combined = format!("{cert_pem}\n{key_pem}");
        let imported_combined = MitmAuthority::from_pem_pair(&combined, "").unwrap();
        assert_eq!(imported_combined.certificate_der(), first.certificate_der());

        assert!(MitmAuthority::from_pem_pair(&cert_pem, &second.private_key_pem()).is_err());
        assert!(MitmAuthority::from_pem_pair("not a pem", &key_pem).is_err());
    }

    #[test]
    fn ca_from_der_chain_preserves_signed_intermediate_chain() {
        let mut root_params = rcgen::CertificateParams::default();
        root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        root_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        root_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "MIO Test Root CA");
        let root_key = rcgen::KeyPair::generate().unwrap();
        let root_cert = root_params.self_signed(&root_key).unwrap();
        let root_issuer = rcgen::Issuer::new(root_params, root_key);

        let mut inter_params = rcgen::CertificateParams::default();
        inter_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        inter_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        inter_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "MIO Test Intermediate CA");
        let inter_key = rcgen::KeyPair::generate().unwrap();
        let inter_cert = inter_params.signed_by(&inter_key, &root_issuer).unwrap();

        let combined_pem = format!("{}{}", inter_cert.pem(), root_cert.pem());
        let from_pem =
            MitmAuthority::from_pem_pair(&combined_pem, &inter_key.serialize_pem()).unwrap();
        let chain = from_pem.certificate_chain_der();
        assert_eq!(
            chain,
            vec![
                inter_cert.der().as_ref().to_vec(),
                root_cert.der().as_ref().to_vec(),
            ]
        );
        let imported = MitmAuthority::from_der_chain(chain.clone(), from_pem.private_key_der())
            .unwrap();
        assert_eq!(imported.certificate_chain_der(), chain);
        let (leaf_chain, _) =
            issue_ca_signed_leaf(&imported.issuer, "lab.example.invalid").unwrap();
        // Presented TLS chain includes leaf + intermediate, omitting the trailing self-signed root.
        assert_eq!(leaf_chain.len(), 2);
        assert_eq!(leaf_chain[1].as_ref(), inter_cert.der().as_ref());
        let (_, parsed_leaf) = x509_parser::parse_x509_certificate(leaf_chain[0].as_ref()).unwrap();
        assert_eq!(parsed_leaf.subject().to_string(), "CN=lab.example.invalid");
        assert_eq!(parsed_leaf.subject().iter_organization().count(), 0);
        // Intermediate-only import (without trailing root) keeps the intermediate intact.
        let inter_only =
            MitmAuthority::from_pem_pair(&inter_cert.pem(), &inter_key.serialize_pem()).unwrap();
        let (inter_only_chain, _) =
            issue_ca_signed_leaf(&inter_only.issuer, "lab.example.invalid").unwrap();
        assert_eq!(inter_only_chain.len(), 2);
        assert_eq!(inter_only_chain[1].as_ref(), inter_cert.der().as_ref());
    }

    #[tokio::test]
    async fn listener_cert_modes_alpn_and_protocol_filters_build_valid_configs() {
        let ca = MitmAuthority::generate().unwrap();

        let h1_only = ca
            .resolve_rustls_server_config(
                "example.com",
                &ListenerTlsOptions {
                    enable_http2: false,
                    protocol_filter: ListenerTlsProtocols::Tls13Only,
                    cert_mode: ListenerCertMode::PerHostCaSigned,
                },
            )
            .await
            .unwrap();
        assert_eq!(h1_only.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let self_signed = ca
            .resolve_rustls_server_config(
                "self.local",
                &ListenerTlsOptions {
                    enable_http2: true,
                    protocol_filter: ListenerTlsProtocols::Tls12Only,
                    cert_mode: ListenerCertMode::SelfSigned,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            self_signed.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );

        // Single-flight leaf generation deduplicates concurrent cold-cache requests.
        let mut joins = Vec::new();
        for _ in 0..8 {
            let ca_clone = ca.clone();
            joins.push(tokio::spawn(async move {
                ca_clone
                    .resolve_rustls_server_config(
                        "concurrent.example.invalid",
                        &ListenerTlsOptions::default(),
                    )
                    .await
                    .unwrap()
            }));
        }
        let mut configs = Vec::new();
        for handle in joins {
            configs.push(handle.await.unwrap());
        }
        for cfg in &configs[1..] {
            assert!(
                Arc::ptr_eq(&configs[0], cfg),
                "concurrent cold-cache leaf issuance must converge on one ServerConfig"
            );
        }

        let fixed = ca
            .resolve_rustls_server_config(
                "any.local",
                &ListenerTlsOptions {
                    enable_http2: true,
                    protocol_filter: ListenerTlsProtocols::Default,
                    cert_mode: ListenerCertMode::SpecificHostname("fixed.example.com".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            fixed.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );

        let (leaf_chain, leaf_key) = generate_server_auth(
            GeneratedServerAuthConfig::SelfSignedLeaf(LeafCertRequest::new(
                CertificateIdentity::try_from_host(
                    &"custom.example.invalid".parse::<Host>().unwrap(),
                )
                    .unwrap(),
            )),
        )
        .unwrap();
        let custom_mode = ListenerCertMode::CustomPem {
            cert_pem: der_to_pem(leaf_chain[0].as_ref(), "CERTIFICATE"),
            key_pem: der_to_pem(leaf_key.secret_der(), "PRIVATE KEY"),
        };
        custom_mode.validate().unwrap();
        let custom = ca
            .resolve_rustls_server_config(
                "ignored.local",
                &ListenerTlsOptions {
                    enable_http2: false,
                    protocol_filter: ListenerTlsProtocols::Default,
                    cert_mode: custom_mode,
                },
            )
            .await
            .unwrap();
        assert_eq!(custom.alpn_protocols, vec![b"http/1.1".to_vec()]);

        assert!(ListenerCertMode::SpecificHostname("".into()).validate().is_err());
        assert!(
            ListenerCertMode::CustomPem {
                cert_pem: "bad".into(),
                key_pem: "bad".into(),
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn parse_observed_cert_extracts_metadata_and_sans() {
        let ca = MitmAuthority::generate().unwrap();
        let (chain, _) = issue_ca_signed_leaf(&ca.issuer, "api.example.com").unwrap();
        let info = parse_observed_cert("[api.example.com].", 8443, chain[0].as_ref()).unwrap();
        assert_eq!(info.host, "api.example.com");
        assert_eq!(info.port, 8443);
        assert!(info.issuer.contains("MIO local CA"));
        assert!(!info.valid_from.is_empty());
        assert!(!info.valid_to.is_empty());
        assert_eq!(info.sans, vec!["api.example.com".to_owned()]);
        assert_eq!(info.sha256_fingerprint.split(':').count(), 32);
        assert!(info.pem.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(info.pem.ends_with("-----END CERTIFICATE-----\n"));
    }

    #[test]
    fn upstream_tls_options_wire_versions_and_disable_session_resume() {
        let opts = UpstreamTlsOptions {
            disable_session_resume: true,
            protocol_mode: UpstreamTlsProtocolMode::Tls13Only,
            tls_min_version: None,
            tls_max_version: None,
            ..Default::default()
        };
        let cfg = UpstreamTls::System.config_with_options(None, &opts).unwrap();
        let rustls_cfg = rustls::ClientConfig::try_from(RustlsTlsConnectorConfig::from_extensions(
            cfg.as_extensions(),
        ))
        .unwrap();
        assert!(rustls_cfg.alpn_protocols.contains(&b"h2".to_vec()));

        let tls12 = UpstreamTlsOptions {
            disable_session_resume: false,
            protocol_mode: UpstreamTlsProtocolMode::Tls12Only,
            tls_min_version: None,
            tls_max_version: None,
            ..Default::default()
        };
        let cfg12 = UpstreamTls::System
            .config_with_options(None, &tls12)
            .unwrap();
        assert!(
            rustls::ClientConfig::try_from(RustlsTlsConnectorConfig::from_extensions(
                cfg12.as_extensions()
            ))
            .is_ok()
        );

        let invalid = UpstreamTlsOptions {
            disable_session_resume: false,
            protocol_mode: UpstreamTlsProtocolMode::Default,
            tls_min_version: Some(TlsVersion::Tls13),
            tls_max_version: Some(TlsVersion::Tls12),
            ..Default::default()
        };
        assert!(UpstreamTls::System.config_with_options(None, &invalid).is_err());

        let empty_custom = UpstreamTlsOptions {
            disable_session_resume: false,
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            tls_min_version: None,
            tls_max_version: None,
            custom_protocols: Vec::new(),
            custom_cipher_suites: Vec::new(),
        };
        assert!(
            UpstreamTls::System
                .config_with_options(None, &empty_custom)
                .is_err()
        );

        let incompatible_custom = UpstreamTlsOptions {
            disable_session_resume: false,
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            tls_min_version: None,
            tls_max_version: None,
            custom_protocols: vec![TlsVersion::Tls12],
            custom_cipher_suites: vec!["TLS13_CHACHA20_POLY1305_SHA256".into()],
        };
        assert!(
            UpstreamTls::System
                .config_with_options(None, &incompatible_custom)
                .is_err()
        );

        let unknown_suite = UpstreamTlsOptions {
            disable_session_resume: false,
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            tls_min_version: None,
            tls_max_version: None,
            custom_protocols: vec![TlsVersion::Tls13],
            custom_cipher_suites: vec!["NO_SUCH_CIPHER".into()],
        };
        assert!(
            UpstreamTls::System
                .config_with_options(None, &unknown_suite)
                .is_err()
        );

        let mixed_custom = UpstreamTlsOptions {
            disable_session_resume: false,
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            tls_min_version: None,
            tls_max_version: None,
            custom_protocols: vec![TlsVersion::Tls13],
            custom_cipher_suites: vec![
                "TLS13_CHACHA20_POLY1305_SHA256".into(),
                "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256".into(),
            ],
        };
        assert_eq!(
            mixed_custom
                .resolved_cipher_suites(mixed_custom.resolved_tls_versions().unwrap().as_deref())
                .unwrap()
                .len(),
            1
        );
        assert!(UpstreamTls::System.config_with_options(None, &mixed_custom).is_ok());

        let ca_der = MitmAuthority::generate().unwrap().certificate_der();
        for (trust, alpn_ver, store_chain) in [
            (UpstreamTls::System, Some(mio_plugin_api::HttpVersion::Http11), false),
            (UpstreamTls::Insecure, Some(mio_plugin_api::HttpVersion::Http2), true),
            (
                UpstreamTls::CustomRoots {
                    certificates_der: vec![ca_der.clone()],
                    include_system: false,
                },
                None,
                true,
            ),
            (
                UpstreamTls::CustomRoots {
                    certificates_der: vec![ca_der],
                    include_system: true,
                },
                Some(mio_plugin_api::HttpVersion::Http11),
                false,
            ),
        ] {
            let (native_cfg, _) = trust
                .config_and_key(alpn_ver, &opts, None, store_chain)
                .unwrap();
            let resolved = rustls::ClientConfig::try_from(RustlsTlsConnectorConfig::from_extensions(
                native_cfg.as_extensions(),
            ))
            .unwrap();
            assert!(!resolved.alpn_protocols.is_empty());
        }
    }

    #[test]
    fn upstream_tls_config_rejects_malformed_roots_before_connecting() {
        let good_der = MitmAuthority::generate().unwrap().certificate_der();
        for include_system in [false, true] {
            assert!(
                UpstreamTls::CustomRoots {
                    certificates_der: vec![good_der.clone()],
                    include_system,
                }
                .config(None)
                .is_ok()
            );
            for certificates_der in [
                Vec::new(),
                vec![vec![0x30, 0]],
                vec![good_der.clone(), vec![0x30, 0]],
                vec![good_der.clone(); 33],
                vec![vec![0x30; 64 * 1024 + 1]],
            ] {
                assert!(
                    UpstreamTls::CustomRoots {
                        certificates_der,
                        include_system,
                    }
                    .config(None)
                    .is_err(),
                    "a malformed trust configuration must fail before network use"
                );
            }
        }
    }

    async fn spawn_test_tls_server(
        versions: &[&'static rustls::SupportedProtocolVersion],
        suites: Vec<rustls::SupportedCipherSuite>,
        leaf_chain: Vec<rustls::pki_types::CertificateDer<'static>>,
        leaf_key: rustls::pki_types::PrivateKeyDer<'static>,
    ) -> std::net::SocketAddr {
        let mut provider = rustls::crypto::ring::default_provider();
        provider.cipher_suites = suites;
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .expect("valid test server versions")
            .with_no_client_auth()
            .with_single_cert(leaf_chain, leaf_key)
            .expect("valid test server cert");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await {
                let _ = acceptor.accept(tcp).await;
            }
        });
        addr
    }

    async fn connect_with_upstream_options(
        addr: std::net::SocketAddr,
        leaf_der: &[u8],
        opts: &UpstreamTlsOptions,
    ) -> Result<(Option<rustls::ProtocolVersion>, Option<rustls::CipherSuite>), String> {
        let native_cfg = UpstreamTls::CustomRoots {
            certificates_der: vec![leaf_der.to_vec()],
            include_system: false,
        }
        .config_with_options(None, opts)
        .map_err(|e| e.to_string())?;
        let rustls_cfg =
            rustls::ClientConfig::try_from(RustlsTlsConnectorConfig::from_extensions(
                native_cfg.as_extensions(),
            ))
            .map_err(|e| e.to_string())?;
        let connector = tokio_rustls::TlsConnector::from(Arc::new(rustls_cfg));
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| e.to_string())?;
        let server_name =
            rustls::pki_types::ServerName::try_from("custom.example.invalid").unwrap();
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        let (_, conn) = tls.get_ref();
        Ok((
            conn.protocol_version(),
            conn.negotiated_cipher_suite().map(|cs| cs.suite()),
        ))
    }

    #[tokio::test]
    async fn custom_tls_protocols_and_ciphers_enforced_in_loopback_handshakes() {
        use rustls::crypto::ring::cipher_suite;

        let (leaf_chain, leaf_key) = generate_server_auth(
            GeneratedServerAuthConfig::SelfSignedLeaf(LeafCertRequest::new(
                CertificateIdentity::try_from_host(
                    &"custom.example.invalid".parse::<Host>().unwrap(),
                )
                    .unwrap(),
            )),
        )
        .unwrap();
        let leaf_der = leaf_chain[0].as_ref().to_vec();

        // 1. TLS 1.3 custom cipher suite match (server prefers AES-256 first, client allows only Chacha20)
        let addr_tls13 = spawn_test_tls_server(
            &[&rustls::version::TLS13],
            vec![
                cipher_suite::TLS13_AES_256_GCM_SHA384,
                cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
            ],
            leaf_chain.clone(),
            leaf_key.clone_key(),
        )
        .await;
        let tls13_chacha = UpstreamTlsOptions {
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            custom_protocols: vec![TlsVersion::Tls13],
            custom_cipher_suites: vec!["TLS13_CHACHA20_POLY1305_SHA256".into()],
            ..Default::default()
        };
        let (ver, suite) = connect_with_upstream_options(addr_tls13, &leaf_der, &tls13_chacha)
            .await
            .expect("TLS 1.3 matching custom cipher handshake succeeds");
        assert_eq!(ver, Some(rustls::ProtocolVersion::TLSv1_3));
        assert_eq!(
            suite,
            Some(rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256)
        );

        // 2. TLS 1.3 custom cipher suite mismatch fails
        let addr_tls13_aes_only = spawn_test_tls_server(
            &[&rustls::version::TLS13],
            vec![cipher_suite::TLS13_AES_256_GCM_SHA384],
            leaf_chain.clone(),
            leaf_key.clone_key(),
        )
        .await;
        assert!(
            connect_with_upstream_options(addr_tls13_aes_only, &leaf_der, &tls13_chacha)
                .await
                .is_err(),
            "mismatched custom TLS 1.3 cipher suite must fail handshake"
        );

        // 3. TLS 1.2 custom cipher suite match succeeds
        let addr_tls12 = spawn_test_tls_server(
            &[&rustls::version::TLS12],
            vec![
                cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
                cipher_suite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            ],
            leaf_chain.clone(),
            leaf_key.clone_key(),
        )
        .await;
        let tls12_chacha = UpstreamTlsOptions {
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            custom_protocols: vec![TlsVersion::Tls12],
            custom_cipher_suites: vec!["TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256".into()],
            ..Default::default()
        };
        let (ver, suite) = connect_with_upstream_options(addr_tls12, &leaf_der, &tls12_chacha)
            .await
            .expect("TLS 1.2 matching custom cipher handshake succeeds");
        assert_eq!(ver, Some(rustls::ProtocolVersion::TLSv1_2));
        assert_eq!(
            suite,
            Some(rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256)
        );

        // 4. TLS 1.2 custom protocol-only (no cipher restriction) fails against TLS 1.3-only server
        let addr_tls13_only = spawn_test_tls_server(
            &[&rustls::version::TLS13],
            vec![cipher_suite::TLS13_AES_256_GCM_SHA384],
            leaf_chain,
            leaf_key,
        )
        .await;
        let tls12_any_suite = UpstreamTlsOptions {
            protocol_mode: UpstreamTlsProtocolMode::Custom,
            custom_protocols: vec![TlsVersion::Tls12],
            custom_cipher_suites: Vec::new(),
            ..Default::default()
        };
        assert!(
            connect_with_upstream_options(addr_tls13_only, &leaf_der, &tls12_any_suite)
                .await
                .is_err(),
            "TLS 1.2 custom protocol filter must reject TLS 1.3-only server"
        );
    }

    #[test]
    fn generated_ca_and_leaf_certificates_apply_clock_skew_and_bounded_lifetime() {
        let ca = MitmAuthority::generate().unwrap();
        let ca_der = ca.certificate_der();
        let (_, parsed_ca) = x509_parser::parse_x509_certificate(&ca_der).unwrap();
        let ca_validity = parsed_ca.validity();
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        // At least 13 days of backdated clock skew before current time.
        assert!(
            now_secs - ca_validity.not_before.timestamp() >= 13 * 24 * 60 * 60,
            "CA notBefore should tolerate client clock skew"
        );

        let (leaf_chain, _) = issue_ca_signed_leaf(&ca.issuer, "lab.example.invalid").unwrap();
        let (_, parsed_leaf) = x509_parser::parse_x509_certificate(leaf_chain[0].as_ref()).unwrap();
        let leaf_validity = parsed_leaf.validity();
        assert!(now_secs - leaf_validity.not_before.timestamp() >= 13 * 24 * 60 * 60);
        let span_secs = leaf_validity.not_after.timestamp() - leaf_validity.not_before.timestamp();
        assert!(
            span_secs <= 195 * 24 * 60 * 60,
            "leaf lifetime must stay well under mobile/browser 397-day limit, got {span_secs}s"
        );
    }

    #[test]
    fn issue_leaf_chain_der_verifies_signed_chain_for_generated_ca() {
        let ca = MitmAuthority::generate().unwrap();
        let chain = ca.issue_leaf_chain_der("lab.example.invalid.").unwrap();
        // Self-signed root CA is omitted from the presented TLS chain (RFC 8446 §4.4.2),
        // while `issue_leaf_chain_der` still verifies the leaf against the root CA.
        assert_eq!(chain.len(), 1);
        let (_, leaf) = x509_parser::parse_x509_certificate(&chain[0]).unwrap();
        assert_eq!(leaf.subject().to_string(), "CN=lab.example.invalid");
        assert_eq!(leaf.subject().iter_organization().count(), 0);
        let root_der = ca.certificate_der();
        let (_, root) = x509_parser::parse_x509_certificate(&root_der).unwrap();
        assert_eq!(leaf.issuer(), root.subject());
        leaf.verify_signature(Some(root.public_key())).unwrap();
        assert!(ca.issue_leaf_chain_der("").is_err());
    }

    #[test]
    fn leaf_subject_sets_cn_without_inheriting_ca_org_and_handles_long_dns_and_ips() {
        let ca = MitmAuthority::generate().unwrap();

        // Standard DNS host: CN=<host>, no inherited CA O=, non-critical SAN.
        let (dns_chain, _) = issue_ca_signed_leaf(&ca.issuer, "api.example.invalid").unwrap();
        let (_, dns_leaf) = x509_parser::parse_x509_certificate(dns_chain[0].as_ref()).unwrap();
        assert_eq!(dns_leaf.subject().to_string(), "CN=api.example.invalid");
        assert_eq!(dns_leaf.subject().iter_organization().count(), 0);
        let dns_san = dns_leaf.subject_alternative_name().unwrap().unwrap();
        assert!(!dns_san.critical);

        // IPv4 and IPv6 hosts: CN=<ip>, no inherited CA O=, IP SAN.
        for ip in ["127.0.0.1", "::1"] {
            let (ip_chain, _) = issue_ca_signed_leaf(&ca.issuer, ip).unwrap();
            let (_, ip_leaf) = x509_parser::parse_x509_certificate(ip_chain[0].as_ref()).unwrap();
            assert_eq!(ip_leaf.subject().to_string(), format!("CN={ip}"));
            assert_eq!(ip_leaf.subject().iter_organization().count(), 0);
        }

        // DNS host exceeding RFC 5280's 64-char ub-common-name limit:
        // empty Subject + critical SAN carrying the full hostname.
        let long_host = format!("{}.{}.example.invalid", "a".repeat(30), "b".repeat(30));
        assert!(long_host.len() > MAX_COMMON_NAME_LEN);
        let (long_chain, _) = issue_ca_signed_leaf(&ca.issuer, &long_host).unwrap();
        let (_, long_leaf) = x509_parser::parse_x509_certificate(long_chain[0].as_ref()).unwrap();
        assert_eq!(long_leaf.subject().iter().count(), 0);
        let long_san = long_leaf.subject_alternative_name().unwrap().unwrap();
        assert!(long_san.critical);
        let long_info = parse_observed_cert(&long_host, 443, long_chain[0].as_ref()).unwrap();
        assert_eq!(long_info.sans, vec![long_host]);

        // Self-signed mode shares the same clean Subject profile.
        let (self_chain, _) = issue_self_signed_leaf("self.example.invalid").unwrap();
        let (_, self_leaf) = x509_parser::parse_x509_certificate(self_chain[0].as_ref()).unwrap();
        assert_eq!(self_leaf.subject().to_string(), "CN=self.example.invalid");
        assert_eq!(self_leaf.subject().iter_organization().count(), 0);
    }

    #[test]
    fn presented_issuer_chain_retains_cross_signed_ca_with_same_subject_dn() {
        let mut root_params = rcgen::CertificateParams::default();
        root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        root_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        root_params.distinguished_name = rcgen::DistinguishedName::new();
        root_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Shared Name CA");
        let root_key = rcgen::KeyPair::generate().unwrap();
        let root_cert = root_params.self_signed(&root_key).unwrap();
        let root_issuer = rcgen::Issuer::new(root_params, root_key);

        // Same Subject DN as the root, but signed by a different keypair (not self-signed).
        let mut cross_params = rcgen::CertificateParams::default();
        cross_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        cross_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        cross_params.distinguished_name = rcgen::DistinguishedName::new();
        cross_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Shared Name CA");
        let cross_key = rcgen::KeyPair::generate().unwrap();
        let cross_cert = cross_params.signed_by(&cross_key, &root_issuer).unwrap();

        let cross_der = CertificateDer::from(cross_cert.der().as_ref().to_vec());
        let root_der = CertificateDer::from(root_cert.der().as_ref().to_vec());
        assert!(is_self_signed_root_cert(root_der.as_ref()));
        assert!(!is_self_signed_root_cert(cross_der.as_ref()));

        let full = vec![cross_der.clone(), root_der];
        let presented = presented_issuer_chain(&full);
        assert_eq!(presented.len(), 1);
        assert_eq!(presented[0].as_ref(), cross_der.as_ref());
    }

    #[test]
    fn expired_ca_is_rejected_on_import_and_leaf_issuance() {
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Expired Test CA");
        let now = SystemTime::now();
        params.not_before = (now - Duration::from_secs(10 * 24 * 60 * 60)).into();
        params.not_after = (now - Duration::from_secs(24 * 60 * 60)).into();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();

        assert!(MitmAuthority::from_pem_pair(&cert.pem(), &key.serialize_pem()).is_err());

        let loaded = MitmAuthority::from_der_chain(
            vec![cert.der().as_ref().to_vec()],
            key.serialize_der(),
        )
        .unwrap();
        assert!(loaded.issue_leaf_chain_der("lab.example.invalid").is_err());
    }

    #[test]
    fn normalize_host_canonicalizes_ipv6_literals() {
        assert_eq!(crate::route::normalize_host("[0:0:0:0:0:0:0:1]"), "::1");
        assert_eq!(crate::route::normalize_host("[::1]"), "::1");
        assert_eq!(crate::route::normalize_host("EXAMPLE.INVALID."), "example.invalid");
    }

    #[test]
    fn client_tls_fingerprint_hint_mirrors_ciphers_groups_and_versions() {
        for id in [
            0x1301u16, 0x1302, 0x1303, 0xc02b, 0xc02c, 0xcca9, 0xc02f, 0xc030, 0xcca8,
        ] {
            let (_, suite) = ring_cipher_suite_by_id(id).expect("ring suite id");
            assert_eq!(u16::from(suite.suite()), id);
        }
        for id in [0x001du16, 0x0017, 0x0018] {
            let group = ring_kx_group_by_id(id).expect("ring kx group id");
            assert_eq!(u16::from(group.name()), id);
        }
        assert!(is_grease_u16(0x0a0a));
        assert!(is_grease_u16(0x1a1a));
        assert!(is_grease_u16(0xfafa));
        assert!(!is_grease_u16(0x1a2a));
        assert!(!is_grease_u16(0x1301));
        assert!(!is_grease_u16(0x00ff));

        // 1. Modern client preferring AES-128 before AES-256 and SECP256R1 before X25519
        let hint = ClientTlsFingerprintHint {
            cipher_suites: vec![0x1301, 0x1303, 0x1302, 0xc02b, 0xc02f],
            kx_groups: vec![0x0017, 0x001d],
            offers_tls13: true,
            offers_tls12: true,
        };
        let (provider, versions) =
            resolve_mirrored_ring_provider(None, &hint).expect("mirrored provider");
        let suite_ids: Vec<u16> = provider
            .cipher_suites
            .iter()
            .map(|s| u16::from(s.suite()))
            .collect();
        assert_eq!(suite_ids, vec![0x1301, 0x1303, 0x1302, 0xc02b, 0xc02f]);
        let group_ids: Vec<u16> = provider
            .kx_groups
            .iter()
            .map(|g| u16::from(g.name()))
            .collect();
        assert_eq!(group_ids, vec![0x0017, 0x001d]);
        assert_eq!(versions.len(), 2);

        // 2. TLS 1.2-only client stays TLS 1.2 upstream
        let tls12_hint = ClientTlsFingerprintHint {
            cipher_suites: vec![0xc02f, 0xc02b],
            kx_groups: vec![0x0017],
            offers_tls13: false,
            offers_tls12: true,
        };
        let (provider12, versions12) =
            resolve_mirrored_ring_provider(None, &tls12_hint).expect("tls12 provider");
        assert_eq!(versions12.len(), 1);
        assert_eq!(versions12[0].version, rustls::ProtocolVersion::TLSv1_2);
        let suite_ids12: Vec<u16> = provider12
            .cipher_suites
            .iter()
            .map(|s| u16::from(s.suite()))
            .collect();
        assert_eq!(suite_ids12, vec![0xc02f, 0xc02b]);

        // 3. Explicit TLS 1.3 minimum override takes precedence over client hint
        let (provider_explicit, versions_explicit) =
            resolve_mirrored_ring_provider(Some(&[TlsVersion::Tls13]), &hint)
                .expect("explicit tls13 provider");
        assert_eq!(versions_explicit.len(), 1);
        assert_eq!(
            versions_explicit[0].version,
            rustls::ProtocolVersion::TLSv1_3
        );
        let suite_ids_explicit: Vec<u16> = provider_explicit
            .cipher_suites
            .iter()
            .map(|s| u16::from(s.suite()))
            .collect();
        assert_eq!(suite_ids_explicit, vec![0x1301, 0x1303, 0x1302]);
    }

    #[test]
    fn remote_peer_shares_verified_ca_across_tls_profiles_while_loopback_stays_isolated() {
        let primary = MitmAuthority::generate().unwrap();
        let fallback = MitmAuthority::generate().unwrap();
        let pool = MitmAuthorityPool::new(primary, vec![fallback]);

        let remote_ip: IpAddr = "192.0.2.10".parse().unwrap();
        let profile_a = ClientCaKey {
            peer_ip: remote_ip,
            tls_profile_hash: [0x11; 16],
        };
        let profile_b = ClientCaKey {
            peer_ip: remote_ip,
            tls_profile_hash: [0x22; 16],
        };

        // Profile A on remote peer rejects primary (0) and verifies fallback (1).
        let (_, attempt_a0) = pool.select_for_client_key(profile_a, None, "a.example.invalid");
        assert_eq!(attempt_a0.candidate_index, 0);
        assert!(!pool.record_handshake_rejection(&attempt_a0));
        let (_, attempt_a1) = pool.select_for_client_key(profile_a, None, "a.example.invalid");
        assert_eq!(attempt_a1.candidate_index, 1);
        pool.record_handshake_success(&attempt_a1);

        // New TLS stack (profile B) on the SAME remote device immediately inherits verified CA 1.
        let (_, attempt_b0) = pool.select_for_client_key(profile_b, None, "b.example.invalid");
        assert_eq!(attempt_b0.candidate_index, 1);
        // If profile B rejects CA 1, it still falls back cleanly to untried CA 0.
        assert!(!pool.record_handshake_rejection(&attempt_b0));
        let (_, attempt_b1) = pool.select_for_client_key(profile_b, None, "b.example.invalid");
        assert_eq!(attempt_b1.candidate_index, 0);

        // Loopback peers keep strict per-TLS-profile isolation.
        let local_ip: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let local_a = ClientCaKey {
            peer_ip: local_ip,
            tls_profile_hash: [0x33; 16],
        };
        let local_b = ClientCaKey {
            peer_ip: local_ip,
            tls_profile_hash: [0x44; 16],
        };
        let (_, la0) = pool.select_for_client_key(local_a, None, "a.example.invalid");
        assert!(!pool.record_handshake_rejection(&la0));
        let (_, la1) = pool.select_for_client_key(local_a, None, "a.example.invalid");
        assert_eq!(la1.candidate_index, 1);
        pool.record_handshake_success(&la1);
        let (_, lb0) = pool.select_for_client_key(local_b, None, "b.example.invalid");
        assert_eq!(lb0.candidate_index, 0);
    }
}
