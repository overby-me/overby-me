/* small-modules.c: calls the small modules of the libsystemd it is linked to and prints every result. Run once with each library and compare.
 * Reads only: no notifications to a real manager, no writes outside of a pipe and sockets of its own. */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <unistd.h>
#include <systemd/sd-daemon.h>
#include <systemd/sd-hwdb.h>
#include <systemd/sd-id128.h>
#include <systemd/sd-login.h>
#include <systemd/sd-path.h>

#define P(call) printf("%-90s = %d\n", #call, (int) (call))
#define NO ((void *) -1)

static void show_s(const char *what, int r, char *s) {
        printf("%-60s = %d %s\n", what, r, s == NO ? "(untouched)" : s ? s : "(null)");
        if (s != NO)
                free(s);
}
#define S(call_before, ...) do { char *out_ = NO; int r_ = call_before(__VA_ARGS__, &out_); show_s(#call_before "(" #__VA_ARGS__ ")", r_, out_); } while (0)

static void show_l(const char *what, int r, char **l) {
        printf("%-60s = %d", what, r);
        if (l == NO)
                printf(" (untouched)");
        else if (!l)
                printf(" (null)");
        else {
                for (char **i = l; *i; i++) {
                        printf(" [%s]", *i);
                        free(*i);
                }
                free(l);
        }
        putchar('\n');
}
#define L(f, ...) do { char **out_ = NO; int r_ = f(__VA_ARGS__, &out_); show_l(#f "(" #__VA_ARGS__ ")", r_, out_); } while (0)
#define L0(f) do { char **out_ = NO; int r_ = f(&out_); show_l(#f, r_, out_); } while (0)
#define N(t, f, ...) do { t out_ = 42; int r_ = f(__VA_ARGS__, &out_); printf("%-60s = %d %llu\n", #f "(" #__VA_ARGS__ ")", r_, (unsigned long long) out_); } while (0)

static void id(void) {
        static const char *const texts[] = {
                "0123456789abcdef0123456789ABCDEF", "01234567-89ab-cdef-0123-456789abcdef", "urn:uuid:01234567-89ab-cdef-0123-456789abcdef",
                "URN:UUID:0123456789abcdef0123456789abcdef", "01234567-89abcdef0123456789abcdef", "0123456789ab-cdef0123456789abcdef",
                "0123456789abcdef0123456789abcde", "0123456789abcdef0123456789abcdef0", "", "x", "\xff\xfe", "0123456789abcdef0123456789abcdef-",
        };
        sd_id128_t a = SD_ID128_MAKE(01,02,03,04,05,06,07,08,09,0a,0b,0c,0d,0e,0f,10), b;
        char buf[SD_ID128_UUID_STRING_MAX];
        for (size_t i = 0; i < sizeof(texts) / sizeof(*texts); i++) {
                b = a;
                int r = sd_id128_from_string(texts[i], &b);
                printf("from_string(%s) = %d %s, equal %d\n", texts[i], r, SD_ID128_TO_STRING(b), sd_id128_string_equal(texts[i], a));
        }
        P(sd_id128_from_string(NULL, &b));
        P(sd_id128_from_string("0123456789abcdef0123456789abcdef", NULL));
        P(sd_id128_string_equal(NULL, a));
        P(sd_id128_string_equal("01020304-0506-0708-090a-0b0c0d0e0f10", a));
        puts(sd_id128_to_uuid_string(a, buf));
        P(sd_id128_get_machine(&b)); puts(SD_ID128_TO_STRING(b));
        P(sd_id128_get_boot(&b)); puts(SD_ID128_TO_STRING(b));
        P(sd_id128_get_machine(NULL));
        P(sd_id128_get_machine_app_specific(a, &b)); puts(SD_ID128_TO_STRING(b));
        P(sd_id128_get_boot_app_specific(a, &b)); puts(SD_ID128_TO_STRING(b));
        P(sd_id128_get_app_specific(b, a, &b)); puts(SD_ID128_TO_STRING(b));
        P(sd_id128_get_app_specific(a, SD_ID128_NULL, &b));
        P(sd_id128_get_app_specific(a, SD_ID128_NULL, NULL));
        P(sd_id128_get_machine_app_specific(SD_ID128_NULL, &b));
        P(sd_id128_get_machine_app_specific(a, NULL));
        P(sd_id128_randomize(NULL));
        P(sd_id128_randomize(&b)); printf("version %d variant %x\n", b.bytes[6] >> 4, b.bytes[8] >> 6);
        unsetenv("INVOCATION_ID");
        P(sd_id128_get_invocation(&b));
        setenv("INVOCATION_ID", "junk", 1);
        P(sd_id128_get_invocation(&b));
        setenv("INVOCATION_ID", "00000000000000000000000000000000", 1);
        P(sd_id128_get_invocation(&b));
        setenv("INVOCATION_ID", "0123456789abcdef0123456789abcdef", 1);
        P(sd_id128_get_invocation(&b)); puts(SD_ID128_TO_STRING(b));
        P(sd_id128_get_invocation_app_specific(a, &b)); puts(SD_ID128_TO_STRING(b));
}

static int server(int family, int type, const void *sa, socklen_t l, int backlog) {
        int fd = socket(family, type | SOCK_CLOEXEC, 0);
        if (bind(fd, sa, l) < 0 || (backlog && listen(fd, 1) < 0))
                perror("server");
        return fd;
}

static void daemon_sockets(void) {
        int fds[2], null = open("/dev/null", O_RDWR | O_CLOEXEC), reg = open("/etc/passwd", O_RDONLY | O_CLOEXEC);
        if (pipe(fds) < 0)
                return;
        P(sd_booted());
        P(sd_is_fifo(fds[0], NULL)); P(sd_is_fifo(null, NULL)); P(sd_is_fifo(fds[0], "/nonexistent")); P(sd_is_fifo(fds[0], "/etc/passwd"));
        P(sd_is_fifo(-1, NULL)); P(sd_is_fifo(999, NULL)); P(sd_is_fifo(fds[0], "/etc/passwd/x")); P(sd_is_fifo(null, "/nonexistent"));
        P(sd_is_special(null, NULL)); P(sd_is_special(null, "/dev/null")); P(sd_is_special(null, "/dev/zero")); P(sd_is_special(null, "/etc/passwd"));
        P(sd_is_special(reg, "/etc/passwd")); P(sd_is_special(reg, "/etc/group")); P(sd_is_special(reg, "/dev/null")); P(sd_is_special(fds[0], "/x"));
        char name[64];
        snprintf(name, sizeof(name), "/oxidized-\xff-%d", getpid());
        mqd_t mq = mq_open(name, O_RDONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600, NULL);
        P(sd_is_mq(mq, name)); P(sd_is_mq(mq, "/\xff")); P(sd_is_mq(mq, NULL)); P(mq_unlink(name)); P(mq_close(mq));
        P(sd_is_mq(null, NULL)); P(sd_is_mq(-1, NULL)); P(sd_is_mq(999, NULL)); P(sd_is_mq(null, "relative")); P(sd_is_mq(-1, "relative"));

        struct sockaddr_in in = { .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) }, got;
        socklen_t l = sizeof(got);
        int t = server(AF_INET, SOCK_STREAM, &in, sizeof(in), 1);
        getsockname(t, (struct sockaddr *) &got, &l);
        uint16_t port = ntohs(got.sin_port);
        P(sd_is_socket(t, 0, 0, -1)); P(sd_is_socket(t, AF_INET, SOCK_STREAM, 1)); P(sd_is_socket(t, AF_INET, SOCK_STREAM, 0)); P(sd_is_socket(t, AF_INET, SOCK_DGRAM, 1));
        P(sd_is_socket(t, AF_INET6, 0, -1)); P(sd_is_socket(t, -1, 0, -1)); P(sd_is_socket(t, 0, -1, -1)); P(sd_is_socket(-1, -1, -1, -1)); P(sd_is_socket(null, 0, 0, -1)); P(sd_is_socket(t, 0, 0, 7));
        P(sd_is_socket_inet(t, 0, 0, -1, 0)); P(sd_is_socket_inet(t, AF_INET, SOCK_STREAM, 1, port)); P(sd_is_socket_inet(t, AF_INET, 0, 1, port ^ 1)); P(sd_is_socket_inet(t, AF_INET6, 0, 1, port));
        P(sd_is_socket_inet(t, AF_UNIX, 0, 1, 0)); P(sd_is_socket_inet(null, 0, 0, -1, 0)); P(sd_is_socket_inet(t, 0, -1, -1, 0));
        P(sd_is_socket_sockaddr(t, 0, (void *) &got, sizeof(got), 1)); P(sd_is_socket_sockaddr(t, 0, (void *) &in, sizeof(in), -1));
        P(sd_is_socket_sockaddr(t, 0, (void *) &got, 1, -1)); P(sd_is_socket_sockaddr(t, 0, (void *) &got, 2, -1)); P(sd_is_socket_sockaddr(t, 0, NULL, 0, -1));
        got.sin_addr.s_addr ^= 1; P(sd_is_socket_sockaddr(t, 0, (void *) &got, sizeof(got), 1));
        struct sockaddr_in6 in6 = { .sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT };
        P(sd_is_socket_sockaddr(t, 0, (void *) &in6, sizeof(in6), 1));
        int t6 = server(AF_INET6, SOCK_STREAM, &in6, sizeof(in6), 1);
        P(sd_is_socket_sockaddr(t6, 0, (void *) &in6, sizeof(in6), 1)); in6.sin6_scope_id = 1; P(sd_is_socket_sockaddr(t6, 0, (void *) &in6, sizeof(in6), 1));
        in6.sin6_scope_id = 0; in6.sin6_flowinfo = 1; P(sd_is_socket_sockaddr(t6, 0, (void *) &in6, sizeof(in6), 1));
        P(sd_is_socket_inet(t6, AF_INET6, 0, 1, 0));

        struct sockaddr_un un = { .sun_family = AF_UNIX }; got.sin_family = AF_UNIX;
        P(sd_is_socket_sockaddr(t, 0, (void *) &un, sizeof(un), 1));
        int n = snprintf(un.sun_path + 1, sizeof(un.sun_path) - 1, "oxidized-small-%d", getpid());
        int a = server(AF_UNIX, SOCK_STREAM, &un, offsetof(struct sockaddr_un, sun_path) + 1 + n, 1), pair[2];
        P(sd_is_socket_unix(a, 0, 1, un.sun_path, n + 1)); P(sd_is_socket_unix(a, 0, 1, un.sun_path, n)); P(sd_is_socket_unix(a, 0, 1, un.sun_path, 0)); P(sd_is_socket_unix(a, 0, 1, NULL, 0));
        P(sd_is_socket_unix(a, SOCK_DGRAM, 1, NULL, 0)); P(sd_is_socket_unix(t, 0, 1, NULL, 0)); P(sd_is_socket_unix(a, -1, 1, NULL, 0)); P(sd_is_socket_unix(-1, 0, 1, NULL, 0));
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, pair) == 0) {
                P(sd_is_socket_unix(pair[0], 0, 0, "", 0)); P(sd_is_socket_unix(pair[0], 0, 0, "x", 0));
                S(sd_peer_get_cgroup, pair[0]); S(sd_peer_get_session, pair[0]); S(sd_peer_get_unit, pair[0]); S(sd_peer_get_user_unit, pair[0]);
                S(sd_peer_get_slice, pair[0]); S(sd_peer_get_user_slice, pair[0]); S(sd_peer_get_machine_name, pair[0]); N(uid_t, sd_peer_get_owner_uid, pair[0]);
        }
        S(sd_peer_get_session, null); S(sd_peer_get_slice, null); S(sd_peer_get_cgroup, t); S(sd_peer_get_unit, -1);

        int pidfd = (int) syscall(SYS_pidfd_open, getpid(), 0);
        uint64_t inode = 0;
        P(sd_pidfd_get_inode_id(pidfd, &inode)); printf("inode %s\n", inode ? "set" : "0");
        P(sd_pidfd_get_inode_id(null, &inode)); P(sd_pidfd_get_inode_id(-1, &inode)); P(sd_pidfd_get_inode_id(999, &inode)); P(sd_pidfd_get_inode_id(pidfd, NULL));
        S(sd_pidfd_get_cgroup, pidfd); S(sd_pidfd_get_session, pidfd); S(sd_pidfd_get_unit, pidfd); S(sd_pidfd_get_slice, pidfd); S(sd_pidfd_get_slice, null); S(sd_pidfd_get_slice, -1);
        N(uid_t, sd_pidfd_get_owner_uid, pidfd);
}

static void notify_to(int type, int with_fds) {
        struct sockaddr_un un = { .sun_family = AF_UNIX };
        char path[64], buf[512];
        int n = snprintf(path, sizeof(path), "@oxidized-notify-%d", getpid()), fds[2] = { 0, 1 };
        memcpy(un.sun_path, path, n); un.sun_path[0] = 0;
        int fd = server(AF_UNIX, type, &un, offsetof(struct sockaddr_un, sun_path) + n, 0);
        setenv("NOTIFY_SOCKET", path, 1);
        P(sd_notify(0, "READY=1\nSTATUS=\xff\xfe not UTF-8"));
        P(sd_notifyf(0, "STATUS=%s %d %.2f %llu %c", "text", -5, 2.5, 18446744073709551615ULL, 'x'));
        P(sd_pid_notifyf(0, 0, "MAINPID=%lu\nERRNO=%i", 77UL, 5));
        P(sd_pid_notify(getpid(), 0, "A=1"));
        if (with_fds) {
                P(sd_pid_notify_with_fds(0, 0, "FDSTORE=1", fds, 2));
                P(sd_pid_notifyf_with_fds(0, 0, fds, 1, "FDSTORE=%d", 1));
        }
        for (;;) {
                char control[256] = {};
                struct iovec iov = { buf, sizeof(buf) - 1 };
                struct msghdr m = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control) };
                ssize_t k = recvmsg(fd, &m, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
                if (k < 0)
                        break;
                buf[k] = 0;
                int n_fds = 0;
                for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c))
                        if (c->cmsg_type == SCM_RIGHTS) {
                                n_fds = (int) ((c->cmsg_len - CMSG_LEN(0)) / sizeof(int));
                                for (int i = 0; i < n_fds; i++)
                                        close(((int *) CMSG_DATA(c))[i]);
                        }
                printf("received %zd bytes and %d descriptors: %s\n", k, n_fds, buf);
        }
        P(sd_notify(0, NULL)); P(sd_pid_notify_with_fds(0, 0, "X=1", NULL, 1)); P(sd_notifyf(0, NULL)); P(sd_pid_notify_with_fds(0, 0, "X=1", fds, 254));
        fds[0] = 999; P(sd_pid_notify_with_fds(0, 0, "X=1", fds, 1)); fds[0] = -1; P(sd_pid_notify_with_fds(0, 0, "X=1", fds, 1));
        P(sd_notify_barrier(0, 1000));
        P(sd_notify(1, "LAST=1")); printf("NOTIFY_SOCKET %s\n", getenv("NOTIFY_SOCKET") ? "still set" : "unset");
        P(sd_notify(0, "NOBODY=1")); P(sd_notify_barrier(1, 0)); P(sd_notify(0, NULL));
        static const char *const bad[] = { "relative", "", "@", "/nonexistent/x", "vsock:1", "vsock-stream:4294967295:5", "vsock:1:x" };
        for (size_t i = 0; i < sizeof(bad) / sizeof(*bad); i++) {
                setenv("NOTIFY_SOCKET", bad[i], 1);
                printf("NOTIFY_SOCKET=%s: %d\n", bad[i], sd_notify(1, "X=1"));
        }
        close(fd);
}

static void environment(void) {
        static const char *const v[][6] = { /* PID, FDS, NAMES, PIDFDID */
                { NULL, "1", NULL }, { "1", "1", NULL }, { "self", NULL, NULL }, { "self", "0", NULL }, { "self", "-1", NULL }, { "self", "x", NULL }, { "x", "1", NULL },
                { "self", "900", NULL }, { "self", "2", NULL }, { "self", "2", "a:b" }, { "self", "2", "a" }, { "self", "2", "a::b" }, { "self", "2", ":" }, { "self", "1", "" },
                { "self", "2147483647", NULL }, { "self", "1", "a", "5" }, { "self", "1", "a", "x" },
        };
        char self[16];
        snprintf(self, sizeof(self), "%d", getpid());
        dup2(0, 3); dup2(0, 4);
        for (size_t i = 0; i < sizeof(v) / sizeof(*v); i++)
                for (int k = 0; k < 3; k++) {
                        static const char *const names[] = { "LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES", "LISTEN_PIDFDID" };
                        for (int j = 0; j < 4; j++)
                                if (v[i][j])
                                        setenv(names[j], strcmp(v[i][j], "self") ? v[i][j] : self, 1);
                                else
                                        unsetenv(names[j]);
                        printf("%zu ", i);
                        if (k == 0) P(sd_listen_fds(0));
                        else if (k == 1) P(sd_listen_fds_with_names(1, NULL));
                        else L(sd_listen_fds_with_names, 1);
                        printf("   %s\n", getenv("LISTEN_FDS") ? "set" : "unset");
                }
        static const char *const w[][2] = { { NULL, NULL }, { "5000", NULL }, { "5000", "1" }, { "5000", "self" }, { "0", NULL }, { "x", NULL }, { "18446744073709551615", NULL }, { "5000", "x" } };
        for (size_t i = 0; i < sizeof(w) / sizeof(*w); i++) {
                if (w[i][0]) setenv("WATCHDOG_USEC", w[i][0], 1); else unsetenv("WATCHDOG_USEC");
                if (w[i][1]) setenv("WATCHDOG_PID", strcmp(w[i][1], "self") ? w[i][1] : self, 1); else unsetenv("WATCHDOG_PID");
                N(uint64_t, sd_watchdog_enabled, 0);
                P(sd_watchdog_enabled(1, NULL)); P(sd_watchdog_enabled(1, NULL));
        }
}

static void logins(void) {
        static const char *const sessions[] = { NULL, "", "/", "nosuchsession", "\xff" };
        static const pid_t pids[] = { 0, 1, -1, 2, 999999999 };
        for (size_t i = 0; i < sizeof(pids) / sizeof(*pids); i++) {
                pid_t p = pids[i];
                printf("-- pid %d\n", p);
                S(sd_pid_get_session, p); S(sd_pid_get_unit, p); S(sd_pid_get_user_unit, p); S(sd_pid_get_slice, p); S(sd_pid_get_user_slice, p);
                S(sd_pid_get_machine_name, p); S(sd_pid_get_cgroup, p); N(uid_t, sd_pid_get_owner_uid, p); P(sd_pid_get_cgroup(p, NULL)); P(sd_pid_get_unit(p, NULL));
        }
        char **all = NULL;
        int n = sd_get_sessions(&all);
        for (int i = 0; i < n + 5; i++) {
                const char *s = i < 5 ? sessions[i] : all[i - 5];
                printf("-- session %s\n", s ? s : "(null)");
                S(sd_session_get_state, s); S(sd_session_get_username, s); S(sd_session_get_seat, s); S(sd_session_get_tty, s); S(sd_session_get_service, s);
                S(sd_session_get_type, s); S(sd_session_get_class, s); S(sd_session_get_desktop, s); S(sd_session_get_display, s); S(sd_session_get_remote_user, s);
                S(sd_session_get_remote_host, s); N(uid_t, sd_session_get_uid, s); N(uint64_t, sd_session_get_start_time, s); N(unsigned, sd_session_get_vt, s);
                N(pid_t, sd_session_get_leader, s); L(sd_session_get_extra_device_access, s); P(sd_session_is_active(s)); P(sd_session_is_remote(s)); P(sd_session_get_uid(s, NULL));
        }
        static const uid_t uids[] = { 0, 1000, 12345, (uid_t) -1 };
        for (size_t i = 0; i < 4; i++) {
                uid_t u = uids[i];
                printf("-- uid %u\n", u);
                S(sd_uid_get_state, u); S(sd_uid_get_display, u); N(uint64_t, sd_uid_get_login_time, u);
                for (int a = -1; a < 3; a++) {
                        L(sd_uid_get_sessions, u, a); L(sd_uid_get_seats, u, a); P(sd_uid_get_sessions(u, a, NULL)); P(sd_uid_is_on_seat(u, a, "seat0")); P(sd_uid_is_on_seat(u, a, "../x")); P(sd_uid_is_on_seat(u, a, NULL));
                }
        }
        static const char *const seats[] = { "seat0", "seat-none", NULL, "a/b", "" };
        for (size_t i = 0; i < 5; i++) {
                const char *s = seats[i];
                printf("-- seat %s\n", s ? s : "(null)");
                char *active = NO, **l = NO; uid_t u = 42, *us = NO; unsigned k = 42;
                int r = sd_seat_get_active(s, &active, &u); printf("%u ", u); show_s("active", r, active);
                P(sd_seat_get_active(s, NULL, NULL)); P(sd_seat_get_active(s, NULL, &u));
                r = sd_seat_get_sessions(s, &l, &us, &k); show_l("sessions", r, l);
                printf("%u uids:", k); if (us == NO) puts(" (untouched)"); else if (!us) puts(" (null)"); else { for (unsigned j = 0; j < k; j++) printf(" %u", us[j]); putchar('\n'); free(us); }
                P(sd_seat_get_sessions(s, NULL, NULL, NULL)); P(sd_seat_can_tty(s)); P(sd_seat_can_graphical(s)); P(sd_seat_can_multi_session(s));
        }
        L0(sd_get_seats); L0(sd_get_sessions); L0(sd_get_machine_names); P(sd_get_uids(NULL)); P(sd_get_seats(NULL)); P(sd_get_machine_names(NULL));
        uid_t *us = NO; int r = sd_get_uids(&us); printf("uids %d:", r); for (int i = 0; i < r; i++) printf(" %u", us[i]); putchar('\n');
        S(sd_machine_get_class, ".host"); S(sd_machine_get_class, NULL); S(sd_machine_get_class, "nosuchmachine"); S(sd_machine_get_class, "a/b");
        int *ifs = NO; P(sd_machine_get_ifindices(".host", &ifs)); P(sd_machine_get_ifindices(NULL, &ifs)); P(sd_machine_get_ifindices("nosuchmachine", &ifs)); P(ifs == NO);

        static const char *const c[] = { "seat", "session", "uid", "machine", "nonsense", "", NULL };
        for (size_t i = 0; i < 7; i++) {
                sd_login_monitor *m = NO;
                r = sd_login_monitor_new(c[i], &m);
                printf("monitor %s = %d %s\n", c[i] ? c[i] : "(null)", r, m == NO ? "(untouched)" : "set");
                if (r < 0) continue;
                uint64_t t = 1;
                printf("fd %s ", sd_login_monitor_get_fd(m) > 2 ? "good" : "bad"); P(sd_login_monitor_get_events(m)); P(sd_login_monitor_flush(m)); P(sd_login_monitor_get_timeout(m, &t)); P(t == UINT64_MAX); P(sd_login_monitor_get_timeout(m, NULL));
                P(sd_login_monitor_unref(m) == NULL);
        }
        P(sd_login_monitor_new("seat", NULL)); P(sd_login_monitor_get_fd(NULL)); P(sd_login_monitor_flush(NULL)); P(sd_login_monitor_unref(NULL) == NULL);
}

static void paths(void) {
        for (int with_env = 0; with_env < 2; with_env++) {
                if (with_env) {
                        setenv("XDG_CONFIG_HOME", "/c//d/", 1); setenv("XDG_DATA_DIRS", "/a:/b", 1); setenv("XDG_CONFIG_DIRS", "relative:/x", 1); setenv("PATH", "/p1:/p2", 1); setenv("XDG_RUNTIME_DIR", "/rt", 1);
                }
                for (uint64_t t = 0; t <= _SD_PATH_MAX + 1; t++) {
                        printf("%llu ", (unsigned long long) t); S(sd_path_lookup, t, NULL);
                        printf("%llu ", (unsigned long long) t); S(sd_path_lookup, t, "a//b/");
                        printf("%llu ", (unsigned long long) t); L(sd_path_lookup_strv, t, "/s");
                        printf("%llu ", (unsigned long long) t); L(sd_path_lookup_strv, t, NULL);
                }
        }
        S(sd_path_lookup, SD_PATH_SYSTEM_SHARED, "a\xff/\xc3\xa4"); L(sd_path_lookup_strv, SD_PATH_SEARCH_SHARED, "/\xe4//"); S(sd_path_lookup, SD_PATH_SEARCH_SHARED, "\xff"); S(sd_path_lookup, UINT64_MAX, "\xff");
        S(sd_path_lookup, UINT64_MAX, NULL); P(sd_path_lookup(0, NULL, NULL)); P(sd_path_lookup_strv(0, NULL, NULL));
}

static void hardware(const char *bin) {
        static const char *const modalias[] = { "usb:v046DpC52B", "pci:v00008086d00001C03sv*", "evdev:input:b0003v046Dp4024", "mouse:usb:v046dpc24e:name:Logitech:", "OUI:0050C2", "", "nothing", "\xff" };
        sd_hwdb *h = NO;
        const char *k, *v;
        P(sd_hwdb_new_from_path("/nonexistent", &h)); P(sd_hwdb_new_from_path("", &h)); P(sd_hwdb_new_from_path(NULL, &h)); P(sd_hwdb_new_from_path("/etc/passwd", &h)); P(h == NO);
        char dir[] = "/tmp/oxidized-\xff-XXXXXX", link[64];
        if (!mkdtemp(dir)) return;
        snprintf(link, sizeof(link), "%s/\xfe.bin", dir);
        P(sd_hwdb_new_from_path(link, &h)); P(symlink(bin, link)); P(sd_hwdb_new_from_path(link, &h));
        if (h == NO) return;
        P(sd_hwdb_unref(h) == NULL); P(unlink(link)); P(rmdir(dir));
        P(sd_hwdb_new_from_path(bin, &h));
        if (h == NO) return;
        P(sd_hwdb_enumerate(h, &k, &v));
        for (size_t i = 0; i < 8; i++) {
                printf("seek(%s) = %d\n", modalias[i], sd_hwdb_seek(h, modalias[i]));
                while (sd_hwdb_enumerate(h, &k, &v) > 0) printf("  %s=%s\n", k, v);
                v = "untouched";
                int r = sd_hwdb_get(h, modalias[i], "ID_VENDOR_FROM_DATABASE", &v); printf("get = %d %s\n", r, v);
                P(sd_hwdb_enumerate(h, &k, &v));
        }
        P(sd_hwdb_get(h, NULL, "x", &v)); P(sd_hwdb_get(h, "x", "x", NULL)); P(sd_hwdb_seek(NULL, "x")); P(sd_hwdb_enumerate(h, NULL, &v)); P(sd_hwdb_enumerate(NULL, &k, &v));
        P(sd_hwdb_ref(h) == h); P(sd_hwdb_unref(h) == NULL); P(sd_hwdb_seek(h, "OUI:0050C2")); P(sd_hwdb_unref(h) == NULL); P(sd_hwdb_ref(NULL) == NULL);
}

int main(void) {
        setvbuf(stdout, NULL, _IONBF, 0);
        environment(); /* first, while 3 and 4 are free */
        id();
        daemon_sockets();
        notify_to(SOCK_DGRAM, 1);
        logins();
        paths();
        const char *bin = getenv("HWDB_BIN");
        if (bin)
                hardware(bin);
        return 0;
}
