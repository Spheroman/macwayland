//! `copy_file_range`, with Linux's checks and results. A whole file copied
//! into an empty one becomes an APFS clone, as it's a reflink on btrfs or
//! XFS: no data written (Proton copies its DLLs into a prefix each launch so).

use std::{
    ffi::CString,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    sync::{atomic::Ordering, Arc},
};

use super::{last_errno, ok, Process, MAX_IO};
use crate::{
    errno,
    fs::{FileKind, OpenFile},
    memory::{GuestMemory, GuestMemoryExt},
    shm::{self, ShmFile},
};

/// Linux's MAX_RW_COUNT: the most one call copies.
const MAX_RW_COUNT: u64 = 0x7fff_f000;

/// `copy_file_range(fd_in, off_in, fd_out, off_out, len, flags)`: from
/// `*off_in` (or `fd_in`'s position) to `*off_out` (or `fd_out`'s), which
/// advance by what was copied.
#[allow(clippy::too_many_arguments)]
pub(super) fn copy_file_range<M: GuestMemory + ?Sized>(p: &Process, mem: &M, fd_in: u64, off_in: u64, fd_out: u64, off_out: u64, len: u64, flags: u64) -> Result<i64, i64> {
    let (src, dst) = (p.fds.get(fd_in)?, p.fds.get(fd_out)?);
    let at_in: Option<i64> = if off_in != 0 { Some(mem.read_pod(off_in)?) } else { None };
    let at_out: Option<i64> = if off_out != 0 { Some(mem.read_pod(off_out)?) } else { None };
    // An `unsigned int`: the upper half may be anything.
    if flags as u32 != 0 {
        return Err(errno::EINVAL);
    }
    let (hin, hout) = (src.host.as_raw_fd(), dst.host.as_raw_fd());
    let (sin, sout) = (stat_of(&src)?, stat_of(&dst)?);
    let fmt = |st: &libc::stat| st.st_mode & libc::S_IFMT;
    if fmt(&sin) == libc::S_IFDIR || fmt(&sout) == libc::S_IFDIR {
        return Err(errno::EISDIR);
    }
    if fmt(&sin) != libc::S_IFREG || fmt(&sout) != libc::S_IFREG {
        return Err(errno::EINVAL);
    }
    let (fl_in, fl_out) = (unsafe { libc::fcntl(hin, libc::F_GETFL) }, unsafe { libc::fcntl(hout, libc::F_GETFL) });
    if fl_in & libc::O_ACCMODE == libc::O_WRONLY || fl_out & libc::O_ACCMODE == libc::O_RDONLY || fl_out & libc::O_APPEND != 0 {
        return Err(errno::EBADF);
    }
    // Memory files (memfds, /proc's) are on another filesystem: callers copy
    // with read and write, as Linux has them do since 5.19.
    let (shm_in, shm_out) = (ShmFile::of(hin), ShmFile::of(hout));
    if shm_in.is_some() || shm_out.is_some() {
        return Err(errno::EXDEV);
    }
    let pos_in = match at_in {
        Some(at) => at,
        None => ok(unsafe { libc::lseek(hin, 0, libc::SEEK_CUR) })?,
    };
    let pos_out = match at_out {
        Some(at) => at,
        None => ok(unsafe { libc::lseek(hout, 0, libc::SEEK_CUR) })?,
    };
    if pos_in < 0 || pos_out < 0 {
        return Err(errno::EINVAL);
    }
    let (pos_in, pos_out) = (pos_in as u64, pos_out as u64);
    if pos_in.checked_add(len).is_none() || pos_out.checked_add(len).is_none() {
        return Err(errno::EOVERFLOW);
    }
    // To the source's end, and no further than a file can be.
    let size_in = sin.st_size as u64;
    let mut len = if pos_in >= size_in { 0 } else { len.min(size_in - pos_in) };
    if pos_out >= i64::MAX as u64 {
        return Err(errno::EFBIG);
    }
    len = len.min(i64::MAX as u64 - pos_out).min(MAX_RW_COUNT);
    let same = sin.st_dev == sout.st_dev && sin.st_ino == sout.st_ino;
    if same && pos_out + len > pos_in && pos_out < pos_in + len {
        return Err(errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }

    let whole = pos_in == 0 && pos_out == 0 && len == size_in && sout.st_size == 0 && !same;
    let done = if whole && clone_into(hin, &dst, &sout, fl_out) {
        len
    } else {
        copy(hin, pos_in, hout, pos_out, len.min(MAX_IO))?
    };
    let advance = |fd: i32, at: Option<i64>, ptr: u64, pos: u64| -> Result<(), i64> {
        match at {
            Some(_) => mem.write_pod(ptr, &((pos + done) as i64)),
            None => ok(unsafe { libc::lseek(fd, (pos + done) as i64, libc::SEEK_SET) }).map(|_| ()),
        }
    };
    advance(hin, at_in, off_in, pos_in)?;
    advance(hout, at_out, off_out, pos_out)?;
    Ok(done as i64)
}

/// The open file's host stat, refusing those the dispatcher emulates.
fn stat_of(file: &OpenFile) -> Result<libc::stat, i64> {
    if file.dir.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|d| d.fixed) {
        return Err(errno::EISDIR);
    }
    if !matches!(file.kind, FileKind::Plain) {
        return Err(errno::EINVAL);
    }
    shm::fstat(file.host.as_raw_fd())
}

/// Copy `len` bytes with reads and writes: what was copied, short at the
/// source's end or a failed write after some.
fn copy(hin: i32, pos_in: u64, hout: i32, pos_out: u64, len: u64) -> Result<u64, i64> {
    let mut buf = vec![0u8; len.min(1 << 20) as usize];
    let mut done = 0u64;
    while done < len {
        let want = buf.len().min((len - done) as usize);
        let n = unsafe { libc::pread(hin, buf.as_mut_ptr().cast(), want, (pos_in + done) as i64) };
        if n <= 0 {
            if n < 0 && done == 0 {
                return Err(last_errno());
            }
            break;
        }
        let w = unsafe { libc::pwrite(hout, buf.as_ptr().cast(), n as usize, (pos_out + done) as i64) };
        if w < 0 {
            if done == 0 {
                return Err(last_errno());
            }
            break;
        }
        done += w as u64;
        if w < n {
            break;
        }
    }
    Ok(done)
}

/// Make `dst` (empty, described by `st`) a clone of the whole of `hin`:
/// clone the source next to it, swap the two names, and point `dst`'s host
/// fd at the clone, at its file position. False (and nothing changed) if it
/// can't: another filesystem, anything but this guest fd sharing `dst`'s
/// open file, which would still see the empty file, or a lock on the file
/// (`flock` or a record lock: it would stay with the empty one). Another
/// open file for it that holds no lock (opened again by its path) isn't
/// seen, and keeps the empty file: the copy is made into files just
/// created (Proton's DLLs), which nothing else has open.
fn clone_into(hin: i32, dst: &Arc<OpenFile>, st: &libc::stat, fl_out: i32) -> bool {
    const CLONE_NOFOLLOW: u32 = 1;
    const CLONE_NOOWNERCOPY: u32 = 2;
    // One guest fd's slot and our own reference: nothing else has it (no
    // dup, no fork's child, no other thread's call).
    if Arc::strong_count(dst) != 2 || st.st_nlink != 1 || st.st_uid != unsafe { libc::geteuid() } {
        return false;
    }
    let hout = dst.host.as_raw_fd();
    let Some(path) = super::path::host_fd_path(hout).and_then(|p| CString::new(p).ok()) else { return false };
    let same_file = |path: &CString| crate::fs::host_lstat(path).is_ok_and(|l| l.st_dev == st.st_dev && l.st_ino == st.st_ino);
    if !same_file(&path) {
        return false;
    }
    // Locked (by anyone, `dst` too) if it can't be locked now. Held until
    // the swap is made: no one locks it meanwhile.
    let probe = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_EXLOCK | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if probe < 0 {
        return false;
    }
    let probe = unsafe { std::os::fd::OwnedFd::from_raw_fd(probe) };
    if !shm::fstat(probe.as_raw_fd()).is_ok_and(|p| p.st_dev == st.st_dev && p.st_ino == st.st_ino) {
        return false;
    }
    let pos = unsafe { libc::lseek(hout, 0, libc::SEEK_CUR) };
    if pos < 0 {
        return false;
    }
    let dir = std::path::Path::new(std::ffi::OsStr::from_bytes(path.as_bytes())).parent().unwrap_or(std::path::Path::new("/"));
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = format!(".macwl-clone-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let Ok(tmp) = CString::new(dir.join(name).as_os_str().as_bytes()) else { return false };
    if unsafe { libc::fclonefileat(hin, libc::AT_FDCWD, tmp.as_ptr(), CLONE_NOFOLLOW | CLONE_NOOWNERCOPY) } != 0 {
        return false;
    }
    let clone = unsafe { libc::open(tmp.as_ptr(), (fl_out & (libc::O_ACCMODE | libc::O_NONBLOCK | libc::O_SYNC | libc::O_DSYNC)) | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    let give_up = |clone: i32| {
        if clone >= 0 {
            unsafe { libc::close(clone) };
        }
        unsafe { libc::unlink(tmp.as_ptr()) };
        false
    };
    // `dst`'s file position, which a copy at a given offset leaves as it was.
    if clone < 0 || unsafe { libc::lseek(clone, pos, libc::SEEK_SET) } != pos {
        return give_up(clone);
    }
    // The destination's mode and flags, its access time, and written now
    // (a clone has the source's).
    let times = [libc::timespec { tv_sec: st.st_atime, tv_nsec: st.st_atime_nsec }, libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW }];
    let flags_differ = !shm::fstat(clone).is_ok_and(|c| c.st_flags == st.st_flags);
    if (flags_differ && unsafe { libc::fchflags(clone, st.st_flags) } != 0) || unsafe { libc::fchmod(clone, st.st_mode & 0o7777) } != 0 || unsafe { libc::futimens(clone, times.as_ptr()) } != 0 {
        return give_up(clone);
    }
    if unsafe { libc::renamex_np(tmp.as_ptr(), path.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return give_up(clone);
    }
    // What was swapped out should be the destination as checked; if the
    // name went elsewhere meanwhile, put it back.
    if !same_file(&tmp) {
        unsafe { libc::renamex_np(tmp.as_ptr(), path.as_ptr(), libc::RENAME_SWAP) };
        return give_up(clone);
    }
    let fd_flags = unsafe { libc::fcntl(hout, libc::F_GETFD) };
    if unsafe { libc::dup2(clone, hout) } < 0 {
        unsafe { libc::renamex_np(tmp.as_ptr(), path.as_ptr(), libc::RENAME_SWAP) };
        return give_up(clone);
    }
    if fd_flags >= 0 {
        unsafe { libc::fcntl(hout, libc::F_SETFD, fd_flags) };
    }
    unsafe { libc::close(clone) };
    // The empty file, under the temporary name now.
    unsafe { libc::unlink(tmp.as_ptr()) };
    true
}
