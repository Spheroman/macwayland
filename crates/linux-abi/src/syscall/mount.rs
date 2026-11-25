//! `mount`, `umount2`, `pivot_root`, `mount_setattr` and `chroot`: changes
//! to the process's mount table ([`crate::mount`]), which is its own (and
//! its later children's), so `unshare(CLONE_NEWNS)` has nothing to do.
//!
//! What can be mounted: binds of what the process sees (host directories
//! and files, and the emulated trees), tmpfs (a fresh host directory of the
//! runtime's own; `mqueue` and `sysfs` get one too, empty), `proc` and
//! `devpts` (the emulated `/proc` and pseudo-terminals, wherever they're
//! mounted). Propagation (`MS_SHARED` and the like) is taken and does
//! nothing: no other process shares the table.

use std::sync::atomic::{AtomicU64, Ordering};

use super::{path_arg, Process};
use crate::{
    abi::at,
    errno,
    fs::Target,
    memory::{ByRef, GuestMemory, GuestMemoryExt},
    mount::{ms, Source, Special},
};

/// Whether the process may change its mounts (or its root): as on Linux,
/// with CAP_SYS_ADMIN in a user namespace of its own (`syscall::ns`).
fn may_mount(p: &Process) -> Result<(), i64> {
    if p.may_admin_mounts() { Ok(()) } else { Err(errno::EPERM) }
}

/// The fd a `/proc` path is a link to (`self/fd/N`), if it's one.
fn fd_link(p: &Process, rest: &[u8]) -> Option<u64> {
    let parts: Vec<&[u8]> = rest.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
    match parts.as_slice() {
        [who, b"fd", n] if *who == b"self" || *who == b"thread-self" || *who == p.pid.to_string().as_bytes() => std::str::from_utf8(n).ok()?.parse().ok(),
        _ => None,
    }
}

/// A path argument of a mount call, resolved from `dirfd`: the guest path
/// of what's there, which must exist. `/proc/self/fd/N` (as bubblewrap names
/// what it mounts) is the file fd N is.
fn existing<M: GuestMemory + ?Sized>(p: &Process, mem: &M, dirfd: u64, path: &[u8], follow: bool) -> Result<Vec<u8>, i64> {
    let mut r = p.fs.resolve(&p.fds, dirfd, path, follow)?;
    if let Target::Proc(rest) = &r.target
        && let Some(fd) = fd_link(p, rest)
    {
        let guest = p.fds.get(fd)?.path.clone().ok_or(errno::ENOENT)?;
        r = p.fs.resolve(&p.fds, at::FDCWD as u64, &guest, false)?;
    }
    match &r.target {
        Target::Host(h) => {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let f = if follow { libc::stat } else { libc::lstat };
            super::ok(unsafe { f(h.as_ptr(), &mut st) } as i64)?;
            // With the host's `/` as root, the guest path is only lexical:
            // the mount goes where the host has it (/tmp is /private/tmp).
            if p.fs.is_host_root() {
                let real = unsafe { libc::realpath(h.as_ptr(), std::ptr::null_mut()) };
                if !real.is_null() {
                    let path = unsafe { std::ffi::CStr::from_ptr(real) }.to_bytes().to_vec();
                    unsafe { libc::free(real.cast()) };
                    return Ok(path);
                }
            }
        }
        Target::Proc(rest) => crate::proc::exists(p, &ByRef(mem), rest)?,
        Target::Dev(path) => crate::drm::exists(path)?,
        Target::Shm(_) => {}
    }
    Ok(r.guest)
}

/// An optional string argument.
fn string<M: GuestMemory + ?Sized>(mem: &M, addr: u64) -> Result<Option<Vec<u8>>, i64> {
    if addr == 0 { Ok(None) } else { mem.read_cstr(addr).map(Some) }
}

/// A new tmpfs: an empty host directory of its own, with the mode its
/// options ask for (`mode=`; 1777 by default, as on Linux).
fn fresh_dir(p: &Process, options: Option<&[u8]>) -> Result<Vec<u8>, i64> {
    use std::os::unix::fs::PermissionsExt;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mode = options
        .and_then(|o| o.split(|&b| b == b',').find_map(|opt| opt.strip_prefix(b"mode=")))
        .and_then(|m| u32::from_str_radix(std::str::from_utf8(m).ok()?, 8).ok())
        .unwrap_or(0o1777);
    let parent = p.fs.private_dir("mounts")?;
    loop {
        let dir = parent.join(format!("{}-{}", p.pid, NEXT.fetch_add(1, Ordering::Relaxed)));
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode & 0o7777)).map_err(|e| errno::from_io(&e))?;
                return Ok(dir.into_os_string().into_encoded_bytes());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(errno::from_io(&e)),
        }
    }
}

/// `mount(source, target, fstype, flags, data)`.
pub(super) fn mount<M: GuestMemory + ?Sized>(p: &Process, mem: &M, source: u64, target: u64, fstype: u64, flags: u64, data: u64) -> Result<i64, i64> {
    const MGC_MASK: u64 = 0xffff_0000;
    const MGC_VAL: u64 = 0xc0ed_0000;
    may_mount(p)?;
    let flags = if flags & MGC_MASK == MGC_VAL { flags & !MGC_MASK } else { flags };
    let fdcwd = at::FDCWD as u64;
    let to = existing(p, mem, fdcwd, &path_arg(mem, target)?, true)?;
    if flags & ms::REMOUNT != 0 {
        // With MS_BIND, that mount's own flags; without, its file
        // system's, which here are the mount's too.
        let mut t = p.fs.mounts_mut();
        let point = t.ns(&to);
        t.set_flags(&point, flags & ms::PER_MOUNT, ms::PER_MOUNT, false)?;
        return Ok(0);
    }
    if flags & ms::BIND != 0 {
        let from = existing(p, mem, fdcwd, &path_arg(mem, source)?, true)?;
        let mut t = p.fs.mounts_mut();
        let (from, to) = (t.ns(&from), t.ns(&to));
        t.bind(&from, &to, flags & ms::REC != 0)?;
        return Ok(0);
    }
    if flags & ms::PROPAGATION != 0 {
        return Ok(0);
    }
    if flags & ms::MOVE != 0 {
        let from = existing(p, mem, fdcwd, &path_arg(mem, source)?, true)?;
        let mut t = p.fs.mounts_mut();
        let (from, to) = (t.ns(&from), t.ns(&to));
        t.move_mount(&from, &to)?;
        return Ok(0);
    }
    let fstype = string(mem, fstype)?.ok_or(errno::EINVAL)?;
    let device = string(mem, source)?.unwrap_or_else(|| b"none".to_vec());
    let options = string(mem, data)?;
    let source = match fstype.as_slice() {
        b"tmpfs" | b"mqueue" | b"sysfs" => Source::Host(fresh_dir(p, options.as_deref())?),
        b"proc" => Source::Special(Special::Proc, Vec::new()),
        b"devpts" => Source::Special(Special::Devpts, Vec::new()),
        _ => return Err(errno::ENODEV),
    };
    let mut t = p.fs.mounts_mut();
    let point = t.ns(&to);
    t.mount(&point, source, flags, &fstype, &device)?;
    Ok(0)
}

/// `umount2(target, flags)`.
pub(super) fn umount2<M: GuestMemory + ?Sized>(p: &Process, mem: &M, target: u64, flags: u64) -> Result<i64, i64> {
    const FORCE: u64 = 1;
    const DETACH: u64 = 2;
    const EXPIRE: u64 = 4;
    const NOFOLLOW: u64 = 8;
    if flags & !(FORCE | DETACH | EXPIRE | NOFOLLOW) != 0 || (flags & EXPIRE != 0 && flags & (FORCE | DETACH) != 0) {
        return Err(errno::EINVAL);
    }
    may_mount(p)?;
    let guest = existing(p, mem, at::FDCWD as u64, &path_arg(mem, target)?, flags & NOFOLLOW == 0)?;
    let mut t = p.fs.mounts_mut();
    let point = t.ns(&guest);
    t.umount(&point, flags & DETACH != 0)?;
    Ok(0)
}

/// `pivot_root(new_root, put_old)`.
pub(super) fn pivot_root<M: GuestMemory + ?Sized>(p: &Process, mem: &M, new: u64, old: u64) -> Result<i64, i64> {
    may_mount(p)?;
    let fdcwd = at::FDCWD as u64;
    let new = existing(p, mem, fdcwd, &path_arg(mem, new)?, true)?;
    let old = existing(p, mem, fdcwd, &path_arg(mem, old)?, true)?;
    p.fs.pivot_root(&new, &old)?;
    Ok(0)
}

/// `chroot(path)`.
pub(super) fn chroot<M: GuestMemory + ?Sized>(p: &Process, mem: &M, path: u64) -> Result<i64, i64> {
    may_mount(p)?;
    let r = p.fs.resolve(&p.fds, at::FDCWD as u64, &path_arg(mem, path)?, true)?;
    let Target::Host(h) = &r.target else { return Err(errno::ENOTDIR) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    super::ok(unsafe { libc::stat(h.as_ptr(), &mut st) } as i64)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(errno::ENOTDIR);
    }
    if r.guest == b"/" && p.fs.mounts().root == b"/" {
        return Ok(0);
    }
    p.fs.chroot(&r.guest);
    Ok(0)
}

/// `mount_setattr(dirfd, path, flags, attr, size)`: a mount's flags (and
/// with AT_RECURSIVE, those of the mounts below it), as `struct mount_attr`
/// sets and clears them. Idmapped mounts aren't.
pub(super) fn mount_setattr<M: GuestMemory + ?Sized>(p: &Process, mem: &M, dirfd: u64, path: u64, flags: u64, attr: u64, size: u64) -> Result<i64, i64> {
    const RECURSIVE: u64 = 0x8000;
    const RDONLY: u64 = 0x1;
    const NOSUID: u64 = 0x2;
    const NODEV: u64 = 0x4;
    const NOEXEC: u64 = 0x8;
    const ATIME: u64 = 0x70;
    const NOATIME: u64 = 0x10;
    const STRICTATIME: u64 = 0x20;
    const NODIRATIME: u64 = 0x80;
    const NOSYMFOLLOW: u64 = 0x20_0000;
    if size < 32 || flags & !(at::EMPTY_PATH | at::SYMLINK_NOFOLLOW | at::NO_AUTOMOUNT | RECURSIVE) != 0 {
        return Err(errno::EINVAL);
    }
    let [set, clear, propagation, _userns]: [u64; 4] = mem.read_pod(attr)?;
    let known = RDONLY | NOSUID | NODEV | NOEXEC | ATIME | NODIRATIME | NOSYMFOLLOW;
    if (set | clear) & !known != 0 || (propagation != 0 && propagation & !ms::PROPAGATION != 0) {
        return Err(errno::EINVAL);
    }
    may_mount(p)?;
    let name = path_arg(mem, path)?;
    let guest = if name.is_empty() && flags & at::EMPTY_PATH != 0 {
        if dirfd as i32 as i64 == at::FDCWD { p.fs.cwd() } else { p.fds.get(dirfd)?.path.clone().ok_or(errno::EINVAL)? }
    } else {
        existing(p, mem, dirfd, &name, flags & at::SYMLINK_NOFOLLOW == 0)?
    };
    let to_ms = |bits: u64| {
        [(RDONLY, ms::RDONLY), (NOSUID, ms::NOSUID), (NODEV, ms::NODEV), (NOEXEC, ms::NOEXEC), (NODIRATIME, ms::NODIRATIME), (NOSYMFOLLOW, ms::NOSYMFOLLOW)]
            .into_iter()
            .filter(|&(a, _)| bits & a != 0)
            .fold(0, |out, (_, m)| out | m)
    };
    let (mut set_ms, mut clear_ms) = (to_ms(set), to_ms(clear));
    // The access time setting is one of three, replaced as a whole.
    if clear & ATIME != 0 {
        clear_ms |= ms::NOATIME | ms::STRICTATIME | ms::RELATIME;
        set_ms |= match set & ATIME {
            NOATIME => ms::NOATIME,
            STRICTATIME => ms::STRICTATIME,
            _ => ms::RELATIME,
        };
    }
    let mut t = p.fs.mounts_mut();
    let point = t.ns(&guest);
    t.set_flags(&point, set_ms, clear_ms, flags & RECURSIVE != 0)?;
    Ok(0)
}
