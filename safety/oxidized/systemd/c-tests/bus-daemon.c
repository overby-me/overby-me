/* bus-daemon.c: sd-bus.h with a bus of its own, which is $DBUS_DAEMON (nothing is done without it): opening, names, tracks, credentials, matches
 * and monitors. All connections are in this process, so nobody may wait for another one, except for the peer in a child process. */
#include "bus-util.h"

#include <pthread.h>
#include <sys/prctl.h>
#include <sys/stat.h>

static char dir[] = "/tmp/oxidized-bus-XXXXXX";

static pid_t start_daemon(void) {
        char path[64], config[1024];
        struct stat st;
        if (!mkdtemp(dir))
                abort();
        snprintf(path, sizeof path, "%s/config", dir);
        snprintf(config, sizeof config,
                 "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\" \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n"
                 "<busconfig><type>session</type><listen>unix:path=%s/bus</listen><auth>EXTERNAL</auth><servicedir>%s</servicedir><policy context=\"default\">"
                 "<allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/><deny own=\"a.denied.name\"/></policy></busconfig>\n",
                 dir, dir);
        FILE *f = fopen(path, "we");
        fputs(config, f);
        fclose(f);
        snprintf(path, sizeof path, "%s/a.service", dir);
        f = fopen(path, "we");
        fputs("[D-BUS Service]\nName=an.activatable.Name\nExec=/nonexistent\n", f);
        fclose(f);
        pid_t pid = fork();
        if (pid == 0) {
                prctl(PR_SET_PDEATHSIG, SIGKILL);
                snprintf(path, sizeof path, "--config-file=%s/config", dir);
                int null = open("/dev/null", O_RDWR);
                dup2(null, 1);
                dup2(null, 2);
                /* The same daemon for each library that is tested. */
                unsetenv("LD_LIBRARY_PATH");
                execl(getenv("DBUS_DAEMON"), "dbus-daemon", path, "--nofork", "--nopidfile", "--nosyslog", NULL);
                _exit(99);
        }
        snprintf(path, sizeof path, "%s/bus", dir);
        for (int i = 0; i < 500 && stat(path, &st) < 0; i++)
                usleep(10000);
        snprintf(path, sizeof path, "unix:path=%s/bus", dir);
        setenv("DBUS_SESSION_BUS_ADDRESS", path, 1);
        setenv("DBUS_SYSTEM_BUS_ADDRESS", path, 1);
        unsetenv("XDG_RUNTIME_DIR");
        unsetenv("DBUS_STARTER_ADDRESS");
        unsetenv("DBUS_STARTER_BUS_TYPE");
        return pid;
}

static void stop_daemon(pid_t pid) {
        static const char *const l[] = { "config", "a.service", "bus" };
        char path[64];
        kill(pid, SIGTERM);
        waitpid(pid, NULL, 0);
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                snprintf(path, sizeof path, "%s/%s", dir, l[i]);
                unlink(path);
        }
        rmdir(dir);
}

/* Without the name of our directory. */
static const char *hide(const char *s) {
        static char buf[4096];
        char *p;
        snprintf(buf, sizeof buf, "%s", N(s));
        while ((p = strstr(buf, dir)))
                memmove(p, p + strlen(dir), strlen(p + strlen(dir)) + 1);
        return buf;
}

static void about(sd_bus *b) {
        const char *s = "untouched";
        pid_t tid = 0;
        sd_id128_t id = SD_ID128_NULL;
        int r = sd_bus_get_unique_name(b, &s);
        printf("unique name %d %s", r, N(s));
        s = "untouched";
        r = sd_bus_get_description(b, &s);
        printf(" description %d %s", r, N(s));
        s = "untouched";
        r = sd_bus_get_scope(b, &s);
        printf(" scope %d %s", r, N(s));
        s = "untouched";
        r = sd_bus_get_address(b, &s);
        printf(" address %d %s", r, hide(s));
        r = sd_bus_get_tid(b, &tid);
        printf(" tid %d %d", r, tid == gettid());
        r = sd_bus_get_bus_id(b, &id);
        printf(" id %d %d", r, sd_id128_is_null(id));
        printf(" client %d server %d trusted %d open %d ready %d fds %d exit %d\n", sd_bus_is_bus_client(b), sd_bus_is_server(b), sd_bus_is_trusted(b), sd_bus_is_open(b), sd_bus_is_ready(b), sd_bus_can_send(b, 'h'), sd_bus_get_exit_on_disconnect(b));
}

#define OPEN(call) do { sd_bus *b = NULL; int _r = (call); printf("%s = %d\n", #call, _r); if (b) about(b); sd_bus_flush_close_unref(b); } while (0)

static void *thread(void *p) {
        sd_bus *b = NULL, *c = NULL;
        OK(sd_bus_default_user(&b));
        printf("another one in another thread: %d\n", b != p);
        OK(sd_bus_default_user(&c));
        printf("same %d\n", b == c);
        sd_bus_unref(c);
        sd_bus_unref(b);
        sd_bus_default_flush_close();
        return NULL;
}

static void opening(void) {
        OPEN(sd_bus_open(&b));
        OPEN(sd_bus_open_with_description(&b, "described"));
        OPEN(sd_bus_open_user(&b));
        OPEN(sd_bus_open_user_with_description(&b, "described"));
        OPEN(sd_bus_open_system(&b));
        OPEN(sd_bus_open_system_with_description(&b, "described"));
        OPEN(sd_bus_open_user_with_description(&b, NULL));
        OPEN(sd_bus_open(NULL));
        OPEN(sd_bus_open_user(NULL));
        OPEN(sd_bus_open_system(NULL));

        char *address = strdup(getenv("DBUS_SESSION_BUS_ADDRESS"));
        static const char *const types[] = { NULL, "session", "system", "user", "x" };
        setenv("DBUS_STARTER_ADDRESS", address, 1);
        for (size_t i = 0; i < ELEMENTS(types); i++) {
                if (types[i])
                        setenv("DBUS_STARTER_BUS_TYPE", types[i], 1);
                printf("type %s\n", N(types[i]));
                OPEN(sd_bus_open(&b));
                OPEN(sd_bus_open_with_description(&b, "described"));
        }
        unsetenv("DBUS_STARTER_ADDRESS");
        unsetenv("DBUS_STARTER_BUS_TYPE");

        setenv("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent", 1);
        OPEN(sd_bus_open_user(&b));
        setenv("DBUS_SESSION_BUS_ADDRESS", "nonsense", 1);
        OPEN(sd_bus_open_user(&b));
        setenv("DBUS_SESSION_BUS_ADDRESS", "", 1);
        OPEN(sd_bus_open_user(&b));
        unsetenv("DBUS_SESSION_BUS_ADDRESS");
        OPEN(sd_bus_open_user(&b));
        setenv("XDG_RUNTIME_DIR", dir, 1);
        OPEN(sd_bus_open_user(&b));
        /* Without the type of the bus in the environment it is the one of the user, if there is one. */
        OPEN(sd_bus_open(&b));
        unsetenv("XDG_RUNTIME_DIR");
        setenv("DBUS_SESSION_BUS_ADDRESS", address, 1);

        /* Some of these would start systemd-run, which must not get anywhere. */
        char *search = strdup(getenv("PATH"));
        setenv("PATH", "/nonexistent", 1);
        static const char *const machines[] = { "", "a b", "x/y", "@", "a@", "@b/c", "no-such-machine-here", "a@b@c", ".nothost", ".host" };
        for (size_t i = 0; i < ELEMENTS(machines); i++) {
                printf("%s:\n", machines[i]);
                if (strcmp(machines[i], ".host") != 0) /* That is the real one. */
                        OPEN(sd_bus_open_system_machine(&b, machines[i]));
                OPEN(sd_bus_open_user_machine(&b, machines[i]));
        }
        OPEN(sd_bus_open_system_machine(&b, NULL));
        OPEN(sd_bus_open_user_machine(&b, NULL));
        OPEN(sd_bus_open_system_machine(NULL, "x"));
        OPEN(sd_bus_open_user_machine(NULL, "x"));

        setenv("PATH", search, 1);
        free(search);

        /* No such program, but the address is what is of interest. */
        setenv("SYSTEMD_SSH", "/nonexistent/s,s=h", 1);
        static const char *const hosts[] = {
                "host", "user@host", "host:22", "user@host:22", "host:machine", "host/machine", "host:22/machine", "[::1]", "[::1]:22", "[::1]:22/machine", "u@[fe80::1%eth0]:22/m", "[::1", "u@[::1", "a@b@c", "a@", "", "host:",
                "host:22:33", "host:my machine", "host:machine/x", "host/22", "host/", "a b,c=d", ":22", "\xc3\xa6",
        };
        for (size_t i = 0; i < ELEMENTS(hosts); i++) {
                sd_bus *b = NULL;
                const char *s = NULL;
                int r;
                /* If the child has ended before the first message is written, which is a matter of luck, there is no bus to ask. */
                do
                        r = sd_bus_open_system_remote(&b, hosts[i]);
                while (r == -EPIPE);
                printf("%s = %d %s\n", hosts[i], r, b && sd_bus_get_address(b, &s) >= 0 ? s : "");
                sd_bus_close_unref(b);
        }
        OPEN(sd_bus_open_system_remote(&b, NULL));
        OPEN(sd_bus_open_system_remote(NULL, "x"));

        sd_bus *a = NULL, *b = NULL, *c = NULL, *d = NULL;
        R(sd_bus_default_user(&a));
        R(sd_bus_default_user(&b));
        R(sd_bus_default_system(&c));
        R(sd_bus_default(&d));
        printf("%d %d %d\n", a == b, a == c, a == d);
        R(sd_bus_default(NULL));
        R(sd_bus_default_user(NULL));
        R(sd_bus_default_system(NULL));
        about(a);
        about(c);
        pthread_t t;
        pthread_create(&t, NULL, thread, a);
        pthread_join(t, NULL);
        /* The connections for whoever has none. */
        const char *s;
        R(sd_bus_get_scope(SD_BUS_DEFAULT_USER, &s));
        puts(s);
        R(sd_bus_get_scope(SD_BUS_DEFAULT_SYSTEM, &s));
        puts(s);
        R(sd_bus_get_scope(SD_BUS_DEFAULT, &s));
        puts(s);
        R(sd_bus_get_unique_name(SD_BUS_DEFAULT_USER, &s));
        puts(s);
        sd_bus_message *m = NULL;
        R(sd_bus_call_method(SD_BUS_DEFAULT_SYSTEM, "org.freedesktop.DBus", "/", "org.freedesktop.DBus.Peer", "Ping", NULL, &m, NULL));
        sd_bus_message_unref(m);
        R(sd_bus_get_fd(SD_BUS_DEFAULT_USER) >= 0);
        sd_bus_unref(b);
        sd_bus_unref(d);
        /* It is gone with its last reference, and there is a new one afterwards. */
        printf("%p\n", (void *) sd_bus_close_unref(a));
        a = NULL;
        R(sd_bus_default_user(&a));
        about(a);
        sd_bus_default_flush_close();
        R(sd_bus_is_open(a));
        sd_bus_unref(a);
        sd_bus_unref(c);
        fflush(stdout);
        if (fork() == 0) {
                /* Not the connection of the parent. */
                R(sd_bus_default_user(&a));
                about(a);
                sd_bus_flush_close_unref(a);
                fflush(stdout);
                _exit(0);
        }
        while (wait(NULL) < 0 && errno == EINTR);
        free(address);
}

/* Until the condition is true, with every connection. */
static sd_bus *all[3];
#define UNTIL(condition) do { while (!(condition)) { bool _busy = false; for (size_t _i = 0; _i < ELEMENTS(all); _i++) if (all[_i] && settle(all[_i]) > 0) _busy = true; if (!_busy) usleep(1000); } } while (0)

static void one_more(void) {
        sd_bus_message *m = NULL;
        /* Everything that was on its way has arrived after an answer of the bus. */
        for (size_t i = 0; i < ELEMENTS(all); i++)
                if (all[i]) {
                        OK(sd_bus_call_method(all[i], "org.freedesktop.DBus", "/", "org.freedesktop.DBus.Peer", "Ping", NULL, &m, NULL));
                        m = sd_bus_message_unref(m);
                }
        for (size_t i = 0; i < ELEMENTS(all); i++)
                if (all[i])
                        settle(all[i]);
}

static int callbacks;

static int name_callback(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        uint32_t u = 99;
        const sd_bus_error *e = sd_bus_message_get_error(m);
        if (!e)
                OK(sd_bus_message_read(m, "u", &u));
        printf("%s: %u %s\n", (char *) userdata, u, e ? N(e->message) : "");
        callbacks++;
        return 0;
}

static int compare(const void *a, const void *b) { return strcmp(*(char **) a, *(char **) b); }

static void print_names(const char *what, char **l) {
        size_t n = 0;
        while (l && l[n])
                n++;
        printf("%s %zu:", what, n);
        if (l)
                qsort(l, n, sizeof *l, compare);
        for (size_t i = 0; i < n; i++) {
                printf(" %s", l[i]);
                free(l[i]);
        }
        printf("\n");
        free(l);
}

static void names(void) {
        sd_bus *a = all[0], *b = all[1];
        R(sd_bus_request_name(a, "a.name", 0));
        R(sd_bus_request_name(a, "a.name", 0));
        R(sd_bus_request_name(b, "a.name", 0));
        R(sd_bus_request_name(b, "a.name", SD_BUS_NAME_QUEUE));
        R(sd_bus_request_name(b, "a.name", SD_BUS_NAME_REPLACE_EXISTING));
        R(sd_bus_release_name(b, "a.name"));
        R(sd_bus_release_name(b, "a.name"));
        R(sd_bus_release_name(b, "no.such.name"));
        R(sd_bus_request_name(b, "b.name", SD_BUS_NAME_ALLOW_REPLACEMENT));
        R(sd_bus_request_name(a, "b.name", SD_BUS_NAME_REPLACE_EXISTING));
        R(sd_bus_request_name(a, "a.denied.name", 0));
        static const char *const bad[] = { "x", ":1.5", "org.freedesktop.DBus", "", "a..b" };
        for (size_t i = 0; i < ELEMENTS(bad); i++) {
                printf("%s: ", bad[i]);
                R(sd_bus_request_name(a, bad[i], 0));
                R(sd_bus_release_name(a, bad[i]));
                R(sd_bus_request_name_async(a, NULL, bad[i], 0, name_callback, NULL));
                R(sd_bus_release_name_async(a, NULL, bad[i], name_callback, NULL));
        }
        R(sd_bus_request_name(a, "a.name", 0xff));
        R(sd_bus_request_name(a, NULL, 0));
        R(sd_bus_request_name(NULL, "a.b", 0));
        R(sd_bus_release_name(a, NULL));
        R(sd_bus_release_name(NULL, "a.b"));
        R(sd_bus_request_name_async(NULL, NULL, "a.b", 0, name_callback, NULL));
        R(sd_bus_release_name_async(NULL, NULL, "a.b", name_callback, NULL));
        R(sd_bus_request_name_async(a, NULL, "a.name", 0xff, name_callback, NULL));

        sd_bus_slot *slot = NULL;
        R(sd_bus_request_name_async(a, &slot, "async.name", 0, name_callback, "async.name"));
        R(sd_bus_request_name_async(a, NULL, "async.name", 0, name_callback, "async.name again"));
        R(sd_bus_request_name_async(a, NULL, "async.name.without.callback", 0, NULL, NULL));
        R(sd_bus_request_name_async(a, NULL, "a.denied.name", 0, name_callback, "a.denied.name"));
        UNTIL(callbacks == 3);
        sd_bus_slot_unref(slot);
        R(sd_bus_request_name_async(b, NULL, "async.name", 0, name_callback, "of another one"));
        R(sd_bus_release_name_async(b, NULL, "async.name", name_callback, "released by another one"));
        UNTIL(callbacks == 5);
        R(sd_bus_release_name_async(a, NULL, "async.name", name_callback, "released"));
        R(sd_bus_release_name_async(a, NULL, "async.name.without.callback", NULL, NULL));
        UNTIL(callbacks == 6);

        char **acquired = NULL, **activatable = NULL;
        one_more();
        R(sd_bus_list_names(a, &acquired, &activatable));
        print_names("acquired", acquired);
        print_names("activatable", activatable);
        acquired = activatable = NULL;
        R(sd_bus_list_names(a, &acquired, NULL));
        print_names("acquired", acquired);
        R(sd_bus_list_names(a, NULL, &activatable));
        print_names("activatable", activatable);
        R(sd_bus_list_names(a, NULL, NULL));
        R(sd_bus_list_names(NULL, &acquired, NULL));

        /* A name that has nobody closes the connection if nobody waits for the result and it was denied. */
        sd_bus *c = NULL;
        OK(sd_bus_open_user(&c));
        R(sd_bus_request_name_async(c, NULL, "a.denied.name", 0, NULL, NULL));
        while (sd_bus_is_open(c) > 0)
                if (sd_bus_process(c, NULL) == 0)
                        sd_bus_wait(c, UINT64_MAX);
        R(sd_bus_process(c, NULL));
        sd_bus_close_unref(c);
}

/* Credentials: what is always the same is printed, and the rest compared with what this process knows about itself. */

static void print_creds(sd_bus_creds *c) {
        uint64_t mask = sd_bus_creds_get_mask(c);
        printf("mask %" PRIx64 " augmented %" PRIx64 "\n", mask, sd_bus_creds_get_augmented_mask(c));
#define ID_(name, type, value) do { type x = 0; int r = sd_bus_creds_get_##name(c, &x); printf(#name " %d %d\n", r, r >= 0 ? x == (type) (value) : -1); } while (0)
        ID_(pid, pid_t, getpid());
        ID_(ppid, pid_t, getppid());
        ID_(tid, pid_t, gettid());
        ID_(uid, uid_t, getuid());
        ID_(euid, uid_t, geteuid());
        ID_(suid, uid_t, getuid());
        ID_(fsuid, uid_t, getuid());
        ID_(gid, gid_t, getgid());
        ID_(egid, gid_t, getegid());
        ID_(sgid, gid_t, getgid());
        ID_(fsgid, gid_t, getgid());
        ID_(owner_uid, uid_t, getuid());
        ID_(audit_session_id, uint32_t, 0);
        ID_(audit_login_uid, uid_t, getuid());
        const gid_t *gids = NULL;
        int r = sd_bus_creds_get_supplementary_gids(c, &gids);
        printf("supplementary_gids %d:", r);
        for (int i = 0; i < r; i++)
                printf(" %u", gids[i]);
        printf("\n");
#define TEXT(name) do { const char *s = "untouched"; int r = sd_bus_creds_get_##name(c, &s); printf(#name " %d %s\n", r, hide(s)); } while (0)
        TEXT(comm);
        TEXT(tid_comm);
        TEXT(exe);
        TEXT(cgroup);
        TEXT(unit);
        TEXT(slice);
        TEXT(user_unit);
        TEXT(user_slice);
        TEXT(session);
        TEXT(selinux_context);
        TEXT(tty);
        TEXT(unique_name);
        TEXT(description);
        char **l = NULL;
        r = sd_bus_creds_get_cmdline(c, &l);
        printf("cmdline %d:", r);
        for (char **i = r >= 0 ? l : NULL; i && *i; i++)
                printf(" %s", hide(*i));
        l = NULL;
        r = sd_bus_creds_get_well_known_names(c, &l);
        printf("\nwell_known_names %d:", r);
        for (char **i = r >= 0 ? l : NULL; i && *i; i++)
                printf(" %s", *i);
        int fd = -1;
        r = sd_bus_creds_get_pidfd_dup(c, &fd);
        printf("\npidfd %d %d\n", r, fd >= 0 ? fcntl(fd, F_GETFD) : -1);
        if (fd >= 0)
                close(fd);
        for (int i = 0; i < 42; i++)
                printf("%d%d%d%d ", sd_bus_creds_has_effective_cap(c, i), sd_bus_creds_has_permitted_cap(c, i), sd_bus_creds_has_inheritable_cap(c, i), sd_bus_creds_has_bounding_cap(c, i));
        printf("\n");
}

static void credentials(void) {
        sd_bus *a = all[0], *b = all[1];
        sd_bus_creds *c = NULL;
        static const uint64_t masks[] = {
                0, SD_BUS_CREDS_PID, SD_BUS_CREDS_UID | SD_BUS_CREDS_EUID, SD_BUS_CREDS_UNIQUE_NAME, SD_BUS_CREDS_WELL_KNOWN_NAMES, SD_BUS_CREDS_WELL_KNOWN_NAMES | SD_BUS_CREDS_PID | SD_BUS_CREDS_SELINUX_CONTEXT,
                SD_BUS_CREDS_COMM | SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_COMM, SD_BUS_CREDS_SUPPLEMENTARY_GIDS, SD_BUS_CREDS_PIDFD, _SD_BUS_CREDS_ALL, _SD_BUS_CREDS_ALL | SD_BUS_CREDS_AUGMENT, UINT64_MAX, SD_BUS_CREDS_AUGMENT,
        };
        R(sd_bus_request_name(b, "z.name", 0));
        R(sd_bus_request_name(b, "y.name", 0));
        for (size_t i = 0; i < ELEMENTS(masks); i++) {
                static const char *const l[] = { "z.name", "no.such.name", "org.freedesktop.DBus", "an.activatable.Name" };
                for (size_t k = 0; k < ELEMENTS(l); k++) {
                        int r = sd_bus_get_name_creds(a, l[k], masks[i], &c);
                        printf("%s %" PRIx64 " = %d\n", l[k], masks[i], r);
                        if (r >= 0)
                                print_creds(c);
                        c = sd_bus_creds_unref(c);
                }
                int r = sd_bus_get_owner_creds(a, masks[i], &c);
                printf("owner %" PRIx64 " = %d\n", masks[i], r);
                if (r >= 0) {
                        /* That is the daemon, of which only the user is interesting here. */
                        uid_t uid;
                        printf("mask %" PRIx64 " augmented %" PRIx64 "\n", sd_bus_creds_get_mask(c), sd_bus_creds_get_augmented_mask(c));
                        R(sd_bus_creds_get_euid(c, &uid));
                }
                c = sd_bus_creds_unref(c);
                r = sd_bus_creds_new_from_pid(&c, 0, masks[i]);
                printf("new_from_pid %" PRIx64 " = %d\n", masks[i], r);
                if (r >= 0)
                        print_creds(c);
                c = sd_bus_creds_unref(c);
                int fd = open("/proc/self", O_PATH | O_CLOEXEC);
                r = sd_bus_creds_new_from_pidfd(&c, fd, masks[i]);
                printf("not a pidfd %" PRIx64 " = %d\n", masks[i], r);
                c = sd_bus_creds_unref(c);
                close(fd);
                fd = syscall(434 /* pidfd_open */, getpid(), 0);
                r = sd_bus_creds_new_from_pidfd(&c, fd, masks[i]);
                printf("new_from_pidfd %" PRIx64 " = %d\n", masks[i], r);
                if (r >= 0)
                        print_creds(c);
                c = sd_bus_creds_unref(c);
                close(fd);
        }
        R(sd_bus_get_name_creds(a, "x", 0, &c));
        R(sd_bus_get_name_creds(a, NULL, 0, &c));
        R(sd_bus_get_name_creds(a, "z.name", 0, NULL));
        R(sd_bus_get_name_creds(NULL, "z.name", 0, &c));
        R(sd_bus_get_owner_creds(NULL, 0, &c));
        R(sd_bus_get_owner_creds(a, 0, NULL));
        R(sd_bus_creds_new_from_pid(&c, -1, SD_BUS_CREDS_UID));
        R(sd_bus_creds_new_from_pid(NULL, 0, SD_BUS_CREDS_UID));
        R(sd_bus_creds_new_from_pid(&c, 0x7fffffff, SD_BUS_CREDS_UID));
        R(sd_bus_creds_new_from_pidfd(&c, -1, SD_BUS_CREDS_UID));
        R(sd_bus_creds_new_from_pidfd(NULL, 0, SD_BUS_CREDS_UID));
        OK(sd_bus_creds_new_from_pid(&c, 0, _SD_BUS_CREDS_ALL));
        R(sd_bus_creds_get_pid(c, NULL));
        R(sd_bus_creds_get_uid(c, NULL));
        R(sd_bus_creds_get_comm(c, NULL));
        R(sd_bus_creds_get_cmdline(c, NULL));
        R(sd_bus_creds_get_unit(c, NULL));
        R(sd_bus_creds_get_supplementary_gids(c, NULL));
        R(sd_bus_creds_has_effective_cap(c, -1));
        R(sd_bus_creds_has_effective_cap(c, 63));
        R(sd_bus_creds_has_effective_cap(c, 64));
        sd_bus_creds *same = sd_bus_creds_ref(c);
        printf("%d %p %p\n", same == c, (void *) sd_bus_creds_unref(same), (void *) sd_bus_creds_unref(c));
        printf("%p %p %" PRIu64 " %" PRIu64 "\n", (void *) sd_bus_creds_ref(NULL), (void *) sd_bus_creds_unref(NULL), sd_bus_creds_get_mask(NULL), sd_bus_creds_get_augmented_mask(NULL));
        pid_t pid;
        R(sd_bus_creds_get_pid(NULL, &pid));
        const char *s;
        R(sd_bus_creds_get_comm(NULL, &s));
        R(sd_bus_creds_has_effective_cap(NULL, 1));

        sd_id128_t id = SD_ID128_NULL, mine;
        OK(sd_id128_get_machine(&mine));
        R(sd_bus_get_name_machine_id(a, NULL, &id));
        printf("%d\n", sd_id128_equal(id, mine));
        id = SD_ID128_NULL;
        R(sd_bus_get_name_machine_id(a, "org.freedesktop.DBus", &id));
        printf("%d\n", sd_id128_equal(id, mine));
        R(sd_bus_get_name_machine_id(a, "no.such.name", &id));
        R(sd_bus_get_name_machine_id(a, "x", &id));
        R(sd_bus_get_name_machine_id(a, "a.name", NULL));
        R(sd_bus_get_name_machine_id(NULL, "a.name", &id));
        /* Its own name, for which nobody has to be asked. */
        const char *unique;
        OK(sd_bus_get_unique_name(a, &unique));
        id = SD_ID128_NULL;
        R(sd_bus_get_name_machine_id(a, unique, &id));
        printf("%d\n", sd_id128_equal(id, mine));
}

static int handler(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        sd_bus_creds *c = NULL;
        printf("%s calls %s of %s\n", sd_bus_message_get_sender(m), sd_bus_message_get_member(m), sd_bus_message_get_destination(m));
        printf("creds %d\n", sd_bus_message_get_creds(m) != NULL);
        for (int i = 0; i < 3; i++) {
                static const uint64_t masks[] = { SD_BUS_CREDS_UID | SD_BUS_CREDS_PID, SD_BUS_CREDS_EUID | SD_BUS_CREDS_COMM | SD_BUS_CREDS_AUGMENT | SD_BUS_CREDS_WELL_KNOWN_NAMES, 0 };
                R(sd_bus_query_sender_creds(m, masks[i], &c));
                if (c)
                        print_creds(c);
                c = sd_bus_creds_unref(c);
        }
        R(sd_bus_query_sender_creds(m, SD_BUS_CREDS_UID, NULL));
        R(sd_bus_query_sender_privilege(m, -1));
        R(sd_bus_query_sender_privilege(m, 1));
        R(sd_bus_query_sender_privilege(m, 64));
        callbacks++;
        return sd_bus_reply_method_return(m, "s", "done");
}

static const sd_bus_vtable vtable[] = { SD_BUS_VTABLE_START(0), SD_BUS_METHOD("Privileged", NULL, "s", handler, 0), SD_BUS_METHOD("Capability", NULL, "s", handler, SD_BUS_VTABLE_CAPABILITY(1)), SD_BUS_VTABLE_END };

static int print_message(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        const char *text = NULL;
        const sd_bus_error *e = sd_bus_message_get_error(m);
        if (sd_bus_message_has_signature(m, "s"))
                OK(sd_bus_message_read(m, "s", &text));
        printf("%s: %s %s from %s to %s %s\n", (char *) userdata, N(sd_bus_message_get_path(m)), N(sd_bus_message_get_member(m)), N(sd_bus_message_get_sender(m)), N(sd_bus_message_get_destination(m)), e ? N(e->message) : N(text));
        callbacks++;
        return 0;
}

static void messages(void) {
        sd_bus *a = all[0], *b = all[1];
        sd_bus_slot *slot = NULL;
        const char *unique;
        OK(sd_bus_get_unique_name(b, &unique));
        callbacks = 0;
        OK(sd_bus_add_object(b, NULL, "/object", handler, NULL));
        OK(sd_bus_add_object_vtable(b, NULL, "/vtable", "an.Interface", vtable, NULL));
        OK(sd_bus_call_method_async(a, NULL, "z.name", "/object", "an.Interface", "Method", print_message, "reply", NULL));
        UNTIL(callbacks == 2);
        /* The same user may do that, even without the capability. */
        OK(sd_bus_call_method_async(a, NULL, unique, "/vtable", "an.Interface", "Privileged", print_message, "reply", NULL));
        UNTIL(callbacks == 4);
        OK(sd_bus_call_method_async(a, NULL, unique, "/vtable", "an.Interface", "Capability", print_message, "reply", NULL));
        UNTIL(callbacks == 6);
        OK(sd_bus_call_method_async(a, NULL, "no.such.name", "/object", "an.Interface", "Method", print_message, "reply", NULL));
        UNTIL(callbacks == 7);

        /* Matches are the business of the bus here. */
        callbacks = 0;
        R(sd_bus_add_match(b, &slot, "type='signal',path='/signal'", print_message, "match"));
        R(sd_bus_add_match(b, NULL, "type='signal',path='/signal',member='Wrong'", print_message, "wrong match"));
        R(sd_bus_add_match(b, NULL, "nonsense", print_message, "wrong match"));
        R(sd_bus_add_match_async(b, NULL, "type='signal',path='/signal',arg0='x'", print_message, print_message, "async"));
        R(sd_bus_match_signal(b, NULL, "a.name", "/signal", "an.Interface", "Signal", print_message, "match_signal"));
        R(sd_bus_match_signal(b, NULL, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged", NULL, NULL));
        UNTIL(callbacks == 1);
        R(sd_bus_emit_signal(a, "/signal", "an.Interface", "Signal", "s", "x"));
        one_more();
        R(sd_bus_emit_signal(a, "/signal", "an.Interface", "Signal", "s", "y"));
        R(sd_bus_emit_signal(a, "/other", "an.Interface", "Signal", "s", "x"));
        one_more();
        R(sd_bus_emit_signal_to(a, unique, "/signal", "an.Interface", "Unicast", "s", "z"));
        R(sd_bus_emit_signal_to(a, "z.name", "/signal", "an.Interface", "Unicast", "s", "z"));
        one_more();
        slot = sd_bus_slot_unref(slot);
        R(sd_bus_emit_signal(a, "/signal", "an.Interface", "Signal", "s", "y"));
        one_more();
        sd_bus_message *m = NULL;
        OK(sd_bus_message_new_signal(a, &m, "/signal", "an.Interface", "SentTo"));
        OK(sd_bus_message_append(m, "s", "x"));
        R(sd_bus_send_to(a, m, unique, NULL));
        sd_bus_message_unref(m);
        one_more();
}

/* Tracks */

static sd_bus_track *tracks[4];
static int mode;

static void destroyed(void *userdata) { printf("destroyed %s\n", N((char *) userdata)); }

static int on_track(sd_bus_track *t, void *userdata) {
        printf("track %s: %d names\n", N((char *) userdata), sd_bus_track_count(t));
        callbacks++;
        switch (mode) {
        case 1: tracks[0] = sd_bus_track_unref(tracks[0]); break;
        case 2: R(sd_bus_track_add_name(t, "a.name")); break;
        case 3: tracks[1] = sd_bus_track_unref(tracks[1]); break;
        case 4: return callbacks > 1; /* 0 means that it wants to be called again. */
        }
        return 1;
}

static void print_track(sd_bus_track *t) {
        const char *l[16];
        size_t n = 0;
        for (const char *s = sd_bus_track_first(t); s; s = sd_bus_track_next(t))
                l[n++] = s;
        qsort(l, n, sizeof *l, compare);
        printf("count %d:", sd_bus_track_count(t));
        for (size_t i = 0; i < n; i++)
                printf(" %s %d %s", l[i], sd_bus_track_count_name(t, l[i]), N(sd_bus_track_contains(t, l[i])));
        printf(" recursive %d\n", sd_bus_track_get_recursive(t));
}

static int track_sender(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        sd_bus_track *t = tracks[0];
        R(sd_bus_track_count_sender(t, m));
        R(sd_bus_track_remove_sender(t, m));
        R(sd_bus_track_add_sender(t, m));
        R(sd_bus_track_add_sender(t, m));
        R(sd_bus_track_count_sender(t, m));
        print_track(t);
        R(sd_bus_track_remove_sender(t, m));
        R(sd_bus_track_count_sender(t, m));
        callbacks++;
        return 0;
}

static void open_third(void) {
        OK(sd_bus_open_user(&all[2]));
        OK(sd_bus_request_name(all[2], "third.name", 0));
        OK(sd_bus_request_name(all[2], "another.third.name", 0));
}

static void tracking(void) {
        sd_bus *a = all[0];
        sd_bus_track *t = NULL;
        open_third();
        R(sd_bus_track_new(a, &t, on_track, "one"));
        printf("%d %s\n", sd_bus_track_get_bus(t) == a, (char *) sd_bus_track_get_userdata(t));
        print_track(t);
        printf("%p\n", (void *) sd_bus_track_next(t));
        R(sd_bus_track_add_name(t, "third.name"));
        R(sd_bus_track_add_name(t, "third.name"));
        R(sd_bus_track_add_name(t, "another.third.name"));
        R(sd_bus_track_add_name(t, "a.name"));
        R(sd_bus_track_add_name(t, "no.such.name"));
        R(sd_bus_track_add_name(t, "x"));
        R(sd_bus_track_add_name(t, NULL));
        R(sd_bus_track_add_name(NULL, "a.name"));
        print_track(t);
        R(sd_bus_track_set_recursive(t, 1));
        R(sd_bus_track_remove_name(t, "third.name"));
        R(sd_bus_track_remove_name(t, "third.name"));
        R(sd_bus_track_remove_name(t, "never.added"));
        R(sd_bus_track_remove_name(t, "x"));
        R(sd_bus_track_remove_name(t, NULL));
        R(sd_bus_track_count_name(t, "x"));
        R(sd_bus_track_count_name(t, "third.name"));
        R(sd_bus_track_count_name(t, NULL));
        printf("%s\n", N(sd_bus_track_contains(t, "x")));
        printf("%s %s\n", (char *) sd_bus_track_set_userdata(t, "new"), (char *) sd_bus_track_get_userdata(t));
        sd_bus_destroy_t callback;
        R(sd_bus_track_get_destroy_callback(t, &callback));
        R(sd_bus_track_set_destroy_callback(t, destroyed));
        R(sd_bus_track_get_destroy_callback(t, &callback));
        printf("%d\n", callback == destroyed);
        sd_bus_track *same = sd_bus_track_ref(t);
        printf("%d %p\n", same == t, (void *) sd_bus_track_unref(same));
        /* All names are gone, which is told once, also if we took them away ourselves. */
        callbacks = 0;
        R(sd_bus_track_remove_name(t, "another.third.name"));
        R(sd_bus_track_remove_name(t, "a.name"));
        R(sd_bus_track_remove_name(t, "no.such.name"));
        print_track(t);
        UNTIL(callbacks == 1);
        printf("%p\n", (void *) sd_bus_track_unref(t));

        for (int recursive = 0; recursive < 2; recursive++)
                for (mode = 0; mode < 5; mode++) {
                        printf("recursive %d mode %d\n", recursive, mode);
                        if (!all[2])
                                open_third();
                        for (int i = 0; i < 3; i++) {
                                static const char *const l[] = { "0", "1", "2" };
                                OK(sd_bus_track_new(a, &tracks[i], on_track, (void *) l[i]));
                                OK(sd_bus_track_set_destroy_callback(tracks[i], destroyed));
                                OK(sd_bus_track_set_recursive(tracks[i], recursive));
                                OK(sd_bus_track_set_recursive(tracks[i], recursive));
                        }
                        OK(sd_bus_track_add_name(tracks[0], "third.name"));
                        OK(sd_bus_track_add_name(tracks[0], "third.name"));
                        OK(sd_bus_track_add_name(tracks[0], "another.third.name"));
                        OK(sd_bus_track_add_name(tracks[1], "third.name"));
                        if (mode == 4)
                                OK(sd_bus_track_add_name(tracks[1], "a.name"));
                        callbacks = 0;
                        all[2] = sd_bus_flush_close_unref(all[2]);
                        UNTIL(callbacks > 0);
                        one_more();
                        for (int i = 0; i < 3; i++)
                                tracks[i] = sd_bus_track_unref(tracks[i]);
                        printf("%d callbacks\n", callbacks);
                }

        mode = 0;
        callbacks = 0;
        OK(sd_bus_track_new(all[1], &tracks[0], NULL, NULL));
        OK(sd_bus_track_set_recursive(tracks[0], 1));
        OK(sd_bus_add_object(all[1], NULL, "/track", track_sender, NULL));
        OK(sd_bus_call_method_async(a, NULL, "z.name", "/track", "an.Interface", "Method", print_message, "track", NULL));
        UNTIL(callbacks == 2);
        R(sd_bus_track_set_recursive(NULL, 1));
        tracks[0] = sd_bus_track_unref(tracks[0]);

        R(sd_bus_track_new(NULL, &t, NULL, NULL));
        R(sd_bus_track_new(a, NULL, NULL, NULL));
        R(sd_bus_track_get_recursive(NULL));
        R(sd_bus_track_count(NULL));
        R(sd_bus_track_count_name(NULL, "a.b"));
        R(sd_bus_track_count_sender(NULL, NULL));
        R(sd_bus_track_add_sender(NULL, NULL));
        R(sd_bus_track_remove_sender(NULL, NULL));
        R(sd_bus_track_remove_name(NULL, "a.b"));
        R(sd_bus_track_set_destroy_callback(NULL, NULL));
        R(sd_bus_track_get_destroy_callback(NULL, NULL));
        printf("%p %p %p %p %p %p %p %p\n", (void *) sd_bus_track_first(NULL), (void *) sd_bus_track_next(NULL), (void *) sd_bus_track_contains(NULL, "a.b"), (void *) sd_bus_track_ref(NULL), (void *) sd_bus_track_unref(NULL),
               (void *) sd_bus_track_get_bus(NULL), sd_bus_track_get_userdata(NULL), sd_bus_track_set_userdata(NULL, NULL));

        /* The connection goes away before the track. */
        sd_bus *b = NULL;
        OK(sd_bus_open_user(&b));
        OK(sd_bus_track_new(b, &t, on_track, "of a closed connection"));
        OK(sd_bus_track_add_name(t, "a.name"));
        sd_bus_close(b);
        while (sd_bus_process(b, NULL) > 0);
        print_track(t);
        R(sd_bus_track_add_name(t, "z.name"));
        sd_bus_track_unref(t);
        sd_bus_unref(b);
}

static void monitoring(void) {
        sd_bus *b = NULL;
        sd_bus_message *m = NULL;
        OK(sd_bus_new(&b));
        OK(sd_bus_set_address(b, getenv("DBUS_SESSION_BUS_ADDRESS")));
        OK(sd_bus_set_bus_client(b, 1));
        OK(sd_bus_set_monitor(b, 1));
        OK(sd_bus_negotiate_creds(b, 1, _SD_BUS_CREDS_ALL));
        OK(sd_bus_start(b));
        about(b);
        OK(sd_bus_call_method(b, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus.Monitoring", "BecomeMonitor", NULL, NULL, "asu", 0, 0));
        R(sd_bus_is_monitor(b));
        OK(sd_bus_emit_signal(all[0], "/signal", "an.Interface", "Monitored", "s", "x"));
        OK(sd_bus_flush(all[0]));
        for (bool done = false; !done;) {
                OK(sd_bus_process(b, &m));
                if (m) {
                        printf("monitor: %s %s from %s\n", N(sd_bus_message_get_path(m)), N(sd_bus_message_get_member(m)), N(sd_bus_message_get_sender(m)));
                        done = sd_bus_message_is_signal(m, "an.Interface", "Monitored") > 0;
                } else
                        OK(sd_bus_wait(b, UINT64_MAX));
                m = sd_bus_message_unref(m);
        }
        /* A monitor says nothing. */
        R(sd_bus_emit_signal(b, "/signal", "an.Interface", "Monitored", "s", "x"));
        sd_bus_flush_close_unref(b);
}

/* The bus itself goes away. */
static void the_end(pid_t pid) {
        kill(pid, SIGKILL);
        waitpid(pid, NULL, 0);
        for (int i = 0; i < 2; i++) {
                int r;
                do
                        r = sd_bus_process(all[i], NULL) ?: sd_bus_wait(all[i], UINT64_MAX);
                while (r >= 0);
                printf("%d open %d\n", r, sd_bus_is_open(all[i]));
                R(sd_bus_request_name(all[i], "a.b", 0));
        }
}

int main(void) {
        begin();
        if (!getenv("DBUS_DAEMON")) {
                puts("left out, since there is no $DBUS_DAEMON");
                return 0;
        }
        pid_t pid = start_daemon();
        opening();
        OK(sd_bus_open_user(&all[0]));
        OK(sd_bus_open_user(&all[1]));
        names();
        credentials();
        messages();
        tracking();
        monitoring();
        the_end(pid);
        for (size_t i = 0; i < ELEMENTS(all); i++)
                sd_bus_flush_close_unref(all[i]);
        stop_daemon(pid);
        return 0;
}
