use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, Request, State,
    },
    http::{header, uri::Authority, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    sync::{broadcast, mpsc, watch, Semaphore},
};
use verre_agent_api::Result;
use verre_proto::rpc::{ErrorCode, HelloParams, RpcRequest, RpcResponse};

use crate::{internal, Core};

mod attachments;
mod auth;
#[cfg(target_os = "linux")]
mod control;
mod lan;
#[cfg(target_os = "linux")]
mod local_socket;
mod rpc;
#[cfg(target_os = "linux")]
mod ssh_login;
#[cfg(target_os = "linux")]
pub use crate::sessions::handoff::{Answer as ControlAnswer, Observation as ControlObservation};
#[cfg(target_os = "linux")]
pub use control::{
    control_get, control_read, control_wait, read_control_status, ControlStatus, WaitOutcome,
    WaitResult,
};
#[cfg(target_os = "linux")]
pub use ssh_login::read_ssh_ticket;
mod tailscale;

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

const PLACEHOLDER: &str = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
    <title>Verre</title><h1>Verre</h1><p>The web UI has not been built yet.</p></html>";
const DEFAULT_PORT: u16 = 47600;
const HEARTBEAT_TIMEOUT_CLOSE_CODE: u16 = 4000;
const WS_COMPRESS_MIN_BYTES: usize = 4 * 1024;
const WS_COMPRESS_BLOCKING_BYTES: usize = 64 * 1024;
const WS_SEND_TIMEOUT_BASE_SECS: u64 = 15;
const WS_SEND_TIMEOUT_MAX_SECS: u64 = 90;
const WS_SEND_BYTES_PER_EXTRA_SEC: usize = 64 * 1024;
const WS_PRIORITY_QUEUE: usize = 64;
const WS_NORMAL_QUEUE: usize = 256;
const WS_NORMAL_EVENT_RESERVE: usize = 64;
const WS_RESYNC_FRAME: &str = r#"{"event":"app.resync","data":{}}"#;
const MAX_CONCURRENT_PDF_STREAMS: usize = 4;
const PDF_STREAM_CHUNK: usize = 64 * 1024;

pub fn valid_ssh_ticket(ticket: &str) -> bool {
    ticket.strip_prefix("ssh_").is_some_and(|secret| {
        secret.len() == 64
            && secret
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub struct Server {
    listener: TcpListener,
    state: Arc<HttpState>,
    stop: watch::Sender<bool>,
    #[cfg(target_os = "linux")]
    ssh_login: Option<local_socket::LocalListener>,
    #[cfg(target_os = "linux")]
    local_control: Option<(local_socket::LocalListener, bool)>,
}

struct HttpState {
    core: Arc<Core>,
    auth: auth::Auth,
    #[cfg(target_os = "linux")]
    ssh_tickets: ssh_login::Tickets,
    address: SocketAddr,
    web_dir: Option<PathBuf>,
    stopping: watch::Receiver<bool>,
    starts: rpc::StartReceipts,
    pdf_streams: Arc<Semaphore>,
    /// The app as served on the LAN listener while serving. It holds this state, so it is
    /// taken out at shutdown to break the cycle.
    lan_router: Mutex<Option<Router>>,
}

#[derive(Clone)]
enum RequestHost {
    Local,
    /// Through Tailscale Serve or the user's reverse proxy, which reach Verre over loopback.
    Remote(Authority),
    /// Straight from the local network over plain HTTP.
    Lan(Authority),
}

impl Server {
    pub async fn bind(core: Arc<Core>, port: Option<u16>) -> Result<Self> {
        let configured = port.or_else(|| {
            let port = core.home.settings().port;
            (port != 0).then_some(port)
        });
        let listener = bind_loopback(configured).await.map_err(internal)?;
        let address = listener.local_addr().map_err(internal)?;
        let (stop, stopping) = watch::channel(false);
        let state = Arc::new(HttpState {
            core,
            auth: auth::Auth::new(),
            #[cfg(target_os = "linux")]
            ssh_tickets: ssh_login::Tickets::default(),
            address,
            web_dir: std::env::var_os("VERRE_WEB_DIR").map(PathBuf::from),
            stopping,
            starts: rpc::StartReceipts::default(),
            pdf_streams: Arc::new(Semaphore::new(MAX_CONCURRENT_PDF_STREAMS)),
            lan_router: Mutex::new(None),
        });
        Ok(Self {
            listener,
            state,
            stop,
            #[cfg(target_os = "linux")]
            ssh_login: None,
            #[cfg(target_os = "linux")]
            local_control: None,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.state.address
    }

    pub fn local_url(&self) -> String {
        format!(
            "http://{}/#token={}",
            self.address(),
            self.state.core.home.local_token()
        )
    }

    #[cfg(target_os = "linux")]
    pub fn enable_ssh_login(&mut self) -> io::Result<()> {
        if self.ssh_login.is_none() {
            self.ssh_login = Some(ssh_login::bind(
                self.state.core.home.root(),
                self.address().port(),
            )?);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn enable_local_control(&mut self) -> io::Result<()> {
        self.setup_local_control(false)
    }

    #[cfg(target_os = "linux")]
    pub fn enable_local_control_with_results(&mut self) -> io::Result<()> {
        self.setup_local_control(true)
    }

    #[cfg(target_os = "linux")]
    fn setup_local_control(&mut self, allow_results: bool) -> io::Result<()> {
        if let Some((_, current)) = &mut self.local_control {
            *current = allow_results;
        } else {
            let listener = control::bind(self.state.core.home.root(), self.address().port())?;
            self.local_control = Some((listener, allow_results));
        }
        Ok(())
    }

    pub fn enable_remote_proxy(&mut self, origin: &str) -> Result<()> {
        self.state.auth.enable_remote_proxy(origin)
    }

    pub async fn serve(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let core = self.state.core.clone();
        let state = self.state.clone();
        #[cfg(target_os = "linux")]
        let mut local_services = tokio::task::JoinSet::new();
        #[cfg(target_os = "linux")]
        if let Some(listener) = self.ssh_login {
            local_services.spawn(ssh_login::serve(listener, state.clone()));
        }
        #[cfg(target_os = "linux")]
        if let Some((listener, allow_results)) = self.local_control {
            core.handoff_capture.enable(allow_results);
            local_services.spawn(control::serve(listener, core.clone(), allow_results));
        }
        let app = Router::new()
            .route("/api/health", get(health))
            .route("/api/auth/local", post(auth::local))
            .route("/api/auth/pair", post(auth::pair))
            .route("/api/auth/session", get(auth::session))
            .route("/api/workspace/file", get(workspace_file))
            .route("/api/workspace/attachment", post(attachments::upload))
            .route("/api/ws", get(upgrade))
            .fallback(static_ui)
            .layer(middleware::from_fn_with_state(state.clone(), check_origin))
            .with_state(self.state);
        *state.lan_router.lock().unwrap() =
            Some(app.clone().layer(axum::Extension(lan::LanListener)));
        let history = tokio::spawn(core.clone().history_worker());
        let sessions = tokio::spawn(core.clone().session_worker());
        let rate_limits = tokio::spawn(core.clone().rate_limits_worker());
        let push = tokio::spawn(core.clone().push_worker());
        let serve_watch = tokio::spawn({
            let state = state.clone();
            async move { state.auth.watch_serve(&state).await }
        });
        let resume = tokio::spawn({
            let state = state.clone();
            async move { state.auth.resume(&state).await }
        });
        let result = axum::serve(
            self.listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown.await;
            self.stop.send_replace(true);
        })
        .await;
        #[cfg(target_os = "linux")]
        local_services.shutdown().await;
        resume.abort();
        let _ = resume.await;
        serve_watch.abort();
        let _ = serve_watch.await;
        state.lan_router.lock().unwrap().take();
        state.auth.stop().await;
        history.abort();
        sessions.abort();
        rate_limits.abort();
        push.abort();
        let _ = history.await;
        let _ = sessions.await;
        let _ = rate_limits.await;
        let _ = push.await;
        if tokio::time::timeout(Duration::from_secs(5), core.shutdown())
            .await
            .is_err()
        {
            core.home.log("Timed out shutting down agents");
        }
        result
    }
}

async fn bind_loopback(port: Option<u16>) -> io::Result<TcpListener> {
    if let Some(port) = port {
        return TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await;
    }
    for port in DEFAULT_PORT..=u16::MAX {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                continue
            }
            result => return result,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "No free Verre port",
    ))
}

async fn health() -> Json<serde_json::Value> {
    let mut body = json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(ts) = option_env!("VERRE_BUILD_TIMESTAMP").and_then(|v| v.parse::<u64>().ok()) {
        body["buildTimestamp"] = json!(ts);
    }
    if let Some(sha) = option_env!("VERRE_GIT_SHA").filter(|s| !s.is_empty()) {
        body["gitCommit"] = json!(sha);
    }
    Json(body)
}

async fn check_origin(
    State(state): State<Arc<HttpState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let lan = request.extensions().get::<lan::LanListener>().is_some();
    let headers = request.headers();
    let Some(host) = authority(headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let kind = if lan {
        if !state.auth.allows(&host, true) {
            return StatusCode::FORBIDDEN.into_response();
        }
        RequestHost::Lan(host.clone())
    } else if matches!(
        host.host().to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    ) {
        RequestHost::Local
    } else if state.auth.allows(&host, false) {
        RequestHost::Remote(host.clone())
    } else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if let Some(origin) = headers.get(header::ORIGIN) {
        let same_origin = origin
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Uri>().ok())
            .is_some_and(|origin| {
                matches!(
                    (&kind, origin.scheme_str()),
                    (RequestHost::Local, Some("http" | "https"))
                        | (RequestHost::Remote(_), Some("https"))
                        | (RequestHost::Lan(_), Some("http"))
                ) && origin
                    .path_and_query()
                    .is_none_or(|path| path.as_str() == "/")
                    && origin
                        .authority()
                        .is_some_and(|origin| origin.as_str().eq_ignore_ascii_case(host.as_str()))
            });
        if !same_origin || headers.get_all(header::ORIGIN).iter().count() != 1 {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    request.extensions_mut().insert(kind);
    next.run(request).await
}

fn authority(headers: &HeaderMap) -> Option<Authority> {
    if headers.get_all(header::HOST).iter().count() != 1 {
        return None;
    }
    let host: Authority = headers.get(header::HOST)?.to_str().ok()?.parse().ok()?;
    (!host.as_str().contains('@')).then_some(host)
}

async fn upgrade(
    State(state): State<Arc<HttpState>>,
    axum::Extension(host): axum::Extension<RequestHost>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(32 * 1024 * 1024)
        .on_upgrade(move |socket| websocket(socket, state, host))
}

async fn handshake(
    socket: &mut WebSocket,
    state: &HttpState,
    host: RequestHost,
    connection: &mut rpc::Connection,
) -> Option<auth::Client> {
    loop {
        let request = match socket.recv().await?.ok()? {
            Message::Text(text) => serde_json::from_str::<RpcRequest>(&text).ok()?,
            Message::Close(_) => return None,
            _ => continue,
        };
        let client = (request.method == "app.hello")
            .then(|| serde_json::from_value::<HelloParams>(request.params.clone()).ok())
            .flatten()
            .and_then(|params| state.auth.client(state, params.session.as_deref()?, &host));
        let response = if let Some(client) = &client {
            let response = rpc::dispatch(state, client, connection, request).await;
            if connection.hello {
                client.record_connection(state);
            }
            response
        } else {
            RpcResponse {
                id: request.id,
                error: Some(
                    verre_agent_api::AgentError::new(
                        ErrorCode::Unauthorized,
                        "Call app.hello with a valid session",
                    )
                    .into(),
                ),
                result: None,
            }
        };
        socket
            .send(Message::Text(serde_json::to_string(&response).ok()?.into()))
            .await
            .ok()?;
        if connection.hello {
            return client;
        }
    }
}

enum Outgoing {
    Frame(String),
    Resync,
    CloseAfter(String),
}

fn is_recoverable_by_resync(event: &verre_proto::rpc::ServerEvent) -> bool {
    use verre_proto::rpc::ServerEvent;
    matches!(
        event,
        ServerEvent::AppResync {}
            | ServerEvent::Thread { .. }
            | ServerEvent::ThreadCompleted { .. }
            | ServerEvent::ThreadsUpserted { .. }
            | ServerEvent::ThreadsRemoved { .. }
            | ServerEvent::AgentsUpdated { .. }
            | ServerEvent::AgentChanged { .. }
            | ServerEvent::AgentOptionsChanged { .. }
            | ServerEvent::ProjectsUpdated { .. }
            | ServerEvent::IndexProgress { .. }
    )
}

fn is_priority_method(method: &str) -> bool {
    matches!(
        method,
        "app.ping"
            | "app.presence"
            | "threads.close"
            | "threads.interrupt"
            | "prefs.get"
            | "prefs.set"
            | "projects.list"
            | "threads.list"
            | "threads.active"
            | "agents.list"
            | "settings.get"
            | "voice.status"
            | "remote.revokeDevice"
    )
}

fn ws_send_timeout(payload_bytes: usize) -> Duration {
    let extra = (payload_bytes / WS_SEND_BYTES_PER_EXTRA_SEC) as u64;
    Duration::from_secs(
        WS_SEND_TIMEOUT_BASE_SECS
            .saturating_add(extra)
            .min(WS_SEND_TIMEOUT_MAX_SECS),
    )
}

fn gzip_frame(json: String) -> Message {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    if encoder.write_all(json.as_bytes()).is_ok() {
        if let Ok(compressed) = encoder.finish() {
            if compressed.len().saturating_add(64) < json.len() {
                return Message::Binary(compressed.into());
            }
        }
    }
    Message::Text(json.into())
}

async fn encode_ws_frame(json: String, gzip: bool) -> Option<Message> {
    if gzip && json.len() >= WS_COMPRESS_MIN_BYTES {
        if json.len() >= WS_COMPRESS_BLOCKING_BYTES {
            tokio::task::spawn_blocking(move || gzip_frame(json))
                .await
                .ok()
        } else {
            Some(gzip_frame(json))
        }
    } else {
        Some(Message::Text(json.into()))
    }
}

struct WriterContext {
    resync_queued: Arc<AtomicBool>,
    gzip: bool,
    transport: &'static str,
    core: Arc<Core>,
}

async fn ws_writer(
    mut sink: futures_util::stream::SplitSink<WebSocket, Message>,
    mut priority_rx: mpsc::Receiver<Outgoing>,
    mut normal_rx: mpsc::Receiver<Outgoing>,
    mut cancel: watch::Receiver<bool>,
    ctx: WriterContext,
) {
    let mut priority_open = true;
    let mut normal_open = true;
    while priority_open || normal_open {
        let item = tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => return,
            msg = priority_rx.recv(), if priority_open => match msg {
                Some(msg) => msg,
                None => {
                    priority_open = false;
                    continue;
                }
            },
            msg = normal_rx.recv(), if normal_open => match msg {
                Some(msg) => msg,
                None => {
                    normal_open = false;
                    continue;
                }
            },
        };
        let frame = match item {
            Outgoing::CloseAfter(json) => {
                let Some(frame) = encode_ws_frame(json, ctx.gzip).await else {
                    return;
                };
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    sink.send(frame).await?;
                    sink.send(Message::Close(None)).await
                })
                .await;
                return;
            }
            Outgoing::Resync => {
                // Clear before sending so any subsequent drop can schedule one follow-up resync.
                ctx.resync_queued.store(false, Ordering::Release);
                Message::Text(WS_RESYNC_FRAME.into())
            }
            Outgoing::Frame(json) => {
                let Some(frame) = encode_ws_frame(json, ctx.gzip).await else {
                    return;
                };
                frame
            }
        };
        let bytes = match &frame {
            Message::Text(text) => text.len(),
            Message::Binary(data) => data.len(),
            _ => 0,
        };
        let timeout = ws_send_timeout(bytes);
        let sent = tokio::select! {
            _ = cancel.wait_for(|cancelled| *cancelled) => return,
            sent = tokio::time::timeout(timeout, sink.send(frame)) => sent,
        };
        match sent {
            Ok(Ok(())) => continue,
            Ok(Err(error)) => {
                tracing::warn!(
                    transport = ctx.transport,
                    bytes,
                    %error,
                    "websocket send failed"
                );
                ctx.core
                    .home
                    .log(&format!("{} WebSocket send failed", ctx.transport));
            }
            Err(_) => {
                tracing::warn!(
                    transport = ctx.transport,
                    bytes,
                    timeout_ms = timeout.as_millis() as u64,
                    "websocket send timed out"
                );
                ctx.core.home.log(&format!(
                    "{} WebSocket send timed out ({bytes} bytes)",
                    ctx.transport
                ));
            }
        }
        return;
    }
}

async fn websocket(mut socket: WebSocket, state: Arc<HttpState>, host: RequestHost) {
    const MAX_REQUESTS: usize = 32;
    const MAX_INTERRUPTS: usize = 2;
    let mut connection = rpc::Connection::default();
    let mut stopping = state.stopping.clone();
    if *stopping.borrow() {
        return;
    }
    let client = tokio::select! {
        _ = stopping.changed() => return,
        result = tokio::time::timeout(Duration::from_secs(4), handshake(&mut socket, &state, host, &mut connection)) => {
            let Ok(Some(client)) = result else { return };
            client
        }
    };
    let mut events = state.core.events.subscribe();
    let transport = if client.remote() { "remote" } else { "local" };
    let presence = state.core.presence_join(client.device_key());
    connection.presence = Some(presence.id());
    connection.remote = client.remote();
    let mut requests = tokio::task::JoinSet::new();
    let mut interrupts = HashSet::new();
    let mut pending_opens = HashMap::new();
    let invalidated = client.invalidated(&state, state.auth.changes());
    tokio::pin!(invalidated);
    if *stopping.borrow() {
        return;
    }
    let (sink, mut stream) = socket.split();
    let (priority_tx, priority_rx) = mpsc::channel(WS_PRIORITY_QUEUE);
    let (normal_tx, normal_rx) = mpsc::channel(WS_NORMAL_QUEUE);
    let (writer_cancel, writer_cancel_rx) = watch::channel(false);
    let resync_queued = Arc::new(AtomicBool::new(false));
    let mut writer = tokio::spawn(ws_writer(
        sink,
        priority_rx,
        normal_rx,
        writer_cancel_rx,
        WriterContext {
            resync_queued: resync_queued.clone(),
            gzip: connection.gzip,
            transport,
            core: state.core.clone(),
        },
    ));
    let mut graceful_close = false;
    let mut writer_done = false;
    let mut resync_pending = false;
    loop {
        let mut completed = None;
        let mut self_revoked = false;
        let mut subscriptions_changed = false;
        let mut priority = false;
        let mut recoverable_broadcast = false;
        let message = tokio::select! {
            _ = &mut invalidated => break,
            _ = stopping.changed() => break,
            _ = &mut writer => {
                writer_done = true;
                break;
            }
            permit = normal_tx.reserve(), if resync_pending && !resync_queued.load(Ordering::Acquire) => {
                match permit {
                    Ok(permit) => {
                        resync_queued.store(true, Ordering::Release);
                        resync_pending = false;
                        permit.send(Outgoing::Resync);
                        continue;
                    }
                    Err(_) => break,
                }
            }
            incoming = stream.next() => {
                let incoming = match incoming {
                    Some(Ok(message)) => message,
                    Some(Err(_)) => {
                        state.core.home.log(&format!("{transport} WebSocket receive failed"));
                        break;
                    }
                    None => break,
                };
                match incoming {
                    Message::Text(text) => {
                        let Ok(request) = serde_json::from_str::<RpcRequest>(&text) else {
                            break;
                        };
                        if !client.valid(&state) {
                            break;
                        }
                        let self_revoke = request.method == "remote.revokeDevice"
                            && request.params["deviceId"] == client.device_key();
                        let thread_id = request.params["threadId"].as_str().map(str::to_owned);
                        if request.method != "app.presence" {
                            state.core.heard_from(presence.id());
                        }
                        subscriptions_changed = request.method == "threads.close";
                        priority = is_priority_method(&request.method);
                        let interrupt = request.method == "threads.interrupt";
                        if self_revoke || matches!(request.method.as_str(), "threads.close" | "prefs.set" | "app.presence" | "app.ping") {
                            if request.method == "threads.close" {
                                if let Some(id) = thread_id {
                                    pending_opens.remove(&id);
                                }
                            }
                            let response = rpc::dispatch(&state, &client, &mut connection, request).await;
                            self_revoked = self_revoke && response.error.is_none();
                            serde_json::to_string(&response)
                        } else if (interrupt && interrupts.len() >= MAX_INTERRUPTS)
                            || (!interrupt && requests.len() - interrupts.len() >= MAX_REQUESTS)
                        {
                            priority = true;
                            serde_json::to_string(&json!({
                                "id": request.id,
                                "error": {"code": "busy", "message": "Too many concurrent requests"}
                            }))
                        } else {
                            let opened = if matches!(request.method.as_str(), "threads.open" | "threads.rollback") {
                                thread_id.inspect(|id| {
                                    pending_opens.insert(id.clone(), request.id);
                                })
                            } else {
                                None
                            };
                            let state = state.clone();
                            let client = client.clone();
                            let task = requests.spawn(async move {
                                let mut request_connection = rpc::Connection::default();
                                request_connection.hello = true;
                                let response = rpc::dispatch(&state, &client, &mut request_connection, request).await;
                                (response, request_connection, opened, priority)
                            });
                            if interrupt {
                                interrupts.insert(task.id());
                            }
                            continue;
                        }
                    }
                    Message::Close(frame) => {
                        if frame.is_some_and(|frame| frame.code == HEARTBEAT_TIMEOUT_CLOSE_CODE) {
                            state.core.home.log(&format!("{transport} WebSocket client heartbeat timed out"));
                        }
                        break;
                    }
                    _ => continue,
                }
            }
            Some(result) = requests.join_next_with_id(), if !requests.is_empty() => {
                let (id, (response, request_connection, opened, req_priority)) = match result {
                    Ok(done) => done,
                    Err(error) => {
                        interrupts.remove(&error.id());
                        continue;
                    }
                };
                interrupts.remove(&id);
                priority = req_priority;
                if opened.is_none_or(|id| {
                    if pending_opens.get(&id) != Some(&response.id) {
                        return false;
                    }
                    pending_opens.remove(&id);
                    true
                }) {
                    completed = Some(request_connection);
                }
                serde_json::to_string(&response)
            }
            event = events.recv() => {
                if !client.valid(&state) {
                    break;
                }
                match event {
                    Ok(event) if !connection.accepts(&event) => continue,
                    Ok(event) if matches!(&*event, verre_proto::rpc::ServerEvent::AppResync {}) => {
                        if !resync_queued.load(Ordering::Acquire) {
                            resync_pending = true;
                        }
                        continue;
                    }
                    Ok(event) if matches!(&*event, verre_proto::rpc::ServerEvent::RemoteUpdated { .. }) => {
                        serde_json::to_string(&verre_proto::rpc::ServerEvent::RemoteUpdated {
                            status: auth::status(&state, Some(&client)),
                        })
                    }
                    Ok(event) => {
                        recoverable_broadcast = is_recoverable_by_resync(&event);
                        serde_json::to_string(&*event)
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) if connection.hello => {
                        if !resync_queued.load(Ordering::Acquire) {
                            resync_pending = true;
                        }
                        continue;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        let Ok(message) = message else { break };
        if self_revoked {
            let sent = tokio::select! {
                _ = &mut writer => {
                    writer_done = true;
                    false
                }
                res = priority_tx.send(Outgoing::CloseAfter(message)) => res.is_ok(),
            };
            graceful_close = sent;
            break;
        }
        if recoverable_broadcast {
            if resync_queued.load(Ordering::Acquire) {
                continue;
            }
            if resync_pending || normal_tx.capacity() <= WS_NORMAL_EVENT_RESERVE {
                resync_pending = true;
                continue;
            }
            if normal_tx.try_send(Outgoing::Frame(message)).is_err() {
                resync_pending = true;
            }
            continue;
        }
        let mut outgoing = vec![Outgoing::Frame(message)];
        if let Some(completed) = completed {
            subscriptions_changed = true;
            match connection.merge(completed) {
                Some(events) => {
                    for event in events {
                        if connection.accepts(&event) {
                            if let Ok(message) = serde_json::to_string(&*event) {
                                outgoing.push(Outgoing::Frame(message));
                            }
                        }
                    }
                }
                None if !resync_queued.load(Ordering::Acquire) => {
                    resync_pending = true;
                }
                None => {}
            }
        }
        if subscriptions_changed {
            state
                .core
                .presence
                .set_open(presence.id(), connection.open_threads());
        }
        let tx = if priority { &priority_tx } else { &normal_tx };
        let mut failed = false;
        for item in outgoing {
            let queued = tokio::select! {
                _ = &mut invalidated => false,
                _ = stopping.changed() => false,
                _ = &mut writer => {
                    writer_done = true;
                    false
                }
                res = tx.send(item) => res.is_ok(),
            };
            if !queued {
                failed = true;
                break;
            }
        }
        if failed {
            break;
        }
    }
    drop(priority_tx);
    drop(normal_tx);
    if !writer_done {
        let drained = graceful_close
            && tokio::time::timeout(Duration::from_secs(6), &mut writer)
                .await
                .is_ok();
        if !drained {
            writer_cancel.send_replace(true);
            let _ = writer.await;
        }
    }
}

#[derive(Deserialize)]
struct WorkspaceFileQuery {
    #[serde(default)]
    cwd: String,
    path: String,
}

async fn workspace_file(
    State(state): State<Arc<HttpState>>,
    axum::Extension(host): axum::Extension<RequestHost>,
    headers: HeaderMap,
    Query(query): Query<WorkspaceFileQuery>,
) -> Response {
    let Some(client) = auth::bearer_client(&state, &host, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(permit) = Arc::clone(&state.pdf_streams).try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many concurrent PDF previews",
        )
            .into_response();
    };
    let params = verre_proto::rpc::WorkspaceFileParams {
        cwd: query.cwd,
        path: query.path,
        workspace_only: None,
    };
    match state.core.open_workspace_pdf(params, client.remote()).await {
        Ok((file, size, name)) => {
            let safe_name: String = name
                .chars()
                .filter(|ch| ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | ';'))
                .collect();
            let filename = if safe_name.is_empty() {
                "document.pdf"
            } else {
                &safe_name
            };
            let max_bytes = size.min(crate::workspace::PDF_LIMIT as u64);
            let reader = tokio::fs::File::from_std(file).take(max_bytes);
            let body_stream = stream::unfold((reader, permit), |(mut reader, permit)| async move {
                let mut buf = vec![0u8; PDF_STREAM_CHUNK];
                match reader.read(&mut buf).await {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        Some((Ok::<Vec<u8>, io::Error>(buf), (reader, permit)))
                    }
                    Err(error) => Some((Err(error), (reader, permit))),
                }
            });
            let mut response = Response::new(Body::from_stream(body_stream));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/pdf"),
            );
            response.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            if let Ok(len) = HeaderValue::from_str(&max_bytes.to_string()) {
                response.headers_mut().insert(header::CONTENT_LENGTH, len);
            }
            if let Ok(disposition) =
                HeaderValue::from_str(&format!("inline; filename=\"{filename}\""))
            {
                response
                    .headers_mut()
                    .insert(header::CONTENT_DISPOSITION, disposition);
            }
            response
        }
        Err(error) => {
            let status = match error.code {
                ErrorCode::Unauthorized => StatusCode::FORBIDDEN,
                ErrorCode::NotFound => StatusCode::NOT_FOUND,
                ErrorCode::BadRequest => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, error.message).into_response()
        }
    }
}

async fn static_ui(State(state): State<Arc<HttpState>>, request: Request) -> Response {
    let uri = request.uri();
    if uri.path() == "/api" || uri.path().starts_with("/api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let target = uri.path().trim_start_matches('/');
    let target = if target.is_empty() {
        "index.html"
    } else {
        target
    };
    if target.contains(['\\', ':'])
        || Path::new(target)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut asset = None;
    if let Some(root) = &state.web_dir {
        if let Ok(root) = tokio::fs::canonicalize(root).await {
            for name in [target, "index.html"] {
                if let Ok(path) = tokio::fs::canonicalize(root.join(name)).await {
                    if path.starts_with(&root) {
                        if let Ok(bytes) = tokio::fs::read(path).await {
                            asset = Some((name, Body::from(bytes)));
                            break;
                        }
                    }
                }
            }
        }
    } else {
        asset = embedded(target).or_else(|| embedded("index.html"));
    }
    let (name, body) = asset.unwrap_or_else(|| ("index.html", Body::from(PLACEHOLDER)));
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        body
    };
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.as_ref()).unwrap(),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let cache_control = if name.starts_with("assets/") {
        HeaderValue::from_static("public, max-age=31536000, immutable")
    } else {
        HeaderValue::from_static("no-cache")
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, cache_control);
    response
}

fn embedded(name: &str) -> Option<(&str, Body)> {
    let (_, bytes) = EMBEDDED.iter().find(|(path, _)| *path == name)?;
    Some((name, Body::from(*bytes)))
}

#[cfg(test)]
mod port_tests {
    use super::*;

    #[tokio::test]
    async fn chooses_a_stable_default_and_skips_bound_ports() {
        let first = bind_loopback(None).await.unwrap();
        let second = bind_loopback(None).await.unwrap();
        let first_port = first.local_addr().unwrap().port();
        assert!(first_port >= DEFAULT_PORT);
        assert!(second.local_addr().unwrap().port() > first_port);
    }

    #[tokio::test]
    async fn lagging_websocket_requests_resynchronization_without_closing() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite};
        use verre_proto::rpc::ServerEvent;

        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let session = home.new_local_session().unwrap();
        let core = Core::new(home, crate::registry::Registry::default());
        let server = Server::bind(core.clone(), Some(0)).await.unwrap();
        let request = format!("ws://{}/api/ws", server.address());
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopping.await;
        }));
        let (mut socket, _) = connect_async(request).await.unwrap();
        socket.send(tungstenite::Message::Text(json!({
            "id": 1, "method": "app.hello", "params": {"protocolVersion": 1, "clientName": "test", "session": session},
        }).to_string().into())).await.unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()["id"],
            1
        );
        for _ in 0..2048 {
            core.publish(ServerEvent::ProjectsUpdated {
                projects: Vec::new(),
            });
        }
        let frame = socket.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap()).unwrap()["event"],
            "app.resync"
        );
        socket
            .send(tungstenite::Message::Text(
                json!({
                    "id": 2, "method": "projects.list", "params": {},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let value: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if value["id"] == 2 {
                    assert_eq!(value["result"]["projects"], json!([]));
                    break;
                }
            }
        })
        .await
        .unwrap();
        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }

    #[test]
    fn ws_send_timeout_scales_with_payload_size() {
        assert_eq!(ws_send_timeout(0), Duration::from_secs(15));
        assert_eq!(ws_send_timeout(64 * 1024 - 1), Duration::from_secs(15));
        assert_eq!(ws_send_timeout(64 * 1024), Duration::from_secs(16));
        assert_eq!(ws_send_timeout(512 * 1024), Duration::from_secs(23));
        assert_eq!(ws_send_timeout(16 * 1024 * 1024), Duration::from_secs(90));
    }

    #[test]
    fn gzip_frame_compresses_text_and_keeps_small_or_incompressible_plain() {
        use std::io::Read;
        let compressible = format!("{{\"text\":\"{}\"}}", "verre-payload-".repeat(1024));
        match gzip_frame(compressible.clone()) {
            Message::Binary(bytes) => {
                assert!(bytes.len() < compressible.len() / 5);
                let mut decoded = String::new();
                flate2::read::GzDecoder::new(&bytes[..])
                    .read_to_string(&mut decoded)
                    .unwrap();
                assert_eq!(decoded, compressible);
            }
            other => panic!("expected compressed binary frame, got {other:?}"),
        }

        // Small or hard-to-shrink payloads that do not beat the savings margin stay plain text.
        assert!(matches!(
            gzip_frame(r#"{"id":1,"result":{"ok":true}}"#.into()),
            Message::Text(_)
        ));
    }

    #[tokio::test]
    async fn negotiated_gzip_compresses_only_remote_large_frames() {
        use futures_util::{SinkExt, StreamExt};
        use std::io::Read;
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{self, client::IntoClientRequest},
        };

        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let local_session = home.new_local_session().unwrap();
        let device_id = "0123456789abcdef0123456789abcdef".to_owned();
        let remote_secret = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let remote_session = format!("{device_id}.{remote_secret}");
        home.change_state(|state| {
            state.devices.insert(
                device_id.clone(),
                crate::home::Device {
                    token_hash: crate::home::device_token_hash(remote_secret),
                    lan: false,
                    details: verre_proto::rpc::RemoteDevice {
                        id: device_id.clone(),
                        name: "iPhone".into(),
                        created_at: 0,
                        last_seen_at: None,
                        current: false,
                        manage_host: false,
                    },
                    push: None,
                },
            );
        })
        .unwrap();
        let core = Core::new(home, crate::registry::Registry::default());
        let mut server = Server::bind(core.clone(), Some(0)).await.unwrap();
        server
            .enable_remote_proxy("https://verre.example.test:8443")
            .unwrap();
        let local_url = format!("ws://{}/api/ws", server.address());
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopping.await;
        }));

        // Store a compressible 16 KiB prefs object for both local and remote devices.
        let large_value = "repeated-setting-value-".repeat(800);
        core.prefs_set("local", json!({ "blob": large_value }))
            .unwrap();
        core.prefs_set(&device_id, json!({ "blob": large_value }))
            .unwrap();

        let remote_request = || {
            let mut req = local_url.clone().into_client_request().unwrap();
            req.headers_mut()
                .insert("Host", HeaderValue::from_static("verre.example.test:8443"));
            req.headers_mut().insert(
                "Origin",
                HeaderValue::from_static("https://verre.example.test:8443"),
            );
            req
        };

        // Remote client with compression: ["gzip"] gets binary gzip for large payloads and text for small ones.
        let (mut compressed, _) = connect_async(remote_request()).await.unwrap();
        compressed
            .send(tungstenite::Message::Text(
                json!({
                    "id": 1,
                    "method": "app.hello",
                    "params": {
                        "protocolVersion": 1,
                        "clientName": "test",
                        "session": remote_session,
                        "compression": ["gzip"],
                    },
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            compressed.next().await.unwrap().unwrap(),
            tungstenite::Message::Text(_)
        ));
        compressed
            .send(tungstenite::Message::Text(
                json!({"id": 2, "method": "app.ping", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            compressed.next().await.unwrap().unwrap(),
            tungstenite::Message::Text(_)
        ));
        compressed
            .send(tungstenite::Message::Text(
                json!({"id": 3, "method": "prefs.get", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let frame = compressed.next().await.unwrap().unwrap();
        match frame {
            tungstenite::Message::Binary(bytes) => {
                assert!(bytes.len() < 1024);
                let mut decoded = String::new();
                flate2::read::GzDecoder::new(&bytes[..])
                    .read_to_string(&mut decoded)
                    .unwrap();
                let value: serde_json::Value = serde_json::from_str(&decoded).unwrap();
                assert_eq!(value["id"], 3);
                assert_eq!(value["result"]["prefs"]["blob"], large_value);
            }
            other => panic!("expected gzipped binary response, got {other:?}"),
        }

        // Legacy remote client without compression still receives plain text.
        let (mut plain, _) = connect_async(remote_request()).await.unwrap();
        plain
            .send(tungstenite::Message::Text(
                json!({
                    "id": 1,
                    "method": "app.hello",
                    "params": {
                        "protocolVersion": 1,
                        "clientName": "legacy",
                        "session": remote_session,
                    },
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            plain.next().await.unwrap().unwrap(),
            tungstenite::Message::Text(_)
        ));
        plain
            .send(tungstenite::Message::Text(
                json!({"id": 2, "method": "prefs.get", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let frame = plain.next().await.unwrap().unwrap();
        match frame {
            tungstenite::Message::Text(text) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["id"], 2);
                assert_eq!(value["result"]["prefs"]["blob"], large_value);
            }
            other => panic!("expected plain text response for legacy client, got {other:?}"),
        }

        // Local desktop client keeps plain text even when advertising gzip (no loopback CPU cost).
        let (mut local, _) = connect_async(&local_url).await.unwrap();
        local
            .send(tungstenite::Message::Text(
                json!({
                    "id": 1,
                    "method": "app.hello",
                    "params": {
                        "protocolVersion": 1,
                        "clientName": "desktop",
                        "session": local_session,
                        "compression": ["gzip"],
                    },
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        assert!(matches!(
            local.next().await.unwrap().unwrap(),
            tungstenite::Message::Text(_)
        ));
        local
            .send(tungstenite::Message::Text(
                json!({"id": 2, "method": "prefs.get", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let frame = local.next().await.unwrap().unwrap();
        assert!(matches!(frame, tungstenite::Message::Text(_)));

        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn burst_events_coalesce_resync_without_flooding() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::{connect_async, tungstenite};
        use verre_proto::rpc::ServerEvent;

        let root = tempfile::tempdir().unwrap();
        let home = crate::home::Home::open(root.path().join(".verre"), root.path().into()).unwrap();
        let session = home.new_local_session().unwrap();
        let core = Core::new(home, crate::registry::Registry::default());
        let server = Server::bind(core.clone(), Some(0)).await.unwrap();
        let request = format!("ws://{}/api/ws", server.address());
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let serving = tokio::spawn(server.serve(async {
            let _ = stopping.await;
        }));

        let (mut socket, _) = connect_async(request).await.unwrap();
        socket
            .send(tungstenite::Message::Text(
                json!({
                    "id": 1,
                    "method": "app.hello",
                    "params": {"protocolVersion": 1, "clientName": "test", "session": session},
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let _ = socket.next().await.unwrap().unwrap();

        // Publish 4000 events before the client drains anything; resyncs must stay bounded.
        for _ in 0..4000 {
            core.publish(ServerEvent::ProjectsUpdated {
                projects: Vec::new(),
            });
        }
        // Send a sentinel RPC after publishing so we know when the burst has been processed.
        socket
            .send(tungstenite::Message::Text(
                json!({"id": 2, "method": "threads.find", "params": {"threadId": "missing", "query": ""}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

        let mut resyncs = 0usize;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let value: serde_json::Value =
                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if value["event"] == "app.resync" {
                    resyncs += 1;
                }
                if value["id"] == 2 {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            (1..=4).contains(&resyncs),
            "expected coalesced app.resync frames, got {resyncs}"
        );

        stop.send(()).unwrap();
        serving.await.unwrap().unwrap();
    }
}
