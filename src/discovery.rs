//! Finding other computers. A short scan runs at startup and when the user
//! clicks Refresh; there is no periodic broadcast while idle. The listener
//! stays active to answer other computers. A "bye" removes a device only when
//! it comes from the address that device was last verified at.
use crate::{
    model::*,
    network,
    wire::{self, clean_name, About},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io,
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpStream, UdpSocket},
    sync::{atomic::Ordering, mpsc, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const PROTOCOL: &str = "lan-transfer/2";
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const SCAN_ROUNDS: usize = 3;
/// A device that has not been heard from for this long is removed.
const EXPIRY: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Hello,
    Reply,
    Bye,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Beacon {
    p: String,
    kind: Kind,
    id: String,
    name: String,
    #[serde(default)]
    platform: Platform,
    port: u16,
    /// False while this computer does not accept files: others do not list
    /// it, but still answer so it can find them.
    receiving: bool,
}

/// Nearby list stops growing here, so a flood of random ids cannot fill memory.
const MAX_PEERS: usize = 64;
/// New devices one source address may add. Refreshes of a known id do not count.
const MAX_PEERS_PER_IP: usize = 8;
/// Concurrent TCP verification workers.
const PROBE_WORKERS: usize = 4;
/// Maximum in-flight probes for a single source IP so one host cannot fill the pool.
const MAX_IN_FLIGHT_PER_IP: usize = 2;
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_HANDSHAKE_DEADLINE: Duration = Duration::from_secs(3);

/// Tests that only exercise the UDP list set this and skip the TCP handshake.
#[cfg(test)]
pub static TRUST_BEACONS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Probe {
    shared: Arc<Shared>,
    beacon: Beacon,
    from: IpAddr,
}

static PROBES: OnceLock<mpsc::SyncSender<Probe>> = OnceLock::new();
static IN_FLIGHT: OnceLock<Mutex<HashSet<(IpAddr, String)>>> = OnceLock::new();

fn in_flight() -> &'static Mutex<HashSet<(IpAddr, String)>> {
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

struct InFlightGuard(IpAddr, String);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        in_flight().lock().unwrap().remove(&(self.0, self.1.clone()));
    }
}

fn ensure_probes() -> &'static mpsc::SyncSender<Probe> {
    PROBES.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Probe>(32);
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..PROBE_WORKERS {
            let rx = rx.clone();
            std::thread::Builder::new()
                .name(format!("lan-probe-{i}"))
                .spawn(move || loop {
                    let job = {
                        let guard = rx.lock().unwrap();
                        guard.recv()
                    };
                    let Ok(job) = job else {
                        break;
                    };
                    let _guard = InFlightGuard(job.from, job.beacon.id.clone());
                    if let Some(about) = probe_id(
                        &job.shared,
                        SocketAddr::new(job.from, job.beacon.port),
                        &job.beacon.id,
                    ) {
                        upsert(&job.shared, &job.beacon, Some(&about), job.from);
                    }
                })
                .expect("probe thread");
        }
        tx
    })
}

/// Returns the Noise-authenticated [`About`] when `addr` completes a handshake
/// proving possession of `expect`, bounded by [`PROBE_HANDSHAKE_DEADLINE`].
pub fn probe_id(shared: &Shared, addr: SocketAddr, expect: &str) -> Option<About> {
    probe_id_within(shared, addr, expect, PROBE_HANDSHAKE_DEADLINE)
}

fn probe_id_within(
    shared: &Shared,
    addr: SocketAddr,
    expect: &str,
    deadline: Duration,
) -> Option<About> {
    if addr.port() == 0 || expect.len() != 64 {
        return None;
    }
    let connect_timeout = PROBE_CONNECT_TIMEOUT.min(deadline);
    let stream = TcpStream::connect_timeout(&addr, connect_timeout).ok()?;
    let _ = stream.set_read_timeout(Some(deadline));
    let _ = stream.set_write_timeout(Some(deadline));
    let watch = stream.try_clone().ok()?;
    let (done, rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if rx.recv_timeout(deadline) == Err(mpsc::RecvTimeoutError::Timeout) {
            let _ = watch.shutdown(Shutdown::Both);
        }
    });
    let me = About {
        name: shared.settings.lock().unwrap().name.clone(),
        platform: Platform::this(),
    };
    let result = wire::connect(stream, &shared.identity, &me);
    drop(done);
    match result {
        Ok((_, remote)) if remote.id == expect => Some(remote.about),
        _ => None,
    }
}

fn enqueue_probe(shared: &Arc<Shared>, beacon: &Beacon, from: IpAddr) {
    if beacon.port == 0 {
        return;
    }
    let key = (from, beacon.id.clone());
    {
        let mut flying = in_flight().lock().unwrap();
        if flying.contains(&key) {
            return;
        }
        let per_ip = flying.iter().filter(|(ip, _)| *ip == from).count();
        if per_ip >= MAX_IN_FLIGHT_PER_IP {
            return;
        }
        flying.insert(key);
    }
    if ensure_probes()
        .try_send(Probe {
            shared: shared.clone(),
            beacon: beacon.clone(),
            from,
        })
        .is_err()
    {
        in_flight().lock().unwrap().remove(&(from, beacon.id.clone()));
    }
}

pub fn start(shared: Arc<Shared>) {
    let socket = match UdpSocket::bind(("0.0.0.0", PORT)) {
        Ok(s) => s,
        Err(e) => {
            // Without the shared port others cannot find this computer, but
            // it can still find them (their answers come back to any port).
            *shared.discovery_note.lock().unwrap() = Some(format!(
                "其他电脑无法自动发现本机（UDP 端口 {PORT}：{e}），可在对方输入本机 IP 连接"
            ));
            match UdpSocket::bind(("0.0.0.0", 0)) {
                Ok(s) => s,
                Err(_) => return,
            }
        }
    };
    let _ = socket.set_broadcast(true);
    *shared.beacon.lock().unwrap() = socket.try_clone().ok();
    let Ok(listener) = socket.try_clone() else {
        return;
    };
    let s = shared.clone();
    std::thread::spawn(move || listen(listener, s));
    scan(shared);
}

/// Run three discovery rounds, then return to the quiet listening-only state.
pub fn scan(shared: Arc<Shared>) {
    if shared.discovery_scanning.swap(true, Ordering::Relaxed) {
        return;
    }
    shared.wake();
    std::thread::spawn(move || {
        for _ in 0..SCAN_ROUNDS {
            prune(&shared);
            if let Some(socket) = shared.beacon.lock().unwrap().as_ref() {
                send(socket, &shared, Kind::Hello, &targets(&shared));
            }
            std::thread::sleep(SCAN_INTERVAL);
        }
        prune(&shared);
        shared.discovery_scanning.store(false, Ordering::Relaxed);
        shared.wake();
    });
}

/// Announce now, e.g. after receiving was switched on or the name changed.
pub fn announce(shared: &Shared) {
    if let Some(socket) = shared.beacon.lock().unwrap().as_ref() {
        send(socket, shared, Kind::Hello, &targets(shared));
    }
}

/// Tell the others to remove this computer (quitting, receiving switched off).
pub fn goodbye(shared: &Shared) {
    if let Some(socket) = shared.beacon.lock().unwrap().as_ref() {
        send(socket, shared, Kind::Bye, &targets(shared));
    }
}

/// Ask a single address, typed in by the user, to answer.
pub fn probe(shared: &Shared, ip: IpAddr) {
    {
        let mut manual = shared.manual.lock().unwrap();
        if !manual.contains(&ip) {
            manual.push(ip);
        }
    }
    if let Some(socket) = shared.beacon.lock().unwrap().as_ref() {
        send(socket, shared, Kind::Hello, &[SocketAddr::new(ip, PORT)]);
    }
}

fn beacon(shared: &Shared, kind: Kind) -> Beacon {
    let s = shared.settings.lock().unwrap();
    Beacon {
        p: PROTOCOL.into(),
        kind,
        id: shared.id(),
        name: s.name.clone(),
        platform: Platform::this(),
        port: PORT,
        receiving: s.receive && kind != Kind::Bye,
    }
}

fn send(socket: &UdpSocket, shared: &Shared, kind: Kind, to: &[SocketAddr]) {
    let Ok(data) = serde_json::to_vec(&beacon(shared, kind)) else {
        return;
    };
    for addr in to {
        let _ = socket.send_to(&data, addr);
    }
}

/// Broadcast addresses of every network, plus devices known by address
/// (trusted devices and addresses typed in), for networks that drop
/// broadcasts.
fn targets(shared: &Shared) -> Vec<SocketAddr> {
    let mut ips: HashSet<IpAddr> = HashSet::new();
    let mut own: Vec<IpAddr> = Vec::new();
    for x in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v) = x.addr {
            if !v.ip.is_loopback() {
                own.push(IpAddr::V4(v.ip));
                if let Some(b) = v.broadcast {
                    ips.insert(IpAddr::V4(b));
                }
            }
        }
    }
    ips.insert(IpAddr::V4(Ipv4Addr::BROADCAST));
    for t in &shared.settings.lock().unwrap().trusted {
        if let Ok(ip) = t.address.parse() {
            ips.insert(ip);
        }
    }
    ips.extend(shared.manual.lock().unwrap().iter().copied());
    // Never probe ourselves by address.
    for ip in own {
        ips.remove(&ip);
    }
    ips.into_iter()
        .map(|ip| SocketAddr::new(ip, PORT))
        .collect()
}

fn trust_beacons() -> bool {
    #[cfg(test)]
    {
        TRUST_BEACONS.load(Ordering::Relaxed)
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn listen(socket: UdpSocket, shared: Arc<Shared>) {
    let mut buf = [0; 2048];
    loop {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(v) => v,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        // Windows reports an ICMP "port unreachable" caused by an
                        // earlier datagram as a reset on the next receive.
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let Ok(b) = serde_json::from_slice::<Beacon>(&buf[..n]) else {
            continue;
        };
        if b.p != PROTOCOL
            || b.id.len() != 64
            || !b.id.bytes().all(|c| c.is_ascii_hexdigit())
            || b.id == shared.id()
        {
            continue;
        }
        if shared.settings.lock().unwrap().lan_only && !network::is_lan(from.ip()) {
            continue;
        }
        match b.kind {
            Kind::Bye => remove_from(&shared, &b.id, from.ip()),
            Kind::Hello | Kind::Reply => {
                if !b.receiving {
                    // "Not receiving" is not proof. Only drop the device when
                    // the packet comes from the address we already verified.
                    remove_from(&shared, &b.id, from.ip());
                } else if verified_here(&shared, &b, from.ip()) || trust_beacons() {
                    upsert(&shared, &b, None, from.ip());
                } else {
                    enqueue_probe(&shared, &b, from.ip());
                }
                if b.kind == Kind::Hello && shared.settings.lock().unwrap().receive {
                    send(&socket, &shared, Kind::Reply, &[from]);
                }
            }
        }
    }
}

/// A peer we already checked at this exact address. Refreshing it does not
/// open another handshake.
fn verified_here(shared: &Shared, b: &Beacon, ip: IpAddr) -> bool {
    let address = SocketAddr::new(ip, b.port);
    shared
        .peers
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.id == b.id && p.address == address)
}

fn upsert(shared: &Shared, b: &Beacon, verified: Option<&About>, ip: IpAddr) {
    let address = SocketAddr::new(ip, b.port);
    let (name, platform) = match verified {
        Some(about) => (clean_name(&about.name), about.platform),
        None => (clean_name(&b.name), b.platform),
    };
    let mut peers = shared.peers.lock().unwrap();
    let before_prune = peers.len();
    peers.retain(|p| p.seen.elapsed() < EXPIRY);
    let pruned = peers.len() != before_prune;
    let changed = match peers.iter_mut().find(|p| p.id == b.id) {
        Some(p) => {
            let changed = p.name != name || p.address != address || p.platform != platform;
            p.name = name;
            p.address = address;
            p.platform = platform;
            p.seen = Instant::now();
            changed
        }
        None => {
            let from_here = peers.iter().filter(|p| p.address.ip() == ip).count();
            if peers.len() >= MAX_PEERS || from_here >= MAX_PEERS_PER_IP {
                if pruned {
                    drop(peers);
                    shared.wake();
                }
                return;
            }
            peers.push(Peer {
                id: b.id.clone(),
                name,
                platform,
                address,
                seen: Instant::now(),
            });
            true
        }
    };
    drop(peers);
    if pruned || changed {
        shared.wake();
    }
}

/// Forget `id` only when the packet came from the address we listed. A bye
/// from somewhere else can name any public device id and would otherwise
/// clear the real computer so a lookalike can take its place.
fn remove_from(shared: &Shared, id: &str, from: IpAddr) {
    let mut peers = shared.peers.lock().unwrap();
    let same_host = peers
        .iter()
        .find(|p| p.id == id)
        .is_some_and(|p| p.address.ip() == from);
    if !same_host {
        return;
    }
    let before = peers.len();
    peers.retain(|p| p.id != id);
    if peers.len() != before {
        drop(peers);
        shared.wake();
    }
}

fn prune(shared: &Shared) {
    let mut peers = shared.peers.lock().unwrap();
    let before = peers.len();
    peers.retain(|p| p.seen.elapsed() < EXPIRY);
    if peers.len() != before {
        drop(peers);
        shared.wake();
    }
}

#[cfg(test)]
pub fn test_prune(shared: &Shared) {
    prune(shared);
}

#[cfg(test)]
pub fn test_listen(socket: UdpSocket, shared: Arc<Shared>) {
    std::thread::spawn(move || listen(socket, shared));
}

#[cfg(test)]
pub fn test_send(socket: &UdpSocket, shared: &Shared, kind: &str, to: SocketAddr) {
    let kind = match kind {
        "hello" => Kind::Hello,
        "bye" => Kind::Bye,
        _ => Kind::Reply,
    };
    send(socket, shared, kind, &[to]);
}

#[cfg(test)]
pub fn test_bye(shared: &Shared, id: &str, from: IpAddr) {
    remove_from(shared, id, from);
}

#[cfg(test)]
pub fn test_probe_id_within(
    shared: &Shared,
    addr: SocketAddr,
    expect: &str,
    deadline: Duration,
) -> Option<About> {
    probe_id_within(shared, addr, expect, deadline)
}

#[cfg(test)]
pub fn test_insert(shared: &Shared, id: &str, ip: IpAddr) {
    let beacon = Beacon {
        p: PROTOCOL.into(),
        kind: Kind::Hello,
        id: id.to_owned(),
        name: "设备".into(),
        platform: Platform::Other,
        port: PORT,
        receiving: true,
    };
    upsert(shared, &beacon, None, ip);
}
