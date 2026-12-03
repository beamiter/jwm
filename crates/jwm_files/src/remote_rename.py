"""Rename a sibling on Linux using only the kernel's no-replace operation."""

from contextlib import ExitStack
import errno
import os
import stat
import sys


class Rejected(Exception):
    pass


def leaf(value):
    name = bytes.fromhex(value)
    if name in (b"", b".", b"..") or b"/" in name or b"\0" in name:
        raise ValueError("invalid child name")
    return name


def arguments():
    if len(sys.argv) not in (6, 8):
        raise ValueError("invalid argument count")
    parent = bytes.fromhex(sys.argv[1])
    source, target = leaf(sys.argv[2]), leaf(sys.argv[3])
    kind, size = sys.argv[4:6]
    if not os.path.isabs(parent) or b"\0" in parent or source == target or kind not in ("f", "d", "l", "o"):
        raise ValueError("invalid rename target")
    expected_size = None if size == "-" else int(size, 10)
    if expected_size is not None and (kind != "f" or expected_size < 0):
        raise ValueError("invalid expected size")
    witness = None
    if len(sys.argv) == 8:
        name, token = leaf(sys.argv[6]), bytes.fromhex(sys.argv[7])
        if name in (source, target) or not 1 <= len(token) <= 128:
            raise ValueError("invalid namespace witness")
        witness = name, token
    return parent, source, target, kind, expected_size, witness


def identity(info):
    return info.st_dev, info.st_ino, stat.S_IFMT(info.st_mode)


def source_kind(info):
    return {stat.S_IFREG: "f", stat.S_IFDIR: "d", stat.S_IFLNK: "l"}.get(stat.S_IFMT(info.st_mode), "o")


def pin_leaf(stack, directory, name):
    descriptor = os.open(name, os.O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=directory)
    stack.callback(os.close, descriptor)
    return descriptor


def check_witness(stack, directory, witness):
    name, token = witness
    try:
        pinned = pin_leaf(stack, directory, name)
        observed = os.fstat(pinned)
        if not stat.S_ISREG(observed.st_mode) or observed.st_size != len(token):
            raise Rejected("namespace")
        # Reopen only the held regular inode. A replaced name cannot redirect
        # this read to a symlink, device, or FIFO.
        readable = os.open(f"/proc/self/fd/{pinned}", os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        stack.callback(os.close, readable)
        data = bytearray()
        while len(data) <= len(token):
            part = os.read(readable, len(token) + 1 - len(data))
            if not part:
                break
            data.extend(part)
        visible = os.stat(name, dir_fd=directory, follow_symlinks=False)
        if data != token or identity(visible) != identity(observed):
            raise Rejected("namespace")
    except OSError as error:
        raise Rejected("namespace") from error


def rename():
    try:
        parent, source, target, kind, size, witness = arguments()
    except ValueError as error:
        return "rejected:invalid", str(error)
    try:
        import ctypes

        function = ctypes.CDLL(None, use_errno=True).renameat2
        function.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
        function.restype = ctypes.c_int
        flags = os.O_PATH | os.O_DIRECTORY | os.O_CLOEXEC
    except (ImportError, OSError, AttributeError) as error:
        return "rejected:unsupported", str(error)

    with ExitStack() as stack:
        try:
            directory = os.open(parent, flags)
            stack.callback(os.close, directory)
            parent_identity = identity(os.fstat(directory))
            if witness is not None:
                check_witness(stack, directory, witness)
            try:
                pinned = pin_leaf(stack, directory, source)
                before = os.fstat(pinned)
                current = os.stat(source, dir_fd=directory, follow_symlinks=False)
            except FileNotFoundError as error:
                raise Rejected("source-changed") from error
            if (source_kind(before) != kind or identity(current) != identity(before)
                    or (size is not None and (before.st_size != size or current.st_size != size))):
                raise Rejected("source-changed")
            if identity(os.stat(parent)) != parent_identity:
                raise Rejected("namespace")
        except Rejected as error:
            return f"rejected:{error}", None
        except PermissionError as error:
            return "rejected:permission", error.strerror
        except OSError as error:
            return "rejected:io", error.strerror

        # RENAME_NOREPLACE is 1 in the Linux ABI. The kernel must either
        # enforce it atomically or fail. There is no alternate mutation.
        if function(directory, source, directory, target, 1) != 0:
            code = ctypes.get_errno()
            detail = os.strerror(code)
            if code == errno.EEXIST:
                return "rejected:conflict", detail
            if code in (errno.ENOSYS, errno.EOPNOTSUPP, errno.EINVAL, errno.EXDEV):
                return "rejected:unsupported", detail
            if code in (errno.EACCES, errno.EPERM, errno.EROFS):
                return "rejected:permission", detail
            if code == errno.ENAMETOOLONG:
                return "rejected:invalid", detail
            return "uncertain:io", detail

        # The syscall renames by name, not by inode. If the directory entry
        # changed just before the syscall, the receipt cannot confirm what
        # was renamed. Never try to undo a mutation with uncertain identity.
        try:
            published = os.stat(target, dir_fd=directory, follow_symlinks=False)
            if identity(published) != identity(before) or identity(os.stat(parent)) != parent_identity:
                return "uncertain:destination-changed", None
        except OSError as error:
            return "uncertain:destination-changed", error.strerror
        return "renamed", None


receipt, diagnostic = rename()
if diagnostic:
    print(diagnostic, file=sys.stderr, flush=True)
print(receipt, flush=True)
sys.exit(0 if receipt == "renamed" else 1)
