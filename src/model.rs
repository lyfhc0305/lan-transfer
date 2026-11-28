//! Settings, shared state between the interface and the network threads, and
//! small formatting helpers.
use eframe::egui;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicIsize},
        mpsc::SyncSender,
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

/// TCP port for transfers and UDP port for discovery.
pub const PORT: u16 = 45873;
/// How long an incoming request waits for the user to accept it.
pub const CONSENT_TIMEOUT: Duration = Duration::from_secs(110);
/// Transfers kept in the list (finished ones are dropped oldest first).
const MAX_TRANSFERS: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Mac,
    Windows,
    Linux,
    #[default]
    #[serde(other)]
    Other,
}

impl Platform {
    pub const fn this() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Mac => "Mac",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
            Self::Other => "电脑",
        }
    }
}

/// A device whose files are received without asking.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TrustedDevice {
    /// Public key (hex), see [`Identity`].
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub platform: Platform,
    /// Last address it was seen at; probed directly when broadcasts are blocked.
    #[serde(default)]
    pub address: String,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    /// X25519 private key (hex) that identifies this computer.
    pub identity: String,
    pub folder: PathBuf,
    pub receive: bool,
    /// Decline requests from devices that are not trusted.
    pub trusted_only: bool,
    pub close_to_tray: bool,
    /// Start with the computer, hidden in the menu bar / tray.
    pub launch_at_login: bool,
    /// Show a system notification when a transfer ends while the window is
    /// hidden or in the background.
    pub notifications: bool,
    /// Look for a newer version on GitHub once a day.
    pub check_updates: bool,
    /// Drop connections and discovery packets that are not from a local
    /// or virtual-LAN address. Public addresses need this switched off.
    #[serde(default = "default_true")]
    pub lan_only: bool,
    pub trusted: Vec<TrustedDevice>,
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        let folder = directories::UserDirs::new()
            .map(|d| d.download_dir().unwrap_or(d.home_dir()).join("邻传接收"))
            .unwrap_or_else(|| PathBuf::from("received"));
        Self {
            name: String::new(),
            identity: String::new(),
            folder,
            receive: true,
            trusted_only: false,
            close_to_tray: true,
            launch_at_login: false,
            notifications: true,
            check_updates: true,
            lan_only: true,
            trusted: vec![],
        }
    }
}

impl Settings {
    pub fn is_trusted(&self, id: &str) -> bool {
        self.trusted.iter().any(|t| t.id == id)
    }
    /// Fill in a generated identity and the computer's name where missing.
    pub(crate) fn complete(&mut self) {
        if Identity::from_hex(&self.identity).is_none() {
            self.identity = Identity::generate().private_hex();
        }
        if self.name.trim().is_empty() {
            self.name = default_device_name();
        }
    }
}

/// The computer's name as shown in Finder / Explorer, used as the default
/// device name so both sides recognise each other.
pub fn default_device_name() -> String {
    let found = if cfg!(target_os = "macos") {
        std::process::Command::new("/usr/sbin/scutil")
            .args(["--get", "ComputerName"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    } else if cfg!(target_os = "windows") {
        std::env::var("COMPUTERNAME").ok()
    } else {
        fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
    };
    found
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().filter(|c| !c.is_control()).take(40).collect())
        .unwrap_or_else(|| format!("我的 {}", Platform::this().label()))
}

/// Long-term key pair of this computer. The public key is the device ID that
/// other computers remember when they trust this one.
#[derive(Clone)]
pub struct Identity {
    pub private: [u8; 32],
    pub public: [u8; 32],
}

impl Identity {
    pub fn generate() -> Self {
        let mut private = [0; 32];
        OsRng.fill_bytes(&mut private);
        Self::from_private(private)
    }
    pub fn from_private(private: [u8; 32]) -> Self {
        use snow::{params::DHChoice, resolvers::CryptoResolver};
        let mut dh = snow::resolvers::DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .expect("X25519 is built in");
        dh.set(&private);
        let mut public = [0; 32];
        public.copy_from_slice(dh.pubkey());
        Self { private, public }
    }
    pub fn from_hex(text: &str) -> Option<Self> {
        let bytes = from_hex(text.trim())?;
        Some(Self::from_private(bytes.try_into().ok()?))
    }
    pub fn private_hex(&self) -> String {
        to_hex(&self.private)
    }
    pub fn id(&self) -> String {
        to_hex(&self.public)
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() & 1 == 1 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Short, human-comparable form of a device ID, e.g. "7F3A 91C2 D04B".
pub fn fingerprint(id: &str) -> String {
    // Hash the raw public key, not its hex spelling, and show 8 bytes.
    // 48 bits was short enough to grind; 64 bits is what a person can still
    // compare on two screens.
    let raw = from_hex(id.trim()).unwrap_or_else(|| id.as_bytes().to_vec());
    let digest = Sha256::digest(&raw);
    let hex = to_hex(&digest[..8]).to_uppercase();
    hex.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LAN_TRANSFER_CONFIG_DIR") {
        return dir.into();
    }
    directories::ProjectDirs::from("app", "LanTransfer", "LanTransfer")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    config_dir().join("settings.json")
}

fn history_path() -> PathBuf {
    config_dir().join("history.json")
}

/// Write `data` to `path` so that a crash never leaves half a file.
fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("设置路径不可用")?;
    fs::create_dir_all(dir).map_err(|e| format!("无法创建设置目录：{e}"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(data).map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist(path).map_err(|e| e.to_string())?;
    // The device private key lives in this file. Keep it owner-readable
    // even if the process umask is loose. OS keychains are a larger change.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Load settings; the second value is a warning to show when they could not
/// be read. New identities are saved right away so the device ID is stable.
pub fn load_settings() -> (Settings, Option<String>) {
    let (mut settings, mut warning) = match fs::read(config_path()) {
        Ok(data) => match serde_json::from_slice::<Settings>(&data) {
            Ok(s) => (s, None),
            Err(_) => (
                Settings::default(),
                Some("原设置无法读取，已恢复默认设置。".to_owned()),
            ),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Settings::default(), None),
        Err(e) => (Settings::default(), Some(format!("读取设置失败：{e}"))),
    };
    let before = settings.clone();
    settings.complete();
    if settings != before {
        if let Err(e) = save_settings(&settings) {
            warning.get_or_insert(format!("无法保存设置：{e}"));
        }
    }
    (settings, warning)
}

pub fn save_settings(s: &Settings) -> Result<(), String> {
    if Identity::from_hex(&s.identity).is_none() {
        return Err("设备密钥无效".into());
    }
    write_atomic(
        &config_path(),
        &serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?,
    )
}

/// A computer found on the network (or typed in by address).
#[derive(Clone, Debug)]
pub struct Peer {
    /// Public key (hex); empty for an address typed in that has not answered.
    pub id: String,
    pub name: String,
    pub platform: Platform,
    pub address: SocketAddr,
    pub seen: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Listing folders before sending.
    Preparing,
    Connecting,
    /// The receiver has not answered the request yet.
    Waiting,
    Running,
    Done,
    Failed,
    /// Declined or not answered in time.
    Declined,
    Cancelled,
}

impl Stage {
    pub fn finished(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Declined | Self::Cancelled
        )
    }
}

/// One batch of files (or one text message) sent or received.
#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: u64,
    pub outgoing: bool,
    /// Set for text messages.
    pub text: Option<String>,
    /// The other computer's name.
    pub peer: String,
    pub address: String,
    /// Names of the items the user picked (top level only).
    pub items: Vec<String>,
    pub files: usize,
    pub total: u64,
    pub done: u64,
    pub files_done: usize,
    /// File currently being transferred.
    pub current: String,
    /// Bytes per second, smoothed.
    pub rate: f64,
    pub stage: Stage,
    /// Failure reason or other note.
    pub detail: String,
    /// Received items as saved (top level), for "open" / "show in folder".
    pub saved: Vec<PathBuf>,
    /// What was picked to send and where to, so a failed batch can be retried.
    pub sources: Vec<PathBuf>,
    pub target: Option<(SocketAddr, String)>,
    /// When it started, as shown in the list ("3 分钟前").
    pub when: SystemTime,
    pub started: Instant,
    pub ended: Option<Instant>,
    pub cancel: Arc<AtomicBool>,
}

impl Transfer {
    pub fn new(outgoing: bool, peer: impl Into<String>, address: impl Into<String>) -> Self {
        Self {
            id: OsRng.next_u64(),
            outgoing,
            text: None,
            peer: peer.into(),
            address: address.into(),
            items: vec![],
            files: 0,
            total: 0,
            done: 0,
            files_done: 0,
            current: String::new(),
            rate: 0.,
            stage: Stage::Connecting,
            detail: String::new(),
            saved: vec![],
            sources: vec![],
            target: None,
            when: SystemTime::now(),
            started: Instant::now(),
            ended: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
    /// "报告.pdf", "照片", "报告.pdf 等 3 项" or the start of a text message.
    pub fn title(&self) -> String {
        if let Some(text) = &self.text {
            let line: String = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect();
            return if line.is_empty() {
                "文字".into()
            } else {
                line
            };
        }
        match self.items.as_slice() {
            [] => "文件".into(),
            [one] => one.clone(),
            [first, ..] => format!("{first} 等 {} 项", self.items.len()),
        }
    }
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            if self.stage == Stage::Done {
                1.
            } else {
                0.
            }
        } else {
            (self.done as f64 / self.total as f64).clamp(0., 1.) as f32
        }
    }
    /// Remaining time at the current speed.
    pub fn eta(&self) -> Option<Duration> {
        (self.stage == Stage::Running && self.rate > 1.).then(|| {
            Duration::from_secs_f64(self.total.saturating_sub(self.done) as f64 / self.rate)
        })
    }
}

/// A finished transfer as kept in `history.json`, so the list survives a
/// restart.
#[derive(Serialize, Deserialize)]
struct Record {
    id: u64,
    outgoing: bool,
    #[serde(default)]
    text: Option<String>,
    peer: String,
    address: String,
    #[serde(default)]
    items: Vec<String>,
    files: usize,
    total: u64,
    done: u64,
    stage: Stage,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    saved: Vec<PathBuf>,
    #[serde(default)]
    sources: Vec<PathBuf>,
    #[serde(default)]
    target: Option<(SocketAddr, String)>,
    /// Seconds since 1970.
    when: u64,
}

impl Record {
    fn from(t: &Transfer) -> Self {
        Self {
            id: t.id,
            outgoing: t.outgoing,
            text: t.text.clone(),
            peer: t.peer.clone(),
            address: t.address.clone(),
            items: t.items.clone(),
            files: t.files,
            total: t.total,
            done: t.done,
            stage: t.stage,
            detail: t.detail.clone(),
            saved: t.saved.clone(),
            sources: t.sources.clone(),
            target: t.target.clone(),
            when: t
                .when
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }
    fn into_transfer(self) -> Transfer {
        let mut t = Transfer::new(self.outgoing, self.peer, self.address);
        t.id = self.id;
        t.text = self.text;
        t.items = self.items;
        t.files = self.files;
        t.total = self.total;
        t.done = self.done;
        t.files_done = self.files;
        t.stage = self.stage;
        t.detail = self.detail;
        t.saved = self.saved;
        t.sources = self.sources;
        t.target = self.target;
        t.when = SystemTime::UNIX_EPOCH + Duration::from_secs(self.when);
        t.ended = Some(t.started);
        t
    }
}

/// Summary of one top-level item in an incoming request.
#[derive(Clone, Debug)]
pub struct ItemSummary {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub files: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct Answer {
    pub accept: bool,
    /// Receive from this device without asking from now on.
    pub trust: bool,
}

/// An incoming batch waiting for the user to accept it.
#[derive(Clone)]
pub struct Request {
    /// Same as the matching [`Transfer::id`].
    pub id: u64,
    pub peer: String,
    pub peer_id: String,
    pub platform: Platform,
    pub address: String,
    pub items: Vec<ItemSummary>,
    pub files: usize,
    pub total: u64,
    pub created: Instant,
    pub decision: SyncSender<Answer>,
    /// Set when the request is a text message rather than files.
    pub text: Option<String>,
}

/// A text message waiting to be read.
#[derive(Clone, Debug)]
pub struct Message {
    pub id: u64,
    pub peer: String,
    pub text: String,
}

/// "「Mac mini」发来的「报告.pdf」" or "「Mac mini」发来的 3 个文件".
pub fn received_summary(t: &Transfer) -> String {
    match (t.items.as_slice(), t.files) {
        ([one], 1) => format!("「{}」发来的「{one}」", t.peer),
        (_, n) => format!("「{}」发来的 {n} 个文件", t.peer),
    }
}

/// Something that happened in the background, shown once as a notice.
#[derive(Clone, Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // Paste
pub enum Event {
    Received {
        id: u64,
    },
    Sent {
        id: u64,
    },
    Failed {
        id: u64,
    },
    Note(String),
    /// A newer version was found, see [`Shared::update`].
    Update,
    Paste, // chosen from the macOS Edit menu
}

pub struct Shared {
    me: std::sync::Weak<Shared>,
    pub settings: Mutex<Settings>,
    pub identity: Identity,
    pub peers: Mutex<Vec<Peer>>,
    pub transfers: Mutex<Vec<Transfer>>,
    pub requests: Mutex<Vec<Request>>,
    pub messages: Mutex<Vec<Message>>,
    pub events: Mutex<Vec<Event>>,
    /// Newer version found on GitHub.
    pub update: Mutex<Option<crate::update::Release>>,
    /// Held while `history.json` is written, so saves do not interleave.
    history_lock: Mutex<()>,
    /// Lasting problem with receiving (port in use).
    pub receiver_note: Mutex<Option<String>>,
    /// Lasting problem with discovery (UDP port in use).
    pub discovery_note: Mutex<Option<String>>,
    /// A short discovery scan is currently running.
    pub discovery_scanning: AtomicBool,
    pub ready: AtomicBool,
    /// Discovery socket, used to probe an address typed in by the user.
    pub beacon: Mutex<Option<std::net::UdpSocket>>,
    /// Addresses typed in by the user that are probed with the broadcasts.
    pub manual: Mutex<Vec<IpAddr>>,
    /// Device id proved by a handshake to a manually entered address.
    pub pinned: Mutex<HashMap<IpAddr, String>>,
    /// Native window handle (Win32 HWND), 0 when unknown. See [`Shared::show`].
    pub window: AtomicIsize,
    /// False while the window is hidden in the menu bar / tray.
    pub visible: AtomicBool,
    /// False while another application is in front.
    pub focused: AtomicBool,
    pub ctx: egui::Context,
}

impl Shared {
    pub fn new(settings: Settings, ctx: egui::Context) -> Arc<Self> {
        let mut settings = settings;
        settings.complete();
        let identity = Identity::from_hex(&settings.identity).expect("completed above");
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            settings: Mutex::new(settings),
            identity,
            peers: Mutex::new(vec![]),
            transfers: Mutex::new(vec![]),
            requests: Mutex::new(vec![]),
            messages: Mutex::new(vec![]),
            events: Mutex::new(vec![]),
            update: Mutex::new(None),
            history_lock: Mutex::new(()),
            receiver_note: Mutex::new(None),
            discovery_note: Mutex::new(None),
            discovery_scanning: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            beacon: Mutex::new(None),
            manual: Mutex::new(vec![]),
            pinned: Mutex::new(HashMap::new()),
            window: AtomicIsize::new(0),
            visible: AtomicBool::new(true),
            focused: AtomicBool::new(true),
            ctx,
        })
    }
    pub fn id(&self) -> String {
        self.identity.id()
    }
    /// Remember which device answered at this address, so the next send to a
    /// typed-in IP is refused if a different key is sitting there.
    pub fn pin_address(&self, ip: IpAddr, id: &str) {
        self.pinned.lock().unwrap().insert(ip, id.to_owned());
        self.wake();
    }
    pub fn unpin_address(&self, ip: IpAddr) {
        self.pinned.lock().unwrap().remove(&ip);
        self.wake();
    }
    pub fn pinned_id(&self, ip: IpAddr) -> String {
        self.pinned
            .lock()
            .unwrap()
            .get(&ip)
            .cloned()
            .unwrap_or_default()
    }
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn me(&self) -> std::sync::Weak<Shared> {
        self.me.clone()
    }
    pub fn wake(&self) {
        if self.visible.load(std::sync::atomic::Ordering::Relaxed) {
            self.ctx.request_repaint();
        }
    }
    /// Bring the window back, e.g. from the tray menu or for an incoming request.
    pub fn show(&self) {
        // Windows sends no paint messages to a hidden window, so eframe would
        // never run another frame to apply the command below. Show it natively.
        #[cfg(windows)]
        win32::show(self.window.load(std::sync::atomic::Ordering::Relaxed));
        self.visible
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Visible(true));
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.wake();
    }
    pub fn event(&self, e: Event) {
        self.notify_system(&e);
        self.events.lock().unwrap().push(e);
        self.wake();
    }
    /// A system notification for a transfer that ended while the window is
    /// out of sight, where the notice inside the window would go unseen.
    fn notify_system(&self, e: &Event) {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.settings.lock().unwrap().notifications
            || (self.visible.load(Relaxed) && self.focused.load(Relaxed))
        {
            return;
        }
        let (id, failed) = match e {
            Event::Received { id } | Event::Sent { id } => (*id, false),
            Event::Failed { id } => (*id, true),
            _ => return,
        };
        let Some(t) = self.transfer(id) else {
            return;
        };
        let (title, body) = match (t.outgoing, failed) {
            (false, false) => ("已收到".to_owned(), received_summary(&t)),
            (true, false) => (format!("已发送给「{}」", t.peer), t.title()),
            (outgoing, true) => (
                if outgoing {
                    "发送失败"
                } else {
                    "接收失败"
                }
                .to_owned(),
                format!("{}：{}", t.title(), t.detail),
            ),
        };
        crate::notify::show(self, &title, &body);
    }
    /// Read the transfers kept from earlier runs.
    pub fn load_history(&self) {
        let Ok(data) = fs::read(history_path()) else {
            return;
        };
        let Ok(records) = serde_json::from_slice::<Vec<Record>>(&data) else {
            return;
        };
        let mut list = self.transfers.lock().unwrap();
        let mut old: Vec<Transfer> = records
            .into_iter()
            .filter(|r| r.stage.finished())
            .map(Record::into_transfer)
            .filter(|t| !list.iter().any(|x| x.id == t.id))
            .collect();
        if old.len() > MAX_TRANSFERS {
            old.drain(..old.len() - MAX_TRANSFERS);
        }
        list.splice(0..0, old);
        drop(list);
        self.wake();
    }
    /// Keep the finished transfers for the next run.
    pub fn save_history(&self) {
        let _saving = self.history_lock.lock().unwrap();
        let records: Vec<Record> = self
            .transfers
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.stage.finished())
            .map(Record::from)
            .collect();
        if let Ok(data) = serde_json::to_vec(&records) {
            let _ = write_atomic(&history_path(), &data);
        }
    }
    pub fn add(&self, t: Transfer) -> (u64, Arc<AtomicBool>) {
        let (id, cancel) = (t.id, t.cancel.clone());
        let mut list = self.transfers.lock().unwrap();
        while list.len() >= MAX_TRANSFERS {
            match list.iter().position(|x| x.stage.finished()) {
                Some(i) => {
                    list.remove(i);
                }
                None => break,
            }
        }
        let finished = t.stage.finished();
        list.push(t);
        drop(list);
        if finished {
            self.save_history();
        }
        self.wake();
        (id, cancel)
    }
    pub fn update(&self, id: u64, f: impl FnOnce(&mut Transfer)) {
        let mut ended = false;
        if let Some(t) = self
            .transfers
            .lock()
            .unwrap()
            .iter_mut()
            .find(|t| t.id == id)
        {
            f(t);
            if t.stage.finished() && t.ended.is_none() {
                t.ended = Some(Instant::now());
                ended = true;
            }
        }
        if ended {
            self.save_history();
        }
        self.wake();
    }
    pub fn transfer(&self, id: u64) -> Option<Transfer> {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .cloned()
    }
    /// Transfers running or waiting for an answer.
    pub fn active(&self) -> bool {
        self.transfers
            .lock()
            .unwrap()
            .iter()
            .any(|t| !t.stage.finished())
    }
    /// Change the settings and save them.
    pub fn change_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let mut s = self.settings.lock().unwrap();
        let mut next = s.clone();
        f(&mut next);
        if next == *s {
            return Ok(());
        }
        save_settings(&next)?;
        *s = next;
        drop(s);
        self.wake();
        Ok(())
    }
}

pub fn size(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", n as f64 / 1073741824.)
    } else if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1048576.)
    } else if n >= 1024 {
        format!("{:.0} KB", n as f64 / 1024.)
    } else {
        format!("{n} B")
    }
}

/// "12 秒", "3 分 20 秒", "1 小时 5 分".
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{} 秒", s.max(1))
    } else if s < 3600 {
        format!("{} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("{} 小时 {} 分", s / 3600, s % 3600 / 60)
    }
}

/// "刚刚", "5 分钟前", "2 小时前".
pub fn ago(t: SystemTime) -> String {
    let s = t.elapsed().map_or(0, |d| d.as_secs());
    if s < 60 {
        "刚刚".into()
    } else if s < 3600 {
        format!("{} 分钟前", s / 60)
    } else if s < 86400 {
        format!("{} 小时前", s / 3600)
    } else {
        format!("{} 天前", s / 86400)
    }
}

/// Ask the OS to reclaim unused working-set pages (such as the GPU driver's
/// one-time shader compiler and unreferenced font tables) after startup or
/// when hiding to the tray.
pub fn trim_memory() {
    #[cfg(all(windows, not(test)))]
    win32::trim_memory();
}

/// Record that the UI just rendered a frame so working-set pages faulted in
/// by `SwapBuffers` during interactive mouse/keyboard input are reclaimed
/// once the interface settles back to idle.
#[allow(dead_code)] // kept so the Windows trimmer can be wired back without
// resurrecting the per-frame working-set flush.
pub fn note_ui_frame() {
    #[cfg(all(windows, not(test)))]
    win32::note_ui_frame();
}

#[cfg(windows)]
mod win32 {
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            OnceLock,
        },
        thread::Thread,
        time::Duration,
    };

    #[link(name = "user32")]
    extern "system" {
        fn ShowWindowAsync(hwnd: isize, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetTickCount64() -> u64;
        fn K32EmptyWorkingSet(process: isize) -> i32;
    }
    const SW_SHOW: i32 = 5;
    static SHORT_DUE: AtomicBool = AtomicBool::new(false);
    static LAST_FRAME_MS: AtomicU64 = AtomicU64::new(0);
    static TRIMMER: OnceLock<Thread> = OnceLock::new();

    pub fn show(hwnd: isize) {
        if hwnd != 0 {
            // SAFETY: plain user32 calls on our own top-level window; both
            // functions tolerate a stale handle by returning 0.
            unsafe {
                ShowWindowAsync(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
            }
        }
    }
    #[cfg_attr(test, allow(dead_code))]
    fn trim_now() {
        // SAFETY: pseudo-handle to the current process; harmless if it fails.
        unsafe {
            K32EmptyWorkingSet(GetCurrentProcess());
        }
    }
    #[cfg_attr(test, allow(dead_code))]
    fn wake_trimmer() {
        let thread = TRIMMER.get_or_init(|| {
            std::thread::Builder::new()
                .stack_size(64 * 1024)
                .spawn(trimmer_loop)
                .expect("trimmer thread")
                .thread()
                .clone()
        });
        thread.unpark();
    }
    #[cfg_attr(test, allow(dead_code))]
    fn trimmer_loop() {
        // Keep a single parked thread instead of spawning short-lived threads:
        // on Windows, thread exit runs DLL_THREAD_DETACH across loaded graphics
        // DLLs and faults several megabytes back into the working set.
        loop {
            std::thread::park();
            loop {
                if SHORT_DUE.swap(false, Ordering::AcqRel) {
                    std::thread::sleep(Duration::from_millis(220));
                    trim_now();
                }
                let last = LAST_FRAME_MS.load(Ordering::Relaxed);
                if last == 0 {
                    break;
                }
                let now = unsafe { GetTickCount64() };
                let elapsed = now.saturating_sub(last);
                if elapsed < 900 {
                    std::thread::sleep(Duration::from_millis(900 - elapsed));
                    continue;
                }
                LAST_FRAME_MS.store(0, Ordering::Relaxed);
                trim_now();
                if !SHORT_DUE.load(Ordering::Acquire)
                    && LAST_FRAME_MS.load(Ordering::Acquire) == 0
                {
                    break;
                }
            }
        }
    }
    #[cfg_attr(test, allow(dead_code))]
    pub fn trim_memory() {
        trim_now();
        SHORT_DUE.store(true, Ordering::Release);
        wake_trimmer();
    }
    #[cfg_attr(test, allow(dead_code))]
    pub fn note_ui_frame() {
        // SAFETY: GetTickCount64 reads KUSER_SHARED_DATA and cannot fail.
        let now = unsafe { GetTickCount64() };
        let prev = LAST_FRAME_MS.swap(now, Ordering::Relaxed);
        if prev == 0 {
            wake_trimmer();
        }
    }
}
