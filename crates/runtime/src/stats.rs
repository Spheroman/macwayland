//! `MACWL_SYSCALL_STATS=1`: where guest threads spend their time, every ten
//! seconds on stderr: for each thread with any, its time in the guest (in
//! `hv_vcpu_run`), in system calls made on its CPU, and its calls that
//! parked; the busiest (thread, call) pairs by time; and what was written,
//! by file. For finding what a many-threaded program (a game) waits on, or
//! writes, where `MACWL_SAMPLE`'s once-a-second look per CPU is too coarse
//! and `MACWL_STRACE`'s logging too slow.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const EVERY: Duration = Duration::from_secs(10);

#[derive(Default, Clone, Copy)]
struct Call {
    count: u64,
    ns: u64,
    parked: u64,
    /// Bytes, for the calls that write.
    bytes: u64,
}

#[derive(Default)]
struct Tally {
    /// By (pid, tid, call number).
    calls: HashMap<(i64, i64, u64), Call>,
    /// Time in the guest, by (pid, tid).
    guest: HashMap<(i64, i64), u64>,
    /// Bytes written, by the file's guest path.
    written: HashMap<Vec<u8>, u64>,
}

fn tally() -> &'static Mutex<Tally> {
    static T: OnceLock<Mutex<Tally>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Whether the stats are on; the first call starts the reporting thread.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("MACWL_SYSCALL_STATS").is_some_and(|v| v != "0");
        if on {
            let _ = last();
            std::thread::spawn(|| loop {
                std::thread::sleep(EVERY);
                report();
            });
        }
        on
    })
}

/// A system call made on a CPU took `took`; `parked`: it gave the CPU up
/// to wait instead.
pub fn call(pid: i64, tid: i64, nr: u64, took: Duration, parked: bool, ret: i64) {
    use linux_abi::nr::*;
    let mut t = tally().lock().unwrap_or_else(|e| e.into_inner());
    let c = t.calls.entry((pid, tid, nr)).or_default();
    c.count += 1;
    c.ns += took.as_nanos() as u64;
    c.parked += parked as u64;
    if matches!(nr, WRITE | WRITEV | PWRITE64) && ret > 0 {
        c.bytes += ret as u64;
    }
}

/// A write put `bytes` into the file at `path`.
pub fn wrote(path: &[u8], bytes: u64) {
    let mut t = tally().lock().unwrap_or_else(|e| e.into_inner());
    match t.written.get_mut(path) {
        Some(n) => *n += bytes,
        None => {
            t.written.insert(path.to_vec(), bytes);
        }
    }
}

/// A thread ran in the guest for `took`.
pub fn guest(pid: i64, tid: i64, took: Duration) {
    *tally().lock().unwrap_or_else(|e| e.into_inner()).guest.entry((pid, tid)).or_default() += took.as_nanos() as u64;
}

/// When the last report was (or the stats started).
fn last() -> &'static Mutex<Instant> {
    static LAST: OnceLock<Mutex<Instant>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(Instant::now()))
}

fn report() {
    let span = {
        let mut last = last().lock().unwrap_or_else(|e| e.into_inner());
        let span = last.elapsed().as_secs_f64();
        *last = Instant::now();
        span
    };
    let t = std::mem::take(&mut *tally().lock().unwrap_or_else(|e| e.into_inner()));
    let mut threads: HashMap<(i64, i64), (u64, u64, u64)> = HashMap::new();
    for (&(pid, tid, _), c) in &t.calls {
        let e = threads.entry((pid, tid)).or_default();
        e.1 += c.ns;
        e.2 += c.count;
    }
    for (&k, &ns) in &t.guest {
        threads.entry(k).or_default().0 += ns;
    }
    let mut busiest: Vec<_> = threads.into_iter().collect();
    busiest.sort_by_key(|(_, (g, s, _))| std::cmp::Reverse(g + s));
    let pct = |ns: u64| ns as f64 / 1e9 / span * 100.0;
    eprintln!("macwl-run: stats over {span:.1} s (% of the time; calls a second):");
    for ((pid, tid), (g, s, n)) in busiest.iter().take(24) {
        eprintln!("macwl-run: stats pid {pid} tid {tid}: guest {:.1}%, calls {:.1}% ({:.0}/s)", pct(*g), pct(*s), *n as f64 / span);
    }
    // The busiest threads' own calls, by time.
    for ((pid, tid), _) in busiest.iter().take(4) {
        let mut own: Vec<_> = t.calls.iter().filter(|((p, t, _), _)| p == pid && t == tid).collect();
        own.sort_by_key(|(_, c)| std::cmp::Reverse(c.ns));
        let list: Vec<String> = own
            .iter()
            .take(8)
            .map(|((_, _, nr), c)| format!("{} {:.0}/s {:.1}%", linux_abi::nr::name(*nr), c.count as f64 / span, pct(c.ns)))
            .collect();
        eprintln!("macwl-run: stats pid {pid} tid {tid} calls: {}", list.join(", "));
    }
    let mut writers: Vec<_> = t.calls.iter().filter(|(_, c)| c.bytes > 0).collect();
    writers.sort_by_key(|(_, c)| std::cmp::Reverse(c.bytes));
    for ((pid, tid, nr), c) in writers.iter().take(8) {
        eprintln!("macwl-run: stats pid {pid} tid {tid} {}: {:.1} MB/s written", linux_abi::nr::name(*nr), c.bytes as f64 / 1e6 / span);
    }
    let mut files: Vec<_> = t.written.iter().collect();
    files.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
    for (path, n) in files.iter().take(8) {
        eprintln!("macwl-run: stats {}: {:.1} MB/s written", String::from_utf8_lossy(path), **n as f64 / 1e6 / span);
    }
    let mut calls: Vec<_> = t.calls.into_iter().collect();
    calls.sort_by_key(|(_, c)| std::cmp::Reverse(c.ns));
    for ((pid, tid, nr), c) in calls.iter().take(24) {
        eprintln!(
            "macwl-run: stats pid {pid} tid {tid} {}: {:.0}/s, {:.1}% of the time, {:.1} µs each, {} parked",
            linux_abi::nr::name(*nr),
            c.count as f64 / span,
            pct(c.ns),
            c.ns as f64 / c.count.max(1) as f64 / 1e3,
            c.parked
        );
    }
}
