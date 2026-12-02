"""elf_check.py: does every program of a root filesystem start there?

Read by the image build (scripts/lib/image-common.sh), never on the image.
It reads the ELF files themselves (64-bit, little-endian: both of the
image's architectures), so it needs neither the build's readelf nor the
build host's loader, and it resolves every path inside the tree, never on
the build host.

  python3 -I elf_check.py tree <target dir> <x86_64|aarch64>
      Every regular file of the tree that is an ELF program or library,
      firmware and kernel modules apart, is held to four rules: its machine
      is the image's; its interpreter is in the tree and is the one
      /bin/busybox names; each library it NEEDs is found in its RUNPATH (or
      RPATH), /lib64, /lib, /usr/lib64 or /usr/lib of the tree; and each
      version it needs of a library that defines versions is defined there
      (a weak need excepted). Exit 1, with one line a refusal, when any
      rule fails.

  python3 -I elf_check.py static <file> <x86_64|aarch64>
      The file is a program of the image's machine that starts with no
      loader and no library: no interpreter and nothing NEEDed (a static
      PIE keeps a dynamic section of its own and passes).
"""
import mmap
import os
import struct
import sys

MACHINES = {"x86_64": 62, "aarch64": 183}
MACHINE_NAMES = {62: "x86-64", 183: "AArch64", 3: "i386", 40: "ARM", 243: "RISC-V"}
ET_REL, ET_EXEC, ET_DYN, ET_CORE = 1, 2, 3, 4
PT_LOAD, PT_DYNAMIC, PT_INTERP = 1, 2, 3
DT_NULL, DT_NEEDED, DT_STRTAB, DT_STRSZ, DT_RPATH, DT_RUNPATH = 0, 1, 5, 10, 15, 29
DT_VERDEF, DT_VERDEFNUM, DT_VERNEED, DT_VERNEEDNUM = 0x6FFFFFFC, 0x6FFFFFFD, 0x6FFFFFFE, 0x6FFFFFFF
VER_FLG_BASE, VER_FLG_WEAK = 0x1, 0x2
# Not programs: firmware carries blobs for other processors, modules are the
# kernel's to load.
PASSED_OVER = ("lib/firmware", "usr/lib/firmware", "lib/modules", "usr/lib/modules")
DEFAULT_DIRS = ("/lib64", "/lib", "/usr/lib64", "/usr/lib")


class NotElf(Exception):
    pass


class Elf:
    """The parts of an ELF file the loader reads first."""

    def __init__(self, path):
        with open(path, "rb") as f:
            if f.read(4) != b"\x7fELF":
                raise NotElf()
            self.data = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
        d = self.data
        if len(d) < 64 or d[4] != 2 or d[5] != 1:
            raise ValueError("not a 64-bit little-endian ELF file")
        (self.type, self.machine) = struct.unpack_from("<HH", d, 16)
        (phoff,) = struct.unpack_from("<Q", d, 32)
        (phentsize, phnum) = struct.unpack_from("<HH", d, 54)
        self.loads, self.interp, self.dynamic = [], None, None
        self.needed, self.runpath, self.rpath = [], None, None
        self.verneed, self.verdef = [], None
        if self.type in (ET_REL, ET_CORE):
            return
        if phnum and (phentsize < 56 or phoff + phnum * phentsize > len(d)):
            raise ValueError("its program headers run past its end")
        for i in range(phnum):
            p_type, _flags, offset, vaddr, _paddr, filesz = struct.unpack_from("<IIQQQQ", d, phoff + i * phentsize)
            if p_type == PT_LOAD:
                self.loads.append((vaddr, filesz, offset))
            elif p_type == PT_INTERP:
                self.interp = self.cstr(offset)
            elif p_type == PT_DYNAMIC:
                self.dynamic = (offset, filesz)
        if self.dynamic:
            self._read_dynamic()

    def cstr(self, offset):
        end = self.data.find(b"\0", offset)
        if offset >= len(self.data) or end < 0:
            raise ValueError("a string runs past its end")
        return self.data[offset:end].decode("utf-8", "replace")

    def offset_of(self, vaddr):
        for start, size, offset in self.loads:
            if start <= vaddr < start + size:
                return vaddr - start + offset
        raise ValueError(f"address {vaddr:#x} is in no loaded segment")

    def _read_dynamic(self):
        offset, size = self.dynamic
        entries = []
        for at in range(offset, min(offset + size, len(self.data) - 15), 16):
            tag, val = struct.unpack_from("<qQ", self.data, at)
            if tag == DT_NULL:
                break
            entries.append((tag, val))
        tags = {}
        for tag, val in entries:
            tags.setdefault(tag, val)
        if DT_STRTAB not in tags:
            return
        strtab = self.offset_of(tags[DT_STRTAB])
        name = lambda v: self.cstr(strtab + v)
        for tag, val in entries:
            if tag == DT_NEEDED:
                self.needed.append(name(val))
            elif tag == DT_RUNPATH:
                self.runpath = name(val)
            elif tag == DT_RPATH:
                self.rpath = name(val)
        if DT_VERNEED in tags:
            at = self.offset_of(tags[DT_VERNEED])
            for _ in range(tags.get(DT_VERNEEDNUM, 0)):
                _version, cnt, vn_file, vn_aux, vn_next = struct.unpack_from("<HHIII", self.data, at)
                aux = at + vn_aux
                for _ in range(cnt):
                    _hash, flags, _other, vna_name, vna_next = struct.unpack_from("<IHHII", self.data, aux)
                    self.verneed.append((name(vn_file), name(vna_name), bool(flags & VER_FLG_WEAK)))
                    aux += vna_next
                if not vn_next:
                    break
                at += vn_next
        if DT_VERDEF in tags:
            self.verdef = set()
            at = self.offset_of(tags[DT_VERDEF])
            for _ in range(tags.get(DT_VERDEFNUM, 0)):
                _version, flags, _ndx, cnt, _hash, vd_aux, vd_next = struct.unpack_from("<HHHHIII", self.data, at)
                if cnt and not flags & VER_FLG_BASE:
                    (vda_name,) = struct.unpack_from("<I", self.data, at + vd_aux)
                    self.verdef.add(name(vda_name))
                if not vd_next:
                    break
                at += vd_next


def resolve(tree, path, limit=40):
    """The real file an absolute path of the image names, inside the tree:
    every link is followed there (an absolute target is the tree's), never
    on the build host. None when it is not there."""
    parts = [p for p in path.split("/") if p]
    real = []
    while parts:
        if limit == 0:
            return None
        part = parts.pop(0)
        if part == ".":
            continue
        if part == "..":
            if real:
                real.pop()
            continue
        here = os.path.join(tree, *real, part)
        if os.path.islink(here):
            limit -= 1
            target = os.readlink(here)
            if target.startswith("/"):
                real = []
            parts = [p for p in target.split("/") if p] + parts
            continue
        if not os.path.lexists(here):
            return None
        real.append(part)
    full = os.path.join(tree, *real)
    return full if os.path.isfile(full) else None


def search_dirs(elf, image_path):
    origin = os.path.dirname(image_path)
    listed = elf.runpath if elf.runpath is not None else elf.rpath
    dirs = []
    for d in (listed.split(":") if listed else []):
        d = d.replace("${ORIGIN}", origin).replace("$ORIGIN", origin)
        if d.startswith("/"):
            dirs.append(d)
    return dirs + list(DEFAULT_DIRS)


def find_library(tree, name, dirs):
    if "/" in name:
        return resolve(tree, name if name.startswith("/") else "/" + name)
    for d in dirs:
        found = resolve(tree, os.path.join(d, name))
        if found:
            return found
    return None


def read(path, cache):
    if path not in cache:
        try:
            cache[path] = Elf(path)
        except NotElf:
            cache[path] = None
        except (OSError, ValueError, struct.error) as e:
            cache[path] = e
    return cache[path]


def check_tree(tree, arch):
    want = MACHINES[arch]
    cache, refusals, programs, libraries = {}, [], 0, 0
    busybox = resolve(tree, "/bin/busybox")
    busybox_elf = read(busybox, cache) if busybox else None
    loader = None
    if isinstance(busybox_elf, Elf) and busybox_elf.interp:
        loader = resolve(tree, busybox_elf.interp)
    for top, dirs, files in os.walk(tree):
        rel_top = os.path.relpath(top, tree)
        if rel_top != "." and any(rel_top == p or rel_top.startswith(p + "/") for p in PASSED_OVER):
            dirs[:] = []
            continue
        dirs.sort()
        for name in sorted(files):
            full = os.path.join(top, name)
            if os.path.islink(full) or not os.path.isfile(full):
                continue
            image_path = "/" + os.path.relpath(full, tree)
            elf = read(full, cache)
            if elf is None:
                continue
            if isinstance(elf, Exception):
                refusals.append(f"{image_path}: cannot be read as an ELF file: {elf}")
                continue
            if elf.type in (ET_REL, ET_CORE):
                continue
            if elf.machine != want:
                got = MACHINE_NAMES.get(elf.machine, f"machine {elf.machine}")
                refusals.append(f"{image_path}: built for {got}, not for the image's {MACHINE_NAMES[want]}")
                continue
            if elf.interp:
                programs += 1
                real = resolve(tree, elf.interp)
                if real is None:
                    refusals.append(f"{image_path}: its interpreter {elf.interp} is not in the tree")
                elif loader and real != loader:
                    refusals.append(f"{image_path}: its interpreter {elf.interp} is not the image's loader (/bin/busybox's)")
            elif elf.type == ET_DYN:
                libraries += 1
            dirs_for = search_dirs(elf, image_path)
            found = {}
            for lib in elf.needed:
                at = find_library(tree, lib, dirs_for)
                if at is None:
                    refusals.append(f"{image_path}: needs {lib}, which is in none of {', '.join(dirs_for)} in the tree")
                found[lib] = at
            for lib, version, weak in elf.verneed:
                at = found.get(lib) or find_library(tree, lib, dirs_for)
                if at is None or weak:
                    continue
                provider = read(at, cache)
                if not isinstance(provider, Elf) or provider.verdef is None:
                    continue
                if version not in provider.verdef:
                    refusals.append(f"{image_path}: needs {version} of {lib}, which the tree's {lib} does not define")
    return refusals, programs, libraries


def check_static(path, arch):
    try:
        elf = Elf(path)
    except NotElf:
        return f"{path} is not an ELF file"
    except (OSError, ValueError, struct.error) as e:
        return f"{path} cannot be read as an ELF file: {e}"
    if elf.machine != MACHINES[arch]:
        return f"{path} is built for {MACHINE_NAMES.get(elf.machine, elf.machine)}, not for {MACHINE_NAMES[MACHINES[arch]]}"
    if elf.type not in (ET_EXEC, ET_DYN):
        return f"{path} is no program"
    if elf.interp:
        return f"{path} names the interpreter {elf.interp}: it is not static, and the initramfs has no loader"
    if elf.needed:
        return f"{path} needs {', '.join(elf.needed)}: it is not static, and the initramfs has no library"
    return None


def main(argv):
    if len(argv) != 4 or argv[1] not in ("tree", "static") or argv[3] not in MACHINES:
        print(__doc__, file=sys.stderr)
        return 2
    if argv[1] == "static":
        why = check_static(argv[2], argv[3])
        if why:
            print(why)
            return 1
        print(f"{argv[2]}: static")
        return 0
    refusals, programs, libraries = check_tree(argv[2], argv[3])
    for line in refusals:
        print(line)
    if refusals:
        return 1
    print(f"every program starts: {programs} programs and {libraries} libraries read, each with its loader, its libraries and their versions in the tree")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
