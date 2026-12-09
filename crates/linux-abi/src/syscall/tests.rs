//! Dispatcher tests against a flat fake guest memory and a temporary root.

use std::{
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::Path,
};

use super::*;
use crate::{
    abi::{self, at, fcntl},
    memory::Fault,
    nr,
};

mod mounts;

const BASE: u64 = 0x10000;
const FDCWD: u64 = at::FDCWD as u64;
const O_RDONLY: u64 = 0;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_DIRECTORY: u64 = 0o40000; // arm64 values differ from x86-64
const O_NOFOLLOW: u64 = 0o100000;
const O_CLOEXEC: u64 = 0o2000000;

/// Guest memory: one flat buffer at `BASE`.
struct FlatMem(std::cell::RefCell<Vec<u8>>);

impl GuestMemory for FlatMem {
    fn read(&self, addr: u64, buf: &mut [u8]) -> Result<(), Fault> {
        let m = self.0.borrow();
        let off = addr.checked_sub(BASE).filter(|o| o + buf.len() as u64 <= m.len() as u64).ok_or(Fault { addr })?;
        buf.copy_from_slice(&m[off as usize..off as usize + buf.len()]);
        Ok(())
    }
    fn write(&self, addr: u64, data: &[u8]) -> Result<(), Fault> {
        let mut m = self.0.borrow_mut();
        let off = addr.checked_sub(BASE).filter(|o| o + data.len() as u64 <= m.len() as u64).ok_or(Fault { addr })?;
        m[off as usize..off as usize + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn brk(&self, _: u64) -> u64 {
        0
    }
    fn mmap_anonymous(&self, _: u64, _: u64, _: u64, _: u64) -> i64 {
        -errno::ENOSYS
    }
    fn mmap_shared(&self, _: u64, _: u64, _: u64, _: u64, _: Option<i32>, _: u64) -> i64 {
        -errno::ENOSYS
    }
    fn munmap(&self, _: u64, _: u64) -> i64 {
        0
    }
    fn mprotect(&self, _: u64, _: u64, _: u64) -> i64 {
        0
    }
}

/// A process with a temporary root, plus a bump allocator in guest memory.
struct T {
    p: Process,
    th: Thread,
    m: FlatMem,
    top: u64,
    root: tempfile::TempDir,
}

impl T {
    fn new() -> T {
        let root = tempfile::tempdir().unwrap();
        let p = Process::new(root.path());
        let th = Thread::main(&p);
        T { p, th, m: FlatMem(std::cell::RefCell::new(vec![0; 1 << 20])), top: BASE, root }
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn buf(&mut self, len: u64) -> u64 {
        let a = self.top;
        self.top += len.next_multiple_of(16);
        a
    }

    fn put(&mut self, bytes: &[u8]) -> u64 {
        let a = self.buf(bytes.len() as u64);
        self.m.write(a, bytes).unwrap();
        a
    }

    fn s(&mut self, s: &str) -> u64 {
        self.put(&[s.as_bytes(), b"\0"].concat())
    }

    fn call(&mut self, nr: u64, args: &[u64]) -> i64 {
        let mut a = [0; 6];
        a[..args.len()].copy_from_slice(args);
        match dispatch(&self.p, &mut self.th, &self.m, nr, a) {
            Action::Return(v) => v,
            Action::Exit(c) | Action::ExitThread(c) => panic!("exited with {c}"),
            Action::SigReturn => panic!("rt_sigreturn wants the core"),
            a @ (Action::Fork(_) | Action::Exec(_) | Action::MacStandIn(_) | Action::Spawn(_)) => panic!("{} wants the core: {a:?}", nr::name(nr)),
        }
    }

    /// Like `call`, but the call must succeed.
    fn ok(&mut self, nr: u64, args: &[u64]) -> u64 {
        let r = self.call(nr, args);
        assert!(r >= 0, "{} failed: errno {}", nr::name(nr), -r);
        r as u64
    }

    fn get(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut b = vec![0; len];
        self.m.read(addr, &mut b).unwrap();
        b
    }

    fn u32_at(&self, addr: u64) -> u32 {
        u32::from_le_bytes(self.get(addr, 4).try_into().unwrap())
    }

    fn open(&mut self, path: &str, flags: u64) -> u64 {
        let p = self.s(path);
        self.ok(nr::OPENAT, &[FDCWD, p, flags, 0o644])
    }

    fn write_str(&mut self, fd: u64, s: &str) {
        let b = self.put(s.as_bytes());
        assert_eq!(self.ok(nr::WRITE, &[fd, b, s.len() as u64]), s.len() as u64);
    }

    fn read_n(&mut self, fd: u64, n: u64) -> Vec<u8> {
        let b = self.buf(n);
        let got = self.ok(nr::READ, &[fd, b, n]);
        self.get(b, got as usize)
    }

    fn readlink(&mut self, path: &str) -> Vec<u8> {
        let p = self.s(path);
        let b = self.buf(256);
        let n = self.ok(nr::READLINKAT, &[FDCWD, p, b, 256]);
        self.get(b, n as usize)
    }

    fn stat_mode(&mut self, path: &str, flags: u64) -> u32 {
        let p = self.s(path);
        let b = self.buf(128);
        self.ok(nr::NEWFSTATAT, &[FDCWD, p, b, flags]);
        self.u32_at(b + 16)
    }
}

#[test]
fn file_roundtrip() {
    let mut t = T::new();
    let fd = t.open("/f", O_CREAT | O_RDWR | O_CLOEXEC);
    t.write_str(fd, "hello world");
    assert_eq!(t.ok(nr::LSEEK, &[fd, 0, 0]), 0);
    assert_eq!(t.read_n(fd, 5), b"hello");
    let b = t.buf(4);
    assert_eq!(t.ok(nr::PREAD64, &[fd, b, 4, 6]), 4);
    assert_eq!(t.get(b, 4), b"worl");
    let st = t.buf(128);
    t.ok(nr::FSTAT, &[fd, st]);
    assert_eq!(u64::from_le_bytes(t.get(st + 48, 8).try_into().unwrap()), 11, "st_size");
    assert_eq!(t.ok(nr::FCNTL, &[fd, fcntl::GETFD]), 1, "O_CLOEXEC");
    t.ok(nr::CLOSE, &[fd]);
    assert_eq!(t.call(nr::CLOSE, &[fd]), -errno::EBADF);
    assert_eq!(std::fs::read(t.root().join("f")).unwrap(), b"hello world");
    let beyond = t.m.0.borrow().len() as u64 * 4;
    assert_eq!(t.call(nr::OPENAT, &[FDCWD, beyond, 0]), -errno::EFAULT);
}

#[test]
fn directories_and_getdents() {
    let mut t = T::new();
    let d = t.s("/d");
    t.ok(nr::MKDIRAT, &[FDCWD, d, 0o755]);
    for name in ["/d/a", "/d/b"] {
        let fd = t.open(name, O_CREAT | O_RDWR);
        t.ok(nr::CLOSE, &[fd]);
    }
    let target = t.s("/d/a");
    let link = t.s("/d/l");
    t.ok(nr::SYMLINKAT, &[target, FDCWD, link]);

    let dir = t.open("/d", O_RDONLY | O_DIRECTORY);
    let read_all = |t: &mut T| {
        let mut names = Vec::new();
        let buf = t.buf(48); // small: forces several calls
        loop {
            let n = t.ok(nr::GETDENTS64, &[dir, buf, 48]);
            if n == 0 {
                break;
            }
            let data = t.get(buf, n as usize);
            let mut off = 0;
            while off < data.len() {
                let reclen = u16::from_le_bytes([data[off + 16], data[off + 17]]) as usize;
                let kind = data[off + 18];
                let name = &data[off + 19..off + reclen];
                let name = &name[..name.iter().position(|&b| b == 0).unwrap()];
                names.push((String::from_utf8(name.to_vec()).unwrap(), kind));
                off += reclen;
            }
        }
        names.sort();
        names
    };
    let names = read_all(&mut t);
    let expect = [(".", 4), ("..", 4), ("a", 8), ("b", 8), ("l", 10)].map(|(n, k)| (n.to_string(), k));
    assert_eq!(names, expect);
    assert_eq!(t.ok(nr::LSEEK, &[dir, 0, 0]), 0, "rewind");
    assert_eq!(read_all(&mut t), expect);
    let tiny = t.buf(8);
    t.ok(nr::LSEEK, &[dir, 0, 0]);
    assert_eq!(t.call(nr::GETDENTS64, &[dir, tiny, 8]), -errno::EINVAL);

    let d = t.s("/d");
    assert_eq!(t.call(nr::UNLINKAT, &[FDCWD, d, at::REMOVEDIR]), -errno::ENOTEMPTY);
}

#[test]
fn symlinks_stay_inside_the_root() {
    let mut t = T::new();
    std::fs::create_dir(t.root().join("etc")).unwrap();
    std::fs::write(t.root().join("etc/hosts"), b"guest hosts").unwrap();
    let target = t.s("/etc/hosts");
    let link = t.s("/hosts");
    t.ok(nr::SYMLINKAT, &[target, FDCWD, link]);
    assert_eq!(t.readlink("/hosts"), b"/etc/hosts");
    // The host's /etc/hosts would say something else entirely.
    let fd = t.open("/hosts", O_RDONLY);
    assert_eq!(t.read_n(fd, 64), b"guest hosts");
    assert_eq!(t.stat_mode("/hosts", at::SYMLINK_NOFOLLOW) & 0o170000, 0o120000);
    assert_eq!(t.stat_mode("/hosts", 0) & 0o170000, 0o100000);
    // O_NOFOLLOW on a symlink fails with ELOOP, as on Linux.
    let p = t.s("/hosts");
    assert_eq!(t.call(nr::OPENAT, &[FDCWD, p, O_RDONLY | O_NOFOLLOW]), -errno::ELOOP);
}

#[test]
fn rename_unlink_access() {
    let mut t = T::new();
    std::fs::write(t.root().join("x"), b"x").unwrap();
    std::fs::write(t.root().join("y"), b"y").unwrap();
    let (x, y, z) = (t.s("/x"), t.s("/y"), t.s("/z"));
    assert_eq!(t.call(nr::RENAMEAT2, &[FDCWD, x, FDCWD, y, fcntl::RENAME_NOREPLACE]), -errno::EEXIST);
    t.ok(nr::RENAMEAT2, &[FDCWD, x, FDCWD, y, fcntl::RENAME_EXCHANGE]);
    assert_eq!(std::fs::read(t.root().join("x")).unwrap(), b"y");
    t.ok(nr::RENAMEAT, &[FDCWD, x, FDCWD, z]);
    assert_eq!(t.call(nr::FACCESSAT, &[FDCWD, x, 0]), -errno::ENOENT);
    assert_eq!(t.ok(nr::FACCESSAT, &[FDCWD, z, 4]), 0);
    t.ok(nr::UNLINKAT, &[FDCWD, z, 0]);
    assert!(!t.root().join("z").exists());
}

#[test]
fn working_directory() {
    let mut t = T::new();
    std::fs::create_dir_all(t.root().join("home/user")).unwrap();
    std::fs::write(t.root().join("home/user/notes"), b"n").unwrap();
    let home = t.s("/home/user");
    t.ok(nr::CHDIR, &[home]);
    let b = t.buf(64);
    assert_eq!(t.ok(nr::GETCWD, &[b, 64]), 11);
    assert_eq!(t.get(b, 11), b"/home/user\0");
    assert_eq!(t.call(nr::GETCWD, &[b, 5]), -errno::ERANGE);
    let fd = t.open("notes", O_RDONLY);
    assert_eq!(t.read_n(fd, 8), b"n");
    // *at() relative to a directory fd.
    let root = t.open("/", O_RDONLY | O_DIRECTORY);
    let rel = t.s("home/user/notes");
    let fd = t.ok(nr::OPENAT, &[root, rel, O_RDONLY]);
    assert_eq!(t.read_n(fd, 8), b"n");
    t.ok(nr::FCHDIR, &[root]);
    t.ok(nr::GETCWD, &[b, 64]);
    assert_eq!(t.get(b, 2), b"/\0");
    let notes = t.s("/home/user/notes");
    assert_eq!(t.call(nr::CHDIR, &[notes]), -errno::ENOTDIR);
}

#[test]
fn fd_juggling_pipes_and_poll() {
    let mut t = T::new();
    let fds = t.buf(8);
    t.ok(nr::PIPE2, &[fds, O_CLOEXEC]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    assert_eq!(t.ok(nr::FCNTL, &[r, fcntl::GETFD]), 1);

    let d = t.ok(nr::DUP, &[w]);
    assert_eq!(t.ok(nr::FCNTL, &[d, fcntl::GETFD]), 0, "dup clears cloexec");
    assert_eq!(t.ok(nr::DUP3, &[w, 10, O_CLOEXEC]), 10);
    assert_eq!(t.call(nr::DUP3, &[w, w, 0]), -errno::EINVAL);
    assert_eq!(t.ok(nr::FCNTL, &[w, fcntl::DUPFD, 20]), 20);

    t.ok(nr::FCNTL, &[r, fcntl::SETFL, 0o4000]);
    assert_ne!(t.ok(nr::FCNTL, &[r, fcntl::GETFL]) & 0o4000, 0, "O_NONBLOCK");
    let b = t.buf(4);
    assert_eq!(t.call(nr::READ, &[r, b, 4]), -errno::EAGAIN);

    // ppoll: nothing to read, then something.
    let zero = t.put(&[0; 16]);
    let pfd = t.put(&[&(r as i32).to_le_bytes()[..], &1i16.to_le_bytes(), &0i16.to_le_bytes(), &(99i32).to_le_bytes(), &1i16.to_le_bytes(), &0i16.to_le_bytes()].concat());
    assert_eq!(t.ok(nr::PPOLL, &[pfd, 1, zero]), 0);
    t.write_str(10, "ping");
    assert_eq!(t.ok(nr::PPOLL, &[pfd, 2, zero]), 2, "readable + POLLNVAL for fd 99");
    assert_eq!(t.get(pfd + 6, 2), 1i16.to_le_bytes());
    assert_eq!(t.get(pfd + 14, 2), (libc::POLLNVAL).to_le_bytes());
    // Asked for POLLPRI too, a readable pipe is only readable (as on Linux;
    // Darwin would say POLLPRI as well).
    let pri = t.put(&[&(r as i32).to_le_bytes()[..], &3i16.to_le_bytes(), &0i16.to_le_bytes()].concat());
    assert_eq!(t.ok(nr::PPOLL, &[pri, 1, zero]), 1);
    assert_eq!(t.get(pri + 6, 2), 1i16.to_le_bytes());
    assert_eq!(t.read_n(r, 16), b"ping");
}

#[test]
fn flock_and_scheduling_queries() {
    let mut t = T::new();
    let (a, b) = (t.open("/lock", O_CREAT | O_RDWR), t.open("/lock", O_RDWR));
    let (sh, ex, nb, un) = (1, 2, 4, 8);
    assert_eq!(t.ok(nr::FLOCK, &[a, ex]), 0);
    assert_eq!(t.call(nr::FLOCK, &[b, sh | nb]), -errno::EAGAIN, "held by the other open file");
    assert_eq!(t.ok(nr::FLOCK, &[a, un]), 0);
    assert_eq!(t.ok(nr::FLOCK, &[b, sh | nb]), 0);

    assert_eq!(t.ok(nr::GETPRIORITY, &[0, 0]), 20, "nice 0");
    assert_eq!(t.ok(nr::SCHED_GETSCHEDULER, &[0]), 0, "SCHED_OTHER");
    assert_eq!(t.ok(nr::SCHED_GET_PRIORITY_MAX, &[1]), 99);
    assert_eq!(t.ok(nr::SCHED_GET_PRIORITY_MIN, &[0]), 0);
}

#[test]
fn memfd_and_proc() {
    let mut t = T::new();
    for _ in 0..3 {
        t.open("/dev/null", O_RDWR); // stdio, as in a real process
    }
    t.p.set_exe(b"/bin/app".to_vec());
    let name = t.s("wl_shm");
    let fd = t.ok(nr::MEMFD_CREATE, &[name, fcntl::MFD_CLOEXEC]);
    t.ok(nr::FTRUNCATE, &[fd, 8192]);
    t.ok(nr::FTRUNCATE, &[fd, 16384]); // growing again works (unlike macOS shm)
    let st = t.buf(128);
    t.ok(nr::FSTAT, &[fd, st]);
    assert_eq!(u64::from_le_bytes(t.get(st + 48, 8).try_into().unwrap()), 16384);
    assert_eq!(t.readlink(&format!("/proc/self/fd/{fd}")), b"/memfd:wl_shm (deleted)");
    assert_eq!(t.readlink(&format!("/proc/{}/exe", t.p.pid)), b"/bin/app");
    assert_eq!(t.readlink("/proc/self/cwd"), b"/");
    let missing = t.s("/proc/self/fd/77");
    let b = t.buf(16);
    assert_eq!(t.call(nr::READLINKAT, &[FDCWD, missing, b, 16]), -errno::ENOENT);

    // /dev/stdout is /proc/self/fd/1.
    let fds = t.buf(8);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    t.ok(nr::DUP3, &[w, 1, 0]);
    let out = t.open("/dev/stdout", 1);
    t.write_str(out, "to stdout");
    assert_eq!(t.read_n(r, 32), b"to stdout");
}

#[test]
fn dev_null_and_shm() {
    let mut t = T::new();
    let null = t.open("/dev/null", O_RDWR);
    t.write_str(null, "gone");
    assert_eq!(t.read_n(null, 8), b"");
    // shm_open's /dev/shm holds shared memory objects, by name.
    let name = format!("/dev/shm/wayland-shm-{}", std::process::id());
    let fd = t.open(&name, O_CREAT | O_RDWR | 0o200 /* O_EXCL */);
    t.write_str(fd, "pool");
    let again = t.open(&name, O_RDONLY);
    assert_eq!(t.read_n(again, 16), b"pool", "the same object");
    assert_eq!(t.stat_mode(&name, 0) & 0o170000, 0o100000, "a regular file");
    let p = t.s(&name);
    t.ok(nr::UNLINKAT, &[FDCWD, p, 0]);
    assert_eq!(t.call(nr::OPENAT, &[FDCWD, p, O_RDONLY, 0]), -errno::ENOENT);
    assert_eq!(t.read_n(fd, 16), b"", "open fds keep it (at their position)");
}

#[test]
fn memfd_is_a_file_in_memory() {
    let mut t = T::new();
    let name = t.s("pool");
    let fd = t.ok(nr::MEMFD_CREATE, &[name, 1 /* MFD_CLOEXEC */]);
    let st = t.buf(128);
    t.ok(nr::FSTAT, &[fd, st]);
    assert_eq!(t.u32_at(st + 16) & 0o170000, 0o100000, "a regular file");
    assert_eq!(u64_at(&t, st + 48), 0, "empty");
    t.write_str(fd, "hello");
    // ftruncate / fallocate grow it, as Wayland clients grow pools.
    t.ok(nr::FTRUNCATE, &[fd, 4096]);
    t.ok(nr::FALLOCATE, &[fd, 0, 0, 8192]);
    t.ok(nr::FSTAT, &[fd, st]);
    assert_eq!(u64_at(&t, st + 48), 8192);
    // The position is the fd's, shared with its dup.
    let dup = t.ok(nr::DUP, &[fd]);
    assert_eq!(t.ok(nr::LSEEK, &[dup, 0, 1 /* SEEK_CUR */]), 5);
    assert_eq!(t.ok(nr::LSEEK, &[fd, 0, 0]), 0);
    assert_eq!(t.read_n(dup, 5), b"hello");
    assert_eq!(t.ok(nr::LSEEK, &[fd, 0, 2 /* SEEK_END */]), 8192);
    let b = t.buf(4);
    assert_eq!(t.ok(nr::PREAD64, &[fd, b, 4, 1]), 4);
    assert_eq!(t.get(b, 4), b"ello");
    // Made without MFD_ALLOW_SEALING: sealed against seals, as on Linux.
    const ADD_SEALS: u64 = 1033;
    const GET_SEALS: u64 = 1034;
    assert_eq!(t.ok(nr::FCNTL, &[fd, GET_SEALS]), 1 /* F_SEAL_SEAL */);
    assert_eq!(t.call(nr::FCNTL, &[fd, ADD_SEALS, 2]), -errno::EPERM);
    // It's a POSIX shm object on the host, which a compositor maps.
    use std::os::fd::AsRawFd;
    let host = t.p.fds.get(fd).unwrap().host.as_raw_fd();
    let p = unsafe { libc::mmap(std::ptr::null_mut(), 16384, libc::PROT_READ, libc::MAP_SHARED, host, 0) };
    assert_ne!(p, libc::MAP_FAILED);
    assert_eq!(unsafe { std::slice::from_raw_parts(p.cast::<u8>(), 5) }, b"hello");
}

// --- sockets ---

const AF_UNIX: u64 = 1;
const SOCK_STREAM: u64 = 1;

fn unix_addr(t: &mut T, path: &[u8]) -> (u64, u64) {
    let bytes = [&1u16.to_le_bytes()[..], path, &[0]].concat();
    let len = if path.first() == Some(&0) { bytes.len() - 1 } else { bytes.len() };
    (t.put(&bytes), len as u64)
}

/// A msghdr with one iovec and optional control data.
fn msghdr(t: &mut T, data: u64, len: u64, control: u64, controllen: u64) -> u64 {
    let iov = t.put(&[data.to_le_bytes(), len.to_le_bytes()].concat());
    let hdr = abi::net::MsgHdr { iov, iovlen: 1, control, controllen, ..Default::default() };
    t.put(unsafe { abi::as_bytes(&hdr) })
}

fn rights(fds: &[i32]) -> Vec<u8> {
    let len = 16 + 4 * fds.len() as u64;
    let mut c = [len.to_le_bytes().to_vec(), 1i32.to_le_bytes().to_vec(), 1i32.to_le_bytes().to_vec()].concat();
    c.extend(fds.iter().flat_map(|f| f.to_le_bytes()));
    c.resize(len.next_multiple_of(8) as usize, 0);
    c
}

#[test]
fn socketpair_passes_fds() {
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_STREAM | O_CLOEXEC, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);

    let name = t.s("pool");
    let memfd = t.ok(nr::MEMFD_CREATE, &[name, 0]);
    t.write_str(memfd, "pixels");

    let data = t.put(b"hi");
    let control = t.put(&rights(&[memfd as i32]));
    let msg = msghdr(&mut t, data, 2, control, 24);
    assert_eq!(t.ok(nr::SENDMSG, &[a, msg, 0x4000 /* MSG_NOSIGNAL */]), 2);

    let rdata = t.buf(16);
    let rcontrol = t.buf(64);
    let rmsg = msghdr(&mut t, rdata, 16, rcontrol, 64);
    assert_eq!(t.ok(nr::RECVMSG, &[b, rmsg, abi::net::MSG_CMSG_CLOEXEC]), 2);
    assert_eq!(t.get(rdata, 2), b"hi");
    let hdr: abi::net::MsgHdr = t.m.read_pod(rmsg).unwrap();
    assert_eq!(hdr.controllen, 24);
    assert_eq!(hdr.flags, 0);
    let c = t.get(rcontrol, 24);
    assert_eq!(u64::from_le_bytes(c[..8].try_into().unwrap()), 20, "cmsg_len");
    assert_eq!(&c[8..16], &[1, 0, 0, 0, 1, 0, 0, 0], "SOL_SOCKET, SCM_RIGHTS");
    let got = i32::from_le_bytes(c[16..20].try_into().unwrap()) as u64;
    assert_ne!(got, memfd, "a new guest fd");
    assert_eq!(t.ok(nr::FCNTL, &[got, fcntl::GETFD]), 1, "MSG_CMSG_CLOEXEC");
    let buf = t.buf(8);
    assert_eq!(t.ok(nr::PREAD64, &[got, buf, 6, 0]), 6);
    assert_eq!(t.get(buf, 6), b"pixels", "same file as the sender's memfd");

    // Too little control space: the fd is dropped and MSG_CTRUNC set.
    t.ok(nr::SENDMSG, &[a, msg, 0]);
    let small = msghdr(&mut t, rdata, 16, rcontrol, 16);
    t.ok(nr::RECVMSG, &[b, small, 0]);
    let hdr: abi::net::MsgHdr = t.m.read_pod(small).unwrap();
    assert_eq!(hdr.flags as u64 & abi::net::MSG_CTRUNC, abi::net::MSG_CTRUNC);
    assert_eq!(hdr.controllen, 0);
}

#[test]
fn many_messages_and_dns_options() {
    const SOCK_DGRAM: u64 = 2;
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_DGRAM, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);
    // Two mmsghdrs (64 bytes each: a msghdr, then the length) with one
    // iovec each.
    let mmsgs = |t: &mut T, bufs: [(u64, u64); 2]| {
        let mut v = Vec::new();
        for (buf, len) in bufs {
            let iov = t.put(&[buf.to_le_bytes(), len.to_le_bytes()].concat());
            let mut m = vec![0u8; 64];
            m[16..24].copy_from_slice(&iov.to_le_bytes());
            m[24..32].copy_from_slice(&1u64.to_le_bytes());
            v.extend(m);
        }
        t.put(&v)
    };
    let (one, two) = (t.put(b"first"), t.put(b"the second"));
    let out = mmsgs(&mut t, [(one, 5), (two, 10)]);
    assert_eq!(t.ok(nr::SENDMMSG, &[a, out, 2, 0]), 2);
    assert_eq!((t.u32_at(out + 56), t.u32_at(out + 64 + 56)), (5, 10));
    let (r1, r2) = (t.buf(64), t.buf(64));
    let inp = mmsgs(&mut t, [(r1, 64), (r2, 64)]);
    // MSG_WAITFORONE: takes what's there, then stops without waiting.
    assert_eq!(t.ok(nr::RECVMMSG, &[b, inp, 2, 0x10000, 0]), 2);
    assert_eq!((t.get(r1, 5), t.get(r2, 10)), (b"first".to_vec(), b"the second".to_vec()));
    assert_eq!(t.u32_at(inp + 64 + 56), 10);
    t.ok(nr::SENDMMSG, &[a, out, 1, 0]);
    assert_eq!(t.ok(nr::RECVMMSG, &[b, inp, 2, 0x10000, 0]), 1, "one there, the rest not waited for");

    // glibc's resolver asks for IP_RECVERR, and gives up on DNS without it.
    let udp = t.ok(nr::SOCKET, &[2 /* AF_INET */, SOCK_DGRAM, 0]);
    let on = t.put(&1u32.to_le_bytes());
    assert_eq!(t.ok(nr::SETSOCKOPT, &[udp, 0 /* IPPROTO_IP */, 11 /* IP_RECVERR */, on, 4]), 0);
}

/// SO_PASSCRED: a message comes with its sender's credentials
/// (SCM_CREDENTIALS), as Chromium's zygote needs to learn its children's
/// pids; without it, none.
#[test]
fn passcred_gives_the_senders_pid() {
    const SOCK_SEQPACKET: u64 = 5;
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_SEQPACKET, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);
    let on = t.put(&1i32.to_le_bytes());
    t.ok(nr::SETSOCKOPT, &[b, 1 /* SOL_SOCKET */, 16 /* SO_PASSCRED */, on, 4]);
    let (val, len) = (t.buf(4), t.put(&4u32.to_le_bytes()));
    t.ok(nr::GETSOCKOPT, &[b, 1, 16, val, len]);
    assert_eq!(t.u32_at(val), 1);
    let data = t.put(b"ping");
    let msg = msghdr(&mut t, data, 4, 0, 0);
    assert_eq!(t.ok(nr::SENDMSG, &[a, msg, 0]), 4);
    let rdata = t.buf(16);
    let rcontrol = t.buf(64);
    let rmsg = msghdr(&mut t, rdata, 16, rcontrol, 64);
    assert_eq!(t.ok(nr::RECVMSG, &[b, rmsg, 0]), 4);
    let hdr: abi::net::MsgHdr = t.m.read_pod(rmsg).unwrap();
    assert_eq!(hdr.controllen, 32);
    assert_eq!(u64_at(&t, rcontrol), 28, "cmsg_len");
    assert_eq!((t.u32_at(rcontrol + 8), t.u32_at(rcontrol + 12)), (1, 2), "SOL_SOCKET, SCM_CREDENTIALS");
    assert_eq!(t.u32_at(rcontrol + 16) as i64, t.p.pid);
    assert_eq!(t.u32_at(rcontrol + 20), unsafe { libc::geteuid() });
    // The other way, nobody asked: no control data.
    let rmsg = msghdr(&mut t, rdata, 16, rcontrol, 64);
    t.write_str(b, "pong");
    assert_eq!(t.ok(nr::RECVMSG, &[a, rmsg, 0]), 4);
    let hdr: abi::net::MsgHdr = t.m.read_pod(rmsg).unwrap();
    assert_eq!(hdr.controllen, 0);
}

/// A control message whose length runs past the buffer (one near 2^64
/// wraps an `off + len` check) is EINVAL, as on Linux, whatever its type.
#[test]
fn control_message_lengths_past_the_end() {
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_STREAM, 0, sv]);
    let a = t.u32_at(sv) as u64;
    let data = t.put(b"x");
    // After a first message (credentials, 32 bytes with padding), a second
    // header in the last 16 bytes, whose length wraps back into the buffer.
    for (len, kind) in [(0u64.wrapping_sub(16), 2 /* SCM_CREDENTIALS */), (0u64.wrapping_sub(16), 1 /* SCM_RIGHTS */), (u64::MAX, 2), (17, 2), (17, 1)] {
        let mut c = [28u64.to_le_bytes(), [1, 0, 0, 0, 2, 0, 0, 0]].concat();
        c.resize(32, 0);
        c.extend([len.to_le_bytes(), [1, 0, 0, 0, kind, 0, 0, 0]].concat());
        let control = t.put(&c);
        let msg = msghdr(&mut t, data, 1, control, 48);
        assert_eq!(t.call(nr::SENDMSG, &[a, msg, 0]), -errno::EINVAL, "cmsg_len {len:#x}, type {kind}");
    }
}

/// Credentials go with each message however it's sent or received (write
/// and read too), so they stay in step: a message sent around the queue
/// (by a host program, here) comes with nobody's.
#[test]
fn passcred_with_reads_and_writes() {
    const SOCK_DGRAM: u64 = 2;
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_DGRAM, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);
    let on = t.put(&1i32.to_le_bytes());
    t.ok(nr::SETSOCKOPT, &[b, 1 /* SOL_SOCKET */, 16 /* SO_PASSCRED */, on, 4]);
    let (rdata, rcontrol) = (t.buf(16), t.buf(64));
    let recv_uid = |t: &mut T, flags: u64| {
        let rmsg = msghdr(t, rdata, 16, rcontrol, 64);
        t.ok(nr::RECVMSG, &[b, rmsg, flags]);
        let hdr: abi::net::MsgHdr = t.m.read_pod(rmsg).unwrap();
        assert_eq!(hdr.controllen, 32);
        t.u32_at(rcontrol + 20)
    };
    let me = unsafe { libc::geteuid() };
    // Sent with write: the sender's.
    t.write_str(a, "one");
    assert_eq!(recv_uid(&mut t, 0x2 /* MSG_PEEK */), me, "a peek sees them too");
    assert_eq!(recv_uid(&mut t, 0), me);
    // Taken with read: theirs go with it, and the next message's are its
    // own.
    t.write_str(a, "two");
    assert_eq!(t.read_n(b, 16), b"two");
    let host = t.p.fds.host(a).unwrap();
    assert_eq!(unsafe { libc::send(host, b"three".as_ptr().cast(), 5, 0) }, 5);
    assert_eq!(recv_uid(&mut t, 0), 65534, "nobody's");
}

#[test]
fn seqpacket_pairs() {
    const SOCK_SEQPACKET: u64 = 5;
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_SEQPACKET, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);
    // It says what it is.
    let (val, len) = (t.buf(4), t.put(&4u32.to_le_bytes()));
    t.ok(nr::GETSOCKOPT, &[a, 1 /* SOL_SOCKET */, 3 /* SO_TYPE */, val, len]);
    assert_eq!(t.u32_at(val), 5);
    // Messages keep their boundaries.
    for m in ["one", "second"] {
        t.write_str(a, m);
    }
    assert_eq!(t.read_n(b, 64), b"one");
    assert_eq!(t.read_n(b, 64), b"second");
    // Big ones too (macOS's default would stop at 2 KiB).
    let big = vec![7u8; 100_000];
    let bp = t.put(&big);
    assert_eq!(t.ok(nr::WRITE, &[a, bp, big.len() as u64]), big.len() as u64);
    let rbuf = t.buf(120_000);
    assert_eq!(t.ok(nr::READ, &[b, rbuf, 120_000]), big.len() as u64);
    assert_eq!(t.get(rbuf, big.len()), big);
    // A full queue: EAGAIN without blocking (MSG_DONTWAIT), room again once
    // the reader takes one.
    let kb = t.put(&[1u8; 1000]);
    let mut sent = 0;
    while t.call(nr::SENDTO, &[a, kb, 1000, 0x40 /* MSG_DONTWAIT */, 0, 0]) == 1000 {
        sent += 1;
        assert!(sent < 100_000, "never full");
    }
    assert!(sent > 100, "room for {sent} only");
    assert_eq!(t.call(nr::SENDTO, &[a, kb, 1000, 0x40, 0, 0]), -errno::EAGAIN);
    assert_eq!(t.ok(nr::READ, &[b, rbuf, 2000]), 1000);
    assert_eq!(t.ok(nr::SENDTO, &[a, kb, 1000, 0x40, 0, 0]), 1000);
    for _ in 0..sent {
        t.ok(nr::READ, &[b, rbuf, 2000]);
    }
    // With an fd, as Firefox's broker sends one to answer on.
    let name = t.s("x");
    let memfd = t.ok(nr::MEMFD_CREATE, &[name, 0]);
    let data = t.put(b"req");
    let control = t.put(&rights(&[memfd as i32]));
    let msg = msghdr(&mut t, data, 3, control, 24);
    assert_eq!(t.ok(nr::SENDMSG, &[a, msg, 0]), 3);
    let (rdata, rcontrol) = (t.buf(16), t.buf(64));
    let rmsg = msghdr(&mut t, rdata, 16, rcontrol, 64);
    assert_eq!(t.ok(nr::RECVMSG, &[b, rmsg, 0]), 3);
    let hdr: abi::net::MsgHdr = t.m.read_pod(rmsg).unwrap();
    assert_eq!(hdr.controllen, 24, "the fd came along");
    // The peer closes: what was sent still comes, then the end.
    t.write_str(b, "last");
    t.ok(nr::CLOSE, &[b]);
    assert_eq!(t.read_n(a, 64), b"last");
    let buf = t.buf(8);
    assert_eq!(t.ok(nr::READ, &[a, buf, 8]), 0, "end of file");
    // And sending to it is EPIPE (MSG_NOSIGNAL: no SIGPIPE here).
    let d = t.put(b"x");
    assert_eq!(t.call(nr::SENDTO, &[a, d, 1, 0x4000, 0, 0]), -errno::EPIPE);
}

#[test]
fn unix_listener_with_guest_paths() {
    let mut t = T::new();
    let srv = t.ok(nr::SOCKET, &[AF_UNIX, SOCK_STREAM, 0]);
    let (addr, len) = unix_addr(&mut t, b"/wayland-0");
    t.ok(nr::BIND, &[srv, addr, len]);
    assert!(t.root().join("wayland-0").exists(), "socket file lands inside the root");
    t.ok(nr::LISTEN, &[srv, 4]);

    let cli = t.ok(nr::SOCKET, &[AF_UNIX, SOCK_STREAM | abi::net::SOCK_NONBLOCK, 0]);
    t.ok(nr::CONNECT, &[cli, addr, len]);
    let peer = t.buf(128);
    let peer_len = t.put(&128u32.to_le_bytes());
    let conn = t.ok(nr::ACCEPT4, &[srv, peer, peer_len, 0]);
    assert_eq!(t.u32_at(peer_len), 2, "client is unnamed");
    assert_eq!(t.ok(nr::FCNTL, &[conn, fcntl::GETFL]) & 0o4000, 0, "accept4 without SOCK_NONBLOCK");

    let name = t.buf(128);
    let name_len = t.put(&128u32.to_le_bytes());
    t.ok(nr::GETSOCKNAME, &[srv, name, name_len]);
    assert_eq!(t.u32_at(name_len), 2 + 10 + 1);
    assert_eq!(t.get(name, 13), [&1u16.to_le_bytes()[..], b"/wayland-0\0"].concat(), "guest path, not host");
    // A short buffer gets truncated, with the full length reported.
    let short_len = t.put(&4u32.to_le_bytes());
    t.ok(nr::GETPEERNAME, &[cli, name, short_len]);
    assert_eq!(t.u32_at(short_len), 13);

    t.write_str(cli, "hello");
    assert_eq!(t.read_n(conn, 16), b"hello");

    let opt = t.buf(4);
    let opt_len = t.put(&4u32.to_le_bytes());
    t.ok(nr::GETSOCKOPT, &[conn, 1, abi::net::SO_TYPE, opt, opt_len]);
    assert_eq!(t.u32_at(opt), 1, "SOCK_STREAM");
    let cred = t.buf(12);
    let cred_len = t.put(&12u32.to_le_bytes());
    t.ok(nr::GETSOCKOPT, &[conn, 1, abi::net::SO_PEERCRED, cred, cred_len]);
    let c: abi::net::Ucred = t.m.read_pod(cred).unwrap();
    assert_eq!((c.pid as i64, c.uid), (t.p.pid, unsafe { libc::getuid() }));
}

#[test]
fn abstract_sockets() {
    let mut t = T::new();
    let srv = t.ok(nr::SOCKET, &[AF_UNIX, SOCK_STREAM, 0]);
    let unique = format!("\0macwl-test-{}", std::process::id());
    let (addr, len) = unix_addr(&mut t, unique.as_bytes());
    t.ok(nr::BIND, &[srv, addr, len]);
    t.ok(nr::LISTEN, &[srv, 1]);
    let cli = t.ok(nr::SOCKET, &[AF_UNIX, SOCK_STREAM, 0]);
    t.ok(nr::CONNECT, &[cli, addr, len]);
    let name = t.buf(128);
    let name_len = t.put(&128u32.to_le_bytes());
    t.ok(nr::GETSOCKNAME, &[srv, name, name_len]);
    assert_eq!(t.u32_at(name_len) as u64, len, "no trailing NUL for abstract names");
    assert_eq!(t.get(name, len as usize), t.get(addr, len as usize));
    // While it listens the name is taken; once it's closed (its file
    // stays behind) another socket can have it, as on Linux.
    let again = t.ok(nr::SOCKET, &[AF_UNIX, SOCK_STREAM, 0]);
    assert_eq!(t.call(nr::BIND, &[again, addr, len]), -errno::EADDRINUSE);
    t.ok(nr::CLOSE, &[cli]);
    t.ok(nr::CLOSE, &[srv]);
    t.ok(nr::BIND, &[again, addr, len]);
    t.ok(nr::LISTEN, &[again, 1]);
    // Clean up the host file standing in for the abstract name.
    let dir = t.p.fs.private_dir("abstract").unwrap();
    let hex: String = unique.as_bytes()[1..].iter().map(|b| format!("{b:02x}")).collect();
    std::fs::remove_file(dir.join(&hex)).unwrap();
    std::fs::remove_file(dir.join(hex + ".lock")).unwrap();
}

/// The Wayland path end to end, minus the protocol: a host "compositor"
/// listens on a host socket, the guest connects by guest path and sends a
/// memfd; the host maps the fd it receives and sees the guest's pixels.
#[test]
fn host_compositor_receives_guest_buffer() {
    let mut t = T::new();
    let listener = std::os::unix::net::UnixListener::bind(t.root().join("wayland-1")).unwrap();

    let sock = t.ok(nr::SOCKET, &[AF_UNIX, SOCK_STREAM | O_CLOEXEC, 0]);
    let (addr, len) = unix_addr(&mut t, b"/wayland-1");
    t.ok(nr::CONNECT, &[sock, addr, len]);
    let (server, _) = listener.accept().unwrap();

    let name = t.s("wl_shm");
    let memfd = t.ok(nr::MEMFD_CREATE, &[name, fcntl::MFD_CLOEXEC]);
    t.ok(nr::FTRUNCATE, &[memfd, 4096]);
    t.write_str(memfd, "ARGB pixels");
    let data = t.put(b"create_pool");
    let control = t.put(&rights(&[memfd as i32]));
    let msg = msghdr(&mut t, data, 11, control, 24);
    t.ok(nr::SENDMSG, &[sock, msg, 0]);

    // The host side, with plain Darwin calls.
    let mut buf = [0u8; 32];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let mut cbuf = [0u64; 8];
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cbuf.as_mut_ptr().cast();
    hdr.msg_controllen = 64;
    let n = unsafe { libc::recvmsg(server.as_raw_fd(), &mut hdr, 0) };
    assert_eq!(&buf[..n as usize], b"create_pool");
    let c = unsafe { libc::CMSG_FIRSTHDR(&hdr) };
    assert!(!c.is_null());
    let host_fd = unsafe { *libc::CMSG_DATA(c).cast::<i32>() };
    let map = unsafe { libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ, libc::MAP_SHARED, host_fd, 0) };
    assert_ne!(map, libc::MAP_FAILED);
    assert_eq!(unsafe { std::slice::from_raw_parts(map.cast::<u8>(), 11) }, b"ARGB pixels");
    unsafe {
        libc::munmap(map, 4096);
        libc::close(host_fd);
    }
    let _ = std::fs::metadata(t.root().join("wayland-1")).map(|m| m.file_type()).unwrap();
    assert!(t.root().join("wayland-1").as_os_str().as_bytes().len() < 104);
}

#[test]
fn writing_to_a_closed_peer_is_epipe() {
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_STREAM, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);
    t.ok(nr::CLOSE, &[b]);
    let data = t.put(b"x");
    assert_eq!(t.call(nr::WRITE, &[a, data, 1]), -errno::EPIPE);
}

#[test]
fn signals_and_single_threaded_futex() {
    let mut t = T::new();
    // rt_sigaction records and reports dispositions.
    let ign = t.put(&[1u64.to_le_bytes(), 0u64.to_le_bytes(), 0u64.to_le_bytes(), 0u64.to_le_bytes()].concat());
    let old = t.buf(32);
    t.ok(nr::RT_SIGACTION, &[13, ign, 0, 8]); // SIGPIPE -> SIG_IGN, as Rust's std does
    t.ok(nr::RT_SIGACTION, &[13, 0, old, 8]);
    assert_eq!(t.get(old, 8), 1u64.to_le_bytes());
    assert_eq!(t.call(nr::RT_SIGACTION, &[9, ign, 0, 8]), -errno::EINVAL, "SIGKILL can't be caught");
    // Raising an ignored signal does nothing; SIGABRT's default kills.
    assert_eq!(t.call(nr::TKILL, &[t.p.pid as u64, 13]), 0);
    assert_eq!(t.p.next_delivery(&mut t.th), None);
    assert_eq!(t.call(nr::TKILL, &[t.p.pid as u64, 6]), 0);
    assert_eq!(t.p.next_delivery(&mut t.th), Some(Delivery::Kill(6)));
    // Blocking masks out SIGKILL.
    let set = t.put(&u64::MAX.to_le_bytes());
    let got = t.buf(8);
    t.ok(nr::RT_SIGPROCMASK, &[2, set, 0, 8]);
    t.ok(nr::RT_SIGPROCMASK, &[0, 0, got, 8]);
    assert_eq!(u64::from_le_bytes(t.get(got, 8).try_into().unwrap()) & (1 << 8), 0);
    let none = t.put(&0u64.to_le_bytes());
    t.ok(nr::RT_SIGPROCMASK, &[2, none, 0, 8]);

    let word = t.put(&7u32.to_le_bytes());
    assert_eq!(t.ok(nr::FUTEX, &[word, 0x81, i32::MAX as u64]), 0, "wake: no waiters");
    assert_eq!(t.call(nr::FUTEX, &[word, 0x80, 8, 0]), -errno::EAGAIN, "value changed");
    let ms = t.put(&[0i64.to_le_bytes(), 1_000_000i64.to_le_bytes()].concat());
    assert_eq!(t.call(nr::FUTEX, &[word, 0x80, 7, ms]), -errno::ETIMEDOUT);
}

#[test]
fn handlers_masks_and_pending() {
    use super::signal::HandlerCall;
    let mut t = T::new();
    const SA_RESTART: u64 = 0x1000_0000;
    const SA_RESETHAND: u64 = 0x8000_0000;
    const SA_RESTORER: u64 = 0x0400_0000;
    // SIGUSR1 (10): handler 0x1234, also blocking SIGUSR2 (12) while it runs.
    let act = t.put(&[0x1234u64.to_le_bytes(), (SA_RESTART | SA_RESTORER).to_le_bytes(), 0x5678u64.to_le_bytes(), (1u64 << 11).to_le_bytes()].concat());
    t.ok(nr::RT_SIGACTION, &[10, act, 0, 8]);
    // Blocked: pending until unblocked.
    let usr1 = t.put(&(1u64 << 9).to_le_bytes());
    t.ok(nr::RT_SIGPROCMASK, &[0, usr1, 0, 8]);
    t.ok(nr::KILL, &[t.p.pid as u64, 10]);
    assert_eq!(t.p.next_delivery(&mut t.th), None);
    let pending = t.buf(8);
    t.ok(nr::RT_SIGPENDING, &[pending, 8]);
    assert_eq!(u64_at(&t, pending), 1 << 9);
    t.ok(nr::RT_SIGPROCMASK, &[1, usr1, 0, 8]);
    let Some(Delivery::Handler(HandlerCall { info, handler, restorer, saved_mask, restart, .. })) = t.p.next_delivery(&mut t.th) else {
        panic!("expected the handler");
    };
    assert_eq!((info.signo, info.code, info.pid as i64), (10, 0, t.p.pid));
    assert_eq!((handler, restorer, saved_mask, restart), (0x1234, Some(0x5678), 0, true));
    // While it runs: SIGUSR1 itself and SIGUSR2 are blocked.
    let cur = t.buf(8);
    t.ok(nr::RT_SIGPROCMASK, &[0, 0, cur, 8]);
    assert_eq!(u64_at(&t, cur), (1 << 9) | (1 << 11));
    t.th.sigreturn(saved_mask);
    t.ok(nr::RT_SIGPROCMASK, &[0, 0, cur, 8]);
    assert_eq!(u64_at(&t, cur), 0);

    // SA_RESETHAND: one shot, then the default (which kills).
    let once = t.put(&[0x1234u64.to_le_bytes(), SA_RESETHAND.to_le_bytes(), [0; 8], [0; 8]].concat());
    t.ok(nr::RT_SIGACTION, &[15, once, 0, 8]);
    t.ok(nr::TKILL, &[t.p.pid as u64, 15]);
    assert!(matches!(t.p.next_delivery(&mut t.th), Some(Delivery::Handler(_))));
    t.th.sigreturn(0);
    t.ok(nr::TKILL, &[t.p.pid as u64, 15]);
    assert_eq!(t.p.next_delivery(&mut t.th), Some(Delivery::Kill(15)));

    // A fault with no handler kills; with one blocked, too (Linux forces it).
    assert_eq!(t.p.fault(&mut t.th, SigInfo::fault(11, 1, 0x10)), Delivery::Kill(11));
    let segv = t.put(&[0x9999u64.to_le_bytes(), [0; 8], [0; 8], [0; 8]].concat());
    t.ok(nr::RT_SIGACTION, &[11, segv, 0, 8]);
    assert!(matches!(t.p.fault(&mut t.th, SigInfo::fault(11, 1, 0x10)), Delivery::Handler(c) if c.info.addr == 0x10));
    assert_eq!(t.p.fault(&mut t.th, SigInfo::fault(11, 1, 0x10)), Delivery::Kill(11), "SIGSEGV is blocked inside its handler");

    // EPIPE raises SIGPIPE, whose default kills.
    t.th.sigreturn(0);
    let mut fds = [0i32; 2];
    unsafe { libc::pipe(fds.as_mut_ptr()) };
    unsafe { libc::close(fds[0]) };
    let w = t.p.fds.insert(FdEntry::new(unsafe { std::os::fd::FromRawFd::from_raw_fd(fds[1]) })) as u64;
    let b = t.put(b"x");
    assert_eq!(t.call(nr::WRITE, &[w, b, 1]), -errno::EPIPE);
    assert_eq!(t.p.next_delivery(&mut t.th), Some(Delivery::Kill(13)));
}

/// Guest memory several host threads can share.
struct SyncMem(std::sync::Mutex<Vec<u8>>);

impl GuestMemory for SyncMem {
    fn read(&self, addr: u64, buf: &mut [u8]) -> Result<(), Fault> {
        let m = self.0.lock().unwrap();
        let off = (addr - BASE) as usize;
        buf.copy_from_slice(m.get(off..off + buf.len()).ok_or(Fault { addr })?);
        Ok(())
    }
    fn write(&self, addr: u64, data: &[u8]) -> Result<(), Fault> {
        let mut m = self.0.lock().unwrap();
        let off = (addr - BASE) as usize;
        m.get_mut(off..off + data.len()).ok_or(Fault { addr })?.copy_from_slice(data);
        Ok(())
    }
    fn brk(&self, _: u64) -> u64 {
        0
    }
    fn mmap_anonymous(&self, _: u64, _: u64, _: u64, _: u64) -> i64 {
        -errno::ENOSYS
    }
    fn mmap_shared(&self, _: u64, _: u64, _: u64, _: u64, _: Option<i32>, _: u64) -> i64 {
        -errno::ENOSYS
    }
    fn munmap(&self, _: u64, _: u64) -> i64 {
        0
    }
    fn mprotect(&self, _: u64, _: u64, _: u64) -> i64 {
        0
    }
}

#[test]
fn futex_waits_and_wakes_across_threads() {
    use std::time::{Duration, Instant};
    let p = Process::new("/");
    let mem = SyncMem(std::sync::Mutex::new(vec![0; 4096]));
    let word = BASE;
    let call = |t: &mut Thread, nr: u64, a: &[u64]| -> i64 {
        let mut args = [0; 6];
        args[..a.len()].copy_from_slice(a);
        match dispatch(&p, t, &mem, nr, args) {
            Action::Return(v) => v,
            other => panic!("{other:?}"),
        }
    };
    const WAIT_PRIVATE: u64 = 128;
    const WAKE_PRIVATE: u64 = 129;
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            let mut t = Thread::main(&p).spawn(2);
            let start = Instant::now();
            let r = call(&mut t, nr::FUTEX, &[word, WAIT_PRIVATE, 0, 0]);
            (r, start.elapsed())
        });
        // Wake it once it's asleep (a wake with nobody waiting does nothing).
        let mut t = Thread::main(&p);
        std::thread::sleep(Duration::from_millis(50));
        mem.write(word, &1u32.to_le_bytes()).unwrap();
        assert_eq!(call(&mut t, nr::FUTEX, &[word, WAKE_PRIVATE, 1]), 1);
        let (r, waited) = waiter.join().unwrap();
        assert_eq!(r, 0);
        assert!(waited >= Duration::from_millis(40));
    });
    // The value already changed: EAGAIN at once.
    let mut t = Thread::main(&p);
    assert_eq!(call(&mut t, nr::FUTEX, &[word, WAIT_PRIVATE, 0, 0]), -errno::EAGAIN);

    // CMP_REQUEUE: wake one of two waiters, move the other to a second word.
    let (w1, w2) = (BASE, BASE + 8);
    mem.write(w1, &0u32.to_le_bytes()).unwrap();
    std::thread::scope(|s| {
        let waiters: Vec<_> = (0..2)
            .map(|i| {
                let (p, mem) = (&p, &mem);
                s.spawn(move || {
                    let mut t = Thread::main(p).spawn(10 + i);
                    let mut args = [0; 6];
                    args[..4].copy_from_slice(&[w1, WAIT_PRIVATE, 0, 0]);
                    dispatch(p, &mut t, mem, nr::FUTEX, args)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        const CMP_REQUEUE_PRIVATE: u64 = 4 | 128;
        assert_eq!(call(&mut t, nr::FUTEX, &[w1, CMP_REQUEUE_PRIVATE, 1, 1, w2, 0]), 2);
        assert_eq!(call(&mut t, nr::FUTEX, &[w2, WAKE_PRIVATE, 1]), 1, "the requeued one waits on w2");
        for w in waiters {
            assert_eq!(w.join().unwrap(), Action::Return(0));
        }
    });
}

/// PI locks (LOCK_PI handing over at UNLOCK_PI, TRYLOCK_PI, EDEADLK,
/// EPERM), a robust futex whose owner thread ends with a waiter on it,
/// WAKE_OP's arithmetic, and futex_waitv woken by its second futex.
#[test]
fn pi_robust_wake_op_and_waitv() {
    use std::time::Duration;
    let p = Process::new("/");
    let mem = SyncMem(std::sync::Mutex::new(vec![0; 4096]));
    let call = |t: &mut Thread, nr: u64, a: &[u64]| -> i64 {
        let mut args = [0; 6];
        args[..a.len()].copy_from_slice(a);
        match dispatch(&p, t, &mem, nr, args) {
            Action::Return(v) => v,
            other => panic!("{other:?}"),
        }
    };
    let u32_at = |a: u64| {
        let mut b = [0; 4];
        mem.read(a, &mut b).unwrap();
        u32::from_le_bytes(b)
    };
    const WAITERS: u32 = 0x8000_0000;
    const OWNER_DIED: u32 = 0x4000_0000;
    const LOCK_PI: u64 = 6;
    const UNLOCK_PI: u64 = 7;
    const TRYLOCK_PI: u64 = 8;
    let word = BASE;
    let mut a = Thread::main(&p).spawn(2);
    assert_eq!(call(&mut a, nr::FUTEX, &[word, LOCK_PI, 0, 0]), 0, "free: taken");
    assert_eq!(u32_at(word), 2);
    assert_eq!(call(&mut a, nr::FUTEX, &[word, LOCK_PI, 0, 0]), -errno::EDEADLK);
    std::thread::scope(|s| {
        let b = s.spawn(|| {
            let mut b = Thread::main(&p).spawn(3);
            assert_eq!(call(&mut b, nr::FUTEX, &[word, TRYLOCK_PI, 0, 0]), -errno::EAGAIN);
            assert_eq!(call(&mut b, nr::FUTEX, &[word, UNLOCK_PI, 0, 0]), -errno::EPERM, "not its own");
            call(&mut b, nr::FUTEX, &[word, LOCK_PI, 0, 0])
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(u32_at(word), 2 | WAITERS, "a waiter marked");
        assert_eq!(call(&mut a, nr::FUTEX, &[word, UNLOCK_PI, 0, 0]), 0);
        assert_eq!(b.join().unwrap(), 0);
        assert_eq!(u32_at(word), 3 | WAITERS, "handed to the waiter");
    });
    let mut b = Thread::main(&p).spawn(3);
    assert_eq!(call(&mut b, nr::FUTEX, &[word, UNLOCK_PI, 0, 0]), 0);
    assert_eq!(u32_at(word), 0, "no one waits");

    // A robust list: its head at H, one entry at E, the futex word 16 past
    // each entry. Thread 4 holds it; a waiter waits; 4 ends.
    let (h, e) = (BASE + 64, BASE + 128);
    let robust = e + 16;
    mem.write(h, &[e.to_le_bytes(), 16u64.to_le_bytes(), 0u64.to_le_bytes()].concat()).unwrap();
    mem.write(e, &h.to_le_bytes()).unwrap();
    mem.write(robust, &(4 | WAITERS).to_le_bytes()).unwrap();
    let mut owner = Thread::main(&p).spawn(4);
    assert_eq!(call(&mut owner, nr::SET_ROBUST_LIST, &[h, 23]), -errno::EINVAL);
    assert_eq!(call(&mut owner, nr::SET_ROBUST_LIST, &[h, 24]), 0);
    let got = BASE + 256;
    assert_eq!(call(&mut owner, nr::GET_ROBUST_LIST, &[0, got, got + 8]), 0);
    assert_eq!(u32_at(got) as u64, h);
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            let mut w = Thread::main(&p).spawn(5);
            call(&mut w, nr::FUTEX, &[robust, 0, (4 | WAITERS) as u64, 0])
        });
        std::thread::sleep(Duration::from_millis(50));
        p.release_robust(4, &mem);
        assert_eq!(waiter.join().unwrap(), 0, "woken by the owner's end");
    });
    assert_eq!(u32_at(robust), WAITERS | OWNER_DIED);

    // WAKE_OP: word2 += 5, then (old 0 == 0) a wake on both; no one waits.
    let word2 = BASE + 512;
    let op = (1u64 << 28) | (5 << 12); // FUTEX_OP_ADD 5, FUTEX_OP_CMP_EQ 0
    assert_eq!(call(&mut a, nr::FUTEX, &[word, 5, 1, 1, word2, op]), 0);
    assert_eq!(u32_at(word2), 5);
    let shift = (8u64 << 28) | (2 << 28) | (4 << 12); // OR (1 << 4)
    assert_eq!(call(&mut a, nr::FUTEX, &[word, 5, 1, 1, word2, shift]), 0);
    assert_eq!(u32_at(word2), 5 | 16);

    // futex_waitv on three words, woken by the second.
    let v = BASE + 1024;
    let words = [BASE + 2048, BASE + 2052, BASE + 2056];
    let mut entries = Vec::new();
    for w in words {
        entries.extend([0u64.to_le_bytes(), w.to_le_bytes(), (2u64 | 128).to_le_bytes()].concat());
    }
    mem.write(v, &entries).unwrap();
    assert_eq!(call(&mut a, nr::FUTEX_WAITV, &[v, 0, 0, 0, 0]), -errno::EINVAL, "none");
    mem.write(words[2], &1u32.to_le_bytes()).unwrap();
    assert_eq!(call(&mut a, nr::FUTEX_WAITV, &[v, 3, 0, 0, 0]), -errno::EAGAIN, "one differs");
    mem.write(words[2], &0u32.to_le_bytes()).unwrap();
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            let mut w = Thread::main(&p).spawn(6);
            call(&mut w, nr::FUTEX_WAITV, &[v, 3, 0, 0, 0])
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(call(&mut a, nr::FUTEX_WAKE, &[words[1], u32::MAX as u64, 1, 2 | 128]), 1, "futex2 wake");
        assert_eq!(waiter.join().unwrap(), 1, "the second woke it");
    });
    // Its other entries left their queues.
    assert_eq!(call(&mut a, nr::FUTEX, &[words[0], 129, 1]), 0);
}

#[test]
fn epoll_on_pipes() {
    let mut t = T::new();
    const IN: u32 = 0x1;
    const OUT: u32 = 0x4;
    const HUP: u32 = 0x10;
    const ONESHOT: u32 = 1 << 30;
    let ep = t.ok(nr::EPOLL_CREATE1, &[0o2000000]);
    let fds = t.buf(8);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    let ev = |t: &mut T, events: u32, data: u64| t.put(&[&events.to_le_bytes()[..], &[0; 4], &data.to_le_bytes()].concat());
    let e = ev(&mut t, IN, 0xabcd);
    t.ok(nr::EPOLL_CTL, &[ep, 1, r, e]);
    assert_eq!(t.call(nr::EPOLL_CTL, &[ep, 1, r, e]), -errno::EEXIST);
    let out = t.buf(16 * 4);
    let wait = |t: &mut T| t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 0, 0]);
    assert_eq!(wait(&mut t), 0, "nothing to read yet");
    t.write_str(w, "x");
    assert_eq!(wait(&mut t), 1);
    assert_eq!((t.u32_at(out), u64_at(&t, out + 8)), (IN, 0xabcd));
    assert_eq!(wait(&mut t), 1, "level-triggered: still readable");
    t.read_n(r, 1);
    assert_eq!(wait(&mut t), 0);

    // The write end: writable; one-shot, then quiet until re-armed.
    let e = ev(&mut t, OUT | ONESHOT, 7);
    t.ok(nr::EPOLL_CTL, &[ep, 1, w, e]);
    assert_eq!(wait(&mut t), 1);
    assert_eq!((t.u32_at(out), u64_at(&t, out + 8)), (OUT, 7));
    assert_eq!(wait(&mut t), 0, "one-shot");
    t.ok(nr::EPOLL_CTL, &[ep, 3, w, e]);
    assert_eq!(wait(&mut t), 1, "re-armed by MOD");
    t.ok(nr::EPOLL_CTL, &[ep, 2, w, 0]);
    assert_eq!(t.call(nr::EPOLL_CTL, &[ep, 2, w, 0]), -errno::ENOENT);

    // The writer goes: hangup.
    t.ok(nr::CLOSE, &[w]);
    assert_eq!(wait(&mut t), 1);
    assert_eq!(t.u32_at(out) & HUP, HUP);

    // Edge-triggered, data arriving between an ADD and a MOD (Xwayland
    // does both for each new client): the MOD looks again, and the wait
    // reports it, as on Linux.
    const ET: u32 = 1 << 31;
    t.ok(nr::EPOLL_CTL, &[ep, 2, r, 0]);
    t.ok(nr::CLOSE, &[r]);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    let e = ev(&mut t, IN | ET, 9);
    t.ok(nr::EPOLL_CTL, &[ep, 1, r, e]);
    t.write_str(w, "y");
    t.ok(nr::EPOLL_CTL, &[ep, 3, r, e]);
    assert_eq!(wait(&mut t), 1, "ready at the MOD");
    assert_eq!((t.u32_at(out), u64_at(&t, out + 8)), (IN, 9));
    assert_eq!(wait(&mut t), 0, "edge-triggered: once");

    // Closing a file takes it out of the set: a new file with its number
    // can be added (Steam's client closes sockets without a DEL and
    // reuses the numbers).
    t.ok(nr::CLOSE, &[r]);
    t.ok(nr::CLOSE, &[w]);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r2, w2) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    assert_eq!(r2, r, "the number again");
    let e = ev(&mut t, IN, 11);
    t.ok(nr::EPOLL_CTL, &[ep, 1, r2, e]);
    assert_eq!(wait(&mut t), 0);
    t.write_str(w2, "z");
    assert_eq!(wait(&mut t), 1);
    assert_eq!(u64_at(&t, out + 8), 11);

    // Regular files can't be watched (they're always ready), as on Linux.
    std::fs::write(t.root().join("f"), b"").unwrap();
    let f = t.open("/f", O_RDONLY);
    let e = ev(&mut t, IN, 0);
    assert_eq!(t.call(nr::EPOLL_CTL, &[ep, 1, f, e]), -errno::EPERM);
}

/// A watched fd closed while its file stays open (a dup): Linux reports
/// the file still, under the data it was added with.
#[test]
fn epoll_reports_a_closed_fds_file_while_open() {
    const IN: u32 = 0x1;
    let mut t = T::new();
    let ep = t.ok(nr::EPOLL_CREATE1, &[0]);
    let fds = t.buf(8);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    let r2 = t.ok(nr::DUP, &[r]);
    let e = t.put(&[&IN.to_le_bytes()[..], &[0; 4], &77u64.to_le_bytes()].concat());
    t.ok(nr::EPOLL_CTL, &[ep, 1, r, e]);
    t.ok(nr::CLOSE, &[r]);
    let out = t.buf(16 * 4);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 0, 0]), 0);
    t.write_str(w, "x");
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 0, 0]), 1);
    assert_eq!((t.u32_at(out), u64_at(&t, out + 8)), (IN, 77));
    assert_eq!(t.read_n(r2, 4), b"x");
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 0, 0]), 0);
}

/// Waiting for a hang-up alone (EPOLLRDHUP, POLLRDHUP) on a socket with
/// bytes to read: not ready until the timeout (not at once, with nothing),
/// then the hang-up when it comes.
#[test]
fn rdhup_alone_waits_for_the_hang_up() {
    use std::time::{Duration, Instant};
    const RDHUP: u32 = 0x2000;
    const HUP: u32 = 0x10;
    let mut t = T::new();
    let sv = t.buf(8);
    t.ok(nr::SOCKETPAIR, &[AF_UNIX, SOCK_STREAM, 0, sv]);
    let (a, b) = (t.u32_at(sv) as u64, t.u32_at(sv + 4) as u64);
    t.write_str(b, "unread");

    let ep = t.ok(nr::EPOLL_CREATE1, &[0]);
    let e = t.put(&[&RDHUP.to_le_bytes()[..], &[0; 4], &5u64.to_le_bytes()].concat());
    t.ok(nr::EPOLL_CTL, &[ep, 1, a, e]);
    let out = t.buf(16 * 4);
    let start = Instant::now();
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 30, 0]), 0);
    assert!(start.elapsed() >= Duration::from_millis(30), "returned after {:?}", start.elapsed());

    let pfd = t.put(&[&(a as i32).to_le_bytes()[..], &(RDHUP as i16).to_le_bytes(), &0i16.to_le_bytes()].concat());
    let ts = t.put(&[0i64.to_le_bytes(), 30_000_000i64.to_le_bytes()].concat());
    let start = Instant::now();
    assert_eq!(t.ok(nr::PPOLL, &[pfd, 1, ts, 0, 8]), 0);
    assert!(start.elapsed() >= Duration::from_millis(30), "returned after {:?}", start.elapsed());

    t.ok(nr::CLOSE, &[b]);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 1000, 0]), 1);
    assert_eq!((t.u32_at(out), u64_at(&t, out + 8)), (RDHUP | HUP, 5));
    assert_eq!(t.ok(nr::PPOLL, &[pfd, 1, ts, 0, 8]), 1);
    assert_eq!(t.get(pfd + 6, 2), ((RDHUP | HUP) as i16).to_le_bytes());
}

/// POLLRDNORM asked without POLLIN is reported (a read of normal data).
#[test]
fn ppoll_rdnorm_alone() {
    let mut t = T::new();
    let fds = t.buf(8);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    t.write_str(w, "x");
    let pfd = t.put(&[&(r as i32).to_le_bytes()[..], &libc::POLLRDNORM.to_le_bytes(), &0i16.to_le_bytes()].concat());
    let zero = t.put(&[0; 16]);
    assert_eq!(t.ok(nr::PPOLL, &[pfd, 1, zero, 0, 8]), 1);
    assert_eq!(t.get(pfd + 6, 2), libc::POLLRDNORM.to_le_bytes());
}

#[test]
fn eventfd_and_timerfd() {
    use std::time::{Duration, Instant};
    let mut t = T::new();
    const NONBLOCK: u64 = 0o4000;
    // eventfd: writes add up; a read takes the total.
    let efd = t.ok(nr::EVENTFD2, &[0, 0]);
    // Made nonblocking after (glib does it so to its inotify fd, also a
    // kqueue here).
    t.ok(nr::FCNTL, &[efd, 4 /* F_SETFL */, NONBLOCK]);
    assert_eq!(t.ok(nr::FCNTL, &[efd, 3 /* F_GETFL */]) as u64 & NONBLOCK, NONBLOCK);
    let b = t.buf(8);
    assert_eq!(t.call(nr::READ, &[efd, b, 8]), -errno::EAGAIN);
    for v in [2u64, 3] {
        let p = t.put(&v.to_le_bytes());
        assert_eq!(t.ok(nr::WRITE, &[efd, p, 8]), 8);
    }
    let ep = t.ok(nr::EPOLL_CREATE1, &[0]);
    let ev = t.put(&[&1u32.to_le_bytes()[..], &[0; 4], &42u64.to_le_bytes()].concat());
    t.ok(nr::EPOLL_CTL, &[ep, 1, efd, ev]);
    let out = t.buf(32);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 2, 0, 0]), 1, "readable");
    assert_eq!(t.ok(nr::READ, &[efd, b, 8]), 8);
    assert_eq!(u64_at(&t, b), 5);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 2, 0, 0]), 0, "drained");

    // Edge-triggered, as mio's waker uses it: every write is an event,
    // though nothing reads the count (Linux wakes waiters at each write).
    let efd2 = t.ok(nr::EVENTFD2, &[0, NONBLOCK]);
    let ev = t.put(&[&(1u32 | 1 << 31).to_le_bytes()[..], &[0; 4], &43u64.to_le_bytes()].concat());
    t.ok(nr::EPOLL_CTL, &[ep, 1, efd2, ev]);
    let one = t.put(&1u64.to_le_bytes());
    for round in 0..3 {
        assert_eq!(t.ok(nr::WRITE, &[efd2, one, 8]), 8);
        assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 2, 0, 0]), 1, "write {round}: an event");
        assert_eq!(u64_at(&t, out + 8), 43);
        assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 2, 0, 0]), 0, "write {round}: only one");
    }
    assert_eq!(t.ok(nr::READ, &[efd2, b, 8]), 8);
    assert_eq!(u64_at(&t, b), 3);
    t.ok(nr::EPOLL_CTL, &[ep, 2, efd2, 0]);

    // timerfd: a 30 ms one-shot, then a 10 ms interval.
    let tfd = t.ok(nr::TIMERFD_CREATE, &[1 /* MONOTONIC */, 0]);
    let ev = t.put(&[&1u32.to_le_bytes()[..], &[0; 4], &7u64.to_le_bytes()].concat());
    t.ok(nr::EPOLL_CTL, &[ep, 1, tfd, ev]);
    let spec = t.put(&[0i64, 0, 0, 30_000_000].map(|v| v.to_le_bytes()).concat());
    t.ok(nr::TIMERFD_SETTIME, &[tfd, 0, spec, 0]);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 2, 0, 0]), 0, "not yet");
    let start = Instant::now();
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 2, 1000, 0]), 1);
    assert_eq!(u64_at(&t, out + 8), 7);
    assert!(start.elapsed() >= Duration::from_millis(20));
    assert_eq!(t.ok(nr::READ, &[tfd, b, 8]), 8);
    assert_eq!(u64_at(&t, b), 1);
    let spec = t.put(&[0i64, 10_000_000, 0, 10_000_000].map(|v| v.to_le_bytes()).concat());
    t.ok(nr::TIMERFD_SETTIME, &[tfd, 0, spec, 0]);
    std::thread::sleep(Duration::from_millis(55));
    assert_eq!(t.ok(nr::READ, &[tfd, b, 8]), 8);
    assert!((4..=6).contains(&u64_at(&t, b)), "expirations: {}", u64_at(&t, b));
    let cur = t.buf(32);
    t.ok(nr::TIMERFD_GETTIME, &[tfd, cur]);
    assert_eq!(u64_at(&t, cur + 8), 10_000_000, "interval");
}

#[test]
fn pseudo_terminals() {
    let mut t = T::new();
    const O_NOCTTY: u64 = 0o400;
    // posix_openpt, then unlockpt and ptsname as glibc does them.
    let master = t.open("/dev/ptmx", O_RDWR | O_NOCTTY);
    let n = t.buf(4);
    t.ok(nr::IOCTL, &[master, 0x8004_5430 /* TIOCGPTN */, n]);
    let unlock = t.put(&0i32.to_le_bytes());
    t.ok(nr::IOCTL, &[master, 0x4004_5431 /* TIOCSPTLCK */, unlock]);
    let name = format!("/dev/pts/{}", t.u32_at(n));
    assert_eq!(t.stat_mode(&name, 0) & 0o170000, 0o020000, "{name} is a character device");
    let slave = t.open(&name, O_RDWR | O_NOCTTY);
    // Raw mode on the slave, as a shell's line editor would.
    let tio = t.buf(36);
    t.ok(nr::IOCTL, &[slave, 0x5401, tio]);
    let lflag = t.u32_at(tio + 12) & !(0o2 | 0o10); // ICANON, ECHO off
    t.m.write(tio + 12, &lflag.to_le_bytes()).unwrap();
    t.ok(nr::IOCTL, &[slave, 0x5402, tio]);
    t.write_str(master, "hi");
    assert_eq!(t.read_n(slave, 8), b"hi");
    t.write_str(slave, "ok");
    assert_eq!(t.read_n(master, 8), b"ok");
    // TIOCGPTPEER: the slave straight from the master.
    let peer = t.ok(nr::IOCTL, &[master, 0x5441, O_RDWR | O_NOCTTY]);
    t.write_str(peer, "!");
    assert_eq!(t.read_n(master, 8), b"!");
}

#[test]
fn pselect_on_a_pipe() {
    let mut t = T::new();
    let fds = t.buf(8);
    t.ok(nr::PIPE2, &[fds, 0]);
    let (r, w) = (t.u32_at(fds) as u64, t.u32_at(fds + 4) as u64);
    let set = |t: &mut T, fd: u64| t.put(&(1u64 << fd).to_le_bytes());
    let zero = t.put(&[0i64, 0].map(|v| v.to_le_bytes()).concat());
    let rs = set(&mut t, r);
    assert_eq!(t.ok(nr::PSELECT6, &[r + 1, rs, 0, 0, zero, 0]), 0, "nothing to read");
    assert_eq!(u64_at(&t, rs), 0, "cleared");
    t.write_str(w, "x");
    let rs = set(&mut t, r);
    let ws = set(&mut t, w);
    assert_eq!(t.ok(nr::PSELECT6, &[w.max(r) + 1, rs, ws, 0, zero, 0]), 2);
    assert_eq!((u64_at(&t, rs), u64_at(&t, ws)), (1 << r, 1 << w));
}

fn u64_at(t: &T, addr: u64) -> u64 {
    u64::from_le_bytes(t.get(addr, 8).try_into().unwrap())
}

#[test]
fn statx_and_statfs() {
    let mut t = T::new();
    std::fs::write(t.root().join("f"), b"twelve bytes").unwrap();
    let path = t.s("/f");
    let b = t.buf(256);
    t.ok(nr::STATX, &[FDCWD, path, 0, 0x7ff, b]);
    assert_eq!(t.u32_at(b) & 0xfff, 0xfff, "basic stats and birth time");
    assert_eq!(t.u32_at(b + 28) as u16 as u32 & 0o170000, 0o100000, "regular file");
    assert_eq!(u64_at(&t, b + 40), 12, "size");
    assert!(u64_at(&t, b + 80) > 0, "birth time");
    // AT_EMPTY_PATH on an fd.
    let fd = t.open("/f", O_RDONLY);
    let empty = t.s("");
    t.ok(nr::STATX, &[fd, empty, at::EMPTY_PATH, 0x7ff, b]);
    assert_eq!(u64_at(&t, b + 40), 12);
    assert_eq!(t.call(nr::STATX, &[FDCWD, path, 0x8000_0000, 0x7ff, b]), -errno::EINVAL);

    let fs = t.buf(120);
    t.ok(nr::STATFS, &[path, fs]);
    assert_eq!(u64_at(&t, fs), 0xef53, "host files look like ext4");
    assert!(u64_at(&t, fs + 8) > 0, "block size");
    t.ok(nr::FSTATFS, &[fd, fs]);
    let proc_self = t.s("/proc/self");
    t.ok(nr::STATFS, &[proc_self, fs]);
    assert_eq!(u64_at(&t, fs), 0x9fa0, "procfs");
    // A task directory has a link per thread (2 + threads): Chromium
    // checks for 3 before a zygote forks.
    let task = t.s("/proc/self/task/");
    let st = t.buf(128);
    t.ok(nr::NEWFSTATAT, &[FDCWD, task, st, 0]);
    assert_eq!(t.u32_at(st + 20), 3, "one thread");
}

#[test]
fn identity_and_prctl() {
    let mut t = T::new();
    let (uid, gid) = unsafe { (libc::getuid() as u64, libc::getgid() as u64) };
    // Dropping privileges we don't have is fine; gaining others is not.
    t.ok(nr::SETGID, &[gid]);
    t.ok(nr::SETUID, &[uid]);
    t.ok(nr::SETRESUID, &[u64::from(u32::MAX), uid, u64::from(u32::MAX)]);
    assert_eq!(t.call(nr::SETUID, &[0]), -errno::EPERM);
    let ids = [t.buf(4), t.buf(4), t.buf(4)];
    t.ok(nr::GETRESUID, &ids);
    assert_eq!(t.u32_at(ids[0]) as u64, uid);
    let n = t.ok(nr::GETGROUPS, &[0, 0]);
    let list = t.buf(n * 4);
    assert_eq!(t.ok(nr::GETGROUPS, &[n, list]), n);
    if n > 1 {
        assert_eq!(t.call(nr::GETGROUPS, &[1, list]), -errno::EINVAL);
    }

    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    t.p.set_exe(b"/usr/bin/a-rather-long-program-name".to_vec());
    let name = t.buf(16);
    t.ok(nr::PRCTL, &[PR_GET_NAME, name]);
    assert_eq!(t.get(name, 16), b"a-rather-long-p\0", "the exe's name, truncated");
    let new = t.s("worker");
    t.ok(nr::PRCTL, &[PR_SET_NAME, new]);
    t.ok(nr::PRCTL, &[PR_GET_NAME, name]);
    assert_eq!(&t.get(name, 7), b"worker\0");
    assert_eq!(t.call(nr::PRCTL, &[0x5356_4d41, 0, 0]), -errno::EINVAL, "PR_SET_VMA: unsupported, quietly");
}

/// Asahi Linux's memory model prctl (crate::mem_model): EINVAL before the
/// core finds TSO, then per thread, inherited by a new thread; MACWL_TSO=0
/// (no TSO) is tested through the runtime (`tso_memory_model`).
#[test]
fn memory_model_prctl() {
    const GET: u64 = 0x6d4d_444c;
    const SET: u64 = 0x4d4d_444c;
    let mut t = T::new();
    if !crate::mem_model::probed() {
        assert_eq!(t.call(nr::PRCTL, &[SET, 1, 0, 0, 0]), -errno::EINVAL, "no TSO yet");
        crate::mem_model::set_supported(true);
    }
    if !crate::mem_model::available() || crate::mem_model::always() {
        return; // MACWL_TSO set in the environment
    }
    assert_eq!(t.call(nr::PRCTL, &[GET, 0, 0, 0, 0]), 0);
    assert_eq!(t.call(nr::PRCTL, &[SET, 1, 0, 0, 0]), 0);
    assert!(t.th.tso);
    assert_eq!(t.call(nr::PRCTL, &[GET, 0, 0, 0, 0]), 1);
    assert!(t.th.spawn(99).tso, "a new thread inherits it");
    assert_eq!(t.call(nr::PRCTL, &[SET, 2, 0, 0, 0]), -errno::EINVAL, "no such model");
    assert_eq!(t.call(nr::PRCTL, &[SET, 1, 1, 0, 0]), -errno::EINVAL, "arguments past the model must be 0");
    assert_eq!(t.call(nr::PRCTL, &[GET, 1, 0, 0, 0]), -errno::EINVAL);
    assert_eq!(t.call(nr::PRCTL, &[SET, 0, 0, 0, 0]), 0);
    assert!(!t.th.tso);
    assert_eq!(t.call(nr::PRCTL, &[GET, 0, 0, 0, 0]), 0);
}

#[test]
fn sendfile_copies_and_advances() {
    let mut t = T::new();
    std::fs::write(t.root().join("src"), b"0123456789").unwrap();
    let src = t.open("/src", O_RDONLY);
    let dst = t.open("/dst", O_RDWR | O_CREAT);
    // From the file position, which moves.
    assert_eq!(t.ok(nr::SENDFILE, &[dst, src, 0, 4]), 4);
    assert_eq!(t.ok(nr::LSEEK, &[src, 0, 1]), 4);
    // From an explicit offset, which is updated instead.
    let off = t.put(&6i64.to_le_bytes());
    assert_eq!(t.ok(nr::SENDFILE, &[dst, src, off, 100]), 4);
    assert_eq!(u64_at(&t, off), 10);
    assert_eq!(t.ok(nr::LSEEK, &[src, 0, 1]), 4);
    assert_eq!(std::fs::read(t.root().join("dst")).unwrap(), b"01236789");
}

#[test]
fn copy_file_range_copies_and_clones() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    const O_WRONLY: u64 = 1;
    const O_TRUNC: u64 = 0o1000;
    const O_APPEND: u64 = 0o2000;
    let mut t = T::new();
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(t.root().join("src"), &data).unwrap();
    std::fs::set_permissions(t.root().join("src"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let src = t.open("/src", O_RDONLY);

    // A whole file into a new one (Proton's copies): a clone, put in the
    // destination's place, its fd and position following.
    let dst = t.open("/dst", O_WRONLY | O_CREAT | O_TRUNC);
    let before = std::fs::metadata(t.root().join("dst")).unwrap();
    assert_eq!(t.ok(nr::COPY_FILE_RANGE, &[src, 0, dst, 0, data.len() as u64, 0]), data.len() as u64);
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, 0, dst, 0, 1 << 20, 0]), 0, "at the source's end");
    assert_eq!(t.ok(nr::LSEEK, &[src, 0, 1]), data.len() as u64);
    assert_eq!(t.ok(nr::LSEEK, &[dst, 0, 1]), data.len() as u64);
    let after = std::fs::metadata(t.root().join("dst")).unwrap();
    assert_ne!(after.ino(), before.ino(), "cloned");
    assert_eq!(after.mode() & 0o7777, before.mode() & 0o7777, "the destination's mode, not the source's");
    t.write_str(dst, "tail");
    let mut want = data.clone();
    want.extend(b"tail");
    assert_eq!(std::fs::read(t.root().join("dst")).unwrap(), want);
    assert_eq!(std::fs::read(t.root().join("src")).unwrap(), data, "the source untouched");
    let left: Vec<_> = std::fs::read_dir(t.root()).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n.to_string_lossy().starts_with(".macwl")).collect();
    assert!(left.is_empty(), "{left:?}");

    // Explicit offsets: they advance; the file positions don't move.
    let part = t.open("/part", O_RDWR | O_CREAT);
    let (oi, oo) = (t.put(&1000i64.to_le_bytes()), t.put(&5i64.to_le_bytes()));
    assert_eq!(t.ok(nr::COPY_FILE_RANGE, &[src, oi, part, oo, 100, 0]), 100);
    assert_eq!((u64_at(&t, oi), u64_at(&t, oo)), (1100, 105));
    assert_eq!(t.ok(nr::LSEEK, &[part, 0, 1]), 0);
    let got = std::fs::read(t.root().join("part")).unwrap();
    assert_eq!((&got[..5], &got[5..]), (&[0u8; 5][..], &data[1000..1100]));
    // Short at the source's end, from the file position.
    t.ok(nr::LSEEK, &[src, data.len() as u64 - 10, 0]);
    assert_eq!(t.ok(nr::COPY_FILE_RANGE, &[src, 0, part, oo, 1000, 0]), 10);
    assert_eq!(t.ok(nr::LSEEK, &[src, 0, 1]), data.len() as u64);

    // A shared open file is copied into, not swapped: the other fd would
    // keep the empty file.
    let shared = t.open("/shared", O_RDWR | O_CREAT);
    let other = t.ok(nr::DUP, &[shared]);
    let ino = std::fs::metadata(t.root().join("shared")).unwrap().ino();
    let at0 = t.put(&0i64.to_le_bytes());
    assert_eq!(t.ok(nr::COPY_FILE_RANGE, &[src, at0, shared, 0, data.len() as u64, 0]), data.len() as u64);
    assert_eq!(std::fs::metadata(t.root().join("shared")).unwrap().ino(), ino);
    assert_eq!(t.ok(nr::LSEEK, &[other, 0, 1]), data.len() as u64);
    assert_eq!(std::fs::read(t.root().join("shared")).unwrap(), data);

    // A clone at a given offset leaves the fd's position where it was.
    let at = t.open("/at", O_RDWR | O_CREAT | O_TRUNC);
    t.ok(nr::LSEEK, &[at, 7, 0]);
    let ino = std::fs::metadata(t.root().join("at")).unwrap().ino();
    let (oi, oo) = (t.put(&0i64.to_le_bytes()), t.put(&0i64.to_le_bytes()));
    assert_eq!(t.ok(nr::COPY_FILE_RANGE, &[src, oi, at, oo, data.len() as u64, 0]), data.len() as u64);
    assert_ne!(std::fs::metadata(t.root().join("at")).unwrap().ino(), ino, "cloned");
    assert_eq!(u64_at(&t, oo), data.len() as u64);
    assert_eq!(t.ok(nr::LSEEK, &[at, 0, 1]), 7);

    // A locked file is copied into: the lock stays on it.
    let locked = t.open("/locked", O_RDWR | O_CREAT);
    let (ex, nb) = (2, 4);
    t.ok(nr::FLOCK, &[locked, ex]);
    let ino = std::fs::metadata(t.root().join("locked")).unwrap().ino();
    let at0 = t.put(&0i64.to_le_bytes());
    assert_eq!(t.ok(nr::COPY_FILE_RANGE, &[src, at0, locked, 0, data.len() as u64, 0]), data.len() as u64);
    assert_eq!(std::fs::metadata(t.root().join("locked")).unwrap().ino(), ino);
    assert_eq!(std::fs::read(t.root().join("locked")).unwrap(), data);
    let again = t.open("/locked", O_RDWR);
    assert_eq!(t.call(nr::FLOCK, &[again, ex | nb]), -errno::EAGAIN, "still locked");

    // Linux's refusals.
    let z = t.put(&0i64.to_le_bytes());
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, z, part, 0, 10, 1]), -errno::EINVAL, "flags");
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, z, part, z, 0, 1 << 32]), 0, "flags: an unsigned int");
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[99, 0, part, 0, 10, 0]), -errno::EBADF);
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[part, z, src, 0, 10, 0]), -errno::EBADF, "into a read-only fd");
    let wo = t.open("/wo", O_WRONLY | O_CREAT);
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[wo, z, part, 0, 10, 0]), -errno::EBADF, "from a write-only fd");
    let app = t.open("/app", O_WRONLY | O_CREAT | O_APPEND);
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, z, app, 0, 10, 0]), -errno::EBADF, "into an O_APPEND fd");
    let dir = t.open("/", O_RDONLY | O_DIRECTORY);
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[dir, 0, part, 0, 10, 0]), -errno::EISDIR);
    let pipe = t.buf(8);
    t.ok(nr::PIPE2, &[pipe, 0]);
    let wr = t.u32_at(pipe + 4) as u64;
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, z, wr, 0, 10, 0]), -errno::EINVAL, "into a pipe");
    let neg = t.put(&(-1i64).to_le_bytes());
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, neg, part, 0, 10, 0]), -errno::EINVAL);
    let (o1, o2) = (t.put(&0i64.to_le_bytes()), t.put(&50i64.to_le_bytes()));
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[part, o1, part, o2, 100, 0]), -errno::EINVAL, "overlapping, in one file");
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, z, part, neg, u64::MAX, 0]), -errno::EINVAL);
    let ten = t.put(&10i64.to_le_bytes());
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, ten, part, z, u64::MAX, 0]), -errno::EOVERFLOW, "an end past 2^64");
    let name = t.s("m");
    let memfd = t.ok(nr::MEMFD_CREATE, &[name, 0]);
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, z, memfd, 0, 10, 0]), -errno::EXDEV, "memory files: another filesystem");
    let past = t.put(&(data.len() as i64 + 5).to_le_bytes());
    assert_eq!(t.call(nr::COPY_FILE_RANGE, &[src, past, part, 0, 10, 0]), 0, "past the end");
}

#[test]
fn terminal_ioctls_on_a_non_terminal() {
    let mut t = T::new();
    let fd = t.open("/", O_RDONLY | O_DIRECTORY);
    let b = t.buf(64);
    // How isatty() answers no.
    assert_eq!(t.call(nr::IOCTL, &[fd, 0x5401, b]), -errno::ENOTTY);
}

#[test]
fn termios_round_trips_through_a_host_pty() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut t = T::new();
    let (mut master, mut slave) = (0, 0);
    let r = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
    assert_eq!(r, 0);
    let _master = unsafe { OwnedFd::from_raw_fd(master) };
    let fd = t.p.fds.insert(FdEntry::new(unsafe { OwnedFd::from_raw_fd(slave) })) as u64;
    const TCGETS: u64 = 0x5401;
    const TCSETS: u64 = 0x5402;
    const ICANON: u32 = 0o2;
    const ECHO: u32 = 0o10;
    let b = t.buf(36);
    t.ok(nr::IOCTL, &[fd, TCGETS, b]);
    let lflag = t.u32_at(b + 12);
    assert_ne!(lflag & ICANON, 0, "a fresh pty is canonical");
    // Raw mode, as a line editor sets it.
    t.m.write(b + 12, &(lflag & !(ICANON | ECHO)).to_le_bytes()).unwrap();
    t.m.write(b + 17 + 6, &[1]).unwrap(); // c_cc[VMIN]
    t.ok(nr::IOCTL, &[fd, TCSETS, b]);
    let mut host: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(slave, &mut host) }, 0);
    assert_eq!(host.c_lflag & (libc::ICANON | libc::ECHO), 0, "the host terminal changed");
    assert_eq!(host.c_cc[libc::VMIN], 1);
    let b2 = t.buf(36);
    t.ok(nr::IOCTL, &[fd, TCGETS, b2]);
    assert_eq!(t.get(b2, 36), t.get(b, 36), "reads back as written");
}

/// FIONREAD on a pty master: what the slave wrote (Darwin's own says 0).
#[test]
fn fionread_on_a_pty_master_counts_the_slaves_output() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut t = T::new();
    let (mut master, mut slave) = (0, 0);
    let r = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
    assert_eq!(r, 0);
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    let fd = t.p.fds.insert(FdEntry::new(unsafe { OwnedFd::from_raw_fd(master) })) as u64;
    const FIONREAD: u64 = 0x541b;
    let b = t.buf(4);
    t.ok(nr::IOCTL, &[fd, FIONREAD, b]);
    assert_eq!(t.u32_at(b), 0, "nothing written yet");
    use std::os::fd::AsRawFd;
    assert_eq!(unsafe { libc::write(slave.as_raw_fd(), b"$ ".as_ptr().cast(), 2) }, 2);
    t.ok(nr::IOCTL, &[fd, FIONREAD, b]);
    assert_eq!(t.u32_at(b), 2, "the prompt, to read");
}

fn ptr_array(t: &mut T, strs: &[&str]) -> u64 {
    let ptrs: Vec<u64> = strs.iter().map(|s| t.s(s)).collect();
    let bytes: Vec<u8> = ptrs.iter().chain([&0]).flat_map(|p| p.to_le_bytes()).collect();
    t.put(&bytes)
}

#[test]
fn execve_reads_programs_and_follows_shebangs() {
    use std::os::unix::fs::PermissionsExt;
    let mut t = T::new();
    let exec = |path: &Path, data: &[u8]| {
        std::fs::write(path, data).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    std::fs::create_dir(t.root().join("bin")).unwrap();
    exec(&t.root().join("bin/sh"), b"\x7fELF fake");
    exec(&t.root().join("script"), b"#!/bin/sh -e  \necho hi\n");
    std::fs::write(t.root().join("plain"), b"\x7fELF").unwrap(); // not executable

    let (path, argv, envp) = (t.s("/script"), ptr_array(&mut t, &["script", "arg"]), ptr_array(&mut t, &["A=1"]));
    let mut a = [0; 6];
    a[..3].copy_from_slice(&[path, argv, envp]);
    let Action::Exec(e) = dispatch(&t.p, &mut t.th, &t.m, nr::EXECVE, a) else { panic!("not an exec") };
    assert_eq!(e.argv, [&b"/bin/sh"[..], b"-e", b"/script", b"arg"], "interpreter, its argument, the script, the rest");
    assert_eq!(e.envp, [b"A=1"]);
    assert_eq!(e.elf, b"\x7fELF fake");
    assert!(e.exe.ends_with(b"/bin/sh"));

    let plain = t.s("/plain");
    assert_eq!(t.call(nr::EXECVE, &[plain, argv, envp]), -errno::EACCES);
    let dir = t.s("/bin");
    assert_eq!(t.call(nr::EXECVE, &[dir, argv, envp]), -errno::EACCES);
    let missing = t.s("/nope");
    assert_eq!(t.call(nr::EXECVE, &[missing, argv, envp]), -errno::ENOENT);
    exec(&t.root().join("text"), b"just text");
    let text = t.s("/text");
    assert_eq!(t.call(nr::EXECVE, &[text, argv, envp]), -errno::ENOEXEC);
    exec(&t.root().join("loop"), b"#!/loop\n");
    let lp = t.s("/loop");
    assert_eq!(t.call(nr::EXECVE, &[lp, argv, envp]), -errno::ELOOP);
}

#[test]
fn execve_env_shebangs_search_the_guest_path() {
    use std::os::unix::fs::PermissionsExt;
    let mut t = T::new();
    let exec = |path: &Path, data: &[u8]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    exec(&t.root().join("usr/bin/env"), b"\x7fELF env");
    exec(&t.root().join("lbin/tool"), b"\x7fELF tool");
    exec(&t.root().join("found"), b"#!/usr/bin/env tool\n");
    exec(&t.root().join("missing"), b"#!/usr/bin/env nothing\n");
    exec(&t.root().join("flags"), b"#!/usr/bin/env -S tool -x\n");

    let envp = ptr_array(&mut t, &["A=1", "PATH=/other:/lbin"]);
    let run = |t: &mut T, script: &str| {
        let (path, argv) = (t.s(script), ptr_array(t, &["x", "arg"]));
        let Action::Exec(e) = dispatch(&t.p, &mut t.th, &t.m, nr::EXECVE, [path, argv, envp, 0, 0, 0]) else { panic!("not an exec") };
        e
    };
    let e = run(&mut t, "/found");
    assert_eq!(e.elf, b"\x7fELF tool", "the Linux tool on PATH, not env");
    assert_eq!(e.argv, [&b"tool"[..], b"/found", b"arg"], "what env would pass it");
    assert!(e.exe.ends_with(b"/lbin/tool"));
    let e = run(&mut t, "/missing");
    assert_eq!(e.elf, b"\x7fELF env", "nothing on PATH: env itself");
    assert_eq!(e.argv, [&b"/usr/bin/env"[..], b"nothing", b"/missing", b"arg"]);
    let e = run(&mut t, "/flags");
    assert_eq!(e.elf, b"\x7fELF env", "options are env's to handle");
}

#[test]
fn mac_programs_get_a_term_macos_knows() {
    use super::process::mac_has_terminfo;
    assert!(mac_has_terminfo(b"xterm-256color", &[]), "the system's");
    assert!(!mac_has_terminfo(b"foot", &[]));
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("f")).unwrap();
    std::fs::write(dir.path().join("f/foot"), b"\x1e\x02 ncurses 6's format").unwrap();
    let terminfo = format!("TERMINFO={}", dir.path().display()).into_bytes();
    assert!(!mac_has_terminfo(b"foot", std::slice::from_ref(&terminfo)), "macOS can't read it");
    std::fs::create_dir_all(dir.path().join("66")).unwrap();
    std::fs::write(dir.path().join("66/foot"), b"\x1a\x01 the old format").unwrap();
    let dirs = format!("TERMINFO_DIRS=/nope:{}", dir.path().display()).into_bytes();
    assert!(mac_has_terminfo(b"foot", &[dirs]), "a readable entry, by hex code");
}

#[test]
fn clone_as_fork_and_what_it_refuses() {
    let mut t = T::new();
    const SIGCHLD: u64 = 17;
    let mut a = [0; 6];
    a[0] = SIGCHLD;
    assert!(matches!(dispatch(&t.p, &mut t.th, &t.m, nr::CLONE, a), Action::Fork(f) if !f.vfork && f.stack == 0));
    // posix_spawn's clone: shared memory, but vfork.
    a[0] = 0x100 | 0x4000 | SIGCHLD;
    a[1] = 0x7000;
    assert!(matches!(dispatch(&t.p, &mut t.th, &t.m, nr::CLONE, a), Action::Fork(f) if f.vfork && f.stack == 0x7000));
    assert_eq!(t.call(nr::CLONE, &[0x100 | SIGCHLD]), -errno::EINVAL, "shared memory without vfork");
    assert!(matches!(dispatch(&t.p, &mut t.th, &t.m, nr::CLONE, [0x10000 | 0x800 | 0x100 | 0x400 | 0x200, 0x8000, 0, 0, 0, 0]), Action::Spawn(s) if s.stack == 0x8000));
    assert_eq!(t.call(nr::CLONE, &[0x10000]), -errno::EINVAL, "a thread must share memory and handlers");
    assert_eq!(t.call(nr::CLONE3, &[0, 0]), -errno::ENOSYS, "glibc falls back on clone");
}

#[test]
fn signal_numbers_translate() {
    use super::signal::{from_darwin, to_darwin};
    for sig in 1..=31 {
        match to_darwin(sig) {
            Some(d) => assert_eq!(from_darwin(d), sig, "round trip of {sig}"),
            None => assert!(sig == 16 || sig == 30, "{sig} has no Darwin match"),
        }
    }
    assert_eq!(to_darwin(10), Some(libc::SIGUSR1));
    assert_eq!(to_darwin(7), Some(libc::SIGBUS));
    assert_eq!(from_darwin(libc::SIGCHLD), 17);
}

#[test]
fn a_fork_child_inherits_its_parents_state() {
    let mut t = T::new();
    let fd = t.open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    t.p.set_exe(b"/bin/prog".to_vec());
    let ign = t.put(&[1u64.to_le_bytes(), [0; 8], [0; 8], [0; 8]].concat());
    t.ok(nr::RT_SIGACTION, &[13, ign, 0, 8]);
    let (q, mut qt) = t.p.fork_in_host(&t.th, t.p.pid + 1);
    assert_eq!(q.exe(), t.p.exe());
    assert_eq!(q.fs.root(), t.p.fs.root());
    assert!(q.fds.cloexec(fd).unwrap());
    assert_eq!(q.fds.get(fd).unwrap().path, t.p.fds.get(fd).unwrap().path);
    // SIGPIPE stays ignored; exec drops close-on-exec fds and keeps SIG_IGN.
    q.exec_done(&mut qt, b"/bin/other".to_vec(), b"other");
    assert!(q.fds.get(fd).is_err());
    let old = t.buf(32);
    let mut a = [0; 6];
    a[..4].copy_from_slice(&[13, 0, old, 8]);
    assert_eq!(dispatch(&q, &mut qt, &t.m, nr::RT_SIGACTION, a), Action::Return(0));
    assert_eq!(t.get(old, 8), 1u64.to_le_bytes());
}

/// `newfstatat` on a deep path through the dispatcher vs. a native `stat`.
/// Run with `cargo test --release -p linux-abi -- --ignored --nocapture bench`.
#[test]
#[ignore = "benchmark"]
fn bench_stat_path() {
    const N: u32 = 100_000;
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/syscall/net.rs");
    let mut t = T { p: Process::new("/"), ..T::new() };
    let p = t.s(path);
    let buf = t.buf(128);
    let start = std::time::Instant::now();
    for _ in 0..N {
        t.ok(nr::NEWFSTATAT, &[FDCWD, p, buf, 0]);
    }
    let guest = start.elapsed() / N;
    let c = std::ffi::CString::new(path).unwrap();
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let start = std::time::Instant::now();
    for _ in 0..N {
        assert_eq!(unsafe { libc::stat(c.as_ptr(), &mut st) }, 0);
    }
    let native = start.elapsed() / N;
    let depth = path.matches('/').count();
    println!("stat of a {depth}-component path: native {native:?}, dispatcher {guest:?}");
}

/// /proc/net/tcp lists the TCP sockets with the inodes their fd links name
/// (lsof matches the two; Steam's client asks lsof who connected to it).
#[test]
fn proc_net_tcp_lists_sockets() {
    let mut t = T::new();
    let srv = t.ok(nr::SOCKET, &[2 /* AF_INET */, SOCK_STREAM, 0]);
    // 127.0.0.1, any port.
    let addr = t.put(&[2, 0, 0, 0, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    t.ok(nr::BIND, &[srv, addr, 16]);
    t.ok(nr::LISTEN, &[srv, 4]);
    let (name, len) = (t.buf(16), t.put(&16u32.to_le_bytes()));
    t.ok(nr::GETSOCKNAME, &[srv, name, len]);
    let port = u16::from_be_bytes([t.get(name + 2, 1)[0], t.get(name + 3, 1)[0]]);
    let cli = t.ok(nr::SOCKET, &[2, SOCK_STREAM, 0]);
    t.ok(nr::CONNECT, &[cli, name, 16]);
    let fd = t.open("/proc/net/tcp", O_RDONLY);
    let table = String::from_utf8(t.read_n(fd, 1 << 16)).unwrap();
    let inode = |t: &mut T, fd: u64| String::from_utf8(t.readlink(&format!("/proc/self/fd/{fd}"))).unwrap().trim_start_matches("socket:[").trim_end_matches(']').to_string();
    let srv_ino = inode(&mut t, srv);
    let cli_ino = inode(&mut t, cli);
    let line = |ino: &str| table.lines().find(|l| l.split_whitespace().nth(9) == Some(ino)).unwrap_or_else(|| panic!("no {ino} in {table}")).to_string();
    let listening = line(&srv_ino);
    let local = format!("0100007F:{port:04X}");
    assert_eq!(listening.split_whitespace().nth(1), Some(local.as_str()));
    assert_eq!(listening.split_whitespace().nth(3), Some("0A"));
    let connected = line(&cli_ino);
    assert_eq!(connected.split_whitespace().nth(2), Some(local.as_str()), "its peer: {table}");
    assert_eq!(connected.split_whitespace().nth(3), Some("01"));
}

/// openat2 with RESOLVE_IN_ROOT: absolute paths, absolute symlinks and
/// `..` stay inside the directory (FEX opens what's in its x86 root so);
/// RESOLVE_BENEATH refuses leaving it, RESOLVE_NO_SYMLINKS symlinks.
#[test]
fn openat2_resolves_in_root() {
    let mut t = T::new();
    let root = t.root().to_path_buf();
    std::fs::create_dir_all(root.join("x/lib")).unwrap();
    std::fs::write(root.join("x/lib/libc.so.6"), b"x86").unwrap();
    std::fs::write(root.join("lib-outside"), b"outside").unwrap();
    std::os::unix::fs::symlink("/lib/libc.so.6", root.join("x/libc-link")).unwrap();
    let dir = t.open("/x", O_RDONLY | 0o200000 /* O_DIRECTORY */);
    let how = |t: &mut T, resolve: u64| t.put(&[&0u64.to_le_bytes()[..], &0u64.to_le_bytes(), &resolve.to_le_bytes()].concat());
    const IN_ROOT: u64 = 0x10;
    const BENEATH: u64 = 0x08;
    const NO_SYMLINKS: u64 = 0x04;
    let h = how(&mut t, IN_ROOT);
    for path in ["/lib/libc.so.6", "libc-link", "../../lib/libc.so.6"] {
        let p = t.s(path);
        let fd = t.ok(nr::OPENAT2, &[dir, p, h, 24]);
        assert_eq!(t.read_n(fd, 16), b"x86", "{path}");
    }
    let h = how(&mut t, BENEATH);
    let p = t.s("../lib-outside");
    assert_eq!(t.call(nr::OPENAT2, &[dir, p, h, 24]), -errno::EXDEV);
    let h = how(&mut t, NO_SYMLINKS);
    let p = t.s("libc-link");
    assert_eq!(t.call(nr::OPENAT2, &[dir, p, h, 24]), -errno::ELOOP);
    assert_eq!(t.call(nr::OPENAT2, &[dir, p, h, 16]), -errno::EINVAL, "too small an open_how");
}

/// personality: Linux's domain, its flags kept; getcpu: CPU 0, node 0.
#[test]
fn personality_and_getcpu() {
    let mut t = T::new();
    const ADDR_NO_RANDOMIZE: u64 = 0x0040000;
    assert_eq!(t.ok(nr::PERSONALITY, &[0xffff_ffff]), 0);
    assert_eq!(t.ok(nr::PERSONALITY, &[ADDR_NO_RANDOMIZE]), 0);
    assert_eq!(t.ok(nr::PERSONALITY, &[0xffff_ffff]), ADDR_NO_RANDOMIZE);
    assert_eq!(t.call(nr::PERSONALITY, &[8 /* PER_BSD */]), -errno::EINVAL);
    let (cpu, node) = (t.put(&7u32.to_le_bytes()), t.put(&7u32.to_le_bytes()));
    t.ok(nr::GETCPU, &[cpu, node, 0]);
    assert_eq!((t.u32_at(cpu), t.u32_at(node)), (0, 0));
}

#[test]
fn machine_info_in_proc_and_etc() {
    let mut t = T::new();
    let read_all = |t: &mut T, path: &str| -> String {
        let fd = t.open(path, O_RDONLY);
        let s = String::from_utf8(t.read_n(fd, 1 << 16)).unwrap();
        t.ok(nr::CLOSE, &[fd]);
        s
    };
    assert!(read_all(&mut t, "/proc/cpuinfo").starts_with("processor\t: 0\n"));
    let meminfo = read_all(&mut t, "/proc/meminfo");
    let total: u64 = meminfo.lines().next().unwrap().trim_start_matches("MemTotal:").trim().trim_end_matches(" kB").parse().unwrap();
    assert!(total > 0 && meminfo.contains("\nMemAvailable:"));
    // A separate root: it, then /proc.
    let mounts = read_all(&mut t, "/proc/self/mounts");
    assert!(mounts.lines().next().unwrap().split(' ').nth(1) == Some("/"), "{mounts}");
    assert!(mounts.contains("proc /proc proc "));
    assert!(read_all(&mut t, "/proc/self/mountinfo").starts_with("20 1 "));
    assert_eq!(read_all(&mut t, "/proc/uptime").split(' ').count(), 2);
    assert_eq!(t.stat_mode("/proc/meminfo", 0) & 0o170000, 0o100000, "a regular file");
    // A root without /etc/os-release gets one saying what this is; one with
    // its own keeps it.
    assert!(read_all(&mut t, "/etc/os-release").contains("ID=macwayland\n"));
    std::fs::create_dir(t.root().join("etc")).unwrap();
    std::fs::write(t.root().join("etc/os-release"), "ID=alpine\n").unwrap();
    assert_eq!(read_all(&mut t, "/etc/os-release"), "ID=alpine\n");
}

#[test]
fn record_locks_and_copy_fallbacks() {
    let mut t = T::new();
    let fd = t.open("/f", O_CREAT | O_RDWR);
    // struct flock: type, whence, start, len, pid.
    let flock = |t: &mut T, kind: i16| {
        let mut b = Vec::new();
        b.extend(kind.to_le_bytes());
        b.extend(0i16.to_le_bytes());
        b.extend([0u8; 4]);
        b.extend(0i64.to_le_bytes());
        b.extend(0i64.to_le_bytes());
        b.extend(0i32.to_le_bytes());
        b.extend([0u8; 4]);
        t.put(&b)
    };
    const F_GETLK: u64 = 5;
    const F_SETLK: u64 = 6;
    let lock = flock(&mut t, 1);
    t.ok(nr::FCNTL, &[fd, F_SETLK, lock]);
    // Our own lock doesn't conflict with us: F_GETLK says unlocked.
    let query = flock(&mut t, 1);
    t.ok(nr::FCNTL, &[fd, F_GETLK, query]);
    assert_eq!(t.get(query, 2), 2i16.to_le_bytes());
    let unlock = flock(&mut t, 2);
    t.ok(nr::FCNTL, &[fd, F_SETLK, unlock]);
    let bad = flock(&mut t, 9);
    assert_eq!(t.call(nr::FCNTL, &[fd, F_SETLK, bad]), -errno::EINVAL);

    // Callers copy with read and write when these say no.
    assert_eq!(t.call(nr::IOCTL, &[fd, 0x4004_9409, 3]), -errno::EOPNOTSUPP, "FICLONE");
    assert_eq!(t.call(nr::PRCTL, &[35, 0, 0]), -errno::EPERM, "PR_SET_MM");
}

/// Read an inotify instance until `done` says the events so far are all
/// expected (or 5 s pass): (wd, mask, cookie, name) each.
fn inotify_events(t: &mut T, fd: u64, done: impl Fn(&[(i32, u32, u32, String)]) -> bool) -> Vec<(i32, u32, u32, String)> {
    let mut events = Vec::new();
    let start = std::time::Instant::now();
    while !done(&events) && start.elapsed() < std::time::Duration::from_secs(5) {
        let b = t.buf(4096);
        let n = t.call(nr::READ, &[fd, b, 4096]);
        if n == -errno::EAGAIN {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        }
        assert!(n > 0, "read: {n}");
        let bytes = t.get(b, n as usize);
        let mut at = 0;
        while at < bytes.len() {
            let word = |i: usize| u32::from_le_bytes(bytes[at + i..at + i + 4].try_into().unwrap());
            let len = word(12) as usize;
            let name = &bytes[at + 16..at + 16 + len];
            let name = String::from_utf8_lossy(&name[..name.iter().position(|&c| c == 0).unwrap_or(len)]).into_owned();
            events.push((word(0) as i32, word(4), word(8), name));
            at += 16 + len;
        }
    }
    events
}

#[test]
fn inotify_reports_changes() {
    const CREATE: u32 = 0x100;
    const DELETE: u32 = 0x200;
    const MODIFY: u32 = 0x2;
    const CLOSE_WRITE: u32 = 0x8;
    const MOVED_FROM: u32 = 0x40;
    const MOVED_TO: u32 = 0x80;
    const IGNORED: u32 = 0x8000;
    const ISDIR: u32 = 0x4000_0000;
    let mut t = T::new();
    let d = t.s("/d");
    t.ok(nr::MKDIRAT, &[FDCWD, d, 0o755]);
    let fd = t.ok(nr::INOTIFY_INIT1, &[0o4000 | 0o2000000]);
    let (dir, file) = (t.s("/d"), t.s("/d/watched"));
    let all = CREATE | DELETE | MODIFY | CLOSE_WRITE | MOVED_FROM | MOVED_TO;
    let wd = t.ok(nr::INOTIFY_ADD_WATCH, &[fd, dir, all as u64]) as i32;
    // The same directory again: the same watch.
    assert_eq!(t.ok(nr::INOTIFY_ADD_WATCH, &[fd, dir, all as u64]) as i32, wd);
    let b = t.buf(64);
    assert_eq!(t.call(nr::READ, &[fd, b, 64]), -errno::EAGAIN);
    // Not a directory, or not there.
    let missing = t.s("/nope");
    assert_eq!(t.call(nr::INOTIFY_ADD_WATCH, &[fd, missing, all as u64]), -errno::ENOENT);

    // An epoll instance sees it become readable.
    let ep = t.ok(nr::EPOLL_CREATE1, &[0]);
    let e = t.put(&[1u32.to_le_bytes(), [0; 4], 7u64.to_le_bytes()[..4].try_into().unwrap(), [0; 4]].concat());
    t.ok(nr::EPOLL_CTL, &[ep, 1, fd, e]);
    let out = t.buf(64);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 0, 0]), 0);

    // Created and written.
    let f = t.open("/d/a", 0o101);
    t.write_str(f, "hello");
    t.ok(nr::CLOSE, &[f]);
    assert_eq!(t.ok(nr::EPOLL_PWAIT, &[ep, out, 4, 2000, 0]), 1);
    // FIONREAD: what's queued.
    let n = t.buf(4);
    t.ok(nr::IOCTL, &[fd, abi::ioctl::FIONREAD, n]);
    assert!(t.u32_at(n) >= 32);
    let events = inotify_events(&mut t, fd, |e| e.iter().any(|e| e.1 == CLOSE_WRITE));
    assert_eq!(events[0], (wd, CREATE, 0, "a".into()), "{events:?}");
    assert!(events.contains(&(wd, MODIFY, 0, "a".into())), "{events:?}");

    // Renamed: the two halves share a cookie.
    let (a, b2) = (t.s("/d/a"), t.s("/d/b"));
    t.ok(nr::RENAMEAT2, &[FDCWD, a, FDCWD, b2, 0]);
    let events = inotify_events(&mut t, fd, |e| e.len() >= 2);
    let from = events.iter().find(|e| e.1 == MOVED_FROM).expect("moved from");
    let to = events.iter().find(|e| e.1 == MOVED_TO).expect("moved to");
    assert_eq!((from.3.as_str(), to.3.as_str()), ("a", "b"));
    assert!(from.2 != 0 && from.2 == to.2, "{events:?}");

    // A directory made, then a file deleted.
    let sub = t.s("/d/sub");
    t.ok(nr::MKDIRAT, &[FDCWD, sub, 0o755]);
    assert_eq!(inotify_events(&mut t, fd, |e| !e.is_empty()), [(wd, CREATE | ISDIR, 0, "sub".into())]);
    t.ok(nr::UNLINKAT, &[FDCWD, b2, 0]);
    assert_eq!(inotify_events(&mut t, fd, |e| !e.is_empty()), [(wd, DELETE, 0, "b".into())]);

    // A watch on one file: its changes have no name.
    let w = t.open("/d/watched", 0o101);
    inotify_events(&mut t, fd, |e| e.iter().any(|e| e.1 == CREATE));
    let wd2 = t.ok(nr::INOTIFY_ADD_WATCH, &[fd, file, MODIFY as u64]) as i32;
    assert_ne!(wd2, wd);
    t.write_str(w, "more");
    // macOS reports a write when the file is closed.
    t.ok(nr::CLOSE, &[w]);
    let events = inotify_events(&mut t, fd, |e| e.iter().any(|e| e.0 == wd2));
    assert!(events.contains(&(wd2, MODIFY, 0, String::new())), "{events:?}");

    // Removed: IN_IGNORED, and then nothing more from it.
    t.ok(nr::INOTIFY_RM_WATCH, &[fd, wd as u64]);
    assert_eq!(t.call(nr::INOTIFY_RM_WATCH, &[fd, wd as u64]), -errno::EINVAL);
    let events = inotify_events(&mut t, fd, |e| e.iter().any(|e| e.1 == IGNORED));
    assert_eq!(events.last(), Some(&(wd, IGNORED, 0, String::new())));
    let c = t.open("/d/c", 0o101);
    t.ok(nr::CLOSE, &[c]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    let events = inotify_events(&mut t, fd, |_| true);
    assert!(events.iter().all(|e| e.0 != wd), "{events:?}");
    t.ok(nr::CLOSE, &[fd]);
}

#[test]
fn inotify_goes_to_a_forked_child() {
    let mut t = T::new();
    let d = t.s("/d");
    t.ok(nr::MKDIRAT, &[FDCWD, d, 0o755]);
    let fd = t.ok(nr::INOTIFY_INIT1, &[0o4000]);
    let wd = t.ok(nr::INOTIFY_ADD_WATCH, &[fd, d, 0x100 /* IN_CREATE */]);
    let (child, _) = t.p.fork_in_host(&t.th, t.p.pid + 1);
    let file = child.fds.get(fd).unwrap();
    std::fs::write(t.root().join("d/new"), "x").unwrap();
    let mut buf = [0u8; 64];
    let start = std::time::Instant::now();
    let n = loop {
        match inotify_read(&t.p, &t.th, &file, &mut buf) {
            Ok(n) => break n as usize,
            Err(e) if e == errno::EAGAIN && start.elapsed().as_secs() < 5 => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(e) => panic!("read: {e}"),
        }
    };
    assert_eq!(n, 32);
    assert_eq!(u32::from_le_bytes(buf[..4].try_into().unwrap()) as u64, wd);
    assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 0x100);
    assert_eq!(&buf[16..20], b"new\0");
}

#[test]
fn memfd_seals() {
    const ADD_SEALS: u64 = 1033;
    const GET_SEALS: u64 = 1034;
    const SEAL: u64 = 1;
    const SHRINK: u64 = 2;
    const GROW: u64 = 4;
    const WRITE: u64 = 8;
    let mut t = T::new();
    let name = t.s("sealed");
    let fd = t.ok(nr::MEMFD_CREATE, &[name, 2 /* MFD_ALLOW_SEALING */]);
    assert_eq!(t.ok(nr::FCNTL, &[fd, GET_SEALS]), 0);
    t.ok(nr::FTRUNCATE, &[fd, 8192]);
    // Firefox's: its size fixed, then it checks the seal is there.
    t.ok(nr::FCNTL, &[fd, ADD_SEALS, SHRINK | GROW]);
    assert_eq!(t.ok(nr::FCNTL, &[fd, GET_SEALS]), SHRINK | GROW);
    assert_eq!(t.call(nr::FTRUNCATE, &[fd, 4096]), -errno::EPERM);
    assert_eq!(t.call(nr::FTRUNCATE, &[fd, 16384]), -errno::EPERM);
    t.ok(nr::FTRUNCATE, &[fd, 8192]); // the same size: fine
    // Writing within it is fine; past the end would grow it.
    let b = t.put(b"data");
    assert_eq!(t.ok(nr::PWRITE64, &[fd, b, 4, 0]), 4);
    assert_eq!(t.call(nr::PWRITE64, &[fd, b, 4, 8190]), -errno::EPERM);
    // Sealed against writes: no writes, no writable shared mappings.
    t.ok(nr::FCNTL, &[fd, ADD_SEALS, WRITE]);
    assert_eq!(t.call(nr::PWRITE64, &[fd, b, 4, 0]), -errno::EPERM);
    let map = |t: &mut T, prot: u64| t.call(nr::MMAP, &[0, 8192, prot, 1 /* MAP_SHARED */, fd, 0]);
    assert_eq!(map(&mut t, 3), -errno::EPERM);
    // No more seals once F_SEAL_SEAL is on.
    t.ok(nr::FCNTL, &[fd, ADD_SEALS, SEAL]);
    assert_eq!(t.call(nr::FCNTL, &[fd, ADD_SEALS, 0x10]), -errno::EPERM);
    assert_eq!(t.ok(nr::FCNTL, &[fd, GET_SEALS]), SEAL | SHRINK | GROW | WRITE);
    // A dup sees the same seals (they're the object's).
    let dup = t.ok(nr::DUP, &[fd]);
    assert_eq!(t.ok(nr::FCNTL, &[dup, GET_SEALS]), SEAL | SHRINK | GROW | WRITE);
}

/// A fork inside the host (many processes in one VM): open files shared
/// (one offset), dispositions copied; signals posted from another process
/// taken in, ignored ones dropped; SIGCHLD's disposition read for the
/// kernel.
#[test]
fn a_fork_in_the_host_shares_open_files() {
    let mut t = T::new();
    let fd = t.open("f", O_RDWR | O_CREAT);
    t.write_str(fd, "abcdef");
    t.ok(nr::LSEEK, &[fd, 0, 0]);
    let ign = t.put(&[1u64.to_le_bytes(), [0; 8], [0; 8], [0; 8]].concat());
    t.ok(nr::RT_SIGACTION, &[12, ign, 0, 8]); // SIGUSR2 ignored
    let (child, mut cth) = t.p.fork_in_host(&t.th, 4242);
    assert_eq!((child.pid, cth.tid), (4242, 4242));
    let b = t.buf(3);
    assert_eq!(dispatch(&child, &mut cth, &t.m, nr::READ, [fd, b, 3, 0, 0, 0]), Action::Return(3));
    assert_eq!(t.get(b, 3), b"abc");
    assert_eq!(t.ok(nr::LSEEK, &[fd, 0, 1]), 3, "one open file description: the offset moved for the parent too");
    assert_eq!(dispatch(&child, &mut cth, &t.m, nr::CLOSE, [fd, 0, 0, 0, 0, 0]), Action::Return(0));
    assert_eq!(t.read_n(fd, 3), b"def", "closed in the child only");

    child.post(None, SigInfo::user(12, signal::SI_USER, 77));
    child.post(None, SigInfo::user(10, signal::SI_USER, 77));
    assert_eq!(child.next_delivery(&mut cth), Some(Delivery::Kill(10)), "SIGUSR2 ignored (copied), SIGUSR1 kills");
    assert_eq!(child.child_policy(), (false, true));
    t.ok(nr::RT_SIGACTION, &[17, ign, 0, 8]);
    assert_eq!(t.p.child_policy(), (true, true), "SIGCHLD ignored: children reaped as they end");
}

/// A thread blocked in a host call is woken by its waker's pipe alone, with
/// no interrupt to its host thread at all (the extreme of an interrupt lost
/// just before the call sleeps): a read of an empty pipe, a sleep, a poll
/// and a read of an eventfd all end once the process is ending.
#[test]
fn a_blocked_call_wakes_without_an_interrupt() {
    use std::sync::Arc;
    for case in ["read", "nanosleep", "ppoll", "eventfd"] {
        let root = tempfile::tempdir().unwrap();
        let p = Arc::new(Process::new(root.path()));
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = p.clone();
        let blocked = std::thread::spawn(move || {
            let mut th = Thread::main(&p2);
            // Its wake does nothing: only the waker's pipe can end the call.
            p2.register_thread(&th, Box::new(|| {}));
            let m = FlatMem(std::cell::RefCell::new(vec![0; 4096]));
            let call = |th: &mut Thread, nr: u64, a: [u64; 6]| match dispatch(&*p2, th, &m, nr, a) {
                Action::Return(v) => v,
                other => panic!("{other:?}"),
            };
            let (nr, args) = match case {
                "read" | "ppoll" => {
                    assert_eq!(call(&mut th, nr::PIPE2, [BASE, 0, 0, 0, 0, 0]), 0);
                    let mut fds = [0u8; 8];
                    m.read(BASE, &mut fds).unwrap();
                    let rfd = u32::from_le_bytes(fds[..4].try_into().unwrap()) as u64;
                    if case == "read" {
                        (nr::READ, [rfd, BASE + 64, 1, 0, 0, 0])
                    } else {
                        m.write(BASE + 64, &[rfd as u8, 0, 0, 0, 1, 0, 0, 0]).unwrap(); // { fd, POLLIN }
                        (nr::PPOLL, [BASE + 64, 1, 0, 0, 0, 0])
                    }
                }
                "nanosleep" => {
                    m.write(BASE + 64, &[100u64.to_le_bytes(), 0u64.to_le_bytes()].concat()).unwrap();
                    (nr::NANOSLEEP, [BASE + 64, 0, 0, 0, 0, 0])
                }
                _ => {
                    let efd = call(&mut th, nr::EVENTFD2, [0, 0, 0, 0, 0, 0]) as u64;
                    (nr::READ, [efd, BASE + 64, 8, 0, 0, 0])
                }
            };
            tx.send(()).unwrap();
            call(&mut th, nr, args)
        });
        rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let start = std::time::Instant::now();
        p.set_exiting(true);
        assert_eq!(blocked.join().unwrap(), -errno::EINTR, "{case}");
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{case}");
    }
}

/// Another process's threads are known by their tids alone: those its
/// threads get say which process they may be of.
#[test]
fn a_tid_says_which_process_it_may_be_of() {
    let p = Process::new("/");
    let tid = p.new_tid();
    assert!(Process::may_be_thread_of(p.pid, tid));
    assert!(Process::may_be_thread_of(p.pid, p.pid), "the first thread's tid is the pid");
    assert!(!Process::may_be_thread_of(p.pid + 1, tid));
    assert!(Process::is_other_thread(tid) && !Process::is_other_thread(p.pid));
}

impl T {
    /// The contents of the file at `path`.
    fn read_file(&mut self, path: &str) -> String {
        let fd = self.open(path, O_RDONLY);
        let got = self.read_n(fd, 4096);
        self.ok(nr::CLOSE, &[fd]);
        String::from_utf8(got).unwrap()
    }

    /// Write `s` to the file at `path` (opened read-write): the write's
    /// result.
    fn write_file(&mut self, path: &str, s: &str) -> i64 {
        let fd = self.open(path, O_RDWR);
        let b = self.put(s.as_bytes());
        let r = self.call(nr::WRITE, &[fd, b, s.len() as u64]);
        self.ok(nr::CLOSE, &[fd]);
        r
    }

    /// `capget`'s effective, permitted and inheritable sets (version 3).
    fn caps(&mut self) -> [u64; 3] {
        let header = self.put(&[0x2008_0522u32.to_le_bytes(), 0u32.to_le_bytes()].concat());
        let data = self.buf(24);
        self.ok(nr::CAPGET, &[header, data]);
        let w = |t: &T, i: u64| t.u32_at(data + 4 * i) as u64 | (t.u32_at(data + 12 + 4 * i) as u64) << 32;
        [w(self, 0), w(self, 1), w(self, 2)]
    }

    /// The owner (uid, gid) `stat` shows for `path`.
    fn owner(&mut self, path: &str) -> (u32, u32) {
        let p = self.s(path);
        let b = self.buf(128);
        self.ok(nr::NEWFSTATAT, &[FDCWD, p, b, 0]);
        (self.u32_at(b + 24), self.u32_at(b + 28))
    }
}

const CLONE_NEWNS: u64 = 0x20000;
const CLONE_NEWUSER: u64 = 0x1000_0000;
const CLONE_NEWPID: u64 = 0x2000_0000;
const CLONE_NEWIPC: u64 = 0x0800_0000;
const ALL_CAPS: u64 = (1 << 41) - 1;

/// Outside a user namespace: the host's ids, no capabilities, the initial
/// namespaces' files, and nothing a namespace needs privilege for.
#[test]
fn the_initial_user_namespace() {
    let mut t = T::new();
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    assert_eq!(t.call(nr::GETUID, &[]), uid as i64);
    assert_eq!(t.read_file("/proc/self/uid_map"), "         0          0 4294967295\n");
    assert_eq!(t.read_file("/proc/self/setgroups"), "allow\n");
    assert_eq!(t.read_file("/proc/sys/kernel/overflowuid"), "65534\n");
    assert_eq!(t.read_file("/proc/sys/user/max_user_namespaces"), "15000\n");
    assert_eq!(t.write_file("/proc/sys/user/max_user_namespaces", "1"), -errno::EACCES);
    assert_eq!(t.write_file("/proc/sys/kernel/overflowuid", "1"), -errno::EACCES);
    assert_eq!(t.readlink("/proc/self/ns/user"), b"user:[4026531837]");
    assert_eq!(t.readlink("/proc/self/ns/mnt"), b"mnt:[4026531841]");
    assert_eq!(t.write_file("/proc/self/uid_map", &format!("0 {uid} 1\n")), -errno::EPERM);
    assert_eq!(t.call(nr::UNSHARE, &[CLONE_NEWNS]), -errno::EPERM, "mount namespaces need CAP_SYS_ADMIN");
    assert_eq!(t.call(nr::UNSHARE, &[CLONE_NEWPID | CLONE_NEWUSER]), -errno::EINVAL, "no pid namespaces yet");
    assert_eq!(t.caps(), [0, 0, 0]);
    assert_eq!(t.call(nr::PRCTL, &[24, 21]), -errno::EPERM, "PR_CAPBSET_DROP needs CAP_SETPCAP");
    assert_eq!(t.call(nr::PRCTL, &[23, 21]), 1, "the bounding set is full");
    assert_eq!(t.call(nr::SETGROUPS, &[0, 0]), -errno::EPERM);
    assert!(!t.p.may_admin_mounts());
    std::fs::write(t.root().join("f"), b"").unwrap();
    assert_eq!(t.owner("/f"), (uid, gid));
    // The stat of a namespace is its number.
    let p = t.s("/proc/self/ns/user");
    let b = t.buf(128);
    t.ok(nr::NEWFSTATAT, &[FDCWD, p, b, 0]);
    assert_eq!(u64::from_le_bytes(t.get(b + 8, 8).try_into().unwrap()), 4026531837);
}

/// `unshare -U -r`: a new user namespace, every capability in it, the
/// overflow id until the maps are written (once, the caller's own ids),
/// then root; files' owners through the maps.
#[test]
fn a_user_namespace_of_ones_own() {
    let mut t = T::new();
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    std::fs::write(t.root().join("mine"), b"").unwrap();
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert!(t.p.may_admin_mounts());
    assert_eq!(t.call(nr::GETUID, &[]), 65534);
    assert_eq!(t.call(nr::GETEGID, &[]), 65534);
    assert_eq!(t.caps(), [ALL_CAPS, ALL_CAPS, 0]);
    assert!(t.read_file("/proc/self/status").contains("CapEff:\t000001ffffffffff\n"));
    assert_ne!(t.readlink("/proc/self/ns/user"), b"user:[4026531837]");
    assert_eq!(t.read_file("/proc/self/uid_map"), "");
    assert_eq!(t.owner("/mine"), (65534, 65534));
    // Someone else's id isn't the caller's to map.
    assert_eq!(t.write_file("/proc/self/uid_map", &format!("0 {} 1\n", uid + 1)), -errno::EPERM);
    assert_eq!(t.write_file("/proc/self/uid_map", "0 1 2 3\n"), -errno::EINVAL);
    let map = format!("0 {uid} 1\n");
    assert_eq!(t.write_file("/proc/self/uid_map", &map), map.len() as i64);
    assert_eq!(t.write_file("/proc/self/uid_map", &map), -errno::EPERM, "once only");
    assert_eq!(t.call(nr::GETUID, &[]), 0);
    assert_eq!(t.read_file("/proc/self/uid_map"), format!("         0 {uid:>10}          1\n"));
    // A gid map needs setgroups denied first.
    assert_eq!(t.write_file("/proc/self/gid_map", &format!("0 {gid} 1")), -errno::EPERM);
    assert_eq!(t.write_file("/proc/self/setgroups", "deny\n"), 5);
    assert_eq!(t.read_file("/proc/self/setgroups"), "deny\n");
    assert!(t.write_file("/proc/self/gid_map", &format!("0 {gid} 1")) > 0);
    assert_eq!(t.write_file("/proc/self/setgroups", "allow\n"), -errno::EPERM, "too late");
    assert_eq!(t.call(nr::GETGID, &[]), 0);
    assert_eq!(t.owner("/mine"), (0, 0));
    assert!(t.read_file("/proc/self/status").contains("Uid:\t0\t0\t0\t0\n"));
    let res = t.buf(12);
    t.ok(nr::GETRESUID, &[res, res + 4, res + 8]);
    assert_eq!([t.u32_at(res), t.u32_at(res + 4), t.u32_at(res + 8)], [0, 0, 0]);
    // Groups: those the map has, the rest the overflow id; and setgroups
    // stays denied.
    let n = t.ok(nr::GETGROUPS, &[0, 0]);
    let list = t.buf(4 * n.max(1));
    t.ok(nr::GETGROUPS, &[n, list]);
    assert!((0..n).all(|i| matches!(t.u32_at(list + 4 * i), 0 | 65534)));
    assert_eq!(t.call(nr::SETGROUPS, &[0, 0]), -errno::EPERM);
    // Ids it maps may be set, others not.
    t.ok(nr::SETUID, &[0]);
    t.ok(nr::SETRESGID, &[u64::MAX, 0, u64::MAX]);
    assert_eq!(t.call(nr::SETUID, &[1000]), -errno::EINVAL);
    // chown to root inside is chown to the user outside.
    let f = t.s("/mine");
    t.ok(nr::FCHOWNAT, &[FDCWD, f, 0, 0, 0]);
    assert_eq!(t.call(nr::FCHOWNAT, &[FDCWD, f, 7, u64::MAX, 0]), -errno::EINVAL);
    // The other kinds are its to make now.
    let mnt = t.readlink("/proc/self/ns/mnt");
    t.ok(nr::UNSHARE, &[CLONE_NEWNS | CLONE_NEWIPC]);
    assert_ne!(t.readlink("/proc/self/ns/mnt"), mnt);
}

/// Capabilities in a user namespace: lowered with `capset`, the bounding
/// and ambient sets, and what an exec leaves (root keeps the bounding set;
/// anyone else only what's ambient).
#[test]
fn capabilities_in_a_user_namespace() {
    let mut t = T::new();
    let uid = unsafe { libc::getuid() };
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    const CAP_NET_ADMIN: u64 = 12;
    const CAP_SYS_ADMIN: u64 = 21;
    for cap in 0..=40 {
        if cap != CAP_SYS_ADMIN && cap != CAP_NET_ADMIN && cap != 8 {
            t.ok(nr::PRCTL, &[24, cap]);
        }
    }
    assert_eq!(t.call(nr::PRCTL, &[23, 1]), 0);
    assert_eq!(t.call(nr::PRCTL, &[23, 41]), -errno::EINVAL);
    // Raise ambient: needs permitted and inheritable.
    assert_eq!(t.call(nr::PRCTL, &[47, 2, CAP_SYS_ADMIN, 0, 0]), -errno::EPERM);
    let want = 1u64 << CAP_SYS_ADMIN | 1 << CAP_NET_ADMIN;
    let header = t.put(&[0x2008_0522u32.to_le_bytes(), 0u32.to_le_bytes()].concat());
    let data = t.put(&[want as u32, want as u32, want as u32, 0, 0, 0].map(u32::to_le_bytes).concat());
    t.ok(nr::CAPSET, &[header, data]);
    assert_eq!(t.caps(), [want; 3]);
    t.ok(nr::PRCTL, &[47, 2, CAP_SYS_ADMIN, 0, 0]);
    assert_eq!(t.call(nr::PRCTL, &[47, 1, CAP_SYS_ADMIN, 0, 0]), 1);
    // Raising one dropped is EPERM.
    let all = t.put(&[u32::MAX; 6].map(u32::to_le_bytes).concat());
    assert_eq!(t.call(nr::CAPSET, &[header, all]), -errno::EPERM);
    t.ok(nr::PRCTL, &[8, 1]);
    assert_eq!(t.call(nr::PRCTL, &[7]), 1);
    // Exec with no map: not root there, so only the ambient one.
    let mut th = Thread::main(&t.p);
    t.p.exec_done(&mut th, b"/bin/true".to_vec(), b"true");
    assert_eq!(t.caps(), [1 << CAP_SYS_ADMIN, 1 << CAP_SYS_ADMIN, want]);
    assert_eq!(t.call(nr::PRCTL, &[7]), 0, "keep-caps ends at exec");
    // Root in it: the bounding set (and the inheritable one).
    let mut t = T::new();
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert!(t.write_file("/proc/self/uid_map", &format!("0 {uid} 1")) > 0);
    t.ok(nr::PRCTL, &[24, 0]);
    let mut th = Thread::main(&t.p);
    t.p.exec_done(&mut th, b"/bin/true".to_vec(), b"true");
    assert_eq!(t.caps(), [ALL_CAPS & !1, ALL_CAPS & !1, 0]);
}

/// A child forked in a user namespace is in it, with its maps; one cloned
/// with CLONE_NEWUSER has one of its own; a namespace in one (bwrap's
/// second level) maps from the first's ids; and all of it moves with a
/// process to another host.
#[test]
fn user_namespaces_fork_nest_and_move() {
    let mut t = T::new();
    let uid = unsafe { libc::getuid() };
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert!(t.write_file("/proc/self/uid_map", &format!("0 {uid} 1")) > 0);
    let (child, _) = t.p.fork_in_host(&t.th, t.p.pid + 1);
    assert!(child.in_user_namespace() && child.may_admin_mounts());
    assert_eq!(ns::getid(&child, ns::Id::Uid), 0);
    let (grandchild, _) = child.fork_in_host(&t.th, t.p.pid + 2);
    grandchild.enter_namespaces(CLONE_NEWUSER | CLONE_NEWNS);
    assert_eq!(ns::getid(&grandchild, ns::Id::Uid), 65534);
    assert_eq!(ns::getid(&child, ns::Id::Uid), 0, "the parent's stays");

    // Nested: map 1000 inside to 0 of the first level. (Its maker's gid
    // must be mapped too, as on Linux.)
    assert_eq!(t.call(nr::UNSHARE, &[CLONE_NEWUSER]), -errno::EPERM);
    let gid = unsafe { libc::getgid() };
    t.write_file("/proc/self/setgroups", "deny");
    assert!(t.write_file("/proc/self/gid_map", &format!("0 {gid} 1")) > 0);
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert_eq!(t.write_file("/proc/self/uid_map", &format!("1000 {uid} 1")), -errno::EPERM, "ids of the parent namespace");
    assert!(t.write_file("/proc/self/uid_map", "1000 0 1\n") > 0);
    assert_eq!(t.call(nr::GETUID, &[]), 1000);
    assert_eq!(t.read_file("/proc/self/uid_map"), "      1000          0          1\n");
    std::fs::write(t.root().join("f"), b"").unwrap();
    assert_eq!(t.owner("/f").0, 1000);

    let mut e = crate::wire::Encoder::default();
    t.p.creds.encode(&mut e);
    let mut moved = Process::new("/");
    moved.creds = ns::Creds::decode(&mut crate::wire::Decoder(&e.0)).unwrap();
    assert_eq!(ns::getid(&moved, ns::Id::Uid), 1000);
    assert!(moved.may_admin_mounts());
}

/// bwrap's `--disable-userns`: root in a user namespace sets its
/// `max_user_namespaces` to 1, makes one more inside it, and from there no
/// more can be made (ENOSPC).
#[test]
fn max_user_namespaces_per_namespace() {
    let mut t = T::new();
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert!(t.write_file("/proc/self/uid_map", &format!("0 {uid} 1")) > 0);
    t.write_file("/proc/self/setgroups", "deny");
    assert!(t.write_file("/proc/self/gid_map", &format!("0 {gid} 1")) > 0);
    assert_eq!(t.write_file("/proc/sys/user/max_user_namespaces", "1"), 1);
    assert_eq!(t.read_file("/proc/sys/user/max_user_namespaces"), "1\n");
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert!(t.write_file("/proc/self/uid_map", "0 0 1") > 0);
    t.write_file("/proc/self/setgroups", "deny");
    assert!(t.write_file("/proc/self/gid_map", "0 0 1") > 0);
    assert_eq!(t.call(nr::UNSHARE, &[CLONE_NEWUSER]), -errno::ENOSPC);
}

/// `oom_score_adj` (and the old `oom_adj`): raised freely, never below 0
/// without privilege.
#[test]
fn oom_score_adj() {
    let mut t = T::new();
    assert_eq!(t.read_file("/proc/self/oom_score_adj"), "0\n");
    assert_eq!(t.write_file("/proc/self/oom_score_adj", "300\n"), 4);
    assert_eq!(t.read_file("/proc/self/oom_score_adj"), "300\n");
    assert_eq!(t.read_file("/proc/self/oom_adj"), "5\n");
    assert_eq!(t.write_file("/proc/self/oom_score_adj", "-1"), -errno::EACCES);
    assert_eq!(t.write_file("/proc/self/oom_score_adj", "1001"), -errno::EINVAL);
}

/// O_PATH | O_NOFOLLOW opens a symlink itself; readlinkat(fd, "") and
/// fstatat(fd, "", AT_EMPTY_PATH) then see the link (pressure-vessel walks
/// a sysroot so). O_PATH ignores the access mode.
#[test]
fn o_path_opens_symlinks() {
    let mut t = T::new();
    let root = t.root().to_path_buf();
    std::fs::create_dir_all(root.join("usr/lib64")).unwrap();
    std::os::unix::fs::symlink("usr/lib64", root.join("lib64")).unwrap();
    const O_PATH: u64 = 0o10000000;
    const O_NOFOLLOW: u64 = 0o100000;
    let fd = t.open("/lib64", O_PATH | O_NOFOLLOW);
    let (empty, b) = (t.s(""), t.buf(256));
    let n = t.ok(nr::READLINKAT, &[fd, empty, b, 256]);
    assert_eq!(t.get(b, n as usize), b"usr/lib64");
    let st = t.buf(128);
    t.ok(nr::NEWFSTATAT, &[fd, empty, st, 0x1000 /* AT_EMPTY_PATH */]);
    assert_eq!(t.u32_at(st + 16) & 0o170000, 0o120000, "a link");
    let dir = t.open("/usr/lib64", O_PATH | O_RDWR | 0o200000 /* O_DIRECTORY */);
    assert_eq!(t.call(nr::READLINKAT, &[dir, empty, b, 256]), -errno::ENOENT);
}

/// dirfd is an `int`: AT_FDCWD zero-extended (as FEX passes it) still means
/// the working directory.
#[test]
fn at_fdcwd_as_a_32_bit_value() {
    let mut t = T::new();
    std::fs::write(t.root().join("f"), b"x").unwrap();
    let p = t.s("f");
    let fd = t.ok(nr::OPENAT, &[0xffff_ff9c, p, O_RDONLY, 0]);
    assert_eq!(t.read_n(fd, 4), b"x");
}
