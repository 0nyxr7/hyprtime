//! The tracker. Sleeps on Hyprland's event socket (socket2), so it costs
//! essentially no CPU. Writes one TSV line per finished focus segment.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use crate::store::{clean, clip, compact_log, current_path, data_dir, log_path, now_ms, now_secs, MAX_TITLE};

const HEARTBEAT: Duration = Duration::from_secs(30);
/// Hyprland sends `activewindow` and `activewindowv2` back to back; wait a
/// moment so both are in before deciding what changed.
const DEBOUNCE: Duration = Duration::from_millis(40);
const MIN_SEG: i64 = 1;

enum Msg {
    Line(String),
    Idle(bool),
    Eof,
}

struct Open {
    start: i64,
    wid: u64,
    addr: String,
    class: String,
    title: String,
}

struct Daemon {
    log: File,
    cur: Option<Open>,
    addr: String,
    class: String,
    title: String,
    wids: HashMap<String, u64>,
    idle: bool,
    dirty: bool,
}

fn norm(a: &str) -> String {
    // "no window" arrives as an empty payload or just ","
    a.trim().trim_matches(',').trim_start_matches("0x").to_string()
}

impl Daemon {
    fn handle(&mut self, m: Msg) -> bool {
        match m {
            Msg::Eof => return false,
            Msg::Idle(v) => {
                if self.idle != v {
                    self.idle = v;
                    self.dirty = true;
                }
            }
            Msg::Line(l) => {
                if let Some((name, data)) = l.trim_end_matches(['\r', '\n']).split_once(">>") {
                    self.event(name, data);
                }
            }
        }
        true
    }

    fn event(&mut self, name: &str, data: &str) {
        match name {
            "activewindow" => {
                let (c, t) = data.split_once(',').unwrap_or((data, ""));
                self.class = c.to_string();
                self.title = t.to_string();
                self.dirty = true;
            }
            "activewindowv2" => {
                self.addr = norm(data);
                self.dirty = true;
            }
            "windowtitlev2" => {
                if let Some((a, t)) = data.split_once(',') {
                    if norm(a) == self.addr {
                        self.title = t.to_string();
                        self.dirty = true;
                    }
                }
            }
            "closewindow" => {
                self.wids.remove(&norm(data));
            }
            _ => {}
        }
    }

    /// Decide whether the focused window / title changed and roll the segment over.
    fn commit(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let now = now_secs();
        let present = !self.idle && !(self.addr.is_empty() && self.class.is_empty());
        if let Some(c) = &self.cur {
            if present && c.addr == self.addr && c.class == self.class && c.title == self.title {
                return;
            }
        }
        self.close(now);
        if present {
            let wid = *self.wids.entry(self.addr.clone()).or_insert_with(now_ms);
            self.cur = Some(Open {
                start: now,
                wid,
                addr: self.addr.clone(),
                class: self.class.clone(),
                title: self.title.clone(),
            });
        }
        self.write_current();
    }

    fn close(&mut self, now: i64) {
        if let Some(o) = self.cur.take() {
            if now - o.start >= MIN_SEG {
                let line = format!(
                    "{}\t{}\t{}\t{}\t{}\n",
                    o.start,
                    now,
                    o.wid,
                    clean(&o.class),
                    clean(&clip(&o.title, MAX_TITLE))
                );
                let _ = self.log.write_all(line.as_bytes());
            }
        }
    }

    fn write_current(&self) {
        let s = match &self.cur {
            Some(o) => format!(
                "{}\t{}\t{}\t{}\n",
                o.start,
                o.wid,
                clean(&o.class),
                clean(&clip(&o.title, MAX_TITLE))
            ),
            None => String::new(),
        };
        let p = current_path();
        let tmp = p.with_extension("tmp");
        if fs::write(&tmp, s).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

fn err(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Other, msg.to_string())
}

fn hypr_dir() -> io::Result<PathBuf> {
    let rt = env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| err("XDG_RUNTIME_DIR is not set"))?;
    let sig = env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .map_err(|_| err("HYPRLAND_INSTANCE_SIGNATURE is not set (start it from inside Hyprland)"))?;
    Ok(PathBuf::from(rt).join("hypr").join(sig))
}

fn ctl_path() -> io::Result<PathBuf> {
    let rt = env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| err("XDG_RUNTIME_DIR is not set"))?;
    Ok(PathBuf::from(rt).join("hyprtime.sock"))
}

/// Ask Hyprland (command socket) which window is focused right now.
fn query_active(dir: &Path) -> Option<(String, String, String)> {
    let mut s = UnixStream::connect(dir.join(".socket.sock")).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.write_all(b"activewindow").ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    let mut lines = out.lines();
    let addr = lines
        .next()?
        .strip_prefix("Window ")?
        .split_whitespace()
        .next()?
        .to_string();
    let (mut class, mut title) = (String::new(), String::new());
    for l in lines {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("class: ") {
            class = v.to_string();
        } else if let Some(v) = l.strip_prefix("title: ") {
            title = v.to_string();
        }
    }
    Some((addr, class, title))
}

/// A previous daemon may have died with a segment open: close it at its last heartbeat.
fn recover(log: &mut File) {
    let p = current_path();
    let Ok(meta) = fs::metadata(&p) else { return };
    let Ok(s) = fs::read_to_string(&p) else { return };
    let end = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut it = s.trim_end_matches('\n').splitn(4, '\t');
    if let (Some(a), Some(b), Some(c)) = (it.next(), it.next(), it.next()) {
        let title = it.next().unwrap_or("");
        if let Ok(start) = a.parse::<i64>() {
            if end - start >= MIN_SEG {
                let _ = writeln!(log, "{start}\t{end}\t{b}\t{c}\t{title}");
            }
        }
    }
    let _ = fs::remove_file(&p);
}

pub fn run() -> io::Result<()> {
    // only one daemon at a time (abstract socket = no stale files)
    let _lock = match UnixListener::bind_addr(&SocketAddr::from_abstract_name(b"hyprtime-daemon")?) {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            eprintln!("hyprtime: daemon already running");
            return Ok(());
        }
        Err(e) => return Err(e),
    };

    fs::create_dir_all(data_dir())?;
    // Trim old history first, while nothing has the log open for appending.
    compact_log()?;
    let mut log = OpenOptions::new().create(true).append(true).open(log_path())?;
    recover(&mut log);

    let dir = hypr_dir()?;
    let events = UnixStream::connect(dir.join(".socket2.sock"))?;
    let (tx, rx) = mpsc::channel::<Msg>();

    // thread 1: Hyprland events
    let tx1 = tx.clone();
    thread::spawn(move || {
        let mut r = BufReader::new(events);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = tx1.send(Msg::Eof);
                    break;
                }
                Ok(_) => {
                    if tx1.send(Msg::Line(line.clone())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // thread 2: `hyprtime idle` / `hyprtime active` (from hypridle)
    if let Ok(path) = ctl_path() {
        let _ = fs::remove_file(&path);
        if let Ok(listener) = UnixListener::bind(&path) {
            let tx2: Sender<Msg> = tx.clone();
            thread::spawn(move || {
                for conn in listener.incoming().flatten() {
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut cmd = String::new();
                    let _ = (&conn).take(16).read_to_string(&mut cmd);
                    match cmd.trim() {
                        "idle" => drop(tx2.send(Msg::Idle(true))),
                        "active" => drop(tx2.send(Msg::Idle(false))),
                        _ => {}
                    }
                }
            });
        }
    }
    drop(tx);

    let mut d = Daemon {
        log,
        cur: None,
        addr: String::new(),
        class: String::new(),
        title: String::new(),
        wids: HashMap::new(),
        idle: false,
        dirty: false,
    };

    if let Some((a, c, t)) = query_active(&dir) {
        d.addr = norm(&a);
        d.class = c;
        d.title = t;
        d.dirty = true;
        d.commit();
    }

    loop {
        match rx.recv_timeout(HEARTBEAT) {
            Ok(m) => {
                if !d.handle(m) {
                    break;
                }
                while let Ok(m) = rx.recv_timeout(DEBOUNCE) {
                    if !d.handle(m) {
                        d.close(now_secs());
                        let _ = fs::remove_file(current_path());
                        return Ok(());
                    }
                }
                d.commit();
            }
            Err(RecvTimeoutError::Timeout) => d.write_current(), // heartbeat
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    d.close(now_secs());
    let _ = fs::remove_file(current_path());
    Ok(())
}

/// Client side of `hyprtime idle` / `hyprtime active`.
pub fn send(cmd: &str) -> io::Result<()> {
    match UnixStream::connect(ctl_path()?) {
        Ok(mut s) => s.write_all(cmd.as_bytes()),
        Err(_) => {
            eprintln!("hyprtime: daemon is not running");
            Ok(())
        }
    }
}

