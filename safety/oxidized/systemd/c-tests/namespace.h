/* namespace.h: user, network and mount namespaces of our own, for tests that write to attributes, send uevents or stand in for a daemon.
 * Nothing of that is seen outside. */
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <unistd.h>

static void write_file(const char *path, const char *text) {
        int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
        if (fd < 0 || write(fd, text, strlen(text)) != (ssize_t) strlen(text)) {
                fprintf(stderr, "%s: %m\n", path);
                exit(77);
        }
        close(fd);
}

/* Before any thread is started. Ends the program if that is not allowed here. */
static void enter_namespaces(void) {
        char map[64];
        unsigned uid = getuid(), gid = getgid();
        /* The interfaces of the network namespace belong to our root only if there is one when it is made. */
        if (unshare(CLONE_NEWUSER) < 0) {
                perror("unshare");
                exit(77);
        }
        write_file("/proc/self/setgroups", "deny");
        snprintf(map, sizeof(map), "0 %u 1", uid);
        write_file("/proc/self/uid_map", map);
        snprintf(map, sizeof(map), "0 %u 1", gid);
        write_file("/proc/self/gid_map", map);
        if (unshare(CLONE_NEWNET | CLONE_NEWNS) < 0 || mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) < 0) {
                perror("namespaces");
                exit(77);
        }
}

static void mount_new(const char *type, const char *where) {
        if (mount(type, where, type, 0, NULL) < 0) {
                fprintf(stderr, "mount %s: %m\n", where);
                exit(77);
        }
}
