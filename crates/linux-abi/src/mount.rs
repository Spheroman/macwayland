//! A process's mount table: what [`crate::fs::Filesystem`] resolves guest
//! paths through, and what `mount`, `umount2`, `pivot_root` and `chroot`
//! change (`crate::syscall::mount`).
//!
//! Each process has its own copy (made at fork, carried when it moves to
//! another host), so it's the process's mount namespace: mounts it makes
//! affect it and the children it forks afterwards, nobody else.
//!
//! Mounts are kept as Linux keeps them: each has an id, the mount it's
//! mounted on (its parent) and a mount point in the namespace. A path is
//! looked up from the namespace's root mount, crossing into a child mount
//! where the path reaches its mount point, and into the mount on top where
//! several are stacked on one point; a mount whose point another child of
//! the same parent covers isn't reached (as on Linux). What a mount shows
//! is a host directory or file (a bind, or a tmpfs: a fresh directory of
//! the runtime's own), or one of the emulated trees (`/proc`, the host's
//! devices, a devpts), wherever it's mounted.

use crate::{
    errno,
    wire::{Decoder, Encoder, Truncated},
};

/// `mount` flags (`MS_*`).
pub mod ms {
    pub const RDONLY: u64 = 1;
    pub const NOSUID: u64 = 2;
    pub const NODEV: u64 = 4;
    pub const NOEXEC: u64 = 8;
    pub const REMOUNT: u64 = 32;
    pub const NOSYMFOLLOW: u64 = 256;
    pub const NOATIME: u64 = 1024;
    pub const NODIRATIME: u64 = 2048;
    pub const BIND: u64 = 4096;
    pub const MOVE: u64 = 8192;
    pub const REC: u64 = 16384;
    pub const SILENT: u64 = 32768;
    pub const UNBINDABLE: u64 = 1 << 17;
    pub const PRIVATE: u64 = 1 << 18;
    pub const SLAVE: u64 = 1 << 19;
    pub const SHARED: u64 = 1 << 20;
    pub const RELATIME: u64 = 1 << 21;
    pub const STRICTATIME: u64 = 1 << 24;
    /// The flags a mount has of its own (as opposed to its file system's,
    /// or the call's).
    pub const PER_MOUNT: u64 = RDONLY | NOSUID | NODEV | NOEXEC | NOSYMFOLLOW | NOATIME | NODIRATIME | RELATIME | STRICTATIME;
    pub const PROPAGATION: u64 = UNBINDABLE | PRIVATE | SLAVE | SHARED;
}

/// An emulated tree a mount can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    /// `/proc` ([`crate::proc`]).
    Proc,
    /// The host's devices, as `/dev` shows them (with `/dev/shm`, `/dev/pts`,
    /// `/dev/fd` and the like emulated).
    Dev,
    /// A devpts: the host's pseudo-terminal slaves, as `/dev/pts` shows them.
    Devpts,
}

/// What a mount shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A host directory or file (its path, without a trailing slash).
    Host(Vec<u8>),
    /// An emulated tree, from this path in it ("" for its top, else
    /// starting with `/`).
    Special(Special, Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub id: u64,
    /// The id of the mount it's on; 0 for the namespace's root.
    pub parent: u64,
    /// Where it's mounted, as a normalised path in the namespace.
    pub point: Vec<u8>,
    pub source: Source,
    /// Its own flags ([`ms::PER_MOUNT`]).
    pub flags: u64,
    /// The file system type and source `/proc/self/mounts` shows; empty
    /// for a host directory's (the host's own, from `statfs`).
    pub fstype: Vec<u8>,
    pub device: Vec<u8>,
    /// The path in its file system it shows (`mountinfo`'s fourth field).
    pub root: Vec<u8>,
}

/// The first mount id (the one `/proc/self/mountinfo` always started with).
const FIRST_ID: u64 = 20;

/// A mount table, and the process's root in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// In the order they were mounted.
    pub mounts: Vec<Mount>,
    next_id: u64,
    /// The process's root directory (`chroot`), as a path in the namespace.
    pub root: Vec<u8>,
    /// Nothing has been mounted or unmounted since it was made (only
    /// `--bind`s added): with the host's `/` as root, paths go to the host
    /// untouched.
    pub pristine: bool,
}

/// The part of `path` below `dir` ("" for `dir` itself, else starting with
/// `/`), if `path` is `dir` or inside it. Both normalised.
pub fn below<'a>(path: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    if dir == b"/" {
        return Some(if path == b"/" { b"" } else { path });
    }
    let rest = path.strip_prefix(dir)?;
    (rest.is_empty() || rest.starts_with(b"/")).then_some(rest)
}

/// `dir` and a path below it as [`below`] gives one.
pub fn under(dir: &[u8], rest: &[u8]) -> Vec<u8> {
    match (dir, rest) {
        (_, b"") => dir.to_vec(),
        (b"/", _) => rest.to_vec(),
        _ => [dir, rest].concat(),
    }
}

impl Table {
    /// A host directory as `/`, with `/proc` and `/dev` on it.
    pub fn new(root: &[u8]) -> Table {
        let mut t = Table { mounts: Vec::new(), next_id: FIRST_ID, root: b"/".to_vec(), pristine: true };
        let root = if root.len() > 1 { root.strip_suffix(b"/").unwrap_or(root) } else { root };
        t.push(0, b"/".to_vec(), Source::Host(root.to_vec()), 0, b"", b"", b"/".to_vec());
        let base = FIRST_ID;
        t.push(base, b"/proc".to_vec(), Source::Special(Special::Proc, Vec::new()), ms::NOSUID | ms::NODEV | ms::NOEXEC, b"proc", b"proc", b"/".to_vec());
        t.push(base, b"/dev".to_vec(), Source::Special(Special::Dev, Vec::new()), ms::NOSUID, b"devtmpfs", b"devtmpfs", b"/".to_vec());
        t
    }

    fn push(&mut self, parent: u64, point: Vec<u8>, source: Source, flags: u64, fstype: &[u8], device: &[u8], root: Vec<u8>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.mounts.push(Mount { id, parent, point, source, flags, fstype: fstype.to_vec(), device: device.to_vec(), root });
        id
    }

    /// The host root it started with, if the process still sees just that
    /// (the fast path: the host resolves paths itself).
    pub fn host_root(&self) -> bool {
        self.pristine && self.root == b"/" && matches!(&self.mounts[0].source, Source::Host(h) if h == b"/")
    }

    /// The namespace path of a guest path (absolute, normalised).
    pub fn ns(&self, guest: &[u8]) -> Vec<u8> {
        under(&self.root, if guest == b"/" { b"" } else { guest })
    }

    /// The guest path of a namespace path, if it's inside the root.
    pub fn guest(&self, ns: &[u8]) -> Option<Vec<u8>> {
        below(ns, &self.root).map(|rest| if rest.is_empty() { b"/".to_vec() } else { rest.to_vec() })
    }

    /// The mount a namespace path is in, and the path below its mount point.
    pub fn locate<'a>(&self, ns: &'a [u8]) -> Option<(usize, &'a [u8])> {
        let candidates: Vec<usize> = (0..self.mounts.len()).filter(|&i| below(ns, &self.mounts[i].point).is_some()).collect();
        let mut cur = *candidates.iter().find(|&&i| self.mounts[i].parent == 0)?;
        loop {
            let id = self.mounts[cur].id;
            // The first child the path reaches; of mounts stacked there, the last.
            let next = candidates.iter().copied().filter(|&i| i != cur && self.mounts[i].parent == id).min_by_key(|&i| (self.mounts[i].point.len(), std::cmp::Reverse(i)));
            match next {
                Some(i) => cur = i,
                None => break,
            }
        }
        Some((cur, below(ns, &self.mounts[cur].point)?))
    }

    /// The visible mount whose mount point `ns` is, if it shows an emulated
    /// tree (checked as each component is resolved, so cheaply first).
    pub fn special_at(&self, ns: &[u8]) -> Option<&Mount> {
        if !self.mounts.iter().any(|m| matches!(m.source, Source::Special(..)) && m.point == ns) {
            return None;
        }
        match self.locate(ns)? {
            (i, b"") if matches!(self.mounts[i].source, Source::Special(..)) => Some(&self.mounts[i]),
            _ => None,
        }
    }

    /// Where a namespace path is: the mount's source with the path below
    /// it, and whether the mount is read-only.
    pub fn source_of(&self, ns: &[u8]) -> Option<(Source, bool)> {
        let (i, rest) = self.locate(ns)?;
        let m = &self.mounts[i];
        let source = match &m.source {
            Source::Host(h) => Source::Host(under(h, rest)),
            Source::Special(k, sub) => Source::Special(*k, [sub.as_slice(), rest].concat()),
        };
        Some((source, m.flags & ms::RDONLY != 0))
    }

    /// The mount whose root `ns` is (the top one, if several are stacked).
    fn mount_root(&self, ns: &[u8]) -> Result<usize, i64> {
        match self.locate(ns) {
            Some((i, b"")) => Ok(i),
            _ => Err(errno::EINVAL),
        }
    }

    /// The mount and those mounted on it, and on those, and so on.
    fn subtree(&self, i: usize) -> Vec<usize> {
        let mut out = vec![i];
        let mut k = 0;
        while k < out.len() {
            let id = self.mounts[out[k]].id;
            let children: Vec<usize> = (0..self.mounts.len()).filter(|&j| self.mounts[j].parent == id && !out.contains(&j)).collect();
            out.extend(children);
            k += 1;
        }
        out
    }

    /// Add a mount at `point` (which exists), on what's there now.
    pub fn mount(&mut self, point: &[u8], source: Source, flags: u64, fstype: &[u8], device: &[u8]) -> Result<(), i64> {
        let (parent, _) = self.locate(point).ok_or(errno::ENOENT)?;
        let parent = self.mounts[parent].id;
        self.push(parent, point.to_vec(), source, flags & ms::PER_MOUNT, fstype, device, b"/".to_vec());
        self.pristine = false;
        Ok(())
    }

    /// A bind mount (`MS_BIND`) of `from` at `to`, with the mounts below
    /// `from` too if `rec`. The new mount has the flags the one `from` is
    /// in has.
    pub fn bind(&mut self, from: &[u8], to: &[u8], rec: bool) -> Result<(), i64> {
        let (si, rest) = self.locate(from).ok_or(errno::ENOENT)?;
        let (pi, _) = self.locate(to).ok_or(errno::ENOENT)?;
        let src = self.mounts[si].clone();
        let source = match &src.source {
            Source::Host(h) => Source::Host(under(h, rest)),
            Source::Special(k, sub) => Source::Special(*k, [sub.as_slice(), rest].concat()),
        };
        // What's below it, found before the new mount is there.
        let copies: Vec<Mount> = if rec {
            self.subtree(si).into_iter().skip(1).map(|j| self.mounts[j].clone()).filter(|m| below(&m.point, from).is_some_and(|r| !r.is_empty())).collect()
        } else {
            Vec::new()
        };
        let parent = self.mounts[pi].id;
        let root = under(&src.root, rest);
        let new = self.push(parent, to.to_vec(), source, src.flags, &src.fstype, &src.device, root);
        let mut ids = std::collections::HashMap::from([(src.id, new)]);
        for m in copies {
            // A parent outside what's copied (one it covers) can't be.
            let Some(&parent) = ids.get(&m.parent) else { continue };
            let point = under(to, below(&m.point, from).unwrap_or_default());
            let id = self.push(parent, point, m.source, m.flags, &m.fstype, &m.device, m.root);
            ids.insert(m.id, id);
        }
        self.pristine = false;
        Ok(())
    }

    /// `MS_MOVE`: the mount whose root `from` is, and those on it, to `to`.
    pub fn move_mount(&mut self, from: &[u8], to: &[u8]) -> Result<(), i64> {
        let i = self.mount_root(from)?;
        if self.mounts[i].parent == 0 || below(to, from).is_some() {
            return Err(errno::EINVAL);
        }
        let (pi, _) = self.locate(to).ok_or(errno::ENOENT)?;
        let parent = self.mounts[pi].id;
        for j in self.subtree(i) {
            let m = &mut self.mounts[j];
            m.point = under(to, below(&m.point, from).unwrap_or_default());
        }
        self.mounts[i].parent = parent;
        self.pristine = false;
        Ok(())
    }

    /// Set the flags of the mount whose root `point` is (`MS_REMOUNT`):
    /// `set` and `clear` bits, and with `rec` those of the mounts below it.
    pub fn set_flags(&mut self, point: &[u8], set: u64, clear: u64, rec: bool) -> Result<(), i64> {
        let i = self.mount_root(point)?;
        let which = if rec { self.subtree(i) } else { vec![i] };
        for j in which {
            let m = &mut self.mounts[j];
            m.flags = (m.flags & !clear | set) & ms::PER_MOUNT;
        }
        self.pristine = false;
        Ok(())
    }

    /// `umount2`: the mount whose root `point` is goes, with those on it
    /// (`detach`; else they make it EBUSY).
    pub fn umount(&mut self, point: &[u8], detach: bool) -> Result<(), i64> {
        let i = self.mount_root(point)?;
        if self.mounts[i].parent == 0 {
            return Err(errno::EINVAL);
        }
        let gone = self.subtree(i);
        if gone.len() > 1 && !detach {
            return Err(errno::EBUSY);
        }
        let ids: Vec<u64> = gone.iter().map(|&j| self.mounts[j].id).collect();
        self.mounts.retain(|m| !ids.contains(&m.id));
        self.pristine = false;
        Ok(())
    }

    /// `pivot_root`: the mount whose root `new` is becomes the namespace's
    /// root, the mounts in it moving up to `/`; the old root and everything
    /// else go below `old` (which is `new` or below it), which is where they
    /// end up relative to the new root. Returns the new path of a namespace
    /// path that was `new` or below it (for the working directory),
    /// through the closure it returns.
    pub fn pivot_root(&mut self, new: &[u8], old: &[u8]) -> Result<impl Fn(&[u8]) -> Vec<u8> + use<>, i64> {
        if self.root != b"/" {
            return Err(errno::EINVAL);
        }
        let ni = self.mount_root(new)?;
        let (ri, _) = self.locate(b"/").ok_or(errno::EINVAL)?;
        if ni == ri || self.mounts[ni].parent == 0 {
            return Err(errno::EBUSY);
        }
        let put_old = match below(old, new) {
            Some(b"") => b"/".to_vec(),
            Some(rest) => rest.to_vec(),
            None => return Err(errno::EINVAL),
        };
        let inside = self.subtree(ni);
        let bases: Vec<usize> = (0..self.mounts.len()).filter(|&j| self.mounts[j].parent == 0).collect();
        for j in 0..self.mounts.len() {
            let m = &mut self.mounts[j];
            m.point = if inside.contains(&j) {
                let rest = below(&m.point, new).unwrap_or_default();
                if rest.is_empty() { b"/".to_vec() } else { rest.to_vec() }
            } else {
                under(&put_old, if m.point == b"/" { b"" } else { &m.point })
            };
        }
        self.mounts[ni].parent = 0;
        // The old root goes on whatever's at `old` in the new tree.
        for &j in &bases {
            self.mounts[j].parent = u64::MAX;
        }
        let (at, _) = self.locate(&put_old).ok_or(errno::EINVAL)?;
        let at = self.mounts[at].id;
        for &j in &bases {
            self.mounts[j].parent = at;
        }
        // The new root first: listings start with it.
        let root = self.mounts.remove(ni);
        self.mounts.insert(0, root);
        self.pristine = false;
        let new = new.to_vec();
        Ok(move |path: &[u8]| match below(path, &new) {
            _ if path == b"/" => b"/".to_vec(),
            Some(b"") => b"/".to_vec(),
            Some(rest) => rest.to_vec(),
            None => under(&put_old, path),
        })
    }

    /// `chroot`: `ns` is the process's root from now on.
    pub fn chroot(&mut self, ns: &[u8]) {
        self.root = ns.to_vec();
        self.pristine = false;
    }

    pub fn encode(&self, e: &mut Encoder) {
        e.u64(self.mounts.len() as u64);
        for m in &self.mounts {
            e.u64(m.id).u64(m.parent).bytes(&m.point).u64(m.flags).bytes(&m.fstype).bytes(&m.device).bytes(&m.root);
            match &m.source {
                Source::Host(h) => e.u64(0).bytes(h),
                Source::Special(k, sub) => e.u64(1 + *k as u64).bytes(sub),
            };
        }
        e.u64(self.next_id).bytes(&self.root).bool(self.pristine);
    }

    pub fn decode(d: &mut Decoder) -> Result<Table, Truncated> {
        let n = d.count(64)?;
        let mut mounts = Vec::with_capacity(n);
        for _ in 0..n {
            let (id, parent, point, flags) = (d.u64()?, d.u64()?, d.bytes()?, d.u64()?);
            let (fstype, device, root) = (d.bytes()?, d.bytes()?, d.bytes()?);
            let source = match (d.u64()?, d.bytes()?) {
                (0, h) => Source::Host(h),
                (1, sub) => Source::Special(Special::Proc, sub),
                (2, sub) => Source::Special(Special::Dev, sub),
                (3, sub) => Source::Special(Special::Devpts, sub),
                _ => return Err(Truncated),
            };
            mounts.push(Mount { id, parent, point, source, flags, fstype, device, root });
        }
        if mounts.is_empty() {
            return Err(Truncated);
        }
        Ok(Table { mounts, next_id: d.u64()?, root: d.bytes()?, pristine: d.bool()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(t: &Table, ns: &str) -> Option<String> {
        match t.source_of(ns.as_bytes())?.0 {
            Source::Host(h) => Some(String::from_utf8(h).unwrap()),
            Source::Special(k, sub) => Some(format!("{k:?}:{}", String::from_utf8(sub).unwrap())),
        }
    }

    #[test]
    fn lookups_cross_into_mounts() {
        let mut t = Table::new(b"/r");
        assert_eq!(host(&t, "/etc/x").unwrap(), "/r/etc/x");
        assert_eq!(host(&t, "/proc/self").unwrap(), "Proc:/self");
        t.mount(b"/a", Source::Host(b"/h/a".to_vec()), 0, b"", b"").unwrap();
        assert_eq!(host(&t, "/a/b").unwrap(), "/h/a/b");
        // Stacked: the top one shows.
        t.mount(b"/a", Source::Host(b"/h/top".to_vec()), 0, b"", b"").unwrap();
        assert_eq!(host(&t, "/a/b").unwrap(), "/h/top/b");
        t.umount(b"/a", false).unwrap();
        assert_eq!(host(&t, "/a/b").unwrap(), "/h/a/b");
        // A mount on the root's /x/y covered by a later one on /x isn't reached.
        t.mount(b"/x/y", Source::Host(b"/h/y".to_vec()), 0, b"", b"").unwrap();
        t.mount(b"/x", Source::Host(b"/h/x".to_vec()), 0, b"", b"").unwrap();
        assert_eq!(host(&t, "/x/y/z").unwrap(), "/h/x/y/z");
    }

    #[test]
    fn rec_bind_and_pivot() {
        let mut t = Table::new(b"/r");
        t.mount(b"/tmp", Source::Host(b"/t".to_vec()), 0, b"tmpfs", b"tmpfs").unwrap();
        t.bind(b"/tmp/newroot", b"/tmp/newroot", true).unwrap();
        let rebase = t.pivot_root(b"/tmp", b"/tmp/oldroot").unwrap();
        assert_eq!(rebase(b"/tmp"), b"/");
        assert_eq!(host(&t, "/oldroot/etc").unwrap(), "/r/etc");
        assert_eq!(host(&t, "/oldroot/proc/1").unwrap(), "Proc:/1");
        assert_eq!(host(&t, "/newroot/x").unwrap(), "/t/newroot/x");
        t.bind(b"/oldroot", b"/newroot", true).unwrap();
        assert_eq!(host(&t, "/newroot/dev/null").unwrap(), "Dev:/null");
        t.umount(b"/oldroot", true).unwrap();
        assert_eq!(host(&t, "/oldroot/etc").unwrap(), "/t/oldroot/etc");
        // pivot_root(".", ".") from /newroot, then the old root unmounted.
        let _ = t.pivot_root(b"/newroot", b"/newroot").unwrap();
        assert_eq!(host(&t, "/etc").unwrap(), "/t/etc", "the old root is on top");
        t.umount(b"/", true).unwrap();
        assert_eq!(host(&t, "/etc").unwrap(), "/r/etc");
        assert_eq!(host(&t, "/proc/1").unwrap(), "Proc:/1");
        let mut d = Encoder::default();
        t.encode(&mut d);
        assert_eq!(Table::decode(&mut Decoder(&d.0)).unwrap(), t);
    }
}
