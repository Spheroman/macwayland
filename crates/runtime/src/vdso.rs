//! The vDSO: Linux's arm64 vDSO interface in every guest process
//! (`AT_SYSINFO_EHDR`), so `clock_gettime` and `gettimeofday` read the
//! time without a system call. A system call is a trip out of the VM, about
//! 1 µs; a game's main thread (Deadlock's) asks the time ~90,000 times a
//! second.
//!
//! The image (vdso/vdso.c, built by scripts/build-vdso.sh) reads the
//! counter EL0 may read (CNTVCT_EL0), which is the host's (the VM's timer
//! offset is 0, `hv::Vcpu::new`), so its CLOCK_MONOTONIC is the host's
//! CLOCK_UPTIME_RAW, which the system call answers from. CLOCK_REALTIME and
//! CLOCK_BOOTTIME are that plus offsets this module keeps current in a data
//! page (vvar), mapped read-only just below the image, which every process
//! of the host shares: one thread rereads them every 100 ms. Each is one
//! 64-bit word, so a reader never sees half of one.
//!
//! `MACWL_VDSO=0` leaves it out (every call is a system call again).

use std::{
    os::fd::{AsRawFd, OwnedFd},
    sync::{
        OnceLock,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use linux_abi::abi::mm;

use crate::{
    memory::AddressSpace,
    paging::{PAGE_SIZE, prot},
};

static IMAGE: &[u8] = include_bytes!("../vdso/vdso.so");

/// The data page, as vdso.c's `struct vvar`.
#[repr(C)]
struct Vvar {
    /// CLOCK_REALTIME - CLOCK_MONOTONIC, in ns.
    realtime: AtomicI64,
    /// CLOCK_BOOTTIME - CLOCK_MONOTONIC (the time the host slept), in ns.
    boottime: AtomicI64,
}

/// The host's 16 KiB page, which holds the guest's 4 KiB one.
const HOST_PAGE: u64 = 16 << 10;

struct Data {
    fd: OwnedFd,
}

fn data() -> Option<&'static Data> {
    static DATA: OnceLock<Option<Data>> = OnceLock::new();
    DATA.get_or_init(|| {
        if std::env::var_os("MACWL_VDSO").is_some_and(|v| v == "0") {
            return None;
        }
        let fd = crate::shared::anonymous_shm(HOST_PAGE).ok()?;
        let p = unsafe { libc::mmap(std::ptr::null_mut(), HOST_PAGE as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED {
            return None;
        }
        // Mapped for good: the page outlives every process.
        let vvar: &'static Vvar = unsafe { &*p.cast::<Vvar>() };
        update(vvar);
        std::thread::Builder::new()
            .name("macwl-vvar".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    update(vvar);
                }
            })
            .ok()?;
        Some(Data { fd })
    })
    .as_ref()
}

unsafe extern "C" {
    fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
}

fn now(clock: libc::clockid_t) -> i64 {
    unsafe { clock_gettime_nsec_np(clock) as i64 }
}

/// Host clock `clock` - CLOCK_UPTIME_RAW: read between two reads of the
/// latter, the tightest of a few tries.
fn offset(clock: libc::clockid_t) -> i64 {
    let mut best = (i64::MAX, 0);
    for _ in 0..4 {
        let a = now(libc::CLOCK_UPTIME_RAW);
        let c = now(clock);
        let b = now(libc::CLOCK_UPTIME_RAW);
        if b - a < best.0 {
            best = (b - a, c - (a + (b - a) / 2));
        }
    }
    best.1
}

/// Reread the offsets. One that moved by less than a microsecond (the
/// reading's own noise) is left alone, so the guest's CLOCK_REALTIME
/// doesn't step back and forth by a few ns.
fn update(v: &Vvar) {
    for (word, clock) in [(&v.realtime, libc::CLOCK_REALTIME), (&v.boottime, libc::CLOCK_MONOTONIC)] {
        let new = offset(clock);
        let old = word.load(Ordering::Relaxed);
        if old == 0 || (new - old).abs() > 1000 {
            word.store(new, Ordering::Release);
        }
    }
}

/// Map the vDSO and its data page into `space`; where the image is (for
/// `AT_SYSINFO_EHDR`), or None without one.
pub fn map(space: &mut AddressSpace) -> Option<u64> {
    let d = data()?;
    let len = (IMAGE.len() as u64).next_multiple_of(PAGE_SIZE);
    let at = space.find_free(PAGE_SIZE + len)?;
    // Read-only for good: the page is every process's.
    let vvar = space.mmap_shared_read_only(at, PAGE_SIZE, mm::MAP_SHARED | mm::MAP_FIXED, d.fd.as_raw_fd(), 0);
    if vvar != at as i64 {
        return None;
    }
    let base = at + PAGE_SIZE;
    space.map_segment(base, base + len, prot::READ | prot::EXEC).ok()?;
    space.poke(base, IMAGE).ok()?;
    // Not zeros: `madvise(DONTNEED)` over it (FEX's, over a neighbouring
    // reservation) must leave it be.
    space.mark_filled(base, base + len);
    Some(base)
}

#[cfg(test)]
mod tests {
    use linux_abi::errno;

    use super::*;
    use crate::memory::Machine;

    /// `madvise(DONTNEED)` over the image leaves it as it was (its pages
    /// read as zeros once, and the next clock_gettime jumped to them), and
    /// the data page, every process's, can't be made writable.
    #[test]
    fn the_image_stays_and_the_data_stays_read_only() {
        let mut s = AddressSpace::new(&Machine::new().unwrap()).unwrap();
        let base = map(&mut s).expect("a vDSO");
        let len = (IMAGE.len() as u64).next_multiple_of(PAGE_SIZE);
        assert_eq!(s.discard(base, len), 0);
        s.flushed();
        let mut image = vec![0; IMAGE.len()];
        s.read(base, &mut image).unwrap();
        assert!(image == IMAGE, "the image after DONTNEED");
        let vvar = base - PAGE_SIZE;
        assert_eq!(s.mprotect(vvar, PAGE_SIZE, prot::READ | prot::WRITE), -errno::EACCES);
        assert!(s.write(vvar, &[0]).is_err());
        let mut word = [0u8; 8];
        s.read(vvar, &mut word).unwrap();
        assert_ne!(i64::from_le_bytes(word), 0, "CLOCK_REALTIME's offset");
    }
}
