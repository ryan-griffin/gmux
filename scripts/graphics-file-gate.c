#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/uio.h>
#include <unistd.h>

static const char *gate_path(const char *path, char slot) {
    const char *base = strrchr(path, '/');
    const char *directory = getenv("GMUX_TEST_IMAGE_GATE");
    const char prefix[] = "/tty-graphics-protocol-gate-";
    const size_t prefix_len = sizeof(prefix) - 1;
    if (directory && base && strncmp(base, prefix, prefix_len) == 0 &&
        base[prefix_len] == slot && base[prefix_len + 1] == '.') {
        return directory;
    }
    return NULL;
}

static void mark(const char *directory, const char *name, char slot) {
    char path[4096];
    snprintf(path, sizeof(path), "%s/%s-%c", directory, name, slot);
    int fd = open(path, O_CREAT | O_WRONLY, 0600);
    if (fd >= 0) close(fd);
}

static void gate(const char *directory, char slot) {
    char release[4096];
    mark(directory, "started", slot);
    snprintf(release, sizeof(release), "%s/release-%c", directory, slot);
    while (access(release, F_OK) != 0) usleep(1000);
}

int openat64(int dir, const char *path, int flags, ...) {
    int (*open_file)(int, const char *, int, ...) = dlsym(RTLD_NEXT, "openat64");
    mode_t mode = 0;
    if ((flags & O_CREAT) || ((flags & O_TMPFILE) == O_TMPFILE)) {
        va_list args;
        va_start(args, flags);
        mode = va_arg(args, int);
        va_end(args);
    }
    const char *directory = gate_path(path, '1');
    if (directory) gate(directory, '1');
    return open_file(dir, path, flags, mode);
}

ssize_t preadv64(int fd, const struct iovec *iov, int count, off64_t offset) {
    ssize_t (*read_file)(int, const struct iovec *, int, off64_t) = dlsym(RTLD_NEXT, "preadv64");
    char link[48], path[4096];
    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    ssize_t length = readlink(link, path, sizeof(path) - 1);
    if (length < 0) return read_file(fd, iov, count, offset);
    path[length] = '\0';
    for (char slot = '3'; slot <= '5'; slot++) {
        const char *directory = gate_path(path, slot);
        if (directory) {
            gate(directory, slot);
            return read_file(fd, iov, count, offset);
        }
    }
    const char *directory = gate_path(path, '2');
    if (!directory) return read_file(fd, iov, count, offset);
    if (offset != 0) {
        mark(directory, "repeated", '2');
        return read_file(fd, iov, count, offset);
    }
    gate(directory, '2');
    const struct iovec short_read = { .iov_base = iov[0].iov_base, .iov_len = 1 };
    ssize_t result = read_file(fd, &short_read, 1, offset);
    mark(directory, "returned", '2');
    return result;
}
