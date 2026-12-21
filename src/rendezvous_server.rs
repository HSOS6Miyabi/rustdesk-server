use crate::common::*;
use crate::peer::*;
use hbb_common::bytes::BufMut;
use hbb_common::{
    allow_err, bail,
    bytes::{Bytes, BytesMut},
    bytes_codec::BytesCodec,
    config,
    futures::future::join_all,
    futures_util::{
        sink::SinkExt,
        stream::{SplitSink, StreamExt},
    },
    log,
    protobuf::{Message as _, MessageField},
    rendezvous_proto::{
        register_pk_response::Result::{INVALID_ID_FORMAT, TOO_FREQUENT, UUID_MISMATCH},
        *,
    },
    sodiumoxide::crypto::{
        box_, box_::PublicKey, box_::SecretKey, secretbox, secretbox::Key, secretbox::Nonce, sign,
    },
    sodiumoxide::hex,
    tcp,
    tcp::Encrypt,
    tcp::{listen_any, FramedStream},
    timeout,
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, Mutex},
        time::{interval, Duration},
    },
    tokio_util::codec::Framed,
    try_into_v4,
    udp::FramedSocket,
    AddrMangle, ResultType,
};
use ipnetwork::Ipv4Network;

use crate::jwt;
use crate::device_deployment;
use crate::relay_policy;
use crate::geoip_country;
use crate::control_roles;
use crate::connection_access;
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::{Arc, Weak},
    time::Instant,
};

#[derive(Clone, Debug)]
enum Data {
    Msg(Box<RendezvousMessage>, SocketAddr),
    RelayServers0(String),
    ManualRelayServers(RelayServers),
    RelayServers(Arc<RelayServers>, RelayServers),
    ManagedRelays(relay_policy::RelayPolicy),
    CountryData(geoip_country::CountryDatabase),
}

// Keep HTTP authorization and TimescaleDB operations off the shared listener loop. Queue a
// bounded amount of work and preserve arrival order for each device.
const MAX_UDP_REGISTRATIONS: usize = 32;
type UdpRegistration = (RegisterPk, SocketAddr);

#[derive(Default)]
struct UdpRegistrations {
    by_id: HashMap<String, VecDeque<UdpRegistration>>,
    outstanding: usize,
}

impl UdpRegistrations {
    fn schedule(&mut self, job: UdpRegistration) -> Result<Option<UdpRegistration>, register_pk_response::Result> {
        if self.outstanding >= MAX_UDP_REGISTRATIONS {
            return Err(TOO_FREQUENT);
        }
        self.outstanding += 1;
        if let Some(queue) = self.by_id.get_mut(&job.0.id) {
            queue.push_back(job);
            Ok(None)
        } else {
            self.by_id.insert(job.0.id.clone(), VecDeque::new());
            Ok(Some(job))
        }
    }

    fn finished(&mut self, id: &str) -> Option<UdpRegistration> {
        self.outstanding -= 1;
        let next = self.by_id.get_mut(id)?.pop_front();
        if next.is_none() {
            self.by_id.remove(id);
        }
        next
    }
}

const REG_TIMEOUT: Duration = Duration::from_secs(30);
type TcpStreamSink = SplitSink<Framed<TcpStream, BytesCodec>, Bytes>;
type WsSink = SplitSink<tokio_tungstenite::WebSocketStream<TcpStream>, tungstenite::Message>;
struct SafeWsSink {
    sink: WsSink,
    encrypt: Option<Encrypt>,
}

// A registration belongs to the live connection, not to any one connection
// attempt. The lookup table must not keep its socket open after disconnect.
struct WsTarget {
    id: String,
    sink: Mutex<Sink>,
}

impl WsTarget {
    async fn send(&self, msg: &RendezvousMessage) -> ResultType<()> {
        timeout(3000, async { self.sink.lock().await.send(msg).await }).await??;
        Ok(())
    }
}

#[derive(Default)]
struct WsSession {
    target: Option<Arc<WsTarget>>,
    lifetime: Arc<()>,
}

// The transport reader outlives a transferred reply writer. Keep its receive
// state local and use a weak reference to identify this connection on teardown.
#[derive(Default)]
struct Caller {
    writer: Option<Weak<Mutex<Sink>>>,
    inbound: Option<Encrypt>,
}

impl Caller {
    fn set_tcp_key(&mut self, writer: &mut SafeTcpStreamSink, key: secretbox::Key) {
        let cipher = Encrypt::new(key);
        self.inbound = Some(cipher.clone());
        writer.encrypt = Some(cipher);
    }

    fn decode(&mut self, bytes: &mut BytesMut) -> std::io::Result<()> {
        match self.inbound.as_mut() {
            Some(cipher) => cipher.dec(bytes),
            None => Ok(()),
        }
    }
}

type ReplyWriter = Arc<Mutex<Sink>>;

#[derive(Default)]
struct Replies {
    writers: HashMap<SocketAddr, ReplyWriter>,
    ice: HashMap<SocketAddr, WebRtcIceRoute>,
}

impl Replies {
    fn owns(&self, addr: SocketAddr, caller: &Caller) -> bool {
        match (self.writers.get(&addr), &caller.writer) {
            (Some(writer), Some(owner)) => owner.ptr_eq(&Arc::downgrade(writer)),
            _ => false,
        }
    }

    fn register(&mut self, addr: SocketAddr, caller: &mut Caller, sink: &mut Option<Sink>) -> bool {
        let Some(sink) = sink.take() else {
            return self.owns(addr, caller);
        };
        let writer = Arc::new(Mutex::new(sink));
        caller.writer = Some(Arc::downgrade(&writer));
        self.ice.remove(&addr);
        self.writers.insert(addr, writer);
        true
    }

    fn take(&mut self, addr: SocketAddr) -> Option<ReplyWriter> {
        self.ice.remove(&addr);
        self.writers.remove(&addr)
    }

    fn close(&mut self, addr: SocketAddr, caller: &Caller) {
        if self.owns(addr, caller) {
            self.take(addr);
        }
    }
}

async fn write_reply(writer: ReplyWriter, message: &RendezvousMessage) -> ResultType<()> {
    // A slow receiver must never hold the shared routing table during I/O.
    timeout(3000, async { writer.lock().await.send(message).await }).await??;
    Ok(())
}

enum Registration {
    Udp,
    Tcp,
    WebSocket(Weak<()>),
}

fn peer_online(peer: &Peer) -> bool {
    peer.socket_addr.port() != 0
        && peer.last_reg_time.elapsed() < REG_TIMEOUT
        && peer.ws_lifetime.as_ref().map_or(true, |owner| owner.strong_count() != 0)
}

struct SafeTcpStreamSink {
    sink: TcpStreamSink,
    encrypt: Option<Encrypt>,
}
enum Sink {
    Wss(SafeWsSink),
    Tss(SafeTcpStreamSink),
}

impl Sink {
    async fn send(&mut self, msg: &RendezvousMessage) -> ResultType<()> {
        let mut bytes = msg.write_to_bytes()?;
        match self {
            Sink::Wss(s) => {
                if let Some(key) = s.encrypt.as_mut() {
                    bytes = key.enc(&bytes);
                }
                s.sink.send(tungstenite::Message::Binary(bytes.into())).await?;
            }
            Sink::Tss(s) => {
                if let Some(key) = s.encrypt.as_mut() {
                    bytes = key.enc(&bytes);
                }
                s.sink.send(Bytes::from(bytes)).await?;
            }
        }
        Ok(())
    }
}
type Sender = mpsc::UnboundedSender<Data>;
type Receiver = mpsc::UnboundedReceiver<Data>;
static ROTATION_RELAY_SERVER: AtomicUsize = AtomicUsize::new(0);
type RelayServers = Vec<String>;

// Membership and health are different state. Repeating a managed feed must
// not revive dead nodes, and a result from an old pool must not replace a new one.
#[derive(Clone, Default)]
struct RelayPool {
    configured: Arc<RelayServers>,
    active: Arc<RelayServers>,
    checking: bool,
}

impl RelayPool {
    fn configure(&mut self, servers: RelayServers) {
        if *self.configured != servers {
            self.configured = Arc::new(servers);
            self.active = self.configured.clone();
            self.checking = false;
        }
    }

    fn begin_check(&mut self) -> Option<Arc<RelayServers>> {
        if self.checking || self.configured.len() < 2 {
            return None;
        }
        self.checking = true;
        Some(self.configured.clone())
    }

    fn finish_check(&mut self, source: &Arc<RelayServers>, active: RelayServers) {
        if Arc::ptr_eq(source, &self.configured) {
            self.active = Arc::new(active);
            self.checking = false;
        }
    }
}

const CHECK_RELAY_TIMEOUT: u64 = 3_000;
static ALWAYS_USE_RELAY: AtomicBool = AtomicBool::new(false);
static MUST_LOGIN: AtomicBool = AtomicBool::new(false);

const WEBRTC_ICE_MAX_OFFER: usize = 32 * 1024;
const WEBRTC_ICE_MAX_CANDIDATE: usize = 8 * 1024;
const WEBRTC_ICE_MAX_SESSION_KEY: usize = 256;
const WEBRTC_ICE_MAX_ROUTES: usize = 4096;
const WEBRTC_ICE_MAX_MESSAGES_PER_ROUTE: usize = 512;
const WEBRTC_ICE_ROUTE_LIFETIME: Duration = Duration::from_secs(45);

struct WebRtcIceRoute {
    target_id: String,
    target_addr: SocketAddr,
    created: Instant,
    session_key: String,
    messages: usize,
}

impl WebRtcIceRoute {
    fn new(target_id: String, target_addr: SocketAddr) -> Self {
        Self {
            target_id,
            target_addr: try_into_v4(target_addr),
            created: Instant::now(),
            session_key: String::new(),
            messages: 0,
        }
    }

    fn accept(&mut self, candidate: &IceCandidate) -> bool {
        if self.created.elapsed() >= WEBRTC_ICE_ROUTE_LIFETIME
            || self.messages >= WEBRTC_ICE_MAX_MESSAGES_PER_ROUTE
            || candidate.session_key.is_empty()
            || candidate.session_key.len() > WEBRTC_ICE_MAX_SESSION_KEY
            || candidate.candidate.is_empty()
            || candidate.candidate.len() > WEBRTC_ICE_MAX_CANDIDATE
        {
            return false;
        }
        if self.session_key.is_empty() {
            self.session_key = candidate.session_key.clone();
        } else if self.session_key != candidate.session_key {
            return false;
        }
        self.messages += 1;
        true
    }
}

const MAX_RELAY_UUID_LEN: usize = 128;

// The peer sends this uuid to whatever relay_server names, so keep control bytes out of it.
fn relay_request_for_peer(request: RequestRelay, addr: SocketAddr) -> RequestRelay {
    RequestRelay {
        socket_addr: AddrMangle::encode(addr).into(),
        token: Default::default(),
        // The peer expects permission overrides and audit context to come from the server.
        control_permissions: MessageField::none(),
        controlled_context: MessageField::none(),
        ..request
    }
}

fn validate_relay_uuid(value: &str) -> Result<(), &'static str> {
    if value.is_empty()
        || value.len() > MAX_RELAY_UUID_LEN
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Invalid relay UUID");
    }
    Ok(())
}

// A peer acknowledging a RequestRelay leaves both fields empty.
fn validate_relay_response(uuid: &str, relay_server: &str) -> Result<(), &'static str> {
    if uuid.is_empty() && relay_server.is_empty() {
        return Ok(());
    }
    validate_relay_uuid(uuid)
}

// An online query for about 5000 ids is the largest message a client sends here.
const DEFAULT_MAX_MESSAGE_KB: usize = 64;
// A knob that can be turned to unbounded is not a bound.
const MAX_MESSAGE_KB_CAP: usize = 64 << 10;
// tungstenite's default, so raising MAX_MESSAGE_KB does not widen a frame past it.
const WS_DEFAULT_MAX_FRAME_SIZE: usize = 16 << 20;
// Every connection pays its read buffer up front, and tungstenite's default is 128 KiB.
const WS_BUFFER_SIZE: usize = 8 << 10;
static MAX_MESSAGE: Lazy<usize> =
    Lazy::new(|| max_message_kb(&get_arg("MAX_MESSAGE_KB")) << 10);

fn max_message_kb(arg: &str) -> usize {
    match arg.parse::<usize>() {
        Ok(kb) if kb > 0 => kb.min(MAX_MESSAGE_KB_CAP),
        _ => DEFAULT_MAX_MESSAGE_KB,
    }
}

// Store punch hole requests
use once_cell::sync::Lazy;
use tokio::sync::Mutex as TokioMutex; // differentiate if needed
#[derive(Clone)]
struct PunchReqEntry { tm: Instant, from_ip: String, to_ip: String, to_id: String }
static PUNCH_REQS: Lazy<TokioMutex<VecDeque<PunchReqEntry>>> = Lazy::new(|| TokioMutex::new(VecDeque::new()));
const PUNCH_REQ_DEDUPE_SEC: u64 = 60;
static PUNCH_REQ_MAX: Lazy<usize> =
    Lazy::new(|| get_arg("MAX_PUNCH_REQUESTS").parse().unwrap_or(100_000));

async fn record_punch_req(from_ip: String, to_ip: String, to_id: String) {
    let max = *PUNCH_REQ_MAX;
    if max == 0 { return; }
    let mut lock = PUNCH_REQS.lock().await;
    let mut dup = false;
    for e in lock.iter().rev().take(30) { // only check recent tail subset for speed
        if e.from_ip == from_ip && e.to_id == to_id {
            if e.tm.elapsed().as_secs() < PUNCH_REQ_DEDUPE_SEC { dup = true; }
            break;
        }
    }
    if !dup {
        if lock.len() >= max { lock.pop_front(); }
        lock.push_back(PunchReqEntry { tm: Instant::now(), from_ip, to_ip, to_id });
    }
}



#[derive(Clone)]
struct Inner {
    serial: i32,
    version: String,
    software_url: String,
    mask: Option<Ipv4Network>,
    local_ip: String,
    sk: Option<sign::SecretKey>,
    secure_tcp_pk_b: PublicKey,
    secure_tcp_sk_b: SecretKey,
}

#[derive(Clone)]
pub struct RendezvousServer {
    replies: Arc<Mutex<Replies>>,
    pm: PeerMap,
    udp_registrations: Arc<Mutex<UdpRegistrations>>,
    tx: Sender,
    relays: RelayPool,
    relay_policy: Arc<relay_policy::RelayPolicy>,
    geoip_country: Arc<geoip_country::CountryDatabase>,
    default_relay_servers: String,
    manual_relay: Option<Arc<crate::manual_relay::ManualRelaySettings>>,
    force_relay_settings: Option<Arc<crate::force_relay::ForceRelaySettings>>,
    rendezvous_servers: Arc<Vec<String>>,
    inner: Arc<Inner>,
    ws_map: Arc<Mutex<HashMap<SocketAddr, Weak<WsTarget>>>>,
}

enum LoopFailure {
    UdpSocket,
    Listener3,
    Listener2,
    Listener,
    ConsoleListener,
}

impl RendezvousServer {
    pub fn start(port: i32, serial: i32, key: &str, rmem: usize) -> ResultType<()> {
        Self::start_with_bind(None, port, serial, key, rmem)
    }

    #[tokio::main(flavor = "multi_thread")]
    pub async fn start_with_bind(
        bind_addr: Option<IpAddr>,
        port: i32,
        serial: i32,
        key: &str,
        rmem: usize,
    ) -> ResultType<()> {
        validate_listener_port(port, 3)?;
        let (key, sk) = Self::get_server_sk(key)?;
        let nat_port = port - 1;
        let ws_port = port + 2;
        let pm = PeerMap::new().await?;
        log::info!("serial={}", serial);
        let rendezvous_servers = get_servers(&get_arg("rendezvous-servers"), "rendezvous-servers");
        let mut socket = create_udp_listener(bind_addr, port, rmem).await?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Data>();
        let software_url = get_arg("software-url");
        let version = hbb_common::get_version_from_url(&software_url);
        if !version.is_empty() {
            log::info!("software_url: {}, version: {}", software_url, version);
        }
        let mask = get_arg("mask").parse().ok();
        let local_ip = if mask.is_none() {
            "".to_owned()
        } else {
            get_arg_or(
                "local-ip",
                local_ip_address::local_ip()
                    .map(|x| x.to_string())
                    .unwrap_or_default(),
            )
        };
        // For privacy use per connection key pair
        let (secure_tcp_pk_b, secure_tcp_sk_b) = box_::gen_keypair();
        let geoip_country = match geoip_country::load_from_environment() {
            Ok(Some(database)) => {
                log::info!(
                    "Loaded GeoLite2 Country {} data ({} CSV networks)",
                    database.data_format(),
                    database.block_count()
                );
                database
            }
            Ok(None) => geoip_country::CountryDatabase::default(),
            Err(err) => {
                log::warn!("Unable to load GeoLite2 country data: {}", err);
                geoip_country::CountryDatabase::default()
            }
        };
        let default_relay_servers = get_arg("relay-servers");
        let manual_relay = crate::manual_relay::ManualRelaySettings::load(
            &pm.db, relay_policy::managed(), &default_relay_servers,
        ).await?.map(Arc::new);
        let force_relay_boot = get_arg("ALWAYS_USE_RELAY").to_uppercase() == "Y";
        let force_relay_settings = crate::force_relay::ForceRelaySettings::load(
            &pm.db, relay_policy::managed(), force_relay_boot,
        ).await?.map(Arc::new);
        let initial_manual = match &manual_relay {
            Some(settings) => settings.saved().await,
            None => None,
        };
        let mut rs = Self {
            replies: Default::default(),
            pm,
            udp_registrations: Default::default(),
            tx: tx.clone(),
            relays: RelayPool::default(),
            relay_policy: Arc::new(relay_policy::RelayPolicy::default()),
            geoip_country: Arc::new(geoip_country),
            default_relay_servers: default_relay_servers.clone(),
            manual_relay,
            force_relay_settings,
            rendezvous_servers: Arc::new(rendezvous_servers),
            inner: Arc::new(Inner {
                serial,
                version,
                software_url,
                sk,
                mask,
                local_ip,
                secure_tcp_pk_b,
                secure_tcp_sk_b,
            }),
            ws_map: Arc::new(Mutex::new(HashMap::new())),
        };
        log::info!("mask: {:?}", rs.inner.mask);
        log::info!("local-ip: {:?}", rs.inner.local_ip);
        std::env::set_var("PORT_FOR_API", port.to_string());
        if let Some(saved) = initial_manual {
            // Keep the existing validation path on restart; if the saved list no
            // longer passes it, retain the ordinary explicit startup fallback.
            let validated = get_servers(&saved.join(","), "relay-servers");
            if validated == saved {
                rs.relays.configure(validated);
            } else {
                log::warn!("Saved manual relay configuration no longer validates; using startup configuration");
                rs.parse_relay_servers(&default_relay_servers);
            }
        } else {
            rs.parse_relay_servers(&default_relay_servers);
        }
        let mut listener = create_tcp_listener(bind_addr, port).await?;
        let mut listener2 = create_tcp_listener(bind_addr, nat_port).await?;
        let mut listener3 = create_tcp_listener(bind_addr, ws_port).await?;
        let mut listener_console = listen_console(bind_addr, nat_port as _).await?;
        log::info!("Listening on tcp/udp {}", listener.local_addr()?);
        log::info!(
            "Listening on tcp {}, extra port for NAT test",
            listener2.local_addr()?
        );
        log::info!("Listening on websocket {}", listener3.local_addr()?);
        log::info!("MAX_MESSAGE_KB={}", *MAX_MESSAGE >> 10);
        let test_addr = get_arg("TEST_HBBS");
        if let Some(settings) = &rs.force_relay_settings {
            ALWAYS_USE_RELAY.store(settings.initial().await, Ordering::SeqCst);
        } else if force_relay_boot {
            ALWAYS_USE_RELAY.store(true, Ordering::SeqCst);
        }
        log::info!(
            "ALWAYS_USE_RELAY={}",
            if ALWAYS_USE_RELAY.load(Ordering::SeqCst) {
                "Y"
            } else {
                "N"
            }
        );

        let must_login = get_arg("must-login");
        log::debug!("must_login={}", must_login);
        if must_login.to_uppercase() == "Y"
            || (must_login == ""
                && std::env::var("MUST_LOGIN")
                    .unwrap_or_default()
                    .to_uppercase()
                    == "Y")
        {
            MUST_LOGIN.store(true, Ordering::SeqCst);
        }

        if MUST_LOGIN.load(Ordering::SeqCst) && jwt::SECRET.is_empty() {
            bail!("RUSTDESK_API_JWT_KEY must be configured when MUST_LOGIN=Y");
        }
        if device_deployment::enabled() && !device_deployment::configured() {
            bail!("RUSTDESK_API_INTERNAL_KEY must be configured when REQUIRE_DEVICE_DEPLOYMENT=Y");
        }

        log::info!(
            "MUST_LOGIN={}",
            if MUST_LOGIN.load(Ordering::SeqCst) {
                "Y"
            } else {
                "N"
            }
        );
        if test_addr.to_lowercase() != "no" {
            let test_addr = if test_addr.is_empty() {
                listener.local_addr()?
            } else {
                test_addr.parse()?
            };
            tokio::spawn(async move {
                if let Err(err) = test_hbbs(test_addr).await {
                    if test_addr.is_ipv6() && test_addr.ip().is_unspecified() {
                        let mut test_addr = test_addr;
                        test_addr.set_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                        if let Err(err) = test_hbbs(test_addr).await {
                            log::error!("Failed to run hbbs test with {test_addr}: {err}");
                            std::process::exit(1);
                        }
                    } else {
                        log::error!("Failed to run hbbs test with {test_addr}: {err}");
                        std::process::exit(1);
                    }
                }
            });
        };
        let main_task = async move {
            loop {
                log::info!("Start");
                match rs
                    .io_loop(
                        &mut rx,
                        &mut listener,
                        &mut listener2,
                        &mut listener3,
                        &mut listener_console,
                        &mut socket,
                        &key,
                    )
                    .await
                {
                    LoopFailure::UdpSocket => {
                        drop(socket);
                        socket = create_udp_listener(bind_addr, port, rmem).await?;
                    }
                    LoopFailure::Listener => {
                        drop(listener);
                        listener = create_tcp_listener(bind_addr, port).await?;
                    }
                    LoopFailure::Listener2 => {
                        drop(listener2);
                        listener2 = create_tcp_listener(bind_addr, nat_port).await?;
                    }
                    LoopFailure::ConsoleListener => {
                        drop(listener_console.take());
                        listener_console = listen_console(bind_addr, nat_port as _).await?;
                    }
                    LoopFailure::Listener3 => {
                        drop(listener3);
                        listener3 = create_tcp_listener(bind_addr, ws_port).await?;
                    }
                }
            }
        };
        let listen_signal = listen_signal();
        tokio::select!(
            res = main_task => res,
            res = listen_signal => res,
        )
    }

    async fn io_loop(
        &mut self,
        rx: &mut Receiver,
        listener: &mut TcpListener,
        listener2: &mut TcpListener,
        listener3: &mut TcpListener,
        listener_console: &mut Option<TcpListener>,
        socket: &mut FramedSocket,
        key: &str,
    ) -> LoopFailure {
        let mut timer_check_relay = interval(Duration::from_millis(CHECK_RELAY_TIMEOUT));
        let mut timer_cleanup = interval(Duration::from_secs(IP_CHANGE_DUR_X2));
        let mut timer_relay_settings =
            interval(Duration::from_secs(relay_policy::refresh_seconds()));
        loop {
            tokio::select! {
                _ = timer_cleanup.tick() => {
                    // Expire inactive counters even when nobody opens the console.
                    if let Ok(mut ips) = IP_BLOCKER.try_lock() {
                        ips.retain(|_, (requests, devices)| {
                            requests.1.elapsed().as_secs() < IP_BLOCK_DUR
                                || devices.1.elapsed().as_secs() < DAY_SECONDS
                        });
                    }
                    if let Ok(mut changes) = IP_CHANGES.try_lock() {
                        changes.retain(|_, (seen, _)| seen.elapsed().as_secs() < IP_CHANGE_DUR_X2);
                    }
                }
                _ = timer_check_relay.tick() => {
                    if let Some(rs) = self.relays.begin_check() {
                        let tx = self.tx.clone();
                        tokio::spawn(async move {
                            check_relay_servers(rs, tx).await;
                        });
                    }
                }
                _ = timer_relay_settings.tick(), if relay_policy::managed() => {
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        match relay_policy::fetch().await {
                            Ok(Some(settings)) => {
                                let _ = tx.send(Data::ManagedRelays(settings));
                            }
                            Ok(None) => {}
                            Err(err) => {
                                log::warn!("Unable to update relay preferences: {}", err);
                            }
                        }
                    });
                }
                Some(data) = rx.recv() => {
                    match data {
                        Data::Msg(msg, addr) => { allow_err!(socket.send(msg.as_ref(), addr).await); }
                        Data::RelayServers0(rs) => { self.parse_relay_servers(&rs); }
                        Data::ManualRelayServers(rs) => { self.relays.configure(rs); }
                        Data::RelayServers(source, rs) => self.relays.finish_check(&source, rs),
                        Data::CountryData(database) => {
                            self.geoip_country = Arc::new(database);
                        }
                        Data::ManagedRelays(settings) => {
                            if settings.nodes.is_empty() {
                                self.relay_policy = Arc::new(relay_policy::RelayPolicy::default());
                                let defaults = self.default_relay_servers.clone();
                                self.parse_relay_servers(&defaults);
                            } else {
                                let addresses = settings.nodes.iter()
                                    .map(|node| node.address.as_str())
                                    .collect::<Vec<_>>()
                                    .join(",");
                                self.relay_policy = Arc::new(settings);
                                self.parse_relay_servers(&addresses);
                            }
                        }
                    }
                }
                res = socket.next() => {
                    match res {
                        Some(Ok((bytes, addr))) => {
                            if let Err(err) = self.handle_udp(&bytes, addr.into(), socket, key).await {
                                log::error!("udp failure: {}", err);
                                return LoopFailure::UdpSocket;
                            }
                        }
                        Some(Err(err)) => {
                            log::error!("udp failure: {}", err);
                            return LoopFailure::UdpSocket;
                        }
                        None => {
                            // unreachable!() ?
                        }
                    }
                }
                res = listener2.accept() => {
                    match res {
                        Ok((stream, addr))  => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener2(stream, addr).await;
                        }
                        Err(err) => {
                           log::error!("listener2.accept failed: {}", err);
                           return LoopFailure::Listener2;
                        }
                    }
                }
                res = accept_or_pending(listener_console.as_ref()) => {
                    match res {
                        Ok((stream, addr))  => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener2(stream, addr).await;
                        }
                        Err(err) => {
                           log::error!("console listener.accept failed: {}", err);
                           return LoopFailure::ConsoleListener;
                        }
                    }
                }
                res = listener3.accept() => {
                    match res {
                        Ok((stream, addr))  => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener(stream, addr, key, true).await;
                        }
                        Err(err) => {
                           log::error!("listener3.accept failed: {}", err);
                           return LoopFailure::Listener3;
                        }
                    }
                }
                res = listener.accept() => {
                    match res {
                        Ok((stream, addr)) => {
                            stream.set_nodelay(true).ok();
                            self.handle_listener(stream, addr, key, false).await;
                        }
                       Err(err) => {
                           log::error!("listener.accept failed: {}", err);
                           return LoopFailure::Listener;
                       }
                    }
                }
            }
        }
    }

    #[inline]
    async fn handle_udp(
        &mut self,
        bytes: &BytesMut,
        addr: SocketAddr,
        socket: &mut FramedSocket,
        key: &str,
    ) -> ResultType<()> {
        if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(bytes) {
            match msg_in.union {
                Some(rendezvous_message::Union::RegisterPeer(rp)) => {
                    // B registered
                    if !rp.id.is_empty() && rp.id.len() <= MAX_PEER_ID_LEN {
                        log::trace!("New peer registered: {:?} {:?}", &rp.id, &addr);
                        let request_pk = self.update_addr(rp.id, addr).await;
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_register_peer_response(RegisterPeerResponse {
                            request_pk,
                            ..Default::default()
                        });
                        socket.send(&msg_out, addr).await?;
                        if self.inner.serial > rp.serial {
                            let mut msg_out = RendezvousMessage::new();
                            msg_out.set_configure_update(ConfigUpdate {
                                serial: self.inner.serial,
                                rendezvous_servers: (*self.rendezvous_servers).clone(),
                                ..Default::default()
                            });
                            socket.send(&msg_out, addr).await?;
                        }
                    }
                }
                Some(rendezvous_message::Union::RegisterPk(rk)) => {
                    let scheduled = self.udp_registrations.lock().await.schedule((rk, addr));
                    match scheduled {
                        Ok(Some(job)) => {
                            let mut worker = self.clone();
                            tokio::spawn(async move { worker.run_udp_registrations(job).await });
                        }
                        Ok(None) => {} // already queued behind the same device
                        Err(err) => send_rk_res(socket, addr, err).await?,
                    }
                }
                Some(rendezvous_message::Union::PunchHoleRequest(ph)) => {
                    // UDP PunchHoleRequest is intentionally unsupported.
                    // The supported client path sends PunchHoleRequest over TCP/WS.
                }
                Some(rendezvous_message::Union::PunchHoleSent(phs)) => {
                    // UDP PunchHoleSent is intentionally unsupported to avoid UDP reflection/amplification
                }
                Some(rendezvous_message::Union::LocalAddr(la)) => {
                    // UDP LocalAddr is intentionally unsupported to avoid UDP reflection/amplification
                }
                Some(rendezvous_message::Union::ConfigureUpdate(mut cu)) => {
                    if try_into_v4(addr).ip().is_loopback() && cu.serial > self.inner.serial {
                        let mut inner: Inner = (*self.inner).clone();
                        inner.serial = cu.serial;
                        self.inner = Arc::new(inner);
                        self.rendezvous_servers = Arc::new(
                            cu.rendezvous_servers
                                .drain(..)
                                .filter(|x| {
                                    !x.is_empty()
                                        && test_if_valid_server(x, "rendezvous-server").is_ok()
                                })
                                .collect(),
                        );
                        log::info!(
                            "configure updated: serial={} rendezvous-servers={:?}",
                            self.inner.serial,
                            self.rendezvous_servers
                        );
                    }
                }
                Some(rendezvous_message::Union::SoftwareUpdate(su)) => {
                    if !self.inner.version.is_empty() && su.url != self.inner.version {
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_software_update(SoftwareUpdate {
                            url: self.inner.software_url.clone(),
                            ..Default::default()
                        });
                        socket.send(&msg_out, addr).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    #[inline]
    async fn handle_tcp(
        &mut self,
        bytes: &[u8],
        sink: &mut Option<Sink>,
        addr: SocketAddr,
        key: &str,
        ws_session: Option<&mut WsSession>,
        caller: &mut Caller,
    ) -> bool {
        let ws = ws_session.is_some();
        if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(bytes) {
            // log::debug!("Received TCP message from {}: {:?}", addr, msg_in);
            match msg_in.union {
                Some(rendezvous_message::Union::RegisterPeer(rp)) => {
                    // B registered
                    if !rp.id.is_empty() {
                        log::trace!("New peer registered: {:?} {:?}", &rp.id, &addr);
                        let request_pk = self.update_addr(rp.id, addr).await;
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_register_peer_response(RegisterPeerResponse {
                            request_pk,
                            ..Default::default()
                        });
                        Self::send_to_sink(sink, msg_out).await;
                        if self.inner.serial > rp.serial {
                            let mut msg_out = RendezvousMessage::new();
                            msg_out.set_configure_update(ConfigUpdate {
                                serial: self.inner.serial,
                                rendezvous_servers: (*self.rendezvous_servers).clone(),
                                ..Default::default()
                            });
                            Self::send_to_sink(sink, msg_out).await;
                        }
                    }
                }
                Some(rendezvous_message::Union::PunchHoleRequest(ph)) => {
                    if !self.replies.lock().await.register(try_into_v4(addr), caller, sink) {
                        return false;
                    }
                    allow_err!(self.handle_tcp_punch_hole_request(addr, ph, key, ws, caller).await);
                    return true;
                }
                Some(rendezvous_message::Union::RequestRelay(rf)) => {
                    if !connection_access::permitted(&rf.id, &rf.token).await {
                        log::warn!("Reject relay connection to {} from {}",rf.id,addr);
                        return false;
                    }
                    if MUST_LOGIN.load(Ordering::SeqCst) &&
                        (rf.token.is_empty() || jwt::verify_token(&rf.token).is_err()) {
                        log::warn!("Reject unauthenticated relay request from {}", addr);
                        return false;
                    }
                    if let Err(err) = validate_relay_uuid(&rf.uuid) {
                        log::warn!(
                            "Drop RequestRelay from {addr}: {err} (length {})",
                            rf.uuid.len()
                        );
                        return false;
                    }
                    if let Some(peer) = self.pm.get_in_memory(&rf.id).await {
                        let mut rf = relay_request_for_peer(rf, addr);
                        rf.control_permissions = match control_roles::for_device(&rf.id).await {
                            Ok(Some(bits)) => MessageField::some(ControlPermissions {
                                permissions: bits,
                                ..Default::default()
                            }),
                            Ok(None) => MessageField::none(),
                            Err(_) => return false,
                        };
                        if !self.replies.lock().await.register(try_into_v4(addr), caller, sink) {
                            return false;
                        }
                        let id = rf.id.clone();
                        let mut msg_out = RendezvousMessage::new();
                        msg_out.set_request_relay(rf);
                        let peer_addr = {
                            let current = peer.read().await;
                            if !peer_online(&current) {
                                return false;
                            }
                            current.socket_addr
                        };
                        if let Err(err) = self.forward_to_peer(&id, peer_addr, msg_out).await {
                            log::debug!("Relay request forwarding failed: {err}");
                            return false;
                        }
                    }
                    return true;
                }
                Some(rendezvous_message::Union::RelayResponse(mut rr)) => {
                    if let Err(err) = validate_relay_response(&rr.uuid, &rr.relay_server) {
                        log::warn!(
                            "Drop RelayResponse from {addr}: {err} (length {})",
                            rr.uuid.len()
                        );
                        return false;
                    }
                    let addr_b = AddrMangle::decode(&rr.socket_addr);
                    rr.socket_addr = Default::default();
                    let id = rr.id();
                    if !id.is_empty() {
                        let pk = self.get_pk(&rr.version, id.to_owned()).await;
                        rr.set_pk(pk);
                    }
                    let mut msg_out = RendezvousMessage::new();
                    if !rr.relay_server.is_empty() {
                        if self.is_lan(addr_b) {
                            // https://github.com/rustdesk/rustdesk-server/issues/24
                            rr.relay_server = self.inner.local_ip.clone();
                        } else if rr.relay_server == self.inner.local_ip {
                            rr.relay_server = self.get_relay_server(addr.ip(), addr_b.ip());
                        }
                    }
                    msg_out.set_relay_response(rr);
                    let writer = self.replies.lock().await.take(try_into_v4(addr_b));
                    if let Some(writer) = writer {
                        allow_err!(write_reply(writer, &msg_out).await);
                    }
                }
                Some(rendezvous_message::Union::PunchHoleSent(phs)) => {
                    allow_err!(self.handle_hole_sent(phs, addr, None).await);
                }
                Some(rendezvous_message::Union::LocalAddr(la)) => {
                    allow_err!(self.handle_local_addr(la, addr, None).await);
                }
                Some(rendezvous_message::Union::TestNatRequest(tar)) => {
                    let mut msg_out = RendezvousMessage::new();
                    let mut res = TestNatResponse {
                        port: addr.port() as _,
                        ..Default::default()
                    };
                    if self.inner.serial > tar.serial {
                        let mut cu = ConfigUpdate::new();
                        cu.serial = self.inner.serial;
                        cu.rendezvous_servers = (*self.rendezvous_servers).clone();
                        res.cu = MessageField::from_option(Some(cu));
                    }
                    msg_out.set_test_nat_response(res);
                    Self::send_to_sink(sink, msg_out).await;
                }
                Some(rendezvous_message::Union::RegisterPk(rk)) => {
                    let id = rk.id.clone();
                    let existing = ws_session.as_ref().and_then(|s| s.target.clone());
                    if ws && existing.is_none() && sink.is_none() {
                        return false;
                    }
                    // A repeat registration must be validated again. A different
                    // device must establish its own registration connection.
                    let response = if existing.as_ref().is_some_and(|target| target.id != id) {
                        Err(UUID_MISMATCH)
                    } else {
                        let transport = match ws_session.as_ref() {
                            Some(session) => Registration::WebSocket(Arc::downgrade(&session.lifetime)),
                            None => Registration::Tcp,
                        };
                        self.handle_register_pk(rk, addr, transport).await
                    };
                    let approved = matches!(response, Ok(register_pk_response::Result::OK));
                    let mut msg_out = RendezvousMessage::new();
                    msg_out.set_register_pk_response(RegisterPkResponse {
                        result: response.unwrap_or_else(|err| err).into(),
                        ..Default::default()
                    });
                    if let Some(target) = existing {
                        return target.send(&msg_out).await.is_ok() && approved;
                    }
                    if !approved || !ws {
                        Self::send_to_sink(sink, msg_out).await;
                        return approved;
                    }
                    let (Some(session), Some(sink)) = (ws_session, sink.take()) else {
                        return false;
                    };
                    let target = Arc::new(WsTarget { id, sink: Mutex::new(sink) });
                    // Publish before acknowledging registration while keeping
                    // the ACK ahead of any concurrent forwarding to this peer.
                    let mut writer = target.sink.lock().await;
                    self.ws_map.lock().await.insert(try_into_v4(addr), Arc::downgrade(&target));
                    session.target = Some(target.clone());
                    return matches!(timeout(3000, writer.send(&msg_out)).await, Ok(Ok(())));
                }
                Some(rendezvous_message::Union::KeyExchange(ex)) => {
                    log::trace!("KeyExchange {:?} <- bytes: {:?}", addr, hex::encode(&bytes));
                    if ex.keys.len() != 2 {
                        log::error!("Handshake failed: invalid phase 2 key exchange message");
                        return false;
                    }
                    log::trace!("KeyExchange their_pk: {:?}", hex::encode(&ex.keys[0]));
                    log::trace!("KeyExchange box: {:?}", hex::encode(&ex.keys[1]));
                    let their_pk: [u8; 32] = match ex.keys[0].to_vec().try_into() {
                        Ok(pk) => pk,
                        Err(_) => return false,
                    };
                    let cryptobox: [u8; 48] = match ex.keys[1].to_vec().try_into() {
                        Ok(value) => value,
                        Err(_) => return false,
                    };
                    let symetric_key = match get_symetric_key_from_msg(
                        self.inner.secure_tcp_sk_b.0,
                        their_pk,
                        &cryptobox,
                    ) {
                        Some(key) => key,
                        None => return false,
                    };
                    let key = secretbox::Key::from_slice(&symetric_key);
                    match key {
                        Some(key) => {
                            if let Some(sink) = sink.as_mut() {
                                match sink {
                                    Sink::Wss(s) => s.encrypt = Some(Encrypt::new(key)),
                                    Sink::Tss(s) => caller.set_tcp_key(s, key),
                                }
                            }
                            log::debug!("KeyExchange symetric key set");
                            return true;
                        }
                        None => {
                            log::error!("KeyExchange symetric key NOT set");
                            return false;
                        }
                    }
                }
                Some(rendezvous_message::Union::IceCandidate(ice)) => {
                    // Keep both candidate streams open for the duration of a WebRTC attempt.
                    // Candidates are routed only within an existing, validated punch request.
                    self.forward_webrtc_ice(addr, ice, sink, caller).await;
                    return true;
                }
                Some(rendezvous_message::Union::OnlineRequest(or)) => {
                    let mut states = self.peers_online_state(or.peers).await;
                    let mut msg_out = RendezvousMessage::new();
                    msg_out.set_online_response(OnlineResponse {
                        states: states.into(),
                        ..Default::default()
                    });
                    Self::send_to_sink(sink, msg_out).await;
                }
                _ => {}
            }
        }
        false
    }

    async fn peers_online_state(&mut self, peers: Vec<String>) -> BytesMut {
        let mut states = BytesMut::zeroed((peers.len() + 7) / 8);
        for (i, peer_id) in peers.iter().enumerate() {
            if let Some(peer) = self.pm.get_in_memory(peer_id).await {
                let current = peer.read().await;
                // bytes index from left to right
                let states_idx = i / 8;
                let bit_idx = 7 - i % 8;
                if peer_online(&current) {
                    states[states_idx] |= 0x01 << bit_idx;
                }
            }
        }
        states
    }

    async fn run_udp_registrations(&mut self, first: UdpRegistration) {
        let id = first.0.id.clone();
        let mut next = Some(first);
        while let Some((rk, addr)) = next {
            let result = self.handle_register_pk(rk, addr, Registration::Udp).await.unwrap_or_else(|err| err);
            let mut msg = RendezvousMessage::new();
            msg.set_register_pk_response(RegisterPkResponse {
                result: result.into(),
                ..Default::default()
            });
            let _ = self.tx.send(Data::Msg(Box::new(msg), addr));
            next = self.udp_registrations.lock().await.finished(&id);
        }
    }

    async fn handle_register_pk(
        &mut self,
        rk: RegisterPk,
        addr: SocketAddr,
        transport: Registration,
    ) -> Result<register_pk_response::Result, register_pk_response::Result> {
        if rk.uuid.is_empty() || rk.pk.is_empty() {
            return Err(INVALID_ID_FORMAT);
        }
        let id = rk.id;
        let ip = addr.ip().to_string();
        if id.len() < 6 || id.len() > MAX_PEER_ID_LEN {
            return Err(UUID_MISMATCH);
            //return Err(send_rk_res(socket, addr, UUID_MISMATCH).await);
        } else if !self.check_ip_blocker(&ip, &id).await {
            return Err(TOO_FREQUENT);
            //return Err(send_rk_res(socket, addr, TOO_FREQUENT).await);
        }
        if device_deployment::enabled() {
            match device_deployment::authorize(&id, &rk.uuid, &rk.pk).await {
                device_deployment::Decision::Allowed => {}
                device_deployment::Decision::NotDeployed => {
                    return Err(register_pk_response::Result::NOT_DEPLOYED);
                }
                device_deployment::Decision::IdTaken => {
                    return Err(register_pk_response::Result::ID_EXISTS);
                }
                device_deployment::Decision::ServiceError => {
                    log::warn!("Device authorization service unavailable for {}", id);
                    return Err(register_pk_response::Result::SERVER_ERROR);
                }
            }
        }
        let mut peer = match self.pm.registration(&id).await {
            Ok(peer) => peer,
            Err(err) => {
                log::error!("db.get_peer failed: {}", err);
                return Err(register_pk_response::Result::SERVER_ERROR);
            }
        };
        let ip_changed = !peer.uuid.is_empty() && peer.info.ip != ip;
        if !peer.uuid.is_empty() && (peer.uuid != rk.uuid || (ip_changed && peer.pk != rk.pk)) {
            log::warn!("Peer {} identity mismatch", id);
            return Err(UUID_MISMATCH);
        }
        if !record_registration(&mut peer.reg_pk, Instant::now(), 6, 3) {
            return Err(TOO_FREQUENT);
        }
        let changed = peer.uuid.is_empty() || peer.pk != rk.pk || ip_changed;
        if changed {
            let result = self.pm.update_pk(&id, &mut peer, rk.uuid, rk.pk, ip.clone()).await;
            if result != register_pk_response::Result::OK {
                return Err(result);
            }
        }
        if changed || !matches!(transport, Registration::Tcp) || device_deployment::enabled() {
            // UDP and registered WebSocket clients may reconnect on a different
            // port (or after a restart) without changing their persisted identity.
            peer.socket_addr = addr;
            peer.last_reg_time = Instant::now();
            // A replaced WebSocket cannot mark its successor offline. Only the
            // latest route's reader owns this lifetime, never a pending write.
            peer.ws_lifetime = match transport {
                Registration::WebSocket(owner) => Some(owner),
                _ => None,
            };
        }
        drop(peer);
        if ip_changed {
            let mut lock = IP_CHANGES.lock().await;
            if let Some((tm, ips)) = lock.get_mut(&id) {
                if tm.elapsed().as_secs() > IP_CHANGE_DUR {
                    *tm = Instant::now();
                    ips.clear();
                    ips.insert(ip.clone(), 1);
                } else if let Some(v) = ips.get_mut(&ip) {
                    *v += 1;
                } else {
                    ips.insert(ip.clone(), 1);
                }
            } else {
                lock.insert(
                    id.clone(),
                    (Instant::now(), HashMap::from([(ip.clone(), 1)])),
                );
            }
        }
        Ok(register_pk_response::Result::OK)
    }

    #[inline]
    async fn update_addr(&mut self, id: String, socket_addr: SocketAddr) -> bool {
        if device_deployment::enabled() {
            // Always require a new authenticated key registration in managed mode.
            return true;
        }
        let (request_pk, ip_change) = if let Some(old) = self.pm.get_in_memory(&id).await {
            // A writer may still be persisting a registration for this ID.
            // Do not hold up unrelated heartbeats or accepts while it does.
            let Ok(mut old) = old.try_write() else { return true };
            let ip = socket_addr.ip();
            let ip_change = if old.socket_addr.port() != 0 {
                ip != old.socket_addr.ip()
            } else {
                ip.to_string() != old.info.ip
            } && !ip.is_loopback();
            let request_pk = old.pk.is_empty() || ip_change;
            if !request_pk {
                old.socket_addr = socket_addr;
                old.last_reg_time = Instant::now();
                old.ws_lifetime = None;
            }
            let ip_change = if ip_change && old.reg_pk.len() <= 2 {
                Some(if old.socket_addr.port() == 0 {
                    old.info.ip.clone()
                } else {
                    old.socket_addr.to_string()
                })
            } else {
                None
            };
            (request_pk, ip_change)
        } else {
            (true, None)
        };
        if let Some(old) = ip_change {
            log::info!("IP change of {} from {} to {}", id, old, socket_addr);
        }
        request_pk
        // let mut msg_out = RendezvousMessage::new();
        // msg_out.set_register_peer_response(RegisterPeerResponse {
        //     request_pk,
        //     ..Default::default()
        // });
        // socket.send(&msg_out, socket_addr).await
    }

    #[inline]
    async fn handle_hole_sent<'a>(
        &mut self,
        phs: PunchHoleSent,
        addr: SocketAddr,
        socket: Option<&'a mut FramedSocket>,
    ) -> ResultType<()> {
        // punch hole sent from B, tell A that B is ready to be connected
        let addr_a = AddrMangle::decode(&phs.socket_addr);
        log::debug!(
            "{} punch hole response to {:?} from {:?}",
            if socket.is_none() { "TCP" } else { "UDP" },
            &addr_a,
            &addr
        );
        let mut msg_out = RendezvousMessage::new();
        let mut p = PunchHoleResponse {
            socket_addr: AddrMangle::encode(addr).into(),
            pk: self.get_pk(&phs.version, phs.id).await,
            relay_server: phs.relay_server.clone(),
            webrtc_sdp_answer: if phs.webrtc_sdp_answer.len() <= WEBRTC_ICE_MAX_OFFER {
                phs.webrtc_sdp_answer
            } else {
                String::new()
            },
            ..Default::default()
        };
        if let Ok(t) = phs.nat_type.enum_value() {
            p.set_nat_type(t);
        }
        msg_out.set_punch_hole_response(p);
        if let Some(socket) = socket {
            socket.send(&msg_out, addr_a).await?;
        } else {
            self.send_to_tcp(msg_out, addr_a).await;
        }
        Ok(())
    }

    #[inline]
    async fn handle_local_addr<'a>(
        &mut self,
        la: LocalAddr,
        addr: SocketAddr,
        socket: Option<&'a mut FramedSocket>,
    ) -> ResultType<()> {
        // relay local addrs of B to A
        let addr_a = AddrMangle::decode(&la.socket_addr);
        log::debug!(
            "{} local addrs response to {:?} from {:?}",
            if socket.is_none() { "TCP" } else { "UDP" },
            &addr_a,
            &addr
        );
        let mut msg_out = RendezvousMessage::new();
        let mut p = PunchHoleResponse {
            socket_addr: la.local_addr.clone(),
            pk: self.get_pk(&la.version, la.id).await,
            relay_server: la.relay_server,
            ..Default::default()
        };
        p.set_is_local(true);
        msg_out.set_punch_hole_response(p);
        if let Some(socket) = socket {
            socket.send(&msg_out, addr_a).await?;
        } else {
            self.send_to_tcp(msg_out, addr_a).await;
        }
        Ok(())
    }

    #[inline]
    async fn handle_punch_hole_request(
        &mut self,
        addr: SocketAddr,
        ph: PunchHoleRequest,
        key: &str,
        ws: bool,
    ) -> ResultType<(RendezvousMessage, Option<SocketAddr>)> {
        let mut ph = ph;
        if !key.is_empty() && ph.licence_key != key {
            log::warn!("Authentication failed from {} for peer {} - invalid key", addr, ph.id);
            let mut msg_out = RendezvousMessage::new();
            msg_out.set_punch_hole_response(PunchHoleResponse {
                failure: punch_hole_response::Failure::LICENSE_MISMATCH.into(),
                ..Default::default()
            });
            return Ok((msg_out, None));
        }
        if !connection_access::permitted(&ph.id, &ph.token).await {
            log::warn!("Reject connection access request to {} from {}", ph.id, addr);
            let mut msg_out=RendezvousMessage::new();
            msg_out.set_punch_hole_response(PunchHoleResponse{
                other_failure:"Connection is not permitted for this account.".to_owned(),
                ..Default::default()
            });
            return Ok((msg_out,None));
        }
        // Authenticate connection attempts when login is required.
        if MUST_LOGIN.load(Ordering::SeqCst) {
            if ph.token.is_empty() {
                let mut msg_out = RendezvousMessage::new();
                msg_out.set_punch_hole_response(PunchHoleResponse {
                    other_failure: String::from("Connection failed, please login!"),
                    ..Default::default()
                });
                return Ok((msg_out, None));
            } else {
                let token = ph.token;
                let token = jwt::verify_token(token.as_str());
                if token.is_err() {
                    let mut msg_out = RendezvousMessage::new();
                    msg_out.set_punch_hole_response(PunchHoleResponse {
                        //提示重新登录
                        other_failure: String::from("Token error, please log out and log back in!"),
                        ..Default::default()
                    });
                    return Ok((msg_out, None));
                }
            }
        }
        let id = ph.id;
        // punch hole request from A, relay to B,
        // check if in same intranet first,
        // fetch local addrs if in same intranet.
        // because punch hole won't work if in the same intranet,
        // all routers will drop such self-connections.
        if let Some(peer) = self.pm.get(&id).await {
            let (online, peer_addr) = {
                let r = peer.read().await;
                (peer_online(&r), r.socket_addr)
            };
            if !online {
                let mut msg_out = RendezvousMessage::new();
                msg_out.set_punch_hole_response(PunchHoleResponse {
                    failure: punch_hole_response::Failure::OFFLINE.into(),
                    ..Default::default()
                });
                return Ok((msg_out, None));
            }

            // record punch hole request (from addr -> peer id/peer_addr)
            record_punch_req(
                try_into_v4(addr).ip().to_string(),
                try_into_v4(peer_addr).ip().to_string(),
                id.clone(),
            )
            .await;

            let control_permissions = match control_roles::for_device(&id).await {
                Ok(Some(bits)) => MessageField::some(ControlPermissions {
                    permissions: bits,
                    ..Default::default()
                }),
                Ok(None) => MessageField::none(),
                Err(_) => {
                    let mut reply = RendezvousMessage::new();
                    reply.set_punch_hole_response(PunchHoleResponse {
                        other_failure: "Control permissions are temporarily unavailable.".to_owned(),
                        ..Default::default()
                    });
                    return Ok((reply, None));
                }
            };
            let mut msg_out = RendezvousMessage::new();
            let peer_is_lan = self.is_lan(peer_addr);
            let is_lan = self.is_lan(addr);
            let mut relay_server = self.get_relay_server(addr.ip(), peer_addr.ip());
            let force_relay = ph.force_relay || ALWAYS_USE_RELAY.load(Ordering::SeqCst);
            if force_relay || (peer_is_lan ^ is_lan) {
                if peer_is_lan {
                    // https://github.com/rustdesk/rustdesk-server/issues/24
                    relay_server = self.inner.local_ip.clone()
                }
                ph.nat_type = NatType::SYMMETRIC.into(); // will force relay
            }
            let same_intranet: bool = !ws && !force_relay
                && (peer_is_lan && is_lan || {
                    match (peer_addr, addr) {
                        (SocketAddr::V4(a), SocketAddr::V4(b)) => a.ip() == b.ip(),
                        (SocketAddr::V6(a), SocketAddr::V6(b)) => a.ip() == b.ip(),
                        _ => false,
                    }
                });
            let socket_addr = AddrMangle::encode(addr).into();
            if same_intranet {
                log::debug!(
                    "Fetch local addr {:?} {:?} request from {:?}",
                    id,
                    peer_addr,
                    addr
                );
                msg_out.set_fetch_local_addr(FetchLocalAddr {
                    socket_addr,
                    relay_server,
                    control_permissions,
                    ..Default::default()
                });
            } else {
                log::debug!(
                    "Punch hole {:?} {:?} request from {:?}",
                    id,
                    peer_addr,
                    addr
                );
                msg_out.set_punch_hole(PunchHole {
                    socket_addr,
                    nat_type: ph.nat_type,
                    force_relay,
                    relay_server,
                    control_permissions,
                    webrtc_sdp_offer: if ph.webrtc_sdp_offer.len() <= WEBRTC_ICE_MAX_OFFER {
                        ph.webrtc_sdp_offer
                    } else {
                        String::new()
                    },
                    ..Default::default()
                });
            }
            //
            Ok((msg_out, Some(peer_addr)))
        } else {
            let mut msg_out = RendezvousMessage::new();
            msg_out.set_punch_hole_response(PunchHoleResponse {
                failure: punch_hole_response::Failure::ID_NOT_EXIST.into(),
                ..Default::default()
            });
            Ok((msg_out, None))
        }
    }

    #[inline]
    async fn handle_online_request(
        &mut self,
        stream: &mut FramedStream,
        peers: Vec<String>,
    ) -> ResultType<()> {
        let mut states = self.peers_online_state(peers).await;

        let mut msg_out = RendezvousMessage::new();
        msg_out.set_online_response(OnlineResponse {
            states: states.into(),
            ..Default::default()
        });
        stream.send(&msg_out).await?;

        Ok(())
    }

    async fn forward_to_peer(
        &self,
        id: &str,
        addr: SocketAddr,
        message: RendezvousMessage,
    ) -> ResultType<()> {
        let target = self.ws_map.lock().await
            .get(&try_into_v4(addr))
            .and_then(Weak::upgrade)
            .filter(|target| target.id == id);
        if let Some(target) = target {
            // A slow peer must not hold the global registration lock.
            target.send(&message).await?;
        } else {
            self.tx.send(Data::Msg(message.into(), addr))?;
        }
        Ok(())
    }

    async fn forward_webrtc_ice(
        &mut self,
        from: SocketAddr,
        ice: IceCandidate,
        current_sink: &Option<Sink>,
        caller: &Caller,
    ) {
        let from = try_into_v4(from);
        let from_caller = ice.socket_addr.is_empty();
        let requester = if from_caller {
            from
        } else {
            if ice.socket_addr.len() > 64 { return; }
            try_into_v4(AddrMangle::decode(&ice.socket_addr))
        };
        let mut replies = self.replies.lock().await;
        if from_caller && !replies.owns(requester, caller) {
            return;
        }
        let Some(route) = replies.ice.get_mut(&requester) else { return };
        if !from_caller {
            let secured = matches!(
                current_sink,
                Some(Sink::Tss(SafeTcpStreamSink { encrypt: Some(_), .. }))
                    | Some(Sink::Wss(SafeWsSink { encrypt: Some(_), .. }))
            );
            if !secured || from.ip() != route.target_addr.ip() { return; }
        } else if ice.id != route.target_id {
            return;
        }
        if !route.accept(&ice) { return; }
        let recipient = route.target_addr;
        let target_id = route.target_id.clone();
        let writer = replies.writers.get(&requester).cloned();
        drop(replies);

        let mut message = RendezvousMessage::new();
        message.set_ice_candidate(ice);
        if from_caller {
            allow_err!(self.forward_to_peer(&target_id, recipient, message).await);
        } else if let Some(writer) = writer {
            allow_err!(write_reply(writer, &message).await);
        }
    }

    #[inline]
    async fn send_to_tcp(&mut self, msg: RendezvousMessage, addr: SocketAddr) {
        let addr = try_into_v4(addr);
        let writer = {
            let mut replies = self.replies.lock().await;
            if replies.ice.get(&addr).is_some_and(|route| route.created.elapsed() < WEBRTC_ICE_ROUTE_LIFETIME) {
                replies.writers.get(&addr).cloned()
            } else {
                replies.take(addr)
            }
        };
        if let Some(writer) = writer {
            allow_err!(write_reply(writer, &msg).await);
        }
    }

    #[inline]
    async fn send_to_sink(sink: &mut Option<Sink>, msg: RendezvousMessage) {
        if let Some(sink) = sink.as_mut() {
            allow_err!(sink.send(&msg).await);
        }
    }

    #[inline]
    async fn handle_tcp_punch_hole_request(
        &mut self,
        addr: SocketAddr,
        ph: PunchHoleRequest,
        key: &str,
        ws: bool,
        caller: &Caller,
    ) -> ResultType<()> {
        let is_webrtc = !ph.webrtc_sdp_offer.is_empty()
            && ph.webrtc_sdp_offer.len() <= WEBRTC_ICE_MAX_OFFER;
        let peer_id = ph.id.clone();
        let (msg, to_addr) = self.handle_punch_hole_request(addr, ph, key, ws).await?;
        let normalized = try_into_v4(addr);
        let mut replies = self.replies.lock().await;
        if !replies.owns(normalized, caller) {
            return Ok(());
        }
        if let Some(peer_addr) = to_addr {
            replies.ice.remove(&normalized);
            if is_webrtc {
                replies.ice.retain(|_, route| route.created.elapsed() < WEBRTC_ICE_ROUTE_LIFETIME);
                if replies.ice.len() < WEBRTC_ICE_MAX_ROUTES {
                    replies.ice.insert(normalized, WebRtcIceRoute::new(peer_id.clone(), peer_addr));
                }
            }
            drop(replies);
            self.forward_to_peer(&peer_id, peer_addr, msg).await?;
        } else {
            let writer = replies.take(normalized);
            drop(replies);
            if let Some(writer) = writer {
                write_reply(writer, &msg).await?;
            }
        }
        Ok(())
    }

    #[inline]
    async fn handle_udp_punch_hole_request(
        &mut self,
        addr: SocketAddr,
        ph: PunchHoleRequest,
        key: &str,
    ) -> ResultType<()> {
        let (msg, to_addr) = self.handle_punch_hole_request(addr, ph, key, false).await?;
        self.tx.send(Data::Msg(
            msg.into(),
            match to_addr {
                Some(addr) => addr,
                None => addr,
            },
        ))?;
        Ok(())
    }

    async fn check_ip_blocker(&self, ip: &str, id: &str) -> bool {
        let mut lock = IP_BLOCKER.lock().await;
        let now = Instant::now();
        let (requests, devices) = lock.entry(ip.to_owned()).or_insert_with(|| (
            (VecDeque::new(), now), (HashMap::new(), now),
        ));
        if !record_registration(&mut requests.0, now, IP_BLOCK_DUR, 31) {
            return false;
        }
        requests.1 = now;
        devices.0.retain(|_, last| now.duration_since(*last).as_secs() < DAY_SECONDS);
        if devices.0.len() > 300 && !devices.0.contains_key(id) {
            return false;
        }
        devices.0.insert(id.to_owned(), now);
        devices.1 = now;
        true
    }

    fn parse_relay_servers(&mut self, relay_servers: &str) {
        let rs = get_servers(relay_servers, "relay-servers");
        self.relays.configure(rs);
    }

    fn get_relay_server(&self, pa: IpAddr, pb: IpAddr) -> String {
        if self.relays.active.is_empty() && !self.relay_policy.nodes.is_empty() {
            let fallback = get_servers(&self.default_relay_servers, "relay-servers");
            return relay_policy::select(
                &relay_policy::RelayPolicy::default(),
                &self.geoip_country,
                &fallback,
                pa,
                pb,
                &ROTATION_RELAY_SERVER,
            );
        }
        relay_policy::select(
            &self.relay_policy,
            &self.geoip_country,
            &self.relays.active,
            pa,
            pb,
            &ROTATION_RELAY_SERVER,
        )
    }

    async fn check_cmd(&self, cmd: &str) -> String {
        use std::fmt::Write as _;

        let mut res = "".to_owned();
        let mut fds = cmd.trim().split(' ');
        match fds.next() {
            Some("h") => {
                res = format!(
                    "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
                    "relay-servers(rs) <separated by ,>",
                    "reload-geo(rg)",
                    "ip-blocker(ib) [<ip>|<number>] [-]",
                    "ip-changes(ic) [<id>|<number>] [-]",
                    "always-use-relay(aur) [Y|N]",
                    "test-geo(tg) <ip1> <ip2>",
                    "must-login(ml) [Y|N]",
                )
            }
            Some("relay-servers" | "rs") => {
                if let Some(rs) = fds.next() {
                    if let Some(settings) = &self.manual_relay {
                        let raw = rs.to_owned();
                        // The existing resolver may block. Keep it and the database
                        // write in the existing administrator task, not the listener loop.
                        let prepare = async move {
                            tokio::task::spawn_blocking(move || get_servers(&raw, "relay-servers"))
                                .await.map_err(|_| hbb_common::anyhow::anyhow!("manual relay configuration not validated"))
                        };
                        if let Err(error) = settings.save_and_publish(&self.pm.db, prepare, |servers| {
                            self.tx.send(Data::ManualRelayServers(servers))
                                .map_err(|_| hbb_common::anyhow::anyhow!("manual relay configuration not applied"))
                        }).await {
                            res = error.message().to_owned();
                        }
                    } else {
                        self.tx.send(Data::RelayServers0(rs.to_owned())).ok();
                    }
                } else {
                    for ip in self.relays.active.iter() {
                        let _ = writeln!(res, "{ip}");
                    }
                }
            }
            Some("ip-blocker" | "ib") => {
                let mut lock = IP_BLOCKER.lock().await;
                lock.retain(|&_, (a, b)| {
                    a.1.elapsed().as_secs() <= IP_BLOCK_DUR
                        || b.1.elapsed().as_secs() <= DAY_SECONDS
                });
                res = format!("{}\n", lock.len());
                let ip = fds.next();
                let mut start = ip.map(|x| x.parse::<i32>().unwrap_or(-1)).unwrap_or(-1);
                if start < 0 {
                    if let Some(ip) = ip {
                        if let Some((a, b)) = lock.get(ip) {
                            let _ = writeln!(
                                res,
                                "{}/{}s {}/{}s",
                                a.0.len(),
                                a.1.elapsed().as_secs(),
                                b.0.len(),
                                b.1.elapsed().as_secs()
                            );
                        }
                        if fds.next() == Some("-") {
                            lock.remove(ip);
                        }
                    } else {
                        start = 0;
                    }
                }
                if start >= 0 {
                    let mut it = lock.iter();
                    for i in 0..(start + 10) {
                        let x = it.next();
                        if x.is_none() {
                            break;
                        }
                        if i < start {
                            continue;
                        }
                        if let Some((ip, (a, b))) = x {
                            let _ = writeln!(
                                res,
                                "{}: {}/{}s {}/{}s",
                                ip,
                                a.0.len(),
                                a.1.elapsed().as_secs(),
                                b.0.len(),
                                b.1.elapsed().as_secs()
                            );
                        }
                    }
                }
            }
            Some("ip-changes" | "ic") => {
                let mut lock = IP_CHANGES.lock().await;
                lock.retain(|&_, v| v.0.elapsed().as_secs() < IP_CHANGE_DUR_X2 && v.1.len() > 1);
                res = format!("{}\n", lock.len());
                let id = fds.next();
                let mut start = id.map(|x| x.parse::<i32>().unwrap_or(-1)).unwrap_or(-1);
                if !(0..=10_000_000).contains(&start) {
                    if let Some(id) = id {
                        if let Some((tm, ips)) = lock.get(id) {
                            let _ = writeln!(res, "{}s {:?}", tm.elapsed().as_secs(), ips);
                        }
                        if fds.next() == Some("-") {
                            lock.remove(id);
                        }
                    } else {
                        start = 0;
                    }
                }
                if start >= 0 {
                    let mut it = lock.iter();
                    for i in 0..(start + 10) {
                        let x = it.next();
                        if x.is_none() {
                            break;
                        }
                        if i < start {
                            continue;
                        }
                        if let Some((id, (tm, ips))) = x {
                            let _ = writeln!(res, "{}: {}s {:?}", id, tm.elapsed().as_secs(), ips,);
                        }
                    }
                }
            }
            Some("punch-requests" | "pr") => {
                use std::fmt::Write as _;
                let mut lock = PUNCH_REQS.lock().await;
                let arg = fds.next();
                if let Some("-") = arg { lock.clear(); }
                else {
                    let mut start = arg.and_then(|x| x.parse::<usize>().ok()).unwrap_or(0);
                    let mut page_size = fds.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(10);
                    if page_size == 0 { page_size = 10; }
                    for (_, e) in lock.iter().enumerate().skip(start).take(page_size) {
                        let age = e.tm.elapsed();
                        let event_system = std::time::SystemTime::now() - age;
                        let event_iso = chrono::DateTime::<chrono::Utc>::from(event_system)
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                        let _ = writeln!(res, "{} {} -> {}@{}", event_iso, e.from_ip, e.to_id, e.to_ip);
                    }
                }
            }
            Some("always-use-relay" | "aur") => {
                if let Some(rs) = fds.next() {
                    if let Some(settings) = &self.force_relay_settings {
                        let requested = match rs.to_uppercase().as_str() {
                            "Y" => Some(true),
                            "N" => Some(false),
                            _ => None,
                        };
                        if let Some(requested) = requested {
                            if let Err(error) = settings.save_and_apply(&self.pm.db, requested, &ALWAYS_USE_RELAY).await {
                                res = error.message().to_owned();
                            }
                        } else {
                            res = "Expected Y or N; not changed\n".to_owned();
                        }
                    } else if rs.to_uppercase() == "Y" {
                        ALWAYS_USE_RELAY.store(true, Ordering::SeqCst);
                    } else {
                        ALWAYS_USE_RELAY.store(false, Ordering::SeqCst);
                    }
                } else {
                    let _ = writeln!(
                        res,
                        "ALWAYS_USE_RELAY: {:?}",
                        ALWAYS_USE_RELAY.load(Ordering::SeqCst)
                    );
                }
            }
            Some("reload-geo" | "rg") => {
                if geoip_country::configured() {
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        match tokio::task::spawn_blocking(geoip_country::load_from_environment).await {
                            Ok(Ok(Some(database))) => {
                                log::info!(
                                    "Reloaded GeoLite2 Country {} data ({} CSV networks)",
                                    database.data_format(),
                                    database.block_count()
                                );
                                tx.send(Data::CountryData(database)).ok();
                            }
                            Ok(Ok(None)) => {
                                log::warn!("GeoLite2 country database is not configured");
                            }
                            Ok(Err(err)) => {
                                log::warn!("Unable to reload GeoLite2 country data: {}", err);
                            }
                            Err(err) => {
                                log::warn!("GeoLite2 country data reload task ended unexpectedly: {}", err);
                            }
                        }
                    });
                    res = "GeoLite2 country data reload requested\n".to_owned();
                } else {
                    res = "Set RUSTDESK_GEOIP_MMDB_FILE or RUSTDESK_GEOIP_CSV_DIR to enable GeoLite2 country lookup\n".to_owned();
                }
            }
            Some("test-geo" | "tg") => {
                if let Some(rs) = fds.next() {
                    if let Ok(a) = rs.parse::<IpAddr>() {
                        if let Some(rs) = fds.next() {
                            if let Ok(b) = rs.parse::<IpAddr>() {
                                res = format!("{:?}", self.get_relay_server(a, b));
                            }
                        } else {
                            res = format!("{:?}", self.get_relay_server(a, a));
                        }
                    }
                }
            }
            Some("must-login" | "ml") => {
                if let Some(rs) = fds.next() {
                    if rs.to_uppercase() == "Y" {
                        MUST_LOGIN.store(true, Ordering::SeqCst);
                    } else {
                        MUST_LOGIN.store(false, Ordering::SeqCst);
                    }
                } else {
                    let _ = writeln!(res, "MUST_LOGIN: {:?}", MUST_LOGIN.load(Ordering::SeqCst));
                }
            }
            _ => {}
        }
        res
    }

    /// Handles loopback console requests and external NAT or online-status queries.
    async fn handle_listener2(&self, stream: TcpStream, addr: SocketAddr) {
        let mut rs = self.clone();
        let ip = try_into_v4(addr).ip();
        if ip.is_loopback() {
            tokio::spawn(async move {
                let mut stream = stream;
                let mut buffer = [0; 1024];
                if let Ok(Ok(n)) = timeout(1000, stream.read(&mut buffer[..])).await {
                    if let Ok(data) = std::str::from_utf8(&buffer[..n]) {
                        let res = rs.check_cmd(data).await;
                        if let Err(err) = timeout(1000, stream.write_all(res.as_bytes()))
                            .await
                            .unwrap_or_else(|elapsed| Err(elapsed.into()))
                        {
                            log::warn!("Failed to send the console reply: {err}");
                        }
                    }
                }
            });
            return;
        }
        let mut stream = FramedStream::from(stream, addr);
        stream.codec_mut().set_max_packet_length(*MAX_MESSAGE);
        tokio::spawn(async move {
            let mut stream = stream;
            if let Some(Ok(bytes)) = stream.next_timeout(30_000).await {
                if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(&bytes) {
                    match msg_in.union {
                        Some(rendezvous_message::Union::TestNatRequest(_)) => {
                            let mut msg_out = RendezvousMessage::new();
                            msg_out.set_test_nat_response(TestNatResponse {
                                port: addr.port() as _,
                                ..Default::default()
                            });
                            stream.send(&msg_out).await.ok();
                        }
                        Some(rendezvous_message::Union::OnlineRequest(or)) => {
                            allow_err!(rs.handle_online_request(&mut stream, or.peers).await);
                        }
                        _ => {}
                    }
                }
            }
        });
    }

    async fn handle_listener(&self, stream: TcpStream, addr: SocketAddr, key: &str, ws: bool) {
        log::debug!("Tcp connection from {:?}, ws: {}", addr, ws);
        let mut rs = self.clone();
        let key = key.to_owned();
        tokio::spawn(async move {
            allow_err!(rs.handle_listener_inner(stream, addr, &key, ws).await);
        });
    }

    /// Processes rendezvous messages on an accepted TCP or WebSocket connection.
    #[inline]
    async fn handle_listener_inner(
        &mut self,
        stream: TcpStream,
        mut addr: SocketAddr,
        key: &str,
        ws: bool,
    ) -> ResultType<()> {
        let mut sink;
        let mut caller = Caller::default();
        if ws {
            use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
            let callback = |req: &Request, response: Response| {
                let headers = req.headers();
                // X-Real-IP / X-Forwarded-For are trusted as-is so that the real
                // client IP is preserved when the WebSocket port runs behind a
                // reverse proxy (WSS). They are NOT validated: anyone who can reach
                // this port directly can spoof an arbitrary IP, bypassing IP-based
                // rate limiting / blocking and corrupting logged IPs. Do not expose
                // the WebSocket port directly to untrusted networks; only the
                // reverse proxy, which overwrites these headers, should be able to
                // connect to it.
                // https://github.com/rustdesk/rustdesk-server/issues/634
                let real_ip = headers
                    .get("X-Real-IP")
                    .or_else(|| headers.get("X-Forwarded-For"))
                    .and_then(|header_value| header_value.to_str().ok());
                if let Some(ip) = real_ip {
                    if let Ok(ip) = ip.parse() {
                        addr = SocketAddr::new(ip, addr.port());
                    }
                }
                Ok(response)
            };
            let ws_config = tungstenite::protocol::WebSocketConfig::default()
                .max_message_size(Some(*MAX_MESSAGE))
                .max_frame_size(Some((*MAX_MESSAGE).min(WS_DEFAULT_MAX_FRAME_SIZE)))
                .read_buffer_size(WS_BUFFER_SIZE)
                .write_buffer_size(WS_BUFFER_SIZE);
            let ws_stream = timeout(
                30_000,
                tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(ws_config)),
            )
            .await??;
            let (a, mut b) = ws_stream.split();
            let mut session = WsSession::default();
            sink = Some(Sink::Wss(SafeWsSink {
                sink: a,
                encrypt: None,
            }));
            while let Ok(Some(Ok(msg))) = timeout(30_000, b.next()).await {
                if let tungstenite::Message::Binary(bytes) = msg {
                    if !self.handle_tcp(&bytes, &mut sink, addr, key, Some(&mut session), &mut caller).await {
                        break;
                    }
                }
            }
            drop(session.lifetime);
            if let Some(target) = session.target {
                // A newer connection may already have reused the proxy address.
                let normalized = try_into_v4(addr);
                let mut peers = self.ws_map.lock().await;
                let owner = Arc::downgrade(&target);
                if peers.get(&normalized).is_some_and(|peer| peer.ptr_eq(&owner)) {
                    peers.remove(&normalized);
                }
            }
        } else {
            let mut framed = Framed::new(stream, BytesCodec::new());
            framed.codec_mut().set_max_packet_length(*MAX_MESSAGE);
            let (a, mut b) = framed.split();
            sink = Some(Sink::Tss(SafeTcpStreamSink {
                sink: a,
                encrypt: None,
            }));
            // Avoid key exchange if answering on nat helper port
            if !key.is_empty() {
                self.key_exchange_phase1(addr, &mut sink).await;
            }
            while let Ok(Some(Ok(mut bytes))) = timeout(30_000, b.next()).await {
                // log::debug!("receive tcp data from {:?} {:?}", addr, bytes);
                if let Err(err) = caller.decode(&mut bytes) {
                    log::error!("dec tcp data from {:?} err: {:?}", addr, err);
                    break;
                }
                if !self.handle_tcp(&bytes, &mut sink, addr, key, None, &mut caller).await {
                    break;
                }
            }
        }
        if caller.writer.is_some() {
            self.replies.lock().await.close(try_into_v4(addr), &caller);
        }
        log::debug!("Tcp connection from {:?} closed", addr);
        Ok(())
    }

    #[inline]
    async fn get_pk(&mut self, version: &str, id: String) -> Bytes {
        if version.is_empty() || self.inner.sk.is_none() {
            Bytes::new()
        } else {
            match self.pm.get(&id).await {
                Some(peer) => {
                    let pk = peer.read().await.pk.clone();
                    sign::sign(
                        &hbb_common::rendezvous_proto::IdPk {
                            id,
                            pk,
                            ..Default::default()
                        }
                        .write_to_bytes()
                        .unwrap_or_default(),
                        self.inner.sk.as_ref().unwrap(),
                    )
                    .into()
                }
                _ => Bytes::new(),
            }
        }
    }

    #[inline]
    fn get_server_sk(key: &str) -> ResultType<(String, Option<sign::SecretKey>)> {
        let mut out_sk = None;
        let mut key = key.to_owned();
        if let Ok(sk) = base64::decode(&key) {
            if sk.len() == sign::SECRETKEYBYTES {
                log::info!("The key is a crypto private key");
                key = base64::encode(&sk[(sign::SECRETKEYBYTES / 2)..]);
                let mut tmp = [0u8; sign::SECRETKEYBYTES];
                tmp[..].copy_from_slice(&sk);
                out_sk = Some(sign::SecretKey(tmp));
            }
        }

        if key.is_empty() || key == "-" || key == "_" {
            let (pk, sk) = crate::common::gen_sk(0)?;
            out_sk = sk;
            if !key.is_empty() {
                key = pk;
            }
        }

        Ok((key, out_sk))
    }

    #[inline]
    fn is_lan(&self, addr: SocketAddr) -> bool {
        if let Some(network) = &self.inner.mask {
            match addr {
                SocketAddr::V4(v4_socket_addr) => {
                    return network.contains(*v4_socket_addr.ip());
                }

                SocketAddr::V6(v6_socket_addr) => {
                    if let Some(v4_addr) = v6_socket_addr.ip().to_ipv4() {
                        return network.contains(v4_addr);
                    }
                }
            }
        }
        false
    }

    async fn key_exchange_phase1(&mut self, addr: SocketAddr, sink: &mut Option<Sink>) {
        let mut msg_out = RendezvousMessage::new();
        log::debug!("KeyExchange phase 1: send our pk for this tcp connection in a message signed with our server key");
        let sk = &self.inner.sk;
        match sk {
            Some(sk) => {
                let our_pk_b = self.inner.secure_tcp_pk_b.clone();
                let sm = sign::sign(&our_pk_b.0, &sk);

                let bytes_sm = Bytes::from(sm);
                msg_out.set_key_exchange(KeyExchange {
                    keys: vec![bytes_sm],
                    ..Default::default()
                });
                log::trace!(
                    "KeyExchange {:?} -> bytes: {:?}",
                    addr,
                    hex::encode(Bytes::from(msg_out.write_to_bytes().unwrap()))
                );
                Self::send_to_sink(sink, msg_out).await;
            }
            None => {}
        }
    }
}

async fn check_relay_servers(rs0: Arc<RelayServers>, tx: Sender) {
    let mut futs = Vec::new();
    let rs = Arc::new(Mutex::new(Vec::new()));
    for x in rs0.iter() {
        let mut host = x.to_owned();
        if !host.contains(':') {
            host = format!("{}:{}", host, config::RELAY_PORT);
        }
        let rs = rs.clone();
        let x = x.clone();
        futs.push(tokio::spawn(async move {
            if FramedStream::new(&host, None, CHECK_RELAY_TIMEOUT)
                .await
                .is_ok()
            {
                rs.lock().await.push(x);
            }
        }));
    }
    join_all(futs).await;
    log::debug!("check_relay_servers");
    let rs = std::mem::take(&mut *rs.lock().await);
    tx.send(Data::RelayServers(rs0, rs)).ok();
}

// temp solution to solve udp socket failure
async fn test_hbbs(addr: SocketAddr) -> ResultType<()> {
    let mut addr = addr;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        });
    }

    let mut socket = FramedSocket::new(config::Config::get_any_listen_addr(addr.is_ipv4())).await?;
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_register_peer(RegisterPeer {
        id: "(:test_hbbs:)".to_owned(),
        ..Default::default()
    });
    let mut last_time_recv = Instant::now();

    let mut timer = interval(Duration::from_secs(1));
    loop {
        tokio::select! {
          _ = timer.tick() => {
              if last_time_recv.elapsed().as_secs() > 12 {
                  bail!("Timeout of test_hbbs");
              }
              socket.send(&msg_out, addr).await?;
          }
          Some(Ok((bytes, _))) = socket.next() => {
              if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(&bytes) {
                 log::trace!("Recv {:?} of test_hbbs", msg_in);
                 last_time_recv = Instant::now();
              }
          }
        }
    }
}

#[inline]
async fn send_rk_res(
    socket: &mut FramedSocket,
    addr: SocketAddr,
    res: register_pk_response::Result,
) -> ResultType<()> {
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_register_pk_response(RegisterPkResponse {
        result: res.into(),
        ..Default::default()
    });
    socket.send(&msg_out, addr).await
}

async fn create_udp_listener(
    bind_addr: Option<IpAddr>,
    port: i32,
    rmem: usize,
) -> ResultType<FramedSocket> {
    if let Some(bind_addr) = bind_addr {
        let addr = SocketAddr::new(bind_addr, port as _);
        return FramedSocket::new_reuse(&addr, true, rmem).await;
    }
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port as _);
    if let Ok(s) = FramedSocket::new_reuse(&addr, true, rmem).await {
        log::debug!("listen on udp {:?}", s.local_addr());
        return Ok(s);
    }
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port as _);
    let s = FramedSocket::new_reuse(&addr, true, rmem).await?;
    log::debug!("listen on udp {:?}", s.local_addr());
    Ok(s)
}

#[inline]
async fn create_tcp_listener(bind_addr: Option<IpAddr>, port: i32) -> ResultType<TcpListener> {
    let s = listen_tcp(bind_addr, port as _).await?;
    log::debug!("listen on tcp {:?}", s.local_addr());
    Ok(s)
}

fn get_symetric_key_from_msg(
    our_sk_b: [u8; 32],
    their_pk_b: [u8; 32],
    sealed_value: &[u8; 48],
) -> Option<[u8; 32]> {
    let their_pk_b = box_::PublicKey(their_pk_b);
    let nonce = box_::Nonce([0u8; box_::NONCEBYTES]);
    let sk = box_::SecretKey(our_sk_b);
    let key = box_::open(sealed_value, &nonce, &their_pk_b, &sk);
    match key {
        Ok(key) => {
            let mut key_array = [0u8; 32];
            key_array.copy_from_slice(&key);
            Some(key_array)
        }
        Err(_) => None,
    }
}


#[cfg(test)]
mod caller_tests {
    use super::*;

    async fn make_sink() -> (TcpStream, Option<Sink>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let (sink, _) = Framed::new(stream, BytesCodec::new()).split();
        (client, Some(Sink::Tss(SafeTcpStreamSink { sink, encrypt: None })))
    }

    #[tokio::test]
    async fn tcp_reader_keeps_decoding_after_reply_writer_moves() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 43));
        let (_client, mut sink) = make_sink().await;
        let mut table = Replies::default();
        let mut caller = Caller::default();
        let key = secretbox::gen_key();
        let mut sender = Encrypt::new(key.clone());
        let Some(Sink::Tss(writer)) = sink.as_mut() else { panic!("not TCP") };
        caller.set_tcp_key(writer, key);

        let mut first = BytesMut::from(sender.enc(b"initial request").as_slice());
        caller.decode(&mut first).unwrap();
        assert_eq!(&first[..], b"initial request");
        assert!(table.register(addr, &mut caller, &mut sink));
        assert!(sink.is_none());
        let mut next = BytesMut::from(sender.enc(b"follow-up").as_slice());
        caller.decode(&mut next).unwrap();
        assert_eq!(&next[..], b"follow-up");
    }

    #[tokio::test]
    async fn closing_an_old_caller_preserves_the_replacement_and_its_ice_route() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 42));
        let mut table = Replies::default();
        let (mut old_client, mut old_sink) = make_sink().await;
        let mut old = Caller::default();
        assert!(table.register(addr, &mut old, &mut old_sink));
        assert!(table.register(addr, &mut old, &mut old_sink));
        table.ice.insert(addr, WebRtcIceRoute::new("previous".into(), addr));

        let (mut client, mut sink) = make_sink().await;
        let mut current = Caller::default();
        assert!(table.register(addr, &mut current, &mut sink));
        assert_eq!(timeout(1000, old_client.read(&mut [0])).await.unwrap().unwrap(), 0);
        assert!(table.ice.is_empty());
        table.ice.insert(addr, WebRtcIceRoute::new("current".into(), addr));
        table.close(addr, &old);
        table.close(addr, &Caller::default());
        assert!(table.owns(addr, &current));
        assert_eq!(table.ice[&addr].target_id, "current");
        table.close(addr, &current);
        assert!(table.writers.is_empty());
        assert!(table.ice.is_empty());
        assert_eq!(timeout(1000, client.read(&mut [0])).await.unwrap().unwrap(), 0);
    }
}

#[cfg(test)]
mod relay_pool_tests {
    use super::*;

    #[test]
    fn health_belongs_to_one_pool_even_if_the_same_names_are_reused() {
        let mut pool = RelayPool::default();
        let servers = vec!["relay-a".to_owned(), "relay-b".to_owned()];
        pool.configure(servers.clone());
        let first = pool.begin_check().unwrap();
        assert!(pool.begin_check().is_none());

        pool.configure(vec!["relay-c".to_owned()]);
        pool.finish_check(&first, vec!["relay-a".to_owned()]);
        assert_eq!(*pool.active, ["relay-c"]);
        assert!(pool.begin_check().is_none());

        pool.configure(servers.clone());
        let current = pool.begin_check().unwrap();
        pool.finish_check(&first, vec![]);
        assert!(pool.begin_check().is_none());
        pool.finish_check(&current, vec!["relay-b".to_owned()]);
        pool.configure(servers);
        assert_eq!(*pool.active, ["relay-b"]);
        assert!(pool.begin_check().is_some());
    }
}

#[cfg(test)]
mod udp_registration_tests {
    use super::*;

    #[test]
    fn work_is_bounded_and_ordered_per_device() {
        let job = |id: &str, port| (
            RegisterPk { id: id.to_owned(), ..Default::default() },
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        );
        let mut pending = UdpRegistrations::default();
        assert!(pending.schedule(job("alpha", 1)).unwrap().is_some());
        assert!(pending.schedule(job("beta", 2)).unwrap().is_some());
        for port in 3..=MAX_UDP_REGISTRATIONS as u16 {
            assert!(pending.schedule(job("alpha", port)).unwrap().is_none());
        }
        assert_eq!(pending.schedule(job("gamma", 99)).unwrap_err(), TOO_FREQUENT);
        assert!(pending.finished("beta").is_none());
        assert!(pending.schedule(job("gamma", 99)).unwrap().is_some());
        for port in 3..=MAX_UDP_REGISTRATIONS as u16 {
            assert_eq!(pending.finished("alpha").unwrap().1.port(), port);
        }
        assert!(pending.finished("alpha").is_none());
        assert!(pending.finished("gamma").is_none());
        assert_eq!(pending.outstanding, 0);
        assert!(pending.by_id.is_empty());
    }
}

#[cfg(test)]
mod webrtc_signaling_tests {
    use super::*;

    #[test]
    fn accepts_only_matching_bounded_ice_sessions() {
        let peer: SocketAddr = "192.0.2.2:21116".parse().unwrap();
        let mut route = WebRtcIceRoute::new("peer-123".to_owned(), peer);
        let candidate = IceCandidate {
            id: "peer-123".to_owned(),
            session_key: "fingerprint-session-a".to_owned(),
            candidate: "candidate-json".to_owned(),
            ..Default::default()
        };
        assert!(route.accept(&candidate));
        assert!(route.accept(&candidate));
        assert_eq!(route.messages, 2);
        assert!(!route.accept(&IceCandidate {
            session_key: "another-session".to_owned(),
            ..candidate.clone()
        }));
        assert!(!route.accept(&IceCandidate {
            candidate: "X".repeat(WEBRTC_ICE_MAX_CANDIDATE+1),
            ..candidate.clone()
        }));
        assert_eq!(route.messages, 2);
    }

    #[test]
    fn rejects_stale_and_exhausted_ice_routes() {
        let peer: SocketAddr = "192.0.2.3:21116".parse().unwrap();
        let candidate = IceCandidate {
            session_key: "test-session".to_owned(),
            candidate: "candidate-json".to_owned(),
            ..Default::default()
        };
        let mut route = WebRtcIceRoute::new("peer".to_owned(), peer);
        route.created = Instant::now() - WEBRTC_ICE_ROUTE_LIFETIME;
        assert!(!route.accept(&candidate));
        let mut route = WebRtcIceRoute::new("peer".to_owned(), peer);
        route.messages=WEBRTC_ICE_MAX_MESSAGES_PER_ROUTE;
        assert!(!route.accept(&candidate));
    }

    #[test]
    fn carries_webrtc_offer_answer_and_candidates_in_the_rendezvous_protocol() {
        let mut offer=RendezvousMessage::new();
        offer.set_punch_hole_request(PunchHoleRequest{
            id:"remote-123".to_owned(),
            webrtc_sdp_offer:"webrtc://offer".to_owned(),
            ..Default::default()
        });
        let encoded=offer.write_to_bytes().unwrap();
        let decoded=RendezvousMessage::parse_from_bytes(&encoded).unwrap();
        match decoded.union {
            Some(rendezvous_message::Union::PunchHoleRequest(ph))=>{
                assert_eq!(ph.webrtc_sdp_offer,"webrtc://offer");
            }
            _=>panic!("offer was not preserved"),
        }
        let mut answer=RendezvousMessage::new();
        answer.set_punch_hole_response(PunchHoleResponse{
            webrtc_sdp_answer:"webrtc://answer".to_owned(),
            ..Default::default()
        });
        let encoded=answer.write_to_bytes().unwrap();
        match RendezvousMessage::parse_from_bytes(&encoded).unwrap().union {
            Some(rendezvous_message::Union::PunchHoleResponse(ph))=>{
                assert_eq!(ph.webrtc_sdp_answer,"webrtc://answer");
            }
            _=>panic!("answer was not preserved"),
        }
        let mut ice=RendezvousMessage::new();
        ice.set_ice_candidate(IceCandidate{
            id:"remote-123".to_owned(),
            session_key:"session-fingerprint".to_owned(),
            candidate:"candidate:123".to_owned(),
            ..Default::default()
        });
        let encoded=ice.write_to_bytes().unwrap();
        match RendezvousMessage::parse_from_bytes(&encoded).unwrap().union {
            Some(rendezvous_message::Union::IceCandidate(value))=>{
                assert_eq!(value.session_key,"session-fingerprint");
            }
            _=>panic!("ICE candidate was not preserved"),
        }
    }
}

#[cfg(test)]
mod forwarded_relay_tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn forwarded_relay_request_omits_token_permissions_and_audit_context() {
        const KEYBOARD_ENABLED: u64 = 2;
        let addr = (Ipv4Addr::LOCALHOST, 12345).into();
        let mut request = RequestRelay::new();
        request.uuid = "relay-session".into();
        request.token = "test-token".into();
        let policy = request.control_permissions.mut_or_insert_default();
        policy.permissions = KEYBOARD_ENABLED;
        let context = request.controlled_context.mut_or_insert_default();
        context.conn_audit_ref = "audit-ref".into();

        let forwarded = relay_request_for_peer(request, addr);
        assert!(forwarded.token.is_empty());
        assert!(forwarded.control_permissions.is_none());
        assert!(forwarded.controlled_context.is_none());
        assert_eq!(forwarded.uuid, "relay-session");
        assert_eq!(AddrMangle::decode(&forwarded.socket_addr), addr);
    }
}

#[cfg(test)]
#[test]
fn configured_rendezvous_credential_is_preserved_without_emitting_it() {
    crate::common::assert_configured_key_is_not_logged(|synthetic| {
        assert!(matches!(RendezvousServer::get_server_sk(synthetic), Ok((value, None)) if value == synthetic));
    });
}
