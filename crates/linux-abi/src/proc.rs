//! The emulated `/proc`: the system files programs and `ps`/`top` read
//! (`cpuinfo`, `meminfo`, `stat`, `mounts`, `uptime`, `loadavg`, `version`,
//! from [`crate::hostinfo`] and the host), and `/proc/<pid>` for every
//! process the kernel has (`self` and `thread-self` too): `stat`, `status`,
//! `statm`, `cmdline`, `environ`, `comm`, `maps`, `fd/`, `exe`, `cwd`,
//! `task/<tid>/` and `mounts`/`mountinfo`. That's every process of the host,
//! from its process table and from each process's own state and memory
//! ([`Kernel::with_process`]) (for a process on its own, `HostKernel`, the
//! process itself). Directories list what's in them.
//!
//! [`Kernel::with_process`]: crate::syscall::Kernel::with_process

use std::{
    ffi::CStr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use crate::{
    errno,
    fs::{DirEntry, DirSnapshot, FdEntry, Target},
    hostinfo,
    memory::GuestMemory,
    shm,
    syscall::{last_errno, ns, ProcStatus, Process},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Node {
    /// `/proc`.
    Root,
    /// A file of the machine's, whose contents are made when it's opened.
    Info(Generated),
    /// Something of process `pid` (its thread `tid`, under `task/`).
    Pid { pid: i64, tid: Option<i64>, what: Of },
}

/// What of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Of {
    Dir,
    FdDir,
    TaskDir,
    Exe,
    Cwd,
    /// Its root directory: always `/` as it sees it.
    Root,
    Fd(u64),
    Maps,
    Stat,
    Status,
    Statm,
    Cmdline,
    Environ,
    Comm,
    Mounts,
    MountInfo,
    /// `ns/`, and a link in it.
    NsDir,
    Ns(ns::Kind),
    /// `uid_map` and the others [`ns`] answers for.
    NsFile(ns::PidFile),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generated {
    CpuInfo,
    MemInfo,
    Mounts,
    Uptime,
    LoadAvg,
    Version,
    Stat,
    PidMax,
    /// `/proc/net/tcp` (false) and `tcp6` (true).
    NetTcp(bool),
    /// Other `/proc/net` tables: their header only.
    NetEmpty(&'static str),
    /// `/proc/sys` files of user namespaces.
    Sys(ns::SysFile),
}

/// The files of a process's directory (and of a thread's, under `task/`).
const PID_FILES: [(&[u8], Of); 12] = [
    (b"stat", Of::Stat),
    (b"status", Of::Status),
    (b"statm", Of::Statm),
    (b"cmdline", Of::Cmdline),
    (b"environ", Of::Environ),
    (b"comm", Of::Comm),
    (b"maps", Of::Maps),
    (b"exe", Of::Exe),
    (b"cwd", Of::Cwd),
    (b"root", Of::Root),
    (b"mounts", Of::Mounts),
    (b"mountinfo", Of::MountInfo),
];

const MACHINE_FILES: [(&[u8], Generated); 7] = [
    (b"cpuinfo", Generated::CpuInfo),
    (b"meminfo", Generated::MemInfo),
    (b"mounts", Generated::Mounts),
    (b"uptime", Generated::Uptime),
    (b"loadavg", Generated::LoadAvg),
    (b"version", Generated::Version),
    (b"stat", Generated::Stat),
];

fn number(s: &[u8]) -> Option<i64> {
    std::str::from_utf8(s).ok()?.parse().ok().filter(|&n: &i64| n > 0)
}

/// Run `f` with process `pid`'s state and memory: the caller's own, or
/// another's the kernel runs.
fn with<T>(p: &Process, mem: &dyn GuestMemory, pid: i64, f: impl FnOnce(&Process, &dyn GuestMemory) -> T) -> Result<T, i64> {
    if pid == p.pid {
        return Ok(f(p, mem));
    }
    let mut f = Some(f);
    let mut out = None;
    p.kernel.with_process(p, pid, &mut |q, m| out = f.take().map(|f| f(q, m)))?;
    out.ok_or(errno::ESRCH)
}

/// What `/proc/<pid>` shows of a process this kernel doesn't run (one in
/// another host, docs/processes.md step 9), from its host: what would
/// otherwise be read from its state and memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteView {
    pub exe: Vec<u8>,
    pub cwd: Vec<u8>,
    pub tids: Vec<i64>,
    /// Its fds, and where each points (`fd/N`'s link).
    pub fds: Vec<(u64, Vec<u8>)>,
    pub environ: Vec<u8>,
    pub maps: Vec<u8>,
    pub mounts: Vec<u8>,
    pub mountinfo: Vec<u8>,
}

impl RemoteView {
    /// Process `q`'s (with memory `m`), for another host to show.
    pub fn of(q: &Process, m: &dyn GuestMemory) -> RemoteView {
        RemoteView {
            exe: q.exe(),
            cwd: q.fs.cwd(),
            tids: q.thread_ids(),
            fds: q.fds.numbers().into_iter().filter_map(|n| Some((n, fd_link(q, n).ok()?))).collect(),
            environ: strings(q, m, true),
            maps: maps(q, m),
            mounts: mounts(q, false).into_bytes(),
            mountinfo: mounts(q, true).into_bytes(),
        }
    }

    pub fn encode(&self, e: &mut crate::wire::Encoder) {
        e.bytes(&self.exe).bytes(&self.cwd).u64(self.tids.len() as u64);
        for &t in &self.tids {
            e.i64(t);
        }
        e.u64(self.fds.len() as u64);
        for (n, link) in &self.fds {
            e.u64(*n).bytes(link);
        }
        e.bytes(&self.environ).bytes(&self.maps).bytes(&self.mounts).bytes(&self.mountinfo);
    }

    pub fn decode(d: &mut crate::wire::Decoder) -> Result<RemoteView, crate::wire::Truncated> {
        let (exe, cwd) = (d.bytes()?, d.bytes()?);
        let tids = (0..d.count(8)?).map(|_| d.i64()).collect::<Result<_, _>>()?;
        let fds = (0..d.count(16)?).map(|_| Ok((d.u64()?, d.bytes()?))).collect::<Result<_, crate::wire::Truncated>>()?;
        Ok(RemoteView { exe, cwd, tids, fds, environ: d.bytes()?, maps: d.bytes()?, mounts: d.bytes()?, mountinfo: d.bytes()? })
    }
}

/// Process `pid` as its host shows it, if it's another host's.
fn remote(p: &Process, pid: i64) -> Result<RemoteView, i64> {
    p.kernel.remote_view(p, pid)
}

/// Parse a path below `/proc` (e.g. `self/fd/3`).
fn parse(p: &Process, mem: &dyn GuestMemory, rest: &[u8]) -> Result<Node, i64> {
    let parts: Vec<&[u8]> = rest.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
    let Some((&who, below)) = parts.split_first() else { return Ok(Node::Root) };
    if below.is_empty()
        && let Some(&(_, info)) = MACHINE_FILES.iter().find(|(name, _)| *name == who)
    {
        return Ok(Node::Info(info));
    }
    // The network tables (`/proc/net`, which is `/proc/self/net`): lsof
    // reads them to tell which process has a TCP connection, and Steam's
    // client asks lsof who connected to it.
    let net = match parts.as_slice() {
        [b"net", rest @ ..] => Some(rest),
        [b"self" | b"thread-self", b"net", rest @ ..] => Some(rest),
        _ => None,
    };
    if let Some(&[name]) = net {
        return match name {
            b"tcp" => Ok(Node::Info(Generated::NetTcp(false))),
            b"tcp6" => Ok(Node::Info(Generated::NetTcp(true))),
            b"udp" | b"udplite" => Ok(Node::Info(Generated::NetEmpty(UDP_HEADER))),
            b"udp6" | b"udplite6" => Ok(Node::Info(Generated::NetEmpty(UDP6_HEADER))),
            b"raw" => Ok(Node::Info(Generated::NetEmpty(UDP_HEADER))),
            b"raw6" => Ok(Node::Info(Generated::NetEmpty(UDP6_HEADER))),
            b"unix" => Ok(Node::Info(Generated::NetEmpty("Num       RefCount Protocol Flags    Type St Inode Path\n"))),
            _ => Err(errno::ENOENT),
        };
    }
    // How wide a pid gets (`top` sizes its column by it).
    if parts == [b"sys" as &[u8], b"kernel", b"pid_max"] {
        return Ok(Node::Info(Generated::PidMax));
    }
    if let [b"sys", sys @ ..] = parts.as_slice()
        && let Some(file) = ns::sys_file(sys)
    {
        return Ok(Node::Info(Generated::Sys(file)));
    }
    let (pid, mut tid) = match who {
        b"self" => (p.pid, None),
        // The calling thread isn't known here: the main one's.
        b"thread-self" => (p.pid, Some(p.pid)),
        n => (number(n).ok_or(errno::ENOENT)?, None),
    };
    let status = p.kernel.proc_status(p, pid).map_err(|_| errno::ENOENT)?;
    let mut below = below;
    if let [b"task", rest @ ..] = below {
        match rest {
            [] => return Ok(Node::Pid { pid, tid: None, what: Of::TaskDir }),
            [t, more @ ..] => {
                let t = number(t).ok_or(errno::ENOENT)?;
                let known = t == pid
                    || with(p, mem, pid, |q, _| q.thread_ids().contains(&t)).or_else(|_| remote(p, pid).map(|r| r.tids.contains(&t))).unwrap_or(false);
                if !known {
                    return Err(errno::ENOENT);
                }
                tid = Some(t);
                below = more;
            }
        }
    }
    let zombie = status.state == b'Z';
    let what = match below {
        [] => Of::Dir,
        [b"fd"] => Of::FdDir,
        [b"fd", n] => {
            let n = std::str::from_utf8(n).ok().and_then(|n| n.parse().ok()).ok_or(errno::ENOENT)?;
            with(p, mem, pid, |q, _| q.fds.get(n).is_ok())
                .or_else(|_| remote(p, pid).map(|r| r.fds.iter().any(|&(m, _)| m == n)))
                .ok()
                .filter(|&ok| ok)
                .ok_or(errno::ENOENT)?;
            Of::Fd(n)
        }
        [b"ns"] => Of::NsDir,
        [b"ns", name] => Of::Ns(ns::Kind::named(name).ok_or(errno::ENOENT)?),
        [name] => PID_FILES
            .iter()
            .find(|(n, _)| n == name)
            .map(|&(_, of)| of)
            .or_else(|| ns::PID_FILES.iter().find(|(n, _)| n == name).map(|&(_, f)| Of::NsFile(f)))
            .ok_or(errno::ENOENT)?,
        _ => return Err(errno::ENOENT),
    };
    // A zombie has its table entry and nothing else.
    if zombie && !matches!(what, Of::Dir | Of::Stat | Of::Status | Of::Statm | Of::Cmdline | Of::Comm) {
        return Err(errno::ENOENT);
    }
    Ok(Node::Pid { pid, tid, what })
}

/// What `/proc/<pid>/fd/N` points to.
fn fd_link(p: &Process, fd: u64) -> Result<Vec<u8>, i64> {
    let entry = p.fds.get(fd)?;
    if let Some(path) = &entry.path {
        return Ok(path.clone());
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(entry.host.as_raw_fd(), &mut st) } < 0 {
        return Err(last_errno());
    }
    Ok(match st.st_mode & libc::S_IFMT {
        libc::S_IFSOCK => format!("socket:[{}]", crate::fs::socket_inode(entry.host.as_raw_fd()).unwrap_or(st.st_ino)).into_bytes(),
        libc::S_IFIFO => format!("pipe:[{}]", st.st_ino).into_bytes(),
        // A file opened by the host (stdin from /dev/null, a terminal): the
        // path macOS knows it by.
        _ => {
            let mut buf = [0u8; libc::PATH_MAX as usize];
            if unsafe { libc::fcntl(entry.host.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == 0 {
                buf.iter().position(|&b| b == 0).map_or(buf.to_vec(), |n| buf[..n].to_vec())
            } else {
                b"anon_inode:[unknown]".to_vec()
            }
        }
    })
}

/// Host path of process `p`'s guest path, following symlinks.
fn host_of(p: &Process, guest: &[u8]) -> Result<std::ffi::CString, i64> {
    match p.fs.resolve(&p.fds, crate::abi::at::FDCWD as u64, guest, true)?.target {
        Target::Host(h) => Ok(h),
        Target::Proc(_) | Target::Shm(_) | Target::Dev(_) => Err(errno::ELOOP),
    }
}

pub(crate) fn readlink(p: &Process, mem: &dyn GuestMemory, rest: &[u8]) -> Result<Vec<u8>, i64> {
    // /proc/self and /proc/thread-self are links to the process's own.
    match rest.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect::<Vec<_>>().as_slice() {
        [b"self"] => return Ok(p.pid.to_string().into_bytes()),
        [b"thread-self"] => return Ok(format!("{}/task/{}", p.pid, p.pid).into_bytes()),
        _ => {}
    }
    match parse(p, mem, rest)? {
        Node::Pid { pid, what: Of::Exe, .. } => with(p, mem, pid, |q, _| q.exe()).or_else(|_| remote(p, pid).map(|r| r.exe))?.pipe_nonempty(),
        Node::Pid { pid, what: Of::Cwd, .. } => with(p, mem, pid, |q, _| q.fs.cwd()).or_else(|_| remote(p, pid).map(|r| r.cwd)),
        Node::Pid { what: Of::Root, .. } => Ok(b"/".to_vec()),
        // Another host's process: as the reader's own (a session's
        // processes are in one set of namespaces, as a rule).
        Node::Pid { pid, what: Of::Ns(kind), .. } => Ok(with(p, mem, pid, |q, _| ns::ns_link(q, kind)).unwrap_or_else(|_| ns::ns_link(p, kind))),
        Node::Pid { pid, what: Of::Fd(n), .. } => match with(p, mem, pid, |q, _| fd_link(q, n)) {
            Ok(link) => link,
            Err(_) => remote_fd(p, pid, n),
        },
        _ => Err(errno::EINVAL),
    }
}

/// Where another host's process's fd `n` points.
fn remote_fd(p: &Process, pid: i64, n: u64) -> Result<Vec<u8>, i64> {
    remote(p, pid)?.fds.into_iter().find(|&(m, _)| m == n).map(|(_, link)| link).ok_or(errno::ENOENT)
}

/// A process with no executable has no `exe` link (ENOENT).
trait NonEmpty {
    fn pipe_nonempty(self) -> Result<Vec<u8>, i64>;
}

impl NonEmpty for Vec<u8> {
    fn pipe_nonempty(self) -> Result<Vec<u8>, i64> {
        if self.is_empty() { Err(errno::ENOENT) } else { Ok(self) }
    }
}

pub(crate) fn exists(p: &Process, mem: &dyn GuestMemory, rest: &[u8]) -> Result<(), i64> {
    parse(p, mem, rest).map(|_| ())
}

/// `stat` of a `/proc` path; `lstat` (`follow` false) of one of its links
/// (`self`, `exe`, `cwd`, `fd/N`) is the link's own.
pub(crate) fn stat(p: &Process, mem: &dyn GuestMemory, rest: &[u8], follow: bool) -> Result<libc::stat, i64> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if !follow {
        let parts: Vec<&[u8]> = rest.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect();
        let link = matches!(parts.as_slice(), [b"self"] | [b"thread-self"])
            || matches!(parse(p, mem, rest)?, Node::Pid { what: Of::Exe | Of::Cwd | Of::Root | Of::Fd(_) | Of::Ns(_), .. });
        if link {
            st.st_mode = libc::S_IFLNK | 0o777;
            st.st_nlink = 1;
            st.st_uid = unsafe { libc::getuid() };
            st.st_gid = unsafe { libc::getgid() };
            return Ok(st);
        }
    }
    let dir = |st: &mut libc::stat| {
        st.st_mode = libc::S_IFDIR | 0o555;
        st.st_nlink = 2;
    };
    let node = parse(p, mem, rest)?;
    let r = match node {
        Node::Root => {
            dir(&mut st);
            return Ok(st);
        }
        Node::Pid { pid, what: Of::Ns(kind), .. } => return Ok(with(p, mem, pid, |q, _| ns::ns_stat(q, kind)).unwrap_or_else(|_| ns::ns_stat(p, kind))),
        Node::Pid { pid, tid, what: what @ (Of::Dir | Of::FdDir | Of::TaskDir | Of::NsDir) } => {
            dir(&mut st);
            // A task directory links to each thread's: 2 + threads, which is
            // how Chromium tells it's single-threaded (3) before it forks a
            // zygote's child.
            if matches!(what, Of::TaskDir) && tid.is_none() {
                let mut tids = with(p, mem, pid, |q, _| q.thread_ids()).or_else(|_| remote(p, pid).map(|r| r.tids)).unwrap_or_default();
                if !tids.contains(&pid) {
                    tids.push(pid);
                }
                st.st_nlink = 2 + tids.len() as libc::nlink_t;
            }
            // A process's directory is its user's, and dated from its start
            // (what `ps` shows as the user, and some tools as the start).
            st.st_uid = unsafe { libc::getuid() };
            st.st_gid = unsafe { libc::getgid() };
            if let Ok(s) = p.kernel.proc_status(p, pid) {
                let wall = boot_time() as f64 + s.start_ns as f64 / 1e9;
                st.st_mtime = wall as i64;
                st.st_ctime = wall as i64;
            }
            return Ok(st);
        }
        // Like Linux's, these are empty to stat: their size is known only
        // once read.
        Node::Info(_) | Node::Pid { .. } if !matches!(node, Node::Pid { what: Of::Exe | Of::Cwd | Of::Root | Of::Fd(_), .. }) => {
            st.st_mode = libc::S_IFREG | 0o444;
            st.st_nlink = 1;
            st.st_uid = unsafe { libc::getuid() };
            st.st_gid = unsafe { libc::getgid() };
            return Ok(st);
        }
        // Another host's process's: its paths, as this process sees them
        // (hosts of a session share the filesystem's view).
        Node::Pid { pid, what: what @ (Of::Exe | Of::Cwd | Of::Root | Of::Fd(_)), .. } if with(p, mem, pid, |_, _| ()).is_err() => {
            let r = remote(p, pid)?;
            let path = match what {
                Of::Exe => r.exe,
                Of::Cwd => r.cwd,
                Of::Root => b"/".to_vec(),
                Of::Fd(n) => r.fds.into_iter().find(|&(m, _)| m == n).map(|(_, l)| l).filter(|l| l.starts_with(b"/")).ok_or(errno::ENOENT)?,
                _ => unreachable!(),
            };
            unsafe { libc::stat(host_of(p, &path)?.as_ptr(), &mut st) }
        }
        Node::Pid { pid, what: Of::Exe, .. } => with(p, mem, pid, |q, _| -> Result<i32, i64> { Ok(unsafe { libc::stat(host_of(q, &q.exe())?.as_ptr(), &mut st) }) })??,
        Node::Pid { pid, what: Of::Cwd, .. } => with(p, mem, pid, |q, _| -> Result<i32, i64> { Ok(unsafe { libc::stat(host_of(q, &q.fs.cwd())?.as_ptr(), &mut st) }) })??,
        Node::Pid { what: Of::Root, .. } => unsafe { libc::stat(host_of(p, b"/")?.as_ptr(), &mut st) },
        Node::Pid { pid, what: Of::Fd(n), .. } => with(p, mem, pid, |q, _| -> Result<i32, i64> {
            let host = q.fds.get(n)?.host.as_raw_fd();
            let r = unsafe { libc::fstat(host, &mut st) };
            // A socket's inode, as its link and /proc/net name it.
            if r == 0 && st.st_mode & libc::S_IFMT == libc::S_IFSOCK {
                st.st_ino = crate::fs::socket_inode(host).unwrap_or(st.st_ino);
            }
            Ok(r)
        })??,
        _ => unreachable!(),
    };
    if r < 0 { Err(last_errno()) } else { Ok(st) }
}

/// A directory's listing, as an open fd's (`getdents64`).
fn listing(names: impl IntoIterator<Item = (Vec<u8>, u8)>) -> DirSnapshot {
    let mut entries = vec![DirEntry { ino: 1, kind: libc::DT_DIR, name: b".".to_vec() }, DirEntry { ino: 1, kind: libc::DT_DIR, name: b"..".to_vec() }];
    entries.extend(names.into_iter().enumerate().map(|(i, (name, kind))| DirEntry { ino: 2 + i as u64, kind, name }));
    DirSnapshot { entries, next: 0, fixed: true }
}

/// Open a `/proc` path; returns the new fd's entry.
pub(crate) fn open(p: &Process, mem: &dyn GuestMemory, rest: &[u8]) -> Result<FdEntry, i64> {
    let mut path = b"/proc/".to_vec();
    path.extend_from_slice(rest);
    let open_host = |q: &Process, guest: &[u8]| -> Result<FdEntry, i64> {
        let fd = unsafe { libc::open(host_of(q, guest)?.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(last_errno());
        }
        Ok(FdEntry::new(unsafe { OwnedFd::from_raw_fd(fd) }).path(guest.to_vec()))
    };
    let file = |contents: Vec<u8>| -> Result<FdEntry, i64> { Ok(generated(&contents)?.path(path.clone())) };
    let dir = |listing: DirSnapshot| -> Result<FdEntry, i64> { Ok(generated(b"")?.path(path.clone()).dir(listing)) };
    let (pid, tid, what) = match parse(p, mem, rest)? {
        Node::Root => {
            let mut names: Vec<(Vec<u8>, u8)> = MACHINE_FILES.iter().map(|(n, _)| (n.to_vec(), libc::DT_REG)).collect();
            names.push((b"self".to_vec(), libc::DT_LNK));
            names.push((b"thread-self".to_vec(), libc::DT_LNK));
            let mut pids = p.kernel.pids(p);
            pids.sort_unstable();
            names.extend(pids.into_iter().map(|pid| (pid.to_string().into_bytes(), libc::DT_DIR)));
            return dir(listing(names));
        }
        Node::Info(Generated::Sys(f)) => {
            let mut entry = file(ns::sys_contents(p, f))?;
            entry.read_only = !ns::sys_writable(f);
            return Ok(entry);
        }
        Node::Info(info) => {
            let contents = match info {
                Generated::CpuInfo => hostinfo::cpuinfo(),
                Generated::MemInfo => hostinfo::meminfo(),
                Generated::Mounts => mounts(p, false),
                Generated::Uptime => hostinfo::proc_uptime(),
                Generated::LoadAvg => hostinfo::proc_loadavg(p.kernel.pids(p).into_iter().max().unwrap_or(p.pid)),
                Generated::Version => hostinfo::proc_version(),
                Generated::Stat => system_stat(p),
                Generated::PidMax => "4194304\n".into(),
                Generated::NetTcp(v6) => net_tcp(p, mem, v6),
                Generated::NetEmpty(header) => header.into(),
                Generated::Sys(_) => unreachable!(),
            };
            return file(contents.into_bytes());
        }
        Node::Pid { pid, tid, what } => (pid, tid, what),
    };
    let status = p.kernel.proc_status(p, pid)?;
    match what {
        Of::Dir => {
            let mut names: Vec<(Vec<u8>, u8)> = PID_FILES.iter().map(|(n, _)| (n.to_vec(), if matches!(*n, b"exe" | b"cwd") { libc::DT_LNK } else { libc::DT_REG })).collect();
            names.extend(ns::PID_FILES.iter().map(|(n, _)| (n.to_vec(), libc::DT_REG)));
            names.push((b"fd".to_vec(), libc::DT_DIR));
            names.push((b"ns".to_vec(), libc::DT_DIR));
            if tid.is_none() {
                names.push((b"task".to_vec(), libc::DT_DIR));
            }
            dir(listing(names))
        }
        Of::FdDir => {
            let fds = with(p, mem, pid, |q, _| q.fds.numbers()).or_else(|_| remote(p, pid).map(|r| r.fds.into_iter().map(|(n, _)| n).collect()))?;
            dir(listing(fds.into_iter().map(|n| (n.to_string().into_bytes(), libc::DT_LNK))))
        }
        Of::TaskDir => {
            let mut tids = with(p, mem, pid, |q, _| q.thread_ids()).or_else(|_| remote(p, pid).map(|r| r.tids)).unwrap_or_default();
            if !tids.contains(&pid) {
                tids.push(pid);
            }
            tids.sort_unstable();
            dir(listing(tids.into_iter().map(|t| (t.to_string().into_bytes(), libc::DT_DIR))))
        }
        Of::Exe => with(p, mem, pid, |q, _| open_host(q, &q.exe())).or_else(|_| remote(p, pid).map(|r| open_host(p, &r.exe)))?,
        Of::Cwd => with(p, mem, pid, |q, _| open_host(q, &q.fs.cwd())).or_else(|_| remote(p, pid).map(|r| open_host(p, &r.cwd)))?,
        Of::Root => with(p, mem, pid, |q, _| open_host(q, b"/")).unwrap_or_else(|_| open_host(p, b"/")),
        // Linux reopens the file; sharing the open file is close enough.
        Of::Fd(n) => with(p, mem, pid, |q, _| -> Result<FdEntry, i64> {
            let entry = q.fds.get(n)?;
            let host = entry.host.try_clone().map_err(|e| errno::from_io(&e))?;
            Ok(FdEntry::new(host).path_opt(entry.path.clone()))
        })
        // Another host's: its file reopened by path, if it has one.
        .or_else(|_| remote_fd(p, pid, n).map(|link| if link.starts_with(b"/") { open_host(p, &link) } else { Err(errno::ENXIO) }))?,
        Of::NsDir => dir(listing(ns::Kind::names().map(|n| (n.to_vec(), libc::DT_LNK)))),
        // A namespace, opened: a file standing in for it (`setns` says
        // EINVAL to it).
        Of::Ns(_) => file(Vec::new()),
        // Writable (see `ns::proc_write`), so named by the pid.
        Of::NsFile(f) => {
            let contents = with(p, mem, pid, |q, _| ns::pid_file(p, q, f)).unwrap_or_else(|_| ns::pid_file(p, p, f));
            let name = ns::PID_FILES.iter().find(|&&(_, g)| g == f).map_or(&b""[..], |(n, _)| n);
            let mut entry = generated(&contents)?.path([format!("/proc/{pid}/").as_bytes(), name].concat());
            entry.read_only = false;
            Ok(entry)
        }
        Of::Maps => file(with(p, mem, pid, |q, m| maps(q, m)).or_else(|_| remote(p, pid).map(|r| r.maps))?),
        Of::Mounts => file(with(p, mem, pid, |q, _| mounts(q, false).into_bytes()).or_else(|_| remote(p, pid).map(|r| r.mounts))?),
        Of::MountInfo => file(with(p, mem, pid, |q, _| mounts(q, true).into_bytes()).or_else(|_| remote(p, pid).map(|r| r.mountinfo))?),
        Of::Cmdline => file(with(p, mem, pid, |q, m| strings(q, m, false)).unwrap_or_else(|_| status.cmdline.clone().unwrap_or_default())),
        Of::Environ => file(with(p, mem, pid, |q, m| strings(q, m, true)).or_else(|_| remote(p, pid).map(|r| r.environ))?),
        Of::Comm => file([comm(p, mem, pid), b"\n".to_vec()].concat()),
        Of::Stat => file(pid_stat(p, mem, pid, tid.unwrap_or(pid), &status).into_bytes()),
        Of::Status => file(pid_status(p, mem, pid, tid.unwrap_or(pid), &status).into_bytes()),
        Of::Statm => {
            let (size, rss) = with(p, mem, pid, |_, m| (vsize(m) / 4096, m.resident_pages())).unwrap_or((0, status.rss_pages));
            file(format!("{size} {rss} 0 0 0 {size} 0\n").into_bytes())
        }
    }
}

/// A process's argument (or environment) strings, read from its memory
/// where the loader put them, as Linux does: what a program wrote over its
/// own `argv` shows.
fn strings(p: &Process, mem: &dyn GuestMemory, environ: bool) -> Vec<u8> {
    let [a0, a1, e0, e1] = p.arg_area();
    let (start, end) = if environ { (e0, e1) } else { (a0, a1) };
    if end <= start || end - start > 1 << 21 {
        return Vec::new();
    }
    let mut out = vec![0u8; (end - start) as usize];
    if mem.read(start, &mut out).is_err() {
        return Vec::new();
    }
    out
}

/// A process's name: its main thread's executable's base name, at most
/// 15 bytes (Linux's TASK_COMM_LEN less the NUL).
fn comm(p: &Process, mem: &dyn GuestMemory, pid: i64) -> Vec<u8> {
    with(p, mem, pid, |q, _| q.comm()).or_else(|_| p.kernel.proc_status(p, pid).map(|s| s.comm)).unwrap_or_default()
}

/// The bytes a process has mapped.
fn vsize(mem: &dyn GuestMemory) -> u64 {
    mem.regions().iter().map(|r| r.end - r.start).sum()
}

/// When the Mac booted, in seconds since the epoch.
fn boot_time() -> i64 {
    let mut boot = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut len = size_of::<libc::timeval>();
    unsafe { libc::sysctlbyname(c"kern.boottime".as_ptr(), (&mut boot as *mut libc::timeval).cast(), &mut len, std::ptr::null_mut(), 0) };
    boot.tv_sec
}

/// Clock ticks (Linux's USER_HZ, 100 a second) in `ns`.
fn ticks(ns: u64) -> u64 {
    ns / 10_000_000
}

/// `/proc/<pid>/stat` (or a thread's, under `task/`): the fields `ps`,
/// `top` and `pgrep` read, Linux's 52, in order.
fn pid_stat(p: &Process, mem: &dyn GuestMemory, pid: i64, tid: i64, s: &ProcStatus) -> String {
    let comm = String::from_utf8_lossy(&comm(p, mem, pid)).into_owned();
    let (vsize, rss, area) = with(p, mem, pid, |q, m| (vsize(m), m.resident_pages(), q.arg_area())).unwrap_or((0, s.rss_pages, [0; 4]));
    let (blocked, ignored, caught) = with(p, mem, pid, |q, _| q.signal_masks()).unwrap_or_default();
    let fields: Vec<String> = vec![
        tid.to_string(),
        format!("({comm})"),
        (s.state as char).to_string(),
        s.ppid.to_string(),
        s.pgid.to_string(),
        s.sid.to_string(),
        // tty_nr: /dev/pts/N is Linux's major 136, the minor split as
        // new_encode_dev does.
        s.tty.map_or(0, |n| (136u64 << 8) | (n as u64 & 0xff) | ((n as u64 >> 8) << 20)).to_string(),
        s.tpgid.to_string(),
        "4194304".into(), // flags: PF_RANDOMIZE
        "0".into(),
        "0".into(),
        "0".into(),
        "0".into(), // minflt, cminflt, majflt, cmajflt
        ticks(s.user_ns).to_string(),
        ticks(s.sys_ns).to_string(),
        ticks(s.children_user_ns).to_string(),
        ticks(s.children_sys_ns).to_string(),
        "20".into(), // priority
        "0".into(),  // nice
        s.threads.to_string(),
        "0".into(), // itrealvalue
        ticks(s.start_ns).to_string(),
        vsize.to_string(),
        rss.to_string(),
        u64::MAX.to_string(), // rsslim
        "0".into(),
        "0".into(),
        "0".into(),
        "0".into(),
        "0".into(), // startcode, endcode, startstack, kstkesp, kstkeip
        "0".into(), // signal (pending: obsolete, as Linux)
        blocked.to_string(),
        ignored.to_string(),
        caught.to_string(),
        "0".into(),
        "0".into(),
        "0".into(), // wchan, nswap, cnswap
        "17".into(), // exit_signal
        "0".into(),  // processor
        "0".into(),
        "0".into(),
        "0".into(),
        "0".into(),
        "0".into(), // rt_priority, policy, delayacct, guest_time, cguest_time
        "0".into(),
        "0".into(),
        "0".into(), // start_data, end_data, start_brk
        area[0].to_string(),
        area[1].to_string(),
        area[2].to_string(),
        area[3].to_string(),
        "0".into(), // exit_code
    ];
    fields.join(" ") + "\n"
}

/// `/proc/<pid>/status`.
fn pid_status(p: &Process, mem: &dyn GuestMemory, pid: i64, tid: i64, s: &ProcStatus) -> String {
    let comm = String::from_utf8_lossy(&comm(p, mem, pid)).into_owned();
    let state = match s.state {
        b'R' => "R (running)",
        b'T' => "T (stopped)",
        b'Z' => "Z (zombie)",
        _ => "S (sleeping)",
    };
    // Ids as the reader's user namespace sees them, and capabilities.
    let ([ru, eu, su, fu], [rg, eg, sg, fg], [ci, cp, ce, cb, ca]) = with(p, mem, pid, |q, _| ns::status_of(p, Some(q))).unwrap_or_else(|_| ns::status_of(p, None));
    let (vsize, rss, umask, fds) = with(p, mem, pid, |q, m| (vsize(m), m.resident_pages(), q.umask(), q.fds.numbers().len())).unwrap_or((0, s.rss_pages, 0, 0));
    let (blocked, ignored, caught) = with(p, mem, pid, |q, _| q.signal_masks()).unwrap_or_default();
    let kb = |b: u64| b / 1024;
    format!(
        "Name:\t{comm}\nUmask:\t{umask:04o}\nState:\t{state}\nTgid:\t{pid}\nNgid:\t0\nPid:\t{tid}\nPPid:\t{}\nTracerPid:\t0\n\
         Uid:\t{ru}\t{eu}\t{su}\t{fu}\nGid:\t{rg}\t{eg}\t{sg}\t{fg}\nFDSize:\t{}\nGroups:\t\nNStgid:\t{pid}\nNSpid:\t{tid}\n\
         NSpgid:\t{}\nNSsid:\t{}\nVmPeak:\t{:>8} kB\nVmSize:\t{:>8} kB\nVmLck:\t       0 kB\nVmPin:\t       0 kB\nVmHWM:\t{:>8} kB\n\
         VmRSS:\t{:>8} kB\nRssAnon:\t{:>8} kB\nRssFile:\t       0 kB\nRssShmem:\t       0 kB\nThreads:\t{}\nSigQ:\t0/0\n\
         SigPnd:\t0000000000000000\nShdPnd:\t0000000000000000\nSigBlk:\t{blocked:016x}\nSigIgn:\t{ignored:016x}\nSigCgt:\t{caught:016x}\n\
         CapInh:\t{ci:016x}\nCapPrm:\t{cp:016x}\nCapEff:\t{ce:016x}\nCapBnd:\t{cb:016x}\n\
         CapAmb:\t{ca:016x}\nNoNewPrivs:\t0\nSeccomp:\t0\nvoluntary_ctxt_switches:\t0\nnonvoluntary_ctxt_switches:\t0\n",
        s.ppid,
        fds.next_power_of_two().max(64),
        s.pgid,
        s.sid,
        kb(vsize),
        kb(vsize),
        rss * 4,
        rss * 4,
        rss * 4,
        s.threads,
    )
}

/// `/proc/stat`: the Mac's CPUs' time (the host's: a session's processes
/// share its CPUs), boot time, and the processes the kernel has.
const TCP_HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
const TCP6_HEADER: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
const UDP_HEADER: &str = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n";
const UDP6_HEADER: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n";

/// `/proc/net/tcp` or `tcp6`: the TCP sockets of this kernel's processes
/// (the host's; each by the inode its `/proc/<pid>/fd` link names), in
/// Linux's format: addresses as the raw network-order words printed as
/// numbers, ports in hex, the state (01 established, 0A listening, 07
/// closed).
fn net_tcp(p: &Process, mem: &dyn GuestMemory, v6: bool) -> String {
    let mut seen = std::collections::BTreeMap::new();
    for pid in p.kernel.pids(p) {
        let _ = with(p, mem, pid, |q, _| {
            for n in q.fds.numbers() {
                let Ok(file) = q.fds.get(n) else { continue };
                if let Some(entry) = tcp_entry(file.host.as_raw_fd(), v6) {
                    seen.entry(entry.0).or_insert(entry);
                }
            }
        });
    }
    let mut out = String::from(if v6 { TCP6_HEADER } else { TCP_HEADER });
    let uid = unsafe { libc::geteuid() };
    for (i, (inode, local, remote, state)) in seen.into_values().enumerate() {
        out.push_str(&format!("{i:4}: {local} {remote} {state:02X} 00000000:00000000 00:00000000 00000000 {uid:5}        0 {inode} 1 0000000000000000 20 4 30 10 -1\n"));
    }
    out
}

/// A TCP socket's line: (inode, local, remote, state), if host fd `fd` is
/// one of the family asked for.
fn tcp_entry(fd: i32, v6: bool) -> Option<(u64, String, String, u8)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return None;
    }
    let mut ty = 0i32;
    let mut len = 4u32;
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&mut ty as *mut i32).cast(), &mut len) } != 0 || ty != libc::SOCK_STREAM {
        return None;
    }
    let name = |peer: bool| -> Option<libc::sockaddr_storage> {
        let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = size_of::<libc::sockaddr_storage>() as u32;
        let r = unsafe { if peer { libc::getpeername(fd, (&mut ss as *mut libc::sockaddr_storage).cast(), &mut len) } else { libc::getsockname(fd, (&mut ss as *mut libc::sockaddr_storage).cast(), &mut len) } };
        (r == 0).then_some(ss)
    };
    let local = name(false)?;
    let family = if v6 { libc::AF_INET6 } else { libc::AF_INET };
    if local.ss_family as i32 != family {
        return None;
    }
    let format = |ss: Option<libc::sockaddr_storage>| -> String {
        match (ss, v6) {
            (Some(ss), false) => {
                let a: libc::sockaddr_in = unsafe { std::mem::transmute_copy(&ss) };
                format!("{:08X}:{:04X}", a.sin_addr.s_addr, u16::from_be(a.sin_port))
            }
            (Some(ss), true) => {
                let a: libc::sockaddr_in6 = unsafe { std::mem::transmute_copy(&ss) };
                let words: String = a.sin6_addr.s6_addr.chunks(4).map(|w| format!("{:08X}", u32::from_ne_bytes([w[0], w[1], w[2], w[3]]))).collect();
                format!("{words}:{:04X}", u16::from_be(a.sin6_port))
            }
            (None, false) => "00000000:0000".into(),
            (None, true) => format!("{}:0000", "0".repeat(32)),
        }
    };
    // macOS's TCP state (`struct tcp_connection_info`'s first byte), as
    // Linux numbers them.
    const TCP_CONNECTION_INFO: i32 = 0x106;
    let mut info = [0u8; 256];
    let mut len = info.len() as u32;
    let darwin = if unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, TCP_CONNECTION_INFO, info.as_mut_ptr().cast(), &mut len) } == 0 { info[0] } else { 0 };
    let state = match darwin {
        1 => 0x0A,  // LISTEN
        2 => 0x02,  // SYN_SENT
        3 => 0x03,  // SYN_RECV
        4 => 0x01,  // ESTABLISHED
        5 => 0x08,  // CLOSE_WAIT
        6 => 0x04,  // FIN_WAIT1
        7 => 0x0B,  // CLOSING
        8 => 0x09,  // LAST_ACK
        9 => 0x05,  // FIN_WAIT2
        10 => 0x06, // TIME_WAIT
        _ => 0x07,  // CLOSE
    };
    let remote = name(true);
    Some((crate::fs::socket_inode(fd).unwrap_or(st.st_ino), format(Some(local)), format(remote), state))
}

fn system_stat(p: &Process) -> String {
    let cpus = hostinfo::cpu_ticks();
    let total = cpus.iter().fold([0u64; 4], |a, c| [a[0] + c[0], a[1] + c[1], a[2] + c[2], a[3] + c[3]]);
    let line = |name: &str, [user, system, idle, nice]: [u64; 4]| format!("{name} {user} {nice} {system} {idle} 0 0 0 0 0 0\n");
    let mut out = line("cpu ", total);
    for (i, c) in cpus.iter().enumerate() {
        out.push_str(&line(&format!("cpu{i}"), *c));
    }
    let pids = p.kernel.pids(p);
    let running = pids.iter().filter(|&&pid| p.kernel.proc_status(p, pid).is_ok_and(|s| s.state == b'R')).count();
    out.push_str(&format!(
        "intr 0\nctxt 0\nbtime {}\nprocesses {}\nprocs_running {}\nprocs_blocked 0\nsoftirq 0 0 0 0 0 0 0 0 0 0 0\n",
        boot_time(),
        pids.iter().max().copied().unwrap_or(p.pid),
        running.max(1)
    ));
    out
}

/// A read-only file holding `contents`: a shared memory object, so it never
/// reaches the disk.
pub(crate) fn generated(contents: &[u8]) -> Result<FdEntry, i64> {
    let fd = shm::create()?;
    shm::ShmFile::of(fd.as_raw_fd()).ok_or(errno::EIO)?.write_at(0, contents)?;
    Ok(FdEntry::new(fd).read_only())
}

/// One line of a mount table.
struct Mount {
    id: u64,
    parent: u64,
    /// The path in its file system it shows.
    root: Vec<u8>,
    guest: Vec<u8>,
    source: String,
    fstype: String,
    /// Linux mount options: `ro`/`rw` and the like.
    options: String,
    dev: (u32, u32),
}

/// Linux's names for a mount's flags (`MS_*`).
fn options(flags: u64) -> String {
    use crate::mount::ms;
    let mut out = vec![if flags & ms::RDONLY != 0 { "ro" } else { "rw" }];
    for (flag, name) in [(ms::NOSUID, "nosuid"), (ms::NODEV, "nodev"), (ms::NOEXEC, "noexec"), (ms::NOATIME, "noatime"), (ms::NODIRATIME, "nodiratime"), (ms::RELATIME, "relatime")] {
        if flags & flag != 0 {
            out.push(name);
        }
    }
    out.join(",")
}

/// A host mount's flags as Linux's.
fn host_flags(flags: u32) -> u64 {
    use crate::mount::ms;
    [(libc::MNT_RDONLY, ms::RDONLY), (libc::MNT_NOSUID, ms::NOSUID), (libc::MNT_NODEV, ms::NODEV), (libc::MNT_NOEXEC, ms::NOEXEC), (libc::MNT_NOATIME, ms::NOATIME)]
        .into_iter()
        .filter(|&(mac, _)| flags & mac as u32 != 0)
        .fold(0, |out, (_, linux)| out | linux)
}

fn c_field(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A host path's device, as Linux's major and minor (Darwin's dev_t:
/// 8-bit major, 24-bit minor).
fn dev_of(host: &CStr) -> (u32, u32) {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::stat(host.as_ptr(), &mut st) };
    ((st.st_dev as u32 >> 24) & 0xff, st.st_dev as u32 & 0xff_ffff)
}

/// What's mounted where, as the guest sees it: with the Mac's `/` as root
/// (and nothing mounted), the Mac's own mounts, less those macOS keeps out
/// of sight (`nobrowse`: its system volumes, `/nix`, `/dev`), and `/proc`;
/// otherwise the process's mount table, a host directory's mount as the host
/// file system it's on, and the mounts whose mount points are outside its
/// root left out.
fn mount_table(p: &Process) -> Vec<Mount> {
    let mut out = Vec::new();
    let t = p.fs.mounts();
    if t.host_root() {
        let mut list: *mut libc::statfs = std::ptr::null_mut();
        let n = unsafe { libc::getmntinfo(&mut list, libc::MNT_NOWAIT) };
        for fs in (0..n.max(0) as usize).map(|i| unsafe { &*list.add(i) }) {
            if fs.f_flags & libc::MNT_DONTBROWSE as u32 != 0 || matches!(c_field(&fs.f_fstypename).as_str(), "devfs" | "autofs") {
                continue;
            }
            let on = unsafe { CStr::from_ptr(fs.f_mntonname.as_ptr()) };
            let id = 20 + out.len() as u64;
            let parent = if out.is_empty() { 1 } else { 20 };
            let (source, fstype, options) = (c_field(&fs.f_mntfromname), c_field(&fs.f_fstypename), options(host_flags(fs.f_flags)));
            out.push(Mount { id, parent, root: b"/".to_vec(), guest: on.to_bytes().to_vec(), source, fstype, options, dev: dev_of(on) });
        }
        let id = 20 + out.len() as u64;
        out.push(Mount { id, parent: 20, root: b"/".to_vec(), guest: b"/proc".to_vec(), source: "proc".into(), fstype: "proc".into(), options: "rw,nosuid,nodev,noexec".into(), dev: (0, 0) });
        return out;
    }
    for m in &t.mounts {
        let Some(guest) = t.guest(&m.point) else { continue };
        let mut flags = m.flags;
        let (mut source, mut fstype) = (String::from_utf8_lossy(&m.device).into_owned(), String::from_utf8_lossy(&m.fstype).into_owned());
        let mut dev = (0, m.id as u32);
        if let crate::mount::Source::Host(h) = &m.source
            && let Ok(host) = std::ffi::CString::new(h.clone())
        {
            let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
            if unsafe { libc::statfs(host.as_ptr(), &mut fs) } != 0 {
                continue;
            }
            if fstype.is_empty() {
                (source, fstype) = (c_field(&fs.f_mntfromname), c_field(&fs.f_fstypename));
                dev = dev_of(&host);
                flags |= host_flags(fs.f_flags);
            }
        }
        out.push(Mount { id: m.id, parent: if m.parent == 0 { 1 } else { m.parent }, root: m.root.clone(), guest, source, fstype, options: options(flags), dev });
    }
    out
}

/// A mount table field, with the octal escapes Linux uses for whitespace.
fn escape(field: &[u8]) -> String {
    let mut out = String::new();
    for &b in field {
        match b {
            b' ' | b'\t' | b'\n' | b'\\' => out.push_str(&format!("\\{b:03o}")),
            _ => out.push(b as char),
        }
    }
    out
}

/// `/proc/mounts` (`info`: false) or `/proc/self/mountinfo` (true).
pub(crate) fn mounts(p: &Process, info: bool) -> String {
    let mut out = String::new();
    for m in mount_table(p) {
        let opts = &m.options;
        let (mnt, src) = (escape(&m.guest), escape(m.source.as_bytes()));
        if info {
            let (major, minor) = m.dev;
            out.push_str(&format!("{} {} {major}:{minor} {} {mnt} {opts} - {} {src} {opts}\n", m.id, m.parent, escape(&m.root), m.fstype));
        } else {
            out.push_str(&format!("{src} {mnt} {} {opts} 0 0\n", m.fstype));
        }
    }
    out
}

/// `/proc/self/maps`, from the core's regions, split where the files mapped
/// in them begin and end, and named.
fn maps<M: GuestMemory + ?Sized>(p: &Process, mem: &M) -> Vec<u8> {
    let files = p.file_maps();
    let mut out = Vec::new();
    for r in mem.regions() {
        let flag = |bit: u64, c: char| if r.prot & bit != 0 { c } else { '-' };
        let mut line = |start: u64, end: u64, offset: u64, path: &[u8]| {
            let perms = [flag(1, 'r'), flag(2, 'w'), flag(4, 'x'), if r.shared { 's' } else { 'p' }];
            let perms: String = perms.iter().collect();
            out.extend_from_slice(format!("{start:08x}-{end:08x} {perms} {offset:08x} 00:00 0").as_bytes());
            if !path.is_empty() {
                out.extend_from_slice(b"                          ");
                out.extend_from_slice(path);
            }
            out.push(b'\n');
        };
        let mut at = r.start;
        for (start, end, path, offset) in files.within(r.start, r.end) {
            if start > at {
                line(at, start, 0, b"");
            }
            line(start, end, offset, path);
            at = end;
        }
        if at < r.end {
            line(at, r.end, 0, b"");
        }
    }
    out
}
