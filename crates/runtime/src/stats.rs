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
    /// Threads woken, for a futex wake.
    woke: u64,
}

#[derive(Default)]
struct Tally {
    /// By (pid, tid, call number).
    calls: HashMap<(i64, i64, u64), Call>,
    /// Time in the guest, by (pid, tid).
    guest: HashMap<(i64, i64), u64>,
    /// Bytes written, by the file's guest path.
    written: HashMap<Vec<u8>, u64>,
    /// Time in the guest by host CPU number, by (pid, tid).
    cpus: HashMap<(i64, i64), [u64; 32]>,
    /// Wakes of tasks: of parked ones, of others (count, ns).
    wakes: [(u64, u64); 2],
    /// Reads, by (pid, tid, what was read): count, ns.
    reads: HashMap<(i64, i64, String), (u64, u64)>,
}

/// What host fd `fd` is, for the stats: a Unix socket's peer (or own) path,
/// "pipe", "socket", or None for a file (whose guest path says more).
pub fn describe(fd: i32) -> Option<String> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Some("?".into());
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFIFO => Some("pipe".into()),
        libc::S_IFSOCK => {
            for peer in [true, false] {
                let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
                let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
                let ok = unsafe {
                    if peer {
                        libc::getpeername(fd, (&raw mut addr).cast(), &mut len)
                    } else {
                        libc::getsockname(fd, (&raw mut addr).cast(), &mut len)
                    }
                } == 0;
                let path: Vec<u8> = addr.sun_path.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
                if ok && addr.sun_family as i32 == libc::AF_UNIX && !path.is_empty() {
                    return Some(format!("socket {}{}", if peer { "to " } else { "at " }, String::from_utf8_lossy(&path)));
                }
            }
            Some("socket".into())
        }
        _ => None,
    }
}

/// A read from `what` took `took`.
pub fn read_from(pid: i64, tid: i64, what: String, took: Duration) {
    let mut t = tally().lock().unwrap_or_else(|e| e.into_inner());
    let r = t.reads.entry((pid, tid, what)).or_default();
    r.0 += 1;
    r.1 += took.as_nanos() as u64;
}

/// Threads' names, by (pid, tid) (kept across reports).
fn names() -> &'static Mutex<HashMap<(i64, i64), String>> {
    static N: OnceLock<Mutex<HashMap<(i64, i64), String>>> = OnceLock::new();
    N.get_or_init(Default::default)
}

/// The thread's name is `comm` (now and then, from its calls).
pub fn name_thread(pid: i64, tid: i64, comm: &[u8]) {
    if comm.is_empty() {
        return;
    }
    let mut n = names().lock().unwrap_or_else(|e| e.into_inner());
    if n.get(&(pid, tid)).is_none_or(|old| old.as_bytes() != comm) {
        n.insert((pid, tid), String::from_utf8_lossy(comm).into_owned());
    }
}

fn label(pid: i64, tid: i64) -> String {
    match names().lock().unwrap_or_else(|e| e.into_inner()).get(&(pid, tid)) {
        Some(name) => format!("pid {pid} tid {tid} ({name})"),
        None => format!("pid {pid} tid {tid}"),
    }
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
pub fn call(pid: i64, tid: i64, nr: u64, args: [u64; 2], took: Duration, parked: bool, ret: i64) {
    use linux_abi::nr::*;
    called(pid, tid, nr, args[0], parked);
    // A futex call by operation (its op in the key's high half).
    let key = if nr == FUTEX { nr | ((args[1] & 0x7f) + 1) << 32 } else { nr };
    let mut t = tally().lock().unwrap_or_else(|e| e.into_inner());
    let c = t.calls.entry((pid, tid, key)).or_default();
    c.count += 1;
    c.ns += took.as_nanos() as u64;
    c.parked += parked as u64;
    if matches!(nr, WRITE | WRITEV | PWRITE64) && ret > 0 {
        c.bytes += ret as u64;
    }
    if key >> 32 != 0 && ret > 0 {
        c.woke += ret as u64;
    }
}

/// A call's name, a futex call's with its operation.
fn name(key: u64) -> String {
    let base = linux_abi::nr::name(key & 0xffff_ffff);
    match key >> 32 {
        0 => base.into(),
        op => match op - 1 {
            0 => "futex.wait".into(),
            1 => "futex.wake".into(),
            3 => "futex.requeue".into(),
            4 => "futex.cmp_requeue".into(),
            5 => "futex.wake_op".into(),
            9 => "futex.wait_bitset".into(),
            10 => "futex.wake_bitset".into(),
            op => format!("futex.{op}"),
        },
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
    unsafe extern "C" {
        fn pthread_cpu_number_np(cpu: *mut usize) -> libc::c_int;
    }
    let mut cpu = 0;
    unsafe { pthread_cpu_number_np(&mut cpu) };
    let mut t = tally().lock().unwrap_or_else(|e| e.into_inner());
    *t.guest.entry((pid, tid)).or_default() += took.as_nanos() as u64;
    t.cpus.entry((pid, tid)).or_insert([0; 32])[cpu.min(31)] += took.as_nanos() as u64;
}

/// A wake reached a task, parked or not, and took `took`.
pub fn wake(parked: bool, took: Duration) {
    let mut t = tally().lock().unwrap_or_else(|e| e.into_inner());
    let w = &mut t.wakes[parked as usize];
    w.0 += 1;
    w.1 += took.as_nanos() as u64;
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
    watch(&busiest.iter().take(6).map(|(k, _)| *k).collect::<Vec<_>>());
    eprintln!("macwl-run: stats over {span:.1} s (% of the time; calls a second):");
    for (what, (n, ns)) in [("not parked", t.wakes[0]), ("parked", t.wakes[1])] {
        eprintln!("macwl-run: stats wakes of tasks {what}: {:.0}/s, {:.1} µs each", n as f64 / span, ns as f64 / n.max(1) as f64 / 1e3);
    }
    for ((pid, tid), (g, s, n)) in busiest.iter().take(24) {
        eprintln!("macwl-run: stats {}: guest {:.1}%, calls {:.1}% ({:.0}/s)", label(*pid, *tid), pct(*g), pct(*s), *n as f64 / span);
    }
    // The busiest threads' own calls, by time; and where they ran (the
    // host CPUs, % of their time in the guest).
    for ((pid, tid), _) in busiest.iter().take(4) {
        if let Some(cpus) = t.cpus.get(&(*pid, *tid)) {
            let all = cpus.iter().sum::<u64>().max(1);
            let list: Vec<String> = cpus.iter().enumerate().filter(|(_, n)| **n * 100 >= all).map(|(c, n)| format!("{c}:{}", n * 100 / all)).collect();
            eprintln!("macwl-run: stats pid {pid} tid {tid} host CPUs: {}", list.join(" "));
        }
        let mut own: Vec<_> = t.calls.iter().filter(|((p, t, _), _)| p == pid && t == tid).collect();
        own.sort_by_key(|(_, c)| std::cmp::Reverse(c.ns));
        let list: Vec<String> = own
            .iter()
            .take(8)
            .map(|((_, _, nr), c)| format!("{} {:.0}/s {:.1}%", name(*nr), c.count as f64 / span, pct(c.ns)))
            .collect();
        eprintln!("macwl-run: stats {} calls: {}", label(*pid, *tid), list.join(", "));
    }
    let mut writers: Vec<_> = t.calls.iter().filter(|(_, c)| c.bytes > 0).collect();
    writers.sort_by_key(|(_, c)| std::cmp::Reverse(c.bytes));
    for ((pid, tid, nr), c) in writers.iter().take(8) {
        eprintln!("macwl-run: stats pid {pid} tid {tid} {}: {:.1} MB/s written", name(*nr), c.bytes as f64 / 1e6 / span);
    }
    let mut reads: Vec<_> = t.reads.iter().collect();
    reads.sort_by_key(|(_, (_, ns))| std::cmp::Reverse(*ns));
    for ((pid, tid, what), (n, ns)) in reads.iter().take(10) {
        eprintln!("macwl-run: stats {} reads {what}: {:.0}/s, {:.1}% of the time", label(*pid, *tid), *n as f64 / span, pct(*ns));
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
            "macwl-run: stats {} {}: {:.0}/s, {:.1}% of the time, {:.1} µs each, {} parked{}",
            label(*pid, *tid),
            name(*nr),
            c.count as f64 / span,
            pct(c.ns),
            c.ns as f64 / c.count.max(1) as f64 / 1e3,
            c.parked,
            if c.woke > 0 { format!(", {:.0}/s woken", c.woke as f64 / span) } else { String::new() }
        );
    }
}

/// `MACWL_SLOW_MS=N` (with the stats): the busiest threads' stalls, as
/// they happen. Each stretch of N ms or more that one of the six busiest
/// threads (of the last report) spent in the guest, or out of it, is a
/// line on stderr: out of it, in which call, whether it parked, and how
/// long it then waited on the run queue. For finding what a slow frame
/// waited on.
fn slow() -> Option<Duration> {
    static SLOW: OnceLock<Option<Duration>> = OnceLock::new();
    *SLOW.get_or_init(|| {
        let ms: f64 = std::env::var("MACWL_SLOW_MS").ok()?.parse().ok()?;
        (ms > 0.0).then(|| Duration::from_secs_f64(ms / 1e3))
    })
}

#[derive(Default)]
struct Track {
    /// When it last left the guest, and last went in.
    left: Option<Instant>,
    entered: Option<Instant>,
    /// Since it left: the calls it made (the last of them), whether one
    /// parked, when it went on the run queue, and how many exits.
    calls: u32,
    nr: Option<u64>,
    arg0: u64,
    parked: bool,
    queued: Option<Instant>,
    exits: u32,
}

fn tracks() -> &'static Mutex<HashMap<(i64, i64), Track>> {
    static T: OnceLock<Mutex<HashMap<(i64, i64), Track>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

fn start() -> Instant {
    static S: OnceLock<Instant> = OnceLock::new();
    *S.get_or_init(Instant::now)
}

/// With `f` on the watched thread's track, if (pid, tid) is watched.
fn track(pid: i64, tid: i64, f: impl FnOnce(&mut Track, Duration)) {
    let Some(slow) = slow() else { return };
    let mut t = tracks().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tr) = t.get_mut(&(pid, tid)) {
        f(tr, slow);
    }
}

/// The thread is about to run in the guest.
pub fn entering(pid: i64, tid: i64) {
    track(pid, tid, |tr, slow| {
        let now = Instant::now();
        if let Some(left) = tr.left.take() {
            let out = now - left;
            if out >= slow {
                let what = match tr.nr {
                    Some(nr) => format!("{}({:#x}){}", linux_abi::nr::name(nr), tr.arg0, if tr.parked { " parked" } else { "" }),
                    None => "no call".into(),
                };
                let queued = tr.queued.map_or(String::new(), |q| format!(", then {:.1} ms on the run queue", (now - q).as_secs_f64() * 1e3));
                eprintln!(
                    "macwl-run: slow {:.3} s pid {pid} tid {tid}: {:.1} ms out of the guest: {} calls, last {what}, {} exits{queued}",
                    (left - start()).as_secs_f64(),
                    out.as_secs_f64() * 1e3,
                    tr.calls,
                    tr.exits
                );
            }
        }
        *tr = Track { entered: Some(now), ..Default::default() };
    });
}

/// The thread is back from the guest.
pub fn leaving(pid: i64, tid: i64) {
    track(pid, tid, |tr, slow| {
        let now = Instant::now();
        // A stretch in the guest is several runs when exits (faults,
        // kicks) come between; counted from the first.
        if tr.left.is_none() {
            tr.left = Some(now);
        }
        tr.exits += 1;
        if let Some(entered) = tr.entered.take() {
            let ran = now - entered;
            if ran >= slow {
                eprintln!("macwl-run: slow {:.3} s pid {pid} tid {tid}: {:.1} ms in the guest", (entered - start()).as_secs_f64(), ran.as_secs_f64() * 1e3);
            }
        }
    });
}

/// The thread made call `nr`; `parked`: it gave its CPU up to wait.
fn called(pid: i64, tid: i64, nr: u64, arg0: u64, parked: bool) {
    track(pid, tid, |tr, _| {
        tr.calls += 1;
        tr.nr = Some(nr);
        tr.arg0 = arg0;
        tr.parked |= parked;
    });
}

/// The thread went on the run queue (woken, preempted, back from a
/// worker's call `nr`).
pub fn queued(pid: i64, tid: i64, nr: Option<u64>) {
    track(pid, tid, |tr, _| {
        tr.queued = Some(Instant::now());
        if let Some(nr) = nr {
            tr.nr = Some(nr);
            tr.parked = true;
        }
    });
}

/// Watch these threads from now on.
fn watch(threads: &[(i64, i64)]) {
    if slow().is_none() {
        return;
    }
    let _ = start();
    let mut t = tracks().lock().unwrap_or_else(|e| e.into_inner());
    t.retain(|k, _| threads.contains(k));
    for &k in threads {
        t.entry(k).or_default();
    }
}
