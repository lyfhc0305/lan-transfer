use super::*;
use std::{net::UdpSocket, sync::Once, thread};

/// Settings writes (trusting a device) go to a throw-away directory.
fn isolate_config() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("lan-transfer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("LAN_TRANSFER_CONFIG_DIR", dir);
    });
}

fn shared(folder: &Path) -> Arc<Shared> {
    isolate_config();
    Shared::new(
        Settings {
            folder: folder.into(),
            name: "测试电脑".into(),
            ..Settings::default()
        },
        eframe::egui::Context::default(),
    )
}

/// A receiver that trusts `sender`, so nothing needs to be confirmed.
fn trusting(folder: &Path, sender: &Shared) -> Arc<Shared> {
    let s = shared(folder);
    s.settings.lock().unwrap().trusted.push(TrustedDevice {
        id: sender.id(),
        name: "发送方".into(),
        platform: Platform::Mac,
        address: String::new(),
    });
    s
}

fn one_server(s: Arc<Shared>) -> (SocketAddr, thread::JoinHandle<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || handle(listener.accept().unwrap().0, &s).is_ok());
    (addr, handle)
}

fn wait_for(mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn target(addr: SocketAddr) -> Target {
    Target {
        address: addr,
        id: String::new(),
        name: "对方".into(),
    }
}

fn start(s: &Arc<Shared>, addr: SocketAddr, payload: Payload) -> u64 {
    send(s.clone(), target(addr), payload)
}

fn finish(s: &Shared, id: u64) -> Transfer {
    wait_for(|| s.transfer(id).unwrap().stage.finished());
    s.transfer(id).unwrap()
}

fn send_now(s: &Arc<Shared>, addr: SocketAddr, payload: Payload) -> Transfer {
    let id = start(s, addr, payload);
    finish(s, id)
}

fn files(paths: &[&Path]) -> Payload {
    Payload::Files(paths.iter().map(|p| p.to_path_buf()).collect())
}

fn data(size: usize) -> Vec<u8> {
    (0..size).map(|x| (x % 251) as u8).collect()
}

fn tree(dir: &Path) -> Vec<String> {
    let mut out = vec![];
    fn go(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if p.is_dir() {
                out.push(format!("{rel}/"));
                go(base, &p, out);
            } else {
                out.push(rel);
            }
        }
    }
    if dir.exists() {
        go(dir, dir, &mut out);
    }
    out.sort();
    out
}

#[test]
fn files_and_folders_arrive_intact_in_one_batch() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(src.join("相册/2024")).unwrap();
    fs::create_dir_all(src.join("相册/空文件夹")).unwrap();
    fs::write(src.join("相册/2024/a.jpg"), data(70_000)).unwrap();
    fs::write(src.join("相册/.DS_Store"), b"junk").unwrap();
    fs::write(src.join("中文 文件.txt"), data(1234)).unwrap();
    fs::write(src.join("empty.bin"), b"").unwrap();
    fs::write(src.join("large.bin"), data(9 * 1024 * 1024 + 7)).unwrap();
    let dest = dir.path().join("received");
    let sender = shared(&src);
    let receiver = trusting(&dest, &sender);
    let (addr, h) = one_server(receiver.clone());
    let t = send_now(
        &sender,
        addr,
        files(&[
            &src.join("中文 文件.txt"),
            &src.join("empty.bin"),
            &src.join("large.bin"),
            &src.join("相册"),
        ]),
    );
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    assert_eq!((t.files, t.files_done), (4, 4));
    assert_eq!(t.items.len(), 4);
    assert!(
        receiver.requests.lock().unwrap().is_empty(),
        "trusted: no prompt"
    );
    assert_eq!(
        tree(&dest),
        [
            "empty.bin",
            "large.bin",
            "中文 文件.txt",
            "相册/",
            "相册/2024/",
            "相册/2024/a.jpg",
            "相册/空文件夹/"
        ]
    );
    for name in ["中文 文件.txt", "empty.bin", "large.bin", "相册/2024/a.jpg"] {
        assert_eq!(
            fs::read(dest.join(name)).unwrap(),
            fs::read(src.join(name)).unwrap()
        );
    }
    let r = receiver.transfers.lock().unwrap()[0].clone();
    assert_eq!(r.stage, Stage::Done);
    assert_eq!(r.saved.len(), 4);
    assert_eq!(r.peer, "测试电脑");
}

#[test]
fn untrusted_sender_is_asked_once_and_can_be_trusted() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    let names = ["a.txt", "b.txt", "c.txt"];
    for n in names {
        fs::write(dir.path().join(n), n.as_bytes()).unwrap();
    }
    let paths: Vec<PathBuf> = names.iter().map(|n| dir.path().join(n)).collect();
    let sender = shared(dir.path());
    let receiver = shared(&dest);
    let (addr, h) = one_server(receiver.clone());
    let id = start(&sender, addr, Payload::Files(paths.clone()));
    wait_for(|| !receiver.requests.lock().unwrap().is_empty());
    {
        let requests = receiver.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "one request for the whole batch");
        let r = &requests[0];
        assert_eq!((r.files, r.total, r.items.len()), (3, 15, 3));
        assert_eq!(r.peer_id, sender.id());
        assert_eq!(sender.transfer(id).unwrap().stage, Stage::Waiting);
        r.decision
            .send(Answer {
                accept: true,
                trust: true,
            })
            .unwrap();
    }
    assert_eq!(finish(&sender, id).stage, Stage::Done);
    assert!(h.join().unwrap());
    assert!(receiver.settings.lock().unwrap().is_trusted(&sender.id()));
    // Trusted now: the next batch arrives without a prompt, renamed.
    let (addr, h) = one_server(receiver.clone());
    let t = send_now(&sender, addr, Payload::Files(paths));
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    assert_eq!(
        tree(&dest),
        [
            "a (2).txt",
            "a.txt",
            "b (2).txt",
            "b.txt",
            "c (2).txt",
            "c.txt"
        ]
    );
}

#[test]
fn declining_stops_the_whole_batch() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    fs::write(dir.path().join("x.txt"), b"x").unwrap();
    fs::write(dir.path().join("y.txt"), b"y").unwrap();
    let sender = shared(dir.path());
    let receiver = shared(&dest);
    let (addr, h) = one_server(receiver.clone());
    let id = start(
        &sender,
        addr,
        files(&[&dir.path().join("x.txt"), &dir.path().join("y.txt")]),
    );
    wait_for(|| !receiver.requests.lock().unwrap().is_empty());
    receiver.requests.lock().unwrap()[0]
        .decision
        .send(Answer {
            accept: false,
            trust: false,
        })
        .unwrap();
    let t = finish(&sender, id);
    assert_eq!(t.stage, Stage::Declined);
    assert!(t.detail.contains("拒绝"), "{}", t.detail);
    assert!(!h.join().unwrap());
    assert!(tree(&dest).is_empty());
    let r = receiver.transfers.lock().unwrap()[0].clone();
    assert_eq!((r.stage, r.detail.as_str()), (Stage::Declined, "已拒绝"));
    assert!(!receiver.settings.lock().unwrap().is_trusted(&sender.id()));
}

#[test]
fn existing_names_are_never_overwritten() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    fs::create_dir_all(dest.join("资料")).unwrap();
    fs::write(dest.join("file.txt"), b"original").unwrap();
    fs::write(dest.join("资料/old.txt"), b"old").unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(src.join("资料")).unwrap();
    fs::write(src.join("file.txt"), b"new").unwrap();
    fs::write(src.join("资料/new.txt"), b"new").unwrap();
    let sender = shared(&src);
    let receiver = trusting(&dest, &sender);
    let (addr, h) = one_server(receiver);
    let t = send_now(
        &sender,
        addr,
        files(&[&src.join("file.txt"), &src.join("资料")]),
    );
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    assert_eq!(
        tree(&dest),
        [
            "file (2).txt",
            "file.txt",
            "资料 (2)/",
            "资料 (2)/new.txt",
            "资料/",
            "资料/old.txt"
        ]
    );
    assert_eq!(fs::read(dest.join("file.txt")).unwrap(), b"original");
}

#[test]
fn text_is_delivered_without_files() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    let sender = shared(dir.path());
    let receiver = shared(&dest);
    let (addr, h) = one_server(receiver.clone());
    let text = "会议链接 https://example.com/room?id=42\n第二行";
    let id = start(&sender, addr, Payload::Text(text.into()));
    wait_for(|| !receiver.requests.lock().unwrap().is_empty());
    assert!(receiver.messages.lock().unwrap().is_empty());
    receiver.requests.lock().unwrap()[0]
        .decision
        .send(Answer {
            accept: true,
            trust: false,
        })
        .unwrap();
    let t = finish(&sender, id);
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    let messages = receiver.messages.lock().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text, text);
    assert_eq!(messages[0].peer, "测试电脑");
    drop(messages);
    assert!(!dest.exists());
    // Empty text never leaves the sender.
    let (addr, _h) = one_server(receiver.clone());
    let t = send_now(&sender, addr, Payload::Text("  \n ".into()));
    assert_eq!(t.stage, Stage::Failed);
}

#[test]
fn paused_or_trusted_only_receivers_decline_with_a_reason() {
    let _env = super::test_env();
    for (paused, reason) in [(true, "关闭接收"), (false, "已信任")] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("recv");
        let receiver = shared(&dest);
        {
            let mut s = receiver.settings.lock().unwrap();
            if paused {
                s.receive = false;
            } else {
                s.trusted_only = true;
            }
        }
        fs::write(dir.path().join("f"), b"secret").unwrap();
        let (addr, h) = one_server(receiver.clone());
        let t = send_now(&shared(dir.path()), addr, files(&[&dir.path().join("f")]));
        assert_eq!(t.stage, Stage::Declined);
        assert!(t.detail.contains(reason), "{}", t.detail);
        assert!(h.join().unwrap());
        assert!(!dest.exists());
        assert!(receiver.requests.lock().unwrap().is_empty());
    }
}

#[test]
fn sender_cancel_while_waiting_withdraws_the_request() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let receiver = shared(&dir.path().join("recv"));
    let sender = shared(dir.path());
    fs::write(dir.path().join("file"), b"data").unwrap();
    let (addr, h) = one_server(receiver.clone());
    let id = start(&sender, addr, files(&[&dir.path().join("file")]));
    wait_for(|| !receiver.requests.lock().unwrap().is_empty());
    let started = Instant::now();
    sender
        .transfer(id)
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    assert_eq!(finish(&sender, id).stage, Stage::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(2));
    // The receiver notices and withdraws its dialog instead of leaving it
    // on screen until the timeout.
    wait_for(|| receiver.requests.lock().unwrap().is_empty());
    assert!(!h.join().unwrap());
    let r = receiver.transfers.lock().unwrap()[0].clone();
    assert_eq!(r.stage, Stage::Cancelled);
    assert!(r.detail.contains("对方已取消"), "{}", r.detail);
}

#[test]
fn receiver_cancel_stops_the_sender_and_removes_partial_files() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    let src = dir.path().join("big.bin");
    fs::write(&src, data(64 * 1024 * 1024)).unwrap();
    let sender = shared(dir.path());
    let receiver = trusting(&dest, &sender);
    let (addr, h) = one_server(receiver.clone());
    let id = start(&sender, addr, files(&[&src]));
    wait_for(|| {
        receiver
            .transfers
            .lock()
            .unwrap()
            .first()
            .is_some_and(|t| t.stage == Stage::Running)
    });
    receiver.transfers.lock().unwrap()[0]
        .cancel
        .store(true, Ordering::Relaxed);
    assert!(!h.join().unwrap());
    let t = finish(&sender, id);
    assert_eq!(t.stage, Stage::Failed);
    assert_eq!(
        receiver.transfers.lock().unwrap()[0].stage,
        Stage::Cancelled
    );
    assert!(tree(&dest).is_empty(), "{:?}", tree(&dest));
}

#[test]
fn a_batch_that_broke_off_continues_where_it_stopped() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    let (small, big) = (dir.path().join("a.txt"), dir.path().join("big.bin"));
    fs::write(&small, b"hello").unwrap();
    fs::write(&big, data(64 * 1024 * 1024)).unwrap();
    let sender = shared(dir.path());
    let receiver = trusting(&dest, &sender);
    let (addr, h) = one_server(receiver.clone());
    // The sender goes away in the middle of the big file.
    let id = start(&sender, addr, files(&[&small, &big]));
    wait_for(|| {
        receiver
            .transfers
            .lock()
            .unwrap()
            .first()
            .is_some_and(|t| t.done > 8 * 1024 * 1024)
    });
    sender
        .transfer(id)
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    assert!(!h.join().unwrap());
    let first = receiver.transfers.lock().unwrap()[0].clone();
    assert_eq!(first.stage, Stage::Failed);
    assert!(first.detail.contains("已保留进度"), "{}", first.detail);
    let parts: Vec<String> = tree(&dest)
        .into_iter()
        .filter(|n| n.ends_with(".part"))
        .collect();
    assert_eq!(parts.len(), 1, "{:?}", tree(&dest));

    // Sending the same files again finishes them without starting over:
    // a.txt is not received a second time and the part is used up.
    let (addr, h) = one_server(receiver.clone());
    let t = send_now(&sender, addr, files(&[&small, &big]));
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    assert_eq!(tree(&dest), ["a.txt", "big.bin"]);
    assert_eq!(
        fs::read(dest.join("big.bin")).unwrap(),
        fs::read(&big).unwrap()
    );
    let second = receiver.transfers.lock().unwrap()[1].clone();
    assert_eq!(second.saved, [dest.join("a.txt"), dest.join("big.bin")]);

    // An edited file gives the batch a new name, so it is not continued.
    let key = || {
        batch_key(
            &scan(std::slice::from_ref(&small), &AtomicBool::new(false))
                .unwrap()
                .0,
        )
    };
    let before = key();
    thread::sleep(Duration::from_millis(20));
    fs::write(&small, b"HELLO").unwrap();
    assert_ne!(key(), before);
}

#[test]
fn a_changed_identity_stops_sending() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("f"), b"x").unwrap();
    let sender = shared(dir.path());
    let receiver = trusting(&dir.path().join("recv"), &sender);
    let (addr, _h) = one_server(receiver);
    let mut t = target(addr);
    t.id = Identity::generate().id();
    let id = send(sender.clone(), t, files(&[&dir.path().join("f")]));
    let t = finish(&sender, id);
    assert_eq!(t.stage, Stage::Failed);
    assert!(t.detail.contains("设备身份"), "{}", t.detail);
}

#[test]
fn another_program_on_the_port_is_reported_as_incompatible() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("f"), b"x").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let _ = s.write_all(&[7; 32]);
        thread::sleep(Duration::from_millis(500));
    });
    let t = send_now(&shared(dir.path()), addr, files(&[&dir.path().join("f")]));
    assert_eq!(t.stage, Stage::Failed);
    assert!(t.detail.contains("版本"), "{}", t.detail);
}

#[test]
fn finished_transfers_are_kept_for_the_next_run() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let before = shared(dir.path());
    let mut t = Transfer::new(true, "对方", "10.0.0.2");
    t.items = vec!["报告.pdf".into()];
    t.sources = vec![dir.path().join("报告.pdf")];
    t.target = Some(("10.0.0.2:45873".parse().unwrap(), "abcd".into()));
    t.when = std::time::SystemTime::now() - Duration::from_secs(7200);
    let (id, _) = before.add(t);
    let running = before.add(Transfer::new(false, "对方", "10.0.0.2")).0;
    before.update(id, |t| t.stage = Stage::Declined);

    let after = shared(dir.path());
    after.load_history();
    let t = after.transfer(id).expect("kept");
    assert_eq!(
        (t.stage, t.title()),
        (Stage::Declined, "报告.pdf".to_owned())
    );
    assert_eq!(t.target.unwrap().1, "abcd");
    assert_eq!(ago(t.when), "2 小时前");
    assert!(
        after.transfer(running).is_none(),
        "unfinished ones are not kept"
    );
    // Clearing the list is kept too.
    after.transfers.lock().unwrap().clear();
    after.save_history();
    let again = shared(dir.path());
    again.load_history();
    assert!(again.transfer(id).is_none());
}

#[test]
fn slow_or_greedy_connections_cannot_hold_the_receiver() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let s = shared(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || serve_with(listener, s, Duration::from_millis(800)));
    // One address holds at most MAX_PER_ADDRESS connections; the next one
    // is closed at once.
    let held: Vec<TcpStream> = (0..MAX_PER_ADDRESS)
        .map(|_| TcpStream::connect(addr).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(100));
    let mut extra = TcpStream::connect(addr).unwrap();
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let start = Instant::now();
    assert!(matches!(extra.read(&mut [0; 8]), Ok(0) | Err(_)));
    assert!(start.elapsed() < Duration::from_millis(700));
    // A connection that trickles its greeting is closed at the deadline,
    // although each byte arrives well within the read timeout.
    let mut slow = held.into_iter().next().unwrap();
    slow.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let start = Instant::now();
    let mut closed = false;
    for b in b"LANT/2\r" {
        if slow.write_all(&[*b]).is_err() {
            closed = true;
            break;
        }
        match slow.read(&mut [0; 8]) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(_) => {}
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            }
            Err(_) => {
                closed = true;
                break;
            }
        }
    }
    assert!(closed, "the trickling connection was not closed");
    assert!(start.elapsed() < Duration::from_millis(1600));
}

/// Connect like a sender and hand over the raw offer.
fn raw_client(addr: SocketAddr, entries: Vec<Entry>) -> Secure {
    let stream = TcpStream::connect(addr).unwrap();
    configure(&stream, Duration::from_secs(5)).unwrap();
    let me = About {
        name: "攻击者".into(),
        platform: Platform::Other,
    };
    let (mut ch, _) = wire::connect(stream, &Identity::generate(), &me).unwrap();
    ch.send_json(&Offer::Files {
        entries,
        resume: String::new(),
    })
    .unwrap();
    ch
}

fn file(path: &str, size: u64) -> Entry {
    Entry {
        path: path.into(),
        size,
        dir: false,
    }
}

#[test]
fn unsafe_requests_are_refused_before_touching_the_disk() {
    let _env = super::test_env();
    let cases: Vec<Vec<Entry>> = vec![
        vec![file("../escape.txt", 1)],
        vec![file("a/../../escape.txt", 1)],
        vec![file("/etc/passwd", 1)],
        vec![file("C:evil.txt", 1)],
        vec![file("folder\\evil.txt", 1)],
        vec![file("CON.txt", 1)],
        vec![file("safe.txt\u{202e}gpj.exe", 1)],
        vec![file("a.txt", 1), file("A.TXT", 1)],
        vec![file("a", 1), file("a/b.txt", 1)],
        vec![file("huge.bin", 101 * 1024 * 1024 * 1024)],
        vec![],
    ];
    for entries in cases {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("recv");
        let (addr, h) = one_server(shared(&dest));
        let shown = format!("{entries:?}");
        let mut ch = raw_client(addr, entries);
        let reply: Reply = ch.recv_json(4096).unwrap();
        assert!(!reply.accept, "{shown}");
        assert!(!h.join().unwrap(), "{shown}");
        assert!(!dest.exists(), "{shown}");
        assert!(!dir.path().join("escape.txt").exists());
    }
}

#[test]
fn broken_uploads_leave_no_partial_files() {
    let _env = super::test_env();
    for mode in ["partial", "hash", "long", "cancel", "garbage"] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("recv");
        let receiver = shared(&dest);
        let (addr, h) = one_server(receiver.clone());
        let mut ch = raw_client(addr, vec![file("f.bin", 4)]);
        wait_for(|| !receiver.requests.lock().unwrap().is_empty());
        receiver.requests.lock().unwrap()[0]
            .decision
            .send(Answer {
                accept: true,
                trust: false,
            })
            .unwrap();
        let reply: Reply = ch.recv_json(4096).unwrap();
        assert!(reply.accept);
        match mode {
            "partial" => ch.send(b"ab").unwrap(),
            "hash" => {
                ch.send(b"data").unwrap();
                ch.send(&[0; 32]).unwrap();
            }
            "long" => ch.send(b"too long").unwrap(),
            "cancel" => {
                ch.send(b"da").unwrap();
                wait_for(|| receiver.transfers.lock().unwrap()[0].stage == Stage::Running);
                receiver.transfers.lock().unwrap()[0]
                    .cancel
                    .store(true, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(300));
            }
            "garbage" => {
                ch.stream()
                    .try_clone()
                    .unwrap()
                    .write_all(&[0, 40])
                    .unwrap();
                ch.stream()
                    .try_clone()
                    .unwrap()
                    .write_all(&[1; 40])
                    .unwrap();
            }
            _ => unreachable!(),
        }
        drop(ch);
        assert!(!h.join().unwrap(), "{mode}");
        assert!(
            tree(&dest).is_empty(),
            "left a partial file: {mode}: {:?}",
            tree(&dest)
        );
        let r = receiver.transfers.lock().unwrap()[0].clone();
        assert!(r.stage.finished() && r.stage != Stage::Done, "{mode}");
    }
}

#[test]
fn folders_skip_links_and_system_files() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("项目");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
    fs::write(root.join(".gitignore"), b"target").unwrap();
    fs::write(root.join("Thumbs.db"), b"").unwrap();
    fs::write(root.join("._main.rs"), b"").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.path(), root.join("loop")).unwrap();
    #[cfg(unix)]
    fs::write(root.join("a:b.txt"), b"").unwrap();
    let (list, skipped) = scan(std::slice::from_ref(&root), &AtomicBool::new(false)).unwrap();
    let paths: Vec<_> = list.iter().map(|s| s.entry.path.as_str()).collect();
    assert_eq!(
        paths,
        ["项目", "项目/.gitignore", "项目/src", "项目/src/main.rs"]
    );
    assert_eq!(skipped, if cfg!(unix) { 2 } else { 0 });
    // Two picked items with the same name are both sent.
    let other = dir.path().join("other");
    fs::create_dir_all(other.join("项目")).unwrap();
    let (list, _) = scan(&[root, other.join("项目")], &AtomicBool::new(false)).unwrap();
    assert!(list.iter().any(|s| s.entry.path == "项目 (2)"));
}

#[test]
fn names_and_summaries() {
    let _env = super::test_env();
    assert_eq!(numbered("报告.pdf", 2, false), "报告 (2).pdf");
    assert_eq!(numbered("照片", 3, true), "照片 (3)");
    assert_eq!(numbered(".bashrc", 2, false), ".bashrc (2)");
    assert_eq!(numbered("v1.0", 2, true), "v1.0 (2)");
    let items = summarize(&[
        Entry {
            path: "相册".into(),
            size: 0,
            dir: true,
        },
        file("相册/a.jpg", 10),
        file("相册/b/c.jpg", 5),
        file("readme.md", 3),
    ]);
    assert_eq!(items.len(), 2);
    assert!(items[0].dir && items[0].size == 15 && items[0].files == 2);
    assert!(!items[1].dir && items[1].size == 3 && items[1].files == 1);
    assert!(safe_name("正常 文件.txt") && !safe_name("aux") && !safe_name("com1.txt"));
    assert!(!safe_name("..") && !safe_name("x.") && !safe_name("a|b"));
}

#[test]
fn old_settings_get_a_new_identity_and_keep_the_rest() {
    let _env = super::test_env();
    let old = r#"{"name":"客厅电脑","id":"aa","key":"07070707","folder":"/tmp/x","receive":false,"auto_accept":true,"close_to_tray":false}"#;
    let mut s: Settings = serde_json::from_str(old).unwrap();
    s.complete();
    assert_eq!(s.name, "客厅电脑");
    assert!(!s.receive && !s.close_to_tray);
    assert!(Identity::from_hex(&s.identity).is_some());
    assert!(s.trusted.is_empty());
    let a = Identity::generate();
    let b = Identity::from_hex(&a.private_hex()).unwrap();
    assert_eq!(a.id(), b.id());
    assert_eq!(fingerprint(&a.id()).chars().count(), 19);
}

#[test]
fn history_loading_keeps_only_the_newest_200_records() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let before = shared(dir.path());
    {
        let mut list = before.transfers.lock().unwrap();
        for i in 0..205 {
            let mut t = Transfer::new(true, "对方", "10.0.0.2");
            t.id = i;
            t.stage = Stage::Done;
            t.items = vec![format!("{i}.txt")];
            list.push(t);
        }
    }
    before.save_history();
    let after = shared(dir.path());
    after.load_history();
    let list = after.transfers.lock().unwrap();
    assert_eq!(list.len(), 200);
    assert_eq!(list.first().unwrap().id, 5);
    assert_eq!(list.last().unwrap().id, 204);
}

#[test]
fn discovery_scans_are_coalesced_and_expired_peers_are_pruned() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let s = shared(dir.path());
    s.peers.lock().unwrap().push(Peer {
        id: "a".repeat(64),
        name: "旧设备".into(),
        platform: Platform::Windows,
        address: "192.168.1.40:45873".parse().unwrap(),
        seen: Instant::now() - Duration::from_secs(11),
    });
    crate::discovery::test_prune(&s);
    assert!(s.peers.lock().unwrap().is_empty());
    crate::discovery::scan(s.clone());
    crate::discovery::scan(s.clone());
    assert!(s.discovery_scanning.load(Ordering::Relaxed));
    wait_for(|| !s.discovery_scanning.load(Ordering::Relaxed));
}

#[test]
fn discovery_finds_devices_and_forgets_them_after_bye() {
    let _env = super::test_env();
    crate::discovery::TRUST_BEACONS.store(true, Ordering::Relaxed);
    let a = shared(Path::new("a"));
    let b = shared(Path::new("b"));
    b.settings.lock().unwrap().name = "设备 B".into();
    let sock_a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    for s in [&sock_a, &sock_b] {
        s.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
    }
    let addr_a = sock_a.local_addr().unwrap();
    let addr_b = sock_b.local_addr().unwrap();
    crate::discovery::test_listen(sock_a.try_clone().unwrap(), a.clone());
    crate::discovery::test_listen(sock_b.try_clone().unwrap(), b.clone());
    // B says hello to A; A lists B and answers, so B lists A too.
    crate::discovery::test_send(&sock_b, &b, "hello", addr_a);
    wait_for(|| a.peers.lock().unwrap().len() == 1 && b.peers.lock().unwrap().len() == 1);
    let pb = a.peers.lock().unwrap()[0].clone();
    assert_eq!(
        (pb.id.as_str(), pb.name.as_str()),
        (b.id().as_str(), "设备 B")
    );
    assert_eq!(pb.address, SocketAddr::new(addr_b.ip(), PORT));
    crate::discovery::test_send(&sock_b, &b, "bye", addr_a);
    wait_for(|| a.peers.lock().unwrap().is_empty());
    // A computer that does not receive is not listed.
    b.settings.lock().unwrap().receive = false;
    crate::discovery::test_send(&sock_b, &b, "hello", addr_a);
    thread::sleep(Duration::from_millis(300));
    assert!(a.peers.lock().unwrap().is_empty());
    crate::discovery::TRUST_BEACONS.store(false, Ordering::Relaxed);
}

#[test]
fn a_listed_device_must_prove_the_advertised_key() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let receiver = shared(dir.path());
    let asker = shared(dir.path());
    let (addr, _h) = one_server(receiver.clone());
    assert!(crate::discovery::probe_id(&asker, addr, &receiver.id()));
    let (addr, _h) = one_server(receiver);
    assert!(!crate::discovery::probe_id(
        &asker,
        addr,
        &"ab".repeat(32)
    ));
}

#[test]
fn bye_from_another_address_does_not_remove_the_device() {
    let _env = super::test_env();
    let s = shared(Path::new("bye"));
    let id = "cd".repeat(32);
    s.peers.lock().unwrap().push(Peer {
        id: id.clone(),
        name: "真的".into(),
        platform: Platform::Mac,
        address: "192.168.1.9:45873".parse().unwrap(),
        seen: Instant::now(),
    });
    crate::discovery::test_bye(&s, &id, "10.1.1.1".parse().unwrap());
    assert_eq!(s.peers.lock().unwrap().len(), 1);
    crate::discovery::test_bye(&s, &id, "192.168.1.9".parse().unwrap());
    assert!(s.peers.lock().unwrap().is_empty());
}

#[test]
fn the_peer_list_stops_growing() {
    let _env = super::test_env();
    let s = shared(Path::new("cap"));
    for i in 0..80 {
        let ip = IpAddr::V4(Ipv4Addr::new(10, i / 200, i % 200, 1));
        crate::discovery::test_insert(&s, &format!("{i:064x}"), ip);
    }
    assert!(s.peers.lock().unwrap().len() <= 64);
    let one = shared(Path::new("cap-ip"));
    let ip: IpAddr = "192.168.8.8".parse().unwrap();
    for i in 0..20 {
        crate::discovery::test_insert(&one, &format!("{:064x}", 1000 + i), ip);
    }
    assert_eq!(
        one.peers
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.address.ip() == ip)
            .count(),
        8
    );
}

#[test]
fn public_addresses_are_not_treated_as_lan() {
    let _env = super::test_env();
    assert!(is_lan("192.168.1.20".parse().unwrap()));
    assert!(is_lan("10.1.2.3".parse().unwrap()));
    assert!(is_lan("127.0.0.1".parse().unwrap()));
    assert!(is_lan("169.254.1.1".parse().unwrap()));
    assert!(is_lan("100.64.1.1".parse().unwrap()));
    assert!(!is_lan("8.8.8.8".parse().unwrap()));
    assert!(!is_lan("1.1.1.1".parse().unwrap()));
}

#[test]
fn trusted_batches_over_100_gb_still_ask() {
    let _env = super::test_env();
    assert!(!needs_confirm(true, CONFIRM_BATCH));
    assert!(needs_confirm(true, CONFIRM_BATCH + 1));
    assert!(needs_confirm(false, 1));
}

#[test]
fn a_batch_larger_than_one_terabyte_is_refused() {
    let _env = super::test_env();
    let huge = 100 * 1024 * 1024 * 1024;
    let entries: Vec<Entry> = (0..11).map(|i| file(&format!("f{i}"), huge)).collect();
    assert!(validate(&entries).is_err());
}

#[test]
fn names_that_differ_only_by_normalization_are_rejected() {
    let _env = super::test_env();
    let entries = vec![
        file("caf\u{00e9}.txt", 1),
        file("cafe\u{0301}.txt", 1),
    ];
    assert!(validate(&entries).is_err());
}

#[test]
fn a_manual_send_pins_the_answered_key() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("f"), b"x").unwrap();
    let sender = shared(dir.path());
    let receiver = trusting(&dir.path().join("recv"), &sender);
    let (addr, h) = one_server(receiver.clone());
    let t = send_now(&sender, addr, files(&[&dir.path().join("f")]));
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    assert_eq!(sender.pinned_id(addr.ip()), receiver.id());
}

#[test]
fn only_one_receive_can_hold_a_resume_key() {
    let _env = super::test_env();
    let key = "ab".repeat(16);
    let held = resume::try_busy(&key);
    assert!(held.is_some());
    assert!(resume::try_busy(&key).is_none());
    drop(held);
    assert!(resume::try_busy(&key).is_some());
}

#[test]
fn resume_rereads_the_partial_from_the_first_byte() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("piece");
    fs::write(&part, b"abcdef").unwrap();
    let mut file = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(&part)
        .unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut got = Vec::new();
    file.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"abcdef");
}

#[test]
fn a_changed_file_is_sent_again_instead_of_skipping_it() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("recv");
    let small = dir.path().join("a.txt");
    let big = dir.path().join("b.bin");
    fs::write(&small, b"hello").unwrap();
    fs::write(&big, data(300_000)).unwrap();
    let sender = shared(dir.path());
    let receiver = trusting(&dest, &sender);
    let (addr, h) = one_server(receiver.clone());
    let id = start(&sender, addr, files(&[&small, &big]));
    wait_for(|| dest.join("a.txt").is_file());
    sender
        .transfer(id)
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    assert!(!h.join().unwrap());
    wait_for(|| {
        receiver
            .transfers
            .lock()
            .unwrap()
            .first()
            .is_some_and(|t| t.stage == Stage::Failed)
    });
    fs::write(dest.join("a.txt"), b"HELLO").unwrap();
    let (addr, h) = one_server(receiver.clone());
    let t = send_now(&sender, addr, files(&[&small, &big]));
    assert_eq!(t.stage, Stage::Done, "{}", t.detail);
    assert!(h.join().unwrap());
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"hello");
    assert_eq!(fs::read(dest.join("b.bin")).unwrap(), fs::read(&big).unwrap());
}

#[test]
fn too_many_unread_texts_are_declined() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let sender = shared(dir.path());
    let receiver = trusting(&dir.path().join("recv"), &sender);
    for i in 0..8 {
        receiver.messages.lock().unwrap().push(Message {
            id: i,
            peer: "某人".into(),
            text: "已有".into(),
        });
    }
    let (addr, h) = one_server(receiver);
    let t = send_now(&sender, addr, Payload::Text("又一条".into()));
    assert_eq!(t.stage, Stage::Declined, "{}", t.detail);
    assert!(t.detail.contains("未读"), "{}", t.detail);
    assert!(h.join().unwrap());
}

#[test]
fn direction_overrides_are_removed_from_text() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let sender = shared(dir.path());
    let receiver = shared(&dir.path().join("recv"));
    let (addr, h) = one_server(receiver.clone());
    let id = start(
        &sender,
        addr,
        Payload::Text("看 https://example.com/\u{202e}隐藏".into()),
    );
    wait_for(|| !receiver.requests.lock().unwrap().is_empty());
    receiver.requests.lock().unwrap()[0]
        .decision
        .send(Answer {
            accept: true,
            trust: false,
        })
        .unwrap();
    assert_eq!(finish(&sender, id).stage, Stage::Done);
    assert!(h.join().unwrap());
    let text = receiver.messages.lock().unwrap()[0].text.clone();
    assert!(!text.contains('\u{202e}'));
    assert!(text.contains("https://example.com/"));
}

#[cfg(unix)]
#[test]
fn a_picked_symlink_is_refused() {
    let _env = super::test_env();
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.txt");
    fs::write(&real, b"secret").unwrap();
    let link = dir.path().join("link.txt");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    match scan(std::slice::from_ref(&link), &AtomicBool::new(false)) {
        Err(err) => {
            let text = describe(err.as_ref());
            assert!(text.contains("快捷方式"), "{text}");
        }
        Ok(_) => panic!("symlink was accepted"),
    }
}
