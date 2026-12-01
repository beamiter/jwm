/* Test only: hold an exact fixture directory scan or image open for X11 input tests. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <dirent.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void hold(const char *entered, const char *release) {
    int fd = open(entered, O_CREAT | O_WRONLY | O_CLOEXEC, 0600);
    if (fd >= 0) close(fd);
    for (unsigned n = 0; n < 2250 && access(release, F_OK) != 0; ++n) usleep(20000);
}

DIR *opendir(const char *name) {
    DIR *(*real_opendir)(const char *) = dlsym(RTLD_NEXT, "opendir");
    const char *target = getenv("JWM_TEST_SCAN_DIRECTORY");
    const char *entered = getenv("JWM_TEST_SCAN_ENTERED");
    const char *release = getenv("JWM_TEST_SCAN_RELEASE");
    const char *arm = getenv("JWM_TEST_SCAN_ARM");
    char resolved[PATH_MAX];
    int matches = target && (!strcmp(name, target)
        || (realpath(name, resolved) && !strcmp(resolved, target)));
    if (matches && entered && release
        && (!arm || access(arm, F_OK) == 0)) {
        hold(entered, release);
    }
    return real_opendir(name);
}

int open64(const char *name, int flags, ...) {
    int (*real_open)(const char *, int, ...) = dlsym(RTLD_NEXT, "open64");
    const char *target = getenv("JWM_TEST_DECODE_FILE");
    const char *entered = getenv("JWM_TEST_DECODE_ENTERED");
    const char *release = getenv("JWM_TEST_DECODE_RELEASE");
    if (target && entered && release && (flags & O_NONBLOCK) && !strcmp(name, target)) {
        hold(entered, release);
    }
    if ((flags & O_CREAT) || (flags & O_TMPFILE) == O_TMPFILE) {
        va_list args;
        va_start(args, flags);
        mode_t mode = va_arg(args, mode_t);
        va_end(args);
        return real_open(name, flags, mode);
    }
    return real_open(name, flags);
}

ssize_t pread64(int fd, void *buffer, size_t size, off64_t offset) {
    ssize_t (*real_pread64)(int, void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pread64");
    const char *target = getenv("JWM_TEST_ATTACHMENT_FILE");
    const char *entered = getenv("JWM_TEST_ATTACHMENT_ENTERED");
    const char *release = getenv("JWM_TEST_ATTACHMENT_RELEASE");
    if (target && entered && release) {
        char descriptor[64], source[PATH_MAX];
        snprintf(descriptor, sizeof(descriptor), "/proc/self/fd/%d", fd);
        ssize_t length = readlink(descriptor, source, sizeof(source) - 1);
        if (length >= 0) {
            source[length] = '\0';
            if (!strcmp(source, target)) hold(entered, release);
        }
    }
    return real_pread64(fd, buffer, size, offset);
}
