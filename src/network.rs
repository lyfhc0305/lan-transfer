//! Sending and receiving. One connection carries one batch — any mix of files
//! and folders, or a text message — and the receiver confirms it once.
//!
//! Protocol (after the handshake in [`crate::wire`]):
//! 1. sender → `Offer` (the full list of entries, or the text)
//! 2. receiver → `Reply` (accepted or declined, after asking the user unless
//!    the sender is a trusted device)
//! 3. for every file, in list order: data frames, then its SHA-256
//! 4. receiver → `Receipt` once everything is saved
use crate::{
    model::*,
    resume,
    wire::{self, fail, strip_direction, About, Error, Remote, Result, Secure},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};
use unicode_normalization::UnicodeNormalization;

/// Plaintext bytes per data frame.
const CHUNK: usize = 64_000;
pub const MAX_ENTRIES: usize = 10_000;
const MAX_FILE: u64 = 100 * 1024 * 1024 * 1024;
pub const MAX_TEXT: usize = 256 * 1024;
const MAX_PATH_BYTES: usize = 1024;
const MAX_DEPTH: usize = 64;
const MAX_OFFER: usize = 8 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 8;
/// Connections one address may hold at once, so a single computer cannot
/// take every slot.
const MAX_PER_ADDRESS: usize = 4;
/// Time a new connection has to finish the handshake and send its request.
const GREETING_TIMEOUT: Duration = Duration::from_secs(20);
/// Hard stop for one batch. Trusted devices are asked again above [`CONFIRM_BATCH`].
const MAX_BATCH: u64 = 1024 * 1024 * 1024 * 1024;
const CONFIRM_BATCH: u64 = 100 * 1024 * 1024 * 1024;
const MAX_MESSAGES: usize = 8;

/// One file or folder in a batch.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// Relative path with "/" separators; the first component is the item
    /// the user picked.
    pub path: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub dir: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Offer {
    Files {
        entries: Vec<Entry>,
        /// Names the batch so a receiver can continue it after a break;
        /// empty from versions without resuming.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        resume: String,
    },
    Text {
        text: String,
    },
}

#[derive(Serialize, Deserialize)]
struct Reply {
    accept: bool,
    #[serde(default)]
    reason: String,
    /// Where to continue a batch that broke off; only sent to senders that
    /// named the batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<ResumeAt>,
}

impl Reply {
    fn yes(resume: Option<ResumeAt>) -> Self {
        Self {
            accept: true,
            reason: String::new(),
            resume,
        }
    }
    fn no(reason: impl Into<String>) -> Self {
        Self {
            accept: false,
            reason: reason.into(),
            resume: None,
        }
    }
}

/// The first `files` files (not folders) of the batch are already saved,
/// and `offset` bytes of the next one.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
struct ResumeAt {
    files: usize,
    offset: u64,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    ok: bool,
    #[serde(default)]
    reason: String,
}

/// A transfer that ended on purpose (declined, cancelled by the other side)
/// rather than failing.
#[derive(Debug)]
struct Ended(Stage, String);
impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}
impl std::error::Error for Ended {}

fn ended(stage: Stage, text: impl Into<String>) -> Error {
    Box::new(Ended(stage, text.into()))
}

/// A short Chinese explanation of an error for the interface.
pub fn describe(e: &(dyn std::error::Error + 'static)) -> String {
    if e.is::<Ended>() || e.is::<wire::Incompatible>() {
        return e.to_string();
    }
    if e.is::<snow::Error>() {
        return "加密校验失败：数据可能在传输中损坏，或对方的邻传版本不同".into();
    }
    if e.is::<serde_json::Error>() {
        return "收到无法识别的数据".into();
    }
    let Some(io) = e.downcast_ref::<io::Error>() else {
        return e.to_string();
    };
    if io.get_ref().is_some() {
        return io.to_string();
    }
    use io::ErrorKind::*;
    match io.kind() {
        ConnectionRefused => "对方没有响应：请确认对方已打开邻传".into(),
        TimedOut | WouldBlock => "连接超时，请检查两台电脑是否在同一网络".into(),
        ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => {
            "连接已断开：对方可能已取消，或网络中断".into()
        }
        HostUnreachable | NetworkUnreachable | AddrNotAvailable => {
            "无法连接到对方，请确认两台电脑在同一局域网".into()
        }
        NotFound => "找不到文件".into(),
        PermissionDenied => "没有访问权限".into(),
        StorageFull => "磁盘空间不足".into(),
        _ => io.to_string(),
    }
}

// ───────────────────────────── names and paths ─────────────────────────────

/// A single path component that is safe to create on macOS and Windows.
fn safe_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 180
        || name == "."
        || name == ".."
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| {
            c.is_control()
                || "<>:\"/\\|?*".contains(c)
                // Bidirectional overrides can disguise a file's real extension.
                || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return false;
    }
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    !matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(1..=9).any(|i| base == format!("COM{i}") || base == format!("LPT{i}"))
}

/// System files that are not worth sending.
pub fn is_junk(name: &str) -> bool {
    matches!(
        name,
        ".DS_Store" | "Thumbs.db" | "desktop.ini" | ".localized" | "Icon\r"
    ) || name.starts_with("._")
}

/// "报告.pdf" → "报告 (2).pdf"; folders get the number at the end.
fn numbered(name: &str, n: usize, dir: bool) -> String {
    if !dir {
        if let Some(dot) = name.rfind('.').filter(|&i| i > 0) {
            return format!("{} ({n}){}", &name[..dot], &name[dot..]);
        }
    }
    format!("{name} ({n})")
}

fn native(relative: &str) -> PathBuf {
    relative
        .split('/')
        .map(|part| part.nfc().collect::<String>())
        .collect()
}

/// Case-folded NFC form, so macOS does not treat one file as two.
fn path_key(path: &str) -> String {
    path.split('/')
        .map(|part| part.nfc().collect::<String>().to_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

/// A local, link-local, loopback or carrier-grade address (overlay VPNs).
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || {
                    let o = v.octets();
                    o[0] == 100 && (64..128).contains(&o[1])
                }
        }
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() || v.is_unicast_link_local(),
    }
}

/// Check a received list of entries before anything touches the disk.
fn validate(entries: &[Entry]) -> Result<()> {
    if entries.is_empty() {
        return Err(fail("请求中没有文件"));
    }
    if entries.len() > MAX_ENTRIES {
        return Err(fail(format!("一次最多接收 {MAX_ENTRIES} 个文件和文件夹")));
    }
    let mut seen = HashSet::new();
    let mut files = HashSet::new();
    let mut total: u64 = 0;
    for e in entries {
        let parts: Vec<String> = e.path.split('/').map(|p| p.nfc().collect()).collect();
        if e.path.len() > MAX_PATH_BYTES
            || parts.len() > MAX_DEPTH
            || !parts.iter().all(|p| safe_name(p))
        {
            return Err(fail("请求中包含不支持的文件名"));
        }
        if e.dir && e.size != 0 {
            return Err(fail("收到异常的请求"));
        }
        if e.size > MAX_FILE {
            return Err(fail("单个文件不能超过 100 GB"));
        }
        // macOS and Windows file systems ignore case, and macOS also
        // ignores Unicode normalization.
        let key = path_key(&e.path);
        if !seen.insert(key.clone()) {
            return Err(fail("请求中有重复的文件"));
        }
        if !e.dir {
            files.insert(key);
        }
        total = total
            .checked_add(e.size)
            .ok_or_else(|| fail("收到异常的请求"))?;
    }
    // A file cannot also be the folder of another entry.
    for e in entries {
        let key = path_key(&e.path);
        let mut end = 0;
        while let Some(i) = key[end..].find('/') {
            end += i;
            if files.contains(&key[..end]) {
                return Err(fail("收到异常的请求"));
            }
            end += 1;
        }
    }
    if total > MAX_BATCH {
        return Err(fail("一次最多接收 1 TB"));
    }
    Ok(())
}

/// Top-level items of a batch with their total size and file count.
pub fn summarize(entries: &[Entry]) -> Vec<ItemSummary> {
    let mut items: Vec<ItemSummary> = vec![];
    let mut index: HashMap<String, usize> = HashMap::new();
    for e in entries {
        let (top, nested) = match e.path.split_once('/') {
            Some((top, _)) => (top, true),
            None => (e.path.as_str(), false),
        };
        let key = path_key(top);
        let i = *index.entry(key).or_insert_with(|| {
            items.push(ItemSummary {
                name: top.nfc().collect(),
                dir: false,
                size: 0,
                files: 0,
            });
            items.len() - 1
        });
        let item = &mut items[i];
        item.dir |= e.dir || nested;
        if !e.dir {
            item.size += e.size;
            item.files += 1;
        }
    }
    items
}

/// A file or folder to send, with where it is on this computer.
struct Source {
    entry: Entry,
    path: PathBuf,
    /// Modification time captured while scanning. A change before the bytes
    /// are read aborts the send.
    modified: Option<SystemTime>,
    /// Device and inode (or volume and file index). Catches a same-sized
    /// replacement of the file between the scan and the read.
    file_id: Option<(u64, u64)>,
}

#[cfg(unix)]
fn file_identity_unix(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_identity_handle(file: &File) -> Option<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct FileTime {
        dwLowDateTime: u32,
        dwHighDateTime: u32,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ByHandleFileInformation {
        dwFileAttributes: u32,
        ftCreationTime: FileTime,
        ftLastAccessTime: FileTime,
        ftLastWriteTime: FileTime,
        dwVolumeSerialNumber: u32,
        nFileSizeHigh: u32,
        nFileSizeLow: u32,
        nNumberOfLinks: u32,
        nFileIndexHigh: u32,
        nFileIndexLow: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
    // SAFETY: `file.as_raw_handle()` is a valid open handle for the call duration
    // and `info` points to properly aligned writable memory.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }
    // SAFETY: GetFileInformationByHandle returned non-zero and initialized `info`.
    let info = unsafe { info.assume_init() };
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((u64::from(info.dwVolumeSerialNumber), index))
}

fn file_identity_from_path(path: &Path, meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let _ = path;
        file_identity_unix(meta)
    }
    #[cfg(windows)]
    {
        let _ = meta;
        File::open(path).ok().and_then(|f| file_identity_handle(&f))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta);
        None
    }
}

fn file_identity_from_file(file: &File, meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let _ = file;
        file_identity_unix(meta)
    }
    #[cfg(windows)]
    {
        let _ = meta;
        file_identity_handle(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        None
    }
}

/// List everything to send. Folders are walked; symbolic links, system
/// files and names Windows cannot store are skipped and counted.
fn scan(paths: &[PathBuf], cancel: &AtomicBool) -> Result<(Vec<Source>, usize)> {
    let mut out = vec![];
    let mut skipped = 0;
    let mut tops = HashSet::new();
    for path in paths {
        cancelled(cancel)?;
        let shown = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let meta = fs::symlink_metadata(path)
            .map_err(|e| fail(format!("无法读取「{shown}」：{}", describe(&e))))?;
        if meta.file_type().is_symlink() {
            return Err(fail(format!(
                "「{shown}」是快捷方式。请选择它指向的文件或文件夹再发送"
            )));
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.nfc().collect::<String>())
            .filter(|n| safe_name(n.as_str()))
            .ok_or_else(|| {
                fail(format!(
                    "「{shown}」的名称包含 Windows 不支持的字符或过长，请改名后再发送"
                ))
            })?;
        let mut top = name.to_owned();
        let mut n = 2;
        while !tops.insert(top.to_lowercase()) {
            top = numbered(&name, n, meta.is_dir());
            n += 1;
        }
        if meta.is_dir() {
            out.push(Source {
                entry: Entry {
                    path: top.clone(),
                    size: 0,
                    dir: true,
                },
                path: path.clone(),
                modified: None,
                file_id: None,
            });
            walk(path, &top, 2, &mut out, &mut skipped, cancel)?;
        } else if meta.is_file() {
            if meta.len() > MAX_FILE {
                return Err(fail(format!("「{name}」超过 100 GB，无法发送")));
            }
            out.push(Source {
                entry: Entry {
                    path: top,
                    size: meta.len(),
                    dir: false,
                },
                path: path.clone(),
                modified: meta.modified().ok(),
                file_id: file_identity_from_path(path, &meta),
            });
        } else {
            skipped += 1;
        }
        check_count(out.len())?;
    }
    if out.is_empty() {
        return Err(fail("没有可以发送的文件"));
    }
    Ok((out, skipped))
}

fn check_count(n: usize) -> Result<()> {
    if n > MAX_ENTRIES {
        Err(fail(format!(
            "一次最多发送 {MAX_ENTRIES} 个文件和文件夹，请分批发送或先压缩"
        )))
    } else {
        Ok(())
    }
}

fn walk(
    dir: &Path,
    relative: &str,
    depth: usize,
    out: &mut Vec<Source>,
    skipped: &mut usize,
    cancel: &AtomicBool,
) -> Result<()> {
    let Ok(read) = fs::read_dir(dir) else {
        *skipped += 1;
        return Ok(());
    };
    let mut children: Vec<_> = read.filter_map(|e| e.ok()).collect();
    children.sort_by_key(|e| e.file_name());
    let mut names = HashSet::new();
    for child in children {
        cancelled(cancel)?;
        let Some(raw_name) = child.file_name().to_str().map(str::to_owned) else {
            *skipped += 1;
            continue;
        };
        let name: String = raw_name.nfc().collect();
        if is_junk(&name) {
            continue;
        }
        let path = format!("{relative}/{name}");
        let Ok(kind) = child.file_type() else {
            *skipped += 1;
            continue;
        };
        if kind.is_symlink()
            || !safe_name(&name)
            || path.len() > MAX_PATH_BYTES
            || depth > MAX_DEPTH
            || !names.insert(name.to_lowercase())
        {
            *skipped += 1;
            continue;
        }
        if kind.is_dir() {
            out.push(Source {
                entry: Entry {
                    path: path.clone(),
                    size: 0,
                    dir: true,
                },
                path: child.path(),
                modified: None,
                file_id: None,
            });
            walk(&child.path(), &path, depth + 1, out, skipped, cancel)?;
        } else if kind.is_file() {
            let child_path = child.path();
            match child.metadata() {
                Ok(m) if m.len() <= MAX_FILE => out.push(Source {
                    entry: Entry {
                        path,
                        size: m.len(),
                        dir: false,
                    },
                    file_id: file_identity_from_path(&child_path, &m),
                    path: child_path,
                    modified: m.modified().ok(),
                }),
                _ => *skipped += 1,
            }
        } else {
            *skipped += 1;
        }
        check_count(out.len())?;
    }
    Ok(())
}

// ───────────────────────────── connections ─────────────────────────────

fn configure(s: &TcpStream, timeout: Duration) -> Result<()> {
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    s.set_nodelay(true)?;
    Ok(())
}

fn cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(ended(Stage::Cancelled, "已取消"))
    } else {
        Ok(())
    }
}

/// Stops the cancel watcher when dropped.
struct CancelWatch {
    stop: Arc<AtomicBool>,
    thread: std::thread::Thread,
}
impl Drop for CancelWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

/// Shut the socket down as soon as `cancel` is set, so a blocked read or write
/// (waiting for approval, a stalled network) returns at once and temporary
/// files are cleaned up.
fn watch_cancel(stream: &TcpStream, cancel: &Arc<AtomicBool>) -> io::Result<CancelWatch> {
    let watched = stream.try_clone()?;
    let stop = Arc::new(AtomicBool::new(false));
    let (stop_flag, cancel) = (stop.clone(), cancel.clone());
    let handle = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                let _ = watched.shutdown(std::net::Shutdown::Both);
                break;
            }
            std::thread::park_timeout(Duration::from_millis(100));
        }
    });
    Ok(CancelWatch {
        stop,
        thread: handle.thread().clone(),
    })
}

enum Decision {
    Accepted { trust: bool },
    Rejected,
    TimedOut,
    SenderLeft,
}

/// Wait for the user's answer while watching the connection, so a request the
/// sender has cancelled disappears instead of lingering until the timeout.
fn await_decision(s: &TcpStream, rx: &mpsc::Receiver<Answer>) -> Decision {
    let start = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(a) if a.accept => return Decision::Accepted { trust: a.trust },
            Ok(_) | Err(RecvTimeoutError::Disconnected) => return Decision::Rejected,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if start.elapsed() >= CONSENT_TIMEOUT {
            return Decision::TimedOut;
        }
        if peer_closed(s) {
            return Decision::SenderLeft;
        }
    }
}

/// True when the other side has closed or reset the connection. The sender
/// sends nothing while it waits for approval, so readable data means EOF.
fn peer_closed(s: &TcpStream) -> bool {
    if s.set_nonblocking(true).is_err() {
        return false;
    }
    let closed = match s.peek(&mut [0; 1]) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => e.kind() != io::ErrorKind::WouldBlock,
    };
    let _ = s.set_nonblocking(false);
    closed
}

fn about(shared: &Shared) -> About {
    About {
        name: shared.settings.lock().unwrap().name.clone(),
        platform: Platform::this(),
    }
}

/// Keep a trusted device's name and last address current.
fn remember(shared: &Shared, remote: &Remote, ip: IpAddr) {
    let _ = shared.change_settings(|s| {
        if let Some(t) = s.trusted.iter_mut().find(|t| t.id == remote.id) {
            t.name = remote.about.name.clone();
            t.platform = remote.about.platform;
            t.address = ip.to_string();
        }
    });
}

/// Receive from this device without asking from now on.
pub fn trust(shared: &Shared, id: &str, name: &str, platform: Platform, address: &str) {
    let result = shared.change_settings(|s| {
        if !s.is_trusted(id) {
            s.trusted.push(TrustedDevice {
                id: id.to_owned(),
                name: name.to_owned(),
                platform,
                address: address.to_owned(),
            });
        }
    });
    if let Err(e) = result {
        shared.event(Event::Note(format!("无法保存信任设置：{e}")));
    }
}

/// Bytes and speed shown while a batch is transferred.
struct Progress<'a> {
    shared: &'a Shared,
    id: u64,
    done: u64,
    files: usize,
    current: String,
    tick: Instant,
    tick_done: u64,
    rate: f64,
}

impl<'a> Progress<'a> {
    fn new(shared: &'a Shared, id: u64) -> Self {
        Self {
            shared,
            id,
            done: 0,
            files: 0,
            current: String::new(),
            tick: Instant::now(),
            tick_done: 0,
            rate: 0.,
        }
    }
    fn file(&mut self, name: &str) {
        self.current = name.rsplit('/').next().unwrap_or(name).to_owned();
    }
    fn add(&mut self, n: usize) {
        self.done += n as u64;
        if self.tick.elapsed() >= Duration::from_millis(200) {
            self.publish();
        }
    }
    /// Bytes already there from an earlier attempt; not counted in speed.
    fn skip(&mut self, n: u64) {
        self.done += n;
        self.tick_done += n;
    }
    fn file_done(&mut self) {
        self.files += 1;
    }
    fn publish(&mut self) {
        let elapsed = self.tick.elapsed().as_secs_f64().max(0.001);
        let now = (self.done - self.tick_done) as f64 / elapsed;
        self.rate = if self.rate == 0. {
            now
        } else {
            self.rate * 0.7 + now * 0.3
        };
        self.tick = Instant::now();
        self.tick_done = self.done;
        let (done, files, rate, current) = (self.done, self.files, self.rate, self.current.clone());
        self.shared.update(self.id, |t| {
            t.done = done;
            t.files_done = files;
            t.rate = rate;
            t.current = current;
        });
    }
}

/// Final state of a transfer from its outcome.
fn conclude(t: &mut Transfer, outcome: &Result<()>, cancel: &AtomicBool) {
    match outcome {
        Ok(()) => {
            t.stage = Stage::Done;
            t.done = t.total;
            t.files_done = t.files;
            t.rate = 0.;
        }
        Err(e) => {
            if cancel.load(Ordering::Relaxed) {
                t.stage = Stage::Cancelled;
                t.detail = "已取消".into();
            } else if let Some(Ended(stage, text)) = e.downcast_ref::<Ended>() {
                t.stage = *stage;
                t.detail = text.clone();
            } else {
                t.stage = Stage::Failed;
                t.detail = describe(e.as_ref());
            }
        }
    }
}

// ───────────────────────────── receiving ─────────────────────────────

pub fn start_receiver(shared: Arc<Shared>) {
    std::thread::spawn(move || {
        let listener = match TcpListener::bind(("0.0.0.0", PORT)) {
            Ok(v) => v,
            Err(e) => {
                *shared.receiver_note.lock().unwrap() = Some(format!(
                    "无法接收文件：端口 {PORT} 被占用（{e}）。请关闭占用该端口的程序后重新打开邻传"
                ));
                shared.wake();
                return;
            }
        };
        shared.ready.store(true, Ordering::Relaxed);
        shared.wake();
        resume::expire();
        serve(listener, shared);
    });
}

/// Accept connections on `listener` until the process ends.
pub fn serve(listener: TcpListener, shared: Arc<Shared>) {
    serve_with(listener, shared, GREETING_TIMEOUT)
}

/// Connections held open, in total and per address.
#[derive(Default)]
struct Slots {
    total: usize,
    by_address: HashMap<IpAddr, usize>,
}

/// Frees a connection's slot when dropped.
struct Slot(Arc<Mutex<Slots>>, IpAddr);
impl Drop for Slot {
    fn drop(&mut self) {
        let mut slots = self.0.lock().unwrap();
        slots.total -= 1;
        if let Some(n) = slots.by_address.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                slots.by_address.remove(&self.1);
            }
        }
    }
}

fn take_slot(slots: &Arc<Mutex<Slots>>, ip: IpAddr) -> Option<Slot> {
    let mut s = slots.lock().unwrap();
    let mine = s.by_address.get(&ip).copied().unwrap_or(0);
    if s.total >= MAX_CONNECTIONS || mine >= MAX_PER_ADDRESS {
        return None;
    }
    s.total += 1;
    *s.by_address.entry(ip).or_default() += 1;
    Some(Slot(slots.clone(), ip))
}

fn serve_with(listener: TcpListener, shared: Arc<Shared>, greeting: Duration) {
    let slots = Arc::new(Mutex::new(Slots::default()));
    for s in listener.incoming() {
        let Ok(s) = s else {
            continue;
        };
        let Some(slot) = s.peer_addr().ok().and_then(|a| take_slot(&slots, a.ip())) else {
            continue;
        };
        let shared = shared.clone();
        std::thread::spawn(move || {
            let _ = handle_within(s, &shared, greeting);
            drop(slot);
        });
    }
}

#[cfg(test)]
fn handle(stream: TcpStream, shared: &Arc<Shared>) -> Result<()> {
    handle_within(stream, shared, GREETING_TIMEOUT)
}

fn handle_within(stream: TcpStream, shared: &Arc<Shared>, greeting: Duration) -> Result<()> {
    // The handshake and request must arrive promptly, so idle connections
    // cannot hold the connection slots: each read has 10 s, and all of them
    // together `greeting`, after which the connection is closed.
    configure(&stream, Duration::from_secs(10))?;
    let ip = stream.peer_addr()?.ip();
    if shared.settings.lock().unwrap().lan_only && !is_lan(ip) {
        return Ok(());
    }
    let watch = stream.try_clone()?;
    let (greeted, deadline) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if deadline.recv_timeout(greeting) == Err(RecvTimeoutError::Timeout) {
            let _ = watch.shutdown(Shutdown::Both);
        }
    });
    let (mut ch, remote) = wire::accept(stream, &shared.identity, &about(shared))?;
    let offer: Offer = ch.recv_json(MAX_OFFER)?;
    drop(greeted);
    let settings = shared.settings.lock().unwrap().clone();
    let trusted = settings.is_trusted(&remote.id);
    if trusted {
        remember(shared, &remote, ip);
    }
    let refusal = if !settings.receive {
        Some("对方已关闭接收")
    } else if settings.trusted_only && !trusted {
        Some("对方只接收已信任设备发来的内容")
    } else {
        None
    };
    if let Some(reason) = refusal {
        ch.send_json(&Reply::no(reason))?;
        return Ok(());
    }
    match offer {
        Offer::Text { text } => receive_text(ch, shared, &remote, ip, text, trusted),
        Offer::Files {
            entries,
            resume: batch,
        } => {
            let key = resume::valid_key(&batch).then_some(batch.as_str());
            receive_files(
                ch,
                shared,
                &remote,
                ip,
                entries,
                key,
                trusted,
                &settings.folder,
            )
        }
    }
}

fn receive_text(
    mut ch: Secure,
    shared: &Shared,
    remote: &Remote,
    ip: IpAddr,
    text: String,
    trusted: bool,
) -> Result<()> {
    if text.len() > MAX_TEXT {
        ch.send_json(&Reply::no("文字为空或过长"))?;
        return Err(fail("文字为空或过长"));
    }
    let text = strip_direction(&text);
    if text.trim().is_empty() {
        ch.send_json(&Reply::no("文字为空或过长"))?;
        return Err(fail("文字为空或过长"));
    }
    if shared.messages.lock().unwrap().len() >= MAX_MESSAGES {
        ch.send_json(&Reply::no("对方还有文字未读"))?;
        return Ok(());
    }
    let mut t = Transfer::new(false, &remote.about.name, ip.to_string());
    t.text = Some(text.clone());
    t.total = text.len() as u64;
    t.stage = Stage::Waiting;
    let (id, cancel) = shared.add(t);
    let _watch = watch_cancel(ch.stream(), &cancel)?;
    let outcome = (|| -> Result<()> {
        if !trusted {
            let (tx, rx) = mpsc::sync_channel(1);
            shared.requests.lock().unwrap().push(Request {
                id,
                peer: remote.about.name.clone(),
                peer_id: remote.id.clone(),
                platform: remote.about.platform,
                address: ip.to_string(),
                items: vec![],
                files: 0,
                total: text.len() as u64,
                created: Instant::now(),
                decision: tx,
                text: Some(text.clone()),
            });
            shared.show();
            let decision = await_decision(ch.stream(), &rx);
            shared.requests.lock().unwrap().retain(|r| r.id != id);
            shared.wake();
            match decision {
                Decision::Accepted { trust: true } => trust(
                    shared,
                    &remote.id,
                    &remote.about.name,
                    remote.about.platform,
                    &ip.to_string(),
                ),
                Decision::Accepted { trust: false } => {}
                Decision::SenderLeft => return Err(ended(Stage::Cancelled, "对方已取消发送")),
                Decision::Rejected => {
                    let _ = ch.send_json(&Reply::no("对方拒绝了接收"));
                    return Err(ended(Stage::Declined, "已拒绝"));
                }
                Decision::TimedOut => {
                    let _ = ch.send_json(&Reply::no("对方没有在两分钟内确认"));
                    return Err(ended(Stage::Declined, "超时未确认，已自动拒绝"));
                }
            }
        }
        cancelled(&cancel)?;
        {
            let mut messages = shared.messages.lock().unwrap();
            if messages.len() >= MAX_MESSAGES {
                drop(messages);
                let _ = ch.send_json(&Reply::no("对方还有文字未读"));
                return Err(ended(Stage::Declined, "还有文字未读"));
            }
            messages.push(Message {
                id,
                peer: remote.about.name.clone(),
                text: text.clone(),
            });
        }
        if let Err(e) = ch.send_json(&Reply::yes(None)) {
            shared.messages.lock().unwrap().retain(|m| m.id != id);
            return Err(e);
        }
        Ok(())
    })();
    shared.update(id, |t| {
        conclude(t, &outcome, &cancel);
        if outcome.is_ok() {
            t.text = Some(text);
        }
    });
    if outcome.is_ok() {
        shared.show();
    }
    outcome
}

/// Hash of a batch's entries, to recognise it when it is sent again.
fn entries_hash(entries: &[Entry]) -> String {
    to_hex(&Sha256::digest(
        serde_json::to_vec(entries).unwrap_or_default(),
    ))
}

/// Where an earlier attempt at this batch stopped, if it can be continued.
fn resumable(key: &str, remote: &Remote, entries: &[Entry], folder: &Path) -> Option<Partial> {
    let state = resume::load(key)?;
    if state.sender != remote.id {
        return None;
    }
    let sizes: Vec<u64> = entries.iter().filter(|e| !e.dir).map(|e| e.size).collect();
    if state.entries != entries_hash(entries)
        || state.root != folder
        || state.files_done > sizes.len()
    {
        resume::clear_for(&remote.id, key);
        return None;
    }
    let part = state.part.filter(|part| {
        let fits = fs::metadata(part)
            .is_ok_and(|m| state.files_done < sizes.len() && m.len() <= sizes[state.files_done]);
        if !fits {
            let _ = fs::remove_file(part);
        }
        fits
    });
    Some(Partial {
        files_done: state.files_done,
        folders: state
            .folders
            .into_iter()
            .map(|(k, v)| (path_key(&k), v))
            .collect(),
        saved: state.saved,
        file_hashes: state.file_hashes,
        file_paths: state.file_paths,
        part,
        current: None,
        quarantine_failed: false,
    })
}

/// Drop completed files that are gone or no longer match the hash we stored.
/// Old progress files lacking hashes/paths are cleared and started over cleanly.
fn settle_resume(
    key: &str,
    sender: &str,
    partial: &mut Partial,
    entries: &[Entry],
    cancel: &AtomicBool,
) -> Result<()> {
    if partial.file_paths.len() < partial.files_done
        || partial.file_hashes.len() < partial.files_done
    {
        resume::clear_for(sender, key);
        if let Some(part) = partial.part.take() {
            let _ = fs::remove_file(part);
        }
        *partial = Partial::default();
        return Ok(());
    }
    let files: Vec<&Entry> = entries.iter().filter(|e| !e.dir).collect();
    let mut ok = 0;
    while ok < partial.files_done && ok < files.len() {
        cancelled(cancel)?;
        let path = &partial.file_paths[ok];
        let hash = &partial.file_hashes[ok];
        let size_ok = fs::metadata(path).is_ok_and(|m| m.len() == files[ok].size);
        let hash_ok = if size_ok {
            hash_file(path, cancel)?.as_deref() == Some(hash.as_str())
        } else {
            false
        };
        if !hash_ok {
            break;
        }
        ok += 1;
    }
    if ok < partial.files_done {
        for path in &partial.file_paths[ok..] {
            let _ = fs::remove_file(path);
            partial.saved.retain(|saved| saved != path);
        }
        partial.files_done = ok;
        partial.file_hashes.truncate(ok);
        partial.file_paths.truncate(ok);
        if let Some(part) = partial.part.take() {
            let _ = fs::remove_file(part);
        }
    }
    Ok(())
}

fn needs_confirm(trusted: bool, total: u64) -> bool {
    !trusted || total > CONFIRM_BATCH
}

fn remaining_bytes(entries: &[Entry], files_done: usize, resume_offset: u64) -> u64 {
    let total: u64 = entries.iter().filter(|e| !e.dir).map(|e| e.size).sum();
    let already_saved: u64 = entries
        .iter()
        .filter(|e| !e.dir)
        .take(files_done)
        .map(|e| e.size)
        .sum();
    total.saturating_sub(already_saved.saturating_add(resume_offset))
}

fn hash_file(path: &Path, cancel: &AtomicBool) -> Result<Option<String>> {
    let Ok(mut file) = File::open(path) else {
        return Ok(None);
    };
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        cancelled(cancel)?;
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Ok(None),
        };
        hasher.update(&buf[..n]);
    }
    Ok(Some(to_hex(&hasher.finalize())))
}

#[allow(clippy::too_many_arguments)]
fn receive_files(
    mut ch: Secure,
    shared: &Shared,
    remote: &Remote,
    ip: IpAddr,
    entries: Vec<Entry>,
    key: Option<&str>,
    trusted: bool,
    folder: &Path,
) -> Result<()> {
    if let Err(e) = validate(&entries) {
        let _ = ch.send_json(&Reply::no(describe(e.as_ref())));
        return Err(e);
    }
    let items = summarize(&entries);
    let mut t = Transfer::new(false, &remote.about.name, ip.to_string());
    t.items = items.iter().map(|i| i.name.clone()).collect();
    t.files = entries.iter().filter(|e| !e.dir).count();
    t.total = entries.iter().map(|e| e.size).sum();
    t.stage = Stage::Waiting;
    let (files, total) = (t.files, t.total);
    let (id, cancel) = shared.add(t);
    let _watch = watch_cancel(ch.stream(), &cancel)?;
    let mut partial = Partial::default();
    let mut _busy = None;
    let mut resume_armed = false;
    let ask = needs_confirm(trusted, total);
    let outcome = (|| -> Result<()> {
        if ask {
            let (tx, rx) = mpsc::sync_channel(1);
            shared.requests.lock().unwrap().push(Request {
                id,
                peer: remote.about.name.clone(),
                peer_id: remote.id.clone(),
                platform: remote.about.platform,
                address: ip.to_string(),
                items,
                files,
                total,
                created: Instant::now(),
                decision: tx,
                text: None,
            });
            shared.show();
            let decision = await_decision(ch.stream(), &rx);
            shared.requests.lock().unwrap().retain(|r| r.id != id);
            shared.wake();
            match decision {
                Decision::Accepted { trust: true } => trust(
                    shared,
                    &remote.id,
                    &remote.about.name,
                    remote.about.platform,
                    &ip.to_string(),
                ),
                Decision::Accepted { trust: false } => {}
                Decision::SenderLeft => return Err(ended(Stage::Cancelled, "对方已取消发送")),
                Decision::Rejected => {
                    let _ = ch.send_json(&Reply::no("对方拒绝了接收"));
                    return Err(ended(Stage::Declined, "已拒绝"));
                }
                Decision::TimedOut => {
                    let _ = ch.send_json(&Reply::no("对方没有在两分钟内确认"));
                    return Err(ended(Stage::Declined, "超时未确认，已自动拒绝"));
                }
            }
        }
        cancelled(&cancel)?;
        if let Some(key) = key {
            match resume::try_busy(&remote.id, key) {
                Some(guard) => _busy = Some(guard),
                None => {
                    let _ = ch.send_json(&Reply::no("同一批文件正在接收"));
                    return Err(fail("同一批文件正在接收"));
                }
            }
            if let Some(mut loaded) = resumable(key, remote, &entries, folder) {
                settle_resume(key, &remote.id, &mut loaded, &entries, &cancel)?;
                partial = loaded;
            }
            resume_armed = true;
        }
        let resume_offset = partial
            .part
            .as_ref()
            .and_then(|part| fs::metadata(part).ok())
            .map_or(0, |m| m.len());
        let resume_at = if key.is_some() && (partial.files_done > 0 || partial.part.is_some()) {
            Some(ResumeAt {
                files: partial.files_done,
                offset: resume_offset,
            })
        } else {
            None
        };
        if let Err(e) = fs::create_dir_all(folder) {
            let _ = ch.send_json(&Reply::no("对方无法写入接收文件夹"));
            return Err(fail(format!("无法创建接收文件夹：{}", describe(&e))));
        }
        let remaining = remaining_bytes(&entries, partial.files_done, resume_offset);
        if let Some(free) = free_space(folder) {
            if free < remaining {
                let _ = ch.send_json(&Reply::no("对方磁盘空间不足"));
                return Err(fail("磁盘空间不足"));
            }
        }
        ch.send_json(&Reply::yes(resume_at))?;
        shared.update(id, |t| t.stage = Stage::Running);
        configure(ch.stream(), Duration::from_secs(30))?;
        receive_entries(&mut ch, shared, id, &cancel, folder, &entries, &mut partial)?;
        ch.send_json(&Receipt {
            ok: true,
            reason: String::new(),
        })?;
        Ok(())
    })();
    let kept = if resume_armed {
        key.is_some_and(|key| {
            keep_or_forget(
                key,
                &outcome,
                &cancel,
                remote,
                &entries,
                folder,
                &mut partial,
            )
        })
    } else {
        false
    };
    drop(_busy);
    let saved = partial.saved.clone();
    shared.update(id, |t| {
        t.saved = saved.clone();
        conclude(t, &outcome, &cancel);
        if t.stage == Stage::Failed {
            if kept {
                t.detail = format!("{}（已保留进度，对方重新发送时会接着传）", t.detail);
            } else if !saved.is_empty() {
                t.detail = format!("{}（已保存的部分可以打开）", t.detail);
            }
        } else if t.stage == Stage::Done && partial.quarantine_failed && t.detail.is_empty() {
            t.detail = "已保存，但没能标记文件来源，打开时系统可能少一次安全提示".into();
        }
    });
    match &outcome {
        Ok(()) => shared.event(Event::Received { id }),
        Err(e) if !e.is::<Ended>() && !cancel.load(Ordering::Relaxed) => {
            shared.event(Event::Failed { id })
        }
        Err(_) => {}
    }
    outcome
}

/// After a batch: keep what arrived when it broke off, so sending it again
/// continues from there; forget it once it is done, declined or cancelled
/// here. Returns whether something was kept.
fn keep_or_forget(
    key: &str,
    outcome: &Result<()>,
    cancel: &AtomicBool,
    remote: &Remote,
    entries: &[Entry],
    folder: &Path,
    partial: &mut Partial,
) -> bool {
    let ended = match outcome {
        Ok(()) => None,
        Err(e) => Some(e.downcast_ref::<Ended>()),
    };
    match ended {
        // The sender left before it was accepted: nothing changed.
        Some(Some(Ended(Stage::Cancelled, _))) if !cancel.load(Ordering::Relaxed) => false,
        Some(None) if !cancel.load(Ordering::Relaxed) => {
            let part = match partial.current.take() {
                Some(temp) => {
                    let dir = temp.path().parent().map(Path::to_path_buf);
                    match dir {
                        Some(dir) if temp.as_file().metadata().is_ok_and(|m| m.len() > 0) => {
                            let path = resume::part_path(&dir, key);
                            temp.persist(&path).ok().map(|_| path)
                        }
                        _ => None,
                    }
                }
                // Broke off before the kept part was reached.
                None => partial.part.take(),
            };
            if let Some(path) = &part {
                if !mark_received(path) {
                    partial.quarantine_failed = true;
                }
            }
            if partial.files_done == 0 && part.is_none() {
                resume::clear_for(&remote.id, key);
                return false;
            }
            resume::save(
                key,
                &resume::State {
                    sender: remote.id.clone(),
                    entries: entries_hash(entries),
                    root: folder.to_path_buf(),
                    files_done: partial.files_done,
                    folders: partial.folders.clone().into_iter().collect(),
                    saved: partial.saved.clone(),
                    file_hashes: partial.file_hashes.clone(),
                    file_paths: partial.file_paths.clone(),
                    part,
                },
            );
            true
        }
        _ => {
            resume::clear_for(&remote.id, key);
            false
        }
    }
}

/// How far a batch got: carried over from an earlier attempt, and kept if
/// this one breaks off too.
#[derive(Default)]
struct Partial {
    /// Files (not folders) saved, in list order.
    files_done: usize,
    folders: HashMap<String, PathBuf>,
    saved: Vec<PathBuf>,
    /// SHA-256 of each completed file, parallel to `file_paths`.
    file_hashes: Vec<String>,
    file_paths: Vec<PathBuf>,
    /// Part of the next file, kept from an earlier attempt.
    part: Option<PathBuf>,
    /// File being received.
    current: Option<tempfile::NamedTempFile>,
    quarantine_failed: bool,
}

fn receive_entries(
    ch: &mut Secure,
    shared: &Shared,
    id: u64,
    cancel: &AtomicBool,
    root: &Path,
    entries: &[Entry],
    partial: &mut Partial,
) -> Result<()> {
    // Top-level folders get a free name in the receive folder; everything
    // inside them lands in the new folder, so it cannot collide.
    let mut progress = Progress::new(shared, id);
    let mut files = 0;
    for e in entries {
        cancelled(cancel)?;
        let (top, rest) = match e.path.split_once('/') {
            Some((top, rest)) => (top, Some(rest)),
            None => (e.path.as_str(), None),
        };
        let top_nfc: String = top.nfc().collect();
        let top_key = path_key(top);
        if !e.dir {
            files += 1;
            if files <= partial.files_done {
                // Saved by an earlier attempt.
                progress.skip(e.size);
                progress.file_done();
                continue;
            }
        }
        if !e.dir && rest.is_none() {
            progress.file(&e.path);
            let (temp, hash) = receive_file(ch, e.size, root, partial, cancel, &mut progress)?;
            let saved = persist_free(temp, root, &top_nfc)?;
            partial.file_paths.push(saved.clone());
            partial.file_hashes.push(hash);
            partial.saved.push(saved);
            partial.files_done += 1;
            progress.file_done();
            continue;
        }
        let base = match partial.folders.get(&top_key) {
            Some(p) => p.clone(),
            None => {
                let p = claim_folder(root, &top_nfc)?;
                partial.saved.push(p.clone());
                partial.folders.insert(top_key, p.clone());
                p
            }
        };
        let dest = match rest {
            Some(r) => base.join(native(r)),
            None => base,
        };
        if e.dir {
            fs::create_dir_all(&dest)?;
            continue;
        }
        let parent = dest.parent().ok_or_else(|| fail("路径无效"))?;
        fs::create_dir_all(parent)?;
        progress.file(&e.path);
        let (temp, hash) = receive_file(ch, e.size, parent, partial, cancel, &mut progress)?;
        temp.persist_noclobber(&dest).map_err(|e| e.error)?;
        partial.file_paths.push(dest.clone());
        partial.file_hashes.push(hash);
        partial.files_done += 1;
        progress.file_done();
    }
    progress.publish();
    Ok(())
}

/// Receive one file, continuing the part kept from an earlier attempt when
/// there is one. While it arrives it is `partial.current`, so that a break
/// can keep it.
fn receive_file(
    ch: &mut Secure,
    size: u64,
    dir: &Path,
    partial: &mut Partial,
    cancel: &AtomicBool,
    progress: &mut Progress,
) -> Result<(tempfile::NamedTempFile, String)> {
    let mut hash = Sha256::new();
    let mut done = 0;
    let temp = match partial.part.take() {
        Some(part) => {
            let mut file = fs::OpenOptions::new().read(true).append(true).open(&part)?;
            // Append mode may leave the read cursor at the end on Windows.
            // Hash from the first byte or the resumed file will not match.
            file.seek(SeekFrom::Start(0))?;
            done = io::copy(&mut io::BufReader::with_capacity(CHUNK, &mut file), &mut hash)?;
            progress.skip(done);
            tempfile::NamedTempFile::from_parts(file, tempfile::TempPath::try_from_path(part)?)
        }
        None => tempfile::Builder::new()
            .prefix(".lantransfer-")
            .tempfile_in(dir)?,
    };
    let temp = partial.current.insert(temp);
    let mut corrupt = false;
    let mut digest = None;
    let outcome = (|| -> Result<()> {
        while done < size {
            cancelled(cancel)?;
            let data = ch.recv()?;
            if data.is_empty() || data.len() as u64 > size - done {
                corrupt = true;
                return Err(fail("文件长度异常"));
            }
            temp.write_all(data)?;
            hash.update(data);
            done += data.len() as u64;
            progress.add(data.len());
        }
        cancelled(cancel)?;
        let sum = hash.finalize();
        if done != size || ch.recv()? != sum.as_slice() {
            corrupt = true;
            return Err(fail("文件校验失败：内容在传输中损坏"));
        }
        digest = Some(sum);
        Ok(())
    })();
    if corrupt {
        // Data that failed its check cannot be continued.
        let _ = temp.as_file().set_len(0);
    }
    outcome?;
    let temp = partial.current.take().expect("set above");
    if !mark_received(temp.path()) {
        partial.quarantine_failed = true;
    }
    Ok((
        temp,
        to_hex(digest.expect("hash stored on success").as_slice()),
    ))
}

/// Mark a received file as coming from another computer, as browsers do
/// with downloads: Gatekeeper / SmartScreen then check programs before they
/// first run, and Office opens documents in Protected View.
fn mark_received(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let value = format!("0081;{secs:08x};邻传;");
        if let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
            // SAFETY: NUL-terminated path and name; the value outlives the call.
            unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    c"com.apple.quarantine".as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                ) == 0
            }
        } else {
            false
        }
    }
    #[cfg(windows)]
    {
        // Internet zone, as for downloads. Ignored on non-NTFS drives.
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n").is_ok()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        true
    }
}

/// Save a received top-level file under its name, or "name (2)" and so on
/// when that is taken. Never overwrites.
fn persist_free(mut temp: tempfile::NamedTempFile, root: &Path, name: &str) -> Result<PathBuf> {
    for n in 1..=9999 {
        let candidate = if n == 1 {
            name.to_owned()
        } else {
            numbered(name, n, false)
        };
        let dest = root.join(&candidate);
        match temp.persist_noclobber(&dest) {
            Ok(_) => return Ok(dest),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => temp = e.file,
            Err(e) => return Err(e.error.into()),
        }
    }
    Err(fail("同名文件过多"))
}

/// Create a new top-level folder, numbered when the name is taken.
fn claim_folder(root: &Path, name: &str) -> Result<PathBuf> {
    for n in 1..=9999 {
        let candidate = if n == 1 {
            name.to_owned()
        } else {
            numbered(name, n, true)
        };
        let dest = root.join(&candidate);
        match fs::create_dir(&dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(fail("同名文件夹过多"))
}

// ───────────────────────────── sending ─────────────────────────────

/// Names a batch for resuming: the same files, unchanged since, give the
/// same key.
fn batch_key(sources: &[Source]) -> String {
    let mut hash = Sha256::new();
    for s in sources {
        hash.update(s.entry.path.as_bytes());
        hash.update([0, s.entry.dir as u8]);
        hash.update(s.entry.size.to_le_bytes());
        let modified = fs::metadata(&s.path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        hash.update(modified.to_le_bytes());
    }
    to_hex(&hash.finalize()[..16])
}

pub enum Payload {
    Files(Vec<PathBuf>),
    Text(String),
}

/// Where to send: a discovered device (with its expected identity) or an
/// address typed in by hand (empty `id`).
#[derive(Clone, Debug)]
pub struct Target {
    pub address: SocketAddr,
    pub id: String,
    pub name: String,
}

/// Start sending in the background; returns the transfer's ID.
pub fn send(shared: Arc<Shared>, target: Target, payload: Payload) -> u64 {
    let mut t = Transfer::new(true, &target.name, target.address.ip().to_string());
    t.target = Some((target.address, target.id.clone()));
    match &payload {
        Payload::Files(paths) => {
            t.sources = paths.clone();
            t.items = paths
                .iter()
                .map(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect();
            t.stage = Stage::Preparing;
        }
        Payload::Text(text) => {
            t.text = Some(text.clone());
            t.total = text.len() as u64;
        }
    }
    let (id, cancel) = shared.add(t);
    std::thread::spawn(move || {
        let outcome = send_batch(&shared, id, &cancel, &target, payload);
        shared.update(id, |t| conclude(t, &outcome, &cancel));
        match &outcome {
            Ok(()) => shared.event(Event::Sent { id }),
            Err(e) if !e.is::<Ended>() && !cancel.load(Ordering::Relaxed) => {
                shared.event(Event::Failed { id })
            }
            Err(_) => {}
        }
    });
    id
}

/// Wait until bytes arrive on `stream` (or EOF/error) while polling `cancel`,
/// because on Windows `shutdown()` from another thread does not reliably wake
/// a blocking `recv()` with a long timeout.
fn wait_for_reply(stream: &TcpStream, cancel: &AtomicBool, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    loop {
        cancelled(cancel)?;
        if start.elapsed() >= timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out").into());
        }
        match stream.peek(&mut [0; 1]) {
            Ok(_) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn send_batch(
    shared: &Arc<Shared>,
    id: u64,
    cancel: &Arc<AtomicBool>,
    target: &Target,
    payload: Payload,
) -> Result<()> {
    let (offer, sources) = match payload {
        Payload::Text(text) => {
            if text.trim().is_empty() {
                return Err(fail("请输入要发送的文字"));
            }
            if text.len() > MAX_TEXT {
                return Err(fail("文字过长，一次最多发送 256 KB"));
            }
            (Offer::Text { text }, vec![])
        }
        Payload::Files(paths) => {
            let (sources, skipped) = scan(&paths, cancel)?;
            let items = sources
                .iter()
                .filter(|s| !s.entry.path.contains('/'))
                .map(|s| s.entry.path.clone())
                .collect();
            let files = sources.iter().filter(|s| !s.entry.dir).count();
            let total = sources.iter().map(|s| s.entry.size).sum();
            shared.update(id, |t| {
                t.items = items;
                t.files = files;
                t.total = total;
                if skipped > 0 {
                    t.detail = format!("已跳过 {skipped} 个无法发送的项目（快捷方式或特殊文件名）");
                }
            });
            let entries = sources.iter().map(|s| s.entry.clone()).collect();
            let resume = batch_key(&sources);
            (Offer::Files { entries, resume }, sources)
        }
    };
    cancelled(cancel)?;
    shared.update(id, |t| t.stage = Stage::Connecting);
    let stream = TcpStream::connect_timeout(&target.address, Duration::from_secs(5))?;
    configure(&stream, Duration::from_secs(15))?;
    let _watch = watch_cancel(&stream, cancel)?;
    let (mut ch, remote) = wire::connect(stream, &shared.identity, &about(shared))?;
    let expected_id = if !target.id.is_empty() {
        target.id.clone()
    } else {
        shared.pinned_id(target.address.ip())
    };
    if !expected_id.is_empty() && remote.id != expected_id {
        return Err(fail("对方的设备身份与列表中的不一致，为安全起见已停止发送"));
    }
    shared.pin_address(target.address.ip(), &remote.id);
    remember(shared, &remote, target.address.ip());
    shared.update(id, |t| {
        t.peer = remote.about.name.clone();
        t.target = Some((target.address, remote.id.clone()));
        t.stage = Stage::Waiting;
    });
    ch.send_json(&offer)?;
    // The receiver may take up to CONSENT_TIMEOUT to answer.
    wait_for_reply(
        ch.stream(),
        cancel,
        CONSENT_TIMEOUT + Duration::from_secs(15),
    )?;
    ch.stream().set_read_timeout(Some(Duration::from_secs(15)))?;
    let reply: Reply = ch.recv_json(64 * 1024)?;
    if !reply.accept {
        let reason = if reply.reason.is_empty() {
            "对方拒绝了接收".to_owned()
        } else {
            wire::clean_name(&reply.reason)
        };
        return Err(ended(Stage::Declined, reason));
    }
    if sources.is_empty() {
        return Ok(());
    }
    let files = sources.iter().filter(|s| !s.entry.dir).count();
    let at = reply.resume.unwrap_or(ResumeAt {
        files: 0,
        offset: 0,
    });
    let next = sources.iter().filter(|s| !s.entry.dir).nth(at.files);
    if at.files > files || next.map_or(at.offset > 0, |s| at.offset > s.entry.size) {
        return Err(fail("对方要求的续传位置无效"));
    }
    configure(ch.stream(), Duration::from_secs(30))?;
    shared.update(id, |t| t.stage = Stage::Running);
    let mut progress = Progress::new(shared, id);
    let mut buf = vec![0; CHUNK];
    for (i, s) in sources.iter().filter(|s| !s.entry.dir).enumerate() {
        cancelled(cancel)?;
        if i < at.files {
            // The receiver kept it from an earlier attempt.
            progress.skip(s.entry.size);
            progress.file_done();
            continue;
        }
        progress.file(&s.entry.path);
        let changed = || {
            fail(format!(
                "「{}」在发送期间被修改或删除，请重新发送",
                s.entry.path.rsplit('/').next().unwrap_or_default()
            ))
        };
        let mut file = File::open(&s.path).map_err(|_| changed())?;
        let meta = file.metadata()?;
        if meta.len() != s.entry.size
            || s.modified.is_some_and(|t| meta.modified().ok() != Some(t))
            || s.file_id
                .is_some_and(|id| file_identity_from_file(&file, &meta) != Some(id))
        {
            return Err(changed());
        }
        let mut hash = Sha256::new();
        let mut left = s.entry.size;
        if i == at.files && at.offset > 0 {
            // The receiver has the start of this file; it still gets the
            // hash of all of it.
            let copied = io::copy(
                &mut io::BufReader::with_capacity(CHUNK, (&mut file).take(at.offset)),
                &mut hash,
            )?;
            if copied != at.offset {
                return Err(changed());
            }
            left -= at.offset;
            progress.skip(at.offset);
        }
        while left > 0 {
            cancelled(cancel)?;
            let want = (left as usize).min(CHUNK);
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                return Err(changed());
            }
            ch.send(&buf[..n])?;
            hash.update(&buf[..n]);
            left -= n as u64;
            progress.add(n);
        }
        ch.send(&hash.finalize())?;
        progress.file_done();
    }
    progress.publish();
    // The receiver answers after saving the last file.
    ch.stream()
        .set_read_timeout(Some(Duration::from_secs(120)))?;
    let receipt: Receipt = ch.recv_json(64 * 1024)?;
    if !receipt.ok {
        return Err(fail(wire::clean_name(&receipt.reason)));
    }
    Ok(())
}

/// IPv4 addresses of this computer, private networks first.
pub fn local_addresses() -> Vec<Ipv4Addr> {
    let mut list: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|x| match x.addr {
            if_addrs::IfAddr::V4(v) if !v.ip.is_loopback() && !v.ip.is_link_local() => Some(v.ip),
            _ => None,
        })
        .collect();
    list.sort_by_key(|ip| (!ip.is_private(), *ip));
    list.dedup();
    list
}

pub fn parse_address(text: &str) -> std::result::Result<SocketAddr, String> {
    let text = text.trim();
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, PORT));
    }
    text.parse()
        .map_err(|_| "请输入有效的 IP 地址，例如 192.168.1.20".into())
}

/// Bytes free on the volume that holds `path`, when the OS will say.
fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                dir: *const u16,
                free_to_caller: *mut u64,
                total: *mut u64,
                total_free: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free = 0u64;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
pub struct TestEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One test at a time. Background threads write settings and resume files
/// into the process-wide config directory.
#[cfg(test)]
pub fn test_env() -> TestEnv {
    let guard = TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = std::env::temp_dir().join(format!("lan-transfer-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    std::env::set_var("LAN_TRANSFER_CONFIG_DIR", &dir);
    TestEnv { _guard: guard }
}

#[cfg(test)]
#[path = "../tests/support/network_cases.rs"]
mod tests;
