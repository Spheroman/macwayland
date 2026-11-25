//! System V shared memory: `shmget`, `shmat`, `shmdt` and `shmctl`.
//!
//! X11's MIT-SHM extension passes images this way (a client makes a
//! segment and attaches it, the X server attaches the same id), and the
//! Steam client asks for it. Each segment is a shared memory object
//! ([`crate::shm`], as a memfd is), mapped shared at `shmat` like a file.
//! As with semaphores ([`super::sem`]) the segments are the host's: every
//! process of the host sees the same ones.
//!
//! A segment removed (`IPC_RMID`) loses its key at once and goes when its
//! last attachment does (attaching it by id meanwhile still works, as on
//! Linux). Attachments are counted per process: inherited by `fork`,
//! dropped at `execve` and exit.

use std::{
    collections::HashMap,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
};

use super::Process;
use crate::{abi::mm, errno, fs::FdEntry, shm, GuestMemory};

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: u64 = 0o1000;
const IPC_EXCL: u64 = 0o2000;
const IPC_64: u64 = 0x100;
const IPC_RMID: u64 = 0;
const IPC_SET: u64 = 1;
const IPC_STAT: u64 = 2;
const IPC_INFO: u64 = 3;
const SHM_LOCK: u64 = 11;
const SHM_UNLOCK: u64 = 12;
const SHM_STAT: u64 = 13;
const SHM_INFO: u64 = 14;
const SHM_STAT_ANY: u64 = 15;

const SHM_RDONLY: u64 = 0o10000;
const SHM_RND: u64 = 0o20000;
const SHM_REMAP: u64 = 0o40000;
const SHM_EXEC: u64 = 0o100000;
/// SHMLBA: attach addresses are rounded to pages.
const SHMLBA: u64 = 4096;
const SHMMIN: u64 = 1;
const SHMMNI: usize = 4096;

#[derive(Debug)]
struct Segment {
    key: i32,
    id: i32,
    size: u64,
    object: OwnedFd,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    cpid: i32,
    lpid: i32,
    nattch: u64,
    atime: i64,
    dtime: i64,
    ctime: i64,
    removed: bool,
}

#[derive(Default)]
struct Registry {
    by_id: HashMap<i32, Arc<Segment>>,
    by_key: HashMap<i32, i32>,
    seq: i32,
}

static SEGMENTS: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

fn registry() -> MutexGuard<'static, Registry> {
    SEGMENTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock(seg: &Segment) -> MutexGuard<'_, State> {
    seg.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A process's attachments: address to segment.
#[derive(Debug, Default)]
pub struct Attached(Mutex<HashMap<u64, Arc<Segment>>>);

impl Attached {
    fn map(&self) -> MutexGuard<'_, HashMap<u64, Arc<Segment>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A forked child's: the same attachments, each counted again.
    pub(super) fn fork(&self, child_pid: i64) -> Attached {
        let map = self.map().clone();
        for seg in map.values() {
            let mut s = lock(seg);
            s.nattch += 1;
            s.lpid = child_pid as i32;
        }
        Attached(Mutex::new(map))
    }
}

/// One attachment fewer: the segment goes if it was removed and that was
/// its last.
fn detached(seg: &Arc<Segment>, pid: i64) {
    let mut s = lock(seg);
    s.nattch = s.nattch.saturating_sub(1);
    s.dtime = now();
    s.lpid = pid as i32;
    if s.removed && s.nattch == 0 {
        drop(s);
        registry().by_id.remove(&seg.id);
    }
}

pub(super) fn shmget(key: u64, size: u64, flags: u64) -> Result<i64, i64> {
    let key = key as i32;
    let mut reg = registry();
    if key != IPC_PRIVATE
        && let Some(&id) = reg.by_key.get(&key)
    {
        if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
            return Err(errno::EEXIST);
        }
        if size > reg.by_id[&id].size {
            return Err(errno::EINVAL);
        }
        return Ok(id as i64);
    }
    if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
        return Err(errno::ENOENT);
    }
    if size < SHMMIN || size > shm::CAPACITY {
        return Err(errno::EINVAL);
    }
    if reg.by_id.len() >= SHMMNI {
        return Err(errno::ENOSPC);
    }
    let object = shm::create()?;
    shm::ShmFile::of(object.as_raw_fd()).ok_or(errno::EIO)?.set_size(size.next_multiple_of(4096))?;
    let id = loop {
        reg.seq = reg.seq.wrapping_add(1) & 0xffff;
        let id = reg.seq * 32768 + (reg.by_id.len() as i32 % 32768);
        if !reg.by_id.contains_key(&id) {
            break id;
        }
    };
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let state = State { uid, gid, cuid: uid, cgid: gid, mode: flags as u32 & 0o777, cpid: 0, lpid: 0, nattch: 0, atime: 0, dtime: 0, ctime: now(), removed: false };
    reg.by_id.insert(id, Arc::new(Segment { key, id, size, object, state: Mutex::new(state) }));
    if key != IPC_PRIVATE {
        reg.by_key.insert(key, id);
    }
    Ok(id as i64)
}

pub(super) fn shmat<M: GuestMemory + ?Sized>(p: &Process, mem: &M, id: u64, addr: u64, flags: u64) -> Result<i64, i64> {
    let seg = registry().by_id.get(&(id as i32)).cloned().ok_or(errno::EINVAL)?;
    let mut addr = addr;
    if addr != 0 && !addr.is_multiple_of(SHMLBA) {
        if flags & SHM_RND == 0 {
            return Err(errno::EINVAL);
        }
        addr -= addr % SHMLBA;
    }
    let prot = mm::PROT_READ | if flags & SHM_RDONLY == 0 { mm::PROT_WRITE } else { 0 } | if flags & SHM_EXEC != 0 { mm::PROT_EXEC } else { 0 };
    let fixed = match (addr, flags & SHM_REMAP != 0) {
        (0, true) => return Err(errno::EINVAL),
        (0, false) => 0,
        (_, true) => mm::MAP_FIXED,
        (_, false) => mm::MAP_FIXED_NOREPLACE,
    };
    // Mapped as a file is: through an fd for the object, for the moment.
    let dup = unsafe { libc::fcntl(seg.object.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(errno::from_io(&std::io::Error::last_os_error()));
    }
    let fd = p.fds.insert(FdEntry::new(unsafe { OwnedFd::from_raw_fd(dup) }).cloexec(true)) as u64;
    let mapped = super::mem::mmap(p, mem, [addr, seg.size, prot, mm::MAP_SHARED | fixed, fd, 0]);
    let _ = p.fds.remove(fd);
    let at = mapped.map_err(|e| if e == errno::EEXIST { errno::EINVAL } else { e })? as u64;
    {
        let mut s = lock(&seg);
        s.nattch += 1;
        s.atime = now();
        s.lpid = p.pid as i32;
    }
    if let Some(old) = p.sysv_shm.map().insert(at, seg) {
        detached(&old, p.pid);
    }
    Ok(at as i64)
}

pub(super) fn shmdt<M: GuestMemory + ?Sized>(p: &Process, mem: &M, addr: u64) -> Result<i64, i64> {
    let seg = p.sysv_shm.map().remove(&addr).ok_or(errno::EINVAL)?;
    let r = super::mem::munmap(p, mem, addr, seg.size.next_multiple_of(4096));
    detached(&seg, p.pid);
    r.map(|_| 0)
}

/// `struct shmid64_ds` (asm-generic, 64-bit): `ipc64_perm` (48 bytes),
/// segsz, atime, dtime, ctime, cpid, lpid, nattch, two unused longs.
fn shmid_ds(seg: &Segment, s: &State) -> [u8; 112] {
    let mut b = [0u8; 112];
    let words = [seg.key as u32, s.uid, s.gid, s.cuid, s.cgid, s.mode | if s.removed { 0o1000 } else { 0 }];
    for (i, w) in words.iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    b[24..26].copy_from_slice(&((seg.id / 32768) as u16).to_le_bytes());
    b[48..56].copy_from_slice(&seg.size.to_le_bytes());
    b[56..64].copy_from_slice(&s.atime.to_le_bytes());
    b[64..72].copy_from_slice(&s.dtime.to_le_bytes());
    b[72..80].copy_from_slice(&s.ctime.to_le_bytes());
    b[80..84].copy_from_slice(&s.cpid.to_le_bytes());
    b[84..88].copy_from_slice(&s.lpid.to_le_bytes());
    b[88..96].copy_from_slice(&s.nattch.to_le_bytes());
    b
}

pub(super) fn shmctl<M: GuestMemory + ?Sized>(mem: &M, id: u64, cmd: u64, buf: u64) -> Result<i64, i64> {
    let cmd = cmd & !IPC_64;
    match cmd {
        IPC_INFO => {
            // struct shminfo64: shmmax, shmmin, shmmni, shmseg, shmall, 4 unused.
            let vals = [shm::CAPACITY, SHMMIN, SHMMNI as u64, SHMMNI as u64, shm::CAPACITY / 4096, 0, 0, 0, 0];
            let out: Vec<u8> = vals.iter().flat_map(|v| v.to_le_bytes()).collect();
            mem.write(buf, &out)?;
            return Ok(registry().by_id.keys().map(|&id| (id % 32768) as i64).max().unwrap_or(0));
        }
        SHM_INFO => {
            // struct shm_info: used_ids (int), then shm_tot, shm_rss, shm_swp,
            // swap_attempts, swap_successes (unsigned longs).
            let reg = registry();
            let pages: u64 = reg.by_id.values().map(|s| s.size.div_ceil(4096)).sum();
            let mut out = vec![0u8; 48];
            out[0..4].copy_from_slice(&(reg.by_id.len() as i32).to_le_bytes());
            out[8..16].copy_from_slice(&pages.to_le_bytes());
            mem.write(buf, &out)?;
            return Ok(reg.by_id.keys().map(|&id| (id % 32768) as i64).max().unwrap_or(0));
        }
        SHM_STAT | SHM_STAT_ANY => {
            let seg = registry().by_id.values().find(|s| (s.id % 32768) as u64 == id).cloned().ok_or(errno::EINVAL)?;
            let s = lock(&seg);
            mem.write(buf, &shmid_ds(&seg, &s))?;
            return Ok(seg.id as i64);
        }
        _ => {}
    }
    let seg = registry().by_id.get(&(id as i32)).cloned().ok_or(errno::EINVAL)?;
    let mut s = lock(&seg);
    match cmd {
        IPC_RMID => {
            s.removed = true;
            let gone = s.nattch == 0;
            drop(s);
            let mut reg = registry();
            if reg.by_key.get(&seg.key) == Some(&seg.id) {
                reg.by_key.remove(&seg.key);
            }
            if gone {
                reg.by_id.remove(&seg.id);
            }
            Ok(0)
        }
        IPC_STAT => {
            mem.write(buf, &shmid_ds(&seg, &s))?;
            Ok(0)
        }
        IPC_SET => {
            let mut b = [0u8; 24];
            mem.read(buf, &mut b)?;
            let word = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            s.uid = word(4);
            s.gid = word(8);
            s.mode = (s.mode & !0o777) | (word(20) & 0o777);
            s.ctime = now();
            Ok(0)
        }
        SHM_LOCK | SHM_UNLOCK => Ok(0),
        _ => Err(errno::EINVAL),
    }
}

/// Process `p` is exiting or replacing its program: its attachments go
/// (the mappings go with its memory).
pub(super) fn detach_all(p: &Process) {
    let all = std::mem::take(&mut *p.sysv_shm.map());
    for seg in all.values() {
        detached(seg, p.pid);
    }
}
