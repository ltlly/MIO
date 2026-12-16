//! Built-in issuing CA presets.
//!
//! A preset carries a complete issuer-first certificate chain and its private
//! key. Selecting a preset imports it through `Command::ImportCa`; the proxy
//! then signs per-host leaves under that CA. Clients whose trust store already
//! contains the preset's trust anchor accept those leaves without installing a
//! MIO CA.

use std::sync::LazyLock;

use anyhow::{Result, ensure};
use mio_proxy::MitmAuthority;

/// A built-in CA preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaPreset {
    pub id: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    /// SHA-256 fingerprint of the issuing CA certificate (`XX:XX:...` uppercase hex).
    pub fingerprint_sha256: &'static str,
    /// Number of certificates in the embedded issuer-first CA chain.
    pub chain_len: usize,
    /// PEM text: issuer-first certificate chain followed by the private key.
    pub pem: &'static str,
}

/// eMudhra emSign DV TLS CA - G3B under the emSign root chain
/// (`emSign Root TLS CA - G3` cross-signed by `emSign ECC Root CA - G3`).
///
/// From the October 2026 emSign intermediate key compromise. The intermediate
/// is revoked; only clients whose trust store still trusts the emSign roots
/// and that do not enforce revocation accept leaves signed with it.
pub const EMUDHRA_EMSIGN_DV_G3B: CaPreset = CaPreset {
    id: "emudhra-emsign-dv-g3b",
    display_name: "eMudhra emSign DV TLS CA - G3B（emSign 根链）",
    description: "链至 emSign ECC Root CA - G3。仅适用于信任库未更新、不做吊销校验的客户端（例如未升级系统信任库的旧安卓设备）。中间 CA 已撤销。",
    fingerprint_sha256: "42:C4:AC:CD:12:C4:F5:95:97:92:5E:1A:08:A7:A9:01:02:60:85:43:80:93:08:D5:0E:C4:27:E1:18:BA:14:93",
    chain_len: 3,
    pem: include_str!("../assets/ca-presets/emudhra-emsign-dv-g3b.pem"),
};

/// eMudhra emSign DV TLS CA - G3B under the Sectigo cross-sign
/// (`AAA Certificate Services`).
pub const EMUDHRA_AAA_DV_G3B: CaPreset = CaPreset {
    id: "emudhra-aaa-dv-g3b",
    display_name: "eMudhra emSign DV TLS CA - G3B（AAA 交叉签链）",
    description: "链至 AAA Certificate Services（Comodo）。仅适用于信任库未更新、不做吊销校验的客户端。中间 CA 已撤销。",
    fingerprint_sha256: "45:A8:83:F3:49:AE:DF:D5:F3:A6:49:B5:49:8F:FB:12:17:12:BA:8B:44:8F:3F:2A:91:DB:C5:A7:66:FC:DD:BE",
    chain_len: 2,
    pem: include_str!("../assets/ca-presets/emudhra-aaa-dv-g3b.pem"),
};

pub const BUILTIN_CA_PRESETS: &[CaPreset] = &[EMUDHRA_EMSIGN_DV_G3B, EMUDHRA_AAA_DV_G3B];

pub fn ca_preset(id: &str) -> Option<&'static CaPreset> {
    BUILTIN_CA_PRESETS.iter().find(|preset| preset.id == id)
}

/// Look up a built-in CA preset by its issuing certificate SHA-256 fingerprint.
pub fn ca_preset_by_fingerprint(fingerprint: &str) -> Option<&'static CaPreset> {
    let trimmed = fingerprint.trim();
    BUILTIN_CA_PRESETS
        .iter()
        .find(|preset| preset.fingerprint_sha256.eq_ignore_ascii_case(trimmed))
}

/// Resolve a built-in CA preset ID, returning a uniform error listing available IDs.
pub fn resolve_ca_preset(id: &str) -> Result<&'static CaPreset> {
    let trimmed = id.trim();
    ensure!(!trimmed.is_empty(), "CA 预置 ID 不能为空");
    ca_preset(trimmed).ok_or_else(|| {
        let available = BUILTIN_CA_PRESETS
            .iter()
            .map(|preset| preset.id)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::anyhow!("未知 CA 预置：{trimmed}（可选：{available}）")
    })
}

static BUILTIN_CA_AUTHORITIES: LazyLock<
    std::result::Result<Vec<(&'static CaPreset, MitmAuthority)>, String>,
> = LazyLock::new(|| {
    let mut loaded = Vec::with_capacity(BUILTIN_CA_PRESETS.len());
    for preset in BUILTIN_CA_PRESETS {
        let authority = MitmAuthority::from_pem_pair(preset.pem, "")
            .map_err(|error| format!("内置 CA 预置 {} 加载失败：{error}", preset.id))?;
        loaded.push((preset, authority));
    }
    Ok(loaded)
});

/// Parse (once per process) and return every built-in CA preset paired with its authority.
pub fn builtin_ca_authorities() -> Result<Vec<(&'static CaPreset, MitmAuthority)>> {
    BUILTIN_CA_AUTHORITIES
        .as_ref()
        .cloned()
        .map_err(anyhow::Error::msg)
}

/// Look up the cached `MitmAuthority` for a built-in CA preset ID.
pub fn ca_preset_authority(id: &str) -> Result<MitmAuthority> {
    let preset = resolve_ca_preset(id)?;
    builtin_ca_authorities()?
        .into_iter()
        .find_map(|(entry, authority)| (entry.id == preset.id).then_some(authority))
        .ok_or_else(|| anyhow::anyhow!("内置 CA 预置 {} 未加载", preset.id))
}

/// Built-in fallback issuing CAs ordered for broadest automatic compatibility first:
/// `AAA Certificate Services` (2004 root) before `emSign ECC Root CA - G3` (2018 root).
pub fn builtin_fallback_authorities_in_auto_order() -> Result<Vec<MitmAuthority>> {
    let loaded = builtin_ca_authorities()?;
    let mut ordered = Vec::with_capacity(loaded.len());
    for preferred_id in [EMUDHRA_AAA_DV_G3B.id, EMUDHRA_EMSIGN_DV_G3B.id] {
        if let Some((_, authority)) = loaded.iter().find(|(preset, _)| preset.id == preferred_id) {
            ordered.push(authority.clone());
        }
    }
    for (preset, authority) in loaded {
        if preset.id != EMUDHRA_AAA_DV_G3B.id && preset.id != EMUDHRA_EMSIGN_DV_G3B.id {
            ordered.push(authority);
        }
    }
    Ok(ordered)
}

/// Build IPC metadata entries for every built-in CA preset.
pub fn builtin_ca_preset_infos() -> Vec<crate::CaPresetInfo> {
    BUILTIN_CA_PRESETS
        .iter()
        .map(|preset| crate::CaPresetInfo {
            id: preset.id.to_string(),
            display_name: preset.display_name.to_string(),
            description: preset.description.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{
        fingerprint_sha256, load_if_changed_at, save_authority_with_stamp_at,
    };
    use mio_proxy::MitmAuthority;

    #[test]
    fn preset_ids_and_fingerprints_are_unique_and_resolvable() {
        assert_eq!(BUILTIN_CA_PRESETS.len(), 2);
        let infos = builtin_ca_preset_infos();
        assert_eq!(infos.len(), BUILTIN_CA_PRESETS.len());
        for (preset, info) in BUILTIN_CA_PRESETS.iter().zip(&infos) {
            assert_eq!(ca_preset(preset.id), Some(preset));
            assert_eq!(
                ca_preset_by_fingerprint(preset.fingerprint_sha256),
                Some(preset)
            );
            assert_eq!(
                ca_preset_by_fingerprint(&preset.fingerprint_sha256.to_ascii_lowercase()),
                Some(preset)
            );
            assert_eq!(
                resolve_ca_preset(&format!("  {}  ", preset.id)).unwrap(),
                preset
            );
            assert_eq!(info.id, preset.id);
            assert_eq!(info.display_name, preset.display_name);
            assert_eq!(info.description, preset.description);
            assert!(!preset.display_name.is_empty());
            assert!(!preset.description.is_empty());
        }
        assert!(ca_preset("missing").is_none());
        assert!(ca_preset_by_fingerprint("00:11").is_none());
        assert!(resolve_ca_preset("").is_err());
        assert!(resolve_ca_preset("   ").is_err());
        let missing_err = resolve_ca_preset("missing").unwrap_err().to_string();
        assert!(missing_err.contains("missing"));
        assert!(missing_err.contains("emudhra-emsign-dv-g3b"));
        assert!(missing_err.contains("emudhra-aaa-dv-g3b"));
        assert_eq!(
            BUILTIN_CA_PRESETS
                .iter()
                .map(|preset| preset.id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            BUILTIN_CA_PRESETS.len()
        );
        assert_eq!(
            BUILTIN_CA_PRESETS
                .iter()
                .map(|preset| preset.fingerprint_sha256)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            BUILTIN_CA_PRESETS.len()
        );
    }

    #[test]
    fn every_preset_imports_issues_verified_leaf_chain_and_roundtrips_storage() {
        for preset in BUILTIN_CA_PRESETS {
            let authority = MitmAuthority::from_pem_pair(preset.pem, "")
                .unwrap_or_else(|error| panic!("{} 导入失败：{error}", preset.id));
            let chain = authority.certificate_chain_der();
            assert_eq!(chain.len(), preset.chain_len, "{}", preset.id);
            assert_eq!(authority.certificate_der(), chain[0]);
            assert_eq!(
                fingerprint_sha256(&chain[0]),
                preset.fingerprint_sha256,
                "{} 指纹不匹配",
                preset.id
            );
            let spki = authority.spki_sha256_base64().unwrap();
            assert_eq!(spki.len(), 44);

            let leaf_chain = authority
                .issue_leaf_chain_der("lab.example.invalid")
                .unwrap_or_else(|error| panic!("{} 签发 leaf 链失败：{error}", preset.id));
            // Presented TLS chain sends leaf + intermediates, omitting the trailing self-signed root.
            assert_eq!(leaf_chain.len(), preset.chain_len, "{}", preset.id);
            assert_eq!(&leaf_chain[1..], &chain[..chain.len() - 1]);
            let leaf_info =
                mio_proxy::parse_observed_cert("lab.example.invalid", 443, &leaf_chain[0]).unwrap();
            assert_eq!(leaf_info.subject, "CN=lab.example.invalid");
            assert_eq!(leaf_info.sans, vec!["lab.example.invalid"]);

            let dir = tempfile::tempdir().unwrap();
            let identity_dir = dir.path().join("identity");
            let stamp = save_authority_with_stamp_at(&identity_dir, &authority).unwrap();
            let (reloaded, reloaded_stamp) = load_if_changed_at(&identity_dir, None)
                .unwrap()
                .expect("persisted preset CA must reload cleanly");
            assert_eq!(reloaded_stamp.cert_sha256, stamp.cert_sha256);
            assert_eq!(reloaded.certificate_chain_der(), chain);
            let reloaded_leaf_chain = reloaded
                .issue_leaf_chain_der("lab.example.invalid")
                .unwrap();
            assert_eq!(reloaded_leaf_chain.len(), preset.chain_len);
            assert_eq!(&reloaded_leaf_chain[1..], &chain[..chain.len() - 1]);
        }
    }

    #[test]
    fn builtin_fallback_authorities_are_cached_and_prefer_broader_aaa_anchor_first() {
        let fallbacks = builtin_fallback_authorities_in_auto_order().unwrap();
        assert_eq!(fallbacks.len(), BUILTIN_CA_PRESETS.len());
        assert_eq!(
            fingerprint_sha256(&fallbacks[0].certificate_der()),
            EMUDHRA_AAA_DV_G3B.fingerprint_sha256
        );
        assert_eq!(
            fingerprint_sha256(&fallbacks[1].certificate_der()),
            EMUDHRA_EMSIGN_DV_G3B.fingerprint_sha256
        );
        // Repeat call reuses the cached LazyLock instances.
        let second = builtin_fallback_authorities_in_auto_order().unwrap();
        assert_eq!(second[0].certificate_der(), fallbacks[0].certificate_der());
        assert_eq!(second[1].certificate_der(), fallbacks[1].certificate_der());
    }

    #[tokio::test]
    async fn embedded_single_byte_ca_chains_auto_select_end_to_end_alongside_local_ca() {
        use mio_plugin_api::{Header, HttpRequest, HttpVersion, ProjectKey, Uuid};
        use mio_proxy::{
            ProxyConfig, ProxyEndpoint, SendConfig, TlsVersion, UpstreamRoute, UpstreamTls,
            UpstreamTlsOptions, UpstreamTlsProtocolMode,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_util::sync::CancellationToken;

        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_cancel = CancellationToken::new();
        let task_cancel = origin_cancel.clone();
        let origin_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    res = origin_listener.accept() => {
                        let Ok((mut tcp, _)) = res else { break };
                        tokio::spawn(async move {
                            let mut buf = Vec::new();
                            let mut byte = [0u8; 1];
                            while !buf.ends_with(b"\r\n\r\n") && buf.len() < 4096 {
                                if tcp.read_exact(&mut byte).await.is_err() {
                                    return;
                                }
                                buf.push(byte[0]);
                            }
                            let _ = tcp
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                                .await;
                            let _ = tcp.shutdown().await;
                        });
                    }
                }
            }
        });

        // Build two non-revoked multi-cert intermediate chains mirroring the embedded
        // 2-cert (cross-sign) and 3-cert (chained root) preset structures so modern
        // rustls-webpki verifies full chain acceptance end-to-end without distrust blocks.
        let make_intermediate_chain = |depth: usize, label: &str| -> (MitmAuthority, Vec<u8>) {
            let mut root_params = rcgen::CertificateParams::default();
            root_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            root_params.key_usages = vec![
                rcgen::KeyUsagePurpose::KeyCertSign,
                rcgen::KeyUsagePurpose::CrlSign,
            ];
            root_params
                .distinguished_name
                .push(rcgen::DnType::CommonName, format!("{label} Root CA"));
            let root_key = rcgen::KeyPair::generate().unwrap();
            let root_cert = root_params.self_signed(&root_key).unwrap();
            let root_issuer = rcgen::Issuer::new(root_params, root_key);

            if depth == 2 {
                let mut inter_params = rcgen::CertificateParams::default();
                inter_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
                inter_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::KeyCertSign,
                    rcgen::KeyUsagePurpose::CrlSign,
                ];
                inter_params
                    .distinguished_name
                    .push(rcgen::DnType::CommonName, format!("{label} Issuing CA"));
                let inter_key = rcgen::KeyPair::generate().unwrap();
                let inter_cert = inter_params.signed_by(&inter_key, &root_issuer).unwrap();
                let pem = format!("{}{}", inter_cert.pem(), root_cert.pem());
                let auth = MitmAuthority::from_pem_pair(&pem, &inter_key.serialize_pem()).unwrap();
                (auth, root_cert.der().as_ref().to_vec())
            } else {
                let mut mid_params = rcgen::CertificateParams::default();
                mid_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(1));
                mid_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::KeyCertSign,
                    rcgen::KeyUsagePurpose::CrlSign,
                ];
                mid_params
                    .distinguished_name
                    .push(rcgen::DnType::CommonName, format!("{label} Mid CA"));
                let mid_key = rcgen::KeyPair::generate().unwrap();
                let mid_cert = mid_params.signed_by(&mid_key, &root_issuer).unwrap();
                let mid_issuer = rcgen::Issuer::new(mid_params, mid_key);

                let mut inter_params = rcgen::CertificateParams::default();
                inter_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
                inter_params.key_usages = vec![
                    rcgen::KeyUsagePurpose::KeyCertSign,
                    rcgen::KeyUsagePurpose::CrlSign,
                ];
                inter_params
                    .distinguished_name
                    .push(rcgen::DnType::CommonName, format!("{label} Issuing CA"));
                let inter_key = rcgen::KeyPair::generate().unwrap();
                let inter_cert = inter_params.signed_by(&inter_key, &mid_issuer).unwrap();
                let pem = format!("{}{}{}", inter_cert.pem(), mid_cert.pem(), root_cert.pem());
                let auth = MitmAuthority::from_pem_pair(&pem, &inter_key.serialize_pem()).unwrap();
                (auth, root_cert.der().as_ref().to_vec())
            }
        };

        let local_ca = MitmAuthority::generate().unwrap();
        let (chain2_ca, chain2_root_der) = make_intermediate_chain(2, "MIO Auto Chain2");
        let (chain3_ca, chain3_root_der) = make_intermediate_chain(3, "MIO Auto Chain3");
        // Also ensure built-in single-byte presets load cleanly and compose into the pool.
        let mut fallback_cas = vec![chain2_ca, chain3_ca];
        fallback_cas.extend(builtin_fallback_authorities_in_auto_order().unwrap());

        let mut proxy_cfg = ProxyConfig::new(local_ca.clone());
        proxy_cfg.tls.fallback_cas = fallback_cas;
        let (events_tx, _events_rx) = tokio::sync::mpsc::channel(64);
        let mut proxy = mio_proxy::start(
            proxy_cfg,
            ProjectKey {
                id: Uuid::new_v4(),
                generation: 1,
            },
            events_tx,
        )
        .await
        .unwrap();
        let forwarded_url = format!("http://{origin_addr}/check");
        proxy.set_transform(Some(std::sync::Arc::new(
            move |record, response, _, _, _| {
                if response {
                    return Ok(mio_proxy::FlowTransformOutput::Unchanged);
                }
                let mut req = record.request.clone();
                req.url = forwarded_url.clone();
                req.version = HttpVersion::Http11;
                Ok(mio_proxy::FlowTransformOutput::ModifiedRequest(req))
            },
        )));
        let proxy_addr = proxy.address();
        let target_url = format!("https://localhost:{}/check", origin_addr.port());

        let send_once = |root_der: Vec<u8>, cipher_suite_name: &'static str| {
            let url = target_url.clone();
            async move {
                let mut cfg = SendConfig::default();
                cfg.network.upstream_route = UpstreamRoute::Http(ProxyEndpoint {
                    host: "127.0.0.1".into(),
                    port: proxy_addr.port(),
                    credentials: None,
                });
                cfg.tls.trust = UpstreamTls::CustomRoots {
                    certificates_der: vec![root_der],
                    include_system: false,
                };
                cfg.tls.options = UpstreamTlsOptions {
                    protocol_mode: UpstreamTlsProtocolMode::Custom,
                    custom_protocols: vec![TlsVersion::Tls13],
                    custom_cipher_suites: vec![cipher_suite_name.to_owned()],
                    ..UpstreamTlsOptions::default()
                };
                cfg.http.version = Some(HttpVersion::Http11);
                let req = HttpRequest {
                    method: "GET".into(),
                    url,
                    version: HttpVersion::Http11,
                    headers: vec![Header {
                        name: "Host".into(),
                        value: format!("localhost:{}", origin_addr.port()).into_bytes(),
                    }],
                    body: Vec::new(),
                    trailers: Vec::new(),
                };
                mio_proxy::send(req, cfg, CancellationToken::new()).await
            }
        };

        // 1. Client trusting local MIO Root CA succeeds immediately on attempt #1.
        let r_local = send_once(local_ca.certificate_der(), "TLS13_AES_256_GCM_SHA384")
            .await
            .expect("local CA client must succeed immediately");
        assert_eq!(r_local.status, 200);

        // 2. Client trusting ONLY the 2-cert chain root auto-selects fallback #1.
        assert!(
            send_once(chain2_root_der.clone(), "TLS13_AES_128_GCM_SHA256")
                .await
                .is_err()
        );
        let r_chain2 = send_once(chain2_root_der, "TLS13_AES_128_GCM_SHA256")
            .await
            .expect("2-cert root client must automatically select intermediate fallback #1");
        assert_eq!(r_chain2.status, 200);

        // 3. Client trusting ONLY the 3-cert chain root auto-selects fallback #2.
        assert!(
            send_once(chain3_root_der.clone(), "TLS13_CHACHA20_POLY1305_SHA256")
                .await
                .is_err()
        );
        assert!(
            send_once(chain3_root_der.clone(), "TLS13_CHACHA20_POLY1305_SHA256")
                .await
                .is_err()
        );
        let r_chain3 = send_once(chain3_root_der, "TLS13_CHACHA20_POLY1305_SHA256")
            .await
            .expect("3-cert root client must automatically select intermediate fallback #2");
        assert_eq!(r_chain3.status, 200);

        // 4. Local CA client still works immediately with zero cross-client conflict.
        let r_local_again = send_once(local_ca.certificate_der(), "TLS13_AES_256_GCM_SHA384")
            .await
            .expect("local CA client must remain pinned");
        assert_eq!(r_local_again.status, 200);

        proxy.stop().await.unwrap();
        origin_cancel.cancel();
        let _ = origin_task.await;
    }
}
