/* sd-varlink.c: calls every function of sd-varlink.h and prints every result, every callback, and every byte that is sent. Run once with each library and
 * compare. Everything happens on socket pairs and in a directory of its own. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>
#include <systemd/sd-daemon.h>
#include <systemd/sd-event.h>
#include <systemd/sd-json.h>
#include <systemd/sd-varlink.h>
#include <systemd/sd-varlink-idl.h>

typedef sd_json_variant V;
typedef sd_varlink L;
typedef sd_varlink_server S;
#define N(a) (sizeof(a) / sizeof(*(a)))
#define P(call) printf("%s = %lld\n", #call, (long long) (call))
/* Descriptors differ between the libraries, which have some of their own. */
#define FD(call) ({ int fd_ = (call); printf("%s %s %d\n", #call, fd_ >= 0 ? "is a descriptor," : "=", fd_ >= 0 ? fcntl(fd_, F_GETFL) & (O_NONBLOCK | O_ACCMODE) : fd_); fd_; })

static char directory[64];
static int depth;

static void show(const char *what, V *v) {
        char *s = NULL;
        printf("%*s%s ", depth * 2, "", what);
        if (sd_json_variant_format(v, 0, &s) < 0 || !v) puts("(null)");
        else printf("%.300s\n", s);
        free(s);
}

static void bytes(const char *p, size_t n) {
        for (size_t i = 0; i < n; i++)
                if (i == 300 && n > 400) { printf("... %zu more", n - 400); i = n - 100; }
                else if ((unsigned char) p[i] < 32 || (unsigned char) p[i] >= 127) printf("\\%02x", (unsigned char) p[i]);
                else putchar(p[i]);
}

/* What the library sent, message by message for descriptors. */
static size_t receive(int fd) {
        static char buffer[1 << 20], control[CMSG_SPACE(253 * sizeof(int))];
        size_t total = 0;
        for (;;) {
                struct iovec iov = { buffer, sizeof(buffer) };
                struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control) };
                ssize_t n = recvmsg(fd, &mh, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
                if (n <= 0) { printf(n < 0 ? " (%s)\n" : " (end)\n", n < 0 ? strerrorname_np(errno) : ""); return total; }
                total += n; printf(" sent %zd [", n); bytes(buffer, n); printf("]");
                for (struct cmsghdr *c = CMSG_FIRSTHDR(&mh); c; c = CMSG_NXTHDR(&mh, c)) {
                        if (c->cmsg_type != SCM_RIGHTS) continue;
                        size_t k = (c->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                        printf(" with %zu descriptors", k);
                        for (size_t i = 0; i < k; i++) { char b[16] = {}; int d; memcpy(&d, CMSG_DATA(c) + i * sizeof(int), sizeof(int)); if (pread(d, b, 15, 0) > 0) printf(" %s", b); close(d); }
                }
        }
}

static void put(int fd, const char *s, size_t n) { if (n == SIZE_MAX) n = strlen(s) + 1; if (send(fd, s, n, MSG_NOSIGNAL | MSG_DONTWAIT) != (ssize_t) n) printf("  put: %s\n", strerrorname_np(errno)); }
#define PUT(fd, s) put(fd, s, SIZE_MAX)
/* All of a literal, with zeros in the middle */
#define PUT_ALL(fd, s) put(fd, s, sizeof(s))

static void put_fds(int fd, const char *s, size_t n, const int *fds, size_t n_fds) {
        char control[CMSG_SPACE(300 * sizeof(int))] = {};
        struct iovec iov = { (char *) s, n };
        struct msghdr mh = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = CMSG_SPACE(n_fds * sizeof(int)) };
        struct cmsghdr *c = CMSG_FIRSTHDR(&mh);
        *c = (struct cmsghdr) { .cmsg_level = SOL_SOCKET, .cmsg_type = SCM_RIGHTS, .cmsg_len = CMSG_LEN(n_fds * sizeof(int)) };
        memcpy(CMSG_DATA(c), fds, n_fds * sizeof(int));
        if (sendmsg(fd, &mh, MSG_NOSIGNAL) < 0) printf("  sendmsg: %s\n", strerrorname_np(errno));
}

static int file(const char *text) { int fd = memfd_create("f", MFD_CLOEXEC); if (write(fd, text, strlen(text)) < 0) abort(); return fd; }

static void status(L *v) {
        uint64_t t = 0;
        int r = sd_varlink_get_timeout(v, &t);
        printf("  idle %d connected %d events %d timeout %d%s\n", sd_varlink_is_idle(v), sd_varlink_is_connected(v), sd_varlink_get_events(v), r, r < 0 ? "" : t == UINT64_MAX ? " infinite" : " set");
}

/* All steps until there is nothing to do. */
static void run(L *v) {
        printf("  steps");
        for (int i = 0; i < 500; i++) {
                int r = sd_varlink_process(v);
                printf(" %d", r);
                if (r <= 0) break;
        }
        puts("");
        status(v);
}

static void sockets(int *fds) { if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, fds) < 0) abort(); }

/* === Callbacks === */

enum { QUIET, CLOSE, UNREF, CLOSE_UNREF, RETURN_ERROR, CALL_AGAIN };
static int reply_mode;

static int on_reply(L *v, V *p, const char *error, sd_varlink_reply_flags_t flags, void *userdata) {
        const char *m = NULL; V *q = NULL;
        printf("  reply callback: error %s flags %lld userdata %ld ", error ?: "(null)", (long long) flags, (long) userdata);
        show("parameters", p);
        printf("  current method %d, parameters %d\n", sd_varlink_get_current_method(v, &m), sd_varlink_get_current_parameters(v, &q)); sd_json_variant_unref(q);
        int mode = reply_mode;
        if (mode != CALL_AGAIN) reply_mode = QUIET;
        switch (mode) {
        case CLOSE: P(sd_varlink_close(v)); break;
        case UNREF: P(sd_varlink_unref(v) == NULL); break;
        case CLOSE_UNREF: P(sd_varlink_close_unref(v) == NULL); break;
        case RETURN_ERROR: return -4711;
        case CALL_AGAIN: P(sd_varlink_invokeb(v, "a.b.Next", SD_JSON_BUILD_EMPTY_OBJECT)); break;
        }
        return 0;
}

static L *stashed;
static int later_fd = -1;

/* What it does is in the parameters. */
static int on_method(L *v, V *p, sd_varlink_method_flags_t flags, void *userdata) {
        const char *m = NULL, *what = sd_json_variant_string(sd_json_variant_by_key(p, "do")) ?: "";
        V *q = NULL;
        sd_varlink_get_current_method(v, &m);
        sd_varlink_get_current_parameters(v, &q);
        printf("  method %s flags %lld userdata %ld same parameters %d ", m, (long long) flags, (long) userdata, sd_json_variant_equal(p, q)); show("parameters", p);
        sd_json_variant_unref(q);
        depth++;
        #define DO(name) (!strcmp(what, name))
        int r = 0;
        if (DO("reply")) P(r = sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_STRING("a", "b"), SD_JSON_BUILD_PAIR_REAL("r", 1.5)));
        else if (DO("reply null")) P(r = sd_varlink_reply(v, NULL));
        else if (DO("reply twice")) { P(sd_varlink_reply(v, p)); P(sd_varlink_reply(v, p)); P(sd_varlink_error(v, "x.y.Z", NULL)); P(sd_varlink_notify(v, NULL)); P(sd_varlink_error_errno(v, 5)); }
        else if (DO("reply array")) P(r = sd_varlink_replyb(v, SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_INTEGER(1))));
        else if (DO("reply bad")) { P(r = sd_varlink_replyb(v, SD_JSON_BUILD_STRING("\xff"))); P(sd_varlink_replyb(v, SD_JSON_BUILD_STRING("x"))); }
        else if (DO("reply and fail")) { P(sd_varlink_reply(v, NULL)); r = -EIO; }
        else if (DO("nothing")) ;
        else if (DO("fail")) r = -ENOENT;
        else if (DO("fail strangely")) r = -4711;
        else if (DO("positive")) r = 5;
        else if (DO("error")) P(r = sd_varlink_error(v, "a.b.Error", p));
        else if (DO("error b")) P(r = sd_varlink_errorbo(v, "a.b.Error", SD_JSON_BUILD_PAIR_INTEGER("n", 7)));
        else if (DO("error null")) { P(sd_varlink_error(v, NULL, NULL)); P(sd_varlink_errorb(v, NULL, SD_JSON_BUILD_NULL)); P(r = sd_varlink_error(v, "\xff", NULL)); }
        else if (DO("error errno")) P(r = sd_varlink_error_errno(v, 13));
        else if (DO("error -errno")) P(r = sd_varlink_error_errno(v, -95));
        else if (DO("error 0")) P(r = sd_varlink_error_errno(v, 0));
        else if (DO("error 9999")) P(r = sd_varlink_error_errno(v, 9999));
        else if (DO("invalid string")) { V *s = NULL; sd_json_variant_new_string(&s, "field"); P(r = sd_varlink_error_invalid_parameter(v, s)); sd_json_variant_unref(s); }
        else if (DO("invalid object")) P(r = sd_varlink_error_invalid_parameter(v, p));
        else if (DO("invalid other")) { P(sd_varlink_error_invalid_parameter(v, (V *) 1)); P(sd_varlink_error_invalid_parameter(v, (V *) 9)); P(sd_varlink_error_invalid_parameter(v, NULL)); P(sd_varlink_reply(v, NULL)); }
        else if (DO("invalid name")) P(r = sd_varlink_error_invalid_parameter_name(v, "the name"));
        else if (DO("invalid null")) P(r = sd_varlink_error_invalid_parameter_name(v, NULL));
        else if (DO("notify")) { P(sd_varlink_notifybo(v, SD_JSON_BUILD_PAIR_INTEGER("n", 1))); P(sd_varlink_notify(v, NULL)); P(sd_varlink_notifyb(v, SD_JSON_BUILD_NULL)); P(r = sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_BOOLEAN("last", true))); }
        else if (DO("notify and error")) { P(sd_varlink_notify(v, p)); P(r = sd_varlink_error(v, "a.b.Late", NULL)); }
        else if (DO("sentinel empty")) { P(sd_varlink_set_sentinel(v, NULL)); P(sd_varlink_notify(v, NULL)); }
        else if (DO("sentinel error")) { P(sd_varlink_set_sentinel(v, "a.b.Wrong")); P(sd_varlink_set_sentinel(v, "a.b.None")); }
        else if (DO("sentinel bad error")) P(sd_varlink_set_sentinel(v, "\xff"));
        else if (DO("sentinel known error")) P(sd_varlink_set_sentinel(v, "org.varlink.service.PermissionDenied"));
        else if (DO("sentinel replies")) { P(sd_varlink_set_sentinel(v, "a.b.None")); for (int i = 0; i < 3; i++) P(sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_INTEGER("i", i))); }
        else if (DO("sentinel reply")) { P(sd_varlink_set_sentinel(v, NULL)); P(sd_varlink_reply(v, p)); }
        else if (DO("sentinel then error")) { P(sd_varlink_set_sentinel(v, "a.b.None")); P(sd_varlink_reply(v, NULL)); P(r = sd_varlink_error(v, "a.b.After", NULL)); }
        else if (DO("sentinel then fail")) { P(sd_varlink_set_sentinel(v, "a.b.None")); P(sd_varlink_reply(v, p)); r = -EPERM; }
        else if (DO("sentinel stash")) { P(sd_varlink_set_sentinel(v, "a.b.None")); stashed = sd_varlink_ref(v); }
        else if (DO("stash")) { sd_varlink_unref(stashed); stashed = sd_varlink_ref(v); }
        else if (DO("close")) P(sd_varlink_close(v));
        else if (DO("close and fail")) { P(sd_varlink_close(v)); r = -EIO; }
        else if (DO("reply and close")) { P(sd_varlink_reply(v, NULL)); P(sd_varlink_flush(v)); P(sd_varlink_close(v)); }
        else if (DO("unref server")) { S *s = sd_varlink_get_server(v); P(sd_varlink_server_unref(s) == NULL); P(sd_varlink_reply(v, NULL)); }
        else if (DO("shutdown")) { P(sd_varlink_server_shutdown(sd_varlink_get_server(v))); P(sd_varlink_reply(v, NULL)); }
        else if (DO("fds")) {
                int n = sd_varlink_get_n_fds(v);
                printf("  %d descriptors:", n);
                for (int i = 0; i <= n; i++) { char b[16] = {}; int fd = sd_varlink_peek_fd(v, i); if (fd >= 0 && pread(fd, b, 15, 0) >= 0) printf(" %s", b); else if (i < n || fd != -ENXIO) printf(" %d", fd); }
                puts(""); if (n > 0) { int fd = FD(sd_varlink_take_fd(v, 0)); close(fd); P(sd_varlink_take_fd(v, 0)); P(sd_varlink_peek_fd(v, 0)); P(sd_varlink_peek_dup_fd(v, 0)); P(sd_varlink_get_n_fds(v)); fd = FD(sd_varlink_peek_dup_fd(v, n - 1)); if (fd >= 0) close(fd); }
                P(sd_varlink_take_fd(v, 99)); P(sd_varlink_peek_dup_fd(v, 99));
                P(r = sd_varlink_reply(v, NULL));
        } else if (DO("send fds")) { P(sd_varlink_push_fd(v, file("one"))); int fd = file("two"); P(sd_varlink_push_dup_fd(v, fd)); close(fd); P(sd_varlink_reply(v, NULL)); }
        else if (DO("send fds with sentinel")) { P(sd_varlink_set_sentinel(v, NULL)); for (int i = 0; i < 3; i++) { P(sd_varlink_push_fd(v, file(i ? "x" : "first"))); P(sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_INTEGER("i", i))); } }
        else if (DO("fds and error")) { P(sd_varlink_push_fd(v, file("never"))); P(sd_varlink_error(v, "a.b.NoFds", NULL)); }
        else if (DO("fds and reset")) { P(sd_varlink_push_fd(v, file("never"))); P(sd_varlink_reset_fds(v)); P(sd_varlink_push_fd(v, file("this one"))); P(sd_varlink_reply(v, NULL)); }
        else if (DO("too many fds")) { int fd = file("many"); for (int i = 0; i < 253; i++) if (sd_varlink_push_dup_fd(v, fd) != i) puts("?"); P(sd_varlink_push_dup_fd(v, fd)); close(fd); P(sd_varlink_reply(v, NULL)); }
        else if (DO("dispatch")) {
                static const sd_json_dispatch_field t[] = { { "do", SD_JSON_VARIANT_STRING, NULL, 0, 0 }, { "n", SD_JSON_VARIANT_INTEGER, sd_json_dispatch_int, 0, SD_JSON_MANDATORY }, {} };
                int n = 0; P(r = sd_varlink_dispatch(v, p, t, &n)); printf("  n %d\n", n); if (r == 0) P(sd_varlink_reply(v, NULL));
        } else if (DO("upgrade")) {
                int in = -1, out = -1; P(r = sd_varlink_reply_and_upgrade(v, p, &in, &out)); P(sd_varlink_is_connected(v));
                if (r > 0) { printf("  different %d ", in != out); P(fcntl(in, F_GETFL) & O_NONBLOCK); if (write(out, "raw", 3) != 3) puts("?"); close(in); later_fd = out; r = 0; }
        } else if (DO("upgrade out")) { int out = -1; P(sd_varlink_reply_and_upgrade(v, p, NULL, NULL)); P(r = sd_varlink_reply_and_upgrade(v, NULL, NULL, &out)); close(out); }
        else if (DO("upgrade later")) P(r = sd_varlink_respond_and_upgradebo(v, SD_JSON_BUILD_PAIR_STRING("now", "raw")));
        else if (DO("userdata")) { P((long) sd_varlink_set_userdata(v, (void *) 55)); P((long) sd_varlink_get_userdata(v)); P(sd_varlink_reply(v, NULL)); }
        else printf("  unknown: %s\n", what);
        depth--;
        return r;
}

static int on_upgrade(L *v, int in, int out, void *userdata) {
        printf("  upgrade callback: different %d nonblocking %d userdata %ld connected %d\n", in != out, fcntl(in, F_GETFL) & O_NONBLOCK, (long) userdata, sd_varlink_is_connected(v));
        if (write(out, "after", 5) != 5) puts("?");
        close(in); close(out);
        return 0;
}

static int connect_mode;
static int on_connect(S *s, L *v, void *userdata) {
        printf("  connect callback userdata %ld, %u connections, link userdata %ld, server %d\n", (long) userdata, sd_varlink_server_current_connections(s), (long) sd_varlink_get_userdata(v), sd_varlink_get_server(v) == s);
        const char *d = sd_varlink_get_description(v); printf("  description %.*s\n", d ? (int) strcspn(d, "0123456789") : 6, d ?: "(null)");
        if (connect_mode == RETURN_ERROR) return -EIO;
        if (connect_mode == CLOSE) P(sd_varlink_close(v));
        return 0;
}
static void on_disconnect(S *s, L *v, void *userdata) { printf("  disconnect callback userdata %ld, %u connections, server %d connected %d\n", (long) userdata, sd_varlink_server_current_connections(s), sd_varlink_get_server(v) == NULL, sd_varlink_is_connected(v)); }

static SD_VARLINK_DEFINE_ENUM_TYPE(Kind, SD_VARLINK_DEFINE_ENUM_VALUE(small), SD_VARLINK_DEFINE_ENUM_VALUE(large));
static SD_VARLINK_DEFINE_STRUCT_TYPE(Part, SD_VARLINK_DEFINE_FIELD_BY_TYPE(kind, Kind, 0), SD_VARLINK_DEFINE_FIELD(size, SD_VARLINK_INT, SD_VARLINK_NULLABLE));
static SD_VARLINK_DEFINE_METHOD(Typed, SD_VARLINK_FIELD_COMMENT("What to do"), SD_VARLINK_DEFINE_INPUT(do, SD_VARLINK_STRING, 0), SD_VARLINK_DEFINE_INPUT(b, SD_VARLINK_BOOL, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_INPUT(i, SD_VARLINK_INT, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_INPUT(f, SD_VARLINK_FLOAT, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_INPUT(o, SD_VARLINK_OBJECT, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_INPUT(a, SD_VARLINK_ANY, SD_VARLINK_NULLABLE),
        SD_VARLINK_DEFINE_INPUT_BY_TYPE(part, Part, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_INPUT_BY_TYPE(parts, Part, SD_VARLINK_NULLABLE | SD_VARLINK_ARRAY), SD_VARLINK_DEFINE_INPUT_BY_TYPE(map, Kind, SD_VARLINK_NULLABLE | SD_VARLINK_MAP), SD_VARLINK_DEFINE_OUTPUT(out, SD_VARLINK_INT, 0));
static SD_VARLINK_DEFINE_METHOD_FULL(More, SD_VARLINK_REQUIRES_MORE, SD_VARLINK_DEFINE_INPUT(do, SD_VARLINK_STRING, 0));
static SD_VARLINK_DEFINE_METHOD_FULL(Up, SD_VARLINK_REQUIRES_UPGRADE, SD_VARLINK_DEFINE_INPUT(do, SD_VARLINK_STRING, 0));
static SD_VARLINK_DEFINE_ERROR(None);
static SD_VARLINK_DEFINE_INTERFACE(typed, "a.typed", SD_VARLINK_INTERFACE_COMMENT("With types"), &vl_type_Kind, &vl_type_Part, &vl_method_Typed, &vl_method_More, &vl_method_Up, &vl_error_None);
static SD_VARLINK_DEFINE_INTERFACE(twice, "a.twice", &vl_error_None, &vl_method_Typed, &vl_error_None);
static SD_VARLINK_DEFINE_INTERFACE(double_name, "a.doubled", &vl_error_None, &(const sd_varlink_symbol) { .name = "None", .symbol_type = SD_VARLINK_ERROR });

static S *server(sd_varlink_server_flags_t flags) {
        S *s = NULL;
        if (sd_varlink_server_new(&s, flags) < 0) { puts("no server"); abort(); }
        sd_varlink_server_set_userdata(s, (void *) 11);
        sd_varlink_server_bind_method_many(s, "a.b.Do", on_method, "a.typed.Typed", on_method, "a.typed.More", on_method, "a.typed.Up", on_method);
        sd_varlink_server_add_interface(s, &vl_interface_typed);
        return s;
}

/* === Sections === */

static void invalid(void) {
        L *v = (void *) 1; S *s = (void *) 1; uid_t u; gid_t g; pid_t p; uint64_t t; const char *c; V *j; int a, b;
        P(sd_varlink_connect_address(NULL, "/x")); P(sd_varlink_connect_address(&v, NULL)); P(sd_varlink_connect_exec(NULL, "x", NULL)); P(sd_varlink_connect_exec(&v, NULL, NULL)); P(sd_varlink_connect_url(NULL, "unix:/x")); P(sd_varlink_connect_url(&v, NULL)); P(sd_varlink_connect_fd(NULL, 0)); P(sd_varlink_connect_fd(&v, -1)); P(sd_varlink_connect_fd(&v, 999)); P(sd_varlink_connect_fd_pair(&v, 0, -1, NULL)); P(sd_varlink_connect_fd_pair(&v, 0, 999, NULL)); P(v == (void *) 1);
        P(sd_varlink_ref(NULL) == NULL); P(sd_varlink_unref(NULL) == NULL); P(sd_varlink_close_unref(NULL) == NULL); P(sd_varlink_flush_close_unref(NULL) == NULL); P(sd_varlink_server_ref(NULL) == NULL); P(sd_varlink_server_unref(NULL) == NULL);
        P(sd_varlink_get_fd(NULL)); P(sd_varlink_get_input_fd(NULL)); P(sd_varlink_get_output_fd(NULL)); P(sd_varlink_get_events(NULL)); P(sd_varlink_get_timeout(NULL, &t)); P(sd_varlink_attach_event(NULL, NULL, 0)); sd_varlink_detach_event(NULL); P(sd_varlink_get_event(NULL) == NULL); P(sd_varlink_process(NULL)); P(sd_varlink_wait(NULL, 0)); P(sd_varlink_is_idle(NULL)); P(sd_varlink_is_connected(NULL)); P(sd_varlink_flush(NULL)); P(sd_varlink_close(NULL));
        P(sd_varlink_send(NULL, "a.b.C", NULL)); P(sd_varlink_sendb(NULL, "a.b.C", SD_JSON_BUILD_NULL)); P(sd_varlink_invoke(NULL, "a.b.C", NULL)); P(sd_varlink_invokeb(NULL, "a.b.C", SD_JSON_BUILD_NULL)); P(sd_varlink_observe(NULL, "a.b.C", NULL)); P(sd_varlink_observeb(NULL, "a.b.C", SD_JSON_BUILD_NULL)); P(sd_varlink_call(NULL, "a.b.C", NULL, NULL, NULL)); P(sd_varlink_call_full(NULL, "a.b.C", NULL, NULL, NULL, NULL)); P(sd_varlink_callb(NULL, "a.b.C", NULL, NULL, SD_JSON_BUILD_NULL)); P(sd_varlink_callb_full(NULL, "a.b.C", NULL, NULL, NULL, SD_JSON_BUILD_NULL));
        P(sd_varlink_collect(NULL, "a.b.C", NULL, NULL, NULL)); P(sd_varlink_collect_full(NULL, "a.b.C", NULL, NULL, NULL, NULL)); P(sd_varlink_collectb(NULL, "a.b.C", NULL, NULL, SD_JSON_BUILD_NULL)); P(sd_varlink_call_and_upgrade(NULL, "a.b.C", NULL, NULL, NULL, &a, &b)); P(sd_varlink_call_and_upgradeb(NULL, "a.b.C", NULL, NULL, &a, &b, SD_JSON_BUILD_NULL));
        P(sd_varlink_reply(NULL, NULL)); P(sd_varlink_replyb(NULL, SD_JSON_BUILD_NULL)); P(sd_varlink_reply_and_upgrade(NULL, NULL, &a, &b)); P(sd_varlink_respond_and_upgrade(NULL, NULL)); P(sd_varlink_respond_and_upgradeb(NULL, SD_JSON_BUILD_NULL)); P(sd_varlink_error(NULL, "a.b.C", NULL)); P(sd_varlink_errorb(NULL, "a.b.C", SD_JSON_BUILD_NULL)); P(sd_varlink_error_invalid_parameter(NULL, NULL)); P(sd_varlink_error_invalid_parameter_name(NULL, "x")); P(sd_varlink_error_errno(NULL, 1)); P(sd_varlink_notify(NULL, NULL)); P(sd_varlink_notifyb(NULL, SD_JSON_BUILD_NULL)); P(sd_varlink_dispatch_again(NULL));
        P(sd_varlink_get_current_method(NULL, &c)); P(sd_varlink_get_current_parameters(NULL, &j)); P(sd_varlink_dispatch(NULL, NULL, NULL, NULL)); P(sd_varlink_push_fd(NULL, 0)); P(sd_varlink_push_dup_fd(NULL, 0)); P(sd_varlink_reset_fds(NULL)); P(sd_varlink_peek_fd(NULL, 0)); P(sd_varlink_peek_dup_fd(NULL, 0)); P(sd_varlink_take_fd(NULL, 0)); P(sd_varlink_get_n_fds(NULL)); P(sd_varlink_set_allow_fd_passing_input(NULL, 1)); P(sd_varlink_set_allow_fd_passing_output(NULL, 1));
        P(sd_varlink_bind_reply(NULL, NULL)); P(sd_varlink_bind_upgrade(NULL, NULL)); P(sd_varlink_set_userdata(NULL, NULL) == NULL); P(sd_varlink_get_userdata(NULL) == NULL); P(sd_varlink_set_sentinel(NULL, NULL)); P(sd_varlink_get_peer_uid(NULL, &u)); P(sd_varlink_get_peer_gid(NULL, &g)); P(sd_varlink_get_peer_pid(NULL, &p)); P(sd_varlink_get_peer_pidfd(NULL)); P(sd_varlink_set_relative_timeout(NULL, 0)); P(sd_varlink_get_server(NULL) == NULL); P(sd_varlink_set_description(NULL, "x")); P(sd_varlink_get_description(NULL) == NULL); P(sd_varlink_set_input_sensitive(NULL));
        P(sd_varlink_server_new(NULL, 0)); P(sd_varlink_server_new(&s, 1 << 11)); P(sd_varlink_server_new(&s, -1)); P(s == (void *) 1); P(sd_varlink_server_set_info(NULL, NULL, NULL, NULL, NULL)); P(sd_varlink_server_listen_address(NULL, "/x", 0)); P(sd_varlink_server_listen_fd(NULL, 0)); P(sd_varlink_server_listen_auto(NULL)); P(sd_varlink_server_listen_name(NULL, "x")); P(sd_varlink_server_add_connection(NULL, 0, NULL)); P(sd_varlink_server_add_connection_pair(NULL, 0, 0, NULL, NULL)); P(sd_varlink_server_add_connection_stdio(NULL, NULL));
        P(sd_varlink_server_bind_method(NULL, "a.b.C", on_method)); P(sd_varlink_server_bind_method_many(NULL, "a.b.C", on_method)); P(sd_varlink_server_bind_connect(NULL, NULL)); P(sd_varlink_server_bind_disconnect(NULL, NULL)); P(sd_varlink_server_add_interface(NULL, &vl_interface_typed)); P(sd_varlink_server_add_interface_many(NULL, &vl_interface_typed)); P(sd_varlink_server_set_userdata(NULL, NULL) == NULL); P(sd_varlink_server_get_userdata(NULL) == NULL); P(sd_varlink_server_attach_event(NULL, NULL, 0)); P(sd_varlink_server_detach_event(NULL)); P(sd_varlink_server_get_event(NULL) == NULL); P(sd_varlink_server_loop_auto(NULL)); P(sd_varlink_server_shutdown(NULL)); P(sd_varlink_server_set_exit_on_idle(NULL, 1));
        P(sd_varlink_server_connections_max(NULL)); P(sd_varlink_server_connections_per_uid_max(NULL)); P(sd_varlink_server_set_connections_max(NULL, 1)); P(sd_varlink_server_set_connections_per_uid_max(NULL, 1)); P(sd_varlink_server_current_connections(NULL)); P(sd_varlink_server_set_description(NULL, "x"));
        struct rlimit l, k; getrlimit(RLIMIT_NOFILE, &l); for (int i = 0; i < 4; i++) { k = l; k.rlim_cur = ((int[]) { 50, 170, 512, 100000 })[i]; if (k.rlim_cur <= l.rlim_max && setrlimit(RLIMIT_NOFILE, &k) == 0) printf("%d descriptors: %u %u\n", (int) k.rlim_cur, sd_varlink_server_connections_max(NULL), sd_varlink_server_connections_per_uid_max(NULL)); } setrlimit(RLIMIT_NOFILE, &l);

        static const char *const errors[] = { SD_VARLINK_ERROR_DISCONNECTED, SD_VARLINK_ERROR_TIMEOUT, SD_VARLINK_ERROR_PROTOCOL, SD_VARLINK_ERROR_SYSTEM, SD_VARLINK_ERROR_INTERACTIVE_AUTHENTICATION_REQUIRED, SD_VARLINK_ERROR_INTERFACE_NOT_FOUND, SD_VARLINK_ERROR_METHOD_NOT_FOUND, SD_VARLINK_ERROR_METHOD_NOT_IMPLEMENTED, SD_VARLINK_ERROR_INVALID_PARAMETER, SD_VARLINK_ERROR_PERMISSION_DENIED, SD_VARLINK_ERROR_EXPECTED_MORE, SD_VARLINK_ERROR_EXPECTED_UPGRADE, "x", "" };
        static const char *const parameters[] = { "{}", "{\"origin\":\"linux\",\"errno\":2,\"errnoName\":\"ENOENT\"}", "{\"errno\":5}", "{\"errno\":0}", "{\"errno\":-5}", "{\"errno\":4095}", "{\"errno\":4096}", "{\"errno\":\"5\"}", "{\"errno\":5.0}", "{\"errno\":5.5}", "{\"origin\":\"other\",\"errno\":5}", "{\"origin\":5,\"errno\":5}", "{\"origin\":null,\"errno\":5}", "{\"errnoName\":\"EWOULDBLOCK\"}", "{\"errnoName\":\"nonsense\",\"errno\":5}", "{\"errnoName\":7,\"errno\":5}", "{\"errnoName\":\"\"}", "{\"parameter\":\"x\"}", "{\"parameter\":5}", "[]", "5" };
        P(sd_varlink_error_to_errno(NULL, NULL)); P(sd_varlink_error_is_invalid_parameter(NULL, NULL, NULL));
        for (size_t i = 0; i < N(errors); i++) {
                printf("%s: %d %d %d", errors[i], sd_varlink_error_to_errno(errors[i], NULL), sd_varlink_error_is_invalid_parameter(errors[i], NULL, NULL), sd_varlink_error_is_invalid_parameter(errors[i], NULL, "x"));
                for (size_t k = 0; k < N(parameters); k++) { V *q = NULL; sd_json_parse(parameters[k], 0, &q, NULL, NULL); printf(" %d/%d%d", sd_varlink_error_to_errno(errors[i], q), sd_varlink_error_is_invalid_parameter(errors[i], q, "x"), sd_varlink_error_is_invalid_parameter(errors[i], q, NULL)); sd_json_variant_unref(q); }
                puts("");
        }
        for (int e = 1; e < 200; e++) { V *q = NULL; const char *n = strerrorname_np(e); if (!n) continue; sd_json_buildo(&q, SD_JSON_BUILD_PAIR_STRING("errnoName", n)); if (sd_varlink_error_to_errno(SD_VARLINK_ERROR_SYSTEM, q) != -e) printf("%s?\n", n); sd_json_variant_unref(q); }
}

/* A client, and what it makes of messages of the other side. */
static L *client(int *peer) { int p[2]; L *v = NULL; sockets(p); if (sd_varlink_connect_fd(&v, p[0]) < 0) abort(); *peer = p[1]; sd_varlink_bind_reply(v, on_reply); sd_varlink_set_userdata(v, (void *) 7); return v; }

static void clients(void) {
        int peer; L *v = client(&peer);
        uid_t u = 7; gid_t g = 7; pid_t p = 7; const char *c = "(untouched)"; V *j = NULL, *q = NULL;
        status(v); FD(sd_varlink_get_fd(v)); FD(sd_varlink_get_input_fd(v)); FD(sd_varlink_get_output_fd(v)); P(sd_varlink_get_timeout(v, NULL)); P(sd_varlink_process(v)); P(sd_varlink_wait(v, 0)); P(sd_varlink_wait(v, 1000)); P(sd_varlink_flush(v)); P(sd_varlink_dispatch_again(v));
        P(sd_varlink_get_peer_uid(v, &u)); P(u == getuid()); P(sd_varlink_get_peer_gid(v, &g)); P(g == getgid()); P(sd_varlink_get_peer_pid(v, &p)); P(p == getpid()); int pidfd = FD(sd_varlink_get_peer_pidfd(v)); P(pidfd == sd_varlink_get_peer_pidfd(v)); P(sd_varlink_get_peer_uid(v, NULL)); P(sd_varlink_get_peer_gid(v, NULL)); P(sd_varlink_get_peer_pid(v, NULL));
        P(sd_varlink_get_server(v) == NULL); P(sd_varlink_get_event(v) == NULL); P(sd_varlink_get_description(v) == NULL); P(sd_varlink_set_description(v, "name")); const char *d = sd_varlink_get_description(v); P(sd_varlink_set_description(v, "name")); P(d == sd_varlink_get_description(v)); puts(d); P(sd_varlink_set_description(v, "other")); puts(sd_varlink_get_description(v)); P(sd_varlink_set_description(v, NULL)); P(sd_varlink_set_description(v, NULL)); P(sd_varlink_get_description(v) == NULL);
        P((long) sd_varlink_get_userdata(v)); P((long) sd_varlink_set_userdata(v, (void *) 8)); P((long) sd_varlink_set_userdata(v, (void *) 7)); P(sd_varlink_bind_reply(v, on_reply)); P(sd_varlink_bind_reply(v, (sd_varlink_reply_t) on_upgrade)); P(sd_varlink_bind_reply(v, NULL)); P(sd_varlink_bind_reply(v, on_reply)); P(sd_varlink_bind_upgrade(v, on_upgrade)); P(sd_varlink_bind_upgrade(v, (sd_varlink_upgrade_t) on_reply)); P(sd_varlink_bind_upgrade(v, NULL));
        P(sd_varlink_get_current_method(v, &c)); P(sd_varlink_get_current_method(v, NULL)); P(sd_varlink_get_current_parameters(v, &j)); P(sd_varlink_get_current_parameters(v, NULL)); puts(c);
        P(sd_varlink_reply(v, NULL)); P(sd_varlink_notify(v, NULL)); P(sd_varlink_error(v, "a.b.C", NULL)); P(sd_varlink_set_sentinel(v, NULL)); P(sd_varlink_respond_and_upgrade(v, NULL)); P(sd_varlink_reply_and_upgrade(v, NULL, NULL, NULL)); { int a, b; P(sd_varlink_reply_and_upgrade(v, NULL, &a, &b)); P(sd_varlink_call_and_upgrade(v, "x", NULL, NULL, NULL, NULL, NULL)); }
        P(sd_varlink_push_fd(v, 0)); P(sd_varlink_push_dup_fd(v, 0)); P(sd_varlink_push_fd(v, -1)); P(sd_varlink_push_dup_fd(v, -1)); P(sd_varlink_push_dup_fd(v, 999)); P(sd_varlink_peek_fd(v, 0)); P(sd_varlink_peek_dup_fd(v, 0)); P(sd_varlink_take_fd(v, 0)); P(sd_varlink_get_n_fds(v)); P(sd_varlink_reset_fds(v));
        P(sd_varlink_set_allow_fd_passing_input(v, 5)); P(sd_varlink_set_allow_fd_passing_input(v, 1)); P(sd_varlink_get_n_fds(v)); P(sd_varlink_set_allow_fd_passing_input(v, 0)); P(sd_varlink_set_allow_fd_passing_input(v, 0)); P(sd_varlink_set_allow_fd_passing_output(v, 1)); P(sd_varlink_set_allow_fd_passing_output(v, 1)); P(sd_varlink_set_allow_fd_passing_output(v, 0));

        /* Several calls on their way */
        sd_json_parse("{\"x\":[1,2]}", 0, &q, NULL, NULL);
        P(sd_varlink_send(v, "a.b.Oneway", q)); P(sd_varlink_send(v, "a.b.Oneway", NULL)); P(sd_varlink_send(v, NULL, NULL)); P(sd_varlink_send(v, "\xff", NULL)); P(sd_varlink_sendb(v, "a.b.C", SD_JSON_BUILD_LITERAL("["))); P(sd_varlink_sendbo(v, "a.b.C", SD_JSON_BUILD_PAIR_INTEGER("i", 1))); P(sd_varlink_sendb(v, "a.b.C", SD_JSON_BUILD_NULL)); P(sd_varlink_sendb(v, "a.b.C", SD_JSON_BUILD_EMPTY_OBJECT)); P(sd_varlink_sendb(v, "a.b.C", SD_JSON_BUILD_EMPTY_ARRAY)); status(v);
        P(sd_varlink_invoke(v, "a.b.C", q)); status(v); P(sd_varlink_invokebo(v, "a.b.D", SD_JSON_BUILD_PAIR_REAL("r", 0.5))); P(sd_varlink_send(v, "a.b.E", NULL)); P(sd_varlink_observe(v, "a.b.C", NULL)); P(sd_varlink_call(v, "a.b.C", NULL, NULL, NULL)); P(sd_varlink_collect(v, "a.b.C", NULL, NULL, NULL)); run(v); receive(peer);
        PUT(peer, "{}"); run(v); PUT(peer, "{\"parameters\":{\"a\":1}}"); run(v); PUT(peer, "{}"); run(v);
        P(sd_varlink_observeb(v, "a.b.C", SD_JSON_BUILD_NULL)); P(sd_varlink_invoke(v, "a.b.C", NULL)); P(sd_varlink_observe(v, "x", NULL)); run(v); receive(peer); PUT(peer, "{\"continues\":true}"); PUT_ALL(peer, "{\"continues\":true,\"parameters\":{\"n\":1}}\0{\"continues\":true,\"parameters\":null}"); run(v); PUT(peer, "{\"continues\":false}"); run(v); P(sd_varlink_get_events(v));
        /* In small pieces */
        P(sd_varlink_invoke(v, "a.b.C", NULL)); run(v); receive(peer); put(peer, "{\"para", 6); run(v); put(peer, "meters\":{}", 10); run(v); put(peer, "}", 2); run(v);
        sd_varlink_unref(v); receive(peer); close(peer);

        /* Replies that are no good, or special */
        static const char *const replies[] = { "{}", "{\"parameters\":{}}", "{\"parameters\":null}", "{\"parameters\":[]}", "{\"parameters\":1}", "{\"parameters\":{},\"parameters\":{}}", "{\"error\":\"x.y.Z\"}", "{\"error\":\"x.y.Z\",\"parameters\":{\"p\":1}}", "{\"error\":5}", "{\"error\":null}", "{\"error\":\"\"}", "{\"error\":\"a\",\"error\":\"b\"}", "{\"continues\":true}", "{\"continues\":false}", "{\"continues\":1}", "{\"continues\":true,\"continues\":true}", "{\"continues\":false,\"continues\":true}", "{\"error\":\"x\",\"continues\":true}", "{\"method\":\"a.b.C\"}", "{\"other\":1}", "[]", "\"x\"", "{", "", "{} {}", " {} ", "\xff" };
        for (size_t i = 0; i < N(replies); i++)
                for (int more = 0; more < 2; more++) {
                        printf("== reply %s to %s\n", replies[i], more ? "observe" : "invoke");
                        v = client(&peer); if (more) sd_varlink_observe(v, "a.b.C", NULL); else sd_varlink_invoke(v, "a.b.C", NULL);
                        PUT(peer, replies[i]); run(v); receive(peer); sd_varlink_unref(v); close(peer);
                }
        /* Callbacks that do something with the connection */
        for (reply_mode = CLOSE; reply_mode <= CALL_AGAIN;)
                for (int how = 0; how < 3; how++) {
                        int mode = reply_mode; if (mode == QUIET) break;
                        printf("== mode %d at %s\n", mode, how == 0 ? "a reply" : how == 1 ? "the end" : "a mistake");
                        v = client(&peer); sd_varlink_ref(v); sd_varlink_invoke(v, "a.b.C", NULL); if (how == 0) PUT(peer, "{}"); else if (how == 1) shutdown(peer, SHUT_RDWR); else PUT(peer, "nonsense");
                        run(v); if ((mode != UNREF && mode != CLOSE_UNREF) || reply_mode == mode) sd_varlink_unref(v); reply_mode = QUIET; receive(peer); close(peer); run(v); P(sd_varlink_flush_close_unref(v) == NULL);
                        reply_mode = how == 2 ? mode + 1 : mode;
                }
        reply_mode = QUIET;
        /* The other side goes away */
        v = client(&peer); close(peer); run(v); P(sd_varlink_wait(v, 0)); run(v); P(sd_varlink_flush(v)); P(sd_varlink_close(v)); sd_varlink_unref(v);
        v = client(&peer); P(sd_varlink_invoke(v, "a.b.C", NULL)); close(peer); P(sd_varlink_flush(v)); run(v); sd_varlink_unref(v);
        v = client(&peer); P(sd_varlink_invoke(v, "a.b.C", NULL)); PUT(peer, "{\"parameters\":{\"last\":1}}"); close(peer); run(v); sd_varlink_unref(v);
        /* Everything after the end */
        v = client(&peer); P(sd_varlink_close(v)); status(v); P(sd_varlink_process(v)); P(sd_varlink_wait(v, 0)); P(sd_varlink_flush(v)); P(sd_varlink_get_fd(v)); P(sd_varlink_get_input_fd(v)); P(sd_varlink_get_output_fd(v)); P(sd_varlink_send(v, "x", NULL)); P(sd_varlink_invoke(v, "x", NULL)); P(sd_varlink_observe(v, "x", NULL)); P(sd_varlink_call(v, "x", NULL, NULL, NULL)); P(sd_varlink_collect(v, "x", NULL, NULL, NULL)); P(sd_varlink_reply(v, NULL)); P(sd_varlink_error(v, "x", NULL)); P(sd_varlink_notify(v, NULL)); P(sd_varlink_respond_and_upgrade(v, NULL)); P(sd_varlink_dispatch_again(v)); P(sd_varlink_set_sentinel(v, NULL)); P(sd_varlink_get_n_fds(v)); P(sd_varlink_reset_fds(v)); P(sd_varlink_set_description(v, "late")); P(sd_varlink_set_relative_timeout(v, 5)); P(sd_varlink_set_allow_fd_passing_input(v, 1)); P(sd_varlink_set_allow_fd_passing_output(v, 1)); P(sd_varlink_close(v)); { int a; P(sd_varlink_call_and_upgrade(v, "x", NULL, NULL, NULL, &a, NULL)); } sd_varlink_unref(v); receive(peer); close(peer);
        /* Large messages take several reads and writes */
        v = client(&peer); char *big = malloc(700001); memset(big, 'x', 700000); big[700000] = 0; P(sd_varlink_invokebo(v, "a.b.Big", SD_JSON_BUILD_PAIR_STRING("big", big), SD_JSON_BUILD_PAIR_STRING("small", "y"))); size_t n = 0; for (int i = 0; i < 100; i++) { int r = sd_varlink_process(v); size_t k = receive(peer); n += k; if (r <= 0 && !k) break; } printf("%zu bytes\n", n); free(big);
        fcntl(peer, F_SETFL, 0); if (fork() == 0) { put(peer, "{\"parameters\":{\"p\":\"", 20); for (int i = 0; i < 50000; i++) if (write(peer, "0123456789", 10) != 10) break; put(peer, "\"}}", 4); _exit(0); } int steps = 0, r; while (sd_varlink_is_idle(v) == 0) { r = sd_varlink_process(v); if (r < 0) break; if (r == 0) sd_varlink_wait(v, UINT64_MAX); steps++; } printf("large reply, %d\n", steps > 5); wait(NULL); sd_varlink_unref(v); close(peer);
        /* Nothing is read before connect() is done, timeouts */
        v = client(&peer); P(sd_varlink_set_relative_timeout(v, 20000)); P(sd_varlink_invoke(v, "a.b.C", NULL)); uint64_t t = 0; P(sd_varlink_get_timeout(v, &t)); struct timespec now; clock_gettime(CLOCK_MONOTONIC, &now); int64_t left = (int64_t) t - now.tv_sec * 1000000LL - now.tv_nsec / 1000; P(left > 0 && left <= 20000); run(v); P(sd_varlink_wait(v, UINT64_MAX)); run(v); receive(peer); sd_varlink_unref(v); close(peer);
        v = client(&peer); P(sd_varlink_set_relative_timeout(v, 0)); P(sd_varlink_invoke(v, "a.b.C", NULL)); P(sd_varlink_get_timeout(v, &t)); clock_gettime(CLOCK_MONOTONIC, &now); left = (int64_t) t - now.tv_sec * 1000000LL - now.tv_nsec / 1000; P(left > 44000000 && left <= 45000000); P(sd_varlink_set_relative_timeout(v, UINT64_MAX)); P(sd_varlink_get_timeout(v, &t)); P(t == UINT64_MAX); sd_varlink_unref(v); close(peer);
        /* Two descriptors, and those that are no sockets */
        int in[2], out[2]; if (pipe2(in, O_CLOEXEC) < 0 || pipe2(out, O_CLOEXEC) < 0) abort(); struct ucred uc = { .pid = 1, .uid = 2, .gid = 3 };
        P(sd_varlink_connect_fd_pair(&v, in[0], out[1], &uc)); P(sd_varlink_bind_reply(v, on_reply)); P(sd_varlink_get_fd(v)); FD(sd_varlink_get_input_fd(v)); FD(sd_varlink_get_output_fd(v)); P(sd_varlink_get_peer_uid(v, &u)); P(u); P(sd_varlink_get_peer_gid(v, &g)); P(g); P(sd_varlink_get_peer_pid(v, &p)); P(p); P(sd_varlink_get_peer_pidfd(v)); P(sd_varlink_set_allow_fd_passing_input(v, 1)); P(sd_varlink_set_allow_fd_passing_output(v, 1)); P(sd_varlink_set_allow_fd_passing_input(v, 0)); P(sd_varlink_invoke(v, "a.b.C", NULL)); run(v); char b[100] = {}; P(read(out[0], b, 99)); puts(b); P(write(in[1], "{}", 3)); run(v); close(in[1]); run(v); sd_varlink_unref(v); close(out[0]);
        if (pipe2(in, O_CLOEXEC) < 0) abort();
        struct ucred none = { .pid = 0, .uid = -1, .gid = -1 }; P(sd_varlink_connect_fd_pair(&v, in[0], in[1], &none)); P(sd_varlink_get_peer_uid(v, &u)); P(sd_varlink_get_peer_gid(v, &g)); P(sd_varlink_get_peer_pid(v, &p)); sd_varlink_unref(v);
        if (pipe2(in, O_CLOEXEC) < 0) abort();
        P(sd_varlink_connect_fd(&v, in[0])); P(sd_varlink_get_peer_uid(v, &u)); P(sd_varlink_set_allow_fd_passing_input(v, 1)); P(sd_varlink_invoke(v, "x", NULL)); run(v); sd_varlink_unref(v); close(in[1]);
        /* Descriptors that come with replies */
        v = client(&peer); P(sd_varlink_set_allow_fd_passing_input(v, 1)); P(sd_varlink_invoke(v, "a.b.C", NULL)); int f[2] = { file("eins"), file("zwei") }; put_fds(peer, "{}", 3, f, 2); run(v); P(sd_varlink_invoke(v, "a.b.C", NULL)); put(peer, "{", 1); run(v); put_fds(peer, "}", 2, f, 1); run(v); sd_varlink_unref(v); close(peer);
        v = client(&peer); P(sd_varlink_invoke(v, "a.b.C", NULL)); put_fds(peer, "{}", 3, f, 2); run(v); sd_varlink_unref(v); close(peer); close(f[0]); close(f[1]);
        /* Secrets */
        v = client(&peer); P(sd_varlink_set_input_sensitive(v)); P(sd_varlink_invoke(v, "a.b.C", NULL)); PUT_ALL(peer, "{\"parameters\":{\"secret\":\"a long secret\"}}\0{}"); run(v); sd_varlink_unref(v); close(peer);
        v = client(&peer); sd_json_variant_sensitive(q); P(sd_varlink_invoke(v, "a.b.C", q)); P(sd_varlink_invoke(v, "a.b.C", q)); run(v); P(sd_varlink_invoke(v, "a.b.D", NULL)); run(v); receive(peer); sd_varlink_unref(v); close(peer);
        sd_json_variant_unref(q);
}

static void servers(void) {
        S *s = NULL; L *v = NULL;
        P(sd_varlink_server_new(&s, 0)); P(sd_varlink_server_bind_method(s, "a.b.C", on_method)); P(sd_varlink_server_bind_method(s, "a.b.C", on_method)); P(sd_varlink_server_bind_method(s, "a.b.C", (sd_varlink_method_t) on_reply)); P(sd_varlink_server_bind_method(s, NULL, on_method)); P(sd_varlink_server_bind_method(s, "a", NULL)); P(sd_varlink_server_bind_method(s, "org.varlink.service.X", on_method)); P(sd_varlink_server_bind_method(s, "io.systemd.X", on_method)); P(sd_varlink_server_bind_method(s, "io.systemd.X.Y", on_method)); P(sd_varlink_server_bind_method(s, "io.systemdX.Y", on_method)); P(sd_varlink_server_bind_method(s, "io.systemd", on_method)); P(sd_varlink_server_bind_method_many(s, "m.a.A", on_method, "m.a.B", on_method, "io.systemd.X", on_method, "m.a.C", on_method)); P(sd_varlink_server_bind_method_many_internal(s, NULL));
        P(sd_varlink_server_bind_connect(s, on_connect)); P(sd_varlink_server_bind_connect(s, on_connect)); P(sd_varlink_server_bind_connect(s, (sd_varlink_connect_t) on_disconnect)); P(sd_varlink_server_bind_connect(s, NULL)); P(sd_varlink_server_bind_disconnect(s, on_disconnect)); P(sd_varlink_server_bind_disconnect(s, (sd_varlink_disconnect_t) on_connect)); P(sd_varlink_server_bind_disconnect(s, NULL));
        P(sd_varlink_server_add_interface(s, &vl_interface_typed)); P(sd_varlink_server_add_interface(s, &vl_interface_typed)); P(sd_varlink_server_add_interface(s, NULL)); P(sd_varlink_server_add_interface_many(s, &vl_interface_twice, &vl_interface_double_name)); P(sd_varlink_server_add_interface(s, &vl_interface_double_name)); { sd_varlink_interface *p = NULL; sd_varlink_idl_parse("interface io.systemd", NULL, NULL, &p); P(sd_varlink_server_add_interface(s, p)); sd_varlink_interface_free(p); }
        P((long) sd_varlink_server_set_userdata(s, (void *) 3)); P((long) sd_varlink_server_get_userdata(s)); P(sd_varlink_server_set_description(s, "d")); P(sd_varlink_server_set_description(s, "d")); P(sd_varlink_server_set_description(s, NULL)); P(sd_varlink_server_set_connections_max(s, 0)); P(sd_varlink_server_set_connections_per_uid_max(s, 0)); P(sd_varlink_server_set_connections_max(s, 5)); P(sd_varlink_server_set_connections_per_uid_max(s, 4)); P(sd_varlink_server_connections_max(s)); P(sd_varlink_server_connections_per_uid_max(s)); P(sd_varlink_server_current_connections(s)); P(sd_varlink_server_get_event(s) == NULL); P(sd_varlink_server_detach_event(s)); P(sd_varlink_server_set_exit_on_idle(s, 1)); P(sd_varlink_server_set_info(s, "v", NULL, "\xff", "u")); P(sd_varlink_server_set_info(s, NULL, NULL, NULL, NULL)); P(sd_varlink_server_listen_fd(s, -1)); P(sd_varlink_server_listen_fd(s, 999)); P(sd_varlink_server_add_connection(s, -1, NULL)); P(sd_varlink_server_add_connection(s, 999, NULL)); P(sd_varlink_server_add_connection_pair(s, 0, -1, NULL, NULL)); P(sd_varlink_server_shutdown(s)); P(sd_varlink_server_shutdown(s)); P(sd_varlink_server_ref(s) == s); P(sd_varlink_server_unref(s) == NULL); P(sd_varlink_server_unref(s) == NULL);

        /* Each call to a new server, with each flag, with one descriptor and with two */
        static const char *const what[] = { "reply", "reply null", "reply twice", "reply array", "reply bad", "reply and fail", "nothing", "fail", "fail strangely", "positive", "error", "error b", "error null", "error errno", "error -errno", "error 0", "error 9999", "invalid string", "invalid object", "invalid other", "invalid name", "invalid null", "notify", "notify and error", "sentinel empty", "sentinel error", "sentinel bad error", "sentinel known error", "sentinel replies", "sentinel reply", "sentinel then error", "sentinel then fail", "sentinel stash", "stash", "close", "close and fail", "reply and close", "unref server", "shutdown",
                "fds", "send fds", "send fds with sentinel", "fds and error", "fds and reset", "too many fds", "dispatch", "upgrade", "upgrade out", "upgrade later", "userdata" };
        static const char *const flags[] = { "", ",\"more\":true", ",\"oneway\":true", ",\"upgrade\":true", ",\"more\":false,\"upgrade\":false,\"oneway\":true" };
        for (size_t i = 0; i < N(what); i++)
                for (size_t k = 0; k < N(flags); k++)
                        for (int variant = 0; variant < 3; variant++) {
                                char m[256]; int p[2], q[2], r;
                                snprintf(m, sizeof(m), "{\"method\":\"a.b.Do\",\"parameters\":{\"do\":\"%s\"}%s}", what[i], flags[k]);
                                printf("== %s, variant %d\n", m, variant);
                                s = server(variant == 1 ? SD_VARLINK_SERVER_INHERIT_USERDATA | SD_VARLINK_SERVER_UPGRADABLE | SD_VARLINK_SERVER_ALLOW_FD_PASSING_INPUT | SD_VARLINK_SERVER_ALLOW_FD_PASSING_OUTPUT : 0); sd_varlink_server_bind_disconnect(s, on_disconnect); if (!strcmp(what[i], "unref server")) sd_varlink_server_ref(s);
                                sockets(p); if (variant == 2) { if (dup3(p[0], q[0] = fcntl(p[0], F_DUPFD_CLOEXEC, 3), O_CLOEXEC) < 0) abort(); r = sd_varlink_server_add_connection_pair(s, p[0], q[0], NULL, &v); } else r = sd_varlink_server_add_connection(s, p[0], &v);
                                printf("add %d, %u connections, userdata %ld\n", r, sd_varlink_server_current_connections(s), (long) sd_varlink_get_userdata(v)); if (k == 3) sd_varlink_bind_upgrade(v, on_upgrade);
                                sd_varlink_ref(v); if (variant == 1) { int f[2] = { file("F1"), file("F2") }; put_fds(p[1], m, strlen(m) + 1, f, 2); close(f[0]); close(f[1]); } else PUT(p[1], m);
                                run(v); receive(p[1]); if (later_fd >= 0) { close(later_fd); later_fd = -1; }
                                if (stashed) { P(sd_varlink_dispatch_again(v)); V *c = NULL; P(sd_varlink_get_current_parameters(v, &c)); show("current", c); sd_json_variant_unref(c); L *w = stashed; stashed = NULL; run(v); if (stashed) sd_varlink_unref(stashed); stashed = NULL; P(sd_varlink_notify(w, NULL)); P(sd_varlink_set_sentinel(w, NULL)); P(sd_varlink_replybo(w, SD_JSON_BUILD_PAIR_STRING("late", "x"))); P(sd_varlink_reply(w, NULL)); sd_varlink_unref(w); run(v); receive(p[1]); }
                                /* Another one on the same connection */
                                if (sd_varlink_is_connected(v) > 0) { PUT(p[1], "{\"method\":\"a.b.Do\",\"parameters\":{\"do\":\"reply\"}}"); run(v); receive(p[1]); }
                                printf("%u connections\n", sd_varlink_server_current_connections(s)); close(p[1]); run(v); P(sd_varlink_close(v)); sd_varlink_unref(v); P(sd_varlink_server_unref(s) == NULL);
                        }
        /* Calls that are no good, and those that are checked against the interface */
        static const char *const calls[] = { "{}", "[]", "x", "", "{\"method\":5}", "{\"method\":\"a.b.Do\",\"method\":\"a.b.Do\"}", "{\"method\":\"a.b.Do\",\"parameters\":5}", "{\"method\":\"a.b.Do\",\"parameters\":{},\"parameters\":{}}", "{\"method\":\"a.b.Do\",\"more\":1}", "{\"method\":\"a.b.Do\",\"more\":true,\"oneway\":true}", "{\"method\":\"a.b.Do\",\"more\":true,\"oneway\":false}", "{\"method\":\"a.b.Do\",\"other\":1}", "{\"method\":\"a.b.Do\"}", "{\"method\":\"a.b.Do\",\"parameters\":null}", "{\"parameters\":{\"do\":\"reply\"},\"method\":\"a.b.Do\"}",
                "{\"method\":\"\"}", "{\"method\":\"a.b.Unknown\"}", "{\"method\":\"a.b.Unknown\",\"oneway\":true}", "{\"method\":\"a.b.Unknown\",\"more\":true}", "{\"method\":\"org.varlink.service.GetInfo\"}", "{\"method\":\"org.varlink.service.GetInfo\",\"parameters\":{\"x\":1}}", "{\"method\":\"org.varlink.service.GetInfo\",\"oneway\":true}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\"}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\",\"parameters\":{\"interface\":\"a.typed\"}}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\",\"parameters\":{\"interface\":\"org.varlink.service\"}}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\",\"parameters\":{\"interface\":\"io.systemd\"}}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\",\"parameters\":{\"interface\":\"no.such\"}}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\",\"parameters\":{\"interface\":5}}", "{\"method\":\"org.varlink.service.GetInterfaceDescription\",\"parameters\":{\"interface\":\"a\",\"y\":1}}", "{\"method\":\"org.varlink.service.InterfaceNotFound\"}", "{\"method\":\"org.varlink.service.Other\"}",
                #define T(x) "{\"method\":\"a.typed.Typed\",\"parameters\":{" x "}}"
                T(""), T("\"do\":\"reply\""), T("\"do\":5"), T("\"do\":null"), T("\"do\":\"reply\",\"x\":1"), T("\"do\":\"reply\",\"\":1"), T("\"do\":\"reply\",\"out\":1"), T("\"do\":\"reply\",\"b\":true,\"i\":-5,\"f\":1.5,\"o\":{},\"a\":[null]"), T("\"do\":\"reply\",\"b\":1"), T("\"do\":\"reply\",\"i\":1.5"), T("\"do\":\"reply\",\"i\":\"12\""), T("\"do\":\"reply\",\"i\":[1]"), T("\"do\":\"reply\",\"f\":1"), T("\"do\":\"reply\",\"f\":\"1\""), T("\"do\":\"reply\",\"o\":[]"), T("\"do\":\"reply\",\"b\":null,\"i\":null"), T("\"do\":\"reply\",\"part\":{\"kind\":\"small\"}"), T("\"do\":\"reply\",\"part\":{\"kind\":\"medium\"}"), T("\"do\":\"reply\",\"part\":{\"kind\":5}"), T("\"do\":\"reply\",\"part\":{}"), T("\"do\":\"reply\",\"part\":{\"kind\":\"small\",\"z\":1}"), T("\"do\":\"reply\",\"part\":\"small\""),
                T("\"do\":\"reply\",\"parts\":[{\"kind\":\"small\"},{\"kind\":\"large\",\"size\":3}]"), T("\"do\":\"reply\",\"parts\":[{\"kind\":\"small\"},null]"), T("\"do\":\"reply\",\"parts\":[]"), T("\"do\":\"reply\",\"parts\":{}"), T("\"do\":\"reply\",\"map\":{\"x\":\"small\",\"y\":\"large\"}"), T("\"do\":\"reply\",\"map\":{\"x\":\"small\",\"y\":null}"), T("\"do\":\"reply\",\"map\":{\"x\":\"other\"}"), T("\"do\":\"reply\",\"map\":[]"), T("\"do\":\"reply\",\"do\":\"reply\""), "{\"method\":\"a.typed.Typed\",\"oneway\":true}", "{\"method\":\"a.typed.Typed\",\"more\":true}", "{\"method\":\"a.typed.Typed\",\"upgrade\":true}",
                "{\"method\":\"a.typed.More\",\"parameters\":{\"do\":\"notify\"}}", "{\"method\":\"a.typed.More\",\"parameters\":{\"do\":\"notify\"},\"more\":true}", "{\"method\":\"a.typed.More\",\"parameters\":{\"do\":\"notify\"},\"oneway\":true}", "{\"method\":\"a.typed.More\",\"parameters\":{\"do\":\"notify\"},\"upgrade\":true}", "{\"method\":\"a.typed.Up\",\"parameters\":{\"do\":\"upgrade later\"}}", "{\"method\":\"a.typed.Up\",\"parameters\":{\"do\":\"upgrade later\"},\"upgrade\":true}", "{\"method\":\"a.typed.Up\",\"parameters\":{\"do\":\"upgrade later\"},\"more\":true}" };
        for (size_t i = 0; i < N(calls); i++) {
                int p[2]; printf("== call %s\n", calls[i]); s = server(0); sd_varlink_server_set_info(s, "The vendor", "A product", NULL, "https://example.org/"); sockets(p); sd_varlink_server_add_connection(s, p[0], &v); sd_varlink_ref(v); if (strstr(calls[i], "typed.Up")) sd_varlink_bind_upgrade(v, on_upgrade); PUT(p[1], calls[i]); run(v); receive(p[1]);
                sd_varlink_close_unref(v); close(p[1]); sd_varlink_server_unref(s);
        }
        /* Data right after an upgrade must not be lost */
        for (int up = 0; up < 2; up++) for (int variant = 0; variant < 2; variant++) {
                static const char m[] = "{\"method\":\"a.b.Do\",\"parameters\":{\"do\":\"upgrade later\"},\"upgrade\":true}\0early";
                int p[2]; printf("== early data, upgradable %d, in pieces %d\n", up, variant); s = server(up ? SD_VARLINK_SERVER_UPGRADABLE : 0); sockets(p); sd_varlink_server_add_connection(s, p[0], &v); sd_varlink_ref(v); sd_varlink_bind_upgrade(v, on_upgrade); if (variant) { put(p[1], m, 20); run(v); put(p[1], m + 20, sizeof(m) - 21); } else put(p[1], m, sizeof(m) - 1); run(v); receive(p[1]); sd_varlink_close_unref(v); close(p[1]); sd_varlink_server_unref(s);
        }
        { int p[2]; s = server(0); sockets(p); sd_varlink_server_add_connection(s, p[0], &v); sd_varlink_ref(v); PUT(p[1], "{\"method\":\"a.b.Do\",\"parameters\":{\"do\":\"upgrade later\"},\"upgrade\":true}"); puts("== no upgrade callback"); run(v); receive(p[1]); sd_varlink_close_unref(v); close(p[1]); sd_varlink_server_unref(s); }
        /* Who may connect, and how many */
        for (int f = 0; f < 8; f++) {
                S *t = NULL; int p[8][2], q[2]; L *l[8] = {}; printf("== flags %d\n", f); if (sd_varlink_server_new(&t, f) < 0) abort(); P(sd_varlink_server_set_connections_max(t, 4)); P(sd_varlink_server_set_connections_per_uid_max(t, 2)); sd_varlink_server_bind_disconnect(t, on_disconnect);
                for (int i = 0; i < 6; i++) { struct ucred uc = { .pid = 5, .uid = i % 2 ? 0 : 12345, .gid = 1 }, invalid_ = { .uid = -1, .gid = -1 }; sockets(p[i]); int r = sd_varlink_server_add_connection_pair(t, p[i][0], p[i][0], i == 5 ? &invalid_ : i ? &uc : NULL, &l[i]); uid_t u = 1; printf("connection %d: %d, %u connections", i, r, sd_varlink_server_current_connections(t)); if (r < 0) { close(p[i][0]); l[i] = NULL; } else printf(", uid %d %d", sd_varlink_get_peer_uid(l[i], &u), u == getuid() ? -1 : (int) u); puts(""); }
                if (pipe2(q, O_CLOEXEC) == 0) { int r = sd_varlink_server_add_connection_pair(t, q[0], q[1], NULL, &l[6]); printf("pipes: %d\n", r); if (r < 0) { close(q[0]); close(q[1]); } }
                for (int i = 0; i < 7; i++) { if (l[i]) P(sd_varlink_close(l[i])); if (i < 6) close(p[i][1]); } sockets(p[0]); int r = sd_varlink_server_add_connection(t, p[0][0], &l[0]); printf("and again %d\n", r); if (r < 0) close(p[0][0]); else sd_varlink_close(l[0]); close(p[0][1]); P(sd_varlink_server_current_connections(t)); sd_varlink_server_unref(t);
        }
}

/* === With an event loop, addresses, other processes === */

static int call_ap(L *v, const char *method, V **ret, const char **error, sd_varlink_reply_flags_t *flags, ...) { va_list ap; va_start(ap, flags); int r = sd_varlink_callb_ap(v, method, ret, error, flags, ap); va_end(ap); return r; }
static int on_exit_reply(L *v, V *p, const char *error, sd_varlink_reply_flags_t flags, void *userdata) { on_reply(v, p, error, flags, userdata); if (!(flags & SD_VARLINK_REPLY_CONTINUES)) sd_event_exit(sd_varlink_get_event(v), 33); return 0; }
static int on_child(sd_event_source *s, const siginfo_t *si, void *userdata) { printf("  child ends with %d\n", si->si_status); return sd_event_exit(sd_event_source_get_event(s), 55); }
static int on_stop(sd_event_source *s, uint64_t usec, void *userdata) { puts("  time is up"); return sd_event_exit(sd_event_source_get_event(s), 44); }

static void mode_of(const char *path) { struct stat st; char x[32] = {}; if (stat(path, &st) < 0) printf("  %s\n", strerrorname_np(errno)); else printf("  mode %o, user.varlink %zd %s\n", st.st_mode & 0170777, getxattr(path, "user.varlink", x, 31), x); }

static void events(void) {
        sd_event *e = NULL; S *s; L *v = NULL; char path[128], url[160]; struct sockaddr_un un = { .sun_family = AF_UNIX };
        sd_event_new(&e); snprintf(path, sizeof(path), "%s/socket", directory); snprintf(url, sizeof(url), "unix:%s", path);
        s = server(SD_VARLINK_SERVER_INHERIT_USERDATA); sd_varlink_server_bind_connect(s, on_connect); sd_varlink_server_bind_disconnect(s, on_disconnect);
        P(sd_varlink_server_listen_address(s, path, 0600)); mode_of(path); P(sd_varlink_server_attach_event(s, e, 5)); P(sd_varlink_server_attach_event(s, e, 5)); P(sd_varlink_server_get_event(s) == e); P(sd_varlink_server_detach_event(s)); P(sd_varlink_server_get_event(s) == NULL); P(sd_varlink_server_attach_event(s, e, 5)); P(sd_varlink_server_loop_auto(s));
        P(sd_varlink_connect_url(&v, url)); FD(sd_varlink_get_fd(v)); { char x[32] = {}; int n = fgetxattr(sd_varlink_get_fd(v), "user.varlink", x, 31); printf("  xattr %d %s\n", n, n < 0 ? strerrorname_np(errno) : x); } P(sd_varlink_attach_event(v, e, 0)); P(sd_varlink_attach_event(v, e, 0)); P(sd_varlink_get_event(v) == e); sd_varlink_detach_event(v); P(sd_varlink_get_event(v) == NULL); P(sd_varlink_attach_event(v, e, 0)); sd_varlink_bind_reply(v, on_exit_reply);
        P(sd_varlink_observebo(v, "a.b.Do", SD_JSON_BUILD_PAIR_STRING("do", "notify"))); P(sd_event_loop(e)); P(sd_varlink_is_connected(v)); sd_varlink_unref(v); P(sd_varlink_server_current_connections(s)); sd_varlink_server_unref(s); sd_event_unref(e); mode_of(path);

        /* A reply that comes later, and a loop that ends with the last connection */
        e = NULL; sd_event_new(&e); s = server(0); P(sd_varlink_server_attach_event(s, e, 0)); P(sd_varlink_server_listen_address(s, path, -1)); mode_of(path); P(sd_varlink_connect_address(&v, path)); P(sd_varlink_attach_event(v, e, 0)); sd_varlink_bind_reply(v, on_reply); P(sd_varlink_invokebo(v, "a.b.Do", SD_JSON_BUILD_PAIR_STRING("do", "stash"))); for (int i = 0; i < 50 && !stashed; i++) sd_event_run(e, 100000); L *w = stashed; stashed = NULL;
        P(sd_varlink_dispatch_again(w)); for (int i = 0; i < 50 && !stashed; i++) sd_event_run(e, 100000); P(sd_varlink_unref(stashed) == NULL); stashed = NULL; P(sd_varlink_reply(w, NULL)); sd_varlink_unref(w); for (int i = 0; i < 50 && !sd_varlink_is_idle(v); i++) sd_event_run(e, 100000); P(sd_varlink_server_set_exit_on_idle(s, 1)); P(sd_event_get_state(e)); P(sd_varlink_close(v)); P(sd_event_loop(e)); sd_varlink_unref(v); sd_varlink_server_unref(s); sd_event_unref(e);

        /* Timeouts, and connections that are still open at the end */
        e = NULL; sd_event_new(&e); s = server(0); int p[2]; sockets(p); P(sd_varlink_connect_fd(&v, p[0])); P(sd_varlink_set_relative_timeout(v, 30000)); P(sd_varlink_attach_event(v, e, 0)); sd_varlink_bind_reply(v, on_exit_reply); P(sd_varlink_invoke(v, "a.b.C", NULL)); P(sd_event_loop(e)); receive(p[1]); sd_varlink_unref(v); close(p[1]);
        sd_event_unref(e); e = NULL; sd_event_new(&e); sd_event_add_time_relative(e, NULL, CLOCK_MONOTONIC, 30000, 0, on_stop, NULL); sockets(p); P(sd_varlink_connect_fd(&v, p[0])); P(sd_varlink_attach_event(v, e, 0)); sd_varlink_bind_reply(v, on_reply); P(sd_varlink_invoke(v, "a.b.C", NULL)); P(sd_varlink_observe(v, "a.b.C", NULL)); P(sd_event_loop(e)); P(sd_varlink_is_connected(v)); receive(p[1]); sd_varlink_unref(v); close(p[1]); sd_varlink_server_unref(s); sd_event_unref(e);

        /* Connect callbacks that refuse, and callbacks that end everything */
        for (connect_mode = QUIET; connect_mode <= RETURN_ERROR; connect_mode++) {
                if (connect_mode == UNREF || connect_mode == CLOSE_UNREF) continue;
                printf("== connect mode %d\n", connect_mode); e = NULL; sd_event_new(&e); s = server(connect_mode == QUIET ? SD_VARLINK_SERVER_INPUT_SENSITIVE | SD_VARLINK_SERVER_FD_PASSING_INPUT_STRICT | SD_VARLINK_SERVER_ACCOUNT_UID : 0); sd_varlink_server_bind_connect(s, on_connect); sd_varlink_server_bind_disconnect(s, on_disconnect); sd_varlink_server_set_description(s, "described"); snprintf(path, sizeof(path), "@oxidized-varlink-%d", getpid()); P(sd_varlink_server_listen_address(s, path, 0)); P(sd_varlink_server_attach_event(s, e, 0)); P(sd_varlink_connect_address(&v, path)); P(sd_varlink_attach_event(v, e, 0)); sd_varlink_bind_reply(v, on_exit_reply); P(sd_varlink_invokebo(v, "a.b.Do", SD_JSON_BUILD_PAIR_STRING("do", "unref server"))); if (connect_mode == QUIET) sd_varlink_server_ref(s); P(sd_event_loop(e)); sd_varlink_unref(v); sd_varlink_server_unref(s); sd_event_unref(e);
        }
        connect_mode = QUIET;

        /* The default loop, a thread as the client, all kinds of calls */
        e = NULL; P(sd_event_default(&e)); s = server(SD_VARLINK_SERVER_ALLOW_FD_PASSING_OUTPUT | SD_VARLINK_SERVER_UPGRADABLE); snprintf(path, sizeof(path), "%s/two", directory); P(sd_varlink_server_attach_event(s, NULL, 0)); P(sd_varlink_server_get_event(s) == e); P(sd_varlink_server_listen_address(s, path, 0666));
        fflush(stdout); pid_t child = fork();
        if (child == 0) {
                L *c = NULL; V *r = (V *) 99, *q = NULL; const char *id = "(untouched)"; sd_varlink_reply_flags_t f = 99; int in = -1, out = -1; char b[128] = {}; 
                snprintf(b, sizeof(b), "%s/result", directory); if (!freopen(b, "w", stdout)) abort(); memset(b, 0, sizeof(b));
                P(sd_varlink_connect_address(&c, path)); sd_json_parse("{\"do\":\"reply\"}", 0, &q, NULL, NULL);
                #define R printf("  error %s flags %lld ", id ?: "(null)", (long long) f), show("parameters", r == (V *) 99 ? NULL : r), id = "(untouched)", f = 99, r = (V *) 99, status(c)
                #define DOES(x) SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_STRING("do", x))
                P(sd_varlink_call(c, "a.b.Do", q, &r, &id)); R; P(sd_varlink_call_full(c, "a.b.Do", q, &r, &id, &f)); R; P(sd_varlink_call(c, "a.b.Do", q, NULL, NULL)); P(sd_varlink_call(c, NULL, q, NULL, NULL)); P(sd_varlink_call(c, "\xff", q, NULL, NULL)); P(sd_varlink_callb(c, "a.b.Do", &r, &id, DOES("error"))); R; P(sd_varlink_callb(c, "a.b.Do", &r, NULL, DOES("error"))); P(sd_varlink_callb(c, "a.b.Do", &r, NULL, DOES("fail"))); R; P(sd_varlink_callb(c, "a.b.Do", NULL, NULL, DOES("error 9999"))); P(sd_varlink_callb_full(c, "a.b.Do", &r, &id, &f, DOES("error errno"))); R; P(sd_varlink_callb(c, "a.b.Do", &r, &id, SD_JSON_BUILD_LITERAL("["))); P(sd_varlink_callb(c, NULL, &r, &id, SD_JSON_BUILD_NULL));
                P(call_ap(c, "a.b.Do", &r, &id, &f, DOES("reply null"))); R; P(call_ap(c, NULL, &r, &id, &f, SD_JSON_BUILD_NULL)); P(call_ap(NULL, "a.b.Do", &r, &id, &f, SD_JSON_BUILD_NULL)); P(call_ap(c, "a.b.Do", &r, &id, &f, SD_JSON_BUILD_LITERAL("[")));
                P(sd_varlink_collectb(c, "a.b.Do", &r, &id, DOES("notify"))); R; P(sd_varlink_collectb(c, "a.b.Do", &r, &id, DOES("notify and error"))); R; P(sd_varlink_collectb(c, "a.b.Do", &r, NULL, DOES("notify and error"))); P(sd_varlink_collectb(c, "a.b.Do", &r, &id, DOES("sentinel replies"))); R; P(sd_varlink_collectb(c, "a.b.Do", &r, &id, DOES("sentinel error"))); R; P(sd_varlink_collect(c, "a.b.Do", q, NULL, NULL)); P(sd_varlink_collect_full(c, "a.b.Do", q, &r, &id, &f)); R; P(sd_varlink_callb(c, "org.varlink.service.GetInfo", &r, &id, SD_JSON_BUILD_NULL)); R;
                P(sd_varlink_set_allow_fd_passing_input(c, 1)); P(sd_varlink_callb(c, "a.b.Do", &r, &id, DOES("send fds"))); R; P(sd_varlink_get_n_fds(c)); int fd = sd_varlink_take_fd(c, 1); if (pread(fd, b, 9, 0) > 0) puts(b); close(fd); P(sd_varlink_set_allow_fd_passing_input(c, 0));
                P(sd_varlink_call_and_upgradeb(c, "a.b.Do", &r, &id, &in, &out, DOES("error"))); R; P(sd_varlink_call_and_upgradeb(c, "a.b.Do", &r, NULL, &in, &out, DOES("error"))); P(sd_varlink_call_and_upgradeb(c, "a.b.Do", &r, &id, &in, &out, DOES("upgrade"))); R; P(in != out); P(fcntl(in, F_GETFL) & O_NONBLOCK); memset(b, 0, 32); P(read(in, b, 31)); puts(b); close(in); close(out); P(sd_varlink_call(c, "x", NULL, NULL, NULL)); sd_varlink_unref(c);
                P(sd_varlink_connect_address(&c, path)); P(sd_varlink_callb(c, "a.b.Do", &r, &id, DOES("close"))); status(c); P(sd_varlink_callb(c, "a.b.Do", &r, &id, DOES("reply"))); sd_varlink_flush_close_unref(c); P(sd_varlink_connect_address(&c, path)); P(sd_varlink_set_relative_timeout(c, 50000)); P(sd_varlink_callb(c, "a.b.Do", &r, &id, DOES("stash"))); status(c); P(sd_varlink_collectb(c, "a.b.Do", &r, &id, DOES("stash"))); sd_varlink_unref(c);
                P(sd_varlink_connect_address(&c, path)); P(sd_varlink_set_relative_timeout(c, 50000)); P(sd_varlink_collectb(c, "a.b.Do", &r, &id, DOES("stash"))); sd_varlink_unref(c); sd_json_variant_unref(q); fflush(stdout); _exit(0);
        }
        P(sd_event_add_child(e, NULL, child, WEXITED, on_child, NULL)); P(sd_event_loop(e)); if (stashed) { P(sd_varlink_is_connected(stashed)); stashed = sd_varlink_unref(stashed); } sd_varlink_server_unref(s); sd_event_unref(e); snprintf(path, sizeof(path), "%s/result", directory); FILE *f = fopen(path, "re"); for (int c; (c = getc(f)) != EOF;) putchar(c); fclose(f);
        (void) un;
}

static void addresses(void) {
        S *s = server(0); L *v = NULL; char path[600], sub[200];
        static const char *const bad[] = { "", "x", "/", "@", "relative/path", "@a", "/nonexistent/x" };
        for (size_t i = 0; i < N(bad); i++) { printf("address '%s': connect %d", bad[i], sd_varlink_connect_address(&v, bad[i])); if (i != 5) printf(" listen %d", sd_varlink_server_listen_address(s, bad[i], 0600)); puts(""); }
        for (int n = 105; n < 110; n++) { memset(path, 'l', sizeof(path)); memcpy(path, directory, strlen(directory)); path[strlen(directory)] = '/'; path[n] = 0; int r = sd_varlink_server_listen_address(s, path, 0600); printf("%d bytes: listen %d connect %d", n, r, sd_varlink_connect_address(&v, path)); if (v) sd_varlink_unref(v); v = NULL; path[0] = '@'; printf(" abstract %d\n", sd_varlink_connect_address(&v, path)); }
        /* A socket whose address is too long to connect to directly */
        snprintf(sub, sizeof(sub), "%s/%080d", directory, 0); mkdir(sub, 0700); int d = open(sub, O_PATH | O_DIRECTORY | O_CLOEXEC); snprintf(path, sizeof(path), "/proc/self/fd/%d/sock", d); P(sd_varlink_server_listen_address(s, path, 0600)); snprintf(path, sizeof(path), "%s/sock", sub); P(strlen(path) > 108); P(sd_varlink_connect_address(&v, path)); if (v) { status(v); sd_varlink_unref(v); v = NULL; } close(d);
        static const mode_t modes[] = { 0, 0600, 0666, 0777, 01000, -1, SD_VARLINK_SERVER_MODE_MKDIR_0755 | 0644, 1u << 29 };
        for (size_t i = 0; i < N(modes); i++) { snprintf(path, sizeof(path), "%s/m%zu/n/s", directory, i); char *x = strrchr(path, 'm'); if (modes[i] != (SD_VARLINK_SERVER_MODE_MKDIR_0755 | 0644)) { *x = 'S'; snprintf(path, sizeof(path), "%s/S%zu", directory, i); } printf("mode %o = %d\n", modes[i], sd_varlink_server_listen_address(s, path, modes[i])); mode_of(path); printf("again %d\n", sd_varlink_server_listen_address(s, path, modes[i])); }
        S *r = server(SD_VARLINK_SERVER_ROOT_ONLY); snprintf(path, sizeof(path), "%s/root", directory); P(sd_varlink_server_listen_address(r, path, -1)); mode_of(path); sd_varlink_server_unref(r); P(sd_varlink_connect_address(&v, path));

        char *urls[] = { "", "x", ":", "x:", "X:y", "1:y", "a_b:y", "a/b:y", "no-such:thing", "unix:", "unix:relative", "unix:/", "unix:/nonexistent", "unix:/a;mode=0600", "unix:/a?b", "unix:/a#b", "unix:@", "unix:@oxidized-nothing", "unix:/a/../b", "unix:/a/./b//c", "exec:", "exec:relative", "exec:/a/../b", "exec:/a?b", "exec:@x", "ssh:host", "ssh:host:relative", "ssh:host:/a/../b", "ssh:h:/a?b", "ssh-unix:h", "ssh-exec:h", "ssh-exec:h:", "ssh-exec:h:'", "ssh-exec:h:a;b" };
        for (size_t i = 0; i < N(urls); i++) { v = (void *) 1; int q = sd_varlink_connect_url(&v, urls[i]); printf("url %s = %d%s\n", urls[i], q, v == (void *) 1 ? "" : "!"); if (q >= 0) sd_varlink_unref(v); }
        /* A program for the scheme, and one in place of ssh */
        char script[128]; snprintf(script, sizeof(script), "%s/bridge", directory); FILE *f = fopen(script, "we"); fprintf(f, "#!/bin/sh\nexec 9>%s/log; echo \"$0 $@\" \"$LISTEN_FDS $LISTEN_FDNAMES\" >&9; [ \"$LISTEN_PID\" = $$ ] && [ -n \"$LISTEN_PIDFDID\" ] && echo for me >&9\nif [ -n \"$LISTEN_FDS\" ]; then printf '{\"parameters\":{\"from\":\"bridge\"}}\\0' >&3; read -r x <&3; else printf '{\"parameters\":{\"from\":\"ssh\"}}\\0'; read -r x; fi\n", directory); fchmod(fileno(f), 0755); fclose(f);
        setenv("SYSTEMD_VARLINK_BRIDGES_DIR", directory, 1); setenv("SYSTEMD_SSH", script, 1); char exec[160]; snprintf(exec, sizeof(exec), "exec:%s", script);
        char *working[] = { "bridge:a b?c", exec, "ssh:host:/some//path/", "ssh-unix:me@host:/x", "ssh-exec:host:a 'b c' d\\x41" };
        for (size_t i = 0; i < N(working); i++) { char b[1024] = {}, log[128]; V *p = NULL; const char *id = NULL; v = NULL; printf("%d", sd_varlink_connect_url(&v, working[i])); if (!v) { puts("?"); continue; } printf(" call %d ", sd_varlink_call(v, "a.b.C", NULL, &p, &id)); show("", p); P(sd_varlink_get_fd(v) >= 0); uid_t u; P(sd_varlink_get_peer_uid(v, &u)); sd_varlink_unref(v); snprintf(log, sizeof(log), "%s/log", directory); f = fopen(log, "re"); if (fread(b, 1, sizeof(b) - 1, f)) for (char *x = b, *y; *x; x = y) { size_t n = strlen(directory); y = strstr(x, directory); if (!y) y = x + strlen(x); fwrite(x, 1, y - x, stdout); if (*y) { printf("DIR"); y += n; } } fclose(f); }
        P(sd_varlink_connect_exec(&v, script, (char *[]) { "zero", "one", "two", NULL })); { V *p = NULL; P(sd_varlink_call(v, "a.b.C", NULL, &p, NULL)); show("", p); } sd_varlink_unref(v); P(sd_varlink_connect_exec(&v, "/nonexistent", NULL)); { V *p = NULL; P(sd_varlink_call(v, "a.b.C", NULL, &p, NULL)); } sd_varlink_unref(v); chmod(script, 0644); P(sd_varlink_connect_url(&v, "bridge:x")); setenv("SYSTEMD_SSH", "..", 1); P(sd_varlink_connect_url(&v, "ssh:h:/x")); sd_varlink_unref(v); setenv("SYSTEMD_SSH", "/a/", 1);
        sd_varlink_server_unref(s); unsetenv("SYSTEMD_SSH"); unsetenv("SYSTEMD_VARLINK_BRIDGES_DIR");
}

/* This program again, as the service that somebody else starts. */
static int service(const char *how) {
        S *s = server(!strcmp(how, "signals") ? SD_VARLINK_SERVER_HANDLE_SIGTERM | SD_VARLINK_SERVER_HANDLE_SIGINT : SD_VARLINK_SERVER_ACCOUNT_UID); int r;
        stdout = stderr; /* The library may use 1. */
        for (int f = 0; f < 4; f++) fprintf(stderr, "invocation %d = %d\n", f, sd_varlink_invocation(f));
        if (!strcmp(how, "none")) { fprintf(stderr, "auto %d\n", sd_varlink_server_listen_auto(s)); fprintf(stderr, "name %d\n", sd_varlink_server_listen_name(s, "x")); fprintf(stderr, "name %d\n", sd_varlink_server_listen_name(s, NULL)); sd_varlink_server_unref(s); return 0; }
        r = sd_varlink_server_loop_auto(s); fprintf(stderr, "loop %d\n", r); sd_varlink_server_unref(s); return 0;
}

static void start(const char *self, const char *how, const char *listen, int fd, const char *names, const char *listen_fds) {
        fflush(stdout); char log[128]; snprintf(log, sizeof(log), "%s/stderr", directory);
        pid_t p = fork();
        if (p == 0) {
                int e = open(log, O_CREAT | O_TRUNC | O_WRONLY, 0600); dup2(e, 2);
                if (listen_fds) { char b[32]; int high = fcntl(fd, F_DUPFD, 50); dup2(high, 3); if (listen_fds[0] > '1') dup2(high, 4); else close(4); snprintf(b, 32, "%d", getpid()); setenv("LISTEN_PID", b, 1); setenv("LISTEN_FDS", listen_fds, 1); setenv("LISTEN_FDNAMES", names, 1); }
                if (listen) setenv("SYSTEMD_VARLINK_LISTEN", listen, 1);
                if (listen && !strcmp(listen, "-")) { dup2(fd, 0); dup2(fd, 1); }
                execl(self, self, "--service", how, NULL); _exit(1);
        }
        if (fd >= 0) close(fd);
        L *v = NULL; int st;
        if (listen && *listen == '/') { for (int i = 0; i < 100 && access(listen, F_OK) < 0; i++) usleep(20000); usleep(50000); P(sd_varlink_connect_address(&v, listen)); if (v) { V *r = NULL; const char *id; P(sd_varlink_callb(v, "a.b.Do", &r, &id, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_STRING("do", "reply")))); show("reply", r); } if (!strcmp(how, "signals")) kill(p, SIGTERM); else v = sd_varlink_unref(v); }
        waitpid(p, &st, 0); sd_varlink_unref(v); printf("%s %s: status %d\n", how, names ?: "", st); FILE *f = fopen(log, "re"); for (int c; (c = getc(f)) != EOF;) putchar(c); fclose(f);
}

static void services(const char *self) {
        int p[2]; char path[128]; V *r = NULL; const char *id = NULL; L *v;
        start(self, "none", NULL, -1, NULL, NULL);
        sockets(p); start(self, "none", NULL, p[0], "varlink", "1"); close(p[1]); sockets(p); start(self, "none", NULL, p[0], "other", "1"); close(p[1]); sockets(p); start(self, "none", NULL, p[0], "varlink:varlink", "2"); close(p[1]); start(self, "none", NULL, open("/dev/null", O_RDWR), "varlink", "1");
        snprintf(path, sizeof(path), "%s/service", directory); start(self, "loop", path, -1, NULL, NULL); unlink(path); start(self, "signals", path, -1, NULL, NULL); start(self, "loop", "nonsense", -1, NULL, NULL);
        /* On a connection, as a service that was activated and on standard input and output */
        for (int i = 0; i < 2; i++) { sockets(p); fflush(stdout); pid_t c = fork(); if (c == 0) { close(p[1]); start(self, i ? "signals" : "loop", i ? "-" : NULL, p[0], i ? NULL : "varlink", i ? NULL : "1"); fflush(stdout); _exit(0); } close(p[0]); P(sd_varlink_connect_fd(&v, p[1])); P(sd_varlink_callb(v, "org.varlink.service.GetInterfaceDescription", &r, &id, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_STRING("interface", "a.typed")))); show("reply", r); fflush(stdout); sd_varlink_unref(v); waitpid(c, NULL, 0); }
}

int main(int argc, char *argv[]) {
        static const struct { const char *name; void (*f)(void); } all[] = { { "invalid", invalid }, { "clients", clients }, { "servers", servers }, { "events", events }, { "addresses", addresses } };
        if (argc > 2 && !strcmp(argv[1], "--service")) return service(argv[2]);
        signal(SIGPIPE, SIG_IGN); umask(022); snprintf(directory, sizeof(directory), "%s/oxv-XXXXXX", getenv("TMPDIR") ?: "/tmp"); if (!mkdtemp(directory)) return 1;
        setvbuf(stdout, NULL, _IOFBF, 1 << 16);
        for (size_t i = 0; i < N(all); i++) if (argc < 2 || !strcmp(argv[1], all[i].name)) { printf("== %s\n", all[i].name); fflush(stdout); all[i].f(); }
        if (argc < 2 || !strcmp(argv[1], "services")) services(argv[0]);
        fflush(stdout); char c[96]; snprintf(c, sizeof(c), "rm -r %s", directory); return system(c) != 0;
}
