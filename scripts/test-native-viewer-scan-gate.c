/* Test only: hold the single fixture directory scan until the X11 input is observed. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <dirent.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

DIR *opendir(const char *name) {
    DIR *(*real_opendir)(const char *) = dlsym(RTLD_NEXT, "opendir");
    const char *target = getenv("JWM_TEST_IMAGE_DIR");
    const char *entered = getenv("JWM_TEST_SCAN_ENTERED");
    const char *release = getenv("JWM_TEST_SCAN_RELEASE");
    if (target && entered && release && !strcmp(name, target)) {
        int fd = open(entered, O_CREAT | O_WRONLY | O_CLOEXEC, 0600);
        if (fd >= 0) close(fd);
        for (unsigned n = 0; n < 2250 && access(release, F_OK) != 0; ++n) usleep(20000);
    }
    return real_opendir(name);
}
