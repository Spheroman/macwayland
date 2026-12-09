//! The mount calls, against [`T`]'s temporary root: binds, tmpfs, read-only
//! mounts, unmounting, `pivot_root` and `chroot`, and the mount table they
//! leave in `/proc/self/mountinfo`, and the sequence bubblewrap builds its
//! container with.

use super::*;

const O_PATH: u64 = 0o10000000;
const O_WRONLY: u64 = 1;
const MNT_DETACH: u64 = 2;

impl T {
    /// A process that may mount: root in a user namespace of its own, with
    /// a mount namespace (as `unshare -Urm`).
    fn with_mounts() -> T {
        let mut t = T::new();
        t.ok(nr::UNSHARE, &[CLONE_NEWUSER | CLONE_NEWNS]);
        t
    }

    fn mount(&mut self, source: Option<&str>, target: &str, fstype: Option<&str>, flags: u64) -> i64 {
        let s = source.map_or(0, |s| self.s(s));
        let d = self.s(target);
        let f = fstype.map_or(0, |f| self.s(f));
        self.call(nr::MOUNT, &[s, d, f, flags, 0])
    }

    fn mkdir(&mut self, path: &str) {
        let p = self.s(path);
        self.ok(nr::MKDIRAT, &[FDCWD, p, 0o755]);
    }

    fn path_call(&mut self, nr: u64, path: &str) -> i64 {
        let p = self.s(path);
        self.call(nr, &[p, 0])
    }

    fn try_open(&mut self, path: &str, flags: u64) -> i64 {
        let p = self.s(path);
        self.call(nr::OPENAT, &[FDCWD, p, flags, 0o644])
    }

    fn read_whole(&mut self, path: &str) -> String {
        let fd = self.open(path, O_RDONLY);
        let s = String::from_utf8(self.read_n(fd, 1 << 16)).unwrap();
        self.ok(nr::CLOSE, &[fd]);
        s
    }

    fn umount(&mut self, path: &str, flags: u64) -> i64 {
        let p = self.s(path);
        self.call(nr::UMOUNT2, &[p, flags])
    }

    fn pivot_root(&mut self, new: &str, old: &str) -> i64 {
        let (n, o) = (self.s(new), self.s(old));
        self.call(nr::PIVOT_ROOT, &[n, o])
    }

    fn getcwd(&mut self) -> String {
        let b = self.buf(256);
        let n = self.ok(nr::GETCWD, &[b, 256]);
        String::from_utf8(self.get(b, n as usize - 1)).unwrap()
    }

    /// `/proc/self/mountinfo`'s lines as (id, parent, mount point, options).
    fn mountinfo(&mut self) -> Vec<(u64, u64, String, String)> {
        self.read_whole("/proc/self/mountinfo")
            .lines()
            .map(|l| {
                let f: Vec<&str> = l.split(' ').collect();
                (f[0].parse().unwrap(), f[1].parse().unwrap(), f[4].to_string(), f[5].to_string())
            })
            .collect()
    }
}

const BIND: u64 = 4096;
const CLONE_NEWNS: u64 = 0x20000;
const CLONE_NEWUSER: u64 = 0x1000_0000;
const REC: u64 = 16384;
const RDONLY: u64 = 1;
const REMOUNT: u64 = 32;

#[test]
fn mounts_need_a_user_namespace() {
    let mut t = T::new();
    t.mkdir("/a");
    assert_eq!(t.mount(Some("/"), "/a", None, BIND), -errno::EPERM);
    assert_eq!(t.mount(Some("tmpfs"), "/a", Some("tmpfs"), 0), -errno::EPERM);
    assert_eq!(t.umount("/proc", 0), -errno::EPERM);
    assert_eq!(t.path_call(nr::CHROOT, "/a"), -errno::EPERM);
    t.ok(nr::UNSHARE, &[CLONE_NEWUSER]);
    assert_eq!(t.mount(Some("/"), "/a", None, BIND), 0);
}

#[test]
fn bind_mounts_directories_and_files() {
    let mut t = T::with_mounts();
    let elsewhere = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(elsewhere.path().join("d/sub")).unwrap();
    std::fs::write(elsewhere.path().join("d/sub/f"), "deep").unwrap();
    std::fs::write(elsewhere.path().join("conf"), "nameserver 1.1.1.1\n").unwrap();
    // The host directory as seen through a --bind, then bound again.
    let mut fs = Filesystem::new(t.root());
    fs.bind(b"/host", elsewhere.path()).unwrap();
    t.p.fs = fs;
    t.mkdir("/a");
    assert_eq!(t.mount(Some("/host/d"), "/a", None, BIND), 0);
    assert_eq!(t.read_whole("/a/sub/f"), "deep");
    // A file onto a file; the target must exist.
    std::fs::write(t.root().join("resolv.conf"), "").unwrap();
    assert_eq!(t.mount(Some("/host/conf"), "/nope", None, BIND), -errno::ENOENT);
    assert_eq!(t.mount(Some("/host/conf"), "/resolv.conf", None, BIND), 0);
    assert_eq!(t.read_whole("/resolv.conf"), "nameserver 1.1.1.1\n");
    assert!(std::fs::read(t.root().join("resolv.conf")).unwrap().is_empty(), "the file under it is untouched");
    // Writes go to the bound file.
    let fd = t.open("/a/new", O_CREAT | O_RDWR);
    t.write_str(fd, "x");
    assert_eq!(std::fs::read(elsewhere.path().join("d/new")).unwrap(), b"x");
    // Recursive: the mount below the source comes along.
    t.mkdir("/b");
    t.mkdir("/c");
    assert_eq!(t.mount(Some("/host/d/sub"), "/b", None, BIND), 0);
    std::fs::create_dir(t.root().join("c")).ok();
    assert_eq!(t.mount(Some("/"), "/c", None, BIND), 0);
    assert_eq!(t.try_open("/c/b/f", O_RDONLY), -errno::ENOENT, "not recursive: /b's mount isn't under /c");
    assert_eq!(t.umount("/c", 0), 0);
    assert_eq!(t.mount(Some("/"), "/c", None, BIND | REC), 0);
    assert_eq!(t.read_whole("/c/b/f"), "deep");
    assert_eq!(t.read_whole("/c/proc/self/comm").is_empty(), false, "/proc came too");
    // Unmounting: not a mount point is EINVAL; one with mounts on it is
    // EBUSY unless detached, which takes them along.
    assert_eq!(t.umount("/c/b/f", 0), -errno::EINVAL);
    assert_eq!(t.umount("/c", 0), -errno::EBUSY);
    assert_eq!(t.umount("/c", MNT_DETACH), 0);
    assert_eq!(t.try_open("/c/b/f", O_RDONLY), -errno::ENOENT);
    assert_eq!(t.read_whole("/b/f"), "deep");
}

#[test]
fn tmpfs_and_read_only_mounts() {
    let mut t = T::with_mounts();
    std::fs::create_dir_all(t.root().join("usr/lib")).unwrap();
    std::fs::write(t.root().join("usr/lib/x"), "x").unwrap();
    // A tmpfs is empty, and its own.
    t.mkdir("/tmp");
    std::fs::write(t.root().join("tmp/old"), "").unwrap();
    assert_eq!(t.mount(Some("tmpfs"), "/tmp", Some("tmpfs"), 0), 0);
    assert_eq!(t.try_open("/tmp/old", O_RDONLY), -errno::ENOENT);
    let fd = t.open("/tmp/new", O_CREAT | O_RDWR);
    t.write_str(fd, "in tmpfs");
    assert!(!t.root().join("tmp/new").exists());
    assert_eq!(t.read_whole("/tmp/new"), "in tmpfs");
    assert_eq!(t.mount(None, "/tmp", Some("ext4"), 0), -errno::ENODEV);
    // A read-only bind: reading works, changing doesn't.
    assert_eq!(t.mount(Some("/usr"), "/usr", None, BIND | REC), 0);
    assert_eq!(t.mount(Some("none"), "/usr", None, BIND | REMOUNT | RDONLY), 0);
    assert_eq!(t.read_whole("/usr/lib/x"), "x");
    assert_eq!(t.try_open("/usr/lib/x", O_RDWR), -errno::EROFS);
    assert_eq!(t.try_open("/usr/lib/x", O_WRONLY | 0o1000), -errno::EROFS);
    assert_eq!(t.try_open("/usr/lib/y", O_CREAT | O_RDWR), -errno::EROFS);
    assert_eq!(t.try_open("/usr/lib/x", O_CREAT | 0o200 /* O_EXCL */ | O_WRONLY), -errno::EEXIST, "bwrap's bind targets");
    assert_eq!(t.path_call(nr::TRUNCATE, "/usr/lib/x"), -errno::EROFS);
    let (p, q) = (t.s("/usr/lib/x"), t.s("/usr/lib/z"));
    assert_eq!(t.call(nr::RENAMEAT, &[FDCWD, p, FDCWD, q]), -errno::EROFS);
    assert_eq!(t.call(nr::UNLINKAT, &[FDCWD, p, 0]), -errno::EROFS);
    assert_eq!(t.call(nr::FCHMODAT, &[FDCWD, p, 0o600]), -errno::EROFS);
    let d = t.s("/usr/new");
    assert_eq!(t.call(nr::MKDIRAT, &[FDCWD, d, 0o755]), -errno::EROFS);
    let d = t.s("/usr/lib");
    assert_eq!(t.call(nr::MKDIRAT, &[FDCWD, d, 0o755]), -errno::EEXIST, "what exists is EEXIST, as on Linux");
    let info = t.mountinfo();
    let usr = info.iter().find(|m| m.2 == "/usr").unwrap();
    assert!(usr.3.split(',').any(|o| o == "ro"), "{info:?}");
    // Remounted read-write again.
    assert_eq!(t.mount(Some("none"), "/usr", None, BIND | REMOUNT), 0);
    assert_eq!(t.try_open("/usr/lib/x", O_RDWR) >= 0, true);
    // mount_setattr, as bubblewrap 0.11 and later use: read-only, recursively.
    t.mkdir("/usr/lib/sub");
    assert_eq!(t.mount(Some("/tmp"), "/usr/lib/sub", None, BIND), 0);
    let attr = t.put(&[1u64, 0, 0, 0].map(u64::to_le_bytes).concat());
    let (e, flags) = (t.s(""), at::EMPTY_PATH | 0x8000);
    let fd = t.open("/usr", O_PATH);
    assert_eq!(t.call(nr::MOUNT_SETATTR, &[fd, e, flags, attr, 32]), 0);
    assert_eq!(t.try_open("/usr/lib/sub/new", O_CREAT | O_RDWR), -errno::EROFS);
    assert_eq!(t.try_open("/tmp/new", O_RDWR) >= 0, true, "the tmpfs itself is still writable");
}

#[test]
fn pivot_root_and_chroot() {
    let mut t = T::with_mounts();
    std::fs::create_dir_all(t.root().join("new/etc")).unwrap();
    std::fs::write(t.root().join("new/etc/os"), "new").unwrap();
    std::fs::create_dir_all(t.root().join("new/old")).unwrap();
    std::fs::write(t.root().join("marker"), "old").unwrap();
    assert_eq!(t.pivot_root("/new", "/new/old"), -errno::EINVAL, "new_root must be a mount point");
    assert_eq!(t.mount(Some("/new"), "/new", None, BIND), 0);
    let c = t.s("/new");
    t.ok(nr::CHDIR, &[c]);
    assert_eq!(t.pivot_root("/new", "/new/old"), 0);
    assert_eq!(t.getcwd(), "/");
    assert_eq!(t.read_whole("/etc/os"), "new");
    assert_eq!(t.read_whole("/old/marker"), "old");
    assert_eq!(t.read_whole("/old/proc/self/comm").is_empty(), false);
    assert_eq!(t.umount("/old", MNT_DETACH), 0);
    assert_eq!(t.try_open("/old/marker", O_RDONLY), -errno::ENOENT);
    // chroot: paths are from there on.
    std::fs::create_dir_all(t.root().join("new/jail/bin")).unwrap();
    t.mkdir("/jail/proc");
    assert_eq!(t.mount(Some("proc"), "/jail/proc", Some("proc"), 0), 0);
    assert_eq!(t.path_call(nr::CHROOT, "/jail"), 0);
    assert_eq!(t.stat_mode("/bin", 0) & 0o170000, 0o040000);
    assert_eq!(t.try_open("/etc/os", O_RDONLY), -errno::ENOENT);
    // /proc/self/root is the root, as pressure-vessel opens it.
    assert_eq!(t.readlink("/proc/self/root"), b"/");
    let fd = t.open("/proc/self/root", O_DIRECTORY);
    let bin = t.s("bin");
    let b = t.buf(128);
    t.ok(nr::NEWFSTATAT, &[fd, bin, b, 0]);
}

/// What bubblewrap 0.13 does (bubblewrap.c, `main` and `setup_newroot`)
/// for `bwrap --ro-bind /usr /usr --bind /etc/resolv.conf /etc/resolv.conf
/// --proc /proc --dev /dev --tmpfs /tmp`: a tmpfs as the new root, a pivot
/// into it, mounts made through `/proc/self/fd/N`, read-only remounts found
/// through mountinfo, and the second pivot with `pivot_root(".", ".")`.
#[test]
fn a_bubblewrap_container() {
    let mut t = T::with_mounts();
    std::fs::create_dir_all(t.root().join("usr/lib")).unwrap();
    std::fs::write(t.root().join("usr/lib/libc.so"), "libc").unwrap();
    std::fs::create_dir_all(t.root().join("etc")).unwrap();
    std::fs::write(t.root().join("etc/resolv.conf"), "nameserver 9.9.9.9\n").unwrap();
    std::fs::write(t.root().join("etc/secret"), "").unwrap();
    std::fs::create_dir(t.root().join("tmp")).unwrap();
    const SLAVE: u64 = 1 << 19;
    const PRIVATE: u64 = 1 << 18;
    const NOSUID: u64 = 2;
    const NODEV: u64 = 4;
    const SILENT: u64 = 32768;
    const MGC_VAL: u64 = 0xc0ed_0000;
    let proc_fd = t.open("/proc", O_PATH);
    assert_eq!(t.mount(None, "/", None, SILENT | SLAVE | REC), 0);
    assert_eq!(t.mount(Some("tmpfs"), "/tmp", Some("tmpfs"), NODEV | NOSUID), 0);
    let tmp = t.s("/tmp");
    t.ok(nr::CHDIR, &[tmp]);
    t.mkdir("newroot");
    assert_eq!(t.mount(Some("newroot"), "newroot", None, MGC_VAL | SILENT | BIND | REC), 0);
    t.mkdir("oldroot");
    assert_eq!(t.pivot_root("/tmp", "oldroot"), 0);
    let root = t.s("/");
    t.ok(nr::CHDIR, &[root]);
    t.mkdir("proc");
    assert_eq!(t.mount(Some("oldroot/proc"), "proc", None, SILENT | BIND | REC), 0);
    // An fd-based bind (bind-mount.c), and the read-only remount bwrap
    // falls back to without mount_setattr: the mount found in mountinfo.
    let bind_fds = |t: &mut T, src: &str, dest: &str, flags: u64| {
        let (s, d) = (t.open(src, O_PATH), t.open(dest, O_PATH));
        let (sp, dp) = (format!("/proc/self/fd/{s}"), format!("/proc/self/fd/{d}"));
        assert_eq!(t.mount(Some(&sp), &dp, None, SILENT | BIND | REC), 0, "{src} on {dest}");
        let resolved = String::from_utf8(t.readlink(&dp)).unwrap();
        assert_eq!(resolved, dest);
        let info = t.mountinfo();
        let m = info.iter().rev().find(|m| m.2 == resolved).unwrap_or_else(|| panic!("{resolved} in {info:?}"));
        assert!(!m.3.split(',').any(|o| o == "ro"));
        assert_eq!(t.mount(Some("none"), &resolved, None, SILENT | BIND | REMOUNT | flags), 0);
        t.ok(nr::CLOSE, &[s]);
        t.ok(nr::CLOSE, &[d]);
    };
    t.mkdir("/newroot/usr");
    bind_fds(&mut t, "/oldroot/usr", "/newroot/usr", RDONLY | NOSUID | NODEV);
    t.mkdir("/newroot/etc");
    let fd = t.open("/newroot/etc/resolv.conf", O_CREAT | O_RDWR);
    t.ok(nr::CLOSE, &[fd]);
    bind_fds(&mut t, "/oldroot/etc/resolv.conf", "/newroot/etc/resolv.conf", NOSUID | NODEV);
    // --proc /proc
    t.mkdir("/newroot/proc");
    let fd = t.open("/newroot/proc", O_PATH);
    assert_eq!(t.mount(Some("proc"), &format!("/proc/self/fd/{fd}"), Some("proc"), NOSUID | NODEV | 8), 0);
    // It covers /proc/sys and the like read-only where they're writable;
    // here there are none.
    let sys = t.s("sys");
    assert_eq!(t.call(nr::FACCESSAT, &[fd, sys, 2]), -errno::ENOENT);
    // A directory in it is named where it's mounted.
    let me = t.s("self");
    let fd2 = t.ok(nr::OPENAT, &[fd, me, O_PATH, 0]);
    assert_eq!(String::from_utf8(t.readlink(&format!("/proc/self/fd/{fd2}"))).unwrap(), "/newroot/proc/self");
    // --dev /dev
    t.mkdir("/newroot/dev");
    assert_eq!(t.mount(Some("tmpfs"), "/newroot/dev", Some("tmpfs"), NOSUID | NODEV), 0);
    let fd = t.open("/newroot/dev/null", O_CREAT | O_RDWR);
    t.ok(nr::CLOSE, &[fd]);
    bind_fds(&mut t, "/oldroot/dev/null", "/newroot/dev/null", NOSUID);
    t.mkdir("/newroot/dev/pts");
    t.mkdir("/newroot/dev/shm");
    assert_eq!(t.mount(Some("devpts"), "/newroot/dev/pts", Some("devpts"), NOSUID | 8), 0);
    let (target, link) = (t.s("pts/ptmx"), t.s("/newroot/dev/ptmx"));
    t.ok(nr::SYMLINKAT, &[target, FDCWD, link]);
    // --tmpfs /tmp
    t.mkdir("/newroot/tmp");
    assert_eq!(t.mount(Some("tmpfs"), "/newroot/tmp", Some("tmpfs"), NOSUID | NODEV), 0);
    // Every mount's parent is one listed (or the root's, 1).
    let info = t.mountinfo();
    for m in &info {
        assert!(m.1 == 1 || info.iter().any(|n| n.0 == m.1), "{m:?} in {info:?}");
    }
    // The old root goes, then the second pivot.
    assert_eq!(t.mount(Some("oldroot"), "oldroot", None, SILENT | REC | PRIVATE), 0);
    assert_eq!(t.umount("oldroot", MNT_DETACH), 0);
    let old_root = t.open("/", O_DIRECTORY | O_RDONLY);
    let newroot = t.s("/newroot");
    t.ok(nr::CHDIR, &[newroot]);
    assert_eq!(t.pivot_root(".", "."), 0);
    t.ok(nr::FCHDIR, &[old_root]);
    assert_eq!(t.umount(".", MNT_DETACH), 0);
    t.ok(nr::CHDIR, &[root]);
    // The container.
    assert_eq!(t.getcwd(), "/");
    assert_eq!(t.read_whole("/usr/lib/libc.so"), "libc");
    assert_eq!(t.try_open("/usr/lib/libc.so", O_RDWR), -errno::EROFS);
    assert_eq!(t.read_whole("/etc/resolv.conf"), "nameserver 9.9.9.9\n");
    assert_eq!(t.try_open("/etc/secret", O_RDONLY), -errno::ENOENT);
    assert_eq!(t.try_open("/newroot", O_RDONLY), -errno::ENOENT);
    assert_eq!(t.try_open("/oldroot", O_RDONLY), -errno::ENOENT);
    let fd = t.open("/dev/null", O_RDWR);
    t.write_str(fd, "gone");
    assert_eq!(t.stat_mode("/dev/ptmx", 0) & 0o170000, 0o020000, "the host's ptmx, through the devpts");
    let fd = t.open("/tmp/scratch", O_CREAT | O_RDWR);
    t.write_str(fd, "s");
    assert!(!t.root().join("tmp/scratch").exists());
    let info = t.mountinfo();
    let points: Vec<&str> = info.iter().map(|m| m.2.as_str()).collect();
    assert_eq!(points, ["/", "/usr", "/etc/resolv.conf", "/proc", "/dev", "/dev/null", "/dev/pts", "/tmp"], "{info:?}");
    for m in &info {
        assert!(m.1 == 1 || info.iter().any(|n| n.0 == m.1), "{m:?} in {info:?}");
    }
    let _ = proc_fd;
}

/// The host directory of the tmpfs mounted at `point`.
fn tmpfs_dir(t: &T, point: &str) -> std::path::PathBuf {
    let table = t.p.fs.mounts();
    let m = table.mounts.iter().rev().find(|m| m.point == point.as_bytes()).unwrap();
    let crate::mount::Source::Host(h) = &m.source else { panic!("{m:?}") };
    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(h))
}

/// A tmpfs's directory goes once no mount table shows it: on `umount2`,
/// or as the last process (here, a table copied as a fork copies it)
/// that has it mounted goes; not while another host holds it.
#[test]
fn a_tmpfs_goes_with_its_last_mount() {
    let mut t = T::with_mounts();
    t.mkdir("/tmp");
    assert_eq!(t.mount(Some("tmpfs"), "/tmp", Some("tmpfs"), 0), 0);
    let fd = t.open("/tmp/f", O_CREAT | O_RDWR);
    t.ok(nr::CLOSE, &[fd]);
    let dir = tmpfs_dir(&t, "/tmp");
    let ref_file = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&[dir.as_os_str().as_bytes(), b".ref"].concat()));
    assert!(dir.join("f").exists() && ref_file.exists());
    assert_eq!(t.umount("/tmp", 0), 0);
    assert!(!dir.exists() && !ref_file.exists(), "{dir:?}");
    // A new directory no table came to show (its mount failed) goes.
    let made = t.p.fs.new_tmpfs(t.p.pid, 0).unwrap();
    let unmounted = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(made.path()));
    assert!(unmounted.is_dir());
    drop(made);
    assert!(!unmounted.exists());
    // A copy of the table keeps it, as a forked child does.
    assert_eq!(t.mount(Some("tmpfs"), "/tmp", Some("tmpfs"), 0), 0);
    let dir = tmpfs_dir(&t, "/tmp");
    let mut e = crate::wire::Encoder::default();
    t.p.fs.encode(&mut e);
    let copy = Filesystem::decode(&mut crate::wire::Decoder(&e.0)).unwrap();
    assert_eq!(t.umount("/tmp", 0), 0);
    assert!(dir.exists());
    drop(copy);
    assert!(!dir.exists());
    // Another host's lock keeps it (that host removes it, or a later
    // host's sweep does).
    assert_eq!(t.mount(Some("tmpfs"), "/tmp", Some("tmpfs"), 0), 0);
    let dir = tmpfs_dir(&t, "/tmp");
    let ref_path = std::ffi::CString::new([dir.as_os_str().as_bytes(), b".ref"].concat()).unwrap();
    let other = unsafe { libc::open(ref_path.as_ptr(), libc::O_RDONLY | libc::O_SHLOCK | libc::O_NONBLOCK) };
    assert!(other >= 0);
    drop(t);
    assert!(dir.exists());
    unsafe { libc::close(other) };
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(std::ffi::OsStr::from_bytes(ref_path.as_bytes()));
}

/// Mounts below a mount of an emulated tree are reached: a read-only bind
/// of a `/proc/sys` file over itself (as bubblewrap makes `/proc/sys`'s),
/// a file bound onto a device's name in `/dev`.
#[test]
fn mounts_inside_proc_and_dev() {
    let mut t = T::with_mounts();
    let max = "/proc/sys/user/max_user_namespaces";
    assert!(t.try_open(max, O_RDWR) >= 0);
    assert_eq!(t.mount(Some(max), max, None, BIND | REC), 0);
    assert_eq!(t.mount(Some("none"), max, None, BIND | REMOUNT | RDONLY), 0);
    assert_eq!(t.read_whole(max), "15000\n");
    assert_eq!(t.try_open(max, O_RDWR), -errno::EROFS);
    assert!(t.try_open("/proc/self/comm", O_RDONLY) >= 0, "the rest of /proc is as it was");
    // Under a proc mounted elsewhere too.
    t.mkdir("/p");
    assert_eq!(t.mount(Some("proc"), "/p", Some("proc"), 0), 0);
    let max = "/p/sys/user/max_user_namespaces";
    assert_eq!(t.mount(Some(max), max, None, BIND), 0);
    assert_eq!(t.mount(Some("none"), max, None, BIND | REMOUNT | RDONLY), 0);
    assert_eq!(t.try_open(max, O_RDWR), -errno::EROFS);
    // A root file on /dev/null.
    std::fs::write(t.root().join("f"), "not null").unwrap();
    assert_eq!(t.mount(Some("/f"), "/dev/null", None, BIND), 0);
    assert_eq!(t.read_whole("/dev/null"), "not null");
    assert_eq!(t.mount(Some("none"), "/dev/null", None, BIND | REMOUNT | RDONLY), 0);
    assert_eq!(t.try_open("/dev/null", O_RDWR), -errno::EROFS);
    assert_eq!(t.umount("/dev/null", 0), 0);
    assert_eq!(t.read_whole("/dev/null"), "");
}

/// A uid map written through a `/proc` mounted somewhere else is taken.
#[test]
fn uid_map_through_another_proc() {
    let mut t = T::with_mounts();
    t.mkdir("/p");
    assert_eq!(t.mount(Some("proc"), "/p", Some("proc"), 0), 0);
    let uid = unsafe { libc::getuid() };
    let map = format!("0 {uid} 1\n");
    let fd = t.open(&format!("/p/{}/uid_map", t.p.pid), O_RDWR);
    let b = t.put(map.as_bytes());
    assert_eq!(t.call(nr::WRITE, &[fd, b, map.len() as u64]), map.len() as i64);
    assert_eq!(t.call(nr::GETUID, &[]), 0);
    let b = t.put(map.as_bytes());
    assert_eq!(t.call(nr::PWRITE64, &[fd, b, map.len() as u64, 0]), -errno::EPERM, "once only");
}

/// A new user namespace is had only by a process of one thread, as on
/// Linux (CLONE_NEWUSER takes CLONE_THREAD with it).
#[test]
fn a_user_namespace_needs_a_single_thread() {
    let mut t = T::new();
    let mut other = Thread::main(&t.p);
    other.tid += 1;
    t.p.register_thread(&t.th, Box::new(|| {}));
    t.p.register_thread(&other, Box::new(|| {}));
    assert_eq!(t.call(nr::UNSHARE, &[CLONE_NEWUSER]), -errno::EINVAL);
    t.p.unregister_thread(other.tid);
    assert_eq!(t.call(nr::UNSHARE, &[CLONE_NEWUSER]), 0);
}
