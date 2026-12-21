//! End-to-end tests: a local TLS origin, a proxy that trusts its certificate,
//! and a TLS client that trusts the proxy CA. No internet required.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use bytes::Bytes;
use catcord_proxy::{install_crypto_provider, ring_provider, Proxy, ProxyConfig};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::Incoming,
    header::{CONTENT_LENGTH, CONTENT_TYPE, HOST},
    service::service_fn,
    Request, Response,
};
use hyper_util::rt::TokioIo;
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
    ClientConfig, RootCertStore, ServerConfig,
};
use serde_json::Value;
use tokio::{
    io::{copy, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// Local TLS origin with an echo endpoint. Returns its address, its
/// self-signed certificate (to be trusted by the proxy) and the server task.
async fn spawn_origin() -> (SocketAddr, CertificateDer<'static>, JoinHandle<()>) {
    install_crypto_provider();

    let key = KeyPair::generate().unwrap();
    let mut params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "catcord test origin");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let cert = params.self_signed(&key).unwrap();
    let cert_der = cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));

    let mut tls = ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .unwrap();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let tls = acceptor.accept(tcp).await.unwrap();
                let service = service_fn(echo);
                if let Err(err) = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await
                {
                    eprintln!("test origin connection error: {err}");
                }
            });
        }
    });
    (addr, cert_der, task)
}

/// Echoes method, path, Content-Length and body as JSON.
async fn echo(req: Request<Incoming>) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let method = req.method().to_string();
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();
    let content_length = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = req.into_body().collect().await.unwrap().to_bytes();

    let json = serde_json::json!({
        "method": method,
        "path": path,
        "content_length": content_length,
        "body": String::from_utf8_lossy(&body),
    });
    Ok(Response::new(Full::new(Bytes::from(
        serde_json::to_vec(&json).unwrap(),
    ))))
}

/// Plain TCP echo server, used to prove non-intercepted CONNECTs tunnel.
async fn spawn_tcp_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut read, mut write) = stream.into_split();
                let _ = copy(&mut read, &mut write).await;
            });
        }
    });
    addr
}

fn temp_data_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "catcord-proxy-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn start_proxy(data_dir: &PathBuf, origin_cert: CertificateDer<'static>) -> Proxy {
    let mut config = ProxyConfig::new(data_dir);
    config.listen_addr = "127.0.0.1:0".parse().unwrap();
    config.intercept_hosts = vec!["localhost".to_string()];
    config.extra_upstream_roots = vec![origin_cert];
    Proxy::start(config).await.unwrap()
}

/// Opens a CONNECT tunnel through the proxy and consumes the 200 response.
async fn connect_via_proxy(proxy: SocketAddr, host: &str, port: u16) -> TcpStream {
    let mut tcp = TcpStream::connect(proxy).await.unwrap();
    let connect = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
    tcp.write_all(connect.as_bytes()).await.unwrap();
    let head = read_connect_response(&mut tcp).await;
    assert!(head.starts_with("HTTP/1.1 200"), "CONNECT failed: {head}");
    tcp
}

async fn read_connect_response(tcp: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = tcp.read(&mut byte).await.unwrap();
        assert_eq!(n, 1, "proxy closed while sending CONNECT response");
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(buf).unwrap()
}

async fn tls_connect(
    tcp: TcpStream,
    ca: CertificateDer<'static>,
    sni: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut roots = RootCertStore::empty();
    roots.add(ca).unwrap();
    let mut config = ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));
    let server_name = ServerName::try_from(sni.to_string()).unwrap();
    connector.connect(server_name, tcp).await.unwrap()
}

#[tokio::test]
async fn ca_persists_across_runs() {
    install_crypto_provider();
    let data_dir = temp_data_dir();

    let first_pem = {
        let ca = catcord_proxy::CertificateAuthority::load_or_generate(&data_dir).unwrap();
        assert!(ca.ca_pem().contains("BEGIN CERTIFICATE"));
        ca.ca_pem().to_string()
    };

    // Second run must load the existing CA instead of replacing it.
    let ca = catcord_proxy::CertificateAuthority::load_or_generate(&data_dir).unwrap();
    assert_eq!(ca.ca_pem(), first_pem);
    assert_eq!(
        std::fs::read_to_string(data_dir.join("ca.pem")).unwrap(),
        first_pem
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(data_dir.join("ca.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[tokio::test]
async fn mitm_rewrites_message_get_passes_through_and_tunnel_works() {
    install_crypto_provider();

    let (origin_addr, origin_cert, origin_task) = spawn_origin().await;
    let data_dir = temp_data_dir();
    let proxy = start_proxy(&data_dir, origin_cert).await;
    let proxy_addr = proxy.local_addr();
    let ca = proxy.ca_der();

    let tunnel = connect_via_proxy(proxy_addr, "localhost", origin_addr.port()).await;
    let tls = tls_connect(tunnel, ca, "localhost").await;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, Full<Bytes>>(TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(connection);

    // POST /channels/42/messages is intercepted and rewritten.
    let original = r#"{"content":"hi <:cat:12345>"}"#;
    let request = Request::builder()
        .method("POST")
        .uri("/channels/42/messages")
        .header(HOST, format!("localhost:{}", origin_addr.port()))
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(original)))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let echoed: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();

    let expected_content = "hi https://cdn.discordapp.com/emojis/12345.png";
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["path"], "/channels/42/messages");
    let received: Value = serde_json::from_str(echoed["body"].as_str().unwrap()).unwrap();
    assert_eq!(received["content"], expected_content);

    let expected_body = serde_json::to_vec(&serde_json::json!({"content": expected_content}))
        .unwrap()
        .len()
        .to_string();
    assert_eq!(echoed["content_length"], expected_body);
    assert_eq!(
        echoed["content_length"],
        echoed["body"].as_str().unwrap().len().to_string()
    );

    // GET passes through untouched.
    let request = Request::builder()
        .method("GET")
        .uri("/some/path?x=1")
        .header(HOST, format!("localhost:{}", origin_addr.port()))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let echoed: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(echoed["method"], "GET");
    assert_eq!(echoed["path"], "/some/path?x=1");
    assert_eq!(echoed["body"], "");

    // A CONNECT to a host that is not intercepted is tunnelled byte-for-byte.
    let echo_addr = spawn_tcp_echo().await;
    let mut tunnel = connect_via_proxy(proxy_addr, "127.0.0.1", echo_addr.port()).await;
    let payload = b"ping-pong \x00\xff tunnel bytes";
    tunnel.write_all(payload).await.unwrap();
    let mut echoed = vec![0u8; payload.len()];
    tunnel.read_exact(&mut echoed).await.unwrap();
    assert_eq!(echoed, payload);

    // Security: the CA key is private and the CA is usable by clients.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(data_dir.join("ca.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(proxy.ca_pem().contains("BEGIN CERTIFICATE"));
    assert!(data_dir.join("ca.pem").exists());

    origin_task.abort();
}
