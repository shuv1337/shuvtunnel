//! Spike 1 verification tests:
//! 1. Socket-enforced Public (`PublicBridgeOnly`) vs Tailscale (`TailscaleOperator`) dual-listener split.
//! 2. `ADMIN_TOKEN` enforcement on `TailscaleOperator` tunnel provisioning & management routes.
//! 3. Option A lease lifecycle (`POST /api/admin/tunnel/<id>/lease` token rotation + `revoke` + TTL expiry
//!    immediately severing an already-open visitor stream mid-connection).

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{CommandFactory, FromArgMatches, Parser};
use common::{DOMAIN, connector, database_url, eventually, visit};
use futures_util::{SinkExt, StreamExt};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde_json::{Value, json};
use shuvtunnel::protocol::bridge::{WEBSOCKET_SUBPROTOCOL, decode_data_frame, encode_data_frame};
use shuvtunnel::protocol::{ClientMessage, ServerMessage};
use shuvtunnel_server::clock::Clock;
use shuvtunnel_server::config::Config;
use shuvtunnel_server::http::ListenerRole;
use shuvtunnel_server::server::Server;
use shuvtunnel_server::store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const ADMIN_TOKEN: &str = "admin-secret";

#[derive(Parser)]
struct CliArgs {
    #[command(flatten)]
    config: Config,
}

fn parse_config(args: &[String]) -> Config {
    let matches = CliArgs::command()
        .args_override_self(true)
        .get_matches_from(args);
    CliArgs::from_arg_matches(&matches).unwrap().config
}

fn https_client(domain: &str, addr: SocketAddr, ca_pem: &str) -> reqwest::Client {
    let cert = reqwest::Certificate::from_pem(ca_pem.as_bytes()).unwrap();
    reqwest::Client::builder()
        .resolve(domain, addr)
        .tls_certs_only([cert])
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn generate_csr_and_key(hostname: &str) -> (String, String) {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params =
        rcgen::CertificateParams::new(vec![hostname.to_owned(), format!("*.{hostname}")]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, hostname);
    let csr_pem = params.serialize_request(&key).unwrap().pem().unwrap();
    (csr_pem, key.serialize_pem())
}

fn endpoint_tls_acceptor(
    cert_pem: &str,
    chain_pem: &str,
    key_pem: &str,
) -> tokio_rustls::TlsAcceptor {
    let full_pem = format!("{cert_pem}\n{chain_pem}");
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(full_pem.as_bytes())
        .map(|cert| cert.unwrap())
        .collect();
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

struct DualServer {
    public_tls: SocketAddr,
    tailscale_tls: SocketAddr,
    ca_pem: String,
    server: Arc<Server>,
    tasks: Vec<JoinHandle<()>>,
}

impl DualServer {
    async fn start(dir: &std::path::Path, extra: &[&str]) -> Option<Self> {
        shuvtunnel_server::install_crypto_provider();
        let url = database_url(dir).await?;
        let mut flags = vec![
            "--tailscale-tls-listen=127.0.0.1:9".to_owned(),
            "--http-listen=off".to_owned(),
        ];
        flags.extend(extra.iter().map(|s| (*s).to_owned()));
        let flag_refs: Vec<&str> = flags.iter().map(String::as_str).collect();
        let config = common::config(dir, &url, &flag_refs);
        let store = Store::open(&url).await.unwrap();
        let server = Server::with_store(config, Clock::system(), store)
            .await
            .unwrap();
        assert_eq!(
            server.public_listener_role(),
            ListenerRole::PublicBridgeOnly
        );
        let ca_pem = server.local_ca.clone().unwrap();
        let mut tasks = server.start_background().await.unwrap();
        let server = Arc::new(server);

        let pub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ts_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_tls = pub_listener.local_addr().unwrap();
        let tailscale_tls = ts_listener.local_addr().unwrap();

        let pub_srv = server.clone();
        tasks.push(tokio::spawn(async move {
            let _ = pub_srv.serve_tls(pub_listener).await;
        }));
        let ts_srv = server.clone();
        tasks.push(tokio::spawn(async move {
            let _ = ts_srv
                .serve_tls_with_role(ts_listener, ListenerRole::TailscaleOperator)
                .await;
        }));

        for _ in 0..100 {
            if server.resolver.is_installed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        Some(Self {
            public_tls,
            tailscale_tls,
            ca_pem,
            server,
            tasks,
        })
    }

    async fn stop(self) {
        for task in &self.tasks {
            task.abort();
        }
        self.server.app.service.drain().await;
        self.server.jobs.stop();
        self.server.jobs.release().await;
    }
}

/// Connects to `wss://<DOMAIN>/api/tunnel/<id>/connect` at `addr` and sends an `attach` control message,
/// returning either `Ok((ws, session_id))` on `attached` or `Err(error_code)` on `attach_error`.
async fn try_attach_bridge(
    addr: SocketAddr,
    ca_pem: &str,
    tunnel_id: &str,
    token: &str,
    routes: &[&str],
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>,
        String,
    ),
    String,
> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let sni = ServerName::try_from(DOMAIN.to_owned()).unwrap();
    let tls = connector(ca_pem).connect(sni, tcp).await.unwrap();

    let url = format!("wss://{DOMAIN}/api/tunnel/{tunnel_id}/connect");
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        WEBSOCKET_SUBPROTOCOL.parse().unwrap(),
    );
    let (mut ws, response) = tokio_tungstenite::client_async(request, tls).await.unwrap();
    assert_eq!(
        response
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok()),
        Some(WEBSOCKET_SUBPROTOCOL)
    );

    let attach = json!({
        "type": "attach",
        "token": token,
        "transport": "ws",
        "routes": routes,
        "client": { "version": "0.6.2", "max_conns": 256 }
    });
    ws.send(Message::Text(attach.to_string().into()))
        .await
        .unwrap();

    let first = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for attach reply")
        .expect("ws closed before attach reply")
        .unwrap();
    let Message::Text(text) = first else {
        panic!("expected text control message, got {first:?}");
    };
    match ServerMessage::decode(&text).unwrap().unwrap() {
        ServerMessage::Attached { session, .. } => Ok((ws, session)),
        ServerMessage::AttachError { code } => Err(code),
        other => panic!("unexpected attach response: {other:?}"),
    }
}

/// Spawns an in-memory blind-TLS endpoint responder on an attached bridge WebSocket.
/// Each visitor connection terminates TLS with `acceptor` and either answers HTTP `GET /` with `hello from endpoint`
/// or echoes lines prefixed with `echo:` for persistent mid-stream teardown tests.
fn spawn_blind_tls_endpoint(
    mut ws: tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>,
    acceptor: tokio_rustls::TlsAcceptor,
) -> (JoinHandle<()>, tokio::sync::oneshot::Receiver<()>) {
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let mut channels: HashMap<u32, mpsc::UnboundedSender<Vec<u8>>> = HashMap::new();

        loop {
            tokio::select! {
                outbound = out_rx.recv() => {
                    let Some(msg) = outbound else { break };
                    if ws.send(msg).await.is_err() {
                        break;
                    }
                }
                inbound = ws.next() => {
                    let Some(Ok(msg)) = inbound else { break };
                    match msg {
                        Message::Text(text) => {
                            let Some(decoded) = ServerMessage::decode(&text).ok().flatten() else {
                                continue;
                            };
                            match decoded {
                                ServerMessage::Open { conn, .. } => {
                                    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                                    channels.insert(conn, in_tx);
                                    let acceptor = acceptor.clone();
                                    let out = out_tx.clone();
                                    tokio::spawn(async move {
                                        let (bridge_side, tls_side) = tokio::io::duplex(64 * 1024);
                                        let (mut bridge_read, mut bridge_write) = tokio::io::split(bridge_side);
                                        let pump_in = tokio::spawn(async move {
                                            while let Some(chunk) = in_rx.recv().await {
                                                if chunk.is_empty() {
                                                    let _ = bridge_write.shutdown().await;
                                                    break;
                                                }
                                                if bridge_write.write_all(&chunk).await.is_err() {
                                                    break;
                                                }
                                            }
                                        });
                                        let out_frames = out.clone();
                                        let pump_out = tokio::spawn(async move {
                                            let mut buf = vec![0u8; 16 * 1024];
                                            loop {
                                                match bridge_read.read(&mut buf).await {
                                                    Ok(0) | Err(_) => break,
                                                    Ok(n) => {
                                                        let frame = encode_data_frame(conn, &buf[..n]);
                                                        if out_frames.send(Message::Binary(frame.into())).is_err() {
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        });
                                        if let Ok(mut tls_stream) = acceptor.accept(tls_side).await {
                                            let mut buf = vec![0u8; 4096];
                                            while let Ok(n) = tls_stream.read(&mut buf).await {
                                                if n == 0 {
                                                    break;
                                                }
                                                let data = &buf[..n];
                                                if data.starts_with(b"GET ") {
                                                    let body = b"hello from endpoint";
                                                    let resp = format!(
                                                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                                        body.len()
                                                    );
                                                    let _ = tls_stream.write_all(resp.as_bytes()).await;
                                                    let _ = tls_stream.write_all(body).await;
                                                    let _ = tls_stream.shutdown().await;
                                                    break;
                                                }
                                                let mut reply = b"echo:".to_vec();
                                                reply.extend_from_slice(data);
                                                if tls_stream.write_all(&reply).await.is_err() {
                                                    break;
                                                }
                                                let _ = tls_stream.flush().await;
                                            }
                                            drop(tls_stream);
                                        }
                                        pump_in.abort();
                                        let _ = pump_out.await;
                                        let end = serde_json::to_string(&ClientMessage::End { conn }).unwrap();
                                        let _ = out.send(Message::Text(end.into()));
                                    });
                                }
                                ServerMessage::End { conn } => {
                                    if let Some(ch) = channels.remove(&conn) {
                                        let _ = ch.send(Vec::new());
                                    }
                                }
                                ServerMessage::Reset { conn, .. } => {
                                    channels.remove(&conn);
                                }
                                ServerMessage::Ping { time_sent } => {
                                    let pong = serde_json::to_string(&ClientMessage::Pong { time_sent }).unwrap();
                                    let _ = out_tx.send(Message::Text(pong.into()));
                                }
                                _ => {}
                            }
                        }
                        Message::Binary(frame) => {
                            if let Some((conn, payload)) = decode_data_frame(&frame)
                                && let Some(ch) = channels.get(&conn)
                            {
                                let _ = ch.send(payload.to_vec());
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            }
        }
        let _ = closed_tx.send(());
    });
    (handle, closed_rx)
}

async fn provision_tunnel_via_tailscale(
    ts_client: &reqwest::Client,
) -> (String, String, String, String, String, String) {
    let resp = ts_client
        .post(format!("https://{DOMAIN}/api/tunnel"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 201);
    let created: Value = resp.json().await.unwrap();
    let id = created["tunnel"]["id"].as_str().unwrap().to_owned();
    let hostname = created["tunnel"]["hostname"].as_str().unwrap().to_owned();
    let initial_token = created["token"].as_str().unwrap().to_owned();

    let (csr_pem, key_pem) = generate_csr_and_key(&hostname);
    let bind_resp = ts_client
        .post(format!("https://{DOMAIN}/api/tunnel/{id}/certificate"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({ "csr": csr_pem }))
        .send()
        .await
        .unwrap();
    assert_eq!(bind_resp.status().as_u16(), 202);

    let mut cert_pem = String::new();
    let mut chain_pem = String::new();
    eventually("certificate issuance", || {
        let ts_client = ts_client.clone();
        let id = id.clone();
        async move {
            let r = ts_client
                .get(format!("https://{DOMAIN}/api/tunnel/{id}/certificate"))
                .bearer_auth(ADMIN_TOKEN)
                .send()
                .await
                .unwrap();
            let v: Value = r.json().await.unwrap();
            v["state"]["type"].as_str() == Some("ready")
        }
    })
    .await;

    let cert_resp: Value = ts_client
        .get(format!("https://{DOMAIN}/api/tunnel/{id}/certificate"))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    cert_pem.push_str(cert_resp["state"]["certificate"].as_str().unwrap());
    chain_pem.push_str(cert_resp["state"]["chain"].as_str().unwrap());

    (id, hostname, initial_token, cert_pem, chain_pem, key_pem)
}

/// Runs even without MySQL (`TEST_DATABASE_URL` unset): proves socket-level SNI & route enforcement
/// on `PublicBridgeOnly` vs `TailscaleOperator`.
#[tokio::test(flavor = "multi_thread")]
async fn db_free_public_vs_tailscale_listener_enforces_sni_and_route_split() {
    shuvtunnel_server::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();

    // Generate a test CA and a leaf server certificate for `shuvtunnel.test`.
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_issuer = rcgen::Issuer::from_ca_cert_pem(&ca_cert.pem(), &ca_key).unwrap();

    let leaf_key = rcgen::KeyPair::generate().unwrap();
    let leaf_params = rcgen::CertificateParams::new(vec![DOMAIN.to_owned()]).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_issuer).unwrap();
    let leaf_chain = format!("{}\n{}", leaf_cert.pem(), ca_cert.pem());

    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, &leaf_chain).unwrap();
    std::fs::write(&key_path, leaf_key.serialize_pem()).unwrap();
    let website = dir.path().join("site");
    std::fs::create_dir_all(&website).unwrap();
    std::fs::write(website.join("index.html"), "<h1>site</h1>").unwrap();

    let args = vec![
        "shuvtunnel-server".to_owned(),
        format!("--domain={DOMAIN}"),
        "--database-url=mysql://root:unused@127.0.0.1:1/unused".to_owned(),
        "--tailscale-tls-listen=127.0.0.1:9".to_owned(),
        "--http-listen=off".to_owned(),
        format!("--website-dir={}", website.display()),
        format!("--tls-cert-file={}", cert_path.display()),
        format!("--tls-key-file={}", key_path.display()),
        "--issuer=acme".to_owned(),
        format!("--admin-token={ADMIN_TOKEN}"),
    ];
    let config = parse_config(&args);
    let store = Store::connect("mysql://root:unused@127.0.0.1:1/unused", 1).unwrap();
    let server = Server::with_store(config, Clock::system(), store)
        .await
        .unwrap();
    server
        .resolver
        .install(&leaf_chain, &leaf_key.serialize_pem())
        .unwrap();
    assert_eq!(
        server.public_listener_role(),
        ListenerRole::PublicBridgeOnly
    );
    let server = Arc::new(server);

    let pub_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ts_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pub_addr = pub_listener.local_addr().unwrap();
    let ts_addr = ts_listener.local_addr().unwrap();

    let pub_task = tokio::spawn(server.clone().serve_tls(pub_listener));
    let ts_task = tokio::spawn(
        server
            .clone()
            .serve_tls_with_role(ts_listener, ListenerRole::TailscaleOperator),
    );

    let ca_pem = ca_cert.pem();
    let pub_http = https_client(DOMAIN, pub_addr, &ca_pem);
    let ts_http = https_client(DOMAIN, ts_addr, &ca_pem);

    // 1. Public listener allows GET /health, rejects POST /api/tunnel, /api/admin/*, website, etc.
    let health = pub_http
        .get(format!("https://{DOMAIN}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status().as_u16(), 200);
    assert_eq!(health.json::<Value>().await.unwrap(), json!({ "ok": true }));

    for (method, path) in [
        (reqwest::Method::POST, "/api/tunnel"),
        (reqwest::Method::GET, "/api/tunnel/abcdefghijkl"),
        (reqwest::Method::DELETE, "/api/tunnel/abcdefghijkl"),
        (reqwest::Method::PUT, "/api/tunnel/abcdefghijkl/certificate"),
        (reqwest::Method::POST, "/api/admin/stats"),
        (reqwest::Method::GET, "/openapi.json"),
        (reqwest::Method::GET, "/"),
    ] {
        let resp = pub_http
            .request(method.clone(), format!("https://{DOMAIN}{path}"))
            .bearer_auth(ADMIN_TOKEN)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            403,
            "public listener must reject {method} {path}"
        );
    }

    // 2. Public listener rejects visitor SNI (`*.shuvtunnel.test`) at TCP/SNI layer before `relay::route_tunnel`.
    let visitor_attempt = visit(
        pub_addr,
        &ca_pem,
        &format!("shuvcode.abcdefghijkl.{DOMAIN}"),
        "/",
    )
    .await;
    assert!(
        visitor_attempt.is_err(),
        "public listener must drop visitor SNI"
    );
    assert_eq!(
        server
            .app
            .stats
            .tunnel_connections
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "visitor SNI on public listener must be rejected before incrementing tunnel_connections"
    );

    // 3. Tailscale listener allows unauthenticated GET /health, serves website, and enforces ADMIN_TOKEN on /api/tunnel*.
    let ts_health = ts_http
        .get(format!("https://{DOMAIN}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(ts_health.status().as_u16(), 200);

    let ts_site = ts_http
        .get(format!("https://{DOMAIN}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(ts_site.status().as_u16(), 200);

    for (method, path) in [
        (reqwest::Method::POST, "/api/tunnel"),
        (reqwest::Method::POST, "/api//tunnel"),
        (reqwest::Method::GET, "/api/tunnel/abcdefghijkl"),
        (reqwest::Method::DELETE, "/api/tunnel/abcdefghijkl"),
        (
            reqwest::Method::POST,
            "/api/tunnel/abcdefghijkl/certificate",
        ),
        (reqwest::Method::PUT, "/api/tunnel/abcdefghijkl/certificate"),
    ] {
        let no_token = ts_http
            .request(method.clone(), format!("https://{DOMAIN}{path}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            no_token.status().as_u16(),
            401,
            "Tailscale listener must require ADMIN_TOKEN on {method} {path}"
        );

        let wrong_token = ts_http
            .request(method.clone(), format!("https://{DOMAIN}{path}"))
            .bearer_auth("wrong-token")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            wrong_token.status().as_u16(),
            401,
            "Tailscale listener must reject wrong token on {method} {path}"
        );
    }

    pub_task.abort();
    ts_task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn dual_listener_bridges_on_public_and_routes_visitors_only_on_tailscale() {
    let dir = tempfile::tempdir().unwrap();
    let Some(dual) = DualServer::start(dir.path(), &["--require-lease"]).await else {
        return;
    };

    let pub_http = https_client(DOMAIN, dual.public_tls, &dual.ca_pem);
    let ts_http = https_client(DOMAIN, dual.tailscale_tls, &dual.ca_pem);

    // Public listener rejects tunnel creation; Tailscale listener requires ADMIN_TOKEN.
    assert_eq!(
        pub_http
            .post(format!("https://{DOMAIN}/api/tunnel"))
            .bearer_auth(ADMIN_TOKEN)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        403
    );
    assert_eq!(
        ts_http
            .post(format!("https://{DOMAIN}/api/tunnel"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );

    // Provision tunnel & wildcard cert over Tailscale listener with ADMIN_TOKEN.
    let (id, hostname, initial_token, cert_pem, chain_pem, key_pem) =
        provision_tunnel_via_tailscale(&ts_http).await;

    // Under `--require-lease`, attaching with the initial creation token before `/lease` fails closed.
    let pre_lease = try_attach_bridge(
        dual.public_tls,
        &dual.ca_pem,
        &id,
        &initial_token,
        &["shuvcode"],
    )
    .await;
    assert_eq!(pre_lease.unwrap_err(), "bad_token");

    // Activate a 60s lease via `POST /api/admin/tunnel/<id>/lease` on Tailscale listener.
    let lease_resp = ts_http
        .post(format!("https://{DOMAIN}/api/admin/tunnel/{id}/lease"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({ "ttlMs": 60_000 }))
        .send()
        .await
        .unwrap();
    assert_eq!(lease_resp.status().as_u16(), 200);
    let lease: Value = lease_resp.json().await.unwrap();
    assert_eq!(lease["id"].as_str(), Some(id.as_str()));
    assert_eq!(lease["hostname"].as_str(), Some(hostname.as_str()));
    assert_eq!(lease["certificateReady"].as_bool(), Some(true));
    assert_eq!(
        lease["certificate"]["state"]["type"].as_str(),
        Some("ready")
    );
    let leased_token = lease["token"].as_str().unwrap().to_owned();
    assert_ne!(leased_token, initial_token);

    // Bridge WSS upgrade succeeds on the PUBLIC listener (`PublicBridgeOnly`) with the leased token!
    let (ws, _session) = try_attach_bridge(
        dual.public_tls,
        &dual.ca_pem,
        &id,
        &leased_token,
        &["shuvcode"],
    )
    .await
    .expect("bridge attach on public listener should succeed");
    let acceptor = endpoint_tls_acceptor(&cert_pem, &chain_pem, &key_pem);
    let (endpoint_task, _closed) = spawn_blind_tls_endpoint(ws, acceptor);

    let visitor_sni = format!("shuvcode.{hostname}");

    // Public listener STILL rejects visitor SNI (`crt.sh` + `--resolve` bypass attempt fails closed)!
    assert!(
        visit(dual.public_tls, &dual.ca_pem, &visitor_sni, "/")
            .await
            .is_err(),
        "public listener must reject visitor SNI even when bridge is attached"
    );

    // Tailscale listener routes visitor SNI end-to-end with blind TLS terminated by the endpoint!
    let response = visit(dual.tailscale_tls, &dual.ca_pem, &visitor_sni, "/")
        .await
        .expect("Tailscale listener should route visitor SNI");
    assert!(response.ends_with("hello from endpoint"), "{response}");

    endpoint_task.abort();
    dual.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lease_rotates_token_and_revoke_immediately_severs_open_visitor_stream() {
    let dir = tempfile::tempdir().unwrap();
    let Some(dual) = DualServer::start(dir.path(), &["--require-lease"]).await else {
        return;
    };
    let ts_http = https_client(DOMAIN, dual.tailscale_tls, &dual.ca_pem);
    let (id, hostname, initial_token, cert_pem, chain_pem, key_pem) =
        provision_tunnel_via_tailscale(&ts_http).await;

    // Lease 1 rotates token away from `initial_token`.
    let lease1: Value = ts_http
        .post(format!("https://{DOMAIN}/api/admin/tunnel/{id}/lease"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({ "ttlMs": 60_000 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token1 = lease1["token"].as_str().unwrap().to_owned();
    assert_ne!(token1, initial_token);
    assert_eq!(
        try_attach_bridge(
            dual.public_tls,
            &dual.ca_pem,
            &id,
            &initial_token,
            &["shuvcode"]
        )
        .await
        .unwrap_err(),
        "bad_token"
    );

    let (ws1, _) = try_attach_bridge(dual.public_tls, &dual.ca_pem, &id, &token1, &["shuvcode"])
        .await
        .unwrap();
    let acceptor = endpoint_tls_acceptor(&cert_pem, &chain_pem, &key_pem);
    let (_ep1, closed1) = spawn_blind_tls_endpoint(ws1, acceptor.clone());

    // Lease 2 rotates token again (`token2 != token1`) and immediately closes the stale `token1` bridge!
    let lease2: Value = ts_http
        .post(format!("https://{DOMAIN}/api/admin/tunnel/{id}/lease"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({ "ttlMs": 60_000 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token2 = lease2["token"].as_str().unwrap().to_owned();
    assert_ne!(token2, token1);
    tokio::time::timeout(Duration::from_secs(2), closed1)
        .await
        .expect("stale bridge should close on new lease")
        .unwrap();
    assert_eq!(
        try_attach_bridge(dual.public_tls, &dual.ca_pem, &id, &token1, &["shuvcode"])
            .await
            .unwrap_err(),
        "bad_token"
    );

    // Attach with `token2` and open a persistent bidirectional visitor TLS stream over Tailscale.
    let (ws2, _) = try_attach_bridge(dual.public_tls, &dual.ca_pem, &id, &token2, &["shuvcode"])
        .await
        .unwrap();
    let (_ep2, closed2) = spawn_blind_tls_endpoint(ws2, acceptor);

    let visitor_sni = format!("shuvcode.{hostname}");
    let tcp = TcpStream::connect(dual.tailscale_tls).await.unwrap();
    let server_name = ServerName::try_from(visitor_sni.clone()).unwrap();
    let mut visitor_tls = connector(&dual.ca_pem)
        .connect(server_name, tcp)
        .await
        .unwrap();

    visitor_tls.write_all(b"ping-live").await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(3), visitor_tls.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"echo:ping-live");

    // Revoke the lease mid-connection while `visitor_tls` is open and idle!
    let started = Instant::now();
    let revoke_resp = ts_http
        .post(format!("https://{DOMAIN}/api/admin/tunnel/{id}/revoke"))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_resp.status().as_u16(), 200);
    let revoked: Value = revoke_resp.json().await.unwrap();
    assert_eq!(revoked["revoked"].as_bool(), Some(true));

    // The already-open visitor stream MUST sever immediately (EOF or TCP RST error), well under 1s!
    let read_after_revoke =
        tokio::time::timeout(Duration::from_secs(1), visitor_tls.read(&mut buf))
            .await
            .expect("open visitor stream must drop immediately on revoke");
    match read_after_revoke {
        Ok(0) | Err(_) => {}
        Ok(bytes) => panic!(
            "expected EOF/reset after revoke, got {} bytes: {:?}",
            bytes,
            &buf[..bytes]
        ),
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "revoke stream teardown took {:?}",
        started.elapsed()
    );

    tokio::time::timeout(Duration::from_secs(1), closed2)
        .await
        .expect("bridge WebSocket must close immediately on revoke")
        .unwrap();

    // Neither `token2` bridge reconnect nor new visitor connections succeed after revoke,
    // while `ADMIN_TOKEN` management routes (`GET /api/tunnel/<id>`) still work cleanly.
    assert_eq!(
        try_attach_bridge(dual.public_tls, &dual.ca_pem, &id, &token2, &["shuvcode"])
            .await
            .unwrap_err(),
        "bad_token"
    );
    assert!(
        visit(dual.tailscale_tls, &dual.ca_pem, &visitor_sni, "/")
            .await
            .is_err()
    );
    let info_resp = ts_http
        .get(format!("https://{DOMAIN}/api/tunnel/{id}"))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(info_resp.status().as_u16(), 200);

    dual.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ttl_expiry_immediately_severs_open_visitor_stream_without_client_activity() {
    let dir = tempfile::tempdir().unwrap();
    let Some(dual) = DualServer::start(dir.path(), &["--require-lease"]).await else {
        return;
    };
    let ts_http = https_client(DOMAIN, dual.tailscale_tls, &dual.ca_pem);
    let (id, hostname, _initial_token, cert_pem, chain_pem, key_pem) =
        provision_tunnel_via_tailscale(&ts_http).await;

    // Issue a short 1.2s lease.
    let lease: Value = ts_http
        .post(format!("https://{DOMAIN}/api/admin/tunnel/{id}/lease"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({ "ttlMs": 1_200 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = lease["token"].as_str().unwrap().to_owned();

    let (ws, _) = try_attach_bridge(dual.public_tls, &dual.ca_pem, &id, &token, &["shuvcode"])
        .await
        .unwrap();
    let acceptor = endpoint_tls_acceptor(&cert_pem, &chain_pem, &key_pem);
    let (_ep, closed) = spawn_blind_tls_endpoint(ws, acceptor);

    let visitor_sni = format!("shuvcode.{hostname}");
    let tcp = TcpStream::connect(dual.tailscale_tls).await.unwrap();
    let server_name = ServerName::try_from(visitor_sni).unwrap();
    let mut visitor_tls = connector(&dual.ca_pem)
        .connect(server_name, tcp)
        .await
        .unwrap();

    visitor_tls.write_all(b"before-ttl").await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), visitor_tls.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"echo:before-ttl");

    // Send NO client or visitor traffic; wait for the 1.2s TTL + 2s periodic sweep to sever the open stream!
    let read_on_expiry = tokio::time::timeout(Duration::from_secs(5), visitor_tls.read(&mut buf))
        .await
        .expect(
            "periodic lease sweep must sever open visitor stream on TTL expiry without traffic",
        );
    match read_on_expiry {
        Ok(0) | Err(_) => {}
        Ok(bytes) => panic!("expected EOF/reset on TTL expiry, got {bytes} bytes"),
    }

    tokio::time::timeout(Duration::from_secs(2), closed)
        .await
        .expect("bridge WebSocket must close on TTL expiry")
        .unwrap();

    // Expired token cannot re-attach.
    assert_eq!(
        try_attach_bridge(dual.public_tls, &dual.ca_pem, &id, &token, &["shuvcode"])
            .await
            .unwrap_err(),
        "bad_token"
    );

    dual.stop().await;
}
