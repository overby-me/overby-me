/* journal-send.c: sends messages to sockets of its own that stand in for journald's, in namespaces of its own, and prints what arrives.
 * Run once with each library and compare. */
#define _GNU_SOURCE
#include "namespace.h"
#include <locale.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <syslog.h>
#include <wchar.h>
#include <systemd/sd-journal.h>

#define P(call) do { errno = 4711; long long r_ = (long long) (call); printf("%-90.200s = %lld, errno %d\n", #call, r_, errno); } while (0)

static int server(const char *path, int type) {
        struct sockaddr_un a = { .sun_family = AF_UNIX };
        int fd = socket(AF_UNIX, type | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        strcpy(a.sun_path, path);
        if (bind(fd, (struct sockaddr *) &a, sizeof(a)) < 0 || (type == SOCK_STREAM && listen(fd, 5) < 0)) {
                perror(path);
                exit(77);
        }
        return fd;
}

static void escaped(const unsigned char *s, size_t n) {
        uint64_t sum = 0;
        for (size_t i = 0; i < n; i++) {
                sum = sum * 31 + s[i];
                if (i < 600)
                        printf(s[i] >= ' ' && s[i] < 127 && s[i] != '\\' ? "%c" : "\\%02x", s[i]);
        }
        printf("  (%zu bytes, sum %llx)\n", n, (unsigned long long) sum);
}

static int messages;
static unsigned char buffer[16 << 20];

/* Everything that arrived, also in files that came as descriptors. */
static void receive(void) {
        for (;;) {
                union { struct cmsghdr h; char space[CMSG_SPACE(sizeof(int) * 4)]; } c = {};
                struct iovec v = { .iov_base = buffer, .iov_len = sizeof(buffer) };
                struct msghdr m = { .msg_iov = &v, .msg_iovlen = 1, .msg_control = &c, .msg_controllen = sizeof(c) };
                ssize_t n = recvmsg(messages, &m, MSG_CMSG_CLOEXEC);
                if (n < 0) {
                        if (errno != EAGAIN)
                                perror("recvmsg");
                        return;
                }
                printf("  received: ");
                escaped(buffer, n);
                for (struct cmsghdr *h = CMSG_FIRSTHDR(&m); h; h = CMSG_NXTHDR(&m, h))
                        if (h->cmsg_type == SCM_RIGHTS) {
                                int fd;
                                struct stat st;
                                memcpy(&fd, CMSG_DATA(h), sizeof(fd));
                                fstat(fd, &st);
                                n = pread(fd, buffer, sizeof(buffer), 0);
                                printf("  as a file with seals %x and mode %o: ", fcntl(fd, F_GET_SEALS), st.st_mode);
                                escaped(buffer, n);
                                close(fd);
                        }
        }
}
#define R(call) do { P(call); receive(); } while (0)

static int printv(int priority, const char *format, ...) {
        va_list ap;
        va_start(ap, format);
        int r = (sd_journal_printv)(priority, format, ap);
        va_end(ap);
        return r;
}

static int printv_with_location(int priority, const char *format, ...) {
        va_list ap;
        va_start(ap, format);
        int r = sd_journal_printv_with_location(priority, "CODE_FILE=f", "CODE_LINE=1", "function", format, ap);
        va_end(ap);
        return r;
}

static void print(void) {
        for (int p = -1; p < 10; p++)
                R((sd_journal_print)(p, "priority %d", p));
        R((sd_journal_print)(LOG_INFO, NULL)); R((sd_journal_print)(-1, NULL)); R((sd_journal_print)(LOG_INFO, "")); R((sd_journal_print)(LOG_INFO, " \t\r\n")); R((sd_journal_print)(LOG_INFO, "  kept in front, not behind \n "));
        R((sd_journal_print)(LOG_INFO, "two\nlines")); R((sd_journal_print)(LOG_INFO, "%s", "\xff\xfe is not UTF-8"));
        errno = ENOENT; int r = (sd_journal_print)(LOG_INFO, "the error is %m"); printf("%d, errno %d\n", r, errno); receive();
        R((sd_journal_print)(LOG_INFO, "%d %d %d %d %d %d %d %d %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %s %c %Lf", 1, 2, 3, 4, 5, 6, 7, 8, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5, 9.5, 10.5, "end", 'c', 1.25L));
        R(printv(LOG_INFO, "%d %d %d %d %d %d %d %d %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %s", 1, 2, 3, 4, 5, 6, 7, 8, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, 8.5, 9.5, 10.5, "end"));
        R(printv(9, "x")); R(printv(LOG_INFO, NULL));
        R(sd_journal_print_with_location(LOG_INFO, "CODE_FILE=a", "CODE_LINE=2", "f", "with %s", "location")); R(sd_journal_print_with_location(8, "CODE_FILE=a", "CODE_LINE=2", "f", "x"));
        R(sd_journal_print_with_location(LOG_INFO, NULL, "CODE_LINE=2", "f", "x")); R(sd_journal_print_with_location(LOG_INFO, "CODE_FILE=a", "nonsense", "f", "x")); R(sd_journal_print_with_location(LOG_INFO, "a", "b", "", ""));
        R(printv_with_location(LOG_INFO, "%s %d %d %d %d %d %d %d %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f", "many", 1, 2, 3, 4, 5, 6, 7, 1., 2., 3., 4., 5., 6., 7., 8., 9.)); R(printv_with_location(-1, "x"));
        sd_journal_print(LOG_NOTICE, "the macro, %s", "which adds the location"); receive();

        /* Around the sizes where it goes another way. */
        static const int sizes[] = { 2030, 2039, 2040, 2041, 2047, 2048, 2049, 65536, 1048567, 1048568, 1048569, 1048576, 2000000 };
        for (size_t i = 0; i < sizeof(sizes) / sizeof(*sizes); i++) {
                printf("%d: ", sizes[i]);
                R((sd_journal_print)(LOG_INFO, "%*d", sizes[i], 7));
                R(sd_journal_print_with_location(LOG_INFO, "CODE_FILE=a", "CODE_LINE=2", "f", "%*d", sizes[i], 7));
        }
}

static void send_all(void) {
        int n = 0;
        wchar_t wide[] = L"wïde";
        R((sd_journal_send)(NULL)); R((sd_journal_send)("MESSAGE=plain", NULL)); R((sd_journal_send)("MESSAGE=%s", "a", "PRIORITY=%i", 3, "X=%c%%", 'y', NULL)); R((sd_journal_send)("no field", NULL));
        R((sd_journal_send)("=no name", NULL)); R((sd_journal_send)("X=", NULL)); R((sd_journal_send)("X", NULL)); R((sd_journal_send)("", NULL)); R((sd_journal_send)("X=trailing \t\r\n", "Y= leading", NULL));
        R((sd_journal_send)("X=two\nlines", "Y\nZ=in the name", NULL)); R((sd_journal_send)("X=two\nlines", "Y=\n\n", NULL)); R((sd_journal_send)("SYSLOG_IDENTIFIER=mine", "X=1", NULL)); R((sd_journal_send)("SYSLOG_IDENTIFIERS=mine", NULL));
        R((sd_journal_send)("lower case=1", NULL)); R((sd_journal_send)("X=1", "X=2", "X=1", NULL));
        /* Each kind of argument, and after it another field, which only comes out right if the list was read right. */
        R((sd_journal_send)("INT=%d %i %u %x %o %X", 1, 2, 3U, 4U, 5U, 6U, "SHORT=%hd %hhd", 1, 2, "LONG=%ld %lu %lx", 1L << 40, 2UL, 3UL, "LONG_LONG=%lld %llx %jd %zu %td", 1LL << 50, 2ULL, (intmax_t) 3, (size_t) 4, (ptrdiff_t) 5,
                            "CHAR=%c%lc", 'c', (wint_t) 0xe9, "STRING=%s %ls %.3s", "s", wide, "cut off", "POINTER=%p %p", (void *) 0x1234, NULL, "END=%d", 42, NULL));
        R((sd_journal_send)("FLOAT=%f %e %g %a %.2f %F %G", 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5, "MORE=%.1f %.1f %.1f %.1f %.1f", 8.5, 9.5, 10.5, 11.5, 12.5, "LONG_DOUBLE=%Lf %.3Le", 1.25L, 2.5L, "END=%s %.1f %d", "s", 13.5, 42, NULL));
        R((sd_journal_send)("A=%d", 1, "LONG_DOUBLE=%Lf", 3.75L, "B=%d %d %d %d %d", 2, 3, 4, 5, 6, "LONG_DOUBLE=%.1Lf %d %.1Lf", 4.5L, 7, 5.5L, "C=%s", "end", NULL));
        R((sd_journal_send)("LONG_DOUBLE=%Lf %*.*Lf", 1.25L, 9, 3, 1e30L, "POSITION=%2$s %1$d %3$.1Lf %2$s", 7, "seven", 0.5L, "WIDTH=%*d|%-*d|%.*f|%*.*f|%.*s", 5, 1, 6, 2, 3, 1.23456, 9, 2, 2.34567, 2, "abc", "LONG=%ld %lld %zu %hhd %p", 1L << 40, 1LL << 50, (size_t) 4, 5, NULL, "%s=%lc %ls", "WIDE", (wint_t) 0xe9, wide, "PERCENT=%% %m", "NAN=%Lf %Lg", __builtin_nanl(""), -__builtin_infl(), "EMPTY=%s", "", "NUL=%cx", 0, "COUNT=12%n", &n, "END=%d", 42, NULL)); printf("%d\n", n);
        R((sd_journal_send)("WIDTH=%*d|%-*d|%.*f|%*.*f|%.*s", 5, 1, 6, 2, 3, 1.23456, 9, 2, 2.34567, 2, "abc", "END=%d", 42, NULL)); R((sd_journal_send)("POSITION=%2$s %1$d %2$s", 7, "seven", "END=%s", "x", NULL));
        R((sd_journal_send)("COUNT=%s%n", "12345", &n, "END=%d", 42, NULL)); printf("%d\n", n);
        errno = EACCES; int r = (sd_journal_send)("ERROR=%m", "ERROR_%s=%m", "AGAIN", NULL); printf("%d, errno %d\n", r, errno); receive();
        R((sd_journal_send)("PERCENT=100%%", "BOTH=%%%d%%", 5, "END=%s", "x", NULL));
        R(sd_journal_send_with_location("CODE_FILE=a", "CODE_LINE=3", "f", "MESSAGE=%s %.1f %Lf", "x", 1.5, 2.5L, "Y=%d", 7, NULL)); R(sd_journal_send_with_location("CODE_FILE=a", "CODE_LINE=3", "f", NULL));
        R(sd_journal_send_with_location(NULL, "CODE_LINE=3", "f", "X=1", NULL)); R(sd_journal_send_with_location("CODE_FILE=a", "CODE_LINE=3", "with\nnewline", "X=1", NULL));
        sd_journal_send("MESSAGE=the macro", "N=%d", 5, NULL); receive();
        /* The last ones are too large for a datagram, whatever the limit of the computer is. */
        static char large[12 << 20];
        for (size_t l = 100; l < sizeof(large); l *= 7) {
                memset(large, 'x', l);
                large[l] = 0;
                R((sd_journal_send)("LARGE=%s", large, "END=%d", 42, NULL));
                large[l / 2] = '\n';
                R((sd_journal_send)("LARGE=%s", large, "END=%d", 42, NULL));
        }
}

#define V(s) { .iov_base = (char *) (s), .iov_len = sizeof(s) - 1 }
static void sendv(void) {
        struct iovec good[] = { V("MESSAGE=x"), V("BINARY=\0\1\2\xff"), V("LINES=1\n2\0\n") }, null[] = { V("X=1"), {} }, no_base[] = { { NULL, 5 } }, short_[] = { V("X") }, empty[] = { V("X="), V("Y=1") },
                name[] = { V("A\nB=1") }, late[] = { V("X=1"), V("no equals sign") }, id[] = { V("SYSLOG_IDENTIFIER=x\ny") };
        R((sd_journal_sendv)(good, 3)); R((sd_journal_sendv)(good, 1)); R((sd_journal_sendv)(good, 0)); R((sd_journal_sendv)(good, -1)); R((sd_journal_sendv)(NULL, 1)); R((sd_journal_sendv)(NULL, 0));
        R((sd_journal_sendv)(null, 2)); R((sd_journal_sendv)(no_base, 1)); R((sd_journal_sendv)(short_, 1)); R((sd_journal_sendv)(empty, 2)); R((sd_journal_sendv)(name, 1)); R((sd_journal_sendv)(late, 2)); R((sd_journal_sendv)(id, 1));
        R(sd_journal_sendv_with_location("CODE_FILE=a", "CODE_LINE=4", "f", good, 3)); R(sd_journal_sendv_with_location("CODE_FILE=a", "CODE_LINE=4", "f", good, 0)); R(sd_journal_sendv_with_location("CODE_FILE=a", "CODE_LINE=4", "f", NULL, 1));
        R(sd_journal_sendv_with_location("CODE_FILE=a", NULL, "f", good, 1));
        sd_journal_sendv(good, 2); receive();
        struct iovec many[1500];
        for (size_t i = 0; i < 1500; i++)
                many[i] = (struct iovec) V("FIELD=value");
        R((sd_journal_sendv)(many, 200)); R((sd_journal_sendv)(many, 511)); R((sd_journal_sendv)(many, 512)); R((sd_journal_sendv)(many, 1500));
}

static void perrors(void) {
        static const int errors[] = { 0, ENOENT, EINVAL, 133, 134, 4096, -1 };
        for (size_t i = 0; i < sizeof(errors) / sizeof(*errors); i++) {
                errno = errors[i]; int r = (sd_journal_perror)("what"); printf("%d, errno %d\n", r, errno); receive();
                errno = errors[i]; r = (sd_journal_perror)(NULL); printf("%d, errno %d\n", r, errno); receive();
        }
        R((sd_journal_perror)("")); R((sd_journal_perror)("two\nlines \xff ")); R(sd_journal_perror_with_location("CODE_FILE=a", "CODE_LINE=5", "f", "x")); R(sd_journal_perror_with_location("CODE_FILE=a", NULL, "f", "x"));
        sd_journal_perror("the macro"); receive();
}

static void stream(const char *what, int listening, int fd) {
        char buf[4096];
        struct stat st = {};
        printf("%s = %d", what, fd < 0 ? fd : 0);
        if (fd < 0) {
                putchar('\n');
                return;
        }
        fstat(fd, &st);
        printf(", socket %d, fd flags %x, flags %x, can read %zd\n", S_ISSOCK(st.st_mode), fcntl(fd, F_GETFD), fcntl(fd, F_GETFL), read(fd, buf, 1));
        int c = accept(listening, NULL, NULL);
        dprintf(fd, "a line\n");
        close(fd);
        ssize_t n = read(c, buf, sizeof(buf)), more;
        while (n > 0 && (more = read(c, buf + n, sizeof(buf) - n)) > 0)
                n += more;
        printf("  received: ");
        escaped((unsigned char *) buf, n < 0 ? 0 : n);
        close(c);
}
#define F(listening, call) stream(#call, listening, call)

static void streams(void) {
        int s = server("/run/systemd/journal/stdout", SOCK_STREAM);
        mkdir("/run/systemd/journal.other", 0755);
        int o = server("/run/systemd/journal.other/stdout", SOCK_STREAM);
        F(s, sd_journal_stream_fd("identifier", LOG_INFO, 1)); F(s, sd_journal_stream_fd("identifier", LOG_EMERG, 0)); F(s, sd_journal_stream_fd(NULL, LOG_DEBUG, 7)); F(s, sd_journal_stream_fd("", LOG_DEBUG, -1));
        F(s, sd_journal_stream_fd("a\nb \xff", LOG_DEBUG, 0)); F(s, sd_journal_stream_fd("x", -1, 0)); F(s, sd_journal_stream_fd("x", 8, 0));
        F(o, sd_journal_stream_fd_with_namespace("other", "x", LOG_INFO, 0)); F(s, sd_journal_stream_fd_with_namespace(NULL, "x", LOG_INFO, 0)); F(s, sd_journal_stream_fd_with_namespace("missing", "x", LOG_INFO, 0));
        F(s, sd_journal_stream_fd_with_namespace("", "x", LOG_INFO, 0)); F(s, sd_journal_stream_fd_with_namespace("a/b", "x", LOG_INFO, 0)); F(s, sd_journal_stream_fd_with_namespace("\xff", "x", LOG_INFO, 0));
        F(s, sd_journal_stream_fd_with_namespace("other", "x", 9, 0));
        setenv("LOG_NAMESPACE", "other", 1);
        F(s, sd_journal_stream_fd_with_namespace("other", "x", LOG_INFO, 0)); F(s, sd_journal_stream_fd_with_namespace("missing", "x", LOG_INFO, 0)); F(s, sd_journal_stream_fd("x", LOG_INFO, 0));
        unsetenv("LOG_NAMESPACE");
        unlink("/run/systemd/journal/stdout");
        F(s, sd_journal_stream_fd("x", LOG_INFO, 0));
}

static void *in_a_thread(void *p) {
        for (int i = 0; i < 100; i++)
                (sd_journal_print)(LOG_INFO, "thread");
        return NULL;
}

int main(int argc, char *argv[]) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        setlocale(LC_ALL, "C.UTF-8");
        enter_namespaces();
        mount_new("tmpfs", "/run/systemd");
        /* Without a journal nothing is an error, unless the message is. */
        P((sd_journal_print)(LOG_INFO, "x")); P((sd_journal_send)("X=1", NULL)); P((sd_journal_send)("X", NULL)); P((sd_journal_perror)("x")); P(sd_journal_stream_fd("x", LOG_INFO, 0));
        mkdir("/run/systemd/journal", 0755);
        messages = server("/run/systemd/journal/socket", SOCK_DGRAM);
        int size = 8 << 20;
        setsockopt(messages, SOL_SOCKET, SO_RCVBUFFORCE, &size, sizeof(size));
        setsockopt(messages, SOL_SOCKET, SO_RCVBUF, &size, sizeof(size));
        print();
        send_all();
        sendv();
        perrors();
        streams();
        static char names[][32] = { "another name", "\xff", "", "with\nnewline" };
        for (size_t i = 0; i < 4; i++) {
                program_invocation_short_name = names[i];
                R((sd_journal_send)("X=1", NULL));
        }
        program_invocation_short_name = argv[0];
        fflush(stdout);
        pid_t pid = fork();
        if (pid == 0) {
                (sd_journal_print)(LOG_INFO, "from a child");
                _exit(0);
        }
        waitpid(pid, NULL, 0);
        receive();
        /* Fewer than the queue of the socket takes, whose length is that of the computer. */
        pthread_t t;
        int n = 0;
        pthread_create(&t, NULL, in_a_thread, NULL);
        for (struct timespec ts = { .tv_nsec = 1000000 }; n < 100; nanosleep(&ts, NULL))
                while (recv(messages, buffer, sizeof(buffer), 0) > 0)
                        n++;
        pthread_join(t, NULL);
        printf("from a thread: %d\n", n);
        /* Nobody listens. */
        close(messages);
        P((sd_journal_print)(LOG_INFO, "x")); P((sd_journal_perror)("x"));
        return 0;
}
