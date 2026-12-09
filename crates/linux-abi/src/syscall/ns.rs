//! Namespaces: `unshare` and `clone`'s CLONE_NEW* flags, user namespaces
//! (ids, uid and gid maps, capabilities), and their `/proc` files.
//!
//! A **user namespace** is real here, as far as a process can tell: one made
//! with CLONE_NEWUSER has every capability in it, its ids are those its uid
//! and gid maps give (`/proc/<pid>/uid_map`, written once, as an
//! unprivileged Linux process may: one line mapping the caller's own id),
//! the overflow id 65534 until then, and files' owners are shown through the
//! maps too. The host's ids never change: what the maps give is what the
//! guest is told (a process that's root in its namespace is still the Mac
//! user to macOS, as Linux's is still that user outside). Ids are kept as
//! the initial namespace knows them ("kuids", the host's), as Linux keeps
//! them, and mapped as they're shown or taken.
//!
//! The **other kinds** are accepted and isolate nothing: CLONE_NEWNS
//! (each process already has its own copy of the filesystem view, made at
//! fork, so mounts change only it and its later children), CLONE_NEWIPC,
//! CLONE_NEWUTS, CLONE_NEWCGROUP, CLONE_NEWNET and CLONE_NEWTIME. Each gives
//! the process a new namespace id (`/proc/<pid>/ns/*`), as programs compare
//! those. As on Linux they need CAP_SYS_ADMIN in the caller's user
//! namespace, so an unprivileged process gets EPERM unless it is in a user
//! namespace it made (or asks for a new one in the same call).
//! CLONE_NEWPID isn't done: EINVAL.
//!
//! State is per process ([`Creds`]): inherited by fork, kept across exec
//! (capabilities recomputed, as Linux does) and moved with a process to
//! another host. A namespace is shared by the processes in it on one host;
//! one that moves takes a copy (a map written later on either side isn't
//! seen on the other).

use std::sync::{Arc, Mutex, MutexGuard};

use super::Process;
use crate::{
    errno,
    memory::{GuestMemory, GuestMemoryExt},
    wire::{Decoder, Encoder, Truncated},
};

pub(super) const CLONE_NEWTIME: u64 = 0x80;
pub(super) const CLONE_NEWNS: u64 = 0x20000;
pub(super) const CLONE_NEWCGROUP: u64 = 0x0200_0000;
pub(super) const CLONE_NEWUTS: u64 = 0x0400_0000;
pub(super) const CLONE_NEWIPC: u64 = 0x0800_0000;
pub(super) const CLONE_NEWUSER: u64 = 0x1000_0000;
pub(super) const CLONE_NEWPID: u64 = 0x2000_0000;
pub(super) const CLONE_NEWNET: u64 = 0x4000_0000;
/// The namespace flags `clone` takes (CLONE_NEWTIME's bit is part of its
/// exit signal there: only `unshare` and `clone3` have it).
pub(super) const CLONE_NAMESPACES: u64 = CLONE_NEWNS | CLONE_NEWCGROUP | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET;

/// What an id with no mapping shows as (`/proc/sys/kernel/overflowuid`).
pub const OVERFLOW_ID: u32 = 65534;
/// Linux 6.x's highest capability number (CAP_CHECKPOINT_RESTORE).
pub(super) const CAP_LAST_CAP: u64 = 40;
const ALL_CAPS: u64 = (1 << (CAP_LAST_CAP + 1)) - 1;
const CAP_SETGID: u32 = 6;
const CAP_SETUID: u32 = 7;
const CAP_SETPCAP: u32 = 8;
const CAP_SYS_ADMIN: u32 = 21;
/// How deep user namespaces nest (Linux's 32).
const MAX_DEPTH: u32 = 32;
/// Lines a uid or gid map may have.
const MAX_EXTENTS: usize = 340;
/// `/proc/sys/user/max_user_namespaces` in the initial namespace.
const MAX_USER_NAMESPACES: u64 = 15000;

/// `securebits`.
const SECBIT_NOROOT: u32 = 1 << 0;
const SECBIT_KEEP_CAPS: u32 = 1 << 4;
const SECBIT_KEEP_CAPS_LOCKED: u32 = 1 << 5;
const SECBIT_NO_CAP_AMBIENT_RAISE: u32 = 1 << 6;
const SECURE_ALL_BITS: u32 = 0x55;
const SECURE_ALL_LOCKS: u32 = 0xaa;

/// The namespace ids of the initial namespaces, as a Linux machine
/// numbers them (`/proc/<pid>/ns/*` links, the files' inodes).
const INITIAL: [u32; 7] = [4026531835, 4026531839, 4026531841, 4026531840, 4026531834, 4026531834, 4026531838];
const INITIAL_USER: u32 = 4026531837;
const INITIAL_PID: u32 = 4026531836;

/// The kinds of namespace besides user and pid, by their place in
/// [`State::others`].
const CGROUP: usize = 0;
const IPC: usize = 1;
const MNT: usize = 2;
const NET: usize = 3;
const TIME: usize = 4;
const TIME_FOR_CHILDREN: usize = 5;
const UTS: usize = 6;

/// A file of `/proc/<pid>/ns/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kind(u8);

/// `/proc/<pid>/ns/`'s names, and what each link names.
const KINDS: [(&[u8], &str); 10] = [
    (b"cgroup", "cgroup"),
    (b"ipc", "ipc"),
    (b"mnt", "mnt"),
    (b"net", "net"),
    (b"pid", "pid"),
    (b"pid_for_children", "pid"),
    (b"time", "time"),
    (b"time_for_children", "time"),
    (b"user", "user"),
    (b"uts", "uts"),
];

impl Kind {
    pub(crate) fn named(name: &[u8]) -> Option<Kind> {
        KINDS.iter().position(|(n, _)| *n == name).map(|i| Kind(i as u8))
    }

    pub(crate) fn names() -> impl Iterator<Item = &'static [u8]> {
        KINDS.iter().map(|(n, _)| *n)
    }
}

/// The files of `/proc/<pid>/` this module answers for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PidFile {
    UidMap,
    GidMap,
    SetGroups,
    OomScoreAdj,
    OomAdj,
}

pub(crate) const PID_FILES: [(&[u8], PidFile); 5] = [
    (b"uid_map", PidFile::UidMap),
    (b"gid_map", PidFile::GidMap),
    (b"setgroups", PidFile::SetGroups),
    (b"oom_score_adj", PidFile::OomScoreAdj),
    (b"oom_adj", PidFile::OomAdj),
];

/// A file of `/proc/sys` this module answers for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SysFile {
    MaxUserNamespaces,
    OverflowUid,
    OverflowGid,
    UnprivilegedUsernsClone,
}

/// The one of `/proc/sys/<parts>` this is, if any.
pub(crate) fn sys_file(parts: &[&[u8]]) -> Option<SysFile> {
    Some(match parts {
        [b"user", b"max_user_namespaces"] => SysFile::MaxUserNamespaces,
        [b"kernel", b"overflowuid"] => SysFile::OverflowUid,
        [b"kernel", b"overflowgid"] => SysFile::OverflowGid,
        [b"kernel", b"unprivileged_userns_clone"] => SysFile::UnprivilegedUsernsClone,
        _ => return None,
    })
}

/// A uid or gid map: extents of (first id inside, first id in the initial
/// namespace, count), as Linux keeps them (what's written gives the second
/// relative to the parent namespace; it's translated as it's written).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct IdMap(Vec<[u32; 3]>);

impl IdMap {
    /// The id inside for `kid` (an id of the initial namespace's).
    fn up(&self, kid: u32) -> Option<u32> {
        self.0.iter().find(|[_, lower, n]| kid.wrapping_sub(*lower) < *n).map(|[first, lower, _]| first + (kid - lower))
    }

    /// The initial namespace's id for `id` inside.
    fn down(&self, id: u32) -> Option<u32> {
        self.down_range(id, 1)
    }

    /// Like [`IdMap::down`], for `count` ids from `id`, which must all be in
    /// one extent.
    fn down_range(&self, id: u32, count: u32) -> Option<u32> {
        let last = id.checked_add(count - 1)?;
        self.0.iter().find(|[first, _, n]| id >= *first && last - first < *n).map(|[first, lower, _]| lower + (id - first))
    }
}

/// A user namespace other than the initial one.
#[derive(Debug)]
pub(crate) struct UserNs {
    /// Its number (`/proc/<pid>/ns/user`'s).
    id: u32,
    /// The namespace it was made in (None: the initial one).
    parent: Option<Arc<UserNs>>,
    /// How deep it is: 1 for a child of the initial one.
    depth: u32,
    /// Its maker's effective uid (as the initial namespace knows it):
    /// a process in the parent namespace with that euid has every
    /// capability in it.
    owner: u32,
    state: Mutex<NsState>,
}

#[derive(Debug, Clone)]
struct NsState {
    uid_map: Option<IdMap>,
    gid_map: Option<IdMap>,
    /// `/proc/<pid>/setgroups`: whether `setgroups` may be called in it.
    setgroups: bool,
    /// `/proc/sys/user/max_user_namespaces` as set in it, and how many user
    /// namespaces it holds (its descendants).
    max_user_namespaces: u64,
    user_namespaces: u64,
}

/// User namespaces in the initial one (on this host).
static INITIAL_COUNT: Mutex<u64> = Mutex::new(0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl UserNs {
    fn state(&self) -> MutexGuard<'_, NsState> {
        lock(&self.state)
    }

    /// Its ancestors, from its parent up (the initial one not included).
    fn ancestors(&self) -> impl Iterator<Item = &Arc<UserNs>> {
        std::iter::successors(self.parent.as_ref(), |n| n.parent.as_ref())
    }
}

impl Drop for UserNs {
    fn drop(&mut self) {
        for a in self.ancestors() {
            let mut s = a.state();
            s.user_namespaces = s.user_namespaces.saturating_sub(1);
        }
        let mut n = lock(&INITIAL_COUNT);
        *n = n.saturating_sub(1);
    }
}

type Ns = Option<Arc<UserNs>>;

fn ns_id(ns: &Ns) -> u32 {
    ns.as_ref().map_or(INITIAL_USER, |n| n.id)
}

fn depth(ns: &Ns) -> u32 {
    ns.as_ref().map_or(0, |n| n.depth)
}

/// The id `ns` shows for `kid` (None: it has none for it).
fn uid_up(ns: &Ns, kid: u32) -> Option<u32> {
    match ns {
        None => Some(kid),
        Some(n) => n.state().uid_map.as_ref()?.up(kid),
    }
}

fn gid_up(ns: &Ns, kid: u32) -> Option<u32> {
    match ns {
        None => Some(kid),
        Some(n) => n.state().gid_map.as_ref()?.up(kid),
    }
}

fn uid_down(ns: &Ns, id: u32) -> Option<u32> {
    match ns {
        None => Some(id),
        Some(n) => n.state().uid_map.as_ref()?.down(id),
    }
}

fn gid_down(ns: &Ns, id: u32) -> Option<u32> {
    match ns {
        None => Some(id),
        Some(n) => n.state().gid_map.as_ref()?.down(id),
    }
}

/// The first number a namespace made here gets: above Linux's initial
/// namespaces' ([`INITIAL`], around 0xf0000000).
const FIRST_ID: u32 = 0xf001_0000;
/// Namespace numbers come to a host in blocks of this many.
const ID_BLOCK: u32 = 256;

/// A new namespace number, no other namespace's on any host: from a block
/// of them this host has, handed out through a per-user counter
/// (`$TMPDIR/macwl-$UID/nsids`, under `flock`), as pid ranges are.
fn new_id() -> u32 {
    static NEXT: Mutex<(u32, u32)> = Mutex::new((0, 0));
    let mut next = lock(&NEXT);
    if next.0 == next.1 {
        let blocks = (u32::MAX - FIRST_ID) / ID_BLOCK + 1;
        // Without the counter, a block by chance.
        let block = claim_id_block().map_or_else(|| unsafe { libc::arc4random_uniform(blocks) }, |n| (n % blocks as u64) as u32);
        let first = FIRST_ID + block * ID_BLOCK;
        *next = (first, first.wrapping_add(ID_BLOCK));
    }
    let id = next.0;
    next.0 = next.0.wrapping_add(1);
    id
}

/// The next block of namespace numbers from the per-user counter.
fn claim_id_block() -> Option<u64> {
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsRawFd;
    let dir = std::env::temp_dir().join(format!("macwl-{}", unsafe { libc::getuid() }));
    std::fs::create_dir_all(&dir).ok()?;
    let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("nsids")).ok()?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let n: u64 = text.trim().parse().unwrap_or(0);
    file.set_len(0).ok()?;
    file.rewind().ok()?;
    file.write_all(format!("{}\n", n.wrapping_add(1)).as_bytes()).ok()?;
    // Closing the file unlocks it.
    Some(n)
}

/// Capabilities, as Linux keeps them for a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Caps {
    effective: u64,
    permitted: u64,
    inheritable: u64,
    bounding: u64,
    ambient: u64,
    securebits: u32,
}

impl Default for Caps {
    /// An unprivileged process's: none, with every one in the bounding set.
    fn default() -> Caps {
        Caps { effective: 0, permitted: 0, inheritable: 0, bounding: ALL_CAPS, ambient: 0, securebits: 0 }
    }
}

/// A process's credentials and namespaces.
#[derive(Debug, Default)]
pub struct Creds(Mutex<State>);

#[derive(Debug, Clone)]
struct State {
    user: Ns,
    /// Its other namespaces' numbers (by [`CGROUP`] and the rest).
    others: [u32; 7],
    /// Real, effective, saved and filesystem ids, as the initial namespace
    /// knows them (the host's, until set in a user namespace).
    uid: [u32; 4],
    gid: [u32; 4],
    /// Supplementary groups set in a user namespace (None: the host's).
    groups: Option<Vec<u32>>,
    caps: Caps,
    oom_score_adj: i32,
}

impl Default for State {
    fn default() -> State {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        State { user: None, others: INITIAL, uid: [uid; 4], gid: [gid; 4], groups: None, caps: Caps::default(), oom_score_adj: 0 }
    }
}

const R: usize = 0;
const E: usize = 1;
const S: usize = 2;
const FS: usize = 3;

impl State {
    /// Whether it has capability `cap` in namespace `target` (Linux's
    /// `cap_capable`): its effective set's if that's its own; every one if
    /// `target` is below its own and was made by a process with its euid
    /// (from its namespace, or one below it).
    fn capable(&self, target: &Ns, cap: u32) -> bool {
        let mine = ns_id(&self.user);
        let mut ns = target.clone();
        loop {
            if ns_id(&ns) == mine {
                return self.caps.effective & (1 << cap) != 0;
            }
            let Some(n) = ns else { return false };
            if n.depth <= depth(&self.user) {
                return false;
            }
            if ns_id(&n.parent) == mine && n.owner == self.uid[E] {
                return true;
            }
            ns = n.parent.clone();
        }
    }

    fn in_user_ns(&self) -> bool {
        self.user.is_some()
    }

    fn uid_seen(&self, kid: u32) -> u32 {
        uid_up(&self.user, kid).unwrap_or(OVERFLOW_ID)
    }

    fn gid_seen(&self, kid: u32) -> u32 {
        gid_up(&self.user, kid).unwrap_or(OVERFLOW_ID)
    }

    /// Whether the namespace flags `flags` may be had (`unshare`, and
    /// `clone` for its child).
    fn check(&self, flags: u64) -> Result<(), i64> {
        if flags & CLONE_NEWUSER != 0 {
            if depth(&self.user) >= MAX_DEPTH {
                return Err(errno::ENOSPC);
            }
            // Its maker's ids must mean something where it's made.
            if uid_up(&self.user, self.uid[E]).is_none() || gid_up(&self.user, self.gid[E]).is_none() {
                return Err(errno::EPERM);
            }
            if let Some(n) = &self.user
                && std::iter::once(n).chain(n.ancestors()).any(|a| {
                    let s = a.state();
                    s.user_namespaces >= s.max_user_namespaces
                })
            {
                return Err(errno::ENOSPC);
            }
            if *lock(&INITIAL_COUNT) >= MAX_USER_NAMESPACES {
                return Err(errno::ENOSPC);
            }
        }
        let others = CLONE_NEWNS | CLONE_NEWCGROUP | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWNET | CLONE_NEWTIME;
        // The rest are made in the new user namespace, if there is one,
        // where the caller has every capability.
        if flags & others != 0 && flags & CLONE_NEWUSER == 0 && !self.capable(&self.user, CAP_SYS_ADMIN) {
            return Err(errno::EPERM);
        }
        Ok(())
    }

    /// Enter new namespaces of the kinds `flags` names (checked).
    fn enter(&mut self, flags: u64) {
        if flags & CLONE_NEWUSER != 0 {
            let parent = self.user.take();
            let (setgroups, depth) = match &parent {
                Some(p) => (p.state().setgroups, p.depth + 1),
                None => (true, 1),
            };
            let ns = UserNs {
                id: new_id(),
                parent,
                depth,
                owner: self.uid[E],
                state: Mutex::new(NsState { uid_map: None, gid_map: None, setgroups, max_user_namespaces: MAX_USER_NAMESPACES, user_namespaces: 0 }),
            };
            for a in ns.ancestors() {
                a.state().user_namespaces += 1;
            }
            *lock(&INITIAL_COUNT) += 1;
            self.user = Some(Arc::new(ns));
            // Every capability in it, as for its maker on Linux.
            self.caps = Caps { effective: ALL_CAPS, permitted: ALL_CAPS, inheritable: 0, bounding: ALL_CAPS, ambient: 0, securebits: 0 };
        }
        for (flag, kind) in [(CLONE_NEWCGROUP, CGROUP), (CLONE_NEWIPC, IPC), (CLONE_NEWNS, MNT), (CLONE_NEWNET, NET), (CLONE_NEWTIME, TIME_FOR_CHILDREN), (CLONE_NEWUTS, UTS)] {
            if flags & flag != 0 {
                self.others[kind] = new_id();
            }
        }
    }

    /// What an `execve` makes of its capabilities (Linux's
    /// `cap_bprm_creds_from_file`, for a file without capabilities and not
    /// set-id): root in its namespace gets its bounding and inheritable
    /// sets, others what's ambient.
    fn exec(&mut self) {
        let c = &mut self.caps;
        let mut permitted = 0;
        let mut effective = false;
        if c.securebits & SECBIT_NOROOT == 0 {
            let (r, e) = (uid_up(&self.user, self.uid[R]) == Some(0), uid_up(&self.user, self.uid[E]) == Some(0));
            if r || e {
                permitted = c.bounding | c.inheritable;
            }
            effective = e;
        }
        c.permitted = permitted | c.ambient;
        c.effective = if effective { c.permitted } else { c.ambient };
        c.securebits &= !SECBIT_KEEP_CAPS;
        self.uid[S] = self.uid[E];
        self.uid[FS] = self.uid[E];
        self.gid[S] = self.gid[E];
        self.gid[FS] = self.gid[E];
        self.others[TIME] = self.others[TIME_FOR_CHILDREN];
    }

    /// Linux's `cap_task_fix_setuid`: what changing uids from `old` does to
    /// the capabilities.
    fn fix_setuid(&mut self, old: [u32; 4]) {
        if self.caps.securebits & 1 << 2 != 0 {
            return; // SECBIT_NO_SETUID_FIXUP
        }
        let root = |kid| uid_up(&self.user, kid) == Some(0);
        let was = root(old[R]) || root(old[E]) || root(old[S]);
        let is = root(self.uid[R]) || root(self.uid[E]) || root(self.uid[S]);
        let (old_e, new_e) = (root(old[E]), root(self.uid[E]));
        let c = &mut self.caps;
        if was && !is {
            if c.securebits & SECBIT_KEEP_CAPS == 0 {
                c.permitted = 0;
                c.effective = 0;
            }
            c.ambient = 0;
        }
        if old_e && !new_e {
            c.effective = 0;
        }
        if !old_e && new_e {
            c.effective = c.permitted;
        }
    }

    fn encode(&self, e: &mut Encoder) {
        // The user namespaces, from the outermost.
        let chain: Vec<&Arc<UserNs>> = match &self.user {
            Some(n) => {
                let mut v: Vec<_> = std::iter::once(n).chain(n.ancestors()).collect();
                v.reverse();
                v
            }
            None => Vec::new(),
        };
        e.u64(chain.len() as u64);
        for n in chain {
            let s = n.state();
            e.u64(n.id as u64).u64(n.owner as u64).bool(s.setgroups).u64(s.max_user_namespaces);
            for map in [&s.uid_map, &s.gid_map] {
                e.bool(map.is_some());
                let extents = map.as_ref().map_or(&[][..], |m| &m.0[..]);
                e.u64(extents.len() as u64);
                for x in extents {
                    e.u64(x[0] as u64).u64(x[1] as u64).u64(x[2] as u64);
                }
            }
        }
        for id in self.others.iter().chain(&self.uid).chain(&self.gid) {
            e.u64(*id as u64);
        }
        e.bool(self.groups.is_some());
        let groups = self.groups.as_deref().unwrap_or_default();
        e.u64(groups.len() as u64);
        for &g in groups {
            e.u64(g as u64);
        }
        let c = &self.caps;
        e.u64(c.effective).u64(c.permitted).u64(c.inheritable).u64(c.bounding).u64(c.ambient).u64(c.securebits as u64);
        e.i64(self.oom_score_adj as i64);
    }

    fn decode(d: &mut Decoder) -> Result<State, Truncated> {
        let mut user: Ns = None;
        for _ in 0..d.count(48)? {
            let (id, owner, setgroups, max) = (d.u64()? as u32, d.u64()? as u32, d.bool()?, d.u64()?);
            let mut maps = [None, None];
            for map in &mut maps {
                let set = d.bool()?;
                let extents = (0..d.count(24)?).map(|_| Ok([d.u64()? as u32, d.u64()? as u32, d.u64()? as u32])).collect::<Result<Vec<_>, Truncated>>()?;
                *map = set.then_some(IdMap(extents));
            }
            let [uid_map, gid_map] = maps;
            let depth = depth(&user) + 1;
            let ns = UserNs { id, parent: user.take(), depth, owner, state: Mutex::new(NsState { uid_map, gid_map, setgroups, max_user_namespaces: max, user_namespaces: 0 }) };
            for a in ns.ancestors() {
                a.state().user_namespaces += 1;
            }
            *lock(&INITIAL_COUNT) += 1;
            user = Some(Arc::new(ns));
        }
        let mut s = State { user, ..State::default() };
        for id in s.others.iter_mut().chain(&mut s.uid).chain(&mut s.gid) {
            *id = d.u64()? as u32;
        }
        let set = d.bool()?;
        let groups = (0..d.count(8)?).map(|_| Ok(d.u64()? as u32)).collect::<Result<Vec<_>, Truncated>>()?;
        s.groups = set.then_some(groups);
        s.caps = Caps { effective: d.u64()?, permitted: d.u64()?, inheritable: d.u64()?, bounding: d.u64()?, ambient: d.u64()?, securebits: d.u64()? as u32 };
        s.oom_score_adj = d.i64()? as i32;
        Ok(s)
    }
}

impl Creds {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0)
    }

    fn snapshot(&self) -> State {
        self.state().clone()
    }

    /// A forked child's: the same (the namespaces shared), in the time
    /// namespace made for children.
    pub(crate) fn fork(&self) -> Creds {
        let mut s = self.snapshot();
        s.others[TIME] = s.others[TIME_FOR_CHILDREN];
        Creds(Mutex::new(s))
    }

    /// The process replaced its program.
    pub(crate) fn exec(&self) {
        self.state().exec();
    }

    pub(crate) fn encode(&self, e: &mut Encoder) {
        self.state().encode(e);
    }

    pub(crate) fn decode(d: &mut Decoder) -> Result<Creds, Truncated> {
        State::decode(d).map(|s| Creds(Mutex::new(s)))
    }
}

impl Process {
    /// Whether it may change its mounts (`mount`, `umount2`,
    /// `pivot_root`): as on Linux, with CAP_SYS_ADMIN in a user namespace
    /// other than the initial one (one it, or an ancestor, made).
    pub fn may_admin_mounts(&self) -> bool {
        let s = self.creds.state();
        s.in_user_ns() && s.capable(&s.user, CAP_SYS_ADMIN)
    }

    /// Whether it's in a user namespace other than the initial one.
    pub fn in_user_namespace(&self) -> bool {
        self.creds.state().in_user_ns()
    }

    /// A `clone` child's side: it enters the new namespaces its parent's
    /// `clone` asked for ([`super::Fork::namespaces`], checked then).
    pub fn enter_namespaces(&self, flags: u64) {
        if flags != 0 {
            self.creds.state().enter(flags);
        }
    }
}

/// `clone`'s namespace flags, for its child: EPERM or ENOSPC as Linux
/// would, EINVAL for what isn't done (CLONE_NEWPID).
pub(super) fn check_clone(p: &Process, flags: u64) -> Result<u64, i64> {
    const CLONE_FS: u64 = 0x200;
    let ns = flags & CLONE_NAMESPACES;
    if ns & CLONE_NEWUSER != 0 && flags & CLONE_FS != 0 {
        return Err(errno::EINVAL);
    }
    if ns & CLONE_NEWPID != 0 {
        p.unimplemented(format!("pid namespaces (clone flags {flags:#x})"));
        return Err(errno::EINVAL);
    }
    p.creds.state().check(ns)?;
    Ok(ns)
}

/// `unshare(flags)`.
pub(super) fn unshare(p: &Process, flags: u64) -> Result<i64, i64> {
    const CLONE_VM: u64 = 0x100;
    const CLONE_FS: u64 = 0x200;
    const CLONE_FILES: u64 = 0x400;
    const CLONE_SIGHAND: u64 = 0x800;
    const CLONE_THREAD: u64 = 0x10000;
    const CLONE_SYSVSEM: u64 = 0x40000;
    let known = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SYSVSEM | CLONE_NAMESPACES | CLONE_NEWTIME;
    if flags & !known != 0 {
        return Err(errno::EINVAL);
    }
    // A process's own fd table, filesystem view and undo list are already
    // its own; sharing memory or handlers with other threads can't be
    // undone. A new user namespace is had only by a process of one thread
    // (Linux takes CLONE_NEWUSER as CLONE_THREAD too).
    let implied = if flags & CLONE_NEWUSER != 0 { CLONE_THREAD } else { 0 };
    if (flags | implied) & (CLONE_VM | CLONE_SIGHAND | CLONE_THREAD) != 0 && p.thread_count() > 1 {
        return Err(errno::EINVAL);
    }
    if flags & CLONE_NEWPID != 0 {
        p.unimplemented(format!("pid namespaces (unshare flags {flags:#x})"));
        return Err(errno::EINVAL);
    }
    let ns = flags & (CLONE_NAMESPACES | CLONE_NEWTIME);
    let mut s = p.creds.state();
    s.check(ns)?;
    s.enter(ns);
    Ok(0)
}

/// `setns(fd, nstype)`: no fd here is a namespace's (opening
/// `/proc/<pid>/ns/*` gives a file standing in for one), so EINVAL, as
/// Linux says of any other file.
pub(super) fn setns(p: &Process, fd: u64) -> Result<i64, i64> {
    p.fds.get(fd)?;
    Err(errno::EINVAL)
}

/// Which id a `get*id` call asks for.
#[derive(Debug, Clone, Copy)]
pub(super) enum Id {
    Uid,
    Euid,
    Gid,
    Egid,
}

/// `getuid` and the like.
pub(super) fn getid(p: &Process, id: Id) -> i64 {
    let s = p.creds.state();
    if !s.in_user_ns() {
        return unsafe {
            match id {
                Id::Uid => libc::getuid(),
                Id::Euid => libc::geteuid(),
                Id::Gid => libc::getgid(),
                Id::Egid => libc::getegid(),
            }
        } as i64;
    }
    (match id {
        Id::Uid => s.uid_seen(s.uid[R]),
        Id::Euid => s.uid_seen(s.uid[E]),
        Id::Gid => s.gid_seen(s.gid[R]),
        Id::Egid => s.gid_seen(s.gid[E]),
    }) as i64
}

/// `getresuid`/`getresgid`.
pub(super) fn getresids<M: GuestMemory + ?Sized>(p: &Process, mem: &M, ptrs: [u64; 3], group: bool) -> Result<i64, i64> {
    let s = p.creds.snapshot();
    if !s.in_user_ns() {
        return super::misc::getresids(mem, ptrs, group);
    }
    for (ptr, i) in ptrs.into_iter().zip([R, E, S]) {
        let id = if group { s.gid_seen(s.gid[i]) } else { s.uid_seen(s.uid[i]) };
        mem.write_pod(ptr, &id)?;
    }
    Ok(0)
}

/// The host's supplementary groups.
fn host_groups() -> Vec<u32> {
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) }.max(0) as usize;
    let mut groups = vec![0 as libc::gid_t; n];
    let n = unsafe { libc::getgroups(n as i32, groups.as_mut_ptr()) }.max(0) as usize;
    groups.truncate(n);
    groups
}

/// `getgroups`: in a user namespace, each as it maps there (65534 if not).
pub(super) fn getgroups<M: GuestMemory + ?Sized>(p: &Process, mem: &M, size: u64, list: u64) -> Result<i64, i64> {
    let s = p.creds.snapshot();
    if !s.in_user_ns() {
        return super::misc::getgroups(mem, size, list);
    }
    let groups: Vec<u32> = s.groups.clone().unwrap_or_else(host_groups).into_iter().map(|g| s.gid_seen(g)).collect();
    if size == 0 {
        return Ok(groups.len() as i64);
    }
    if (size as usize) < groups.len() {
        return Err(errno::EINVAL);
    }
    let bytes: Vec<u8> = groups.iter().flat_map(|g| g.to_le_bytes()).collect();
    mem.write(list, &bytes)?;
    Ok(groups.len() as i64)
}

/// `setgroups(size, list)`: with CAP_SETGID in its user namespace, once
/// that has a gid map and allows it (`/proc/<pid>/setgroups`); EPERM
/// otherwise, as for an unprivileged process.
pub(super) fn setgroups<M: GuestMemory + ?Sized>(p: &Process, mem: &M, size: u64, list: u64) -> Result<i64, i64> {
    const NGROUPS_MAX: u64 = 65536;
    if size > NGROUPS_MAX {
        return Err(errno::EINVAL);
    }
    let mut s = p.creds.state();
    let allowed = s.user.as_ref().is_some_and(|n| {
        let st = n.state();
        st.gid_map.is_some() && st.setgroups
    });
    if !allowed || !s.capable(&s.user, CAP_SETGID) {
        return Err(errno::EPERM);
    }
    let mut groups = Vec::with_capacity(size as usize);
    for i in 0..size {
        let g: u32 = mem.read_pod(list + i * 4)?;
        groups.push(gid_down(&s.user, g).ok_or(errno::EINVAL)?);
    }
    s.groups = Some(groups);
    Ok(0)
}

/// The `set*id` calls: `nr` with arguments `args`, for uids or (`group`)
/// gids. Outside a user namespace, an unprivileged process's
/// ([`super::misc::setids`]). In one, Linux's rules: with CAP_SETUID (or
/// CAP_SETGID) any id the namespace maps, without only those it has; an id
/// it doesn't map is EINVAL.
pub(super) fn setids(p: &Process, nr: u64, args: [u64; 3], group: bool) -> Result<i64, i64> {
    use crate::nr::*;
    let n = match nr {
        SETUID | SETGID => 1,
        SETREUID | SETREGID => 2,
        _ => 3,
    };
    let mut s = p.creds.state();
    if !s.in_user_ns() {
        return super::misc::setids(&args[..n], group);
    }
    let user = s.user.clone();
    let mut new = [None; 3];
    for i in 0..n {
        if args[i] as u32 != u32::MAX || n == 1 {
            let down = if group { gid_down(&user, args[i] as u32) } else { uid_down(&user, args[i] as u32) };
            new[i] = Some(down.ok_or(errno::EINVAL)?);
        }
    }
    let privileged = s.capable(&user, if group { CAP_SETGID } else { CAP_SETUID });
    let old = if group { s.gid } else { s.uid };
    let has = |k: u32| old[R] == k || old[E] == k || old[S] == k;
    let mut ids = old;
    match n {
        1 => {
            let k = new[0].unwrap();
            if privileged {
                ids = [k; 4];
            } else if k == old[R] || k == old[S] {
                ids[E] = k;
                ids[FS] = k;
            } else {
                return Err(errno::EPERM);
            }
        }
        2 => {
            if !privileged && (new[0].is_some_and(|k| k != old[R] && k != old[E]) || new[1].is_some_and(|k| !has(k))) {
                return Err(errno::EPERM);
            }
            if let Some(k) = new[0] {
                ids[R] = k;
            }
            if let Some(k) = new[1] {
                ids[E] = k;
            }
            if new[0].is_some() || new[1].is_some_and(|k| k != old[R]) {
                ids[S] = ids[E];
            }
            ids[FS] = ids[E];
        }
        _ => {
            if !privileged && new.iter().flatten().any(|&k| !has(k)) {
                return Err(errno::EPERM);
            }
            for (i, k) in new.into_iter().enumerate() {
                if let Some(k) = k {
                    ids[i] = k;
                }
            }
            ids[FS] = ids[E];
        }
    }
    if group {
        s.gid = ids;
    } else {
        s.uid = ids;
        s.fix_setuid(old);
    }
    Ok(0)
}

/// The ids `fchownat`/`fchown` take, as the host knows them: in a user
/// namespace, through its maps (EINVAL for one it doesn't map); -1 stays.
pub(super) fn chown_ids(p: &Process, uid: u64, gid: u64) -> Result<(u64, u64), i64> {
    let s = p.creds.state();
    if !s.in_user_ns() {
        return Ok((uid, gid));
    }
    let map = |id: u64, down: fn(&Ns, u32) -> Option<u32>| -> Result<u64, i64> {
        if id as u32 == u32::MAX { Ok(id) } else { down(&s.user, id as u32).map(u64::from).ok_or(errno::EINVAL) }
    };
    Ok((map(uid, uid_down)?, map(gid, gid_down)?))
}

/// A `stat` result as the process sees it: in a user namespace, the
/// owner's ids through its maps (65534 for those it doesn't map).
pub(super) fn seen(p: &Process, mut st: libc::stat) -> libc::stat {
    let s = p.creds.state();
    if s.in_user_ns() {
        st.st_uid = s.uid_seen(st.st_uid);
        st.st_gid = s.gid_seen(st.st_gid);
    }
    st
}

// Capabilities.

const V1: u32 = 0x1998_0330;
const V2: u32 = 0x2007_1026;
const V3: u32 = 0x2008_0522;

/// `capget(header, data)`: the process's (or another's, by the header's
/// pid) effective, permitted and inheritable sets. A version the caller
/// doesn't know is told the one to use, with EINVAL.
pub(super) fn capget<M: GuestMemory + ?Sized>(p: &Process, mem: &M, header: u64, data: u64) -> Result<i64, i64> {
    let version: u32 = mem.read_pod(header)?;
    let pid: i32 = mem.read_pod(header + 4)?;
    let words = match version {
        V1 => 1,
        V2 | V3 => 2,
        _ => {
            mem.write_pod(header, &V3)?;
            return if data == 0 { Ok(0) } else { Err(errno::EINVAL) };
        }
    };
    if pid < 0 {
        return Err(errno::EINVAL);
    }
    let caps = with_target(p, if pid == 0 { p.pid } else { pid as i64 }, |q| q.creds.state().caps)?;
    if data != 0 {
        let mut out = Vec::new();
        for w in 0..words {
            for set in [caps.effective, caps.permitted, caps.inheritable] {
                out.extend_from_slice(&((set >> (32 * w)) as u32).to_le_bytes());
            }
        }
        mem.write(data, &out)?;
    }
    Ok(0)
}

/// `capset(header, data)`: the process's own sets, as Linux allows them
/// changed: none permitted that wasn't, none effective that isn't
/// permitted, none inheritable that wasn't unless permitted (or, with
/// CAP_SETPCAP, in the bounding set).
pub(super) fn capset<M: GuestMemory + ?Sized>(p: &Process, mem: &M, header: u64, data: u64) -> Result<i64, i64> {
    let version: u32 = mem.read_pod(header)?;
    let pid: i32 = mem.read_pod(header + 4)?;
    let words = match version {
        V1 => 1,
        V2 | V3 => 2,
        _ => return Err(errno::EINVAL),
    };
    if pid != 0 && pid as i64 != p.pid {
        return Err(errno::EPERM);
    }
    let mut raw = vec![0u8; 12 * words];
    mem.read(data, &mut raw)?;
    let word = |w: usize, i: usize| u32::from_le_bytes(raw[12 * w + 4 * i..12 * w + 4 * i + 4].try_into().unwrap()) as u64;
    let set = |i: usize| (0..words).fold(0u64, |acc, w| acc | word(w, i) << (32 * w));
    let (effective, permitted, inheritable) = (set(0), set(1), set(2));
    let mut s = p.creds.state();
    let old = s.caps;
    let reach = if s.capable(&s.user, CAP_SETPCAP) { old.inheritable | old.bounding } else { old.inheritable | old.permitted };
    if inheritable & !reach != 0 || inheritable & !(old.inheritable | old.bounding) != 0 || permitted & !old.permitted != 0 || effective & !permitted != 0 {
        return Err(errno::EPERM);
    }
    s.caps.effective = effective;
    s.caps.permitted = permitted;
    s.caps.inheritable = inheritable;
    s.caps.ambient &= permitted & inheritable;
    Ok(0)
}

pub(super) const PR_GET_KEEPCAPS: u64 = 7;
pub(super) const PR_SET_KEEPCAPS: u64 = 8;
pub(super) const PR_CAPBSET_READ: u64 = 23;
pub(super) const PR_CAPBSET_DROP: u64 = 24;
pub(super) const PR_GET_SECUREBITS: u64 = 27;
pub(super) const PR_SET_SECUREBITS: u64 = 28;
pub(super) const PR_CAP_AMBIENT: u64 = 47;

/// The capability `prctl`s: the bounding set (read; dropped with
/// CAP_SETPCAP), the ambient set, keep-caps and the securebits.
pub(super) fn prctl_caps(p: &Process, option: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> Result<i64, i64> {
    let mut s = p.creds.state();
    let bit = |cap: u64| if cap <= CAP_LAST_CAP { Ok(1u64 << cap) } else { Err(errno::EINVAL) };
    match option {
        PR_CAPBSET_READ => Ok((s.caps.bounding & bit(a2)? != 0) as i64),
        PR_CAPBSET_DROP => {
            let b = bit(a2)?;
            if !s.capable(&s.user, CAP_SETPCAP) {
                return Err(errno::EPERM);
            }
            s.caps.bounding &= !b;
            Ok(0)
        }
        PR_GET_KEEPCAPS => Ok((s.caps.securebits & SECBIT_KEEP_CAPS != 0) as i64),
        PR_SET_KEEPCAPS => {
            if a2 > 1 {
                return Err(errno::EINVAL);
            }
            if s.caps.securebits & SECBIT_KEEP_CAPS_LOCKED != 0 {
                return Err(errno::EPERM);
            }
            if a2 == 1 { s.caps.securebits |= SECBIT_KEEP_CAPS } else { s.caps.securebits &= !SECBIT_KEEP_CAPS }
            Ok(0)
        }
        PR_GET_SECUREBITS => Ok(s.caps.securebits as i64),
        PR_SET_SECUREBITS => {
            let (old, new) = (s.caps.securebits, a2 as u32);
            // A locked bit can't change, nor a lock be lifted.
            let locked = ((old & SECURE_ALL_LOCKS) >> 1) & (old ^ new) != 0 || old & SECURE_ALL_LOCKS & !new != 0;
            if locked || a2 & !((SECURE_ALL_BITS | SECURE_ALL_LOCKS) as u64) != 0 || !s.capable(&s.user, CAP_SETPCAP) {
                return Err(errno::EPERM);
            }
            s.caps.securebits = new;
            Ok(0)
        }
        PR_CAP_AMBIENT => {
            const IS_SET: u64 = 1;
            const RAISE: u64 = 2;
            const LOWER: u64 = 3;
            const CLEAR_ALL: u64 = 4;
            if a2 == CLEAR_ALL {
                if a3 | a4 | a5 != 0 {
                    return Err(errno::EINVAL);
                }
                s.caps.ambient = 0;
                return Ok(0);
            }
            let b = bit(a3)?;
            if a4 | a5 != 0 {
                return Err(errno::EINVAL);
            }
            match a2 {
                IS_SET => Ok((s.caps.ambient & b != 0) as i64),
                LOWER => {
                    s.caps.ambient &= !b;
                    Ok(0)
                }
                RAISE => {
                    if s.caps.permitted & s.caps.inheritable & b == 0 || s.caps.securebits & SECBIT_NO_CAP_AMBIENT_RAISE != 0 {
                        return Err(errno::EPERM);
                    }
                    s.caps.ambient |= b;
                    Ok(0)
                }
                _ => Err(errno::EINVAL),
            }
        }
        _ => Err(errno::EINVAL),
    }
}

// `/proc`.

/// Run `f` with process `pid`'s state: the caller's own, or another's the
/// kernel runs.
fn with_target<T>(p: &Process, pid: i64, f: impl FnOnce(&Process) -> T) -> Result<T, i64> {
    if pid == p.pid {
        return Ok(f(p));
    }
    let mut f = Some(f);
    let mut out = None;
    p.kernel.with_process(p, pid, &mut |q, _| out = f.take().map(|f| f(q)))?;
    out.ok_or(errno::ESRCH)
}

/// `/proc/<pid>/ns/<kind>`'s namespace number, for process `q`.
pub(crate) fn ns_number(q: &Process, kind: Kind) -> u32 {
    let s = q.creds.state();
    match KINDS[kind.0 as usize].0 {
        b"cgroup" => s.others[CGROUP],
        b"ipc" => s.others[IPC],
        b"mnt" => s.others[MNT],
        b"net" => s.others[NET],
        b"pid" | b"pid_for_children" => INITIAL_PID,
        b"time" => s.others[TIME],
        b"time_for_children" => s.others[TIME_FOR_CHILDREN],
        b"user" => ns_id(&s.user),
        _ => s.others[UTS],
    }
}

/// Where `/proc/<pid>/ns/<kind>` points: `user:[4026531837]`.
pub(crate) fn ns_link(q: &Process, kind: Kind) -> Vec<u8> {
    format!("{}:[{}]", KINDS[kind.0 as usize].1, ns_number(q, kind)).into_bytes()
}

/// A stat of `/proc/<pid>/ns/<kind>` followed: nsfs's file, its inode the
/// namespace's number.
pub(crate) fn ns_stat(q: &Process, kind: Kind) -> libc::stat {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_mode = libc::S_IFREG | 0o444;
    st.st_nlink = 1;
    st.st_ino = ns_number(q, kind) as u64;
    st.st_dev = 4; // nsfs's (0:4)
    st.st_uid = q.creds.state().uid[E];
    st.st_gid = q.creds.state().gid[E];
    st
}

fn show_map(map: &IdMap, reader: &Ns, up: fn(&Ns, u32) -> Option<u32>) -> String {
    map.0.iter().map(|[first, lower, n]| format!("{first:>10} {:>10} {n:>10}\n", up(reader, *lower).unwrap_or(u32::MAX))).collect()
}

/// What process `p` reads in `/proc/<pid>/<file>` of process `q`. The
/// second column of a map is relative to the reader's namespace, or (a
/// reader in `q`'s own) to its parent, as Linux shows it.
pub(crate) fn pid_file(p: &Process, q: &Process, file: PidFile) -> Vec<u8> {
    let target = q.creds.snapshot();
    let reader = p.creds.state().user.clone();
    let lower = match &target.user {
        Some(n) if ns_id(&reader) == n.id => n.parent.clone(),
        _ => reader,
    };
    let text = match file {
        PidFile::UidMap | PidFile::GidMap => {
            let uid = file == PidFile::UidMap;
            match &target.user {
                None => format!("{:>10} {:>10} {:>10}\n", 0, 0, u32::MAX),
                Some(n) => {
                    let st = n.state();
                    let map = if uid { &st.uid_map } else { &st.gid_map };
                    map.as_ref().map(|m| show_map(m, &lower, if uid { uid_up } else { gid_up })).unwrap_or_default()
                }
            }
        }
        PidFile::SetGroups => {
            let allowed = target.user.as_ref().is_none_or(|n| n.state().setgroups);
            (if allowed { "allow\n" } else { "deny\n" }).into()
        }
        PidFile::OomScoreAdj => format!("{}\n", target.oom_score_adj),
        PidFile::OomAdj => format!("{}\n", oom_adj_of(target.oom_score_adj)),
    };
    text.into_bytes()
}

/// `oom_adj`, the old scale (-17 to 15) of `oom_score_adj` (-1000 to 1000).
fn oom_adj_of(score_adj: i32) -> i32 {
    if score_adj == 1000 { 15 } else { score_adj * 17 / 1000 }
}

/// What `/proc/sys/<file>` reads.
pub(crate) fn sys_contents(p: &Process, file: SysFile) -> Vec<u8> {
    match file {
        SysFile::MaxUserNamespaces => {
            let max = p.creds.state().user.as_ref().map_or(MAX_USER_NAMESPACES, |n| n.state().max_user_namespaces);
            format!("{max}\n").into_bytes()
        }
        SysFile::OverflowUid | SysFile::OverflowGid => format!("{OVERFLOW_ID}\n").into_bytes(),
        SysFile::UnprivilegedUsernsClone => b"1\n".to_vec(),
    }
}

/// Whether a write to `/proc/sys/<file>` may be taken (the file is opened
/// read-write for it).
pub(crate) fn sys_writable(file: SysFile) -> bool {
    file == SysFile::MaxUserNamespaces
}

/// A write to one of the `/proc` files this module answers for, by the
/// open file's path (`/proc/<pid>/uid_map`, as [`crate::proc`] names
/// them, wherever `/proc` is mounted): None if it isn't one.
pub(super) fn proc_write(p: &Process, file: &crate::fs::OpenFile, data: &[u8], off: Option<u64>) -> Option<Result<i64, i64>> {
    use std::os::fd::AsRawFd;
    let rest = file.path.as_deref()?.strip_prefix(b"/proc/")?;
    let parts: Vec<&[u8]> = rest.split(|&b| b == b'/').collect();
    let what = match parts.as_slice() {
        [b"sys", sys @ ..] => match sys_file(sys)? {
            f if sys_writable(f) => Err(f),
            _ => return Some(Err(errno::EACCES)),
        },
        [pid, name] => Ok((*pid, PID_FILES.iter().find(|(n, _)| n == name)?.1)),
        _ => return None,
    };
    // Only what /proc made (a generated file), never a file of the root's.
    crate::shm::ShmFile::of(file.host.as_raw_fd())?;
    let at = off.unwrap_or_else(|| file.pos.load(std::sync::atomic::Ordering::Acquire));
    let r = match what {
        Err(sys) => write_sys(p, sys, data),
        Ok((pid, f)) => {
            let pid = std::str::from_utf8(pid).ok().and_then(|n| n.parse::<i64>().ok());
            match pid {
                None => Err(errno::ENOENT),
                // Linux takes a map whole, from the start.
                Some(_) if at != 0 && matches!(f, PidFile::UidMap | PidFile::GidMap | PidFile::SetGroups) => Err(errno::EINVAL),
                Some(pid) => {
                    let writer = p.creds.snapshot();
                    with_target(p, pid, |q| write_pid_file(&writer, q, f, data)).and_then(|r| r)
                }
            }
        }
    };
    Some(r.map(|()| data.len() as i64))
}

fn write_sys(p: &Process, file: SysFile, data: &[u8]) -> Result<(), i64> {
    let s = p.creds.snapshot();
    let n = std::str::from_utf8(data).ok().and_then(|t| t.trim().parse::<u64>().ok()).ok_or(errno::EINVAL)?;
    match (file, &s.user) {
        // A user namespace's own limit, by root there (CAP_SYS_RESOURCE).
        (SysFile::MaxUserNamespaces, Some(ns)) if s.capable(&s.user, 24) => {
            if n > i32::MAX as u64 {
                return Err(errno::EINVAL);
            }
            ns.state().max_user_namespaces = n;
            Ok(())
        }
        _ => Err(errno::EACCES),
    }
}

/// Parse the lines of a uid or gid map: "inside outside count" each.
fn parse_map(data: &[u8]) -> Result<Vec<[u32; 3]>, i64> {
    let text = std::str::from_utf8(data).map_err(|_| errno::EINVAL)?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    let mut out = Vec::new();
    for line in text.split('\n') {
        let fields: Vec<u32> = line.split_ascii_whitespace().map(|f| f.parse().map_err(|_| errno::EINVAL)).collect::<Result<_, _>>()?;
        let &[first, lower, count] = fields.as_slice() else { return Err(errno::EINVAL) };
        if count == 0 || first.checked_add(count - 1).is_none() || lower.checked_add(count - 1).is_none() {
            return Err(errno::EINVAL);
        }
        out.push([first, lower, count]);
    }
    if out.is_empty() || out.len() > MAX_EXTENTS {
        return Err(errno::EINVAL);
    }
    // No two may overlap, inside or out.
    for (i, a) in out.iter().enumerate() {
        for b in &out[i + 1..] {
            let overlaps = |x: u32, y: u32| x <= y + (b[2] - 1) && y <= x + (a[2] - 1);
            if overlaps(a[0], b[0]) || overlaps(a[1], b[1]) {
                return Err(errno::EINVAL);
            }
        }
    }
    Ok(out)
}

/// Write `data` to process `q`'s `file`, as process `writer` (its
/// credentials). Linux's rules for a map (`map_write`): once only, by a
/// process in `q`'s namespace or its parent with the capability there
/// (CAP_SETUID or CAP_SETGID); one line mapping the writer's own effective
/// id, unless it has that capability in the parent namespace too; a gid
/// map that way only once `setgroups` is "deny".
fn write_pid_file(writer: &State, q: &Process, file: PidFile, data: &[u8]) -> Result<(), i64> {
    if matches!(file, PidFile::OomScoreAdj | PidFile::OomAdj) {
        let v: i32 = std::str::from_utf8(data).ok().and_then(|t| t.trim().parse().ok()).ok_or(errno::EINVAL)?;
        let score = match file {
            PidFile::OomScoreAdj if (-1000..=1000).contains(&v) => v,
            PidFile::OomAdj if (-17..=15).contains(&v) => if v == 15 { 1000 } else { v * 1000 / 17 },
            _ => return Err(errno::EINVAL),
        };
        // Going below 0 needs CAP_SYS_RESOURCE (in the initial namespace).
        if score < 0 {
            return Err(errno::EACCES);
        }
        q.creds.state().oom_score_adj = score;
        return Ok(());
    }
    let target = q.creds.state().user.clone();
    let Some(ns) = target.clone() else { return Err(errno::EPERM) };
    let (mine, parent) = (ns_id(&writer.user), ns_id(&ns.parent));
    if mine != ns.id && mine != parent {
        return Err(errno::EPERM);
    }
    if file == PidFile::SetGroups {
        let text = std::str::from_utf8(data).map_err(|_| errno::EINVAL)?.trim_end();
        let allow = match text {
            "allow" => true,
            "deny" => false,
            _ => return Err(errno::EINVAL),
        };
        if !writer.capable(&target, CAP_SYS_ADMIN) {
            return Err(errno::EPERM);
        }
        let mut st = ns.state();
        // Too late once there's a gid map; and no allowing what the
        // parent denies.
        if st.gid_map.is_some() || (allow && !st.setgroups) {
            return Err(errno::EPERM);
        }
        st.setgroups = allow;
        return Ok(());
    }
    let uid = file == PidFile::UidMap;
    let cap = if uid { CAP_SETUID } else { CAP_SETGID };
    let extents = parse_map(data)?;
    if !writer.capable(&target, cap) {
        return Err(errno::EPERM);
    }
    // Ids of the parent namespace, as the initial one knows them.
    let mut lowered = Vec::with_capacity(extents.len());
    for [first, lower, count] in extents {
        let down = if uid { ns.parent.as_ref().map(|n| n.state().uid_map.clone()) } else { ns.parent.as_ref().map(|n| n.state().gid_map.clone()) };
        let k = match down {
            None => Some(lower),
            Some(map) => map.and_then(|m| m.down_range(lower, count)),
        };
        lowered.push([first, k.ok_or(errno::EPERM)?, count]);
    }
    let mut st = ns.state();
    let setgroups = st.setgroups;
    let slot = if uid { &mut st.uid_map } else { &mut st.gid_map };
    if slot.is_some() {
        return Err(errno::EPERM);
    }
    let own = if uid { writer.uid[E] } else { writer.gid[E] };
    let unprivileged_ok = lowered.len() == 1 && lowered[0][2] == 1 && lowered[0][1] == own && (uid || !setgroups);
    if !unprivileged_ok && !writer.capable(&ns.parent, cap) {
        return Err(errno::EPERM);
    }
    *slot = Some(IdMap(lowered));
    Ok(())
}

/// What `/proc/<pid>/status` shows of process `q` (None: one this kernel
/// doesn't run) to `p`: its uids and gids (real, effective, saved, fs) as
/// `p`'s namespace sees them, and its capability sets (inheritable,
/// permitted, effective, bounding, ambient).
pub(crate) fn status_of(p: &Process, q: Option<&Process>) -> ([u32; 4], [u32; 4], [u64; 5]) {
    let target = match q {
        Some(q) => q.creds.snapshot(),
        None => State::default(),
    };
    let reader = p.creds.snapshot();
    let c = target.caps;
    (target.uid.map(|k| reader.uid_seen(k)), target.gid.map(|k| reader.gid_seen(k)), [c.inheritable, c.permitted, c.effective, c.bounding, c.ambient])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Namespace numbers don't come round again (they once did after
    /// 65536), nor are they the initial namespaces'.
    #[test]
    fn namespace_numbers_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..70_000 {
            let id = new_id();
            assert!(id >= FIRST_ID && !INITIAL.contains(&id) && id != INITIAL_USER && id != INITIAL_PID, "{id:#x}");
            assert!(seen.insert(id), "{id:#x} twice");
        }
    }
}
