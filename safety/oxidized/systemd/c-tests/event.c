/* event.c: runs event loops with sources of every type and prints what is called, in which order, and every return value.
 *
 * Uses children, pipes and files of its own only. What depends on time is printed as "in time" or not, with wide margins. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/inotify.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <systemd/sd-event.h>

#define P(call) printf("%-100s = %d\n", #call, (int) (call))
#define MSEC 1000ULL
#define SEC 1000000ULL
/* An address that is no source. */
#define NO ((void *) -1)

static uint64_t now(clockid_t c) {
        struct timespec ts;
        clock_gettime(c, &ts);
        return (uint64_t) ts.tv_sec * SEC + (uint64_t) ts.tv_nsec / 1000;
}

static int called;

static int on_plain(sd_event_source *s, void *userdata) {
        printf("  plain %s\n", (const char *) userdata);
        called++;
        return 0;
}

static int on_fail(sd_event_source *s, void *userdata) {
        printf("  fails %s\n", (const char *) userdata);
        called++;
        return -EUCLEAN;
}

static int on_exit_now(sd_event_source *s, void *userdata) {
        printf("  exits %s\n", (const char *) userdata);
        return sd_event_exit(sd_event_source_get_event(s), 7);
}

static int on_io(sd_event_source *s, int fd, uint32_t revents, void *userdata) {
        char buf[64];
        ssize_t n = revents & EPOLLIN ? read(fd, buf, sizeof(buf)) : -1;
        printf("  io %s revents %x read %zd\n", (const char *) userdata, revents, n);
        called++;
        return 0;
}

static int on_time(sd_event_source *s, uint64_t usec, void *userdata) {
        uint64_t t = 0;
        clockid_t c = -1;
        sd_event_source_get_time(s, &t);
        sd_event_source_get_time_clock(s, &c);
        uint64_t n = 0;
        int r = sd_event_now(sd_event_source_get_event(s), c, &n);
        printf("  time %s clock %d now %d, given the time that was set %d, not too early %d\n", (const char *) userdata, c, r, t == usec, n >= usec);
        called++;
        return 0;
}

static int on_signal(sd_event_source *s, const struct signalfd_siginfo *si, void *userdata) {
        printf("  signal %s %u from us %d, source %d\n", (const char *) userdata, si->ssi_signo, si->ssi_pid == (uint32_t) getpid(), sd_event_source_get_signal(s));
        called++;
        return 0;
}

static int on_child(sd_event_source *s, const siginfo_t *si, void *userdata) {
        pid_t pid = 0;
        sd_event_source_get_child_pid(s, &pid);
        siginfo_t still = {};
        int r = waitid(P_PID, pid, &still, WEXITED | WNOWAIT | WNOHANG);
        printf("  child %s code %d status %d right one %d still there %d\n", (const char *) userdata, si->si_code, si->si_status, si->si_pid == pid, r == 0 && still.si_pid == pid);
        called++;
        return 0;
}

static int on_inotify(sd_event_source *s, const struct inotify_event *ev, void *userdata) {
        printf("  inotify %s mask %x name %s\n", (const char *) userdata, ev->mask, ev->len > 0 ? ev->name : "-");
        called++;
        return 0;
}

static void on_destroy(void *userdata) {
        printf("  destroyed %s\n", (const char *) userdata);
}

/* Until nothing more happens. */
static void run(sd_event *e) {
        int r, n = 0;
        while ((r = sd_event_run(e, 0)) > 0 && ++n < 100)
                ;
        printf("  %d iterations, last %d, state %d\n", n, r, sd_event_get_state(e));
}

static void arguments(void) {
        puts("== arguments");
        sd_event *e = NULL;
        sd_event_source *s = NO;
        uint64_t t = 42;
        int64_t prio = 42;
        int i = 42;
        pid_t pid = 42;
        uint32_t u = 42;
        clockid_t c = 42;
        const char *str = "untouched";
        P(sd_event_new(NULL)); P(sd_event_default(NULL)); P(sd_event_ref(NULL) == NULL); P(sd_event_unref(NULL) == NULL);
        P(sd_event_get_fd(NULL)); P(sd_event_get_fd(SD_EVENT_DEFAULT)); P(sd_event_add_defer(SD_EVENT_DEFAULT, &s, on_plain, NULL)); P(sd_event_run(NULL, 0)); P(sd_event_loop(SD_EVENT_DEFAULT));
        P(sd_event_new(&e));
        P(sd_event_get_state(e)); P(sd_event_get_fd(e) > 2); P(sd_event_get_exit_code(e, &i)); P(sd_event_get_tid(e, &pid)); P(sd_event_get_iteration(e, &t)); P((int) t);
        P(sd_event_get_iteration(e, NULL)); P(sd_event_get_watchdog(e)); P(sd_event_get_exit_on_idle(e)); P(sd_event_now(e, CLOCK_MONOTONIC, &t)); P(sd_event_now(e, CLOCK_PROCESS_CPUTIME_ID, &t)); P(sd_event_now(e, CLOCK_MONOTONIC, NULL));
        P(sd_event_wait(e, 0)); P(sd_event_dispatch(e));
        P(sd_event_add_io(NULL, &s, 0, EPOLLIN, on_io, NULL)); P(sd_event_add_io(e, &s, -1, EPOLLIN, on_io, NULL)); P(sd_event_add_io(e, &s, 0, EPOLLONESHOT, on_io, NULL)); P(sd_event_add_io(e, &s, 999, EPOLLIN, on_io, NULL));
        int reg = open("/etc/passwd", O_RDONLY | O_CLOEXEC);
        P(sd_event_add_io(e, &s, reg, EPOLLIN, on_io, NULL));
        P(sd_event_add_time(e, &s, CLOCK_MONOTONIC, 0, UINT64_MAX, on_time, NULL)); P(sd_event_add_time(e, &s, 77, 0, 0, on_time, NULL)); P(sd_event_add_time(e, &s, CLOCK_PROCESS_CPUTIME_ID, 0, 0, on_time, NULL)); P(sd_event_add_time(e, &s, CLOCK_MONOTONIC_RAW, 0, 0, on_time, NULL));
        P(sd_event_add_time_relative(e, &s, CLOCK_MONOTONIC, UINT64_MAX, 0, on_time, NULL)); P(sd_event_add_time_relative(e, &s, 77, 0, 0, on_time, NULL));
        P(sd_event_add_signal(e, &s, 0, on_signal, NULL)); P(sd_event_add_signal(e, &s, 65, on_signal, NULL)); P(sd_event_add_signal(e, &s, -1, on_signal, NULL)); P(sd_event_add_signal(e, &s, SIGUSR1, on_signal, NULL));
        P(sd_event_add_child(e, &s, 1, WEXITED, on_child, NULL)); P(sd_event_add_child(e, &s, 0, WEXITED, on_child, NULL)); P(sd_event_add_child(e, &s, getpid(), 0, on_child, NULL)); P(sd_event_add_child(e, &s, getpid(), WNOHANG, on_child, NULL)); P(sd_event_add_child(e, &s, 999999999, WEXITED, on_child, NULL)); P(sd_event_add_child(e, &s, getpid(), WSTOPPED, on_child, NULL));
        P(sd_event_add_child_pidfd(e, &s, -1, WEXITED, on_child, NULL)); P(sd_event_add_child_pidfd(e, &s, reg, WEXITED, on_child, NULL));
        P(sd_event_add_exit(e, &s, NULL, NULL));
        P(sd_event_add_inotify(e, &s, NULL, IN_CREATE, on_inotify, NULL)); P(sd_event_add_inotify(e, &s, "/nonexistent", IN_CREATE, on_inotify, NULL)); P(sd_event_add_inotify(e, &s, "/etc", IN_CREATE | IN_MASK_ADD, on_inotify, NULL)); P(sd_event_add_inotify(e, &s, "/etc/passwd", IN_ONLYDIR | IN_CREATE, on_inotify, NULL)); P(sd_event_add_inotify(e, &s, "/etc", 0, on_inotify, NULL));
        P(sd_event_add_inotify_fd(e, &s, -1, IN_CREATE, on_inotify, NULL)); P(sd_event_add_inotify_fd(e, &s, 999, IN_CREATE, on_inotify, NULL));
        P(s == NO);

        P(sd_event_source_ref(NULL) == NULL); P(sd_event_source_unref(NULL) == NULL); P(sd_event_source_disable_unref(NULL) == NULL); P(sd_event_source_get_enabled(NULL, NULL)); P(sd_event_source_get_enabled(NULL, &i)); P(sd_event_source_set_enabled(NULL, SD_EVENT_OFF)); P(sd_event_source_set_enabled(NULL, SD_EVENT_ON)); P(sd_event_source_set_enabled(NULL, 5));
        P(sd_event_source_get_event(NULL) == NULL); P(sd_event_source_get_userdata(NULL) == NULL); P(sd_event_source_set_description(NULL, "x"));

        P(sd_event_add_defer(e, &s, on_plain, (void *) "a"));
        P(sd_event_source_get_description(s, &str)); P(sd_event_source_set_description(s, "one")); P(sd_event_source_set_description(s, "one")); P(sd_event_source_get_description(s, &str)); puts(str); P(sd_event_source_set_description(s, str + 1)); P(sd_event_source_get_description(s, &str)); puts(str); P(sd_event_source_set_description(s, NULL)); P(sd_event_source_set_description(s, NULL)); P(sd_event_source_get_description(s, NULL));
        P(sd_event_source_get_pending(s)); P(sd_event_source_get_enabled(s, &i)); P(i); P(sd_event_source_get_priority(s, &prio)); P((int) prio); P(sd_event_source_get_priority(s, NULL));
        P(sd_event_source_get_io_fd(s)); P(sd_event_source_set_io_fd(s, 0)); P(sd_event_source_set_io_fd(s, -1)); P(sd_event_source_get_io_fd_own(s)); P(sd_event_source_set_io_fd_own(s, 1)); P(sd_event_source_get_io_events(s, &u)); P(sd_event_source_set_io_events(s, EPOLLIN)); P(sd_event_source_get_io_revents(s, &u));
        P(sd_event_source_get_time(s, &t)); P(sd_event_source_set_time(s, 1)); P(sd_event_source_set_time_relative(s, 1)); P(sd_event_source_get_time_accuracy(s, &t)); P(sd_event_source_set_time_accuracy(s, 1)); P(sd_event_source_set_time_accuracy(s, UINT64_MAX)); P(sd_event_source_get_time_clock(s, &c));
        P(sd_event_source_get_signal(s)); P(sd_event_source_get_child_pid(s, &pid)); P(sd_event_source_get_child_pidfd(s)); P(sd_event_source_get_child_pidfd_own(s)); P(sd_event_source_set_child_pidfd_own(s, 1)); P(sd_event_source_get_child_process_own(s)); P(sd_event_source_set_child_process_own(s, 1)); P(sd_event_source_send_child_signal(s, SIGTERM, NULL, 0));
        P(sd_event_source_get_inotify_mask(s, &u)); P(sd_event_source_get_inotify_path(s, &str)); P(sd_event_source_set_memory_pressure_type(s, "some")); P(sd_event_source_set_cpu_pressure_period(s, 1, 2)); P(sd_event_source_set_io_pressure_type(NULL, "some"));
        P(sd_event_source_get_ratelimit(s, &t, &u)); P(sd_event_source_is_ratelimited(s)); P(sd_event_source_leave_ratelimit(s)); P(sd_event_source_set_ratelimit(s, SEC, 5)); P(sd_event_source_get_ratelimit(s, &t, &u)); P((int) t); P((int) u); P(sd_event_source_get_ratelimit(s, NULL, NULL));
        sd_event_destroy_t d = NULL;
        P(sd_event_source_get_destroy_callback(s, &d)); P(sd_event_source_set_destroy_callback(s, on_destroy)); P(sd_event_source_get_destroy_callback(s, &d)); P(d == on_destroy); P(sd_event_source_get_destroy_callback(s, NULL));
        P(sd_event_source_get_floating(s)); P(sd_event_source_set_floating(s, 0)); P(sd_event_source_set_floating(s, 5)); P(sd_event_source_set_floating(s, 1)); P(sd_event_source_set_floating(s, 0));
        P(sd_event_source_get_exit_on_failure(s)); P(sd_event_source_set_exit_on_failure(s, 3)); P(sd_event_source_set_exit_on_failure(s, 1)); P(sd_event_source_get_exit_on_failure(s)); P(sd_event_source_set_exit_on_failure(s, 0));
        P(sd_event_source_get_event(s) == e); P(strcmp(sd_event_source_get_userdata(s), "a")); P(strcmp(sd_event_source_set_userdata(s, (void *) "b"), "a"));
        P(sd_event_source_set_prepare(s, NULL)); P(sd_event_source_unref(s) == NULL);

        P(sd_event_add_exit(e, &s, on_plain, (void *) "exit")); P(sd_event_source_get_pending(s)); P(sd_event_source_set_prepare(s, on_plain)); P(sd_event_source_set_ratelimit(s, SEC, 1)); P(sd_event_source_get_exit_on_failure(s)); P(sd_event_source_set_exit_on_failure(s, 1)); P(sd_event_source_set_priority(s, 5)); P(sd_event_source_unref(s) == NULL);
        P(sd_event_set_exit_on_idle(e, 5)); P(sd_event_get_exit_on_idle(e)); P(sd_event_set_exit_on_idle(e, 0)); P(sd_event_set_signal_exit(e, 1)); P(sd_event_set_signal_exit(e, 1)); P(sd_event_set_signal_exit(e, 0)); P(sd_event_set_signal_exit(e, 0));
        unsetenv("WATCHDOG_USEC"); P(sd_event_set_watchdog(e, 1)); P(sd_event_set_watchdog(e, 0)); setenv("WATCHDOG_USEC", "junk", 1); P(sd_event_set_watchdog(e, 1)); setenv("WATCHDOG_USEC", "20000000", 1); P(sd_event_set_watchdog(e, 5)); P(sd_event_get_watchdog(e)); run(e); P(sd_event_set_watchdog(e, 0)); unsetenv("WATCHDOG_USEC");
        P(sd_event_trim_memory());
        P(sd_event_unref(e) == NULL);
        close(reg);
}

static void order(void) {
        puts("== order");
        static const char *const names[] = { "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l" };
        static const int prio[] = { 5, 0, -3, 0, 5, 0, -3, 100, -100, 0, 0, 5 };
        sd_event *e;
        sd_event_source *s[12], *post[1], *ex[3];
        sd_event_new(&e);
        for (int i = 0; i < 12; i++) {
                sd_event_add_defer(e, &s[i], on_plain, (void *) names[i]);
                sd_event_source_set_priority(s[i], prio[i]);
                sd_event_source_set_destroy_callback(s[i], on_destroy);
        }
        sd_event_add_post(e, &post[0], on_plain, (void *) "post");
        run(e);
        puts("  on for three iterations");
        for (int i = 0; i < 12; i++)
                sd_event_source_set_enabled(s[i], i % 3 ? SD_EVENT_ONESHOT : SD_EVENT_ON);
        for (int i = 0; i < 24; i++)
                sd_event_run(e, 0);
        for (int i = 0; i < 12; i += 3)
                sd_event_source_set_enabled(s[i], SD_EVENT_OFF);
        run(e);
        for (int i = 0; i < 3; i++) {
                sd_event_add_exit(e, &ex[i], i == 1 ? on_fail : on_plain, (void *) names[i]);
                sd_event_source_set_priority(ex[i], -i);
        }
        sd_event_source_set_enabled(s[0], SD_EVENT_ONESHOT); sd_event_source_set_userdata(s[0], (void *) "a"); sd_event_add_defer(e, NULL, on_exit_now, (void *) "now");
        P(sd_event_loop(e)); P(sd_event_get_state(e)); int code = 0; P(sd_event_get_exit_code(e, &code)); P(code);
        P(sd_event_loop(e)); P(sd_event_run(e, 0)); P(sd_event_exit(e, 1)); P(sd_event_add_defer(e, NULL, on_plain, NULL)); P(sd_event_source_set_enabled(s[1], SD_EVENT_OFF)); P(sd_event_source_set_enabled(s[1], SD_EVENT_ON)); P(sd_event_source_set_priority(s[1], 9)); P(sd_event_source_get_pending(s[1]));
        for (int i = 0; i < 12; i++) sd_event_source_unref(s[i]);
        for (int i = 0; i < 3; i++) sd_event_source_unref(ex[i]);
        sd_event_source_unref(post[0]); P(sd_event_unref(e) == NULL);
}

static void io(void) {
        puts("== io");
        sd_event *e;
        sd_event_source *s, *w;
        int p[2], q[2];
        uint32_t u = 0;
        sd_event_new(&e);
        if (pipe2(p, O_CLOEXEC | O_NONBLOCK) < 0 || pipe2(q, O_CLOEXEC | O_NONBLOCK) < 0) return;
        P(sd_event_add_io(e, &s, p[0], EPOLLIN, on_io, (void *) "read")); P(sd_event_add_io(e, NULL, p[0], EPOLLIN, on_io, (void *) "again")); run(e);
        P((int) write(p[1], "abc", 3)); P(sd_event_source_get_io_revents(s, &u)); P(sd_event_prepare(e)); P(sd_event_wait(e, UINT64_MAX)); P(sd_event_source_get_pending(s)); P(sd_event_source_get_io_revents(s, &u)); P(u); P(sd_event_run(e, 0)); P(sd_event_loop(e)); P(sd_event_dispatch(e)); run(e);
        P(sd_event_source_set_enabled(s, SD_EVENT_ONESHOT)); P((int) write(p[1], "abc", 3)); run(e); P((int) write(p[1], "de", 2)); run(e); int en; P(sd_event_source_get_enabled(s, &en)); P(en); P(sd_event_source_set_enabled(s, SD_EVENT_ON)); run(e);
        P(sd_event_source_set_io_fd(s, q[0])); P(sd_event_source_get_io_fd(s) == q[0]); P((int) write(q[1], "x", 1)); run(e); P(sd_event_source_set_io_fd(s, 999)); P(sd_event_source_get_io_fd(s) == q[0]); P(sd_event_source_set_io_events(s, EPOLLIN | EPOLLET)); P(sd_event_source_set_io_events(s, EPOLLONESHOT)); P(sd_event_source_get_io_events(s, &u)); P(u); P(sd_event_source_set_io_events(s, 0)); P((int) write(q[1], "y", 1)); run(e); P(sd_event_source_set_io_events(s, EPOLLIN)); run(e);
        P(sd_event_add_io(e, &w, p[1], EPOLLOUT, on_io, (void *) "write")); P(sd_event_source_set_priority(w, -1)); P(sd_event_source_set_enabled(w, SD_EVENT_ONESHOT)); P((int) write(q[1], "z", 1)); run(e);
        P(sd_event_source_set_io_fd_own(w, 1)); P(sd_event_source_get_io_fd_own(w)); P(sd_event_source_unref(w) == NULL); P(fcntl(p[1], F_GETFD)); run(e);
        P(sd_event_source_set_floating(s, 1)); P(sd_event_source_unref(s) == NULL); P(sd_event_unref(e) == NULL); P(fcntl(q[0], F_GETFD) >= 0);
        close(p[0]); close(q[0]); close(q[1]);
}

static void timers(void) {
        puts("== timers");
        static const clockid_t clocks[] = { CLOCK_MONOTONIC, CLOCK_REALTIME, CLOCK_BOOTTIME };
        static const char *const names[] = { "monotonic", "realtime", "boottime" };
        sd_event *e;
        sd_event_source *s[3], *x;
        uint64_t t = 0, begin = now(CLOCK_MONOTONIC);
        sd_event_new(&e);
        for (int i = 0; i < 3; i++) {
                P(sd_event_add_time_relative(e, &s[i], clocks[i], (uint64_t) (60 - 20 * i) * MSEC, 1, on_time, (void *) names[i]));
                P(sd_event_source_get_time_accuracy(s[i], &t)); P((int) t);
        }
        P(sd_event_add_time(e, &x, CLOCK_MONOTONIC, 0, 0, on_time, (void *) "long ago")); P(sd_event_source_get_time_accuracy(x, &t)); P((int) t); P(sd_event_source_get_time(x, &t)); P((int) t);
        called = 0;
        while (called < 4) sd_event_run(e, SEC);
        uint64_t took = now(CLOCK_MONOTONIC) - begin; printf("  in time %d\n", took >= 60 * MSEC && took < 5 * SEC);
        int en; for (int i = 0; i < 3; i++) { P(sd_event_source_get_enabled(s[i], &en)); P(en); }
        P(sd_event_source_set_time_relative(x, UINT64_MAX)); P(sd_event_source_get_time(x, &t)); P(t == UINT64_MAX); P(sd_event_source_set_time_relative(x, UINT64_MAX - 1)); P(sd_event_source_set_enabled(x, SD_EVENT_ON)); run(e);
        P(sd_event_source_set_time(x, 5)); P(sd_event_source_get_pending(x)); for (int i = 0; i < 3; i++) sd_event_run(e, 0); P(sd_event_source_get_pending(x)); P(sd_event_source_set_time(x, UINT64_MAX)); P(sd_event_source_get_pending(x)); run(e);
        P(sd_event_source_set_time_accuracy(x, 0)); P(sd_event_source_get_time_accuracy(x, &t)); P((int) t); P(sd_event_source_set_time_accuracy(x, 77)); P(sd_event_source_get_time_accuracy(x, &t)); P((int) t);
        begin = now(CLOCK_MONOTONIC); P(sd_event_run(e, 30 * MSEC)); took = now(CLOCK_MONOTONIC) - begin; printf("  waited %d\n", took >= 30 * MSEC && took < 5 * SEC);
        begin = now(CLOCK_MONOTONIC); P(sd_event_run(e, 300)); took = now(CLOCK_MONOTONIC) - begin; printf("  waited %d\n", took >= 300 && took < 5 * SEC);
        P(sd_event_now(e, CLOCK_BOOTTIME_ALARM, &t)); P(sd_event_now(e, CLOCK_REALTIME_ALARM, &t));
        P(sd_event_add_time(e, NULL, CLOCK_MONOTONIC, 1, 0, NULL, (void *) 23)); P(sd_event_loop(e));
        for (int i = 0; i < 3; i++) sd_event_source_unref(s[i]);
        sd_event_source_unref(x); sd_event_unref(e);
}

static pid_t child(int status) {
        pid_t pid = fork();
        if (pid == 0)
                _exit(status);
        return pid;
}

static void signals_and_children(void) {
        puts("== signals and children");
        sd_event *e;
        sd_event_source *s, *s2, *c, *c2;
        sigset_t ss;
        int en;
        sd_event_new(&e);
        P(sd_event_add_signal(e, &s, SIGUSR1 | SD_EVENT_SIGNAL_PROCMASK, on_signal, (void *) "usr1")); const char *d = NULL; P(sd_event_source_get_description(s, &d)); puts(d); P(sd_event_add_signal(e, &s2, SIGUSR1, on_signal, NULL));
        P(sd_event_add_signal(e, &s2, (SIGRTMIN + 3) | SD_EVENT_SIGNAL_PROCMASK, on_signal, (void *) "rtmin")); P(sd_event_source_get_description(s2, &d)); puts(d);
        P(kill(getpid(), SIGUSR1)); P(kill(getpid(), SIGRTMIN + 3)); P(kill(getpid(), SIGRTMIN + 3)); P(sd_event_source_set_priority(s2, -5)); run(e);
        P(sd_event_source_set_enabled(s, SD_EVENT_OFF)); P(kill(getpid(), SIGUSR1)); run(e); P(sd_event_source_set_enabled(s, SD_EVENT_ONESHOT)); run(e); P(sd_event_source_get_enabled(s, &en)); P(en);
        P(sd_event_source_unref(s) == NULL); sigprocmask(SIG_SETMASK, NULL, &ss); P(sigismember(&ss, SIGUSR1)); P(sd_event_source_unref(s2) == NULL); sigprocmask(SIG_SETMASK, NULL, &ss); P(sigismember(&ss, SIGRTMIN + 3));

        pid_t a = child(3), b = child(0);
        P(sd_event_add_child(e, &c, a, WEXITED, on_child, (void *) "a")); P(sd_event_add_child(e, &c2, a, WEXITED, on_child, NULL)); P(sd_event_add_child(e, &c2, b, WEXITED | WNOWAIT, on_child, (void *) "b"));
        P(sd_event_source_get_child_pidfd(c) > 2); P(sd_event_source_get_child_pidfd_own(c)); P(sd_event_source_get_child_process_own(c)); P(sd_event_source_set_priority(c2, 1));
        called = 0; while (called < 2) sd_event_run(e, SEC);
        P(sd_event_source_get_enabled(c, &en)); P(sd_event_source_send_child_signal(c, SIGTERM, NULL, 0)); P(sd_event_source_send_child_signal(c, 99, NULL, 0)); P(waitpid(a, NULL, WNOHANG) == -1 && errno == ECHILD); P(waitpid(b, NULL, 0) == b);
        sd_event_source_unref(c); sd_event_source_unref(c2);

        a = fork(); if (a == 0) for (;;) pause();
        P(sd_event_add_child(e, &c, a, WEXITED, on_child, (void *) "killed")); siginfo_t si = { .si_signo = SIGTERM, .si_code = SI_QUEUE }; P(sd_event_source_send_child_signal(c, SIGTERM, &si, 0)); called = 0; while (called < 1) sd_event_run(e, SEC); sd_event_source_unref(c);
        a = fork(); if (a == 0) for (;;) pause();
        int pidfd = (int) syscall(SYS_pidfd_open, a, 0);
        P(sd_event_add_child_pidfd(e, &c, pidfd, WEXITED, on_child, (void *) "owned")); P(sd_event_source_get_child_pidfd(c) == pidfd); P(sd_event_source_get_child_pidfd_own(c)); P(sd_event_source_set_child_pidfd_own(c, 1)); P(sd_event_source_set_child_process_own(c, 1)); P(sd_event_source_get_child_process_own(c)); sd_event_source_unref(c); P(waitpid(a, NULL, WNOHANG) == -1 && errno == ECHILD); P(fcntl(pidfd, F_GETFD));

        sigemptyset(&ss); sigaddset(&ss, SIGCHLD); sigprocmask(SIG_BLOCK, &ss, NULL);
        a = fork(); if (a == 0) for (;;) pause();
        P(sd_event_add_child(e, &c, a, WEXITED | WSTOPPED | WCONTINUED, on_child, (void *) "stops")); P(sd_event_source_set_enabled(c, SD_EVENT_ON));
        static const int sigs[] = { SIGSTOP, SIGCONT, SIGKILL };
        for (int i = 0; i < 3; i++) { called = 0; kill(a, sigs[i]); while (called < 1) sd_event_run(e, SEC); }
        P(waitpid(a, NULL, WNOHANG) == -1 && errno == ECHILD); sd_event_source_unref(c);
        sigprocmask(SIG_UNBLOCK, &ss, NULL);

        struct sigaction ign = { .sa_handler = SIG_IGN }, dfl = { .sa_handler = SIG_DFL };
        sigaction(SIGCHLD, &ign, NULL); a = child(0); P(sd_event_add_child(e, &c, a, WEXITED, on_child, NULL)); sigaction(SIGCHLD, &dfl, NULL); while (waitpid(-1, NULL, 0) > 0) ;
        P(sd_event_set_signal_exit(e, 1)); P(kill(getpid(), SIGTERM)); P(sd_event_loop(e)); P(sd_event_unref(e) == NULL);
}

static void touch(const char *dir, const char *name) {
        char path[256];
        snprintf(path, sizeof(path), "%s/%s", dir, name);
        close(open(path, O_WRONLY | O_CREAT | O_CLOEXEC, 0600));
}

static void rm(const char *dir, const char *name) {
        char path[256];
        snprintf(path, sizeof(path), "%s/%s", dir, name);
        unlink(path);
}

static void inotify(void) {
        puts("== inotify");
        char dir[] = "/tmp/oxidized-event-XXXXXX", link[64];
        sd_event *e;
        sd_event_source *s[4], *x;
        const char *path = NULL;
        uint32_t mask;
        if (!mkdtemp(dir)) return;
        snprintf(link, sizeof(link), "%s-link", dir);
        P(symlink(dir, link));
        sd_event_new(&e);
        P(sd_event_add_inotify(e, &s[0], dir, IN_CREATE, on_inotify, (void *) "create")); P(sd_event_add_inotify(e, &s[1], link, IN_DELETE | IN_CREATE, on_inotify, (void *) "both")); P(sd_event_add_inotify(e, &s[2], dir, IN_DELETE | IN_ONLYDIR, on_inotify, (void *) "delete")); P(sd_event_add_inotify(e, &s[3], dir, IN_CLOSE_WRITE | IN_ONESHOT, on_inotify, (void *) "oneshot"));
        for (int i = 0; i < 4; i++) { int en; int64_t p; P(sd_event_source_get_inotify_mask(s[i], &mask)); printf("%x\n", mask); P(sd_event_source_get_inotify_path(s[i], &path)); P(strcmp(path, dir)); P(sd_event_source_get_description(s[i], &path)); P(strcmp(path, i == 1 ? link : dir)); P(sd_event_source_get_enabled(s[i], &en)); P(en); P(sd_event_source_set_priority(s[i], (i * 7) % 4)); P(sd_event_source_get_priority(s[i], &p)); P((int) p); }
        run(e); P(sd_event_source_set_priority(s[0], 9));
        touch(dir, "one"); touch(dir, "two"); run(e); rm(dir, "one"); run(e); touch(dir, "three"); run(e);
        P(sd_event_source_set_enabled(s[1], SD_EVENT_OFF)); touch(dir, "four"); run(e); P(sd_event_source_set_enabled(s[1], SD_EVENT_ON)); run(e);
        rm(dir, "two"); rm(dir, "three"); rm(dir, "four"); run(e);
        int fd = open(dir, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        P(sd_event_add_inotify_fd(e, &x, fd, IN_DELETE_SELF | IN_MOVE_SELF, on_inotify, (void *) "self")); P(sd_event_source_get_description(x, &path)); close(fd); P(sd_event_source_unref(s[2]) == NULL); touch(dir, "five"); rm(dir, "five"); run(e);
        P(rmdir(dir)); run(e); P(sd_event_source_get_inotify_path(x, &path)); unlink(link);
        sd_event_source_unref(x); sd_event_source_unref(s[0]); sd_event_source_unref(s[1]); sd_event_source_unref(s[3]);
        char gone[] = "/tmp/oxidized-event-XXXXXX"; if (!mkdtemp(gone)) return; P(sd_event_add_inotify(e, NULL, gone, IN_CREATE, NULL, (void *) 5)); touch(gone, "x"); P(sd_event_loop(e)); rm(gone, "x"); rmdir(gone);
        sd_event_unref(e);
}

/* What callbacks may do to their own source, to others and to the loop. */
static sd_event_source *victim, *own;
static sd_event *shared;

static int on_suicide(sd_event_source *s, void *userdata) {
        printf("  suicide %s\n", (const char *) userdata);
        own = sd_event_source_unref(s);
        return -EIO;
}

static int on_murder(sd_event_source *s, void *userdata) {
        printf("  murder %s\n", (const char *) userdata);
        victim = sd_event_source_unref(victim);
        return 0;
}

static int on_drop_loop(sd_event_source *s, void *userdata) {
        printf("  drops the loop %s\n", (const char *) userdata);
        shared = sd_event_unref(shared);
        return 0;
}

static int on_suicide_io(sd_event_source *s, int fd, uint32_t revents, void *userdata) {
        printf("  suicide of io %s\n", (const char *) userdata);
        own = sd_event_source_unref(s);
        close(fd);
        return 0;
}

static int on_suicide_inotify(sd_event_source *s, const struct inotify_event *ev, void *userdata) {
        printf("  suicide of inotify %s", (const char *) userdata);
        own = sd_event_source_disable_unref(s);
        printf(" with %s\n", ev->name); /* still there */
        return 0;
}

static int on_nested(sd_event_source *s, void *userdata) {
        sd_event *e = sd_event_source_get_event(s);
        printf("  nested: state %d, run %d, loop %d, prepare %d\n", sd_event_get_state(e), sd_event_run(e, 0), sd_event_loop(e), sd_event_prepare(e));
        for (int i = 0; i < 40; i++)
                sd_event_add_defer(e, NULL, on_plain, (void *) "added in a callback");
        sd_event_add_post(e, NULL, on_plain, (void *) "post added in a callback");
        return 0;
}

static int on_toggle(sd_event_source *s, void *userdata) {
        printf("  toggles %d\n", sd_event_source_set_enabled(victim, SD_EVENT_OFF));
        return 0;
}

static void reentrancy(void) {
        puts("== reentrancy");
        int p[2];
        if (pipe2(p, O_CLOEXEC | O_NONBLOCK) < 0) return;
        sd_event_new(&shared); sd_event *e = shared;
        sd_event_add_defer(e, &own, on_suicide, (void *) "defer"); sd_event_source_set_destroy_callback(own, on_destroy); run(e);
        sd_event_add_defer(e, &victim, on_plain, (void *) "victim"); sd_event_source_set_priority(victim, 10); sd_event_source_set_destroy_callback(victim, on_destroy); sd_event_add_defer(e, NULL, on_murder, (void *) "defer"); run(e);
        sd_event_add_io(e, &own, p[0], EPOLLIN, on_suicide_io, (void *) "pipe"); sd_event_source_set_destroy_callback(own, on_destroy); P((int) write(p[1], "x", 1)); run(e); close(p[1]);
        sd_event_add_defer(e, NULL, on_nested, NULL); called = 0; run(e); P(called);
        sd_event_add_defer(e, &victim, on_plain, (void *) "turned off before it runs"); sd_event_source_set_priority(victim, 3); sd_event_add_defer(e, NULL, on_toggle, NULL); run(e); victim = sd_event_source_unref(victim);
        sd_event_source *s; sd_event_add_defer(e, &s, on_plain, (void *) "prepared"); P(sd_event_source_set_prepare(s, on_plain)); P(sd_event_source_set_enabled(s, SD_EVENT_ON)); for (int i = 0; i < 3; i++) sd_event_run(e, 0); P(sd_event_source_set_prepare(s, on_fail)); run(e); sd_event_source_unref(s);
        sd_event_add_defer(e, &own, on_plain, (void *) "suicide in prepare"); sd_event_source_set_prepare(own, on_suicide); sd_event_source_set_destroy_callback(own, on_destroy); run(e);
        sd_event_add_defer(e, &s, on_fail, (void *) "exit on failure"); P(sd_event_source_set_exit_on_failure(s, 1)); P(sd_event_loop(e)); sd_event_source_unref(s); shared = sd_event_unref(shared);

        char dir[] = "/tmp/oxidized-event-XXXXXX"; if (!mkdtemp(dir)) return;
        sd_event_new(&shared); e = shared; sd_event_add_inotify(e, &own, dir, IN_CREATE, on_suicide_inotify, (void *) "dir"); sd_event_source_set_destroy_callback(own, on_destroy); touch(dir, "file"); touch(dir, "second"); run(e); rm(dir, "file"); rm(dir, "second"); rmdir(dir);
        sd_event_add_defer(e, NULL, on_drop_loop, (void *) "in a callback"); sd_event_ref(e); P(sd_event_run(e, 0)); P(sd_event_unref(e) == NULL); P(shared == NULL);
        puts("  the last reference, in sd_event_run()"); sd_event_new(&shared); sd_event_add_defer(shared, &s, on_drop_loop, (void *) "for good"); sd_event_source_set_destroy_callback(s, on_destroy); sd_event_source_set_floating(s, 1); sd_event_source_unref(s); P(sd_event_run(shared, 0));
}

static void ratelimits(void) {
        puts("== rate limits");
        int p[2];
        sd_event *e;
        sd_event_source *s, *t;
        if (pipe2(p, O_CLOEXEC | O_NONBLOCK) < 0) return;
        sd_event_new(&e); P((int) write(p[1], "x", 1));
        sd_event_add_io(e, &s, p[1], EPOLLOUT, on_io, (void *) "limited"); P(sd_event_source_set_ratelimit(s, 200 * MSEC, 3)); P(sd_event_source_set_ratelimit_expire_callback(s, on_plain));
        run(e); P(sd_event_source_is_ratelimited(s)); int en; P(sd_event_source_get_enabled(s, &en)); P(en); P(sd_event_source_set_enabled(s, SD_EVENT_ONESHOT));
        sd_event_source_set_userdata(s, (void *) "limited"); called = 0; uint64_t begin = now(CLOCK_MONOTONIC); while (called < 1) P(sd_event_run(e, SEC)); uint64_t took = now(CLOCK_MONOTONIC) - begin; printf("  in time %d\n", took > 50 * MSEC && took < 5 * SEC);
        run(e); P(sd_event_source_is_ratelimited(s)); P(sd_event_source_set_enabled(s, SD_EVENT_ON)); run(e); P(sd_event_source_leave_ratelimit(s)); P(sd_event_source_leave_ratelimit(s)); P(sd_event_source_set_ratelimit(s, 0, 0)); sd_event_source_unref(s);
        sd_event_add_time(e, &t, CLOCK_MONOTONIC, 1, 1, on_time, (void *) "limited timer"); sd_event_source_set_enabled(t, SD_EVENT_ON); P(sd_event_source_set_ratelimit(t, 300 * MSEC, 2)); run(e); P(sd_event_source_is_ratelimited(t)); P(sd_event_source_set_time(t, 2)); P(sd_event_source_set_ratelimit(t, SEC, 1)); P(sd_event_source_is_ratelimited(t)); run(e); sd_event_source_unref(t);
        sd_event_add_defer(e, &t, on_plain, (void *) "limited defer"); sd_event_source_set_enabled(t, SD_EVENT_ON); P(sd_event_source_set_ratelimit(t, 100 * MSEC, 2)); P(sd_event_source_set_ratelimit_expire_callback(t, on_suicide)); sd_event_source_set_destroy_callback(t, on_destroy); run(e); own = t; for (int i = 0; own && i < 50; i++) sd_event_run(e, 100 * MSEC); P(own == NULL);
        sd_event_unref(e); close(p[0]); close(p[1]);
}

static int on_pressure(sd_event_source *s, void *userdata) {
        printf("  pressure %s\n", (const char *) userdata);
        called++;
        return 0;
}

static void pressure(void) {
        puts("== pressure");
        char dir[] = "/tmp/oxidized-event-XXXXXX", fifo[64], file[64], sock[64];
        sd_event *e;
        sd_event_source *s = NO;
        if (!mkdtemp(dir)) return;
        snprintf(fifo, sizeof(fifo), "%s/fifo", dir); snprintf(file, sizeof(file), "%s/file", dir); snprintf(sock, sizeof(sock), "%s/sock", dir);
        sd_event_new(&e); mkfifo(fifo, 0600); touch(dir, "file");
        static const char *const bad[] = { "", "/dev/null", "relative", "/a/../b", "/nonexistent" };
        for (int i = 0; i < 5; i++) { setenv("MEMORY_PRESSURE_WATCH", bad[i], 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, NULL)); }
        setenv("MEMORY_PRESSURE_WATCH", file, 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, NULL)); setenv("MEMORY_PRESSURE_WATCH", dir, 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, NULL)); setenv("MEMORY_PRESSURE_WATCH", "/proc/version", 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, NULL)); P(s == NO);
        int fd = open(fifo, O_RDWR | O_CLOEXEC | O_NONBLOCK); char buf[64];
        setenv("MEMORY_PRESSURE_WATCH", fifo, 1); setenv("MEMORY_PRESSURE_WRITE", "!", 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, NULL)); unsetenv("MEMORY_PRESSURE_WRITE"); P(sd_event_add_memory_pressure(e, &s, on_pressure, (void *) "fifo")); P(sd_event_source_set_memory_pressure_type(s, "full")); P(sd_event_source_set_memory_pressure_period(s, 1, 2)); run(e); P((int) write(fd, "x", 1)); run(e); P((int) read(fd, buf, sizeof(buf)));
        sd_event_source_unref(s); setenv("MEMORY_PRESSURE_WRITE", "aGVsbG8=", 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, (void *) "written")); P(sd_event_source_set_enabled(s, SD_EVENT_OFF)); P(sd_event_source_set_enabled(s, SD_EVENT_ON)); sd_event_prepare(e); memset(buf, 0, sizeof(buf)); P((int) read(fd, buf, sizeof(buf))); puts(buf); sd_event_source_unref(s); sd_event_unref(e);
        int l = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0); struct sockaddr_un un = { .sun_family = AF_UNIX }; strcpy(un.sun_path, sock); if (bind(l, (void *) &un, sizeof(un)) < 0 || listen(l, 1) < 0) return;
        sd_event_new(&e); setenv("MEMORY_PRESSURE_WATCH", sock, 1); P(sd_event_add_memory_pressure(e, &s, on_pressure, (void *) "socket")); run(e); int c = accept(l, NULL, NULL); P((int) read(c, buf, sizeof(buf))); P((int) write(c, "y", 1)); run(e); close(c); int en; run(e); P(sd_event_source_get_enabled(s, &en)); sd_event_source_unref(s); close(l); close(fd);
        unsetenv("MEMORY_PRESSURE_WATCH"); unsetenv("MEMORY_PRESSURE_WRITE"); unlink(fifo); unlink(file); unlink(sock); rmdir(dir);
        int r = sd_event_add_memory_pressure(e, &s, on_pressure, (void *) "kernel"); P(r);
        if (r >= 0) { P(sd_event_source_set_memory_pressure_type(s, "none")); P(sd_event_source_set_memory_pressure_type(s, NULL)); P(sd_event_source_set_memory_pressure_type(s, "some")); P(sd_event_source_set_memory_pressure_type(s, "full")); P(sd_event_source_set_memory_pressure_period(s, 0, 1)); P(sd_event_source_set_memory_pressure_period(s, 3, 2)); P(sd_event_source_set_memory_pressure_period(s, UINT64_MAX, 2)); P(sd_event_source_set_memory_pressure_period(s, 150000, 2000000)); P(sd_event_source_set_memory_pressure_period(s, 150000, 2000000)); P(sd_event_source_set_cpu_pressure_type(s, "some")); P(sd_event_source_set_enabled(s, SD_EVENT_OFF)); sd_event_source_unref(s); }
        P(sd_event_add_cpu_pressure(e, &s, NULL, NULL)); P(sd_event_source_set_cpu_pressure_type(s, "full")); sd_event_source_unref(s); P(sd_event_add_io_pressure(e, NULL, NULL, NULL)); sd_event_unref(e);
}

static void *other_thread(void *arg) {
        sd_event *mine = NULL;
        P(sd_event_default(NULL)); P(sd_event_run(arg, 0)); P(sd_event_default(&mine)); P(mine != arg); P(sd_event_unref(mine) == NULL);
        return NULL;
}

static void default_loop_and_fork(void) {
        puts("== default loop and fork");
        sd_event *e = NULL, *again = NULL;
        sd_event_source *s;
        pid_t tid = 0;
        P(sd_event_default(&e)); P(sd_event_default(NULL)); P(sd_event_default(&again)); P(e == again); P(sd_event_unref(again) == NULL); P(sd_event_get_tid(e, &tid)); P(tid == getpid()); P(sd_event_get_tid(e, NULL));
        P(sd_event_add_defer(SD_EVENT_DEFAULT, &s, on_plain, (void *) "by name")); P(sd_event_source_get_event(s) == e); P(sd_event_run(SD_EVENT_DEFAULT, 0));
        pthread_t t; pthread_create(&t, NULL, other_thread, e); pthread_join(t, NULL);
        fflush(stdout);
        pid_t pid = fork();
        if (pid == 0) {
                uint64_t u; int i;
                P(sd_event_get_fd(e)); P(sd_event_run(e, 0)); P(sd_event_loop(e)); P(sd_event_exit(e, 0)); P(sd_event_get_state(e)); P(sd_event_now(e, CLOCK_MONOTONIC, &u)); P(sd_event_add_defer(e, NULL, on_plain, NULL)); P(sd_event_ref(e) == NULL); P(sd_event_default(&again)); P(again == NULL); P(sd_event_source_get_enabled(s, &i)); P(sd_event_source_set_enabled(s, SD_EVENT_ON)); P(sd_event_source_set_priority(s, 1)); P(sd_event_source_get_event(s) == NULL); P(sd_event_source_unref(s) == NULL); P(sd_event_unref(e) == NULL); P(sd_event_new(&again)); P(sd_event_unref(again) == NULL);
                fflush(stdout); _exit(0);
        }
        waitpid(pid, NULL, 0);
        P(sd_event_source_set_enabled(s, SD_EVENT_ONESHOT)); run(e); P(sd_event_source_unref(s) == NULL); P(sd_event_unref(e) == NULL); P(sd_event_default(NULL));

        sd_event_new(&e); P(sd_event_set_exit_on_idle(e, 1)); P(sd_event_add_defer(e, NULL, on_plain, (void *) "then idle")); P(sd_event_add_post(e, NULL, on_plain, (void *) "post"));
        P(sd_event_loop(e)); P(sd_event_unref(e) == NULL);
        sd_event_new(&e); P(sd_event_exit(e, 300)); P(sd_event_exit(e, 5)); P(sd_event_loop(e)); P(sd_event_unref(e) == NULL);
}

/* All sections, or those that are named: valgrind cannot run the one with children, with either library. */
int main(int argc, char *argv[]) {
        static const struct {
                const char *name;
                void (*run)(void);
        } sections[] = {
                { "arguments", arguments }, { "order", order }, { "io", io }, { "timers", timers }, { "children", signals_and_children }, { "inotify", inotify },
                { "reentrancy", reentrancy }, { "ratelimits", ratelimits }, { "pressure", pressure }, { "default", default_loop_and_fork },
        };
        setvbuf(stdout, NULL, _IONBF, 0);
        for (size_t i = 0; i < sizeof(sections) / sizeof(*sections); i++) {
                int wanted = argc < 2;
                for (int j = 1; j < argc; j++)
                        wanted |= !strcmp(argv[j], sections[i].name);
                if (wanted)
                        sections[i].run();
        }
        return 0;
}
