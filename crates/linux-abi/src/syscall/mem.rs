//! `mmap`; the other memory calls go straight to the core.

use super::{last_errno, neg, Process};
use crate::{abi::mm, errno, memory::GuestMemory, shm::ShmFile};

/// A host POSIX shm object (not one of ours), mapped read-only for copying.
struct ForeignShm {
    ptr: *mut u8,
    /// Bytes of the object from the requested offset.
    avail: usize,
    map_len: usize,
    delta: usize,
}

impl ForeignShm {
    fn read(&self, at: u64, buf: &mut [u8]) -> usize {
        let n = buf.len().min(self.avail.saturating_sub(at as usize));
        unsafe { std::ptr::copy_nonoverlapping(self.ptr.add(self.delta + at as usize), buf.as_mut_ptr(), n) };
        n
    }
}

impl Drop for ForeignShm {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.cast(), self.map_len) };
    }
}

fn foreign_shm(host: i32, offset: u64, len: u64) -> Option<ForeignShm> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // POSIX shm objects have no file type.
    if unsafe { libc::fstat(host, &mut st) } < 0 || st.st_mode & libc::S_IFMT != 0 {
        return None;
    }
    let size = st.st_size as u64;
    let start = offset & !(16384 - 1);
    let end = size.min(offset.checked_add(len)?);
    if end <= offset {
        return None;
    }
    let map_len = (end - start) as usize;
    let p = unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ, libc::MAP_SHARED, host, start as libc::off_t) };
    if p == libc::MAP_FAILED {
        return None;
    }
    Some(ForeignShm { ptr: p.cast(), avail: (end - offset) as usize, map_len, delta: (offset - start) as usize })
}

/// `madvise`: dropping pages (DONTNEED, FREE: glibc does it to finished
/// threads' stacks) is done; the rest is advice, taken as given.
pub(super) fn madvise<M: GuestMemory + ?Sized>(p: &Process, mem: &M, addr: u64, len: u64, advice: u64) -> Result<i64, i64> {
    const DONTNEED: u64 = 4;
    const FREE: u64 = 8;
    if !addr.is_multiple_of(4096) {
        return Err(errno::EINVAL);
    }
    let len = len.next_multiple_of(4096);
    match advice {
        DONTNEED | FREE => neg(mem.discard(addr, len)),
        // NORMAL, RANDOM, SEQUENTIAL, WILLNEED, REMOVE..., MERGEABLE,
        // HUGEPAGE, NOHUGEPAGE, DONTDUMP, DODUMP, COLD, PAGEOUT...
        0..=3 | 9..=21 => Ok(0),
        // Guard pages (Linux 6.13): kernels without them say EINVAL, and
        // glibc falls back on mprotect.
        102 | 103 => Err(errno::EINVAL),
        _ => {
            p.unimplemented(format!("madvise advice {advice}"));
            Err(errno::EINVAL)
        }
    }
}

/// `mincore`: every mapped page is in memory (nothing here is paged out
/// to the guest's knowledge); a hole in the range is ENOMEM. What it's used
/// for is that: libglvnd and Mesa ask it whether the pointer given to
/// `eglGetDisplay` can be read, to tell a `wl_display` from other
/// platforms' displays, and take any error as no.
pub(super) fn mincore<M: GuestMemory + ?Sized>(mem: &M, addr: u64, len: u64, vec: u64) -> Result<i64, i64> {
    const PAGE: u64 = 4096;
    if !addr.is_multiple_of(PAGE) {
        return Err(errno::EINVAL);
    }
    let end = addr.checked_add(len.next_multiple_of(PAGE)).ok_or(errno::ENOMEM)?;
    // Covered from addr to end, region after region with no gap.
    let mut at = addr;
    for r in mem.regions() {
        if r.end <= at {
            continue;
        }
        if r.start > at || at >= end {
            break;
        }
        at = r.end;
    }
    if at < end {
        return Err(errno::ENOMEM);
    }
    let pages = ((end - addr) / PAGE) as usize;
    mem.write(vec, &vec![1u8; pages]).map_err(|_| errno::EFAULT)?;
    Ok(0)
}

/// The files mapped where, for `/proc/self/maps` (and for naming where a
/// fault was): start to (end, guest path, offset in the file).
#[derive(Debug, Default)]
pub struct FileMaps(std::collections::BTreeMap<u64, (u64, Vec<u8>, u64)>);

impl FileMaps {
    /// Nothing is mapped in `[start, end)` any more: trim what overlaps.
    pub(super) fn forget(&mut self, start: u64, end: u64) {
        let overlapping: Vec<u64> = self.0.range(..end).filter(|(_, (e, ..))| *e > start).map(|(&s, _)| s).collect();
        for s in overlapping {
            let (e, path, offset) = self.0.remove(&s).unwrap();
            if s < start {
                self.0.insert(s, (start, path.clone(), offset));
            }
            if e > end {
                self.0.insert(end, (e, path, offset + (end - s)));
            }
        }
    }

    pub(super) fn record(&mut self, start: u64, end: u64, path: Vec<u8>, offset: u64) {
        self.forget(start, end);
        self.0.insert(start, (end, path, offset));
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// For a forked child (whose memory is a copy).
    pub(super) fn encode(&self, e: &mut crate::wire::Encoder) {
        e.u64(self.0.len() as u64);
        for (&start, (end, path, offset)) in &self.0 {
            e.u64(start).u64(*end).bytes(path).u64(*offset);
        }
    }

    pub(super) fn decode(d: &mut crate::wire::Decoder) -> Result<Self, crate::wire::Truncated> {
        let mut maps = FileMaps::default();
        for _ in 0..d.count(32)? {
            let (start, end, path, offset) = (d.u64()?, d.u64()?, d.bytes()?, d.u64()?);
            maps.0.insert(start, (end, path, offset));
        }
        Ok(maps)
    }

    /// The file mapped at `addr`, and the offset in it.
    pub fn at(&self, addr: u64) -> Option<(&[u8], u64)> {
        let (&s, (e, path, offset)) = self.0.range(..=addr).next_back()?;
        (addr < *e).then(|| (path.as_slice(), offset + (addr - s)))
    }

    /// The nearest file mapping at or below `addr`: its path, and how far
    /// past its end `addr` is (0: inside it). A library's data after its
    /// last mapping (its bss) is placed so.
    pub fn below(&self, addr: u64) -> Option<(&[u8], u64)> {
        let (_, (e, path, _)) = self.0.range(..=addr).next_back()?;
        Some((path.as_slice(), addr.saturating_sub(*e)))
    }

    /// The mappings overlapping `[start, end)`, in order: (start, end, path,
    /// offset), clipped to it.
    pub(crate) fn within(&self, start: u64, end: u64) -> Vec<(u64, u64, &[u8], u64)> {
        self.0
            .range(..end)
            .filter(|(_, (e, ..))| *e > start)
            .map(|(&s, (e, path, offset))| {
                let from = s.max(start);
                (from, (*e).min(end), path.as_slice(), offset + (from - s))
            })
            .collect()
    }
}

/// Anonymous and shared mappings go straight to the core, and so do private
/// mappings of regular files where it can ([`GuestMemory::mmap_file`]): all
/// read-only ones, and writable ones of files open for writing. Other private
/// file mappings are emulated by reading the file into an anonymous mapping,
/// which misses later changes to the file.
pub(super) fn mmap<M: GuestMemory + ?Sized>(p: &Process, mem: &M, args: [u64; 6]) -> Result<i64, i64> {
    let [addr, len, prot, flags, fd, offset] = args;
    let kind = flags & mm::MAP_TYPE;
    if len == 0 || !offset.is_multiple_of(4096) || !matches!(kind, mm::MAP_SHARED | mm::MAP_PRIVATE | mm::MAP_SHARED_VALIDATE) {
        return Err(errno::EINVAL);
    }
    let shared = kind != mm::MAP_PRIVATE;
    if flags & mm::MAP_ANONYMOUS != 0 {
        let base = neg(if shared {
            mem.mmap_shared(addr, len, prot, flags, None, 0)
        } else {
            mem.mmap_anonymous(addr, len, prot, flags)
        })?;
        p.file_maps().forget(base as u64, base as u64 + len.next_multiple_of(4096));
        return Ok(base);
    }
    let mut host = p.fds.host(fd)?;
    let mut offset = offset;
    let path = p.fds.get(fd)?.path.clone();
    // The render node: a blob, at the offset `VIRTGPU_MAP` gave it.
    let _blob;
    if let crate::fs::FileKind::Drm(node) = &p.fds.get(fd)?.kind {
        if !shared {
            return Err(errno::EINVAL);
        }
        let (blob_fd, inner, keep) = crate::drm::mapping(node, offset)?;
        (host, offset, _blob) = (blob_fd, inner, keep);
    }
    // A memfd sealed against writing can't be mapped shared and writable.
    if shared && prot & mm::PROT_WRITE != 0 && ShmFile::of(host).is_some_and(|f| f.write_sealed()) {
        return Err(errno::EPERM);
    }
    let named = |base: i64| {
        if let Some(path) = path {
            p.file_maps().record(base as u64, base as u64 + len.next_multiple_of(4096), path, offset);
        }
        base
    };
    if shared {
        // A shared memory object open read-only is mapped through its
        // writable twin (see `OpenFile::writable_twin`), read-only.
        let file = p.fds.get(fd)?;
        if file.read_only && prot & mm::PROT_WRITE != 0 {
            return Err(errno::EACCES);
        }
        if let Some(twin) = &file.writable_twin {
            if prot & mm::PROT_WRITE != 0 {
                return Err(errno::EACCES);
            }
            return neg(mem.mmap_shared(addr, len, prot, flags, Some(std::os::fd::AsRawFd::as_raw_fd(twin)), offset)).map(named);
        }
        return neg(mem.mmap_shared(addr, len, prot, flags, Some(host), offset)).map(named);
    }
    // Shared memory files can't be read, only mapped (see crate::shm); nor
    // can other programs' POSIX shm objects (a host process's fd).
    let shm = ShmFile::of(host);
    let foreign = if shm.is_none() { foreign_shm(host, offset, len) } else { None };
    // A regular file mapped read-only (libraries, fonts) isn't read in at all
    // if the memory can map it as it is. Nor is one open for writing, which
    // may change under the mapping: Linux shows those changes in pages the
    // mapping hasn't written, and Wine's clients read wineserver's session
    // object (window classes, desktops) that way, through a view mapped
    // MAP_PRIVATE and PROT_WRITE, then made read-only. Writable mappings of
    // read-only files (a library's data) are still copied in, at once rather
    // than a page fault at a time.
    let rdwr = unsafe { libc::fcntl(host, libc::F_GETFL) } & libc::O_ACCMODE == libc::O_RDWR;
    // So is a shared memory file open read-write: wineserver's session
    // object is a memfd, its clients' views of it private and read-only.
    let live = regular_file(host) || (shm.is_some() && rdwr);
    if (prot & mm::PROT_WRITE == 0 || rdwr) && foreign.is_none() && live {
        let base = mem.mmap_file(addr, len, prot, flags, host, offset);
        if base >= 0 {
            return Ok(named(base));
        }
    }
    let base = neg(mem.mmap_anonymous(addr, len, prot | mm::PROT_WRITE, flags))? as u64;
    let mut buf = vec![0u8; len.min(1 << 20) as usize];
    let mut done = 0;
    while done < len {
        let want = buf.len().min((len - done) as usize);
        let n = match (&shm, &foreign) {
            (Some(f), _) => f.read_at(offset + done, &mut buf[..want]).map_or(-1, |n| n as isize),
            (None, Some(m)) => m.read(done, &mut buf[..want]) as isize,
            (None, None) => unsafe { libc::pread(host, buf.as_mut_ptr().cast(), want, (offset + done) as libc::off_t) },
        };
        if n < 0 {
            let e = last_errno();
            mem.munmap(base, len);
            return Err(e);
        }
        if n == 0 {
            break; // past EOF the mapping stays zero
        }
        mem.write(base + done, &buf[..n as usize])?;
        done += n as u64;
    }
    if prot & mm::PROT_WRITE == 0 {
        neg(mem.mprotect(base, len, prot))?;
    }
    Ok(named(base as i64))
}

fn regular_file(host: i32) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(host, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFREG }
}

/// `munmap`.
pub(super) fn munmap<M: GuestMemory + ?Sized>(p: &Process, mem: &M, addr: u64, len: u64) -> Result<i64, i64> {
    let r = neg(mem.munmap(addr, len))?;
    p.file_maps().forget(addr, addr.saturating_add(len.next_multiple_of(4096)));
    Ok(r)
}

/// `mremap(old, old_len, new_len, flags, new_addr)`; a moved file mapping
/// keeps its name (`/proc/self/maps`).
pub(super) fn mremap<M: GuestMemory + ?Sized>(p: &Process, mem: &M, [old, old_len, new_len, flags, new_addr]: [u64; 5]) -> Result<i64, i64> {
    let named = p.file_maps().at(old).map(|(path, offset)| (path.to_vec(), offset));
    let base = neg(mem.mremap(old, old_len, new_len, flags, new_addr))? as u64;
    let mut maps = p.file_maps();
    maps.forget(old, old.saturating_add(old_len.next_multiple_of(4096)));
    if let Some((path, offset)) = named {
        maps.forget(base, base + new_len.next_multiple_of(4096));
        maps.record(base, base + new_len.next_multiple_of(4096), path, offset);
    }
    Ok(base as i64)
}
