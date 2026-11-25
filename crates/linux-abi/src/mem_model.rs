//! The guest's memory model: Arm's weak ordering by default, or x86's TSO
//! (total store order) for a thread that asks, as an x86 emulator (FEX)
//! does to run x86 code without a barrier at every access.
//!
//! Apple's cores have a TSO mode (`ACTLR_EL1.EnTSO`, bit 1), which
//! Hypervisor.framework lets a vCPU set (`HV_SYS_REG_ACTLR_EL1`, macOS 15+;
//! its header says only that bit can be read or written). The core probes
//! for it on its first vCPU ([`set_supported`]) and gives each thread the
//! model it asked for whenever the thread runs.
//!
//! A thread asks with the prctl of Asahi Linux's kernel, which FEX already
//! uses there: `PR_SET_MEM_MODEL` (TSO or the default) and
//! `PR_GET_MEM_MODEL`. Per thread, inherited by `clone` and `fork`, back to
//! the default at `execve`, as in that kernel. `MACWL_TSO` changes the
//! default: `1` runs every thread with TSO, `0` takes the prctl away (as on
//! hardware without TSO).

use std::sync::atomic::{AtomicU8, Ordering};

const UNKNOWN: u8 = 0;
const UNSUPPORTED: u8 = 1;
const PER_THREAD: u8 = 2;
const ALWAYS: u8 = 3;

static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);

/// What the hardware can do, from the core's probe: TSO for a thread that
/// asks, or (`MACWL_TSO=1`) for every thread; or nothing (no TSO, or
/// `MACWL_TSO=0`).
pub fn set_supported(supported: bool) {
    let state = match std::env::var("MACWL_TSO").as_deref() {
        _ if !supported => UNSUPPORTED,
        Ok("0") => UNSUPPORTED,
        Ok("1") => ALWAYS,
        _ => PER_THREAD,
    };
    STATE.store(state, Ordering::Relaxed);
}

/// Whether the probe has run.
pub fn probed() -> bool {
    STATE.load(Ordering::Relaxed) != UNKNOWN
}

/// Whether threads can have TSO at all.
pub fn available() -> bool {
    matches!(STATE.load(Ordering::Relaxed), PER_THREAD | ALWAYS)
}

/// Whether every thread runs with TSO (`MACWL_TSO=1`).
pub fn always() -> bool {
    STATE.load(Ordering::Relaxed) == ALWAYS
}

/// Whether a thread that asked for TSO (`asked`) or not runs with it.
pub fn tso(asked: bool) -> bool {
    always() || asked && available()
}
