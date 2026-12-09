//! Sockets. Unix-domain sockets are the priority (Wayland runs over one, with
//! buffers passed as `SCM_RIGHTS` fds); IPv4 and IPv6 addresses are
//! translated too. Linux and Darwin differ in `sockaddr` (Darwin has a length
//! byte), `cmsghdr` (16 vs 12 bytes, 8- vs 4-byte padding), message flags and
//! socket option numbers, so everything is translated at this boundary.

#![allow(clippy::too_many_arguments)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::{block, gather, iov_len, iovecs, io::set_nonblocking, ok, scatter, Process, Thread, MAX_IO};
use crate::{
    abi::net::*,
    errno,
    fs::{FdEntry, Target},
    memory::{GuestMemory, GuestMemoryExt},
};

/// Room for any host socket address.
const SOCKADDR_MAX: usize = std::mem::size_of::<libc::sockaddr_storage>();
/// Most control data we'll copy in from the guest.
const CONTROL_MAX: u64 = 64 << 10;

fn ignore_sigpipe(host: i32) {
    // The runtime ignores SIGPIPE too; this makes it hold for each socket even
    // when this crate is used elsewhere (its tests, for one).
    let on: libc::c_int = 1;
    unsafe {
        libc::setsockopt(host, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&on as *const i32).cast(), 4);
    }
}

/// Install a new host socket as a guest fd, applying SOCK_* flags.
fn install(p: &Process, host: OwnedFd, flags: u64) -> Result<i64, i64> {
    ignore_sigpipe(host.as_raw_fd());
    // Set or clear: Darwin's accept inherits O_NONBLOCK from the listener.
    set_nonblocking(host.as_raw_fd(), flags & SOCK_NONBLOCK != 0)?;
    Ok(p.fds.insert(FdEntry::new(host).cloexec(flags & SOCK_CLOEXEC != 0)))
}

fn host_domain(domain: u64) -> Result<i32, i64> {
    match domain as u16 {
        AF_UNIX => Ok(libc::AF_UNIX),
        AF_INET => Ok(libc::AF_INET),
        AF_INET6 => Ok(libc::AF_INET6),
        _ => Err(errno::EAFNOSUPPORT),
    }
}

/// Linux's default socket buffer size (`net.core.wmem_default`).
const LINUX_BUFFER: libc::c_int = 212_992;

/// Give a host Unix stream socket Linux's buffers. macOS's are 8 KiB: an X
/// client sending an image (`PutImage`, a software-rendered Vulkan frame:
/// 9 MB at 1920x1200) then fills the socket every 8 KiB and waits for the
/// server to read it, a wake on both sides each time, ~3,900 a frame.
/// Sockets accepted from a listener take its sizes.
fn linux_stream_buffers(host: i32) {
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        unsafe { libc::setsockopt(host, libc::SOL_SOCKET, opt, (&LINUX_BUFFER as *const libc::c_int).cast(), 4) };
    }
}

pub(super) fn socket(p: &Process, domain: u64, ty: u64, proto: u64) -> Result<i64, i64> {
    if ty & !(SOCK_TYPE_MASK | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return Err(errno::EINVAL);
    }
    if domain as u16 == super::netlink::AF_NETLINK {
        return super::netlink::socket(p, ty & SOCK_TYPE_MASK, proto, ty & SOCK_NONBLOCK != 0, ty & SOCK_CLOEXEC != 0);
    }
    // SOCK_STREAM, SOCK_DGRAM, SOCK_RAW and SOCK_SEQPACKET match Darwin's.
    let fd = ok(unsafe { libc::socket(host_domain(domain)?, (ty & SOCK_TYPE_MASK) as i32, proto as i32) } as i64)?;
    made(&[fd as i32], false);
    if domain as u16 == AF_UNIX && (ty & SOCK_TYPE_MASK) as i32 == libc::SOCK_STREAM {
        linux_stream_buffers(fd as i32);
    }
    install(p, unsafe { OwnedFd::from_raw_fd(fd as i32) }, ty)
}

/// New host sockets (SOCK_SEQPACKET ones or not): what a closed socket
/// with the same identity left (the kernel reuses them) is forgotten.
fn made(hosts: &[i32], seqpacket: bool) {
    let ids: Vec<u64> = hosts.iter().filter_map(|&h| inode(h)).collect();
    {
        let mut known = SEQPACKET.lock().unwrap_or_else(|e| e.into_inner());
        known.retain(|id| !ids.contains(id));
        if seqpacket {
            known.extend(&ids);
        }
    }
    let mut c = creds::lock();
    for &id in &ids {
        c.forget(id);
    }
}

/// SOCK_SEQPACKET (macOS has no Unix seqpacket sockets).
const SOCK_SEQPACKET: u64 = 5;

/// The SOCK_SEQPACKET sockets this process made (as host datagram sockets),
/// by identity (`inode`), so as to say what they are. Passed to another process, they're
/// datagram sockets there, which is the same but for `SO_TYPE` and the
/// error a send to a closed peer gives.
static SEQPACKET: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// A host socket's identity (macOS gives sockets no inode).
fn inode(host: i32) -> Option<u64> {
    crate::fs::socket_ids(host).map(|(so, _)| so)
}

/// A connected Unix socket's peer's identity.
fn peer(host: i32) -> Option<u64> {
    crate::fs::socket_ids(host).map(|(_, peer)| peer).filter(|&p| p != 0)
}

/// `SO_PASSCRED` and `SCM_CREDENTIALS` for the connected Unix datagram
/// (and SOCK_SEQPACKET) sockets of a host: who sent each message. The host
/// can't say (every process of the host is one Mac process), so the sender
/// queues its credentials for the peer (by the kernel's identity of it) as
/// it sends, and a receiver that
/// asked for them (`SO_PASSCRED`) takes them, message by message. Chromium's
/// zygote learns its children's pids this way: each child pings the browser
/// over such a pair, and the browser reads the pid from the credentials.
///
/// Every send and receive on such a socket (`write` and `read` too) queues
/// or takes them ([`super::send_as`], [`super::recv_at`]), and a datagram's
/// send and its receipt each hold the lock across the host call, so the
/// queue's order is the messages'. A message that came without (sent before
/// the end asked, or by a host program) would shift the rest: what's left
/// is dropped once the receiver has taken everything there is.
mod creds {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex, MutexGuard,
    };

    #[derive(Default)]
    pub(super) struct Creds {
        /// The ends that asked for credentials.
        passcred: HashSet<u64>,
        /// The credentials (pid, uid, gid) of the messages waiting at each
        /// end that asked, in the order sent; each with its number, and
        /// whether its message has gone (a stream's send queues first).
        queued: HashMap<u64, VecDeque<(u64, [i32; 3], bool)>>,
        next: u64,
    }

    static CREDS: LazyLock<Mutex<Creds>> = LazyLock::new(Default::default);

    /// Whether any end asked: what sends and receives look at first, before
    /// they ask the kernel which sockets they're on.
    static ANY: AtomicBool = AtomicBool::new(false);

    pub(super) fn lock() -> MutexGuard<'static, Creds> {
        CREDS.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn in_use() -> bool {
        ANY.load(Ordering::Relaxed)
    }

    impl Creds {
        /// A new socket: what an old one with its identity left goes.
        pub(super) fn forget(&mut self, end: u64) {
            self.passcred.remove(&end);
            self.queued.remove(&end);
            ANY.store(!self.passcred.is_empty(), Ordering::Relaxed);
        }

        pub(super) fn set_passcred(&mut self, end: u64, on: bool) {
            if on {
                self.passcred.insert(end);
            } else {
                self.passcred.remove(&end);
                self.queued.remove(&end);
            }
            ANY.store(!self.passcred.is_empty(), Ordering::Relaxed);
        }

        pub(super) fn passcred(&self, end: u64) -> bool {
            self.passcred.contains(&end)
        }

        /// Queue the credentials of a message about to be sent to `peer`,
        /// if it wants them: the number to take them back by.
        pub(super) fn sending(&mut self, peer: u64, cred: [i32; 3]) -> Option<(u64, u64)> {
            if !self.passcred.contains(&peer) {
                return None;
            }
            self.next += 1;
            let n = self.next;
            let q = self.queued.entry(peer).or_default();
            // A bound: a receiver that never reads them.
            if q.len() >= 4096 {
                q.pop_front();
            }
            q.push_back((n, cred, false));
            Some((peer, n))
        }

        /// The send happened.
        pub(super) fn sent(&mut self, (peer, n): (u64, u64)) {
            if let Some(e) = self.queued.get_mut(&peer).and_then(|q| q.iter_mut().find(|e| e.0 == n)) {
                e.2 = true;
            }
        }

        /// The send didn't happen.
        pub(super) fn unsend(&mut self, (peer, n): (u64, u64)) {
            if let Some(q) = self.queued.get_mut(&peer) {
                q.retain(|&(m, ..)| m != n);
            }
        }

        /// The credentials of the next message at `end`, taken (or, for a
        /// peek, left). `drained`: nothing is left to receive there, so
        /// nothing should be queued either, but for sends still under way.
        pub(super) fn received(&mut self, end: u64, peek: bool, drained: bool) -> Option<[i32; 3]> {
            let q = self.queued.get_mut(&end)?;
            if peek {
                return q.front().map(|&(_, c, _)| c);
            }
            let cred = q.pop_front().map(|(_, c, _)| c);
            if drained {
                q.retain(|&(.., sent)| !sent);
            }
            cred
        }
    }
}

/// The identity of socket `host`'s end if it asked for its messages'
/// credentials (`SO_PASSCRED`).
pub(super) fn passcred_end(host: i32) -> Option<u64> {
    if !creds::in_use() {
        return None;
    }
    inode(host).filter(|&end| creds::lock().passcred(end))
}

/// Send on `host` as [`send_waiting`] does, with the sender's credentials
/// queued for the peer if it asked for them. A datagram socket's queue
/// stays locked across each attempt, so racing senders queue theirs in the
/// order their messages go; such a send doesn't wait (a full peer is
/// ENOBUFS, waited out unlocked). A stream's send may wait, and its bytes
/// run together anyway: it queues first, and what it queued isn't dropped
/// with a drained receiver's leftovers until the send is done.
pub(super) fn send_as(p: &Process, host: i32, dontwait: bool, mut send: impl FnMut() -> isize) -> Result<i64, i64> {
    let to = if creds::in_use() { peer(host) } else { None };
    let Some(to) = to.filter(|&to| creds::lock().passcred(to)) else {
        return send_waiting(host, dontwait, send);
    };
    let cred = own_creds(p);
    if host_unix_dgram(host) {
        return send_waiting_with(host, dontwait, || {
            let mut c = creds::lock();
            let queued = c.sending(to, cred);
            let n = ok(send() as i64);
            if let Some(q) = queued {
                if n.is_ok() { c.sent(q) } else { c.unsend(q) }
            }
            n
        });
    }
    let queued = creds::lock().sending(to, cred);
    let n = send_waiting(host, dontwait, send);
    if let Some(q) = queued {
        let mut c = creds::lock();
        if n.is_ok() { c.sent(q) } else { c.unsend(q) }
    }
    n
}

/// Receive at `end` (socket `host`, which asked for credentials, see
/// [`passcred_end`]) with `recv`, given flags to add: the count, and the
/// credentials of the message (None: not known). The message and its
/// credentials are taken under the queue's lock, so the attempt doesn't
/// wait (MSG_DONTWAIT); if another reader got there first, `blocking` waits
/// with `wait` and tries again.
pub(super) fn recv_at(end: u64, host: i32, peek: bool, blocking: bool, mut wait: impl FnMut() -> Result<(), i64>, mut recv: impl FnMut(i32) -> isize) -> Result<(i64, Option<[i32; 3]>), i64> {
    loop {
        let mut c = creds::lock();
        match ok(recv(libc::MSG_DONTWAIT) as i64) {
            Err(errno::EAGAIN) if blocking => {
                drop(c);
                wait()?;
            }
            Err(e) => return Err(e),
            Ok(n) => {
                let mut pf = libc::pollfd { fd: host, events: libc::POLLIN, revents: 0 };
                let drained = !peek && unsafe { libc::poll(&mut pf, 1, 0) } == 0;
                return Ok((n, c.received(end, peek, drained)));
            }
        }
    }
}

/// Whether a call on `host` (with `flags`) should wait: no MSG_DONTWAIT
/// and the file not nonblocking.
fn blocking(host: i32, flags: u64) -> bool {
    flags & MSG_DONTWAIT == 0 && unsafe { libc::fcntl(host, libc::F_GETFL) } & libc::O_NONBLOCK == 0
}

/// The credentials a message from `p` carries.
fn own_creds(p: &Process) -> [i32; 3] {
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    [p.pid as i32, uid as i32, gid as i32]
}

/// Whether guest fd `fd` is a Unix datagram socket on the host (as
/// SOCK_SEQPACKET sockets are made).
pub(super) fn unix_dgram(p: &Process, fd: u64) -> bool {
    p.fds.host(fd).is_ok_and(host_unix_dgram)
}

fn host_unix_dgram(host: i32) -> bool {
    let (mut ty, mut len) = (0i32, 4u32);
    let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut alen = SOCKADDR_MAX as u32;
    unsafe {
        libc::getsockopt(host, libc::SOL_SOCKET, libc::SO_TYPE, (&mut ty as *mut i32).cast(), &mut len) == 0
            && ty == libc::SOCK_DGRAM
            && libc::getsockname(host, (&mut addr as *mut libc::sockaddr_storage).cast(), &mut alen) == 0
            && addr.ss_family as i32 == libc::AF_UNIX
    }
}

/// Whether guest fd `fd` is a SOCK_SEQPACKET socket this process made.
pub(super) fn is_seqpacket(p: &Process, fd: u64) -> bool {
    let Ok(host) = p.fds.host(fd) else { return false };
    let Some(ino) = inode(host).filter(|_| host_unix_dgram(host)) else { return false };
    SEQPACKET.lock().unwrap_or_else(|e| e.into_inner()).contains(&ino)
}

/// Send on `host` with `send`. A Unix datagram socket (a SOCK_SEQPACKET
/// one) whose peer's queue is full fails on macOS (ENOBUFS), where Linux's
/// seqpacket blocks until there's room: so wait, a little at a time (its
/// POLLOUT says nothing of the peer's queue), or EAGAIN if it mustn't.
pub(super) fn send_waiting(host: i32, dontwait: bool, mut send: impl FnMut() -> isize) -> Result<i64, i64> {
    send_waiting_with(host, dontwait, || ok(send() as i64))
}

/// [`send_waiting`], for a `send` that says its own errno.
fn send_waiting_with(host: i32, dontwait: bool, mut send: impl FnMut() -> Result<i64, i64>) -> Result<i64, i64> {
    let mut pause = std::time::Duration::from_micros(50);
    loop {
        match send() {
            Err(errno::ENOBUFS) if host_unix_dgram(host) => {
                let nonblocking = unsafe { libc::fcntl(host, libc::F_GETFL) } & libc::O_NONBLOCK != 0;
                if dontwait || nonblocking {
                    return Err(errno::EAGAIN);
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(std::time::Duration::from_millis(5));
            }
            r => return r,
        }
    }
}

/// A pair of connected Unix sockets. SOCK_SEQPACKET (Firefox's sandbox
/// broker) is a host datagram pair: messages keep their boundaries, and fds
/// pass with them, as with seqpacket; a closed peer is told apart in
/// `dispatch` (reads see the end of the file).
pub(super) fn socketpair<M: GuestMemory + ?Sized>(p: &Process, mem: &M, domain: u64, ty: u64, proto: u64, sv: u64) -> Result<i64, i64> {
    if domain as u16 != AF_UNIX {
        return Err(errno::EAFNOSUPPORT);
    }
    let seqpacket = ty & SOCK_TYPE_MASK == SOCK_SEQPACKET;
    let host_ty = if seqpacket { libc::SOCK_DGRAM } else { (ty & SOCK_TYPE_MASK) as i32 };
    let mut host = [0; 2];
    ok(unsafe { libc::socketpair(libc::AF_UNIX, host_ty, proto as i32, host.as_mut_ptr()) } as i64)?;
    made(&host, seqpacket);
    if host_ty == libc::SOCK_STREAM {
        for h in host {
            linux_stream_buffers(h);
        }
    }
    if seqpacket {
        // Linux's default buffers. macOS's (2 KiB) also cap a datagram's
        // size, and Firefox's fork server sends far bigger messages.
        for h in host {
            let (snd, rcv): (libc::c_int, libc::c_int) = (212_992, 2 * 212_992);
            unsafe {
                libc::setsockopt(h, libc::SOL_SOCKET, libc::SO_SNDBUF, (&snd as *const i32).cast(), 4);
                libc::setsockopt(h, libc::SOL_SOCKET, libc::SO_RCVBUF, (&rcv as *const i32).cast(), 4);
            }
        }
    }
    let owned = host.map(|h| unsafe { OwnedFd::from_raw_fd(h) });
    let mut nums = [0i32; 2];
    for (i, h) in owned.into_iter().enumerate() {
        nums[i] = install(p, h, ty)? as i32;
    }
    let bytes: Vec<u8> = nums.iter().flat_map(|n| n.to_le_bytes()).collect();
    if let Err(e) = mem.write(sv, &bytes) {
        for n in nums {
            p.fds.remove(n as u64).ok();
        }
        return Err(e.into());
    }
    Ok(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &[u8]) -> Option<Vec<u8>> {
    s.chunks(2)
        .map(|c| std::str::from_utf8(c).ok().and_then(|c| u8::from_str_radix(c, 16).ok()))
        .collect()
}

/// Where short aliases for long socket directories live (see
/// [`short_socket_path`]).
fn alias_base() -> Vec<u8> {
    format!("/tmp/macwl-{}/s", unsafe { libc::getuid() }).into_bytes()
}

/// A Unix socket path too long for Darwin's `sun_path` (104 bytes, NUL
/// included, where Linux's holds 108, and a guest path can grow on its
/// way to the host's) as one through a short alias of its directory: a
/// symlink `/tmp/macwl-UID/s/HASH` to the directory, which `bind` and
/// `connect` follow. (Darwin has no public `bindat`/`connectat`.)
fn short_socket_path(path: &[u8]) -> Result<Vec<u8>, i64> {
    use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};
    let slash = path.iter().rposition(|&b| b == b'/').ok_or(errno::ENAMETOOLONG)?;
    let (dir, name) = (if slash == 0 { &b"/"[..] } else { &path[..slash] }, &path[slash + 1..]);
    // FNV-1a of the directory: a name for its alias.
    let hash = dir.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    let base = alias_base();
    let base_path = std::path::Path::new(std::ffi::OsStr::from_bytes(&base));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(base_path).map_err(|e| errno::from_io(&e))?;
    // Ours alone: not another user's, nor a symlink planted in /tmp.
    let meta = std::fs::symlink_metadata(base_path).map_err(|e| errno::from_io(&e))?;
    if !meta.is_dir() || std::os::unix::fs::MetadataExt::uid(&meta) != unsafe { libc::getuid() } {
        return Err(errno::ENAMETOOLONG);
    }
    let alias = base_path.join(format!("{hash:016x}"));
    let target = std::path::Path::new(std::ffi::OsStr::from_bytes(dir));
    if std::fs::read_link(&alias).ok().as_deref() != Some(target) {
        let _ = std::fs::remove_file(&alias);
        match std::os::unix::fs::symlink(target, &alias) {
            Ok(()) => {}
            // Made meanwhile by another thread or host: fine if it's right.
            Err(_) if std::fs::read_link(&alias).ok().as_deref() == Some(target) => {}
            Err(e) => return Err(errno::from_io(&e)),
        }
    }
    let short = [alias.as_os_str().as_bytes(), b"/", name].concat();
    if short.len() >= 104 {
        return Err(errno::ENAMETOOLONG);
    }
    Ok(short)
}

/// A host socket path through an alias of [`short_socket_path`]'s as the
/// path it stands for.
fn unalias_socket_path(path: &[u8]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let base = alias_base();
    let Some(rest) = path.strip_prefix(base.as_slice()).and_then(|r| r.strip_prefix(b"/")) else { return path.to_vec() };
    let Some(slash) = rest.iter().position(|&b| b == b'/') else { return path.to_vec() };
    let alias = [&base[..], b"/", &rest[..slash]].concat();
    match std::fs::read_link(std::ffi::OsStr::from_bytes(&alias)) {
        Ok(dir) => [dir.as_os_str().as_bytes(), &rest[slash..]].concat(),
        Err(_) => path.to_vec(),
    }
}

/// A guest `sockaddr` as a host one. Unix paths go through the guest
/// filesystem; abstract names (leading NUL, Linux-only) become files in the
/// runtime's private directory.
fn addr_to_host<M: GuestMemory + ?Sized>(p: &Process, mem: &M, addr: u64, len: u64) -> Result<Vec<u8>, i64> {
    if !(2..=SOCKADDR_MAX as u64).contains(&len) {
        return Err(errno::EINVAL);
    }
    let mut raw = vec![0u8; len as usize];
    mem.read(addr, &mut raw)?;
    match u16::from_le_bytes([raw[0], raw[1]]) {
        AF_UNIX => {
            let path = &raw[2..];
            let host_path = if path.first() == Some(&0) {
                let dir = p.fs.private_dir("abstract")?;
                dir.join(hex(&path[1..])).into_os_string().into_encoded_bytes()
            } else {
                let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
                if end == 0 {
                    return Err(errno::EINVAL);
                }
                // bind creates the last component, connect follows it.
                match p.fs.resolve(&p.fds, crate::abi::at::FDCWD as u64, &path[..end], true)?.target {
                    Target::Host(h) => h.into_bytes(),
                    Target::Proc(_) | Target::Shm(_) | Target::Dev(_) => return Err(errno::ECONNREFUSED),
                }
            };
            // Darwin's sun_path holds 104 bytes, NUL included.
            let host_path = if host_path.len() >= 104 { short_socket_path(&host_path)? } else { host_path };
            let mut out = vec![0u8, libc::AF_UNIX as u8];
            out.extend_from_slice(&host_path);
            out.push(0);
            out[0] = out.len() as u8;
            Ok(out)
        }
        AF_INET if len >= 16 => Ok([&[16, libc::AF_INET as u8], &raw[2..16]].concat()),
        AF_INET6 if len >= 28 => Ok([&[28, libc::AF_INET6 as u8], &raw[2..28]].concat()),
        AF_INET | AF_INET6 => Err(errno::EINVAL),
        _ => Err(errno::EAFNOSUPPORT),
    }
}

/// A host `sockaddr` (of `len` bytes) as the guest's.
fn addr_to_guest(p: &Process, host: &[u8]) -> Vec<u8> {
    if host.len() < 2 {
        return AF_UNIX.to_le_bytes().to_vec(); // unnamed
    }
    match host[1] as i32 {
        libc::AF_UNIX => {
            let path = &host[2..host.len().min(host[0].max(2) as usize)];
            let path = &path[..path.iter().position(|&b| b == 0).unwrap_or(path.len())];
            let mut out = AF_UNIX.to_le_bytes().to_vec();
            if path.is_empty() {
                return out;
            }
            if let Ok(dir) = p.fs.private_dir("abstract") {
                let dir = dir.into_os_string().into_encoded_bytes();
                if let Some(name) = path.strip_prefix(dir.as_slice()).and_then(|n| n.strip_prefix(b"/")).and_then(unhex) {
                    out.push(0);
                    out.extend(name);
                    return out;
                }
            }
            out.extend(p.fs.guest_path_of_host(&unalias_socket_path(path)));
            out.push(0);
            out
        }
        libc::AF_INET => [&AF_INET.to_le_bytes()[..], &host[2..16.min(host.len())]].concat(),
        libc::AF_INET6 => [&AF_INET6.to_le_bytes()[..], &host[2..28.min(host.len())]].concat(),
        _ => AF_UNIX.to_le_bytes().to_vec(),
    }
}

/// Store an address for the guest with Linux's in/out length convention:
/// copy at most `*len_ptr` bytes, then set `*len_ptr` to the full length.
fn put_addr<M: GuestMemory + ?Sized>(mem: &M, addr: u64, len_ptr: u64, bytes: &[u8]) -> Result<(), i64> {
    if addr == 0 || len_ptr == 0 {
        return Ok(());
    }
    let cap: u32 = mem.read_pod(len_ptr)?;
    mem.write(addr, &bytes[..bytes.len().min(cap as usize)])?;
    mem.write(len_ptr, &(bytes.len() as u32).to_le_bytes())?;
    Ok(())
}

pub(super) fn bind<M: GuestMemory + ?Sized>(p: &Process, mem: &M, fd: u64, addr: u64, len: u64) -> Result<i64, i64> {
    if super::netlink::is_netlink(p, fd) {
        let mut a = vec![0u8; len.min(SOCKADDR_MAX as u64) as usize];
        mem.read(addr, &mut a)?;
        return super::netlink::bind(p, fd, &a);
    }
    let host = addr_to_host(p, mem, addr, len)?;
    let sock = p.fds.host(fd)?;
    // An abstract name is a file standing in for it, which stays when its
    // socket goes, where Linux frees the name with the socket (X servers
    // bind theirs again at every start). So whoever has the name holds a
    // lock on a file beside it while its socket is open (and while its
    // process lives): a name whose lock is free is free.
    let lock = if is_abstract(p, &host) { Some(abstract_lock(&host)?) } else { None };
    let mut bound = unsafe { libc::bind(sock, host.as_ptr().cast(), host.len() as u32) };
    if bound < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EADDRINUSE) && lock.is_some() {
        let path: Vec<u8> = host[2..].iter().copied().take_while(|&b| b != 0).collect();
        if let Ok(path) = std::ffi::CString::new(path) {
            unsafe { libc::unlink(path.as_ptr()) };
        }
        bound = unsafe { libc::bind(sock, host.as_ptr().cast(), host.len() as u32) };
    }
    ok(bound as i64)?;
    if let Some(lock) = lock {
        p.fds.get(fd)?.on_close(Box::new(move || drop(lock)));
    }
    // A Unix socket's file gets the process's umask, as on Linux (the
    // host's own may not be the process's).
    if host.len() > 2 && host[1] as i32 == libc::AF_UNIX {
        let path: Vec<u8> = host[2..].iter().copied().take_while(|&b| b != 0).collect();
        if let Ok(path) = std::ffi::CString::new(path)
            && !path.is_empty()
        {
            unsafe { libc::chmod(path.as_ptr(), (0o777 & !p.umask()) as libc::mode_t) };
        }
    }
    Ok(0)
}

/// Whether host address `host` stands in for an abstract name.
fn is_abstract(p: &Process, host: &[u8]) -> bool {
    let Ok(dir) = p.fs.private_dir("abstract") else { return false };
    host.len() > 2 && host[1] as i32 == libc::AF_UNIX && host[2..].starts_with(dir.as_os_str().as_encoded_bytes())
}

/// The lock on abstract name `host` (its host address), taken: EADDRINUSE
/// if a socket that's still open has it.
fn abstract_lock(host: &[u8]) -> Result<OwnedFd, i64> {
    let path: Vec<u8> = host[2..].iter().copied().take_while(|&b| b != 0).chain(*b".lock").collect();
    let path = std::ffi::CString::new(path).map_err(|_| errno::EINVAL)?;
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC, 0o600) };
    if fd < 0 {
        return Err(errno::from_io(&std::io::Error::last_os_error()));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(errno::EADDRINUSE);
    }
    Ok(fd)
}

/// `connect`. A connection that takes time (TCP) isn't waited for in the
/// host's `connect`: the socket connects nonblocking, and the call waits for
/// it to become writable as any wait does (`block`: where no wake is missed,
/// or parked), then reads how it went. Made again after a parked wait, it
/// carries on with the connection under way.
pub(super) fn connect<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, addr: u64, len: u64) -> Result<i64, i64> {
    if super::netlink::is_netlink(p, fd) {
        return Ok(0); // the kernel is the only peer
    }
    let target = addr_to_host(p, mem, addr, len)?;
    let file = p.fds.get(fd)?;
    let host = p.fds.host(fd)?;
    if !t.retrying() {
        let flags = unsafe { libc::fcntl(host, libc::F_GETFL) };
        let guest_nonblock = flags >= 0 && flags & libc::O_NONBLOCK != 0;
        if !guest_nonblock {
            unsafe { libc::fcntl(host, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }
        let r = unsafe { libc::connect(host, target.as_ptr().cast(), target.len() as u32) };
        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if !guest_nonblock {
            unsafe { libc::fcntl(host, libc::F_SETFL, flags) };
        }
        if r == 0 {
            return Ok(0);
        }
        if e != libc::EINPROGRESS || guest_nonblock {
            return Err(errno::from_darwin(e));
        }
    }
    let mut waited = false;
    loop {
        // How it went, once it has: an error, or connected.
        let mut err: libc::c_int = 0;
        let mut elen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        if unsafe { libc::getsockopt(host, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut err).cast(), &mut elen) } == 0 && err != 0 {
            return Err(errno::from_darwin(err));
        }
        let mut peer = [0u8; SOCKADDR_MAX];
        let mut plen = peer.len() as u32;
        if unsafe { libc::getpeername(host, peer.as_mut_ptr().cast(), &mut plen) } == 0 {
            return Ok(0);
        }
        if waited {
            // Writable, yet neither connected nor failing: it was refused.
            return Err(errno::ECONNREFUSED);
        }
        waited = true;
        // Interrupted: EINTR, the connection carrying on, as on Linux.
        block::ready(p, t, &file, libc::POLLOUT)?;
    }
}

pub(super) fn accept4<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, addr: u64, len_ptr: u64, flags: u64) -> Result<i64, i64> {
    if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 {
        return Err(errno::EINVAL);
    }
    let mut buf = [0u8; SOCKADDR_MAX];
    let mut len = buf.len() as u32;
    block::ready(p, t, &p.fds.get(fd)?, libc::POLLIN)?;
    let host = ok(unsafe { libc::accept(p.fds.host(fd)?, buf.as_mut_ptr().cast(), &mut len) } as i64)? as i32;
    made(&[host], false);
    let n = install(p, unsafe { OwnedFd::from_raw_fd(host) }, flags)?;
    let guest = addr_to_guest(p, &buf[..len as usize]);
    if let Err(e) = put_addr(mem, addr, len_ptr, &guest) {
        p.fds.remove(n as u64).ok();
        return Err(e);
    }
    Ok(n)
}

pub(super) fn getname<M: GuestMemory + ?Sized>(p: &Process, mem: &M, fd: u64, addr: u64, len_ptr: u64, peer: bool) -> Result<i64, i64> {
    if super::netlink::is_netlink(p, fd) {
        put_addr(mem, addr, len_ptr, &super::netlink::name(p, fd, peer)?)?;
        return Ok(0);
    }
    let mut buf = [0u8; SOCKADDR_MAX];
    let mut len = buf.len() as u32;
    let host = p.fds.host(fd)?;
    let r = if peer {
        unsafe { libc::getpeername(host, buf.as_mut_ptr().cast(), &mut len) }
    } else {
        unsafe { libc::getsockname(host, buf.as_mut_ptr().cast(), &mut len) }
    };
    ok(r as i64)?;
    put_addr(mem, addr, len_ptr, &addr_to_guest(p, &buf[..len as usize]))?;
    Ok(0)
}

/// Linux `MSG_*` flags for send/recv calls as Darwin's. MSG_NOSIGNAL needs
/// nothing (SIGPIPE is ignored); MSG_CMSG_CLOEXEC is applied when fds are
/// installed; MSG_TRUNC and MSG_MORE have no Darwin equivalent and are dropped.
fn msg_flags_to_host(flags: u64) -> i32 {
    let mut out = 0;
    for (linux, darwin) in [
        (MSG_OOB, libc::MSG_OOB),
        (MSG_PEEK, libc::MSG_PEEK),
        (MSG_DONTROUTE, libc::MSG_DONTROUTE),
        (MSG_DONTWAIT, libc::MSG_DONTWAIT),
        (MSG_EOR, libc::MSG_EOR),
        (MSG_WAITALL, libc::MSG_WAITALL),
    ] {
        if flags & linux != 0 {
            out |= darwin;
        }
    }
    out
}

/// Darwin `msg_flags` from `recvmsg` as Linux's.
fn msg_flags_to_guest(flags: i32) -> i32 {
    let mut out = 0;
    for (linux, darwin) in [(MSG_OOB, libc::MSG_OOB), (MSG_TRUNC, libc::MSG_TRUNC), (MSG_CTRUNC, libc::MSG_CTRUNC), (MSG_EOR, libc::MSG_EOR)] {
        if flags & darwin != 0 {
            out |= linux;
        }
    }
    out as i32
}

pub(super) fn sendto<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, buf: u64, len: u64, flags: u64, addr: u64, addrlen: u64) -> Result<i64, i64> {
    let mut data = vec![0u8; len.min(MAX_IO) as usize];
    mem.read(buf, &mut data)?;
    if super::netlink::is_netlink(p, fd) {
        return super::netlink::send(p, fd, &data);
    }
    let host_addr = if addr != 0 { Some(addr_to_host(p, mem, addr, addrlen)?) } else { None };
    let (ap, al) = host_addr.as_ref().map_or((std::ptr::null(), 0), |a| (a.as_ptr(), a.len() as u32));
    let host = p.fds.host(fd)?;
    if flags & MSG_DONTWAIT == 0 {
        block::ready(p, t, &p.fds.get(fd)?, libc::POLLOUT)?;
    }
    send_as(p, host, flags & MSG_DONTWAIT != 0, || unsafe { libc::sendto(host, data.as_ptr().cast(), data.len(), msg_flags_to_host(flags), ap.cast(), al) })
}

pub(super) fn recvfrom<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, buf: u64, len: u64, flags: u64, addr: u64, len_ptr: u64) -> Result<i64, i64> {
    let mut data = vec![0u8; len.min(MAX_IO) as usize];
    let mut abuf = [0u8; SOCKADDR_MAX];
    let mut alen = abuf.len() as u32;
    let file = p.fds.get(fd)?;
    if flags & MSG_DONTWAIT == 0 {
        block::ready(p, t, &file, libc::POLLIN)?;
    }
    let host = p.fds.host(fd)?;
    let mut recv = |extra: i32| {
        alen = abuf.len() as u32;
        unsafe { libc::recvfrom(host, data.as_mut_ptr().cast(), data.len(), msg_flags_to_host(flags) | extra, abuf.as_mut_ptr().cast(), &mut alen) }
    };
    // A message's credentials go with it, wanted or not.
    let n = match passcred_end(host) {
        Some(end) => recv_at(end, host, flags & MSG_PEEK != 0, blocking(host, flags), || block::ready(p, t, &file, libc::POLLIN), &mut recv)?.0,
        None => ok(recv(0) as i64)?,
    };
    mem.write(buf, &data[..n as usize])?;
    let from = if super::netlink::is_netlink(p, fd) { super::netlink::kernel_addr() } else { addr_to_guest(p, &abuf[..alen as usize]) };
    put_addr(mem, addr, len_ptr, &from)?;
    Ok(n)
}

/// The guest path of a directory fd received from another process.
fn received_dir_path(p: &Process, host: i32) -> Option<Vec<u8>> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(host, &mut st) } < 0 || st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return None;
    }
    Some(p.fs.guest_path_of_host(&super::path::host_fd_path(host)?))
}

/// Parse Linux control messages; only SCM_RIGHTS is supported. Returns the
/// host fds to pass, and what must stay open until they're sent (the
/// markers of render nodes).
fn guest_rights(p: &Process, control: &[u8]) -> Result<Rights, i64> {
    let mut r = Rights::default();
    let mut off = 0;
    while off + CMSG_HDR as usize <= control.len() {
        let len = u64::from_le_bytes(control[off..off + 8].try_into().unwrap()) as usize;
        let level = i32::from_le_bytes(control[off + 8..off + 12].try_into().unwrap());
        let kind = i32::from_le_bytes(control[off + 12..off + 16].try_into().unwrap());
        // Past the end (not `off + len`, which a huge length wraps).
        if len < CMSG_HDR as usize || len > control.len() - off {
            return Err(errno::EINVAL);
        }
        // Credentials sent explicitly: the receiver gets the sender's
        // anyway (see `creds`), which are all Linux lets an unprivileged
        // sender claim.
        if (level, kind) == (SOL_SOCKET, SCM_CREDENTIALS) {
            off += len.next_multiple_of(8);
            continue;
        }
        if (level, kind) != (SOL_SOCKET, SCM_RIGHTS) {
            p.unimplemented(format!("control message level {level} type {kind}"));
            return Err(errno::EINVAL);
        }
        for fd in control[off + CMSG_HDR as usize..off + len].chunks_exact(4) {
            let fd = i32::from_le_bytes(fd.try_into().unwrap()) as u64;
            if let crate::fs::FileKind::Drm(node) = &p.fds.get(fd)?.kind {
                let marker = render_nodes::marker(node)?;
                r.fds.push(marker.as_raw_fd());
                r.markers.push(marker);
                r.nodes.push(node.clone());
                continue;
            }
            r.fds.push(p.fds.host(fd)?);
        }
        off += len.next_multiple_of(8);
    }
    Ok(r)
}

/// What a message's SCM_RIGHTS pass.
#[derive(Default)]
struct Rights {
    /// The host fds.
    fds: Vec<i32>,
    /// Open until sent: render nodes' markers.
    markers: Vec<OwnedFd>,
    /// Kept until received: the render nodes (an fd in flight keeps its
    /// file open, though the sender closes it at once, as Xwayland does).
    nodes: Vec<std::sync::Arc<crate::drm::node::Node>>,
}

/// Render nodes passed over sockets: DRI3's `DRI3Open`, for one, which
/// Xwayland answers with a render node it opens for the client (Mesa's GLX
/// on DRI3, Zink's without kopper, asks for one). A render node's host fd is
/// only a stand-in (`/dev/null`, `drm::render_entry`) and its state is the
/// guest entry's kind, which a host fd can't carry: the receiver got
/// `/dev/null` (libdrm's `drmGetDevice2` then failed on it: "MESA-LOADER:
/// failed to retrieve device information"). So each goes as a marker, a
/// socket with [`MARK_LOWAT`] (an option Linux programs can't set) known by
/// its identity, and comes back as the same node: the same open file, as on
/// Linux. A marker this host didn't make (sent by another host's process)
/// is a render node opened afresh.
mod render_nodes {
    use std::{
        collections::HashMap,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        sync::{Arc, Mutex, Weak},
    };

    use crate::{drm::node::Node, errno};

    /// `SO_SNDLOWAT` of a marker (receipts have 1847).
    const MARK_LOWAT: i32 = 1848;

    /// The nodes sent, by their markers' identities.
    static SENT: Mutex<Option<HashMap<u64, Weak<Node>>>> = Mutex::new(None);

    /// A marker to send for `node`.
    pub(super) fn marker(node: &Arc<Node>) -> Result<OwnedFd, i64> {
        let mut pair = [0; 2];
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) } != 0 {
            return Err(crate::syscall::last_errno());
        }
        let (mark, other) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        unsafe { libc::fcntl(mark.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        // Before its peer goes: a socket without one takes no options.
        let lowat = MARK_LOWAT;
        if unsafe { libc::setsockopt(mark.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDLOWAT, (&lowat as *const i32).cast(), 4) } != 0 {
            return Err(crate::syscall::last_errno());
        }
        drop(other);
        let id = super::inode(mark.as_raw_fd()).ok_or(errno::ENOMEM)?;
        let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
        let sent = sent.get_or_insert_with(HashMap::new);
        // Nodes no one has open any more are done with.
        sent.retain(|_, n| n.strong_count() > 0);
        sent.insert(id, Arc::downgrade(node));
        Ok(mark)
    }

    /// The node `fd` (just received) stands for, if it's a marker; a peek
    /// leaves it to be received again.
    pub(super) fn received(fd: i32, peek: bool) -> Option<Arc<Node>> {
        let mut v: libc::c_int = 0;
        let mut len = 4 as libc::socklen_t;
        if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDLOWAT, (&mut v as *mut i32).cast(), &mut len) } != 0 || v != MARK_LOWAT {
            return None;
        }
        let id = super::inode(fd);
        let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
        let node = id.and_then(|id| {
            let sent = sent.as_mut()?;
            if peek { sent.get(&id).cloned() } else { sent.remove(&id) }
        });
        // Unknown: a render node opened afresh.
        Some(node.and_then(|n| n.upgrade()).unwrap_or_default())
    }
}

/// Sockets in flight, kept reachable until they arrive.
///
/// XNU's garbage collector for fds in flight (`unp_gc`) gets nesting wrong:
/// a socket sent over a socket that is itself in flight (Firefox sends its
/// fork server one end of a pair, then a child's IPC socket through the
/// other) can be judged unreachable and flushed, and its holder then reads
/// the end of the file at once (the IPC socket), or gets no fd at all. So
/// the sender keeps its own reference to each socket it sends until the
/// message is received, and the message says when: it carries one more fd,
/// a receipt socket marked with [`RECEIPT_LOWAT`] (an option Linux programs
/// can't set), which the receiving runtime closes. The sender watches the
/// receipt's other end and lets go of its references at the end of file.
/// Host programs (the compositor) never see receipts: only sockets get one,
/// and no Wayland request passes a socket.
mod in_flight {
    use std::{
        collections::HashMap,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        sync::{Mutex, OnceLock},
    };

    /// `SO_SNDLOWAT` of a receipt.
    const RECEIPT_LOWAT: i32 = 1847;

    /// References kept until a message arrives, by the fd of the receipt's
    /// other end.
    static HELD: Mutex<Option<HashMap<i32, Held>>> = Mutex::new(None);

    struct Held {
        _watch: OwnedFd,
        _sockets: Vec<OwnedFd>,
        _nodes: Vec<std::sync::Arc<crate::drm::node::Node>>,
    }

    fn is_socket(fd: i32) -> bool {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFSOCK }
    }

    /// Whether `fd`, just received, is a receipt (to close, not deliver).
    pub(super) fn is_receipt(fd: i32) -> bool {
        let mut v: libc::c_int = 0;
        let mut len = 4 as libc::socklen_t;
        unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDLOWAT, (&mut v as *mut i32).cast(), &mut len) == 0 && v == RECEIPT_LOWAT }
    }

    /// A message's receipt, made when it carries sockets.
    pub(super) struct Receipt {
        /// Goes with the message.
        pub(super) sent: OwnedFd,
        watch: OwnedFd,
        sockets: Vec<OwnedFd>,
        /// Render nodes sent (as markers, which are sockets: a message
        /// with one always has a receipt).
        pub(super) nodes: Vec<std::sync::Arc<crate::drm::node::Node>>,
    }

    impl Receipt {
        pub(super) fn new(fds: &[i32]) -> Option<Receipt> {
            let sockets: Vec<OwnedFd> = fds
                .iter()
                .filter(|&&fd| is_socket(fd))
                .filter_map(|&fd| {
                    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
                    (dup >= 0).then(|| unsafe { OwnedFd::from_raw_fd(dup) })
                })
                .collect();
            if sockets.is_empty() {
                return None;
            }
            let mut pair = [0; 2];
            if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) } != 0 {
                return None;
            }
            let (sent, watch) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
            for fd in pair {
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
            let lowat = RECEIPT_LOWAT;
            unsafe { libc::setsockopt(sent.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDLOWAT, (&lowat as *const i32).cast(), 4) };
            Some(Receipt { sent, watch, sockets, nodes: Vec::new() })
        }

        /// The message went: hold its sockets until the receipt closes.
        pub(super) fn sent(self) {
            let Some(kq) = watcher() else { return };
            let watch = self.watch.as_raw_fd();
            HELD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(
                watch,
                Held { _watch: self.watch, _sockets: self.sockets, _nodes: self.nodes },
            );
            let ev = libc::kevent { ident: watch as usize, filter: libc::EVFILT_READ, flags: libc::EV_ADD | libc::EV_ONESHOT, fflags: 0, data: 0, udata: std::ptr::null_mut() };
            if unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
                release(watch);
            }
        }
    }

    fn release(watch: i32) {
        if let Some(held) = HELD.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            held.remove(&watch);
        }
    }

    /// The kqueue a thread waits on for receipts closing.
    fn watcher() -> Option<i32> {
        static KQ: OnceLock<Option<i32>> = OnceLock::new();
        *KQ.get_or_init(|| {
            let kq = unsafe { libc::kqueue() };
            if kq < 0 {
                return None;
            }
            crate::host_threads::spawn("receipts", move || loop {
                    let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
                    if unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut ev, 1, std::ptr::null()) } == 1 {
                        // Nothing is written to a receipt: readable is closed.
                        release(ev.ident as i32);
                    }
                })
                .ok()?;
            Some(kq)
        })
    }
}

pub(super) fn sendmsg<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, msg: u64, flags: u64) -> Result<i64, i64> {
    let m: MsgHdr = mem.read_pod(msg)?;
    let data = gather(mem, &iovecs(mem, m.iov, m.iovlen)?)?;
    if super::netlink::is_netlink(p, fd) {
        return super::netlink::send(p, fd, &data);
    }
    let name = if m.name != 0 && m.namelen > 0 { Some(addr_to_host(p, mem, m.name, m.namelen as u64)?) } else { None };
    let rights = if m.control != 0 && m.controllen > 0 {
        if m.controllen > CONTROL_MAX {
            return Err(errno::ENOBUFS);
        }
        let mut control = vec![0u8; m.controllen as usize];
        mem.read(m.control, &mut control)?;
        guest_rights(p, &control)?
    } else {
        Rights::default()
    };
    let Rights { fds, markers: _markers, nodes } = rights;
    let mut receipt = in_flight::Receipt::new(&fds);
    if let Some(r) = &mut receipt {
        r.nodes = nodes;
    }
    let fds = match &receipt {
        Some(r) => fds.into_iter().chain([r.sent.as_raw_fd()]).collect(),
        None => fds,
    };

    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut _, iov_len: data.len() };
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    if let Some(name) = &name {
        hdr.msg_name = name.as_ptr() as *mut _;
        hdr.msg_namelen = name.len() as u32;
    }
    // u64s keep the buffer aligned for cmsghdr.
    let fd_bytes = (fds.len() * 4) as u32;
    let mut control = vec![0u64; (unsafe { libc::CMSG_SPACE(fd_bytes) } as usize).div_ceil(8)];
    if !fds.is_empty() {
        hdr.msg_control = control.as_mut_ptr().cast();
        hdr.msg_controllen = unsafe { libc::CMSG_SPACE(fd_bytes) };
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&hdr);
            (*c).cmsg_len = libc::CMSG_LEN(fd_bytes);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<i32>(), fds.len());
        }
    }
    let host = p.fds.host(fd)?;
    if flags & MSG_DONTWAIT == 0 {
        block::ready(p, t, &p.fds.get(fd)?, libc::POLLOUT)?;
    }
    let n = send_as(p, host, flags & MSG_DONTWAIT != 0, || unsafe { libc::sendmsg(host, &hdr, msg_flags_to_host(flags)) })?;
    if let Some(r) = receipt {
        r.sent();
    }
    Ok(n)
}

/// `struct mmsghdr` on arm64: a `msghdr`, then the bytes sent or received.
const MMSGHDR: u64 = 64;
const MSG_LEN: u64 = 56;
const MSG_WAITFORONE: u64 = 0x10000;

/// `sendmmsg`: `sendmsg` for each, as far as they go. An error after the
/// first is left for the next call, as Linux does.
pub(super) fn sendmmsg<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, msgs: u64, n: u64, flags: u64) -> Result<i64, i64> {
    let n = n.min(1024);
    for i in 0..n {
        let at = msgs + i * MMSGHDR;
        match sendmsg(p, t, mem, fd, at, flags) {
            Ok(len) => mem.write_pod(at + MSG_LEN, &(len as u32))?,
            Err(e) if i == 0 => return Err(e),
            Err(_) => return Ok(i as i64),
        }
    }
    Ok(n as i64)
}

/// `recvmmsg`: `recvmsg` for each, as far as there's something to take;
/// with MSG_WAITFORONE, only the first waits. (Its timeout isn't kept.)
pub(super) fn recvmmsg<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, msgs: u64, n: u64, flags: u64) -> Result<i64, i64> {
    let n = n.min(1024);
    for i in 0..n {
        let at = msgs + i * MMSGHDR;
        let f = if i > 0 && flags & MSG_WAITFORONE != 0 { flags | MSG_DONTWAIT } else { flags } & !MSG_WAITFORONE;
        match recvmsg(p, t, mem, fd, at, f) {
            Ok(len) => mem.write_pod(at + MSG_LEN, &(len as u32))?,
            Err(e) if i == 0 => return Err(e),
            Err(_) => return Ok(i as i64),
        }
    }
    Ok(n as i64)
}

pub(super) fn recvmsg<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, fd: u64, msg: u64, flags: u64) -> Result<i64, i64> {
    let mut m: MsgHdr = mem.read_pod(msg)?;
    let iov = iovecs(mem, m.iov, m.iovlen)?;
    let mut data = vec![0u8; iov_len(&iov) as usize];
    let mut name = [0u8; SOCKADDR_MAX];
    // Always take up to Linux's per-message maximum from the host, then keep
    // what fits in the guest's buffer: Linux closes the rest and sets
    // MSG_CTRUNC, but Darwin, given no control buffer, drops fds silently.
    const SCM_MAX_FD: u32 = 253;
    let guest_cap = if m.control != 0 { m.controllen.min(CONTROL_MAX) } else { 0 };
    let max_fds = (guest_cap.saturating_sub(CMSG_HDR) / 4) as usize;
    let host_space = unsafe { libc::CMSG_SPACE(SCM_MAX_FD * 4) };
    let mut control = vec![0u64; (host_space as usize).div_ceil(8)];

    let mut hiov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut hiov;
    hdr.msg_iovlen = 1;
    if m.name != 0 {
        hdr.msg_name = name.as_mut_ptr().cast();
        hdr.msg_namelen = name.len() as u32;
    }
    hdr.msg_control = control.as_mut_ptr().cast();
    hdr.msg_controllen = host_space;
    let file = p.fds.get(fd)?;
    if flags & MSG_DONTWAIT == 0 {
        block::ready(p, t, &file, libc::POLLIN)?;
    }
    let host = p.fds.host(fd)?;
    let mut recv = |extra: i32| {
        hdr.msg_namelen = if m.name != 0 { name.len() as u32 } else { 0 };
        hdr.msg_controllen = host_space;
        unsafe { libc::recvmsg(host, &mut hdr, msg_flags_to_host(flags) | extra) }
    };
    // Who sent it, if the socket asked (a peek leaves it for the next).
    let (n, cred) = match passcred_end(host) {
        Some(end) => {
            let (n, cred) = recv_at(end, host, flags & MSG_PEEK != 0, blocking(host, flags), || block::ready(p, t, &file, libc::POLLIN), &mut recv)?;
            (n, Some(cred))
        }
        None => (ok(recv(0) as i64)?, None),
    };

    // Received fds become guest fds, as many as fit.
    let mut received = Vec::new();
    let mut truncated = false;
    if hdr.msg_controllen > 0 {
        let mut c = unsafe { libc::CMSG_FIRSTHDR(&hdr) };
        while !c.is_null() {
            let (level, kind, len) = unsafe { ((*c).cmsg_level, (*c).cmsg_type, (*c).cmsg_len) };
            if (level, kind) == (libc::SOL_SOCKET, libc::SCM_RIGHTS) {
                let count = (len as usize - unsafe { libc::CMSG_LEN(0) } as usize) / 4;
                let first = unsafe { libc::CMSG_DATA(c).cast::<i32>() };
                for i in 0..count {
                    let host = unsafe { OwnedFd::from_raw_fd(first.add(i).read_unaligned()) };
                    if in_flight::is_receipt(host.as_raw_fd()) {
                        continue; // dropping it tells the sender
                    }
                    if received.len() == max_fds {
                        truncated = true; // dropping `host` closes it
                        continue;
                    }
                    // A render node's marker: the node.
                    if let Some(node) = render_nodes::received(host.as_raw_fd(), flags & MSG_PEEK != 0) {
                        let entry = crate::drm::render_entry(node, b"/dev/dri/renderD128".to_vec())?.cloexec(flags & MSG_CMSG_CLOEXEC != 0);
                        received.push(p.fds.insert(entry) as i32);
                        continue;
                    }
                    let mut entry = FdEntry::new(host).cloexec(flags & MSG_CMSG_CLOEXEC != 0);
                    // A directory needs its path to be a dirfd or the target
                    // of fchdir: wineserver opens directories for its
                    // clients, which list them after an fchdir.
                    if let Some(guest) = received_dir_path(p, entry.host.as_raw_fd()) {
                        entry = entry.path(guest);
                    }
                    received.push(p.fds.insert(entry) as i32);
                }
            }
            c = unsafe { libc::CMSG_NXTHDR(&hdr, c) };
        }
    }
    let mut out = Vec::new();
    if !received.is_empty() {
        let len = CMSG_HDR + received.len() as u64 * 4;
        out.extend(len.to_le_bytes());
        out.extend(SOL_SOCKET.to_le_bytes());
        out.extend(SCM_RIGHTS.to_le_bytes());
        out.extend(received.iter().flat_map(|f| f.to_le_bytes()));
        out.resize(len.next_multiple_of(8) as usize, 0);
    }
    // SCM_CREDENTIALS: the sender's, or (one not known: sent by another
    // host's process, or before the socket asked) the nobody Linux gives.
    if let Some(cred) = cred {
        let [pid, uid, gid] = cred.unwrap_or([0, 65534, 65534]);
        let len = CMSG_HDR + 12;
        if out.len() as u64 + len.next_multiple_of(8) <= guest_cap {
            out.extend(len.to_le_bytes());
            out.extend(SOL_SOCKET.to_le_bytes());
            out.extend(SCM_CREDENTIALS.to_le_bytes());
            out.extend([pid, uid, gid].iter().flat_map(|v| v.to_le_bytes()));
            out.resize(out.len().next_multiple_of(8), 0);
        } else {
            truncated = true;
        }
    }
    out.truncate(guest_cap as usize);
    if !out.is_empty() {
        mem.write(m.control, &out)?;
    }
    let controllen = out.len() as u64;

    scatter(mem, &iov, &data[..n as usize])?;
    if m.name != 0 {
        let guest = if super::netlink::is_netlink(p, fd) { super::netlink::kernel_addr() } else { addr_to_guest(p, &name[..hdr.msg_namelen as usize]) };
        let cap = m.namelen as usize;
        mem.write(m.name, &guest[..guest.len().min(cap)])?;
        m.namelen = guest.len() as u32;
    }
    m.controllen = controllen;
    m.flags = msg_flags_to_guest(hdr.msg_flags) | if truncated { MSG_CTRUNC as i32 } else { 0 };
    mem.write_pod(msg, &m)?;
    Ok(n)
}

/// A socket option the guest names, as the host's (level, name).
fn host_option(level: u64, name: u64) -> Option<(i32, i32)> {
    Some(match (level as i32, name) {
        (SOL_SOCKET, SO_REUSEADDR) => (libc::SOL_SOCKET, libc::SO_REUSEADDR),
        (SOL_SOCKET, SO_REUSEPORT) => (libc::SOL_SOCKET, libc::SO_REUSEPORT),
        (SOL_SOCKET, SO_TYPE) => (libc::SOL_SOCKET, libc::SO_TYPE),
        (SOL_SOCKET, SO_ERROR) => (libc::SOL_SOCKET, libc::SO_ERROR),
        (SOL_SOCKET, SO_BROADCAST) => (libc::SOL_SOCKET, libc::SO_BROADCAST),
        (SOL_SOCKET, SO_SNDBUF) => (libc::SOL_SOCKET, libc::SO_SNDBUF),
        (SOL_SOCKET, SO_RCVBUF) => (libc::SOL_SOCKET, libc::SO_RCVBUF),
        (SOL_SOCKET, SO_KEEPALIVE) => (libc::SOL_SOCKET, libc::SO_KEEPALIVE),
        // struct timeval: Linux {i64, i64}, Darwin {i64, i32, pad}; the same
        // bytes on little-endian for any valid usec.
        (SOL_SOCKET, SO_RCVTIMEO) => (libc::SOL_SOCKET, libc::SO_RCVTIMEO),
        (SOL_SOCKET, SO_SNDTIMEO) => (libc::SOL_SOCKET, libc::SO_SNDTIMEO),
        (l, TCP_NODELAY) if l as u64 == IPPROTO_TCP => (libc::IPPROTO_TCP, libc::TCP_NODELAY),
        (l, IPV6_V6ONLY) if l as u64 == IPPROTO_IPV6 => (libc::IPPROTO_IPV6, libc::IPV6_V6ONLY),
        _ => return None,
    })
}

pub(super) fn setsockopt<M: GuestMemory + ?Sized>(p: &Process, mem: &M, fd: u64, level: u64, name: u64, val: u64, len: u64) -> Result<i64, i64> {
    let host = p.fds.host(fd)?;
    // Netlink's own options (groups to join, strict checking, extended
    // acks): taken, and nothing changes.
    if level == super::netlink::SOL_NETLINK && super::netlink::is_netlink(p, fd) {
        return Ok(0);
    }
    if (level as i32, name) == (SOL_SOCKET, SO_PASSCRED) {
        let on: i32 = mem.read_pod(val)?;
        if let Some(end) = inode(host) {
            creds::lock().set_passcred(end, on != 0);
        }
        return Ok(0);
    }
    // ICMP errors on an error queue (MSG_ERRQUEUE), which Darwin hasn't:
    // taken as asked, and never queued. glibc's resolver asks, and gives up
    // on DNS if it can't; a refused port still shows, as ECONNREFUSED from
    // the next recv on a connected socket, which is what it looks for.
    if matches!((level, name), (IPPROTO_IP, IP_RECVERR) | (IPPROTO_IPV6, IPV6_RECVERR)) {
        return Ok(0);
    }
    let Some((hl, hn)) = host_option(level, name) else {
        p.unimplemented(format!("setsockopt level {level} option {name}"));
        return Err(errno::ENOPROTOOPT);
    };
    if len > 64 {
        return Err(errno::EINVAL);
    }
    let mut buf = vec![0u8; len as usize];
    mem.read(val, &mut buf)?;
    ok(unsafe { libc::setsockopt(host, hl, hn, buf.as_ptr().cast(), len as u32) } as i64).map(|_| 0)
}

pub(super) fn getsockopt<M: GuestMemory + ?Sized>(p: &Process, mem: &M, fd: u64, level: u64, name: u64, val: u64, len_ptr: u64) -> Result<i64, i64> {
    let host = p.fds.host(fd)?;
    let cap: u32 = mem.read_pod(len_ptr)?;
    let value: Vec<u8> = match (level as i32, name) {
        (SOL_SOCKET, SO_PEERCRED) => {
            let (mut uid, mut gid) = (0, 0);
            ok(unsafe { libc::getpeereid(host, &mut uid, &mut gid) } as i64)?;
            let mut pid: libc::pid_t = 0;
            let mut plen = 4u32;
            ok(unsafe { libc::getsockopt(host, libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&mut pid as *mut i32).cast(), &mut plen) } as i64)?;
            let cred = Ucred { pid, uid, gid };
            unsafe { crate::abi::as_bytes(&cred) }.to_vec()
        }
        (SOL_SOCKET, SO_PASSCRED) => (inode(host).is_some_and(|end| creds::lock().passcred(end)) as i32).to_le_bytes().to_vec(),
        _ if matches!((level, name), (IPPROTO_IP, IP_RECVERR) | (IPPROTO_IPV6, IPV6_RECVERR)) => 0i32.to_le_bytes().to_vec(),
        _ => {
            let Some((hl, hn)) = host_option(level, name) else {
                p.unimplemented(format!("getsockopt level {level} option {name}"));
                return Err(errno::ENOPROTOOPT);
            };
            let mut buf = [0u8; 64];
            let mut blen = buf.len() as u32;
            ok(unsafe { libc::getsockopt(host, hl, hn, buf.as_mut_ptr().cast(), &mut blen) } as i64)?;
            let mut v = buf[..blen as usize].to_vec();
            if (level as i32, name) == (SOL_SOCKET, SO_TYPE) && v.len() >= 4 && is_seqpacket(p, fd) {
                v[..4].copy_from_slice(&(SOCK_SEQPACKET as i32).to_le_bytes());
            }
            if (level as i32, name) == (SOL_SOCKET, SO_ERROR) && v.len() >= 4 {
                let e = i32::from_le_bytes(v[..4].try_into().unwrap());
                let linux = if e == 0 { 0 } else { errno::from_darwin(e) as i32 };
                v[..4].copy_from_slice(&linux.to_le_bytes());
            }
            v
        }
    };
    let n = value.len().min(cap as usize);
    mem.write(val, &value[..n])?;
    mem.write(len_ptr, &(n as u32).to_le_bytes())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::creds;

    /// A receiver that has taken all there is drops the credentials left
    /// over, but not those of a stream's send still under way (queued, its
    /// bytes not yet sent), which are its next message's.
    #[test]
    fn a_drain_keeps_sends_under_way() {
        // Not a socket's identity (those are kernel addresses).
        let end = u64::MAX - 0x5a;
        let mut c = creds::lock();
        c.set_passcred(end, true);
        let first = c.sending(end, [1, 0, 0]).unwrap();
        c.sent(first);
        let under_way = c.sending(end, [2, 0, 0]).unwrap();
        assert_eq!(c.received(end, false, true), Some([1, 0, 0]));
        c.sent(under_way);
        assert_eq!(c.received(end, false, true), Some([2, 0, 0]));
        // Two sent, one taken with nothing left: the other was for nothing.
        for n in [3, 4] {
            let q = c.sending(end, [n, 0, 0]).unwrap();
            c.sent(q);
        }
        assert_eq!(c.received(end, false, true), Some([3, 0, 0]));
        assert_eq!(c.received(end, false, true), None);
        c.set_passcred(end, false);
    }
}
