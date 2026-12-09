//! `epoll` on top of kqueue.
//!
//! An epoll fd is a host kqueue, plus the guest's interest list (events and
//! the 64-bit `data` per guest fd, which kqueue can't hold for us). `EPOLLIN`
//! and `EPOLLOUT` become read and write filters on the watched fd's host
//! descriptor; `EPOLLET` is `EV_CLEAR`; level-triggered is kqueue's default
//! too. A wait turns each fd's kevents back into one `epoll_event`.

use std::{
    collections::BTreeMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::Mutex,
};

use super::{ok, signal, Process, Thread};
use crate::{
    abi::Timespec,
    errno,
    fs::{FdEntry, FileKind, Interest, OpenFile},
    memory::{GuestMemory, GuestMemoryExt},
};

pub const EPOLLIN: u32 = 0x1;
pub const EPOLLPRI: u32 = 0x2;
pub const EPOLLOUT: u32 = 0x4;
pub const EPOLLERR: u32 = 0x8;
pub const EPOLLHUP: u32 = 0x10;
pub const EPOLLRDHUP: u32 = 0x2000;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const CTL_ADD: u64 = 1;
const CTL_DEL: u64 = 2;
const CTL_MOD: u64 = 3;
const EPOLL_CLOEXEC: u64 = 0o2000000;
/// `struct epoll_event` on arm64: `u32 events`, padding, `u64 data`.
const EVENT_SIZE: u64 = 16;
/// Linux's cap on `maxevents`.
const EP_MAX_EVENTS: u64 = i32::MAX as u64 / EVENT_SIZE;

/// A new, empty epoll instance as an fd entry: a host kqueue.
pub(crate) fn new_instance() -> Result<FdEntry, i64> {
    let kq = ok(unsafe { libc::kqueue() } as i64)? as RawFd;
    let mut entry = FdEntry::new(unsafe { OwnedFd::from_raw_fd(kq) });
    entry.kind = FileKind::Epoll(Mutex::new(BTreeMap::new()));
    Ok(entry)
}

pub(super) fn epoll_create1(p: &Process, flags: u64) -> Result<i64, i64> {
    if flags & !EPOLL_CLOEXEC != 0 {
        return Err(errno::EINVAL);
    }
    Ok(p.fds.insert(new_instance()?.cloexec(flags & EPOLL_CLOEXEC != 0)))
}

/// Make epoll instance `epfd` watch `fd` (a process that moved to this host
/// had it watching).
pub(crate) fn rewatch(table: &crate::fs::FdTable, epfd: u64, fd: i32, interest: Interest) {
    let (Ok(ep), Ok(target)) = (table.get(epfd), table.get(fd as u64)) else { return };
    if let Ok(set) = interests(&ep)
        && register(ep.host.as_raw_fd(), target.host.as_raw_fd(), fd, Some(interest.events)).is_ok()
    {
        set.lock().unwrap_or_else(|e| e.into_inner()).insert(fd, Interest { file: file_id(&target), ..interest });
    }
}

/// What [`Interest::file`] holds for `file`.
fn file_id(file: &OpenFile) -> u64 {
    file.serial
}

/// Whether `interest` (under guest fd `fd`) is for a file since closed:
/// its fd number has another file now, or none.
fn stale(p: &Process, fd: i32, interest: &Interest) -> bool {
    interest.file != 0 && p.fds.get(fd as u64).map_or(true, |f| file_id(&f) != interest.file)
}

fn interests(file: &OpenFile) -> Result<&Mutex<BTreeMap<i32, Interest>>, i64> {
    match &file.kind {
        FileKind::Epoll(set) => Ok(set),
        _ => Err(errno::EINVAL),
    }
}

fn kevent_for(ident: RawFd, filter: i16, flags: u16, udata: i32) -> libc::kevent {
    libc::kevent { ident: ident as usize, filter, flags, fflags: 0, data: 0, udata: udata as usize as *mut libc::c_void }
}

/// Make the kqueue's filters for guest fd `fd` (host `host`) match `events`.
fn register(kq: RawFd, host: RawFd, fd: i32, events: Option<u32>) -> Result<(), i64> {
    let mut changes = Vec::new();
    for (filter, wanted) in [(libc::EVFILT_READ, EPOLLIN | EPOLLPRI | EPOLLRDHUP), (libc::EVFILT_WRITE, EPOLLOUT)] {
        match events {
            Some(ev) if ev & wanted != 0 => {
                let mut flags = libc::EV_ADD | libc::EV_ENABLE;
                if ev & EPOLLET != 0 {
                    flags |= libc::EV_CLEAR;
                }
                let mut change = kevent_for(host, filter, flags, fd);
                // A hang-up (or EPOLLPRI) without EPOLLIN: bytes to read
                // aren't what's waited for, and a level-triggered filter
                // would say so on every wait. Only a full buffer then
                // looks like them (the low-water mark goes no higher).
                if filter == libc::EVFILT_READ && ev & EPOLLIN == 0 {
                    change.fflags = libc::NOTE_LOWAT;
                    change.data = i32::MAX as isize;
                }
                changes.push(change);
            }
            // Not (or no longer) wanted: off, if it was on.
            _ => changes.push(kevent_for(host, filter, libc::EV_DELETE, fd)),
        }
    }
    for mut change in changes {
        // A receipt for the change, not an event: kevent otherwise fills
        // the slot with one that's pending, which is then gone (with
        // EV_CLEAR, for good): Xwayland adds a client's socket, then
        // modifies it, and what the client sent in between was never
        // reported; each waited for the other for ever.
        change.flags |= libc::EV_RECEIPT;
        let mut result = change;
        let n = super::kfd::now(kq, &[change], std::slice::from_mut(&mut result));
        // Deleting a filter that wasn't there is fine.
        let failed = n < 0 || (n == 1 && result.flags & libc::EV_ERROR != 0 && result.data != 0 && result.data as i32 != libc::ENOENT);
        if failed && change.flags & libc::EV_DELETE == 0 {
            let code = if n < 0 { std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINVAL) } else { result.data as i32 };
            return Err(errno::from_io(&std::io::Error::from_raw_os_error(code)));
        }
    }
    Ok(())
}

pub(super) fn epoll_ctl<M: GuestMemory + ?Sized>(p: &Process, mem: &M, epfd: u64, op: u64, fd: u64, event: u64) -> Result<i64, i64> {
    let ep = p.fds.get(epfd)?;
    crate::fs::hold(&ep);
    let set = interests(&ep)?;
    let target = p.fds.get(fd)?;
    if epfd == fd || std::ptr::eq(&*ep, &*target) {
        return Err(errno::EINVAL);
    }
    // Linux can't watch regular files or directories (they're always ready).
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    ok(unsafe { libc::fstat(target.host.as_raw_fd(), &mut st) } as i64)?;
    let kind = st.st_mode & libc::S_IFMT;
    let emulated = !matches!(target.kind, FileKind::Plain);
    if kind == libc::S_IFREG || kind == libc::S_IFDIR || (kind == 0 && !emulated) {
        return Err(errno::EPERM);
    }
    let mut set = set.lock().unwrap_or_else(|e| e.into_inner());
    let (kq, host, fd) = (ep.host.as_raw_fd(), target.host.as_raw_fd(), fd as i32);
    match op {
        CTL_ADD | CTL_MOD => {
            let (events, data) = (mem.read_pod::<u32>(event)?, mem.read_pod::<u64>(event + 8)?);
            // An entry left by a file since closed is gone, as on Linux.
            if set.get(&fd).is_some_and(|i| stale(p, fd, i)) {
                set.remove(&fd);
            }
            match (op, set.contains_key(&fd)) {
                (CTL_ADD, true) => return Err(errno::EEXIST),
                (CTL_MOD, false) => return Err(errno::ENOENT),
                _ => {}
            }
            // Emulated files are kqueues underneath: readable is all they say.
            let watch = if emulated { events & !EPOLLOUT } else { events };
            register(kq, host, fd, Some(watch))?;
            set.insert(fd, Interest { events, data, file: file_id(&target) });
        }
        CTL_DEL => {
            let removed = set.remove(&fd).ok_or(errno::ENOENT)?;
            if stale(p, fd, &removed) {
                return Err(errno::ENOENT);
            }
            register(kq, host, fd, None)?;
        }
        _ => return Err(errno::EINVAL),
    }
    Ok(0)
}

/// `epoll_pwait` (`timeout_ms`, -1: forever) and `epoll_pwait2`
/// (`timespec`, None: forever). `sigmask`, if non-zero, is the mask to wait
/// with, as in `sigsuspend`.
#[allow(clippy::too_many_arguments)]
pub(super) fn epoll_wait<M: GuestMemory + ?Sized>(
    p: &Process,
    t: &mut Thread,
    mem: &M,
    epfd: u64,
    events: u64,
    maxevents: u64,
    timeout: Option<Timespec>,
    sigmask: u64,
) -> Result<i64, i64> {
    if maxevents as i64 <= 0 || maxevents > EP_MAX_EVENTS {
        return Err(errno::EINVAL);
    }
    let ep = p.fds.get(epfd)?;
    crate::fs::hold(&ep);
    let set = interests(&ep)?;
    if sigmask != 0 {
        signal::wait_with_mask(t, mem.read_pod::<u64>(sigmask)?);
    }
    // Room for a read and a write event per fd.
    let n = (maxevents as usize).min(1024) * 2;
    let mut out: Vec<libc::kevent> = vec![unsafe { std::mem::zeroed() }; n];
    let kq = ep.host.as_raw_fd();
    let deadline = t.deadline(timeout.map(|ts| {
        let now = std::time::Instant::now();
        now.checked_add(std::time::Duration::new(ts.tv_sec.max(0) as u64, ts.tv_nsec.clamp(0, 999_999_999) as u32)).unwrap_or(now + std::time::Duration::from_secs(1 << 32))
    }));
    // Asked-for events only (a wait that comes to nothing waits on, as
    // on Linux), a little later if what came was not what was asked for.
    let mut pause = std::time::Duration::from_micros(50);
    loop {
        let got = wait(p, t, kq, &mut out[..n], deadline)?;
        let timed_out = deadline.is_some_and(|d| std::time::Instant::now() >= d);
        let (written, unasked) = take(p, mem, kq, set, &out[..got], events, maxevents)?;
        if written > 0 || timed_out {
            return Ok(written as i64);
        }
        if unasked {
            let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
            std::thread::sleep(left.map_or(pause, |l| l.min(pause)));
            pause = (pause * 2).min(std::time::Duration::from_millis(5));
        }
    }
}

/// Wait on kqueue `kq` for its events, into `out` (how many), until
/// `deadline`.
fn wait(p: &Process, t: &mut Thread, kq: RawFd, out: &mut [libc::kevent], deadline: Option<std::time::Instant>) -> Result<usize, i64> {
    // The kqueue reads as ready when it has events: the thread sleeps on it
    // where a wakeup can't be missed (see `block`), then takes them.
    loop {
        if p.signal_ready(t) {
            return Err(errno::EINTR);
        }
        let got = ok(super::kfd::now(kq, &[], out) as i64)? as usize;
        if got > 0 || deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Ok(got);
        }
        // A little while before it sleeps (wineserver's next request often
        // comes in microseconds).
        let mut spun = 0;
        if super::block::spin_until(|| {
            spun = super::kfd::now(kq, &[], out).max(0) as usize;
            spun > 0
        }) {
            return Ok(spun);
        }
        let mut fds = vec![libc::pollfd { fd: kq, events: libc::POLLIN, revents: 0 }];
        if super::block::poll(p, t, &mut fds, deadline)?.is_err() {
            // Timed out: whatever came last.
            return Ok(ok(super::kfd::now(kq, &[], out) as i64)? as usize);
        }
    }
}

/// Write the epoll_events for kevents `got` to guest memory at `events`
/// (at most `maxevents`): how many, and whether any kevent was for
/// something not asked for.
fn take<M: GuestMemory + ?Sized>(p: &Process, mem: &M, kq: RawFd, set: &Mutex<BTreeMap<i32, Interest>>, got: &[libc::kevent], events: u64, maxevents: u64) -> Result<(u64, bool), i64> {
    let mut set = set.lock().unwrap_or_else(|e| e.into_inner());
    // One epoll_event per guest fd, in the order kqueue reported them,
    // with the host fd its filters are on.
    let mut ready: Vec<(i32, u32, usize)> = Vec::new();
    for ev in got {
        let fd = ev.udata as usize as i32;
        let live = match set.get(&fd) {
            // A file since closed under this number but still open (a dup,
            // a fork's child): its filters stay, and Linux reports it
            // still, under the data it was added with.
            Some(i) if stale(p, fd, i) => true,
            Some(_) => p.fds.get(fd as u64).is_ok_and(|f| f.host.as_raw_fd() as usize == ev.ident),
            None => false,
        };
        if !live {
            // A filter on a file no entry is for now (its entry deleted or
            // replaced while it was still open elsewhere): off.
            let change = libc::kevent { flags: libc::EV_DELETE | libc::EV_RECEIPT, ..*ev };
            let mut result = change;
            super::kfd::now(kq, &[change], std::slice::from_mut(&mut result));
            continue;
        }
        let mut bits = 0;
        if ev.flags & libc::EV_ERROR != 0 {
            bits |= EPOLLERR;
        } else if ev.filter == libc::EVFILT_READ {
            bits |= EPOLLIN;
            if ev.flags & libc::EV_EOF != 0 {
                bits |= EPOLLRDHUP | EPOLLHUP;
            }
        } else if ev.filter == libc::EVFILT_WRITE {
            bits |= if ev.flags & libc::EV_EOF != 0 { EPOLLERR } else { EPOLLOUT };
        }
        match ready.iter_mut().find(|(f, ..)| *f == fd) {
            Some((_, b, _)) => *b |= bits,
            None => ready.push((fd, bits, ev.ident)),
        }
    }
    let (mut written, mut unasked) = (0u64, false);
    for (fd, bits, ident) in ready {
        if written == maxevents {
            break;
        }
        let Some(interest) = set.get_mut(&fd) else { continue };
        // What was asked for, plus errors and hangups (always reported).
        let bits = bits & (interest.events | EPOLLERR | EPOLLHUP);
        if bits == 0 {
            unasked = true;
            continue;
        }
        let mut rec = [0u8; EVENT_SIZE as usize];
        rec[..4].copy_from_slice(&bits.to_le_bytes());
        rec[8..].copy_from_slice(&interest.data.to_le_bytes());
        mem.write(events + written * EVENT_SIZE, &rec)?;
        written += 1;
        if interest.events & EPOLLONESHOT != 0 {
            // Disarmed until EPOLL_CTL_MOD re-arms it.
            interest.events = 0;
            let _ = register(kq, ident as RawFd, fd, None);
        }
    }
    Ok((written, unasked))
}
