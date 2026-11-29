//! `MACWL_SAMPLE=1`: where each guest thread is, about once a second, on
//! stderr (pid, tid, pc and lr, with the file mapped there). For a program
//! that spins or seems stuck and makes no system calls to trace: a thread
//! kicks every vCPU out of the guest four times a second, and a thread
//! leaving the guest so reports itself if its last report is a second old.
//! And every ten seconds, the system calls that may block and have for
//! longer than that (what a thread that isn't in the guest waits in).
//!
//! Not free for a program whose threads are latency-bound: Deadlock ran at
//! about half its frame rate with it on (~40 fps against ~80), so turn it
//! on to find where something is stuck, not while measuring speed.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use crate::hv::{reg, sys_reg, Vcpu};

/// How often a thread reports.
pub const EVERY: Duration = Duration::from_secs(1);
/// How long a call blocks before it's listed, and how often the list is.
const BLOCKED: Duration = Duration::from_secs(10);

/// A blocked call under way: its process, what it is, since when, and for
/// a futex wait, the word to look at again as it's listed (whether it
/// still holds what the wait expected).
struct Call {
    pid: i64,
    call: String,
    since: Instant,
    word: Option<(std::sync::Arc<crate::memory::Space>, u64, u32)>,
    /// For a read: the file, to see whether it has something to read.
    file: Option<std::sync::Arc<linux_abi::fs::OpenFile>>,
}

/// The calls that may block under way, by thread.
fn calls() -> std::sync::MutexGuard<'static, HashMap<i64, Call>> {
    static CALLS: OnceLock<Mutex<HashMap<i64, Call>>> = OnceLock::new();
    CALLS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Thread `tid` of process `pid` makes a call that may block (`call`
/// describes it; `word`, a futex wait's address and expected value).
/// Made again after it parked, it keeps its start.
pub fn enter(
    pid: i64,
    tid: i64,
    call: impl FnOnce() -> String,
    word: Option<(std::sync::Arc<crate::memory::Space>, u64, u32)>,
    file: Option<std::sync::Arc<linux_abi::fs::OpenFile>>,
) {
    calls().entry(tid).or_insert_with(|| Call { pid, call: call(), since: Instant::now(), word, file });
}

/// Thread `tid`'s call returned.
pub fn leave(tid: i64) {
    calls().remove(&tid);
}

fn list_blocked() {
    let mut blocked: Vec<_> = calls()
        .iter()
        .filter(|(_, c)| c.since.elapsed() >= BLOCKED)
        .map(|(&tid, c)| {
            // A futex word that no longer holds what its waiter expected
            // was changed: a wake should have come (or is on its way).
            let word = c.word.as_ref().map_or(String::new(), |(space, addr, expected)| {
                let mut b = [0u8; 4];
                match linux_abi::GuestMemory::read(&**space, *addr, &mut b) {
                    Ok(()) if u32::from_le_bytes(b) != *expected => format!(", word now {:#x} (CHANGED)", u32::from_le_bytes(b)),
                    Ok(()) => String::new(),
                    Err(_) => ", word unreadable".into(),
                }
            });
            // A read blocked on a file that has something to read: the
            // same.
            let ready = c.file.as_ref().map_or(String::new(), |f| {
                let mut n: libc::c_int = 0;
                let fd = std::os::fd::AsRawFd::as_raw_fd(&f.host);
                if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) } == 0 && n > 0 { format!(", {n} bytes to read (READY)") } else { String::new() }
            });
            (c.pid, tid, c.call.clone(), c.since.elapsed().as_secs(), word + &ready)
        })
        .collect();
    blocked.sort();
    for (pid, tid, call, secs, word) in blocked {
        eprintln!("macwl-run: sample pid {pid} tid {tid}: in {call} for {secs} s{word}");
    }
}

/// Whether sampling is on; the first call starts the kicking thread.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("MACWL_SAMPLE").is_some_and(|v| v != "0");
        if on {
            std::thread::spawn(|| {
                let mut listed = Instant::now();
                loop {
                    std::thread::sleep(EVERY / 4);
                    crate::signal::kick_all();
                    if listed.elapsed() >= BLOCKED {
                        listed = Instant::now();
                        list_blocked();
                    }
                }
            });
        }
        on
    })
}

/// Whether the CPU in signal slot `slot`, kicked out of the guest, is due
/// to report where its task is: a second since it last did (whichever task
/// it ran: a task that parks often never runs a whole second in one turn).
pub fn due(slot: usize) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
    static START: OnceLock<Instant> = OnceLock::new();
    let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    let Some(last) = LAST.get(slot) else { return false };
    let then = last.load(Ordering::Relaxed);
    (then == 0 || now.saturating_sub(then) >= EVERY.as_millis() as u64) && last.compare_exchange(then, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}

/// Report where the thread `tid` of `process`, just out of the guest on
/// `vcpu`, is.
pub fn report(vcpu: &Vcpu, process: &linux_abi::Process, tid: i64, describe: impl Fn(u64) -> String) {
    let (Ok(pc), Ok(lr), Ok(cpsr)) = (vcpu.reg(reg::PC), vcpu.reg(reg::X0 + 30), vcpu.reg(reg::CPSR)) else { return };
    if cpsr & 0xf != 0 {
        // In our exception vector, on its way to the host: a system call
        // (x8) or a fault, from where ELR_EL1 says.
        let (Ok(elr), Ok(x8)) = (vcpu.sys_reg(sys_reg::ELR_EL1), vcpu.reg(reg::X0 + 8)) else { return };
        eprintln!("macwl-run: sample pid {} tid {tid}: entering the kernel from {} (x8 {x8}), lr {}", process.pid, describe(elr), describe(lr));
    } else {
        eprintln!("macwl-run: sample pid {} tid {tid}: pc {}, lr {}", process.pid, describe(pc), describe(lr));
    }
}
