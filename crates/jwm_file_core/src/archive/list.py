"""JWM Files read-only archive inspector. stdin is the pinned archive."""
import os
import resource
import sys

# Limit allocations in archive metadata parsers as well as codec dictionaries.
memory = 512 * 1024 * 1024
soft, hard = resource.getrlimit(resource.RLIMIT_AS)
limits = [value for value in (soft, hard, memory) if value != resource.RLIM_INFINITY]
resource.setrlimit(resource.RLIMIT_AS, (min(limits), hard))

import bz2
import contextlib
import gzip
import lzma
import signal
import stat
import tarfile
import zipfile

MAX_SCAN = 100_000
MAX_LIST = 500
TIMEOUT_SECONDS = 60


def sanitize_name(name):
    out = []
    for ch in name:
        code = ord(ch)
        if ch == "\\":
            out.append("\\\\")
        elif ch == "\t":
            out.append("\\t")
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif code < 0x20 or code == 0x7F:
            out.append(f"\\x{code:02x}")
        else:
            out.append(ch)
    return "".join(out)


def list_zip(source):
    entries = []
    total_entries = 0
    total_bytes = 0
    truncated = False
    encrypted = False
    with zipfile.ZipFile(source) as archive:
        for member in archive.infolist():
            total_entries += 1
            if total_entries > MAX_SCAN:
                total_entries -= 1
                truncated = True
                break
            if member.flag_bits & 1:
                encrypted = True
            mode = member.external_attr >> 16 if member.create_system == 3 else 0
            kind_bits = stat.S_IFMT(mode)
            if member.is_dir() or kind_bits == stat.S_IFDIR:
                kind = "d"
                size = 0
            elif kind_bits == stat.S_IFLNK:
                kind = "l"
                size = max(0, member.file_size)
            elif kind_bits in (0, stat.S_IFREG):
                kind = "f"
                size = max(0, member.file_size)
                total_bytes += size
            else:
                kind = "o"
                size = 0
            if len(entries) < MAX_LIST:
                entries.append((kind, size, sanitize_name(member.orig_filename)))
            else:
                truncated = True
    return total_entries, total_bytes, truncated, encrypted, entries


def list_tar(source):
    entries = []
    total_entries = 0
    total_bytes = 0
    truncated = False
    with tarfile.open(fileobj=source, mode="r:") as archive:
        while (member := archive.next()) is not None:
            archive.members.clear()
            total_entries += 1
            if total_entries > MAX_SCAN:
                total_entries -= 1
                truncated = True
                break
            if member.isdir():
                kind = "d"
                size = 0
            elif member.issym() or member.islnk():
                kind = "l"
                size = 0
            elif member.isreg():
                kind = "f"
                size = max(0, member.size)
                total_bytes += size
            else:
                kind = "o"
                size = 0
            if len(entries) < MAX_LIST:
                entries.append((kind, size, sanitize_name(member.name)))
            else:
                truncated = True
    return total_entries, total_bytes, truncated, False, entries


def main():
    signal.alarm(TIMEOUT_SECONDS)
    source = sys.stdin.buffer
    format_name = sys.argv[1]
    if format_name == "zip":
        total_entries, total_bytes, truncated, encrypted, entries = list_zip(source)
    else:
        open_source = {
            "tar": lambda: contextlib.nullcontext(source),
            "gz": lambda: gzip.GzipFile(fileobj=source),
            "bz2": lambda: bz2.BZ2File(source),
            "xz": lambda: lzma.LZMAFile(source),
        }[format_name]
        with open_source() as decoded:
            total_entries, total_bytes, truncated, encrypted, entries = list_tar(decoded)
    out = sys.stdout
    out.write(f"{total_entries}\t{total_bytes}\t{1 if truncated else 0}\t{1 if encrypted else 0}\n")
    for kind, size, name in entries:
        out.write(f"{kind}\t{size}\t{name}\n")
    out.flush()


if __name__ == "__main__":
    try:
        main()
    except MemoryError:
        sys.exit("归档元数据超过内存限制")
    except Exception as error:
        sys.exit((str(error) or type(error).__name__)[:400])
