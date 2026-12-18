use super::*;
use std::net::IpAddr;

async fn connect_http10_tunnel(address: SocketAddr, authority: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(format!("CONNECT {authority} HTTP/1.0\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        assert!(header.len() < 8192);
        header.push(
            tokio::time::timeout(DEADLINE, stream.read_u8())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert!(
        header.starts_with(b"HTTP/1.1 200") || header.starts_with(b"HTTP/1.0 200"),
        "unexpected CONNECT response: {}",
        String::from_utf8_lossy(&header)
    );
    stream
}

async fn socks5_connect_ipv4(proxy_addr: SocketAddr, ip: Ipv4Addr, port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method_reply = [0u8; 2];
    stream.read_exact(&mut method_reply).await.unwrap();
    assert_eq!(method_reply, [0x05, 0x00]);

    let mut req = vec![0x05, 0x01, 0x00, 0x01];
    req.extend_from_slice(&ip.octets());
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await.unwrap();

    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply[..2], &[0x05, 0x00]);
    stream
}

async fn next_complete_flow(events: &mut mpsc::Receiver<ProxyEvent>) -> mio_plugin_api::FlowRecord {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let ProxyEvent::Captured { record, .. } = events.recv().await.unwrap()
                && record.summary.state == FlowState::Complete
            {
                return record;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn ip_connect_signs_leaf_from_sni_and_captures_sni_url() {
    let origin = Origin::start(Some((CertificateKind::Valid, false)), false).await;
    let (mut proxy, ca, mut events) = proxy(&origin, false).await;
    let tls_port = origin.address.port();
    let ip_authority = format!("127.0.0.1:{tls_port}");

    let tunnel = connect_http10_tunnel(proxy.address(), &ip_authority).await;
    let mut tls = tokio::time::timeout(
        DEADLINE,
        tls_connector(ca, false).connect(ServerName::try_from("localhost").unwrap(), tunnel),
    )
    .await
    .unwrap()
    .expect("proxy must issue SNI-matching leaf cert when CONNECT target is an IP");
    tls.write_all(b"GET /sni-ip HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tokio::time::timeout(DEADLINE, tls.read_to_end(&mut resp))
        .await
        .unwrap()
        .unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200"));

    let record = next_complete_flow(&mut events).await;
    assert_eq!(record.request.url, format!("https://localhost:{tls_port}/sni-ip"));

    proxy.stop().await.unwrap();
    origin.stop().await;
}

#[tokio::test]
async fn ip_connect_without_sni_signs_ip_cert_and_captures_ip_url() {
    let origin = Origin::start(Some((CertificateKind::Valid, false)), false).await;
    let (mut proxy, ca, mut events) = proxy(&origin, false).await;
    let tls_port = origin.address.port();
    let ip_authority = format!("127.0.0.1:{tls_port}");

    let tunnel = connect_http10_tunnel(proxy.address(), &ip_authority).await;
    let mut tls = tokio::time::timeout(
        DEADLINE,
        tls_connector(ca, false).connect(ServerName::from(IpAddr::V4(Ipv4Addr::LOCALHOST)), tunnel),
    )
    .await
    .unwrap()
    .expect("proxy must fall back to IP leaf cert when ClientHello has no SNI");
    tls.write_all(
        format!("GET /no-sni-ip HTTP/1.1\r\nHost: {ip_authority}\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut resp = Vec::new();
    tokio::time::timeout(DEADLINE, tls.read_to_end(&mut resp))
        .await
        .unwrap()
        .unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200"));

    let record = next_complete_flow(&mut events).await;
    assert_eq!(
        record.request.url,
        format!("https://127.0.0.1:{tls_port}/no-sni-ip")
    );

    proxy.stop().await.unwrap();
    origin.stop().await;
}

#[tokio::test]
async fn ip_connect_routes_plaintext_http_to_connect_ip_preserving_host_header() {
    let mut origin = Origin::start(None, false).await;
    let (mut proxy, _, mut events) = proxy(&origin, false).await;
    let http_port = origin.address.port();
    let ip_authority = format!("127.0.0.1:{http_port}");

    let mut tunnel = connect_http10_tunnel(proxy.address(), &ip_authority).await;
    tunnel
        .write_all(
            b"GET /plain-via-connect HTTP/1.1\r\nHost: lab-plain.invalid\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut resp = Vec::new();
    tokio::time::timeout(DEADLINE, tunnel.read_to_end(&mut resp))
        .await
        .unwrap()
        .unwrap();
    assert!(
        resp.starts_with(b"HTTP/1.1 200"),
        "expected 200 OK, got: {}",
        String::from_utf8_lossy(&resp)
    );

    let OriginEvent::Request { headers, .. } = origin.next().await else {
        panic!("expected origin request");
    };
    let host_header = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, val)| String::from_utf8_lossy(val).into_owned());
    assert_eq!(host_header.as_deref(), Some("lab-plain.invalid"));

    let record = next_complete_flow(&mut events).await;
    assert_eq!(
        record.request.url,
        format!("http://127.0.0.1:{http_port}/plain-via-connect")
    );

    proxy.stop().await.unwrap();
    origin.stop().await;
}

#[tokio::test]
async fn ip_connect_sni_triggers_ssl_passthrough_for_matching_sni() {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
    let ca_key = KeyPair::generate().unwrap();
    let origin_ca_der = ca.self_signed(&ca_key).unwrap().der().to_vec();
    let issuer = Issuer::new(ca, ca_key);

    let leaf_params = CertificateParams::new(vec!["pinned.example.invalid".into()]).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let expected_leaf_der = leaf_params
        .signed_by(&leaf_key, &issuer)
        .unwrap()
        .der()
        .to_vec();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(expected_leaf_der.clone())],
            PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        )
        .unwrap();
    server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let origin_addr = listener.local_addr().unwrap();
    let origin_port = origin_addr.port();
    let origin_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let mut req_buf = Vec::new();
        while !req_buf.ends_with(b"\r\n\r\n") {
            assert!(req_buf.len() < 4096);
            req_buf.push(tls.read_u8().await.unwrap());
        }
        assert!(req_buf.starts_with(b"GET /pinned HTTP/1.1\r\n"));
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\npinned-ok!")
            .await
            .unwrap();
        tls.flush().await.unwrap();
        let _ = tls.shutdown().await;
    });

    let mitm_ca = MitmAuthority::generate().unwrap();
    let mitm_ca_der = mitm_ca.certificate_der();
    let mut config = ProxyConfig::new(mitm_ca);
    config.limits.request_timeout = DEADLINE;
    config.network.hostname_overrides = Arc::from([(
        String::from("pinned.example.invalid"),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )]);
    config.hooks.ssl_pass_through = Some(Arc::new(move |host, port| {
        host.eq_ignore_ascii_case("pinned.example.invalid") && port == origin_port
    }));
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let mut proxy = mio_proxy::start(
        config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
    .await
    .unwrap();

    let tunnel = connect_http10_tunnel(proxy.address(), &format!("127.0.0.1:{origin_port}")).await;
    let mut client_tls = tokio::time::timeout(
        DEADLINE,
        tls_connector(origin_ca_der, false)
            .connect(ServerName::try_from("pinned.example.invalid").unwrap(), tunnel),
    )
    .await
    .unwrap()
    .expect("SNI-matched passthrough tunnel must deliver origin certificate");
    let peer_certs = client_tls.get_ref().1.peer_certificates().unwrap();
    assert_eq!(peer_certs[0].as_ref(), expected_leaf_der.as_slice());
    assert_ne!(peer_certs[0].as_ref(), mitm_ca_der.as_slice());

    client_tls
        .write_all(b"GET /pinned HTTP/1.1\r\nHost: pinned.example.invalid\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    tokio::time::timeout(DEADLINE, client_tls.read_to_end(&mut resp))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&resp);
    assert!(text.starts_with("HTTP/1.1 200 OK"));
    assert!(text.ends_with("pinned-ok!"));
    assert!(events_rx.try_recv().is_err());

    proxy.stop().await.unwrap();
    tokio::time::timeout(DEADLINE, origin_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn ip_connect_and_socks5_passthrough_raw_binary_and_ignore_zero_byte_close() {
    let echo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    let echo_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let echo_hits_task = Arc::clone(&echo_hits);
    let echo_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = echo_listener.accept().await.unwrap();
            echo_hits_task.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 64];
            let n = sock.read(&mut buf).await.unwrap();
            let mut reply = b"ECHO:".to_vec();
            reply.extend_from_slice(&buf[..n]);
            sock.write_all(&reply).await.unwrap();
            let _ = sock.shutdown().await;
        }
    });

    let ca = MitmAuthority::generate().unwrap();
    let mut config = ProxyConfig::new(ca);
    config.limits.request_timeout = DEADLINE;
    let (events_tx, mut events) = mpsc::channel(16);
    let mut proxy = mio_proxy::start(
        config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
    .await
    .unwrap();
    let authority = format!("127.0.0.1:{echo_port}");

    // 1. Clean 0-byte close on CONNECT emits no failed record.
    let empty_tunnel = connect_http10_tunnel(proxy.address(), &authority).await;
    drop(empty_tunnel);

    // 2. Clean 0-byte close on SOCKS5 emits no failed record.
    let empty_socks5 = socks5_connect_ipv4(proxy.address(), Ipv4Addr::LOCALHOST, echo_port).await;
    drop(empty_socks5);

    // 3. Non-HTTP, non-TLS raw binary over CONNECT passes straight through to the TCP peer.
    let probe_connect = b"\x01\x02\x03\x04RAW_BINARY_CONNECT\n";
    let mut raw_connect = connect_http10_tunnel(proxy.address(), &authority).await;
    raw_connect.write_all(probe_connect).await.unwrap();
    let mut reply_connect = Vec::new();
    tokio::time::timeout(DEADLINE, raw_connect.read_to_end(&mut reply_connect))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply_connect, [b"ECHO:".as_slice(), probe_connect].concat());

    // 4. Non-HTTP, non-TLS raw binary over SOCKS5 passes straight through to the TCP peer.
    let probe_socks5 = b"\x80\x02\x00\x01RAW_BINARY_SOCKS5\n";
    let mut raw_socks5 = socks5_connect_ipv4(proxy.address(), Ipv4Addr::LOCALHOST, echo_port).await;
    raw_socks5.write_all(probe_socks5).await.unwrap();
    let mut reply_socks5 = Vec::new();
    tokio::time::timeout(DEADLINE, raw_socks5.read_to_end(&mut reply_socks5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply_socks5, [b"ECHO:".as_slice(), probe_socks5].concat());

    proxy.stop().await.unwrap();
    tokio::time::timeout(DEADLINE, echo_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(echo_hits.load(Ordering::SeqCst), 2);
    assert!(
        events.try_recv().is_err(),
        "raw binary passthrough and 0-byte closes must not emit failed CONNECT records"
    );
}

#[tokio::test]
async fn socks5_ipv4_uses_sni_for_tls_and_preserves_host_on_plaintext_http() {
    // 1. Plaintext HTTP over SOCKS5 IPv4 tunnel preserving unresolvable Host header
    let mut origin_http = Origin::start(None, false).await;
    let (mut proxy_http, _, mut events_http) = proxy(&origin_http, false).await;
    let http_port = origin_http.address.port();

    let mut plain_sock =
        socks5_connect_ipv4(proxy_http.address(), Ipv4Addr::LOCALHOST, http_port).await;
    plain_sock
        .write_all(
            b"GET /socks5-ip-plain HTTP/1.1\r\nHost: lab-plain.invalid\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut plain_resp = Vec::new();
    tokio::time::timeout(DEADLINE, plain_sock.read_to_end(&mut plain_resp))
        .await
        .unwrap()
        .unwrap();
    assert!(plain_resp.starts_with(b"HTTP/1.1 200"));
    let OriginEvent::Request { headers, .. } = origin_http.next().await else {
        panic!("expected origin request");
    };
    let host_hdr = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, val)| String::from_utf8_lossy(val).into_owned());
    assert_eq!(host_hdr.as_deref(), Some("lab-plain.invalid"));
    let plain_record = next_complete_flow(&mut events_http).await;
    assert_eq!(
        plain_record.request.url,
        format!("http://127.0.0.1:{http_port}/socks5-ip-plain")
    );
    proxy_http.stop().await.unwrap();
    origin_http.stop().await;

    // 2. HTTPS MITM over SOCKS5 IPv4 tunnel using SNI for leaf certificate and URL
    let origin_tls = Origin::start(Some((CertificateKind::Valid, false)), false).await;
    let (mut proxy_tls, ca_der, mut events_tls) = proxy(&origin_tls, false).await;
    let tls_port = origin_tls.address.port();

    let tls_sock = socks5_connect_ipv4(proxy_tls.address(), Ipv4Addr::LOCALHOST, tls_port).await;
    let mut tls_conn = tokio::time::timeout(
        DEADLINE,
        tls_connector(ca_der, false).connect(ServerName::try_from("localhost").unwrap(), tls_sock),
    )
    .await
    .unwrap()
    .unwrap();
    tls_conn
        .write_all(b"GET /socks5-ip-sni HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut tls_resp = Vec::new();
    tokio::time::timeout(DEADLINE, tls_conn.read_to_end(&mut tls_resp))
        .await
        .unwrap()
        .unwrap();
    assert!(tls_resp.starts_with(b"HTTP/1.1 200"));
    let tls_record = next_complete_flow(&mut events_tls).await;
    assert_eq!(
        tls_record.request.url,
        format!("https://localhost:{tls_port}/socks5-ip-sni")
    );
    proxy_tls.stop().await.unwrap();
    origin_tls.stop().await;
}

#[tokio::test]
async fn fragmented_client_hello_over_ip_connect_still_matches_ssl_passthrough_by_sni() {
    use tokio_rustls::TlsAcceptor;

    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
    let ca_key = KeyPair::generate().unwrap();
    let origin_ca_der = ca.self_signed(&ca_key).unwrap().der().to_vec();
    let issuer = Issuer::new(ca, ca_key);

    let leaf_params = CertificateParams::new(vec!["frag-pinned.example.invalid".into()]).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let expected_leaf_der = leaf_params
        .signed_by(&leaf_key, &issuer)
        .unwrap()
        .der()
        .to_vec();

    let mut server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(expected_leaf_der)],
        PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
    )
    .unwrap();
    server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let origin_port = listener.local_addr().unwrap().port();
    let origin_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let mut req_buf = Vec::new();
        while !req_buf.ends_with(b"\r\n\r\n") {
            assert!(req_buf.len() < 4096);
            req_buf.push(tls.read_u8().await.unwrap());
        }
        tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfrag-ok")
            .await
            .unwrap();
        let _ = tls.shutdown().await;
    });

    let mitm_ca = MitmAuthority::generate().unwrap();
    let mut config = ProxyConfig::new(mitm_ca);
    config.limits.request_timeout = DEADLINE;
    config.network.hostname_overrides = Arc::from([(
        String::from("frag-pinned.example.invalid"),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )]);
    config.hooks.ssl_pass_through = Some(Arc::new(move |host, port| {
        host.eq_ignore_ascii_case("frag-pinned.example.invalid") && port == origin_port
    }));
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let mut proxy = mio_proxy::start(
        config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
    .await
    .unwrap();

    // Build ClientHello first and split it into two delayed writes before SNI bytes arrive.
    let client_cfg = {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(origin_ca_der))
            .unwrap();
        let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    };
    let mut client_conn = rustls::ClientConnection::new(
        client_cfg,
        ServerName::try_from("frag-pinned.example.invalid").unwrap(),
    )
    .unwrap();
    let mut hello = Vec::new();
    while client_conn.wants_write() {
        client_conn.write_tls(&mut hello).unwrap();
    }
    assert!(hello.len() > 20);

    let mut tunnel =
        connect_http10_tunnel(proxy.address(), &format!("127.0.0.1:{origin_port}")).await;
    tunnel.write_all(&hello[..12]).await.unwrap();
    tunnel.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    tunnel.write_all(&hello[12..]).await.unwrap();
    tunnel.flush().await.unwrap();

    let mut tls_buf = [0u8; 8192];
    let mut app_done = false;
    while !app_done {
        let n = tokio::time::timeout(DEADLINE, tunnel.read(&mut tls_buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "EOF before TLS handshake/response");
        let mut rd = std::io::Cursor::new(&tls_buf[..n]);
        client_conn.read_tls(&mut rd).unwrap();
        let state = client_conn.process_new_packets().unwrap();
        if !client_conn.is_handshaking() && client_conn.wants_write() {
            let mut out = Vec::new();
            client_conn.write_tls(&mut out).unwrap();
            tunnel.write_all(&out).await.unwrap();
        }
        if !client_conn.is_handshaking() {
            use std::io::{Read as _, Write as _};
            client_conn
                .writer()
                .write_all(
                    b"GET /frag HTTP/1.1\r\nHost: frag-pinned.example.invalid\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let mut out = Vec::new();
            while client_conn.wants_write() {
                client_conn.write_tls(&mut out).unwrap();
            }
            if !out.is_empty() {
                tunnel.write_all(&out).await.unwrap();
            }
            if state.plaintext_bytes_to_read() > 0 {
                let mut plain = vec![0u8; state.plaintext_bytes_to_read()];
                client_conn.reader().read_exact(&mut plain).unwrap();
                if String::from_utf8_lossy(&plain).contains("frag-ok") {
                    app_done = true;
                }
            }
        }
    }
    assert!(events_rx.try_recv().is_err());

    proxy.stop().await.unwrap();
    tokio::time::timeout(DEADLINE, origin_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn ip_connect_and_socks5_with_unresolvable_sni_preserve_dial_ip_and_upstream_sni() {
    let sni_host = "pinned-unresolvable.example.invalid";
    let mut origin_ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    origin_ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    origin_ca.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let origin_ca_key = KeyPair::generate().unwrap();
    let origin_ca_der = origin_ca.self_signed(&origin_ca_key).unwrap().der().to_vec();
    let issuer = Issuer::new(origin_ca, origin_ca_key);
    let leaf_params = CertificateParams::new(vec![sni_host.to_string()]).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let mut server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
    )
    .unwrap();
    server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let origin_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let (sni_tx, mut sni_rx) = mpsc::channel::<Option<String>>(8);
    let origin_task = tokio::spawn(async move {
        for _ in 0..3 {
            let (tcp, _) = origin_listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let seen_sni = tls.get_ref().1.server_name().map(str::to_owned);
            sni_tx.send(seen_sni).await.unwrap();
            let mut req_buf = [0u8; 4096];
            let n = tls.read(&mut req_buf).await.unwrap();
            assert!(n > 0);
            tls.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndial-ip-ok",
            )
            .await
            .unwrap();
            let _ = tls.shutdown().await;
        }
    });

    // Notice: NO hostname_overrides configured at all; proxy MUST dial the original IP 127.0.0.1!
    let ca = MitmAuthority::generate().unwrap();
    let ca_der = ca.certificate_der().to_vec();
    let mut config = ProxyConfig::new(ca.clone());
    config.tls.upstream.trust = UpstreamTls::CustomRoots {
        certificates_der: vec![origin_ca_der.clone()],
        include_system: false,
    };
    config.limits.request_timeout = DEADLINE;
    let (events_tx, mut events_rx) = mpsc::channel(32);
    let mut proxy = mio_proxy::start(
        config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
    .await
    .unwrap();

    let ip_authority = format!("127.0.0.1:{origin_port}");

    // 1. HTTP CONNECT 127.0.0.1:<port> with unresolvable SNI -> MITM succeeds via original IP.
    let tunnel = connect_http10_tunnel(proxy.address(), &ip_authority).await;
    let mut tls = tokio::time::timeout(
        DEADLINE,
        tls_connector(ca_der.clone(), false)
            .connect(ServerName::try_from(sni_host).unwrap(), tunnel),
    )
    .await
    .unwrap()
    .unwrap();
    tls.write_all(
        format!("GET /via-connect HTTP/1.1\r\nHost: {sni_host}\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut resp = Vec::new();
    tokio::time::timeout(DEADLINE, tls.read_to_end(&mut resp))
        .await
        .unwrap()
        .unwrap();
    assert!(
        resp.starts_with(b"HTTP/1.1 200") && resp.ends_with(b"dial-ip-ok"),
        "unexpected CONNECT response: {}",
        String::from_utf8_lossy(&resp)
    );
    assert_eq!(sni_rx.recv().await.unwrap().as_deref(), Some(sni_host));
    let rec1 = next_complete_flow(&mut events_rx).await;
    assert_eq!(rec1.request.url, format!("https://{sni_host}:{origin_port}/via-connect"));

    // 2. SOCKS5 IPv4 127.0.0.1:<port> with unresolvable SNI -> MITM succeeds via original IP.
    let s5 = socks5_connect_ipv4(proxy.address(), Ipv4Addr::LOCALHOST, origin_port).await;
    let mut tls2 = tokio::time::timeout(
        DEADLINE,
        tls_connector(ca_der, false).connect(ServerName::try_from(sni_host).unwrap(), s5),
    )
    .await
    .unwrap()
    .unwrap();
    tls2.write_all(
        format!("GET /via-socks5 HTTP/1.1\r\nHost: {sni_host}\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut resp2 = Vec::new();
    tokio::time::timeout(DEADLINE, tls2.read_to_end(&mut resp2))
        .await
        .unwrap()
        .unwrap();
    assert!(
        resp2.starts_with(b"HTTP/1.1 200") && resp2.ends_with(b"dial-ip-ok"),
        "unexpected SOCKS5 response: {}",
        String::from_utf8_lossy(&resp2)
    );
    assert_eq!(sni_rx.recv().await.unwrap().as_deref(), Some(sni_host));
    let rec2 = next_complete_flow(&mut events_rx).await;
    assert_eq!(rec2.request.url, format!("https://{sni_host}:{origin_port}/via-socks5"));

    proxy.stop().await.unwrap();

    // 3. SSL passthrough over CONNECT 127.0.0.1:<port> + unresolvable SNI (no hostname_overrides).
    let mut pt_config = ProxyConfig::new(ca);
    pt_config.limits.request_timeout = DEADLINE;
    pt_config.hooks.ssl_pass_through = Some(Arc::new(move |host, port| {
        host.eq_ignore_ascii_case(sni_host) && port == origin_port
    }));
    let (pt_events_tx, mut pt_events_rx) = mpsc::channel(16);
    let mut pt_proxy = mio_proxy::start(
        pt_config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        pt_events_tx,
    )
    .await
    .unwrap();

    let pt_client_cfg = {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(origin_ca_der))
            .unwrap();
        let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
    };
    let pt_tunnel = connect_http10_tunnel(pt_proxy.address(), &ip_authority).await;
    let mut pt_tls = tokio::time::timeout(
        DEADLINE,
        pt_client_cfg.connect(ServerName::try_from(sni_host).unwrap(), pt_tunnel),
    )
    .await
    .unwrap()
    .unwrap();
    pt_tls
        .write_all(
            format!("GET /via-pt HTTP/1.1\r\nHost: {sni_host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut resp3 = Vec::new();
    tokio::time::timeout(DEADLINE, pt_tls.read_to_end(&mut resp3))
        .await
        .unwrap()
        .unwrap();
    assert!(resp3.starts_with(b"HTTP/1.1 200"));
    assert_eq!(sni_rx.recv().await.unwrap().as_deref(), Some(sni_host));
    assert!(pt_events_rx.try_recv().is_err());

    pt_proxy.stop().await.unwrap();
    tokio::time::timeout(DEADLINE, origin_task)
        .await
        .unwrap()
        .unwrap();
}

fn make_origin_cert(host: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
    let ca_key = KeyPair::generate().unwrap();
    let origin_ca_der = ca.self_signed(&ca_key).unwrap().der().to_vec();
    let issuer = Issuer::new(ca, ca_key);

    let leaf_params = CertificateParams::new(vec![host.into()]).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_der = leaf_params
        .signed_by(&leaf_key, &issuer)
        .unwrap()
        .der()
        .to_vec();
    (origin_ca_der, leaf_der, leaf_key.serialize_der())
}

struct ExtIo<T> {
    inner: T,
    ext: rama::extensions::Extensions,
}

impl<T> ExtIo<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            ext: rama::extensions::Extensions::new(),
        }
    }
}

impl<T> rama::extensions::ExtensionsRef for ExtIo<T> {
    fn extensions(&self) -> &rama::extensions::Extensions {
        &self.ext
    }
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ExtIo<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for ExtIo<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn mitm_mirrors_client_tls_cipher_and_kx_group_order_upstream() {
    use rustls::crypto::ring::{cipher_suite, kx_group};

    let (origin_ca_der, leaf_der, leaf_key) = make_origin_cert("mirror-tls.example.invalid");
    let server_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(leaf_der)],
            PrivateKeyDer::try_from(leaf_key).unwrap(),
        )
        .unwrap(),
    );

    let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let (observed_tx, mut observed_rx) = mpsc::channel::<(Vec<u16>, Vec<u16>)>(4);
    let origin_task = tokio::spawn(async move {
        let (tcp, _) = origin_listener.accept().await.unwrap();
        let acceptor = tokio_rustls::LazyConfigAcceptor::new(
            rustls::server::Acceptor::default(),
            tcp,
        );
        let start = acceptor.await.unwrap();
        let hello = start.client_hello();
        let ciphers: Vec<u16> = hello.cipher_suites().iter().map(|s| u16::from(*s)).collect();
        let groups: Vec<u16> = hello
            .named_groups()
            .map(|gs| gs.iter().map(|g| u16::from(*g)).collect())
            .unwrap_or_default();
        let _ = observed_tx.send((ciphers, groups)).await;
        let mut tls = start.into_stream(server_cfg).await.unwrap();
        let mut req = vec![0u8; 4096];
        let _ = tls.read(&mut req).await.unwrap();
        tls.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nmirror-ok",
        )
        .await
        .unwrap();
        let _ = tls.shutdown().await;
    });

    let mitm_ca = MitmAuthority::generate().unwrap();
    let mitm_ca_der = mitm_ca.certificate_der();
    let mut config = ProxyConfig::new(mitm_ca);
    config.limits.request_timeout = DEADLINE;
    config.network.hostname_overrides = Arc::from([(
        String::from("mirror-tls.example.invalid"),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )]);
    config.tls.upstream.trust = UpstreamTls::CustomRoots {
        certificates_der: vec![origin_ca_der],
        include_system: false,
    };
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let mut proxy = mio_proxy::start(
        config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
    .await
    .unwrap();

    // Build a client with non-default rustls ordering: AES-128 first, ChaCha20 second, AES-256 third,
    // and SECP256R1 before X25519 (distinct from rustls's default AES-256-first / X25519-first).
    let mut client_provider = rustls::crypto::ring::default_provider();
    client_provider.cipher_suites = vec![
        cipher_suite::TLS13_AES_128_GCM_SHA256,
        cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        cipher_suite::TLS13_AES_256_GCM_SHA384,
        cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        cipher_suite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
    ];
    client_provider.kx_groups = vec![kx_group::SECP256R1, kx_group::X25519];
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(mitm_ca_der))
        .unwrap();
    let mut client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(client_provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));

    let tunnel = connect_http10_tunnel(
        proxy.address(),
        &format!("mirror-tls.example.invalid:{origin_port}"),
    )
    .await;
    let mut tls = tokio::time::timeout(
        DEADLINE,
        connector.connect(
            ServerName::try_from("mirror-tls.example.invalid").unwrap(),
            tunnel,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    tls.write_all(
        b"GET /tls-mirror HTTP/1.1\r\nHost: mirror-tls.example.invalid\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut resp = Vec::new();
    tokio::time::timeout(DEADLINE, tls.read_to_end(&mut resp))
        .await
        .unwrap()
        .unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200"));
    assert!(resp.ends_with(b"mirror-ok"));

    let (upstream_ciphers, upstream_groups) = tokio::time::timeout(DEADLINE, observed_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let expected_ciphers = vec![0x1301u16, 0x1303, 0x1302, 0xc02b, 0xc02f];
    let filtered_ciphers: Vec<u16> = upstream_ciphers
        .into_iter()
        .filter(|c| *c != 0x00ff)
        .collect();
    assert_eq!(filtered_ciphers, expected_ciphers);
    assert_eq!(upstream_groups, vec![0x0017u16, 0x001d]);

    let record = next_complete_flow(&mut events_rx).await;
    assert_eq!(record.summary.status, Some(200));
    proxy.stop().await.unwrap();
    tokio::time::timeout(DEADLINE, origin_task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn mitm_mirrors_client_http2_settings_and_pseudo_header_order_upstream() {
    use rama::{
        extensions::ExtensionsRef as _,
        http::{
            Body, Request, Response,
            body::util::BodyExt as _,
            conn::H2ClientContextParams,
            proto::h2::{
                PseudoHeader, PseudoHeaderOrder,
                frame::{EarlyFrame, EarlyFrameCapture, Settings},
            },
        },
        rt::Executor,
        service::service_fn,
    };
    use rama_http_backend::server::HttpServer;

    let (origin_ca_der, leaf_der, leaf_key) = make_origin_cert("mirror-h2.example.invalid");
    let mut server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(leaf_der)],
        PrivateKeyDer::try_from(leaf_key).unwrap(),
    )
    .unwrap();
    server_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

    let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let (h2_obs_tx, mut h2_obs_rx) =
        mpsc::channel::<(Option<PseudoHeaderOrder>, Option<EarlyFrameCapture>)>(4);
    let origin_task = tokio::spawn(async move {
        let (tcp, _) = origin_listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let tx = h2_obs_tx.clone();
        let service = service_fn(move |req: Request| {
            let tx = tx.clone();
            async move {
                let order = req.extensions().get_ref::<PseudoHeaderOrder>().cloned();
                let frames = req.extensions().get_ref::<EarlyFrameCapture>().cloned();
                let _ = tx.send((order, frames)).await;
                Ok::<_, std::convert::Infallible>(Response::new(Body::from("h2-mirrored")))
            }
        });
        let _ = HttpServer::new_h2(Executor::new())
            .serve(ExtIo::new(tls), service)
            .await;
    });

    let mitm_ca = MitmAuthority::generate().unwrap();
    let mitm_ca_der = mitm_ca.certificate_der();
    let mut config = ProxyConfig::new(mitm_ca);
    config.limits.request_timeout = DEADLINE;
    config.network.hostname_overrides = Arc::from([(
        String::from("mirror-h2.example.invalid"),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )]);
    config.tls.upstream.trust = UpstreamTls::CustomRoots {
        certificates_der: vec![origin_ca_der],
        include_system: false,
    };
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let mut proxy = mio_proxy::start(
        config,
        ProjectKey {
            id: Uuid::new_v4(),
            generation: 1,
        },
        events_tx,
    )
    .await
    .unwrap();

    // Connect an H2 client over CONNECT with a custom pseudo-header order (:method, :path, :scheme, :authority)
    // and distinctive SETTINGS (initial_window_size = 1_048_576, max_frame_size = 32_768).
    let tunnel = connect_http10_tunnel(
        proxy.address(),
        &format!("mirror-h2.example.invalid:{origin_port}"),
    )
    .await;
    let tls_stream = tokio::time::timeout(
        DEADLINE,
        tls_connector(mitm_ca_der, true)
            .connect(ServerName::try_from("mirror-h2.example.invalid").unwrap(), tunnel),
    )
    .await
    .unwrap()
    .unwrap();

    let mut desired_order = PseudoHeaderOrder::new();
    desired_order.push(PseudoHeader::Method);
    desired_order.push(PseudoHeader::Path);
    desired_order.push(PseudoHeader::Scheme);
    desired_order.push(PseudoHeader::Authority);

    let mut desired_settings = Settings::default();
    desired_settings.config.initial_window_size = Some(1_048_576);
    desired_settings.config.max_frame_size = Some(32_768);
    desired_settings.config.enable_push = Some(0);

    let mut h2_builder =
        rama::http::core::client::conn::http2::Builder::new(Executor::new());
    h2_builder.set_headers_pseudo_order(desired_order.clone());
    h2_builder.set_early_frames(vec![EarlyFrame::Settings(desired_settings)]);

    let (mut sender, conn) =
        tokio::time::timeout(DEADLINE, h2_builder.handshake(ExtIo::new(tls_stream)))
            .await
            .unwrap()
            .unwrap();
    let conn_task = tokio::spawn(conn);

    let req = Request::builder()
        .method("GET")
        .uri(format!("https://mirror-h2.example.invalid:{origin_port}/h2-fp"))
        .version(rama::http::Version::HTTP_2)
        .body(Body::empty())
        .unwrap();
    req.extensions().insert(H2ClientContextParams::default());
    let resp = tokio::time::timeout(DEADLINE, sender.send_request(req))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp.status(), rama::http::StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), b"h2-mirrored");

    let (upstream_order, upstream_frames) = tokio::time::timeout(DEADLINE, h2_obs_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        upstream_order,
        Some(desired_order),
        "upstream H2 pseudo-header order must mirror the incoming client"
    );
    let frames = upstream_frames.expect("upstream must capture mirrored early H2 frames");
    let mirrored_settings = frames.as_slice().iter().find_map(|f| match f {
        EarlyFrame::Settings(s) if !s.flags.is_ack() => Some(s),
        _ => None,
    });
    let settings = mirrored_settings.expect("initial SETTINGS frame must be mirrored");
    assert_eq!(settings.config.initial_window_size, Some(1_048_576));
    assert_eq!(settings.config.max_frame_size, Some(32_768));
    assert_eq!(settings.config.enable_push, Some(0));

    let record = next_complete_flow(&mut events_rx).await;
    assert_eq!(record.summary.status, Some(200));

    drop(sender);
    let _ = tokio::time::timeout(DEADLINE, conn_task).await;
    proxy.stop().await.unwrap();
    origin_task.abort();
}
