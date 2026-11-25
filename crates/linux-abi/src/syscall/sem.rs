//! System V semaphores: `semget`, `semctl`, `semop` and `semtimedop`.
//!
//! The Steam client's thread library (tier0) makes its named mutexes and
//! events of them, one set per name (its key a hash of the name), shared
//! by the client and its helper processes.
//!
//! The sets are the host's (as the futex table is): every process of the
//! host sees the same ones, as every process of a Linux machine does.
//! Processes in other hosts (`--new-host`) have their own. A `semop` that
//! can't go ahead waits on its thread's waker, which every change to the
//! set wakes, and looks again; on a CPU wanted elsewhere it parks, made
//! again from the start once woken (nothing is applied until it can all
//! be). `SEM_UNDO` adjustments are kept per process and applied when it
//! ends ([`exit`]), not at `execve`, as on Linux.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use super::{block, futex::Waker, Process, Thread};
use crate::{errno, memory::GuestMemoryExt, GuestMemory};

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: u64 = 0o1000;
const IPC_EXCL: u64 = 0o2000;
const IPC_NOWAIT: i16 = 0o4000;
const SEM_UNDO: i16 = 0x1000;
/// `semctl`'s flag for the 64-bit structures, which are the only ones
/// arm64 has.
const IPC_64: u64 = 0x100;

const IPC_RMID: u64 = 0;
const IPC_SET: u64 = 1;
const IPC_STAT: u64 = 2;
const IPC_INFO: u64 = 3;
const GETPID: u64 = 11;
const GETVAL: u64 = 12;
const GETALL: u64 = 13;
const GETNCNT: u64 = 14;
const GETZCNT: u64 = 15;
const SETVAL: u64 = 16;
const SETALL: u64 = 17;
const SEM_STAT: u64 = 18;
const SEM_INFO: u64 = 19;
const SEM_STAT_ANY: u64 = 20;

/// Linux's limits (`/proc/sys/kernel/sem`).
const SEMMSL: usize = 32000;
const SEMMNI: usize = 32000;
const SEMOPM: usize = 500;
const SEMVMX: i32 = 32767;

#[derive(Debug)]
struct Set {
    key: i32,
    id: i32,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    vals: Vec<i32>,
    /// The pid of the last `semop` on each.
    pids: Vec<i32>,
    uid: u32,
    gid: u32,
    cuid: u32,
    cgid: u32,
    mode: u32,
    otime: i64,
    ctime: i64,
    removed: bool,
    /// Threads waiting for a change, with what each waits for (for
    /// GETNCNT and GETZCNT): woken, and dropped, at every change.
    waiting: Vec<(Arc<Waker>, Vec<(u16, bool)>)>,
}

impl State {
    fn changed(&mut self) {
        for (w, _) in self.waiting.drain(..) {
            w.wake();
        }
    }

    fn forget(&mut self, waker: &Arc<Waker>) {
        self.waiting.retain(|(w, _)| !Arc::ptr_eq(w, waker));
    }
}

#[derive(Default)]
struct Registry {
    by_id: HashMap<i32, Arc<Set>>,
    by_key: HashMap<i32, i32>,
    /// The next id's sequence number (Linux: index + 32768 * seq).
    seq: i32,
}

static SETS: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

fn registry() -> MutexGuard<'static, Registry> {
    SETS.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock(set: &Set) -> MutexGuard<'_, State> {
    set.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn find(id: u64) -> Result<Arc<Set>, i64> {
    registry().by_id.get(&(id as i32)).cloned().ok_or(errno::EINVAL)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// A process's `SEM_UNDO` adjustments: per set, per semaphore.
#[derive(Debug, Default)]
pub struct Undo(Mutex<HashMap<i32, Vec<i32>>>);

pub(super) fn semget(key: u64, nsems: u64, flags: u64) -> Result<i64, i64> {
    let key = key as i32;
    let mode = flags as u32 & 0o777;
    let mut reg = registry();
    if key != IPC_PRIVATE
        && let Some(&id) = reg.by_key.get(&key)
    {
        if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
            return Err(errno::EEXIST);
        }
        let set = &reg.by_id[&id];
        if nsems as usize > lock(set).vals.len() {
            return Err(errno::EINVAL);
        }
        return Ok(id as i64);
    }
    if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
        return Err(errno::ENOENT);
    }
    if nsems == 0 || nsems as usize > SEMMSL {
        return Err(errno::EINVAL);
    }
    if reg.by_id.len() >= SEMMNI {
        return Err(errno::ENOSPC);
    }
    // Linux's ids: an index and a sequence number; any unused one will do.
    let id = loop {
        reg.seq = reg.seq.wrapping_add(1) & 0xffff;
        let id = reg.seq * 32768 + (reg.by_id.len() as i32 % 32768);
        if !reg.by_id.contains_key(&id) {
            break id;
        }
    };
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let n = nsems as usize;
    let state = State { vals: vec![0; n], pids: vec![0; n], uid, gid, cuid: uid, cgid: gid, mode, otime: 0, ctime: now(), removed: false, waiting: Vec::new() };
    reg.by_id.insert(id, Arc::new(Set { key, id, state: Mutex::new(state) }));
    if key != IPC_PRIVATE {
        reg.by_key.insert(key, id);
    }
    Ok(id as i64)
}

/// `struct semid64_ds` (asm-generic, 64-bit): `ipc64_perm` (48 bytes),
/// then otime, ctime, nsems and two unused longs.
fn semid_ds(set: &Set, s: &State) -> [u8; 88] {
    let mut b = [0u8; 88];
    let words = [set.key as u32, s.uid, s.gid, s.cuid, s.cgid, s.mode];
    for (i, w) in words.iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    b[24..26].copy_from_slice(&((set.id / 32768) as u16).to_le_bytes());
    b[48..56].copy_from_slice(&s.otime.to_le_bytes());
    b[56..64].copy_from_slice(&s.ctime.to_le_bytes());
    b[64..72].copy_from_slice(&(s.vals.len() as u64).to_le_bytes());
    b
}

/// `struct seminfo`: ten ints.
fn seminfo(used: usize, sems: usize) -> [u8; 40] {
    let v: [i32; 10] = [
        1024,              // semmap
        SEMMNI as i32,     // semmni
        (SEMMNI * SEMMSL).min(i32::MAX as usize) as i32, // semmns
        used as i32,       // semmnu (SEM_INFO: sets in use)
        SEMMSL as i32,     // semmsl
        SEMOPM as i32,     // semopm
        SEMOPM as i32,     // semume
        sems as i32,       // semusz (SEM_INFO: semaphores in use)
        SEMVMX,            // semvmx
        SEMVMX,            // semaem
    ];
    let mut b = [0u8; 40];
    for (i, x) in v.iter().enumerate() {
        b[i * 4..i * 4 + 4].copy_from_slice(&x.to_le_bytes());
    }
    b
}

pub(super) fn semctl<M: GuestMemory + ?Sized>(p: &Process, mem: &M, id: u64, num: u64, cmd: u64, arg: u64) -> Result<i64, i64> {
    let cmd = cmd & !IPC_64;
    match cmd {
        IPC_INFO | SEM_INFO => {
            let reg = registry();
            let sems = reg.by_id.values().map(|s| lock(s).vals.len()).sum();
            let info = if cmd == SEM_INFO { seminfo(reg.by_id.len(), sems) } else { seminfo(SEMMNI, SEMMNI * SEMMSL) };
            mem.write(arg, &info)?;
            return Ok(reg.by_id.keys().map(|&id| (id % 32768) as i64).max().unwrap_or(0));
        }
        SEM_STAT | SEM_STAT_ANY => {
            let set = registry().by_id.values().find(|s| (s.id % 32768) as u64 == id).cloned().ok_or(errno::EINVAL)?;
            let s = lock(&set);
            mem.write(arg, &semid_ds(&set, &s))?;
            return Ok(set.id as i64);
        }
        _ => {}
    }
    let set = find(id)?;
    let mut s = lock(&set);
    let n = s.vals.len();
    let sem = |num: u64| if (num as usize) < n { Ok(num as usize) } else { Err(errno::EINVAL) };
    match cmd {
        IPC_RMID => {
            s.removed = true;
            s.changed();
            drop(s);
            let mut reg = registry();
            reg.by_id.remove(&set.id);
            if reg.by_key.get(&set.key) == Some(&set.id) {
                reg.by_key.remove(&set.key);
            }
            Ok(0)
        }
        IPC_STAT => {
            mem.write(arg, &semid_ds(&set, &s))?;
            Ok(0)
        }
        IPC_SET => {
            let mut b = [0u8; 24];
            mem.read(arg, &mut b)?;
            let word = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
            s.uid = word(4);
            s.gid = word(8);
            s.mode = (s.mode & !0o777) | (word(20) & 0o777);
            s.ctime = now();
            Ok(0)
        }
        GETVAL => Ok(s.vals[sem(num)?] as i64),
        GETPID => Ok(s.pids[sem(num)?] as i64),
        GETNCNT | GETZCNT => {
            let i = sem(num)? as u16;
            let zero = cmd == GETZCNT;
            Ok(s.waiting.iter().filter(|(_, wants)| wants.contains(&(i, zero))).count() as i64)
        }
        GETALL => {
            let out: Vec<u8> = s.vals.iter().flat_map(|&v| (v as u16).to_le_bytes()).collect();
            mem.write(arg, &out)?;
            Ok(0)
        }
        SETVAL => {
            let i = sem(num)?;
            let v = arg as i32;
            if !(0..=SEMVMX).contains(&v) {
                return Err(errno::ERANGE);
            }
            s.vals[i] = v;
            s.pids[i] = p.pid as i32;
            s.ctime = now();
            drop(s);
            forget_undo(p, &set, Some(i));
            lock(&set).changed();
            Ok(0)
        }
        SETALL => {
            let mut raw = vec![0u8; n * 2];
            mem.read(arg, &mut raw)?;
            let vals: Vec<i32> = raw.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]]) as i32).collect();
            if vals.iter().any(|&v| v > SEMVMX) {
                return Err(errno::ERANGE);
            }
            s.vals = vals;
            s.pids.fill(p.pid as i32);
            s.ctime = now();
            drop(s);
            forget_undo(p, &set, None);
            lock(&set).changed();
            Ok(0)
        }
        _ => Err(errno::EINVAL),
    }
}

/// SETVAL and SETALL clear the adjustments for what they set (Linux clears
/// every process's; this one's is what matters in practice).
fn forget_undo(p: &Process, set: &Set, sem: Option<usize>) {
    let mut undo = p.sem_undo.0.lock().unwrap_or_else(|e| e.into_inner());
    match (sem, undo.get_mut(&set.id)) {
        (Some(i), Some(adj)) => adj[i] = 0,
        (None, _) => {
            undo.remove(&set.id);
        }
        _ => {}
    }
}

/// One `struct sembuf`.
#[derive(Debug, Clone, Copy)]
struct Op {
    num: u16,
    op: i16,
    flags: i16,
}

pub(super) fn semtimedop<M: GuestMemory + ?Sized>(p: &Process, t: &Thread, mem: &M, id: u64, sops: u64, nsops: u64, timeout: u64) -> Result<i64, i64> {
    if nsops == 0 {
        return Err(errno::EINVAL);
    }
    if nsops as usize > SEMOPM {
        return Err(errno::E2BIG);
    }
    let mut raw = vec![0u8; nsops as usize * 6];
    mem.read(sops, &mut raw)?;
    let ops: Vec<Op> = raw
        .chunks(6)
        .map(|c| Op { num: u16::from_le_bytes([c[0], c[1]]), op: i16::from_le_bytes([c[2], c[3]]), flags: i16::from_le_bytes([c[4], c[5]]) })
        .collect();
    let deadline = if timeout == 0 {
        None
    } else {
        let ts: [i64; 2] = mem.read_pod(timeout)?;
        if ts[0] < 0 || !(0..1_000_000_000).contains(&ts[1]) {
            return Err(errno::EINVAL);
        }
        Some(Instant::now() + Duration::new(ts[0] as u64, ts[1] as u32))
    };
    let set = find(id)?;
    loop {
        {
            let mut s = lock(&set);
            if s.removed {
                return Err(errno::EIDRM);
            }
            if ops.iter().any(|o| o.num as usize >= s.vals.len()) {
                return Err(errno::EFBIG);
            }
            match try_ops(&s.vals, &ops) {
                Ok(Some(vals)) => {
                    s.vals = vals;
                    for o in &ops {
                        s.pids[o.num as usize] = p.pid as i32;
                    }
                    s.otime = now();
                    s.forget(&t.waker);
                    if ops.iter().any(|o| o.op != 0) {
                        s.changed();
                    }
                    let n = s.vals.len();
                    drop(s);
                    if ops.iter().any(|o| o.flags & SEM_UNDO != 0) {
                        let mut undo = p.sem_undo.0.lock().unwrap_or_else(|e| e.into_inner());
                        let adj = undo.entry(set.id).or_insert_with(|| vec![0; n]);
                        for o in ops.iter().filter(|o| o.flags & SEM_UNDO != 0) {
                            adj[o.num as usize] -= o.op as i32;
                        }
                    }
                    return Ok(0);
                }
                Ok(None) => {
                    // What blocks it: the first operation that can't go ahead.
                    let blocked = first_blocked(&s.vals, &ops);
                    if blocked.is_some_and(|o| o.flags & IPC_NOWAIT != 0) {
                        s.forget(&t.waker);
                        return Err(errno::EAGAIN);
                    }
                    let wants = blocked.map(|o| vec![(o.num, o.op == 0)]).unwrap_or_default();
                    s.forget(&t.waker);
                    s.waiting.push((t.waker.clone(), wants));
                }
                Err(e) => return Err(e),
            }
        }
        if p.signal_ready(t) || p.exiting() {
            lock(&set).forget(&t.waker);
            return Err(errno::EINTR);
        }
        // A change after the look above has woken the waker already, so
        // this returns at once. (PARK: made again once woken, still
        // registered so the wake reaches it.)
        match block::wait_woken(t, deadline) {
            Ok(true) => {}
            Ok(false) => {
                lock(&set).forget(&t.waker);
                return Err(errno::EAGAIN);
            }
            Err(e) => return Err(e),
        }
    }
}

/// The values after `ops` if they can all go ahead now (Ok(None) if one
/// must wait; ERANGE past the maximum).
fn try_ops(vals: &[i32], ops: &[Op]) -> Result<Option<Vec<i32>>, i64> {
    let mut v = vals.to_vec();
    for o in ops {
        let x = &mut v[o.num as usize];
        match o.op {
            0 if *x != 0 => return Ok(None),
            0 => {}
            d if d < 0 && *x < -(d as i32) => return Ok(None),
            d => {
                *x += d as i32;
                if *x > SEMVMX {
                    return Err(errno::ERANGE);
                }
            }
        }
    }
    Ok(Some(v))
}

fn first_blocked<'a>(vals: &[i32], ops: &'a [Op]) -> Option<&'a Op> {
    let mut v = vals.to_vec();
    for o in ops {
        let x = &mut v[o.num as usize];
        if (o.op == 0 && *x != 0) || (o.op < 0 && *x < -(o.op as i32)) {
            return Some(o);
        }
        *x += o.op as i32;
    }
    None
}

/// Process `p` has ended: its `SEM_UNDO` adjustments are applied (each
/// value kept within 0 and the maximum, as Linux does).
pub(super) fn exit(p: &Process) {
    let undo = std::mem::take(&mut *p.sem_undo.0.lock().unwrap_or_else(|e| e.into_inner()));
    for (id, adj) in undo {
        let Ok(set) = find(id as u64) else { continue };
        let mut s = lock(&set);
        for (v, a) in s.vals.iter_mut().zip(adj) {
            *v = (*v + a).clamp(0, SEMVMX);
        }
        s.changed();
    }
}
