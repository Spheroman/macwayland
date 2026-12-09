//! `AF_NETLINK` sockets, as far as programs use them to list the network:
//! `NETLINK_ROUTE`'s link and address dumps (`RTM_GETLINK`, `RTM_GETADDR`),
//! what glibc's `if_nameindex` and `getifaddrs` ask, from the host's
//! interfaces (`getifaddrs`). Other requests get an empty dump or an error,
//! and the multicast groups a socket joins never say anything: it stays
//! quiet, as a network that doesn't change would. `NETLINK_KOBJECT_UEVENT`
//! (udev's) sockets are quiet too.
//!
//! A netlink socket is one end of a host datagram socket pair: what the
//! guest sends is answered at once into the other end, so reads, `poll` and
//! epoll on it are a socket's. The rest (its port id, the address calls
//! give, the requests it's sent) is here, by open file.

use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

use super::{ok, Process};
use crate::{
    errno,
    fs::{FdEntry, OpenFile},
};

pub const AF_NETLINK: u16 = 16;
const NETLINK_ROUTE: u64 = 0;
const NETLINK_KOBJECT_UEVENT: u64 = 15;
pub const SOL_NETLINK: u64 = 270;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_MULTI: u16 = 2;
const NLM_F_DUMP: u16 = 0x300;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;

/// A netlink socket's state: the other end of its host pair (where answers
/// go), its protocol, and its port id and groups once bound.
struct Netlink {
    answers: OwnedFd,
    proto: u64,
    port: u32,
    groups: u32,
}

/// Netlink sockets by open file (its address: stable while it's open,
/// and forgotten as it closes).
fn sockets() -> std::sync::MutexGuard<'static, HashMap<usize, Netlink>> {
    static SOCKETS: std::sync::OnceLock<Mutex<HashMap<usize, Netlink>>> = std::sync::OnceLock::new();
    SOCKETS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// How many there are: none, and a socket call needn't look.
static COUNT: AtomicUsize = AtomicUsize::new(0);

fn key(file: &OpenFile) -> usize {
    file as *const OpenFile as usize
}

/// Whether guest fd `fd` is a netlink socket.
pub(super) fn is_netlink(p: &Process, fd: u64) -> bool {
    COUNT.load(Ordering::Acquire) != 0 && p.fds.get(fd).is_ok_and(|f| sockets().contains_key(&key(&f)))
}

/// `socket(AF_NETLINK, ty, proto)`, `ty`'s flags already checked.
pub(super) fn socket(p: &Process, ty: u64, proto: u64, nonblock: bool, cloexec: bool) -> Result<i64, i64> {
    const SOCK_RAW: u64 = 3;
    const SOCK_DGRAM: u64 = 2;
    if !matches!(ty, SOCK_RAW | SOCK_DGRAM) {
        return Err(errno::ESOCKTNOSUPPORT);
    }
    if !matches!(proto, NETLINK_ROUTE | NETLINK_KOBJECT_UEVENT) {
        return Err(errno::EPROTONOSUPPORT);
    }
    let mut pair = [0; 2];
    ok(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, pair.as_mut_ptr()) } as i64)?;
    let (guest, answers) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
    // Room for a whole dump, queued before the guest reads any of it (an
    // answer is never waited for: the sender is the reader).
    let room: libc::c_int = 1 << 20;
    for (fd, opt) in [(guest.as_raw_fd(), libc::SO_RCVBUF), (answers.as_raw_fd(), libc::SO_SNDBUF)] {
        unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&room as *const libc::c_int).cast(), 4) };
    }
    unsafe { libc::fcntl(answers.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    if nonblock {
        unsafe { libc::fcntl(guest.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    }
    let n = p.fds.insert(FdEntry::new(guest).cloexec(cloexec));
    let file = p.fds.get(n as u64)?;
    let k = key(&file);
    sockets().insert(k, Netlink { answers, proto, port: 0, groups: 0 });
    COUNT.fetch_add(1, Ordering::AcqRel);
    file.on_close(Box::new(move || {
        if sockets().remove(&k).is_some() {
            COUNT.fetch_sub(1, Ordering::AcqRel);
        }
    }));
    Ok(n)
}

/// A `sockaddr_nl`: family, pad, port id, groups.
fn sockaddr_nl(port: u32, groups: u32) -> Vec<u8> {
    let mut a = Vec::with_capacity(12);
    a.extend(AF_NETLINK.to_le_bytes());
    a.extend([0, 0]);
    a.extend(port.to_le_bytes());
    a.extend(groups.to_le_bytes());
    a
}

/// The kernel's address: where every answer comes from.
pub(super) fn kernel_addr() -> Vec<u8> {
    sockaddr_nl(0, 0)
}

/// Give socket `file` its port id, if it has none yet (Linux does at the
/// first bind or send): the process's pid.
fn autobind(p: &Process, s: &mut Netlink) {
    if s.port == 0 {
        s.port = p.pid as u32;
    }
}

/// `bind`: the port id it asks (0: one is chosen) and the groups it joins.
pub(super) fn bind(p: &Process, fd: u64, addr: &[u8]) -> Result<i64, i64> {
    if addr.len() < 12 || u16::from_le_bytes([addr[0], addr[1]]) != AF_NETLINK {
        return Err(errno::EINVAL);
    }
    let file = p.fds.get(fd)?;
    let mut all = sockets();
    let s = all.get_mut(&key(&file)).ok_or(errno::ENOTSOCK)?;
    let port = u32::from_le_bytes(addr[4..8].try_into().unwrap());
    if port != 0 {
        s.port = port;
    }
    autobind(p, s);
    s.groups = u32::from_le_bytes(addr[8..12].try_into().unwrap());
    Ok(0)
}

/// `getsockname` (its own address) or `getpeername` (the kernel's).
pub(super) fn name(p: &Process, fd: u64, peer: bool) -> Result<Vec<u8>, i64> {
    if peer {
        return Ok(kernel_addr());
    }
    let file = p.fds.get(fd)?;
    let all = sockets();
    let s = all.get(&key(&file)).ok_or(errno::ENOTSOCK)?;
    Ok(sockaddr_nl(s.port, s.groups))
}

/// A send: each request in `data` answered into the socket.
pub(super) fn send(p: &Process, fd: u64, data: &[u8]) -> Result<i64, i64> {
    let file = p.fds.get(fd)?;
    let mut all = sockets();
    let s = all.get_mut(&key(&file)).ok_or(errno::ENOTSOCK)?;
    autobind(p, s);
    if s.proto != NETLINK_ROUTE {
        return Ok(data.len() as i64); // nothing answers
    }
    let mut at = 0;
    while at + 16 <= data.len() {
        let len = u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        if len < 16 || at + len > data.len() {
            break;
        }
        let msg = &data[at..at + len];
        for answer in answer(s.port, msg) {
            // A full buffer drops the rest, as Linux's would (ENOBUFS).
            unsafe { libc::send(s.answers.as_raw_fd(), answer.as_ptr().cast(), answer.len(), 0) };
        }
        at += len.next_multiple_of(4);
    }
    Ok(data.len() as i64)
}

/// The answers to request `msg` (an `nlmsghdr` and what follows), each a
/// datagram of whole messages.
fn answer(port: u32, msg: &[u8]) -> Vec<Vec<u8>> {
    let kind = u16::from_le_bytes([msg[4], msg[5]]);
    let flags = u16::from_le_bytes([msg[6], msg[7]]);
    let seq = u32::from_le_bytes(msg[8..12].try_into().unwrap());
    let header = |kind: u16, flags: u16, payload: &[u8]| {
        let mut m = Vec::with_capacity(16 + payload.len());
        m.extend(((16 + payload.len()) as u32).to_le_bytes());
        m.extend(kind.to_le_bytes());
        m.extend(flags.to_le_bytes());
        m.extend(seq.to_le_bytes());
        m.extend(port.to_le_bytes());
        m.extend(payload);
        m.resize(m.len().next_multiple_of(4), 0);
        m
    };
    if flags & NLM_F_DUMP == NLM_F_DUMP {
        let family = msg.get(16).copied().unwrap_or(0);
        let entries = match kind {
            RTM_GETLINK => links().into_iter().map(|l| header(RTM_NEWLINK, NLM_F_MULTI, &l)).collect(),
            RTM_GETADDR => addresses(family).into_iter().map(|a| header(RTM_NEWADDR, NLM_F_MULTI, &a)).collect(),
            // Routes, neighbours, rules: none to tell.
            _ => Vec::new(),
        };
        // Several messages to a datagram, as the kernel packs them, each
        // datagram within what a reader's buffer takes (glibc's: 8 KiB).
        let mut out: Vec<Vec<u8>> = Vec::new();
        for e in entries.into_iter().chain([header(NLMSG_DONE, NLM_F_MULTI, &0i32.to_le_bytes())]) {
            match out.last_mut() {
                Some(d) if d.len() + e.len() <= 4096 => d.extend(e),
                _ => out.push(e),
            }
        }
        return out;
    }
    // Anything else (a single link or address, a change): not supported.
    let mut payload = (-errno::EOPNOTSUPP as i32).to_le_bytes().to_vec();
    payload.extend(&msg[..16]);
    vec![header(NLMSG_ERROR, 0, &payload)]
}

/// An `rtattr`: length, type, value, padded to 4.
fn attr(out: &mut Vec<u8>, kind: u16, value: &[u8]) {
    out.extend(((4 + value.len()) as u16).to_le_bytes());
    out.extend(kind.to_le_bytes());
    out.extend(value);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// The host's interfaces and their addresses, from `getifaddrs`.
struct HostIfaddrs(*mut libc::ifaddrs);

impl HostIfaddrs {
    fn get() -> Option<Self> {
        let mut list = std::ptr::null_mut();
        (unsafe { libc::getifaddrs(&mut list) } == 0).then_some(HostIfaddrs(list))
    }

    fn iter(&self) -> impl Iterator<Item = &libc::ifaddrs> {
        std::iter::successors(unsafe { self.0.as_ref() }, |a| unsafe { a.ifa_next.as_ref() })
    }
}

impl Drop for HostIfaddrs {
    fn drop(&mut self) {
        unsafe { libc::freeifaddrs(self.0) };
    }
}

fn name_of(a: &libc::ifaddrs) -> Vec<u8> {
    unsafe { std::ffi::CStr::from_ptr(a.ifa_name) }.to_bytes().to_vec()
}

/// Darwin's interface flags as Linux's (the same bits but multicast's).
fn linux_if_flags(flags: u32) -> u32 {
    const DARWIN_MULTICAST: u32 = 0x8000;
    const LINUX_MULTICAST: u32 = 0x1000;
    const LINUX_LOWER_UP: u32 = 0x10000;
    let mut out = flags & 0x7ff;
    if flags & DARWIN_MULTICAST != 0 {
        out |= LINUX_MULTICAST;
    }
    if flags & libc::IFF_RUNNING as u32 != 0 {
        out |= LINUX_LOWER_UP;
    }
    out
}

/// An `ifinfomsg` and its attributes for each interface.
fn links() -> Vec<Vec<u8>> {
    const ARPHRD_ETHER: u16 = 1;
    const ARPHRD_LOOPBACK: u16 = 772;
    const IFLA_ADDRESS: u16 = 1;
    const IFLA_BROADCAST: u16 = 2;
    const IFLA_IFNAME: u16 = 3;
    const IFLA_MTU: u16 = 4;
    const IFLA_OPERSTATE: u16 = 16;
    let Some(list) = HostIfaddrs::get() else { return Vec::new() };
    let mut out = Vec::new();
    for a in list.iter() {
        let Some(addr) = (unsafe { a.ifa_addr.as_ref() }) else { continue };
        if addr.sa_family as i32 != libc::AF_LINK {
            continue;
        }
        let dl = unsafe { &*(a.ifa_addr as *const libc::sockaddr_dl) };
        let (arphrd, mac) = link_kind(dl);
        let flags = linux_if_flags(a.ifa_flags);
        let mtu = unsafe { (a.ifa_data as *const libc::if_data).as_ref() }.map_or(1500, |d| d.ifi_mtu);
        let mut m = Vec::new();
        m.extend([0u8, 0]); // family, pad
        m.extend(arphrd.to_le_bytes());
        m.extend((dl.sdl_index as i32).to_le_bytes());
        m.extend(flags.to_le_bytes());
        m.extend(u32::MAX.to_le_bytes()); // change
        let mut name = name_of(a);
        name.push(0);
        attr(&mut m, IFLA_IFNAME, &name);
        attr(&mut m, IFLA_MTU, &mtu.to_le_bytes());
        // IF_OPER_UP (6) or IF_OPER_DOWN (2).
        attr(&mut m, IFLA_OPERSTATE, &[if flags & libc::IFF_RUNNING as u32 != 0 { 6 } else { 2 }]);
        if arphrd == ARPHRD_ETHER {
            attr(&mut m, IFLA_ADDRESS, &mac);
            attr(&mut m, IFLA_BROADCAST, &[0xff; 6]);
        } else if arphrd == ARPHRD_LOOPBACK {
            attr(&mut m, IFLA_ADDRESS, &mac);
            attr(&mut m, IFLA_BROADCAST, &[0; 6]);
        }
        out.push(m);
    }
    out
}

/// The prefix length a netmask's leading ones make.
fn prefix(mask: &[u8]) -> u8 {
    mask.iter().map(|b| b.leading_ones()).take_while(|&n| n > 0).fold((0u8, true), |(sum, go), n| if go { (sum + n as u8, n == 8) } else { (sum, false) }).0
}

/// An `ifaddrmsg` and its attributes for each IPv4 and IPv6 address (of
/// `family`, Linux's, if not 0).
fn addresses(family: u8) -> Vec<Vec<u8>> {
    const LINUX_AF_INET: u8 = 2;
    const LINUX_AF_INET6: u8 = 10;
    const IFA_ADDRESS: u16 = 1;
    const IFA_LOCAL: u16 = 2;
    const IFA_LABEL: u16 = 3;
    const IFA_BROADCAST: u16 = 4;
    const IFA_F_PERMANENT: u8 = 0x80;
    const RT_SCOPE_UNIVERSE: u8 = 0;
    const RT_SCOPE_LINK: u8 = 253;
    const RT_SCOPE_HOST: u8 = 254;
    let Some(list) = HostIfaddrs::get() else { return Vec::new() };
    let mut out = Vec::new();
    for a in list.iter() {
        let Some(addr) = (unsafe { a.ifa_addr.as_ref() }) else { continue };
        let index = {
            let name = std::ffi::CString::new(name_of(a)).unwrap_or_default();
            unsafe { libc::if_nametoindex(name.as_ptr()) }
        };
        let sa = |p: *const libc::sockaddr, at: usize, len: usize| -> Option<Vec<u8>> {
            let s = unsafe { p.as_ref() }?;
            (s.sa_len as usize >= at + len).then(|| unsafe { std::slice::from_raw_parts((p as *const u8).add(at), len) }.to_vec())
        };
        let (fam, mut ip, mask, bcast) = match addr.sa_family as i32 {
            libc::AF_INET => (LINUX_AF_INET, sa(a.ifa_addr, 4, 4), sa(a.ifa_netmask, 4, 4), if a.ifa_flags & libc::IFF_BROADCAST as u32 != 0 { sa(a.ifa_dstaddr, 4, 4) } else { None }),
            libc::AF_INET6 => (LINUX_AF_INET6, sa(a.ifa_addr, 8, 16), sa(a.ifa_netmask, 8, 16), None),
            _ => continue,
        };
        if family != 0 && family != fam {
            continue;
        }
        let Some(ip) = ip.as_mut() else { continue };
        let scope = if fam == LINUX_AF_INET6 && ip[0] == 0xfe && ip[1] & 0xc0 == 0x80 {
            // KAME's embedded scope: not in Linux's address.
            ip[2] = 0;
            ip[3] = 0;
            RT_SCOPE_LINK
        } else if a.ifa_flags & libc::IFF_LOOPBACK as u32 != 0 {
            RT_SCOPE_HOST
        } else {
            RT_SCOPE_UNIVERSE
        };
        let mut m = vec![fam, mask.as_deref().map_or(if fam == LINUX_AF_INET { 32 } else { 128 }, prefix), IFA_F_PERMANENT, scope];
        m.extend(index.to_le_bytes());
        attr(&mut m, IFA_ADDRESS, ip);
        if fam == LINUX_AF_INET {
            attr(&mut m, IFA_LOCAL, ip);
            if let Some(b) = bcast {
                attr(&mut m, IFA_BROADCAST, &b);
            }
            let mut label = name_of(a);
            label.push(0);
            attr(&mut m, IFA_LABEL, &label);
        }
        out.push(m);
    }
    out
}

/// `SIOCGIF*` ioctls on a socket (any): `struct ifreq` at `arg`, a name
/// (16 bytes), then the value. None for any other request.
pub(super) fn interface_ioctl<M: crate::memory::GuestMemory + ?Sized>(mem: &M, req: u64, arg: u64) -> Option<Result<i64, i64>> {
    const SIOCGIFNAME: u64 = 0x8910;
    const SIOCGIFFLAGS: u64 = 0x8913;
    const SIOCGIFADDR: u64 = 0x8915;
    const SIOCGIFBRDADDR: u64 = 0x8919;
    const SIOCGIFNETMASK: u64 = 0x891b;
    const SIOCGIFMTU: u64 = 0x8921;
    const SIOCGIFHWADDR: u64 = 0x8927;
    const SIOCGIFINDEX: u64 = 0x8933;
    if !matches!(req, SIOCGIFNAME | SIOCGIFFLAGS | SIOCGIFADDR | SIOCGIFBRDADDR | SIOCGIFNETMASK | SIOCGIFMTU | SIOCGIFHWADDR | SIOCGIFINDEX) {
        return None;
    }
    let run = || -> Result<i64, i64> {
        let mut ifr = [0u8; 40];
        mem.read(arg, &mut ifr)?;
        if req == SIOCGIFNAME {
            let index = i32::from_le_bytes(ifr[16..20].try_into().unwrap());
            let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
            if index <= 0 || unsafe { libc::if_indextoname(index as u32, name.as_mut_ptr()) }.is_null() {
                return Err(errno::ENODEV);
            }
            let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_bytes();
            let mut out = [0u8; 16];
            out[..name.len().min(15)].copy_from_slice(&name[..name.len().min(15)]);
            mem.write(arg, &out)?;
            return Ok(0);
        }
        let name: Vec<u8> = ifr[..16].iter().copied().take_while(|&b| b != 0).collect();
        let list = HostIfaddrs::get().ok_or(errno::ENODEV)?;
        let mine: Vec<&libc::ifaddrs> = list.iter().filter(|a| name_of(a) == name).collect();
        let link = mine.iter().find(|a| unsafe { a.ifa_addr.as_ref() }.is_some_and(|s| s.sa_family as i32 == libc::AF_LINK)).ok_or(errno::ENODEV)?;
        let dl = unsafe { &*(link.ifa_addr as *const libc::sockaddr_dl) };
        let ipv4 = || mine.iter().find(|a| unsafe { a.ifa_addr.as_ref() }.is_some_and(|s| s.sa_family as i32 == libc::AF_INET)).copied();
        // A `sockaddr_in` for the guest from a host one.
        let sockaddr_in = |sa: *const libc::sockaddr| -> Result<[u8; 16], i64> {
            let sa = unsafe { (sa as *const libc::sockaddr_in).as_ref() }.ok_or(errno::EADDRNOTAVAIL)?;
            let mut out = [0u8; 16];
            out[..2].copy_from_slice(&2u16.to_le_bytes());
            out[4..8].copy_from_slice(&sa.sin_addr.s_addr.to_ne_bytes());
            Ok(out)
        };
        let value: Vec<u8> = match req {
            SIOCGIFINDEX => (dl.sdl_index as i32).to_le_bytes().to_vec(),
            SIOCGIFFLAGS => (linux_if_flags(link.ifa_flags) as u16).to_le_bytes().to_vec(),
            SIOCGIFMTU => (unsafe { (link.ifa_data as *const libc::if_data).as_ref() }.map_or(1500, |d| d.ifi_mtu) as i32).to_le_bytes().to_vec(),
            SIOCGIFHWADDR => {
                let (kind, mac) = link_kind(dl);
                let mut out = kind.to_le_bytes().to_vec();
                out.extend(mac);
                out.resize(16, 0);
                out
            }
            SIOCGIFADDR => sockaddr_in(ipv4().ok_or(errno::EADDRNOTAVAIL)?.ifa_addr)?.to_vec(),
            SIOCGIFNETMASK => sockaddr_in(ipv4().ok_or(errno::EADDRNOTAVAIL)?.ifa_netmask)?.to_vec(),
            _ => {
                let a = ipv4().filter(|a| a.ifa_flags & libc::IFF_BROADCAST as u32 != 0).ok_or(errno::EADDRNOTAVAIL)?;
                sockaddr_in(a.ifa_dstaddr)?.to_vec()
            }
        };
        mem.write(arg + 16, &value)?;
        Ok(0)
    };
    Some(run())
}

/// An interface's ARPHRD type and hardware address, from its link address.
fn link_kind(dl: &libc::sockaddr_dl) -> (u16, Vec<u8>) {
    const ARPHRD_ETHER: u16 = 1;
    const ARPHRD_LOOPBACK: u16 = 772;
    const ARPHRD_NONE: u16 = 0xfffe;
    const IFT_ETHER: u8 = 6;
    const IFT_LOOP: u8 = 0x18;
    let mac: Vec<u8> = unsafe { std::slice::from_raw_parts((dl.sdl_data.as_ptr() as *const u8).add(dl.sdl_nlen as usize), dl.sdl_alen as usize) }.to_vec();
    match dl.sdl_type {
        IFT_LOOP => (ARPHRD_LOOPBACK, vec![0; 6]),
        IFT_ETHER if mac.len() == 6 => (ARPHRD_ETHER, mac),
        _ => (ARPHRD_NONE, Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes() {
        assert_eq!(prefix(&[255, 255, 255, 0]), 24);
        assert_eq!(prefix(&[255, 255, 240, 0]), 20);
        assert_eq!(prefix(&[0, 0, 0, 0]), 0);
        assert_eq!(prefix(&[255; 16]), 128);
    }

    #[test]
    fn dumps_end_with_done() {
        let mut req = vec![0u8; 20];
        req[..4].copy_from_slice(&20u32.to_le_bytes());
        req[4..6].copy_from_slice(&RTM_GETLINK.to_le_bytes());
        req[6..8].copy_from_slice(&(NLM_F_DUMP | 1).to_le_bytes());
        req[8..12].copy_from_slice(&7u32.to_le_bytes());
        let answers = answer(42, &req);
        let all: Vec<u8> = answers.concat();
        let mut at = 0;
        let mut kinds = Vec::new();
        while at < all.len() {
            let len = u32::from_le_bytes(all[at..at + 4].try_into().unwrap()) as usize;
            kinds.push(u16::from_le_bytes([all[at + 4], all[at + 5]]));
            assert_eq!(u32::from_le_bytes(all[at + 8..at + 12].try_into().unwrap()), 7); // seq
            assert_eq!(u32::from_le_bytes(all[at + 12..at + 16].try_into().unwrap()), 42); // port
            at += len.next_multiple_of(4);
        }
        assert_eq!(kinds.last(), Some(&NLMSG_DONE));
        // The loopback interface, at least.
        assert!(kinds.iter().filter(|&&k| k == RTM_NEWLINK).count() >= 1);
        assert!(answers.iter().all(|d| d.len() <= 4096));
    }
}
