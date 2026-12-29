/* What the programs about sd-bus.h share: printing results, and connections without a bus. */
#pragma once

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include <systemd/sd-bus.h>
#include <systemd/sd-event.h>
#include <systemd/sd-id128.h>
#include <systemd/sd-json.h>

#define N(s) ((s) ?: "(null)")
#define ELEMENTS(x) (sizeof(x) / sizeof((x)[0]))

static inline void flush(int s) {
        fflush(stdout);
        signal(s, SIG_DFL);
        if (s == SIGTERM)
                raise(s);
}

/* First in main(): no write() for each line, and yet no lost lines if the program crashes or timeout(1) ends it. */
static inline void begin(void) {
        setvbuf(stdout, NULL, _IOFBF, 1 << 20);
        signal(SIGABRT, flush);
        signal(SIGSEGV, flush);
        signal(SIGTERM, flush);
        signal(SIGPIPE, SIG_IGN);
}

/* The call and what it returned. */
#define R(call) ({ int _r = (call); printf("%s = %d\n", #call, _r); _r; })
/* For calls that must work, or nothing after them makes sense. */
#define OK(call) ({ int _r = (call); if (_r < 0) { printf("%s:%d: %s = %d\n", __FILE__, __LINE__, #call, _r); fflush(stdout); abort(); } _r; })

static inline void print_error(const char *what, sd_bus_error *e) {
        printf("%s: name=%s message=%s need_free=%d is_set=%d errno=%d\n",
               what, N(e->name), N(e->message), e->_need_free, sd_bus_error_is_set(e), sd_bus_error_get_errno(e));
        sd_bus_error_free(e);
}

static inline void hex(const char *what, const void *p, size_t n) {
        printf("%s (%zu):", what, n);
        for (size_t i = 0; i < n; i++)
                printf("%s%02x", i % 8 == 0 ? " " : "", ((const uint8_t *) p)[i]);
        printf("\n");
}

/* A connection whose other end is us, without this library: what is on the wire can be looked at and made up. */
typedef struct Raw {
        sd_bus *bus;
        int fd;
} Raw;

static inline size_t raw_read_fds(Raw *r, void *buf, size_t size, int *fds, size_t *n_fds) {
        char control[CMSG_SPACE(sizeof(int) * 16)];
        struct iovec iov = { buf, size };
        struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof control };
        ssize_t n = recvmsg(r->fd, &mh, MSG_DONTWAIT);
        *n_fds = 0;
        if (n < 0)
                return 0;
        for (struct cmsghdr *c = CMSG_FIRSTHDR(&mh); c; c = CMSG_NXTHDR(&mh, c))
                if (c->cmsg_type == SCM_RIGHTS) {
                        *n_fds = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                        memcpy(fds, CMSG_DATA(c), *n_fds * sizeof(int));
                }
        return n;
}

/* Prints what the library has written since the last time. */
static inline void raw_print(Raw *r, const char *what) {
        static uint8_t buf[1024 * 1024];
        int fds[16];
        size_t n_fds, n = raw_read_fds(r, buf, sizeof buf, fds, &n_fds);
        hex(what, buf, n);
        if (n_fds > 0)
                printf("%zu descriptors\n", n_fds);
        for (size_t i = 0; i < n_fds; i++)
                close(fds[i]);
}

static inline void raw_send(Raw *r, const void *p, size_t n) {
        if (send(r->fd, p, n, MSG_NOSIGNAL) != (ssize_t) n)
                printf("raw_send: %s\n", strerror(errno));
}

static inline void raw_send_fds(Raw *r, const void *p, size_t n, const int *fds, size_t n_fds) {
        char control[CMSG_SPACE(sizeof(int) * 16)] = {};
        struct iovec iov = { (void *) p, n };
        struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = CMSG_SPACE(sizeof(int) * n_fds) };
        struct cmsghdr *c = CMSG_FIRSTHDR(&mh);
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        c->cmsg_len = CMSG_LEN(sizeof(int) * n_fds);
        memcpy(CMSG_DATA(c), fds, sizeof(int) * n_fds);
        if (sendmsg(r->fd, &mh, MSG_NOSIGNAL) != (ssize_t) n)
                printf("raw_send_fds: %s\n", strerror(errno));
}

/* Processes until there is nothing to do any more. */
static inline int settle(sd_bus *bus) {
        int r, n = 0;
        while ((r = sd_bus_process(bus, NULL)) > 0)
                n++;
        return r < 0 ? r : n;
}

/* A client that is not one of a bus, or one that waits for the reply to Hello() if it is. */
static inline void raw_open(Raw *r, bool fds, bool bus_client) {
        int s[2];
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, s) < 0)
                abort();
        r->fd = s[1];
        OK(sd_bus_new(&r->bus));
        OK(sd_bus_set_fd(r->bus, s[0], s[0]));
        OK(sd_bus_negotiate_fds(r->bus, fds));
        OK(sd_bus_set_bus_client(r->bus, bus_client));
        OK(sd_bus_start(r->bus));
        const char *reply = fds ? "DATA\r\nOK 00112233445566778899aabbccddeeff\r\nAGREE_UNIX_FD\r\n" : "DATA\r\nOK 00112233445566778899aabbccddeeff\r\n";
        raw_send(r, reply, strlen(reply));
        settle(r->bus);
}

static inline void raw_close(Raw *r) {
        r->bus = sd_bus_close_unref(r->bus);
        close(r->fd);
}

/* Two connections of this library to each other. */
static inline void pair_open(sd_bus **ret_server, sd_bus **ret_client) {
        sd_id128_t id = SD_ID128_MAKE(00, 11, 22, 33, 44, 55, 66, 77, 88, 99, aa, bb, cc, dd, ee, ff);
        int s[2];
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, s) < 0)
                abort();
        OK(sd_bus_new(ret_server));
        OK(sd_bus_set_fd(*ret_server, s[0], s[0]));
        OK(sd_bus_set_server(*ret_server, 1, id));
        OK(sd_bus_new(ret_client));
        OK(sd_bus_set_fd(*ret_client, s[1], s[1]));
}

/* Processes both until nothing happens any more. */
static inline void pair_settle(sd_bus *a, sd_bus *b) {
        for (int idle = 0; idle < 2;) {
                int r = settle(a), q = settle(b);
                idle = r > 0 || q > 0 ? 0 : idle + 1;
        }
}

static inline void describe(sd_bus_message *m) {
        uint8_t type = 99;
        uint64_t u = 42;
        int r = sd_bus_message_get_type(m, &type);
        printf("type %d %d\n", r, type);
        r = sd_bus_message_get_cookie(m, &u);
        printf("cookie %d %" PRIu64 "\n", r, u);
        u = 42;
        r = sd_bus_message_get_reply_cookie(m, &u);
        printf("reply cookie %d %" PRIu64 "\n", r, u);
        printf("flags %d %d %d\n", sd_bus_message_get_expect_reply(m), sd_bus_message_get_auto_start(m), sd_bus_message_get_allow_interactive_authorization(m));
        printf("path=%s interface=%s member=%s destination=%s sender=%s signature=%s/%s empty=%d\n", N(sd_bus_message_get_path(m)), N(sd_bus_message_get_interface(m)),
               N(sd_bus_message_get_member(m)), N(sd_bus_message_get_destination(m)), N(sd_bus_message_get_sender(m)), N(sd_bus_message_get_signature(m, 1)),
               N(sd_bus_message_get_signature(m, 0)), sd_bus_message_is_empty(m));
        const sd_bus_error *e = sd_bus_message_get_error(m);
        printf("errno %d", sd_bus_message_get_errno(m));
        if (e)
                printf(" %s %s %d", N(e->name), N(e->message), e->_need_free);
        u = 42;
        printf("\nmonotonic %d", sd_bus_message_get_monotonic_usec(m, &u) != -ENODATA);
        printf(" realtime %d", sd_bus_message_get_realtime_usec(m, &u) != -ENODATA);
        printf(" seqnum %d", sd_bus_message_get_seqnum(m, &u));
        printf(" creds %d\n", !!sd_bus_message_get_creds(m));
}

/* Everything that is in the message, with its types. */
static inline void walk(sd_bus_message *m, int depth) {
        for (;;) {
                const char *contents = (void *) -1;
                char type = 'X';
                int r = sd_bus_message_peek_type(m, &type, &contents);
                if (r <= 0) {
                        printf("%*s" "peek = %d %d, at_end %d\n", depth * 2, "", r, type, sd_bus_message_at_end(m, 0));
                        return;
                }
                printf("%*s%c %s: ", depth * 2, "", type, N(contents));
                if (strchr("avre", type)) {
                        r = sd_bus_message_enter_container(m, type, contents);
                        printf("enter = %d, signature %s\n", r, sd_bus_message_get_signature(m, 0));
                        if (r <= 0)
                                return;
                        walk(m, depth + 1);
                        r = sd_bus_message_exit_container(m);
                        printf("%*sexit = %d\n", depth * 2, "", r);
                        if (r < 0)
                                return;
                        continue;
                }
                union { uint8_t y; int b; int16_t n; uint16_t q; int32_t i; uint32_t u; int64_t x; uint64_t t; double d; const char *s; } v = { .t = 0x5555555555555555 };
                r = sd_bus_message_read_basic(m, type, &v);
                if (r <= 0) {
                        printf("read = %d\n", r);
                        return;
                }
                switch (type) {
                case 'y': printf("%u\n", v.y); break;
                case 'b': printf("%d\n", v.b); break;
                case 'n': printf("%d\n", v.n); break;
                case 'q': printf("%u\n", v.q); break;
                case 'i': printf("%d\n", v.i); break;
                case 'u': printf("%u\n", v.u); break;
                case 'x': printf("%" PRIi64 "\n", v.x); break;
                case 't': printf("%" PRIu64 "\n", v.t); break;
                case 'd': printf("%.17g\n", v.d); break;
                case 'h': printf("descriptor %d\n", fcntl(v.i, F_GETFD)); break;
                default: printf("'%s'\n", v.s);
                }
        }
}

static inline void hide_number(char *s, const char *name) {
        while ((s = strstr(s, name))) {
                s += strlen(name);
                memmove(s, s + strspn(s, "0123456789"), strlen(s + strspn(s, "0123456789")) + 1);
        }
}

/* As JSON, with each combination of flags. Left out are the time, which is the current one if the message has none, and the numbers of
 * descriptors, since upstream's library loses some of those that come with invalid messages. */
static inline void json(sd_bus_message *m) {
        for (uint64_t flags = 0; flags < 4; flags++) {
                sd_json_variant *v = (void *) -1;
                int r = sd_bus_message_dump_json(m, flags, &v);
                printf("json %d = %d", (int) flags, r);
                if (r >= 0) {
                        char *s;
                        OK(sd_json_variant_format(v, 0, &s));
                        hide_number(s, "\"timestamp-realtime\":");
                        hide_number(s, "\"fd\":");
                        printf(" %s, normalized %d sorted %d", s, sd_json_variant_is_normalized(v), sd_json_variant_is_sorted(v));
                        free(s);
                        sd_json_variant_unref(v);
                }
                printf("\n");
        }
}
