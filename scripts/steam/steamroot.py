"""Helpers for scripts/steam/setup.sh (docs/steam.md). Run with python3 -I.

  steamroot.py fixpaths DIR
      Steam's packages are zips whose paths use backslashes; make them
      directories, as Steam's bootstrapper does.
  steamroot.py mtree MTREE.gz FILES DEST
      Build DEST (a /usr) from a Steam Runtime depot: FILES holds its files,
      deduplicated (some by content hash, `contents=`), and the mtree lists
      the layout: directories, files with their modes, and symlinks (none
      of which the depot ships). pressure-vessel does the same.
  steamroot.py ldcache LDSO
      Make a copy of nixpkgs' dynamic loader read /etc/ld.so.cache, as a
      distribution's does (Nix's reads one in its own store path, so it
      finds nothing outside LD_LIBRARY_PATH): the path is a string in it,
      ended early.
  steamroot.py closure [--copy] OUTDIR LIB...
      Symlink into OUTDIR every shared library the LIBs need, recursively
      through each one's RUNPATH (glibc's own aside): what a Nix-built GL
      driver needs ahead of the runtime's older copies. --copy copies them
      instead (for a root that must stand alone: pressure-vessel's graphics
      provider, where /nix isn't there).
  steamroot.py runpath PATH FILE...
      Set each ELF FILE's RUNPATH (or RPATH) to PATH, in place: PATH is
      written over the old one (Nix's, of store paths), so it must be no
      longer (a file whose RUNPATH is shorter is left as it is).
  steamroot.py private DIR KEEP...
      Rename the libraries in DIR, but the KEEP ones, "lib..." to
      "mwl...", in their file names, SONAMEs and every reference among them
      (NEEDED, version needs), in place: a private copy that a process
      holding a library of the same name already (an older one, missing
      symbols) doesn't take for it.
"""
import gzip
import os
import re
import shutil
import subprocess
import sys


def fixpaths(root):
    def merge(src, dst):
        if os.path.isdir(src) and not os.path.islink(src):
            os.makedirs(dst, exist_ok=True)
            for n in os.listdir(src):
                merge(os.path.join(src, n), os.path.join(dst, n))
            os.rmdir(src)
        else:
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            os.replace(src, dst)

    changed = True
    while changed:
        changed = False
        for dirpath, dirnames, filenames in os.walk(root):
            for n in dirnames + filenames:
                if "\\" in n:
                    merge(os.path.join(dirpath, n), os.path.join(dirpath, *n.split("\\")))
                    changed = True
            if changed:
                break


def unescape(s):
    raw = re.sub(rb"\\([0-7]{3})", lambda m: bytes([int(m.group(1), 8)]), s.encode("latin-1"))
    return raw.decode("utf-8", "surrogateescape")


def mtree(mtree_path, files, dest):
    counts = {"dir": 0, "file": 0, "link": 0}
    os.makedirs(dest, exist_ok=True)
    for line in gzip.open(mtree_path, "rt", encoding="latin-1"):
        line = line.rstrip("\n")
        if not line or line.startswith("#"):
            continue
        parts = line.split(" ")
        path = unescape(parts[0])
        kv = dict(p.split("=", 1) for p in parts[1:] if "=" in p)
        kind = kv.get("type")
        out = os.path.join(dest, path)
        if kind == "dir":
            os.makedirs(out, exist_ok=True)
        elif kind == "link":
            os.makedirs(os.path.dirname(out), exist_ok=True)
            if os.path.lexists(out):
                os.remove(out)
            os.symlink(unescape(kv["link"]), out)
        elif kind == "file":
            src = os.path.join(files, unescape(kv["contents"]) if "contents" in kv else path)
            os.makedirs(os.path.dirname(out), exist_ok=True)
            if os.path.lexists(out):
                os.remove(out)
            if os.path.exists(src):
                shutil.copyfile(src, out)
            elif kv.get("size") == "0":
                open(out, "w").close()
            else:
                sys.exit(f"mtree: {path} is missing from the depot")
            os.chmod(out, int(kv.get("mode", "644"), 8))
        else:
            continue
        counts[kind] += 1
    print(f"{dest}: {counts['dir']} directories, {counts['file']} files, {counts['link']} links")


GLIBC = {"libc.so.6", "libm.so.6", "libdl.so.2", "libpthread.so.0", "librt.so.1", "ld-linux-aarch64.so.1", "ld-linux-x86-64.so.2",
         "libresolv.so.2", "libutil.so.1", "libanl.so.1", "libmvec.so.1"}


def dynamic(path):
    """NEEDED entries and RUNPATH directories of an ELF file (macOS objdump reads ELF)."""
    text = subprocess.run(["objdump", "-p", path], capture_output=True, text=True).stdout
    fields = [line.split() for line in text.splitlines()]
    needed = [f[1] for f in fields if len(f) > 1 and f[0] == "NEEDED"]
    paths = [f[1] for f in fields if len(f) > 1 and f[0] in ("RUNPATH", "RPATH")]
    dirs = [d.replace("$ORIGIN", os.path.dirname(path)) for p in paths for d in p.split(":")]
    return needed, dirs


def closure(out, libs, copy=False):
    found = {}
    todo = [os.path.realpath(lib) for lib in libs]
    while todo:
        path = todo.pop()
        needed, dirs = dynamic(path)
        for name in needed:
            if name in GLIBC or name in found:
                continue
            for d in dirs:
                candidate = os.path.join(d, name)
                if os.path.exists(candidate):
                    found[name] = candidate
                    todo.append(os.path.realpath(candidate))
                    break
            else:
                print(f"closure: {name} (for {path}) not found", file=sys.stderr)
    os.makedirs(out, exist_ok=True)
    for name, target in sorted(found.items()):
        link = os.path.join(out, name)
        if os.path.lexists(link):
            os.remove(link)
        if copy:
            shutil.copyfile(target, link)
            os.chmod(link, 0o755)
        else:
            os.symlink(target, link)
    print(f"{out}: {len(found)} libraries")


def runpath(new, files):
    import struct
    for f in files:
        data = bytearray(open(f, "rb").read())
        if data[:4] != b"\x7fELF" or data[4] != 2:
            sys.exit(f"runpath: {f} is not a 64-bit ELF file")
        phoff, = struct.unpack_from("<Q", data, 32)
        phentsize, phnum = struct.unpack_from("<HH", data, 54)
        phdrs = [struct.unpack_from("<IIQQQQQQ", data, phoff + i * phentsize) for i in range(phnum)]
        loads = [ph for ph in phdrs if ph[0] == 1]
        dyn = next((ph for ph in phdrs if ph[0] == 2), None)
        if dyn is None:
            sys.exit(f"runpath: {f} has no dynamic section")

        def offset(vaddr):
            for _, _, off, va, _, filesz, _, _ in loads:
                if va <= vaddr < va + filesz:
                    return off + vaddr - va
            sys.exit(f"runpath: {f}: address {vaddr:#x} is in no segment")

        entries = {}
        for at in range(dyn[2], dyn[2] + dyn[5], 16):
            tag, val = struct.unpack_from("<qQ", data, at)
            if tag == 0:
                break
            entries.setdefault(tag, val)
        strtab = entries.get(5)
        name = entries.get(29, entries.get(15))  # DT_RUNPATH, else DT_RPATH
        if strtab is None or name is None:
            print(f"runpath: {f}: none to set", file=sys.stderr)
            continue
        start = offset(strtab) + name
        end = data.index(b"\0", start)
        if len(new) > end - start:
            # (libgcc_s's names only glibc's directory, which it needn't.)
            print(f"runpath: {f}: {new} is longer than its RUNPATH; left as it is", file=sys.stderr)
            continue
        data[start:end] = new.encode() + b"\0" * (end - start - len(new))
        mode = os.stat(f).st_mode
        os.chmod(f, mode | 0o200)
        open(f, "wb").write(data)
        os.chmod(f, mode)


def private(d, keep):
    import struct
    files = [f for f in os.listdir(d) if ".so" in f and not os.path.islink(os.path.join(d, f))]
    rename = {f: "mwl" + f[3:] for f in files if f.startswith("lib") and f not in keep}
    for f in files:
        path = os.path.join(d, f)
        data = bytearray(open(path, "rb").read())
        phoff, = struct.unpack_from("<Q", data, 32)
        phentsize, phnum = struct.unpack_from("<HH", data, 54)
        phdrs = [struct.unpack_from("<IIQQQQQQ", data, phoff + i * phentsize) for i in range(phnum)]
        dyn = next(ph for ph in phdrs if ph[0] == 2)
        entries = {}
        for at in range(dyn[2], dyn[2] + dyn[5], 16):
            tag, val = struct.unpack_from("<qQ", data, at)
            if tag == 0:
                break
            entries.setdefault(tag, val)
        strtab = next(off + entries[5] - va for t, _, off, va, _, fs, _, _ in phdrs
                      if t == 1 and va <= entries[5] < va + fs)
        end = strtab + entries[10]  # DT_STRSZ
        at = strtab
        while at < end:
            nul = data.index(b"\0", at)
            name = data[at:nul].decode("latin-1")
            if name in rename:
                data[at:nul] = rename[name].encode()
            at = nul + 1
        mode = os.stat(path).st_mode
        os.chmod(path, mode | 0o200)
        open(path, "wb").write(data)
        os.chmod(path, mode)
    for old, new in rename.items():
        os.rename(os.path.join(d, old), os.path.join(d, new))
    print(f"{d}: {len(rename)} libraries renamed")


def ldcache(ldso):
    data = bytearray(open(ldso, "rb").read())
    found = re.search(rb"/nix/store/[^\0]*/etc/ld\.so\.cache\0", data)
    if not found:
        if b"/etc/ld.so.cache\0" in data:
            return
        sys.exit(f"ldcache: no Nix ld.so.cache path in {ldso}")
    new = b"/etc/ld.so.cache"
    start, end = found.span()
    data[start:end] = new + b"\0" * (end - start - len(new))
    os.chmod(ldso, 0o755)
    open(ldso, "wb").write(data)


if __name__ == "__main__":
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "fixpaths":
        fixpaths(*args)
    elif cmd == "mtree":
        mtree(*args)
    elif cmd == "ldcache":
        ldcache(*args)
    elif cmd == "closure":
        copy = args[0] == "--copy"
        if copy:
            args = args[1:]
        closure(args[0], args[1:], copy)
    elif cmd == "private":
        private(args[0], set(args[1:]))
    elif cmd == "runpath":
        runpath(args[0], args[1:])
    else:
        sys.exit(__doc__)
