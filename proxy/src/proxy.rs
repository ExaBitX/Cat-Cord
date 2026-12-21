//! HTTP/1.1 CONNECT proxy with optional TLS interception.
//!
//! Non-intercepted CONNECT targets are tunnelled byte-for-byte. Intercepted
//! targets get a locally minted TLS certificate, and the HTTP/1.1 requests
//! inside are forwarded over a fresh upstream TLS connection each.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Empty, Full};
use hyper::{
    body::{Body, Incoming},
    header::{
        HeaderMap, HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, TE,
        TRAILER, TRANSFER_ENCODING, UPGRADE,
    },
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use rustls::{
    pki_types::{CertificateDer, ServerName},
    ClientConfig, RootCertStore, ServerConfig,
};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_rustls::{client::TlsStream as ClientTlsStream, TlsAcceptor, TlsConnector};

use crate::{
    ca::CertificateAuthority,
    install_crypto_provider,
    rewrite::{is_message_path, rewrite_message_body},
    ring_provider, BoxError,
};

type ProxyBody = UnsyncBoxBody<Bytes, BoxError>;

/// Proxy configuration.
#[derive(Clone, Debug)]
pub struct ProxyConfig {
    /// Must be a loopback address. Use port 0 to let the OS choose.
    pub listen_addr: SocketAddr,
    /// Hosts (compared case-insensitively, without port) whose CONNECT
    /// traffic is TLS-intercepted. Everything else is tunnelled.
    pub intercept_hosts: Vec<String>,
    /// Directory for `ca.pem` / `ca.key`.
    pub data_dir: PathBuf,
    /// Extra roots for upstream TLS verification (used by the local test
    /// origin; normally empty so only webpki roots are trusted).
    pub extra_upstream_roots: Vec<CertificateDer<'static>>,
}

impl ProxyConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            listen_addr: SocketAddr::from(([127, 0, 0, 1], 8080)),
            intercept_hosts: Vec::new(),
            data_dir: data_dir.into(),
            extra_upstream_roots: Vec::new(),
        }
    }

    pub fn intercept_host(mut self, host: impl Into<String>) -> Self {
        self.intercept_hosts.push(host.into());
        self
    }
}

/// A running proxy.
pub struct Proxy {
    local_addr: SocketAddr,
    ca_pem: String,
    ca_der: CertificateDer<'static>,
    task: JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Proxy {
    /// Binds the listener and starts accepting connections.
    pub async fn start(config: ProxyConfig) -> Result<Self, BoxError> {
        if !config.listen_addr.ip().is_loopback() {
            return Err(format!(
                "refusing to listen on non-loopback address {}",
                config.listen_addr
            )
            .into());
        }
        install_crypto_provider();

        let ca = Arc::new(CertificateAuthority::load_or_generate(&config.data_dir)?);

        let mut roots = RootCertStore::empty();
        roots
            .roots
            .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for cert in config.extra_upstream_roots {
            roots.add(cert)?;
        }
        let mut upstream_tls = ClientConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        upstream_tls.alpn_protocols = vec![b"http/1.1".to_vec()];

        let listener = TcpListener::bind(config.listen_addr).await?;
        let local_addr = listener.local_addr()?;

        let state = Arc::new(State {
            emojis: crate::gateway::EmojiSet::default(),
            outgoing: crate::rewrite::OutgoingOptions::from_env(),
            intercept_hosts: config
                .intercept_hosts
                .iter()
                .map(|host| host.to_ascii_lowercase())
                .collect(),
            ca: Arc::clone(&ca),
            upstream_tls: Arc::new(upstream_tls),
        });

        let task = tokio::spawn(accept_loop(listener, state));

        Ok(Self {
            local_addr,
            ca_pem: ca.ca_pem().to_owned(),
            ca_der: ca.ca_der(),
            task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// PEM of the CA that intercepted clients must trust.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    pub fn ca_der(&self) -> CertificateDer<'static> {
        self.ca_der.clone()
    }
}

struct State {
    emojis: crate::gateway::EmojiSet,
    outgoing: crate::rewrite::OutgoingOptions,
    intercept_hosts: Vec<String>,
    ca: Arc<CertificateAuthority>,
    upstream_tls: Arc<ClientConfig>,
}

impl State {
    fn intercepts(&self, host: &str) -> bool {
        if self.intercept_hosts.iter().any(|h| h.starts_with('.') && host.ends_with(h.as_str())) {
            return true;
        }
        self.intercept_hosts
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(host))
    }
}

#[derive(Clone, Debug)]
struct Target {
    host: String,
    port: u16,
}

impl Target {
    fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

async fn accept_loop(listener: TcpListener, state: Arc<State>) {
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let service = service_fn(move |req| handle_outer(req, Arc::clone(&state)));
                    if let Err(err) = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await
                    {
                        eprintln!("catcord-proxy: front connection error: {err}");
                    }
                });
            }
            Err(err) => {
                eprintln!("catcord-proxy: accept error: {err}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Handles the CONNECT request on the plaintext proxy listener.
async fn handle_outer(
    req: Request<Incoming>,
    state: Arc<State>,
) -> Result<Response<ProxyBody>, BoxError> {
    if req.method() != Method::CONNECT {
        return Ok(text_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "this is a CONNECT proxy\n",
        ));
    }

    let authority = match req.uri().authority() {
        Some(authority) => authority.clone(),
        None => {
            return Ok(text_response(
                StatusCode::BAD_REQUEST,
                "CONNECT needs host:port\n",
            ))
        }
    };
    let host = authority.host().to_ascii_lowercase();
    let port = authority.port_u16().unwrap_or(443);

    if state.intercepts(&host) {
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(empty_body())?;
        let task_state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = serve_intercepted(req, host, port, task_state).await {
                eprintln!("catcord-proxy: intercepted connection error: {err}");
            }
        });
        Ok(response)
    } else {
        // Connect before acknowledging, so failures become a 502.
        let mut upstream = match TcpStream::connect((authority.host(), port)).await {
            Ok(stream) => stream,
            Err(err) => {
                return Ok(text_response(
                    StatusCode::BAD_GATEWAY,
                    format!("upstream connect failed: {err}\n"),
                ))
            }
        };
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(empty_body())?;
        tokio::spawn(async move {
            match hyper::upgrade::on(req).await {
                Ok(upgraded) => {
                    let mut upgraded = TokioIo::new(upgraded);
                    if let Err(err) = copy_bidirectional(&mut upgraded, &mut upstream).await {
                        eprintln!("catcord-proxy: tunnel error: {err}");
                    }
                }
                Err(err) => eprintln!("catcord-proxy: tunnel upgrade error: {err}"),
            }
        });
        Ok(response)
    }
}

/// Completes the CONNECT upgrade, terminates TLS and serves the inner HTTP/1.1.
async fn serve_intercepted(
    req: Request<Incoming>,
    host: String,
    port: u16,
    state: Arc<State>,
) -> Result<(), BoxError> {
    let upgraded = hyper::upgrade::on(req).await?;

    let mut tls_config = ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(state.ca.resolver(&host));
    tls_config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls_config));

    let tls = acceptor.accept(TokioIo::new(upgraded)).await?;
    let target = Target { host, port };

    let service =
        service_fn(move |req| handle_intercepted(req, target.clone(), Arc::clone(&state)));
    hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), service)
        .with_upgrades()
        .await?;
    Ok(())
}

/// Handles one request inside an intercepted TLS connection.
async fn handle_intercepted(
    req: Request<Incoming>,
    target: Target,
    state: Arc<State>,
) -> Result<Response<ProxyBody>, BoxError> {
    if req.headers().get(UPGRADE).and_then(|v| v.to_str().ok()).map(|v| v.eq_ignore_ascii_case("websocket")).unwrap_or(false) {
        return handle_gateway(req, target, state).await;
    }

    let rewrite =
        matches!(req.method(), &Method::POST | &Method::PATCH) && is_message_path(req.uri().path());

    let upstream_req = if rewrite {
        let (mut parts, body) = req.into_parts();
        let raw = body.collect().await?.to_bytes();
        let rewritten = crate::rewrite::transform_body(&raw, &state.emojis, &state.outgoing)
            .map(Bytes::from)
            .unwrap_or(raw);
        prepare_upstream_request(&mut parts, &target, Some(rewritten.len()))?;
        Request::from_parts(parts, boxed(Full::new(rewritten)))
    } else {
        let (mut parts, body) = req.into_parts();
        prepare_upstream_request(&mut parts, &target, None)?;
        Request::from_parts(parts, boxed(body))
    };

    // One fresh TLS connection per request, as on the real Discord path.
    let tls = connect_upstream(&target, &state.upstream_tls).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, ProxyBody>(TokioIo::new(tls)).await?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            eprintln!("catcord-proxy: upstream connection error: {err}");
        }
    });

    let upstream_response = sender.send_request(upstream_req).await?;
    let mut response = upstream_response.map(boxed);
    strip_hop_by_hop(response.headers_mut());
    Ok(response)
}

/// Bridges a gateway websocket: the upstream handshake is done here,
/// the client gets a 101 with the accept for its own key, and frames
/// are relayed untouched while the emoji set is observed.
async fn handle_gateway(
    mut req: Request<Incoming>,
    target: Target,
    state: Arc<State>,
) -> Result<Response<ProxyBody>, BoxError> {
    let on_upgrade = hyper::upgrade::on(&mut req);
    let client_key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let tls = connect_upstream(&target, &state.upstream_tls).await?;
    let mut up_req = http::Request::builder()
        .uri(format!("wss://{}{}", target.authority(), path))
        .header(HOST, target.authority())
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", client_key.as_str());
    if let Some(proto) = req.headers().get("sec-websocket-protocol") {
        up_req = up_req.header("Sec-WebSocket-Protocol", proto);
    }
    if let Some(ua) = req.headers().get(hyper::header::USER_AGENT) {
        up_req = up_req.header(hyper::header::USER_AGENT, ua);
    }
    let (upstream_ws, upstream_resp) = tokio_tungstenite::client_async(up_req.body(())?, tls)
        .await
        .map_err(|e| {
            eprintln!("catcord-proxy: gateway handshake failed: {e}");
            e
        })?;
    let _ = upstream_resp;

    let accept = tungstenite::handshake::derive_accept_key(client_key.as_bytes());
    let response = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header("Sec-WebSocket-Accept", accept)
        .body(empty_body())?;

    let emojis = state.emojis.clone();
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                    TokioIo::new(upgraded),
                    tungstenite::protocol::Role::Server,
                    None,
                )
                .await;
                crate::gateway::bridge(client_ws, upstream_ws, emojis).await;
            }
            Err(err) => eprintln!("catcord-proxy: client upgrade error: {err}"),
        }
    });
    Ok(response)
}

async fn connect_upstream(
    target: &Target,
    tls: &Arc<ClientConfig>,
) -> Result<ClientTlsStream<TcpStream>, BoxError> {
    let tcp = TcpStream::connect((target.host.as_str(), target.port)).await?;
    tcp.set_nodelay(true)?;
    let server_name = ServerName::try_from(target.host.clone())?;
    let connector = TlsConnector::from(Arc::clone(tls));
    Ok(connector.connect(server_name, tcp).await?)
}

/// Converts a request to origin-form, fixes headers and optionally sets a new
/// Content-Length.
fn prepare_upstream_request(
    parts: &mut hyper::http::request::Parts,
    target: &Target,
    content_length: Option<usize>,
) -> Result<(), BoxError> {
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().to_owned())
        .unwrap_or_else(|| "/".to_owned());
    parts.uri = path_and_query.parse()?;

    if !parts.headers.contains_key(HOST) {
        parts
            .headers
            .insert(HOST, HeaderValue::from_str(&target.authority())?);
    }
    parts.headers.remove(hyper::header::EXPECT);
    strip_hop_by_hop(&mut parts.headers);

    if let Some(len) = content_length {
        parts
            .headers
            .insert(CONTENT_LENGTH, HeaderValue::from_str(&len.to_string())?);
    }
    Ok(())
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    const HOP_BY_HOP: [&str; 8] = [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
    ];

    let mut nominated = Vec::new();
    if let Some(connection) = headers.get(CONNECTION) {
        if let Ok(value) = connection.to_str() {
            for token in value.split(',') {
                if let Ok(name) = HeaderName::from_bytes(token.trim().as_bytes()) {
                    nominated.push(name);
                }
            }
        }
    }

    for name in HOP_BY_HOP
        .iter()
        .map(|name| HeaderName::from_static(name))
        .chain(nominated)
    {
        headers.remove(name);
    }
    headers.remove(UPGRADE);
    headers.remove(TE);
    headers.remove(TRAILER);
    headers.remove(TRANSFER_ENCODING);
}

fn boxed<B>(body: B) -> ProxyBody
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    body.map_err(Into::into).boxed_unsync()
}

fn empty_body() -> ProxyBody {
    boxed(Empty::<Bytes>::new())
}

fn text_response(status: StatusCode, text: impl Into<Bytes>) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(boxed(Full::new(text.into())))
        .expect("static response is valid")
}
