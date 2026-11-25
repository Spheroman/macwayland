//! `MACWL_SAMPLE=1`: where each guest thread is, about once a second, on
//! stderr (pid, tid, pc and lr, with the file mapped there). For a program
//! that spins or seems stuck and makes no system calls to trace: a thread
//! kicks every vCPU out of the guest four times a second, and a thread
//! leaving the guest so reports itself if its last report is a second old.
//! And every ten seconds, the system calls that may block and have for
//! longer than that (what a thread that isn't in the guest waits in).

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

/// The calls that may block under way, by thread: (pid, the call, since).
fn calls() -> std::sync::MutexGuard<'static, HashMap<i64, (i64, String, Instant)>> {
    static CALLS: OnceLock<Mutex<HashMap<i64, (i64, String, Instant)>>> = OnceLock::new();
    CALLS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Thread `tid` of process `pid` makes a call that may block (`call`
/// describes it). Made again after it parked, it keeps its start.
pub fn enter(pid: i64, tid: i64, call: impl FnOnce() -> String) {
    calls().entry(tid).or_insert_with(|| (pid, call(), Instant::now()));
}

/// Thread `tid`'s call returned.
pub fn leave(tid: i64) {
    calls().remove(&tid);
}

fn list_blocked() {
    let mut blocked: Vec<_> = calls().iter().filter(|(_, (_, _, since))| since.elapsed() >= BLOCKED).map(|(&tid, (pid, call, since))| (*pid, tid, call.clone(), since.elapsed().as_secs())).collect();
    blocked.sort();
    for (pid, tid, call, secs) in blocked {
        eprintln!("macwl-run: sample pid {pid} tid {tid}: in {call} for {secs} s");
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
