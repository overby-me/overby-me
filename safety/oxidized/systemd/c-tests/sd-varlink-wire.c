/* sd-varlink-wire.c [CLIENT SERVER]: runs a client and a server that load libsystemd from these two directories, passes on what they send, and prints all
 * of it. The output has to be the same with each combination of two libraries. Without arguments it uses $LD_LIBRARY_PATH for both, and then together with
 * $REFERENCE on either side. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#include <systemd/sd-event.h>
#include <systemd/sd-varlink.h>
#include <systemd/sd-varlink-idl.h>

#define N(a) (sizeof(a) / sizeof(*(a)))
#define P(call) printf("%s = %lld\n", #call, (long long) (call))

enum { CONNECTIONS = 6 };

static int file(const char *text) { int fd = memfd_create("f", MFD_CLOEXEC); if (write(fd, text, strlen(text)) < 0) abort(); return fd; }
static void content(int fd) { char b[32] = {}; printf(" %s", pread(fd, b, 31, 0) < 0 ? strerrorname_np(errno) : b); }
static void show(const char *what, sd_json_variant *v) { char *s = NULL; if (sd_json_variant_format(v, 0, &s) < 0) printf("%s (null)\n", what); else printf("%s %.400s (%zu)\n", what, s, strlen(s)); free(s); }

/* === Server === */

static int on_method(sd_varlink *v, sd_json_variant *p, sd_varlink_method_flags_t flags, void *userdata) {
        const char *m = NULL;
        sd_varlink_get_current_method(v, &m); printf("%s %lld", m, (long long) flags); show("", p); m = strrchr(m, '.') + 1;
        int n = sd_varlink_get_n_fds(v); printf("%d descriptors", n); for (int i = 0; i < n; i++) content(sd_varlink_peek_fd(v, i)); puts("");
        if (!strcmp(m, "Echo")) return sd_varlink_reply(v, p);
        if (!strcmp(m, "Empty")) return sd_varlink_reply(v, NULL);
        if (!strcmp(m, "Nothing")) return 0;
        if (!strcmp(m, "Error")) return sd_varlink_error(v, "a.wire.Broken", p);
        if (!strcmp(m, "Errno")) return -ENOENT;
        if (!strcmp(m, "Invalid")) return sd_varlink_error_invalid_parameter_name(v, "name");
        if (!strcmp(m, "Many")) { for (int i = 0; i < 5; i++) sd_varlink_notifybo(v, SD_JSON_BUILD_PAIR_INTEGER("i", i), SD_JSON_BUILD_PAIR_REAL("r", i / 3.0)); return sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_STRING("last", "\303\251\n\"\\")); }
        if (!strcmp(m, "Sentinel")) { sd_varlink_set_sentinel(v, "a.wire.None"); return 0; }
        if (!strcmp(m, "SentinelMany")) { sd_varlink_set_sentinel(v, "a.wire.None"); for (int i = 0; i < 3; i++) { sd_varlink_push_fd(v, file(((const char *[]) { "null", "eins", "zwei" })[i])); sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_INTEGER("i", i)); } return 0; }
        if (!strcmp(m, "Large")) { char *s = malloc(900001); memset(s, 'L', 900000); s[900000] = 0; int r = sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_STRING("large", s)); free(s); return r; }
        if (!strcmp(m, "Files")) { for (int i = 0; i < 3; i++) sd_varlink_push_fd(v, file(((const char *[]) { "one", "two", "three" })[i])); return sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_INTEGER("files", 3)); }
        if (!strcmp(m, "Upgrade")) {
                int in = -1, out = -1, r = sd_varlink_reply_and_upgrade(v, p, &in, &out); char b[32] = {};
                printf("upgraded %d", r); if (r < 0) return r;
                for (size_t i = 0; i < 4; i++) if (read(in, b + i, 1) != 1) break;
                printf(" got %s\n", b); if (write(out, "pong", 4) != 4) puts("?"); close(in); close(out); return 0;
        }
        if (!strcmp(m, "Close")) return sd_varlink_close(v);
        if (!strcmp(m, "Exit")) { sd_varlink_reply(v, NULL); sd_varlink_flush(v); return sd_event_exit(sd_varlink_get_event(v), 0); }
        return -EINVAL;
}

static SD_VARLINK_DEFINE_METHOD(Echo, SD_VARLINK_FIELD_COMMENT("Anything"), SD_VARLINK_DEFINE_INPUT(any, SD_VARLINK_ANY, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_INPUT(number, SD_VARLINK_INT, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_OUTPUT(any, SD_VARLINK_ANY, SD_VARLINK_NULLABLE));
static SD_VARLINK_DEFINE_METHOD_FULL(Many, SD_VARLINK_REQUIRES_MORE, SD_VARLINK_DEFINE_OUTPUT(i, SD_VARLINK_INT, SD_VARLINK_NULLABLE));
static SD_VARLINK_DEFINE_ERROR(Broken, SD_VARLINK_DEFINE_FIELD(any, SD_VARLINK_ANY, SD_VARLINK_NULLABLE));
static SD_VARLINK_DEFINE_INTERFACE(wire, "a.wire", SD_VARLINK_INTERFACE_COMMENT("A test"), &vl_method_Echo, &vl_method_Many, &vl_error_Broken);

static int server(int argc, char *argv[]) {
        static const char *const methods[] = { "Echo", "Empty", "Nothing", "Error", "Errno", "Invalid", "Many", "Sentinel", "SentinelMany", "Large", "Files", "Upgrade", "Close", "Exit" };
        sd_event *e = NULL; sd_varlink_server *s = NULL; char name[64];
        if (sd_event_default(&e) < 0) return 1;
        P(sd_varlink_server_new(&s, SD_VARLINK_SERVER_ALLOW_FD_PASSING_INPUT | SD_VARLINK_SERVER_ALLOW_FD_PASSING_OUTPUT | SD_VARLINK_SERVER_UPGRADABLE)); P(sd_varlink_server_set_info(s, "V\303\251ndor", "Product", "1", "https://example.org/?a=b"));
        for (size_t i = 0; i < N(methods); i++) { snprintf(name, sizeof(name), "a.wire.%s", methods[i]); sd_varlink_server_bind_method(s, name, on_method); }
        P(sd_varlink_server_add_interface(s, &vl_interface_wire)); P(sd_varlink_server_attach_event(s, e, 0));
        if (*argv[0] == '/') P(sd_varlink_server_listen_address(s, argv[0], 0600)); else for (int i = 0; i < argc; i++) P(sd_varlink_server_add_connection(s, atoi(argv[i]), NULL));
        P(sd_event_loop(e)); sd_varlink_server_unref(s); sd_event_unref(e);
        return 0;
}

/* === Client === */

static int pending;
static int on_reply(sd_varlink *v, sd_json_variant *p, const char *error, sd_varlink_reply_flags_t flags, void *userdata) { printf("reply %s %lld", error ?: "-", (long long) flags); show("", p); int n = sd_varlink_get_n_fds(v); for (int i = 0; i < n; i++) content(sd_varlink_peek_fd(v, i)); if (n > 0) puts(""); if (!(flags & SD_VARLINK_REPLY_CONTINUES)) pending--; return 0; }

static void settle(sd_varlink *v) { while (pending > 0) { int r = sd_varlink_process(v); if (r < 0) { printf("process %s\n", strerrorname_np(-r)); break; } if (r == 0 && (r = sd_varlink_wait(v, 20 * 1000000)) <= 0) { printf("wait %d\n", r); break; } } P(sd_varlink_is_idle(v)); }

static int client(int argc, char *argv[]) {
        int used = 0; sd_varlink *v = NULL; sd_json_variant *r = NULL, *q = NULL; const char *id = NULL; sd_varlink_reply_flags_t f = 0;
        #define CONNECT() ({ v = NULL; if (*argv[0] == '/') P(sd_varlink_connect_address(&v, argv[0])); else { int fd = atoi(argv[used]); P(sd_varlink_connect_fd(&v, fd)); } used++; })
        #define RESULT() (printf("%s %lld", id ?: "-", (long long) f), show("", r))
        CONNECT();
        P(sd_varlink_callb_full(v, "a.wire.Empty", &r, &id, &f, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_callb_full(v, "a.wire.Empty", &r, &id, &f, SD_JSON_BUILD_EMPTY_OBJECT)); RESULT();
        static const char *const texts[] = { "{}", "{\"any\":null}", "{\"any\":[1,-1,1.5,1e300,0.1,true,\"\\u0001\\u20ac\\ud83d\\ude00/\\\\\\\"\",{\"z\":1,\"a\":{}},[]]}", "{\"number\":9223372036854775807}", "{\"number\":18446744073709551615}", "{\"number\":1.5}", "{\"unknown\":1}", "{\"any\":{\"number\":\"5\"}}" };
        for (size_t i = 0; i < N(texts); i++) { sd_json_parse(texts[i], 0, &q, NULL, NULL); r = NULL; id = NULL; P(sd_varlink_call_full(v, "a.wire.Echo", q, &r, &id, &f)); RESULT(); q = sd_json_variant_unref(q); }
        P(sd_varlink_callbo(v, "a.wire.Error", &r, &id, SD_JSON_BUILD_PAIR_STRING("any", "thing"))); RESULT(); P(sd_varlink_callb(v, "a.wire.Errno", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_callb(v, "a.wire.Invalid", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_callb(v, "a.wire.Unknown", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_callb(v, "a.wire.Many", &r, &id, SD_JSON_BUILD_NULL)); RESULT();
        P(sd_varlink_callb(v, "org.varlink.service.GetInfo", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); static const char *const interfaces[] = { "a.wire", "io.systemd", "org.varlink.service", "a.none" }; for (size_t i = 0; i < N(interfaces); i++) { P(sd_varlink_callbo(v, "org.varlink.service.GetInterfaceDescription", &r, &id, SD_JSON_BUILD_PAIR_STRING("interface", interfaces[i]))); RESULT(); }
        P(sd_varlink_collectb(v, "a.wire.Many", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_collectb(v, "a.wire.Sentinel", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_collectb(v, "a.wire.Error", &r, &id, SD_JSON_BUILD_NULL)); RESULT();
        char *s = malloc(600001); memset(s, 'c', 600000); s[600000] = 0; P(sd_varlink_callbo(v, "a.wire.Echo", &r, &id, SD_JSON_BUILD_PAIR_STRING("any", s))); RESULT(); free(s); P(sd_varlink_callb(v, "a.wire.Large", &r, &id, SD_JSON_BUILD_NULL)); RESULT();
        sd_varlink_flush_close_unref(v);

        /* Many calls at once */
        CONNECT(); sd_varlink_bind_reply(v, on_reply);
        for (int i = 0; i < 40; i++) { pending++; if (sd_varlink_invokebo(v, "a.wire.Echo", SD_JSON_BUILD_PAIR_INTEGER("number", i)) < 0) puts("?"); if (i % 3 == 0 && sd_varlink_sendbo(v, "a.wire.Echo", SD_JSON_BUILD_PAIR_INTEGER("number", -i)) < 0) puts("?"); } settle(v);
        pending = 1; P(sd_varlink_observe(v, "a.wire.Many", NULL)); settle(v); pending = 1; P(sd_varlink_observe(v, "a.wire.Sentinel", NULL)); settle(v); P(sd_varlink_flush(v)); sd_varlink_unref(v);

        /* Descriptors, in both directions */
        CONNECT(); sd_varlink_bind_reply(v, on_reply); P(sd_varlink_set_allow_fd_passing_input(v, 1)); P(sd_varlink_set_allow_fd_passing_output(v, 1));
        P(sd_varlink_push_fd(v, file("alpha"))); P(sd_varlink_push_fd(v, file("beta"))); P(sd_varlink_callb(v, "a.wire.Empty", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_callb(v, "a.wire.Files", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_get_n_fds(v)); for (int i = 0; i < 3; i++) content(sd_varlink_peek_fd(v, i)); puts("");
        for (int i = 0; i < 6; i++) { char b[8]; snprintf(b, sizeof(b), "n%d", i); if (i % 2) sd_varlink_push_fd(v, file(b)); pending++; sd_varlink_invokebo(v, i % 3 ? "a.wire.Echo" : "a.wire.Files", SD_JSON_BUILD_PAIR_INTEGER("number", i)); } settle(v); pending = 1; P(sd_varlink_observe(v, "a.wire.SentinelMany", NULL)); settle(v); sd_varlink_unref(v);

        /* An upgrade, a timeout, a server that hangs up */
        CONNECT(); int in = -1, out = -1; char b[8] = {}; P(sd_varlink_call_and_upgradeb(v, "a.wire.Error", &r, &id, &in, &out, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_call_and_upgradeb(v, "a.wire.Upgrade", &r, &id, &in, &out, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_STRING("to", "raw")))); RESULT(); if (write(out, "ping", 4) != 4) puts("?"); for (size_t i = 0; i < 4; i++) if (read(in, b + i, 1) != 1) break; puts(b); close(in); close(out); sd_varlink_unref(v);
        CONNECT(); P(sd_varlink_set_relative_timeout(v, 200000)); P(sd_varlink_callb(v, "a.wire.Nothing", &r, &id, SD_JSON_BUILD_NULL)); sd_varlink_unref(v);
        CONNECT(); P(sd_varlink_callb(v, "a.wire.Echo", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); P(sd_varlink_callb(v, "a.wire.Exit", &r, &id, SD_JSON_BUILD_NULL)); RESULT(); sd_varlink_unref(v);
        return 0;
}

/* === What is between them === */

struct direction { int from, to; char *text; size_t n, size; bool end; };

static void note(struct direction *d, const char *p, size_t n) { if (d->n + n > d->size) d->text = realloc(d->text, d->size = (d->n + n) * 2); memcpy(d->text + d->n, p, n); d->n += n; }

static void send_all(int fd, const char *p, size_t n, struct msghdr *with) {
        for (size_t at = 0; at < n;) {
                struct iovec iov = { (char *) p + at, n - at }; struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1 };
                if (with && at == 0) { mh.msg_control = with->msg_control; mh.msg_controllen = with->msg_controllen; }
                ssize_t k = sendmsg(fd, &mh, MSG_NOSIGNAL); if (k < 0 && errno == EAGAIN) { poll(&(struct pollfd) { fd, POLLOUT, 0 }, 1, -1); continue; } if (k < 0) return;
                at += k;
        }
}

static void pass(struct direction *d) {
        static char p[1 << 20], control[CMSG_SPACE(253 * sizeof(int))];
        struct iovec iov = { p, sizeof(p) }; struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control) };
        ssize_t n = recvmsg(d->from, &mh, MSG_CMSG_CLOEXEC | MSG_DONTWAIT);
        if (n < 0 && errno == EAGAIN) return;
        if (n <= 0) { d->end = true; shutdown(d->to, SHUT_WR); return; }
        struct cmsghdr *c = CMSG_FIRSTHDR(&mh);
        if (!c) { note(d, p, n); send_all(d->to, p, n, NULL); return; }
        /* Reading stops after data with descriptors, but may start with data before that. The descriptors belong to the last message. */
        ssize_t last = n - 1; while (last > 0 && p[last - 1]) last--;
        note(d, p, last); send_all(d->to, p, last, NULL);
        for (size_t i = 0; i < (c->cmsg_len - CMSG_LEN(0)) / sizeof(int); i++) { int fd; char b[40] = "<", t[32] = {}; memcpy(&fd, CMSG_DATA(c) + i * sizeof(int), sizeof(int)); if (pread(fd, t, 31, 0) >= 0) snprintf(b, sizeof(b), "<%s>", t); note(d, b, strlen(b)); }
        note(d, p + last, n - last); send_all(d->to, p + last, n - last, &mh);
        for (size_t i = 0; i < (c->cmsg_len - CMSG_LEN(0)) / sizeof(int); i++) { int fd; memcpy(&fd, CMSG_DATA(c) + i * sizeof(int), sizeof(int)); close(fd); }
}

static void print(const struct direction *d) {
        uint64_t hash = 14695981039346656037u; for (size_t i = 0; i < d->n; i++) hash = (hash ^ (unsigned char) d->text[i]) * 1099511628211u;
        printf("%zu bytes, hash %016llx\n", d->n, (unsigned long long) hash);
        for (size_t i = 0, start = 0; i < d->n; i++) { unsigned char c = d->text[i]; if (c == 0) { printf("\\0\n"); start = i + 1; } else if (i - start > 3000) continue; else if (c < 32 || c > 126) printf("\\%02x", c); else putchar(c); }
        puts("");
}

static pid_t start(const char *self, const char *what, const char *directory, char *args[], const char *output, const int *keep) {
        fflush(stdout); pid_t p = fork(); if (p) return p;
        char *argv[CONNECTIONS + 3] = { (char *) self, (char *) what }; for (int i = 0; args[i]; i++) argv[i + 2] = args[i];
        for (int i = 0; keep && i < CONNECTIONS; i++) fcntl(keep[i], F_SETFD, 0);
        setenv("LD_LIBRARY_PATH", directory, 1); if (!freopen(output, "w", stdout)) _exit(9); execv(self, argv); _exit(8);
}

static void cat(const char *title, const char *path) { printf("== %s\n", title); FILE *f = fopen(path, "re"); for (int c; f && (c = getc(f)) != EOF;) putchar(c); if (f) fclose(f); }

static void relay(const char *self, const char *client_libraries, const char *server_libraries, const char *directory, bool pairs) {
        char paths[4][128], numbers[2][CONNECTIONS][12], *args[2][CONNECTIONS + 1] = {}; static const char *const names[] = { "front", "back", "client", "server" };
        struct direction d[CONNECTIONS * 2] = {}; int n = 0, listener = -1, a[CONNECTIONS][2], b[CONNECTIONS][2], keep[2][CONNECTIONS], status[2];
        for (int i = 0; i < 4; i++) snprintf(paths[i], sizeof(paths[i]), "%s/%s", directory, names[i]);
        if (pairs) for (; n < CONNECTIONS; n++) {
                if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, a[n]) < 0 || socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, b[n]) < 0) abort();
                d[n * 2] = (struct direction) { .from = a[n][1], .to = b[n][1] }; d[n * 2 + 1] = (struct direction) { .from = b[n][1], .to = a[n][1] }; keep[0][n] = a[n][0]; keep[1][n] = b[n][0];
                for (int k = 0; k < 2; k++) { snprintf(numbers[k][n], sizeof(numbers[k][n]), "%d", keep[k][n]); args[k][n] = numbers[k][n]; }
        } else { args[0][0] = paths[0]; args[1][0] = paths[1]; struct sockaddr_un un = { .sun_family = AF_UNIX }; stpncpy(un.sun_path, paths[0], sizeof(un.sun_path) - 1); listener = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0); if (bind(listener, (struct sockaddr *) &un, sizeof(un)) < 0 || listen(listener, 10) < 0) abort(); }
        pid_t s = start(self, "--server", server_libraries, args[1], paths[3], pairs ? keep[1] : NULL); if (!pairs) for (int i = 0; i < 500 && access(paths[1], F_OK) < 0; i++) usleep(10000);
        pid_t c = start(self, "--client", client_libraries, args[0], paths[2], pairs ? keep[0] : NULL); if (pairs) for (int i = 0; i < CONNECTIONS; i++) { close(keep[0][i]); close(keep[1][i]); }
        for (;;) {
                struct pollfd p[CONNECTIONS * 2 + 1]; int open = 0; for (int i = 0; i < n * 2; i++) { p[i] = (struct pollfd) { d[i].end ? -1 : d[i].from, POLLIN, 0 }; open += !d[i].end; }
                p[n * 2] = (struct pollfd) { n < CONNECTIONS ? listener : -1, POLLIN, 0 }; if (!open && n == CONNECTIONS) break;
                if (poll(p, n * 2 + 1, 30000) <= 0) { puts("no end"); kill(c, SIGKILL); kill(s, SIGKILL); break; }
                for (int i = 0; i < n * 2; i++) if (p[i].revents) pass(&d[i]);
                if (p[n * 2].revents) { int x = accept4(listener, NULL, NULL, SOCK_CLOEXEC), y = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0); struct sockaddr_un un = { .sun_family = AF_UNIX }; stpncpy(un.sun_path, paths[1], sizeof(un.sun_path) - 1); if (connect(y, (struct sockaddr *) &un, sizeof(un)) < 0) perror("connect"); d[n * 2] = (struct direction) { .from = x, .to = y }; d[n * 2 + 1] = (struct direction) { .from = y, .to = x }; n++; }
        }
        waitpid(c, &status[0], 0); waitpid(s, &status[1], 0); printf("=== %s, exit status %d and %d\n", pairs ? "socket pairs" : "sockets", status[0], status[1]);
        cat("client", paths[2]); cat("server", paths[3]);
        for (int i = 0; i < n * 2; i++) { printf("== connection %d, %s: ", i / 2, i % 2 ? "server to client" : "client to server"); print(&d[i]); free(d[i].text); if (i % 2) { close(d[i].from); close(d[i].to); } }
        for (int i = 0; i < 4; i++) unlink(paths[i]);
        if (listener >= 0) close(listener);
}

int main(int argc, char *argv[]) {
        if (argc > 2 && !strcmp(argv[1], "--server")) return server(argc - 2, argv + 2);
        if (argc > 2 && !strcmp(argv[1], "--client")) return client(argc - 2, argv + 2);
        char directory[64]; snprintf(directory, sizeof(directory), "%s/oxw-XXXXXX", getenv("TMPDIR") ?: "/tmp"); if (!mkdtemp(directory)) return 1;
        const char *own = argc > 2 ? argv[1] : getenv("LD_LIBRARY_PATH") ?: "", *other = argc > 2 ? argv[2] : getenv("REFERENCE") ?: own;
        for (int i = argc > 2 ? 1 : 0; i < (argc > 2 ? 2 : 3); i++) for (int pairs = 0; pairs < 2; pairs++) relay(argv[0], i == 2 ? other : own, i == 1 ? other : own, directory, pairs);
        rmdir(directory);
        return 0;
}
