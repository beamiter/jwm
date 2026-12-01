"""JWM Files worker. stdin is the pinned archive, cwd is the private staging tree."""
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
import ntpath
import signal
import stat
import tarfile
import zipfile

MAX_MEMBERS = 100_000
MAX_BYTES = 64 * 1024**3
CHUNK = 128 * 1024
IDLE_TIMEOUT = 15 * 60


def destination(name, windows_paths=False):
    if windows_paths:
        name = name.replace("\\", "/")
        if ntpath.splitdrive(name)[0]:
            raise ValueError("归档包含绝对路径")
    parts = [part for part in name.split("/") if part not in ("", ".")]
    if "\0" in name or name.startswith("/") or ".." in parts:
        raise ValueError("归档包含无效路径")
    if len(parts) > 128:
        raise ValueError("归档路径超过 128 层")
    return "/".join(parts) or "."


class Extraction:
    def __init__(self):
        self.members = 0
        self.remaining = MAX_BYTES
        self.nodes_left = MAX_MEMBERS
        self.directories = {"."}

    def account(self, size):
        signal.alarm(IDLE_TIMEOUT)
        self.members += 1
        if self.members > MAX_MEMBERS:
            raise ValueError("归档超过 100,000 个条目")
        if not 0 <= size <= self.remaining:
            raise ValueError("解压内容超过 64 GiB")
        self.remaining -= size

    def claim_node(self):
        if self.nodes_left == 0:
            raise ValueError("解压目录超过 100,000 个文件和文件夹")
        self.nodes_left -= 1

    def make_directory(self, path):
        if path in self.directories:
            return
        self.make_directory(os.path.dirname(path) or ".")
        self.claim_node()
        os.mkdir(path)
        self.directories.add(path)

    def write(self, path, src, size, mode):
        self.make_directory(os.path.dirname(path) or ".")
        self.claim_node()
        with open(path, "xb") as output:
            while size:
                data = src.read(min(CHUNK, size))
                if not data:
                    raise ValueError("归档条目不完整")
                signal.alarm(IDLE_TIMEOUT)
                output.write(data)
                size -= len(data)
            if src.read(1):
                raise ValueError("归档条目大小不一致")
            if mode & stat.S_IXUSR:
                os.fchmod(output.fileno(), os.fstat(output.fileno()).st_mode | stat.S_IXUSR)

    def zip(self, source):
        with zipfile.ZipFile(source) as archive:
            for member in archive.infolist():
                self.account(member.file_size)
                path = destination(member.orig_filename, windows_paths=True)
                mode = member.external_attr >> 16 if member.create_system == 3 else 0
                kind = stat.S_IFMT(mode)
                if kind not in (0, stat.S_IFDIR, stat.S_IFREG):
                    raise ValueError("归档包含链接或特殊文件")
                if member.flag_bits & 1:
                    raise ValueError("此归档已加密，需要使用支持密码的解压工具")
                if member.is_dir() or kind == stat.S_IFDIR:
                    if member.file_size:
                        raise ValueError("归档目录条目包含异常数据")
                    self.make_directory(path)
                else:
                    with archive.open(member) as src:
                        self.write(path, src, member.file_size, mode)

    def tar(self, source):
        with tarfile.open(fileobj=source, mode="r:", tarinfo=CheckedTarInfo) as archive:
            while (member := archive.next()) is not None:
                archive.members.clear()
                self.account(member.size)
                path = destination(member.name)
                if member.isdir() and member.size == 0:
                    self.make_directory(path)
                elif member.type in (tarfile.REGTYPE, tarfile.AREGTYPE) and member.sparse is None:
                    with archive.extractfile(member) as src:
                        self.write(path, src, member.size, member.mode)
                else:
                    raise ValueError("归档包含链接、稀疏条目或特殊文件")
        # Read through the codec trailer to verify the final checksum.
        padding = 0
        while chunk := source.read(CHUNK):
            padding += len(chunk)
            if any(chunk) or padding > 1024 * 1024:
                raise ValueError("tar 归档末尾的数据无效")


class CheckedTarInfo(tarfile.TarInfo):
    @classmethod
    def fromtarfile(cls, archive):
        try:
            return super().fromtarfile(archive)
        except tarfile.EOFHeaderError:
            raise  # Normal all-zero end-of-archive block
        except tarfile.HeaderError as error:
            # TarFile.next otherwise silently accepts invalid trailing headers.
            raise ValueError("tar 文件头不完整或无效") from error


def main():
    signal.alarm(IDLE_TIMEOUT)
    os.umask(0o077)
    source = sys.stdin.buffer
    format_name = sys.argv[1]
    extract = Extraction()
    if format_name == "zip":
        extract.zip(source)
        return
    open_source = {
        "tar": lambda: contextlib.nullcontext(source),
        "gz": lambda: gzip.GzipFile(fileobj=source),
        "bz2": lambda: bz2.BZ2File(source),
        "xz": lambda: lzma.LZMAFile(source),
    }[format_name]
    with open_source() as decoded:
        extract.tar(decoded)


if __name__ == "__main__":
    try:
        main()
    except MemoryError:
        sys.exit("归档元数据超过内存限制")
    except Exception as error:
        sys.exit((str(error) or type(error).__name__)[:400])
