use super::*;
use tokio_rustls::rustls::crypto::ring::cipher_suite;

fn build_client_config(
    trusted_ca_der: &[u8],
    suites: Vec<rustls::SupportedCipherSuite>,
) -> Arc<rustls::ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(trusted_ca_der.to_vec()))
        .unwrap();
    let provider = Arc::new(rustls::crypto::CryptoProvider {
        cipher_suites: suites,
        ..rustls::crypto::ring::default_provider()
    });
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

async fn connect_and_get(
    proxy_addr: SocketAddr,
    origin_addr: SocketAddr,
    tls_cfg: Arc<rustls::ClientConfig>,
) -> Result<String, String> {
    let authority = format!("localhost:{}", origin_addr.port());
    let mut tcp = TcpStream::connect(proxy_addr)
        .await
        .map_err(|e| format!("tcp connect: {e}"))?;
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write connect: {e}"))?;
    let mut resp_head = Vec::new();
    let mut byte = [0u8; 1];
    while !resp_head.ends_with(b"\r\n\r\n") {
        let n = tcp
            .read(&mut byte)
            .await
            .map_err(|e| format!("read connect: {e}"))?;
        if n == 0 {
            return Err("eof reading CONNECT response".into());
        }
        resp_head.push(byte[0]);
    }
    let head_str = String::from_utf8_lossy(&resp_head);
    if !head_str.starts_with("HTTP/1.1 200") {
        return Err(format!("CONNECT rejected: {head_str}"));
    }

    let connector = TlsConnector::from(tls_cfg);
    let server_name = ServerName::try_from("localhost").unwrap();
    let mut tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("tls handshake: {e}"))?;
    let http_req = format!(
        "GET /auto-ca-check HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(http_req.as_bytes())
        .await
        .map_err(|e| format!("write http: {e}"))?;
    let mut body = Vec::new();
    tls.read_to_end(&mut body)
        .await
        .map_err(|e| format!("read http: {e}"))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn connect_send_hello_and_abruptly_drop(
    proxy_addr: SocketAddr,
    origin_addr: SocketAddr,
    suites: Vec<rustls::SupportedCipherSuite>,
) {
    let authority = format!("localhost:{}", origin_addr.port());
    let mut tcp = TcpStream::connect(proxy_addr).await.unwrap();
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    tcp.write_all(req.as_bytes()).await.unwrap();
    let mut resp_head = Vec::new();
    let mut byte = [0u8; 1];
    while !resp_head.ends_with(b"\r\n\r\n") {
        tcp.read_exact(&mut byte).await.unwrap();
        resp_head.push(byte[0]);
    }
    assert!(String::from_utf8_lossy(&resp_head).starts_with("HTTP/1.1 200"));

    // Build a genuine ClientHello matching `suites`, send it, read the server's
    // ServerHello + Certificate flight, then drop TCP without sending a TLS alert.
    let provider = Arc::new(rustls::crypto::CryptoProvider {
        cipher_suites: suites,
        ..rustls::crypto::ring::default_provider()
    });
    let client_cfg = Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth(),
    );
    let mut conn =
        rustls::ClientConnection::new(client_cfg, ServerName::try_from("localhost").unwrap())
            .unwrap();
    let mut hello_bytes = Vec::new();
    conn.write_tls(&mut hello_bytes).unwrap();
    tcp.write_all(&hello_bytes).await.unwrap();
    let mut server_flight = [0u8; 512];
    let n = tokio::time::timeout(DEADLINE, tcp.read(&mut server_flight))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0, "server must reply with ServerHello/Certificate");
    drop(tcp);
}

#[tokio::test]
async fn auto_ca_selects_matching_ca_per_client_without_manual_switch() {
    let origin = Origin::start(Some((CertificateKind::Valid, false)), false).await;
    let origin_ca = origin.certificate.clone().unwrap();
    let ca_primary = MitmAuthority::generate().unwrap();
    let ca_fallback_1 = MitmAuthority::generate().unwrap();
    let ca_fallback_2 = MitmAuthority::generate().unwrap();

    let mut cfg = ProxyConfig::new(ca_primary.clone());
    cfg.tls.fallback_cas = vec![ca_fallback_1.clone(), ca_fallback_2.clone()];
    cfg.tls.upstream.trust = UpstreamTls::CustomRoots {
        certificates_der: vec![origin_ca],
        include_system: false,
    };
    let (events_tx, _events_rx) = mpsc::channel(64);
    let mut handle = mio_proxy::start(
        cfg,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
        .await
        .unwrap();
    let proxy_addr = handle.address();

    // Three distinct client TLS profiles all arriving from 127.0.0.1 simultaneously.
    let client_a = build_client_config(
        &ca_primary.certificate_der(),
        vec![
            cipher_suite::TLS13_AES_256_GCM_SHA384,
            cipher_suite::TLS13_AES_128_GCM_SHA256,
        ],
    );
    let client_b = build_client_config(
        &ca_fallback_1.certificate_der(),
        vec![cipher_suite::TLS13_AES_128_GCM_SHA256],
    );
    let client_c = build_client_config(
        &ca_fallback_2.certificate_der(),
        vec![cipher_suite::TLS13_CHACHA20_POLY1305_SHA256],
    );

    // Client A trusts primary CA -> succeeds on the very first attempt.
    let resp_a1 = connect_and_get(proxy_addr, origin.address, client_a.clone())
        .await
        .expect("client A should succeed on attempt #1 with primary CA");
    assert!(resp_a1.contains("200 OK"));

    // Client B trusts only fallback #1 -> rejects primary on #1, auto-switches and succeeds on #2.
    assert!(
        connect_and_get(proxy_addr, origin.address, client_b.clone())
            .await
            .is_err(),
        "client B should reject primary CA on first probe"
    );
    let resp_b2 = connect_and_get(proxy_addr, origin.address, client_b.clone())
        .await
        .expect("client B should automatically succeed on attempt #2 with fallback #1");
    assert!(resp_b2.contains("200 OK"));
    // Cached: subsequent connection succeeds immediately on first try.
    let resp_b3 = connect_and_get(proxy_addr, origin.address, client_b.clone())
        .await
        .expect("client B should stay pinned to fallback #1");
    assert!(resp_b3.contains("200 OK"));

    // Client C trusts only fallback #2 -> rejects primary (#1) and fallback #1 (#2), succeeds on #3.
    assert!(
        connect_and_get(proxy_addr, origin.address, client_c.clone())
            .await
            .is_err()
    );
    assert!(
        connect_and_get(proxy_addr, origin.address, client_c.clone())
            .await
            .is_err()
    );
    let resp_c3 = connect_and_get(proxy_addr, origin.address, client_c.clone())
        .await
        .expect("client C should automatically succeed on attempt #3 with fallback #2");
    assert!(resp_c3.contains("200 OK"));
    let resp_c4 = connect_and_get(proxy_addr, origin.address, client_c.clone())
        .await
        .expect("client C should stay pinned to fallback #2");
    assert!(resp_c4.contains("200 OK"));

    // Client A still works immediately on attempt #1 with zero interference from B and C.
    let resp_a2 = connect_and_get(proxy_addr, origin.address, client_a)
        .await
        .expect("client A must remain pinned to primary CA");
    assert!(resp_a2.contains("200 OK"));

    handle.stop().await.unwrap();
    origin.stop().await;
}

#[tokio::test]
async fn auto_ca_advances_after_abrupt_tcp_close_and_only_signals_failure_when_exhausted() {
    let origin = Origin::start(Some((CertificateKind::Valid, false)), false).await;
    let origin_ca = origin.certificate.clone().unwrap();
    let ca_primary = MitmAuthority::generate().unwrap();
    let ca_fallback = MitmAuthority::generate().unwrap();
    let ca_unrelated = MitmAuthority::generate().unwrap();

    let tls_failure_count = Arc::new(AtomicUsize::new(0));
    let fail_counter = tls_failure_count.clone();

    let mut cfg = ProxyConfig::new(ca_primary);
    cfg.tls.fallback_cas = vec![ca_fallback.clone()];
    cfg.tls.upstream.trust = UpstreamTls::CustomRoots {
        certificates_der: vec![origin_ca],
        include_system: false,
    };
    cfg.tls.on_client_tls_failure = Some(Arc::new(move |_host, _port| {
        fail_counter.fetch_add(1, Ordering::SeqCst);
    }));
    let (events_tx, _events_rx) = mpsc::channel(64);
    let mut handle = mio_proxy::start(
        cfg,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
        .await
        .unwrap();
    let proxy_addr = handle.address();

    // 1. Abrupt TCP drop after ServerHello+Certificate (no TLS alert) still advances to fallback.
    let drop_suites = vec![cipher_suite::TLS13_AES_128_GCM_SHA256];
    connect_send_hello_and_abruptly_drop(proxy_addr, origin.address, drop_suites.clone()).await;
    // Allow server task to observe EOF and record rejection.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let client_fallback = build_client_config(&ca_fallback.certificate_der(), drop_suites);
    let resp = connect_and_get(proxy_addr, origin.address, client_fallback)
        .await
        .expect("after abrupt drop on primary, next connection must automatically use fallback");
    assert!(resp.contains("200 OK"));
    assert_eq!(tls_failure_count.load(Ordering::SeqCst), 0);

    // 2. Client trusting none of the pool CAs triggers `on_client_tls_failure` ONLY after
    //    exhausting every candidate in the pool.
    let pinned_client = build_client_config(
        &ca_unrelated.certificate_der(),
        vec![cipher_suite::TLS13_CHACHA20_POLY1305_SHA256],
    );
    assert!(
        connect_and_get(proxy_addr, origin.address, pinned_client.clone())
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        tls_failure_count.load(Ordering::SeqCst),
        0,
        "must not fire TLS failure callback before trying fallback CAs"
    );
    assert!(
        connect_and_get(proxy_addr, origin.address, pinned_client)
            .await
            .is_err()
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        tls_failure_count.load(Ordering::SeqCst),
        1,
        "must fire TLS failure callback once all candidate CAs are exhausted"
    );

    handle.stop().await.unwrap();
    origin.stop().await;
}
