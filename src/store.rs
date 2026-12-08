//! Log storage, incremental parsing and all aggregation for the dashboard.
//!
//! Log format (append-only TSV, one finished focus segment per line):
//!     start_unix \t end_unix \t window_id \t class \t title
//! `current.tsv` holds the segment that is still open (touched by the daemon
//! every 30 s as a heartbeat):
//!     start_unix \t window_id \t class \t title

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// How many days of history are kept on disk and shown in the dashboard.
pub const KEEP_DAYS: i64 = 91;
/// Longest window title that is written to disk.
pub const MAX_TITLE: usize = 200;

use chrono::{Datelike, Local, NaiveDate, TimeZone};

// ---------------------------------------------------------------- paths ---

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("hyprtime")
}

pub fn log_path() -> PathBuf {
    data_dir().join("log.tsv")
}

pub fn current_path() -> PathBuf {
    data_dir().join("current.tsv")
}

pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if matches!(c, '\t' | '\n' | '\r') { ' ' } else { c })
        .collect()
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Cut a string to at most `n` characters.
pub fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Drop log lines that ended before the retention window. Rewrites the file
/// atomically, so the dashboard notices through the changed inode.
///
/// Must run before the daemon opens log.tsv for appending: after the rename,
/// an already-open file handle would point at the old, unlinked file.
pub fn compact_log() -> io::Result<()> {
    let path = log_path();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let cutoff = now_secs() - KEEP_DAYS * 86400;
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            // Keep lines we cannot parse rather than silently losing them.
            l.split('\t')
                .nth(1)
                .and_then(|e| e.parse::<i64>().ok())
                .map_or(true, |end| end >= cutoff)
        })
        .collect();
    if kept.len() == text.lines().count() {
        return Ok(());
    }
    let mut out = kept.join("\n");
    out.push('\n');
    let tmp = path.with_extension("tsv.tmp");
    fs::write(&tmp, out)?;
    fs::rename(tmp, path)
}

// ------------------------------------------------------------- interning ---

#[derive(Default)]
pub struct Interner {
    map: HashMap<String, u32>,
    pub items: Vec<String>,
}

impl Interner {
    pub fn id(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.items.len() as u32;
        self.items.push(s.to_string());
        self.map.insert(s.to_string(), i);
        i
    }
    pub fn get(&self, i: u32) -> &str {
        self.items.get(i as usize).map(|s| s.as_str()).unwrap_or("?")
    }
    pub fn find(&self, s: &str) -> Option<u32> {
        self.map.get(s).copied()
    }
}

// ------------------------------------------------------------------ days ---

pub fn midnight(d: NaiveDate) -> i64 {
    for h in [0u32, 1, 2] {
        if let Some(dt) = d.and_hms_opt(h, 0, 0) {
            if let Some(t) = Local.from_local_datetime(&dt).earliest() {
                return t.timestamp();
            }
        }
    }
    0
}

/// A run of consecutive local days with their midnight timestamps.
pub struct Days {
    pub starts: Vec<i64>, // count + 1 entries
    pub wday: Vec<usize>, // Mon = 0
    pub dates: Vec<NaiveDate>,
}

impl Days {
    pub fn new(first: NaiveDate, count: usize) -> Days {
        let mut starts = Vec::with_capacity(count + 1);
        let mut wday = Vec::with_capacity(count + 1);
        let mut dates = Vec::with_capacity(count + 1);
        let mut d = first;
        for _ in 0..=count {
            starts.push(midnight(d));
            wday.push(d.weekday().num_days_from_monday() as usize);
            dates.push(d);
            d = d.succ_opt().unwrap_or(d);
        }
        Days { starts, wday, dates }
    }
    pub fn count(&self) -> usize {
        self.starts.len() - 1
    }
    pub fn lo(&self) -> i64 {
        self.starts[0]
    }
    pub fn hi(&self) -> i64 {
        *self.starts.last().unwrap()
    }
    fn locate(&self, t: i64) -> Option<usize> {
        if t < self.lo() || t >= self.hi() {
            return None;
        }
        Some(self.starts.partition_point(|&s| s <= t) - 1)
    }
}

// ----------------------------------------------------------------- model ---

#[derive(Clone, Copy)]
pub struct Seg {
    pub start: i64,
    pub end: i64,
    pub wid: u64,
    pub class: u32,
    pub title: u32,
}

#[derive(Default, Clone)]
pub struct Filter {
    pub text: String, // lower-case substring over class + title
    pub class: Option<String>, // exact class
}

pub struct Mask {
    class_ok: Vec<bool>,
    title_ok: Vec<bool>,
    text: bool,
    exact: Option<u32>,
}

impl Mask {
    pub fn ok(&self, s: &Seg) -> bool {
        if let Some(c) = self.exact {
            if s.class != c {
                return false;
            }
        }
        if self.text {
            return self.class_ok.get(s.class as usize).copied().unwrap_or(false)
                || self.title_ok.get(s.title as usize).copied().unwrap_or(false);
        }
        true
    }
}

pub struct AppRow {
    pub class: u32,
    pub secs: i64,
    pub windows: usize,
    pub last: i64,
}

pub struct WinRow {
    pub class: u32,
    pub title: u32,
    pub secs: i64,
    pub last: i64,
}

fn ov(s: &Seg, lo: i64, hi: i64) -> i64 {
    (s.end.min(hi) - s.start.max(lo)).max(0)
}

pub struct Store {
    segs: Vec<Seg>,
    pub classes: Interner,
    pub titles: Interner,
    offset: u64,
    ino: u64,
    keep_from: i64,
    live: Option<Seg>,
}

impl Store {
    pub fn new() -> Store {
        let mut s = Store {
            segs: Vec::new(),
            classes: Interner::default(),
            titles: Interner::default(),
            offset: 0,
            ino: 0,
            keep_from: now_secs() - KEEP_DAYS * 86400,
            live: None,
        };
        s.refresh();
        s
    }

    pub fn class_name(&self, id: u32) -> &str {
        self.classes.get(id)
    }
    pub fn title_name(&self, id: u32) -> &str {
        self.titles.get(id)
    }

    /// (class, title, seconds so far) of the window that is focused right now.
    pub fn live_info(&self) -> Option<(&str, &str, i64)> {
        self.live
            .as_ref()
            .map(|s| (self.classes.get(s.class), self.titles.get(s.title), s.end - s.start))
    }

    /// Read only the bytes appended since last time. Returns true if new data came in.
    pub fn refresh(&mut self) -> bool {
        let mut changed = false;
        if let Ok(mut f) = File::open(log_path()) {
            let meta = f.metadata().ok();
            let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let ino = meta.as_ref().map(|m| m.ino()).unwrap_or(0);
            // A shorter file, or a new inode (the daemon compacted and renamed
            // the log), means our offset is stale: start over.
            if len < self.offset || ino != self.ino {
                self.segs.clear();
                self.offset = 0;
                self.ino = ino;
                changed = true;
            }
            if len > self.offset && f.seek(SeekFrom::Start(self.offset)).is_ok() {
                let mut buf = Vec::new();
                if f.take(len - self.offset).read_to_end(&mut buf).is_ok() {
                    let end = buf.iter().rposition(|&b| b == b'\n').map(|p| p + 1).unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..end]);
                    for line in text.lines() {
                        self.parse(line);
                    }
                    self.offset += end as u64;
                    changed |= end > 0;
                }
            }
        }
        self.read_live();
        changed
    }

    fn parse(&mut self, line: &str) -> Option<()> {
        let mut it = line.splitn(5, '\t');
        let start: i64 = it.next()?.parse().ok()?;
        let end: i64 = it.next()?.parse().ok()?;
        let wid: u64 = it.next()?.parse().ok()?;
        let class = it.next()?;
        let title = it.next().unwrap_or("");
        if end < self.keep_from || end <= start {
            return None;
        }
        let class = self.classes.id(class);
        let title = self.titles.id(title);
        self.segs.push(Seg { start, end, wid, class, title });
        Some(())
    }

    fn read_live(&mut self) {
        self.live = None;
        let p = current_path();
        let Ok(meta) = fs::metadata(&p) else { return };
        let fresh = meta
            .modified()
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .map(|d| d.as_secs() < 90)
            .unwrap_or(false);
        if !fresh {
            return;
        }
        let Ok(s) = fs::read_to_string(&p) else { return };
        let s = s.trim_end_matches('\n');
        if s.is_empty() {
            return;
        }
        let mut it = s.splitn(4, '\t');
        let (Some(a), Some(b), Some(c)) = (it.next(), it.next(), it.next()) else { return };
        let title = it.next().unwrap_or("");
        let (Ok(start), Ok(wid)) = (a.parse::<i64>(), b.parse::<u64>()) else { return };
        let class = self.classes.id(c);
        let title = self.titles.id(title);
        self.live = Some(Seg { start, end: now_secs(), wid, class, title });
    }

    // ------------------------------------------------------------ queries ---

    pub fn mask(&self, f: &Filter) -> Mask {
        let text = !f.text.is_empty();
        let lower = |items: &Vec<String>| -> Vec<bool> {
            if text {
                items.iter().map(|c| c.to_lowercase().contains(&f.text)).collect()
            } else {
                Vec::new()
            }
        };
        Mask {
            class_ok: lower(&self.classes.items),
            title_ok: lower(&self.titles.items),
            text,
            exact: f
                .class
                .as_ref()
                .map(|c| self.classes.find(c).unwrap_or(u32::MAX)),
        }
    }

    fn segs_in(&self, lo: i64, hi: i64) -> impl Iterator<Item = &Seg> + '_ {
        let i = self.segs.partition_point(|s| s.end <= lo);
        self.segs[i..]
            .iter()
            .chain(self.live.iter())
            .take_while(move |s| s.start < hi)
    }

    pub fn apps(&self, m: &Mask, lo: i64, hi: i64) -> Vec<AppRow> {
        let mut acc: HashMap<u32, (i64, HashSet<u64>, i64)> = HashMap::new();
        for s in self.segs_in(lo, hi) {
            let secs = ov(s, lo, hi);
            if secs <= 0 || !m.ok(s) {
                continue;
            }
            let e = acc.entry(s.class).or_default();
            e.0 += secs;
            e.1.insert(s.wid);
            e.2 = e.2.max(s.end);
        }
        acc.into_iter()
            .map(|(class, (secs, w, last))| AppRow { class, secs, windows: w.len(), last })
            .collect()
    }

    pub fn windows(&self, m: &Mask, lo: i64, hi: i64) -> Vec<WinRow> {
        struct Acc {
            class: u32,
            secs: i64,
            last: i64,
            titles: HashMap<u32, i64>,
        }
        let mut acc: HashMap<u64, Acc> = HashMap::new();
        for s in self.segs_in(lo, hi) {
            let secs = ov(s, lo, hi);
            if secs <= 0 || !m.ok(s) {
                continue;
            }
            let e = acc.entry(s.wid).or_insert_with(|| Acc {
                class: s.class,
                secs: 0,
                last: 0,
                titles: HashMap::new(),
            });
            e.secs += secs;
            e.last = e.last.max(s.end);
            *e.titles.entry(s.title).or_default() += secs;
        }
        acc.into_values()
            .map(|a| WinRow {
                class: a.class,
                title: a.titles.into_iter().max_by_key(|t| t.1).map(|t| t.0).unwrap_or(0),
                secs: a.secs,
                last: a.last,
            })
            .collect()
    }

    /// Longest uninterrupted stretch on one window (title changes don't break it).
    pub fn longest(&self, m: &Mask, lo: i64, hi: i64) -> (i64, u32) {
        let mut best = (0i64, 0u32);
        let (mut wid, mut cur, mut class, mut prev_end) = (u64::MAX, 0i64, 0u32, 0i64);
        for s in self.segs_in(lo, hi) {
            let secs = ov(s, lo, hi);
            if secs <= 0 || !m.ok(s) {
                continue;
            }
            if s.wid == wid && s.start - prev_end <= 2 {
                cur += secs;
            } else {
                cur = secs;
                wid = s.wid;
                class = s.class;
            }
            prev_end = s.end;
            if cur > best.0 {
                best = (cur, class);
            }
        }
        best
    }

    /// Split every segment at local hour boundaries: cb(seg, day_index, hour, seconds).
    fn for_chunks<F: FnMut(&Seg, usize, usize, i64)>(&self, m: &Mask, days: &Days, mut cb: F) {
        let (lo, hi) = (days.lo(), days.hi());
        for s in self.segs_in(lo, hi) {
            if !m.ok(s) {
                continue;
            }
            let mut a = s.start.max(lo);
            let b = s.end.min(hi);
            while a < b {
                let Some(di) = days.locate(a) else { break };
                let raw = (a - days.starts[di]) / 3600;
                let bucket_end = (days.starts[di] + (raw + 1) * 3600).min(days.starts[di + 1]);
                let e = b.min(bucket_end).max(a + 1);
                cb(s, di, (raw as usize).min(23), e - a);
                a = e;
            }
        }
    }

    pub fn hourly(&self, m: &Mask, days: &Days) -> [i64; 24] {
        let mut h = [0i64; 24];
        self.for_chunks(m, days, |_, _, hr, secs| h[hr] += secs);
        h
    }

    pub fn daily(&self, m: &Mask, days: &Days) -> Vec<i64> {
        let mut v = vec![0i64; days.count()];
        self.for_chunks(m, days, |_, d, _, secs| v[d] += secs);
        v
    }

    pub fn heat(&self, m: &Mask, days: &Days) -> [[i64; 24]; 7] {
        let mut h = [[0i64; 24]; 7];
        self.for_chunks(m, days, |_, d, hr, secs| h[days.wday[d]][hr] += secs);
        h
    }

    /// Dominant app per cell across one day.
    pub fn timeline(&self, m: &Mask, lo: i64, hi: i64, cells: usize) -> Vec<Option<u32>> {
        if cells == 0 {
            return Vec::new();
        }
        let span = (hi - lo).max(1) as f64;
        let edge = |c: usize| lo + (span * c as f64 / cells as f64) as i64;
        let mut acc: Vec<Vec<(u32, i64)>> = vec![Vec::new(); cells];
        for s in self.segs_in(lo, hi) {
            if !m.ok(s) {
                continue;
            }
            let (a, b) = (s.start.max(lo), s.end.min(hi));
            if b <= a {
                continue;
            }
            let c0 = ((((a - lo) as f64 / span) * cells as f64) as usize).min(cells - 1);
            let c1 = ((((b - lo) as f64 / span) * cells as f64).ceil() as usize).min(cells);
            for c in c0..c1 {
                let o = (b.min(edge(c + 1)) - a.max(edge(c))).max(0);
                if o == 0 {
                    continue;
                }
                match acc[c].iter_mut().find(|x| x.0 == s.class) {
                    Some(x) => x.1 += o,
                    None => acc[c].push((s.class, o)),
                }
            }
        }
        acc.into_iter()
            .map(|v| v.into_iter().max_by_key(|x| x.1).map(|x| x.0))
            .collect()
    }

    /// Newest-first list of the last `n` segments overlapping [lo, hi).
    pub fn recent(&self, m: &Mask, lo: i64, hi: i64, n: usize) -> Vec<Seg> {
        let mut v: Vec<Seg> = self.segs_in(lo, hi).filter(|s| m.ok(s)).copied().collect();
        v.reverse();
        v.truncate(n);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_cuts_by_characters_not_bytes() {
        assert_eq!(clip("héllo wörld", 5), "héllo");
        assert_eq!(clip("short", 200), "short");
    }
}
