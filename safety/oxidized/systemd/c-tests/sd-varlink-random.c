/* sd-varlink-random.c [SEED ROUNDS FILES...]: messages with mistakes, cut into random pieces, for a server and for a client that waits for replies. Prints
 * every step, every callback and every byte of the answers. The files are more input, each is also sent as it is. Run once with each library and compare. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
#include <systemd/sd-varlink.h>

#define N(a) (sizeof(a) / sizeof(*(a)))

static uint64_t state;
static uint32_t rnd(uint32_t n) { state ^= state << 13; state ^= state >> 7; state ^= state << 17; return (uint32_t) (state >> 20) % n; }

static struct { char *p; size_t n; } inputs[64];
static size_t n_inputs;
static char message[1 << 20];
static size_t length;

static void add(const char *s, size_t n) { if (length + n < sizeof(message)) { memcpy(message + length, s, n); length += n; } }
static void text(const char *s) { add(s, strlen(s)); }

static void value(int depth) {
        static const char *const simple[] = { "null", "true", "false", "0", "-1", "1.5", "1e400", "9223372036854775807", "18446744073709551616", "\"\"", "\"x\"", "\"\\u0000\"", "\"\\ud83d\\ude00\"", "\"\303\251\"", "\"\377\"", "[]", "{}", "nul", "\"", "[1,", "{\"a\"}" };
        uint32_t what = rnd(depth > 3 ? 1 : 4);
        if (what < 2) { text(simple[rnd(rnd(12) ? 16 : N(simple))]); return; }
        text(what == 2 ? "[" : "{");
        for (uint32_t i = 0, n = rnd(4); i < n; i++) { if (i) text(","); if (what == 3) { static const char *const keys[] = { "\"a\":", "\"b\":", "\"errno\":", "\"parameter\":", "\"\":" }; text(keys[rnd(N(keys))]); } value(depth + 1); }
        text(what == 2 ? "]" : "}");
}

static void object(bool reply) {
        static const char *const methods[] = { "a.b.Reply", "a.b.Reply", "a.b.Error", "a.b.Notify", "a.b.Sentinel", "a.b.Nothing", "a.b.Fail", "a.b.Upgrade", "a.b.Unknown", "org.varlink.service.GetInfo", "org.varlink.service.GetInterfaceDescription", "nonsense", "" }, *const errors[] = { "a.b.E", "io.systemd.System", "org.varlink.service.InvalidParameter", "org.varlink.service.MethodNotFound", "", "x y" };
        const char *comma = "";
        text(rnd(10) ? "{" : " \n{ ");
        for (int field = 0; field < 6; field++) {
                bool special = rnd(60) == 0;
                char b[128];
                switch (field) {
                case 0: if (reply || special) continue; snprintf(b, sizeof(b), "%s\"method\":\"%s\"", comma, methods[rnd(N(methods))]); text(b); break;
                case 1: if (rnd(3) == 0) continue; text(comma); text("\"parameters\":"); if (rnd(8)) { text("{\"p\":"); value(1); text("}"); } else value(0); break;
                case 2: if (!reply || rnd(4)) continue; snprintf(b, sizeof(b), "%s\"error\":\"%s\"", comma, errors[rnd(N(errors))]); text(b); break;
                case 3: if (rnd(3)) continue; snprintf(b, sizeof(b), "%s\"%s\":%s", comma, reply ? "continues" : "more", special ? "1" : rnd(4) ? "true" : "false"); text(b); break;
                case 4: if (reply || rnd(6)) continue; snprintf(b, sizeof(b), "%s\"%s\":%s", comma, rnd(2) ? "oneway" : "upgrade", special ? "null" : rnd(4) ? "true" : "false"); text(b); break;
                case 5: if (rnd(40)) continue; text(comma); text(rnd(2) ? "\"extra\":" : reply ? "\"continues\":" : "\"method\":"); value(1); break;
                }
                comma = ",";
        }
        text("}");
        if (rnd(100)) add("", 1); else if (rnd(2)) text(" ");
}

static void mutate(void) {
        for (uint32_t i = 0, n = rnd(3); i < n && length > 1; i++) {
                size_t at = rnd(length);
                switch (rnd(4)) {
                case 0: message[at] ^= 1 << rnd(8); break;
                case 1: message[at] = "{}[]\",:\\0 \0"[rnd(11)]; break;
                case 2: memmove(message + at, message + at + 1, length - at - 1); length--; break;
                case 3: if (length + 1 < sizeof(message)) { memmove(message + at + 1, message + at, length - at); length++; } break;
                }
        }
}

static void bytes(const char *p, size_t n) { for (size_t i = 0; i < n; i++) if ((unsigned char) p[i] < 32 || (unsigned char) p[i] >= 127) printf("\\%02x", (unsigned char) p[i]); else putchar(p[i]); }

static void show(const char *what, sd_json_variant *v) { char *s = NULL; int r = sd_json_variant_format(v, 0, &s); printf(" %s:", what); if (r < 0) printf("%d", r); else bytes(s, strlen(s)); free(s); }

static uint32_t calls;

static int on_method(sd_varlink *v, sd_json_variant *p, sd_varlink_method_flags_t flags, void *userdata) {
        const char *m = NULL;
        sd_varlink_get_current_method(v, &m);
        printf(" <%s %lld", m, (long long) flags); show("p", p);
        int r = 0;
        calls++;
        if (!strcmp(m, "a.b.Reply")) r = sd_varlink_reply(v, p);
        else if (!strcmp(m, "a.b.Error")) r = sd_varlink_error(v, "a.b.Broken", p);
        else if (!strcmp(m, "a.b.Notify")) { printf(" %d", sd_varlink_notify(v, p)); r = sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_UNSIGNED("n", calls)); }
        else if (!strcmp(m, "a.b.Sentinel")) { printf(" %d", sd_varlink_set_sentinel(v, calls % 2 ? "a.b.None" : NULL)); for (uint32_t i = 0; i < calls % 3; i++) printf(" %d", sd_varlink_replybo(v, SD_JSON_BUILD_PAIR_UNSIGNED("i", i))); }
        else if (!strcmp(m, "a.b.Fail")) r = -EUCLEAN;
        else if (!strcmp(m, "a.b.Upgrade")) { int in = -1, out = -1; r = sd_varlink_reply_and_upgrade(v, p, &in, &out); if (r > 0) { char b[100]; ssize_t n = recv(in, b, sizeof(b), MSG_DONTWAIT); printf(" raw %zd ", n); bytes(b, n > 0 ? n : 0); close(in); close(out); } }
        printf(" = %d>", r);
        return calls % 5 ? r : 0;
}

static int on_reply(sd_varlink *v, sd_json_variant *p, const char *error, sd_varlink_reply_flags_t flags, void *userdata) {
        printf(" <reply %lld %s errno %d", (long long) flags, error ?: "-", error ? sd_varlink_error_to_errno(error, p) : 0); show("p", p); printf(">");
        if (!(flags & SD_VARLINK_REPLY_CONTINUES) && calls++ % 3 == 0) printf(" again %d", sd_varlink_observe(v, "a.b.More", NULL));
        return 0;
}

static bool step(sd_varlink *v, int peer) {
        static char answer[1 << 18];
        int r = 0;
        for (int i = 0; i < 200; i++) { r = sd_varlink_process(v); printf(" %d", r); if (r <= 0) break; }
        ssize_t n = recv(peer, answer, sizeof(answer), MSG_DONTWAIT);
        if (n > 0) { printf(" ["); bytes(answer, n); printf("]"); }
        return r >= 0;
}

static void feed(sd_varlink *v, int peer, uint32_t largest) {
        bool alive = true;
        for (size_t at = 0; at < length && alive;) {
                size_t n = largest ? 1 + rnd(largest) : length;
                if (n > length - at) n = length - at;
                ssize_t k = send(peer, message + at, n, MSG_NOSIGNAL | MSG_DONTWAIT);
                if (k <= 0) { printf(" send %s", strerrorname_np(errno)); break; } /* Also when it is full, because the other side waits for something else. */
                at += k;
                alive = step(v, peer);
        }
        if (rnd(2)) { shutdown(peer, SHUT_WR); if (alive) step(v, peer); }
        printf(" idle %d connected %d events %d\n", sd_varlink_is_idle(v), sd_varlink_is_connected(v), sd_varlink_get_events(v));
}

static void both(uint32_t largest) {
        int p[2]; sd_varlink *v = NULL; sd_varlink_server *s = NULL;
        calls = rnd(30);
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, p) < 0 || sd_varlink_server_new(&s, 0) < 0) abort();
        sd_varlink_server_set_info(s, "Vendor", "Product", "Version", "URL");
        sd_varlink_server_bind_method_many(s, "a.b.Reply", on_method, "a.b.Error", on_method, "a.b.Notify", on_method, "a.b.Sentinel", on_method, "a.b.Nothing", on_method, "a.b.Fail", on_method, "a.b.Upgrade", on_method);
        if (sd_varlink_server_add_connection(s, p[0], &v) < 0) abort();
        sd_varlink_ref(v); printf("server:"); feed(v, p[1], largest); sd_varlink_close_unref(v); sd_varlink_server_unref(s); close(p[1]);

        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, p) < 0 || sd_varlink_connect_fd(&v, p[0]) < 0) abort();
        sd_varlink_bind_reply(v, on_reply);
        if (rnd(2)) for (uint32_t i = 0, n = 1 + rnd(5); i < n; i++) sd_varlink_invoke(v, "a.b.C", NULL); else sd_varlink_observe(v, "a.b.C", NULL);
        printf("client:"); feed(v, p[1], largest); sd_varlink_close_unref(v); close(p[1]);
}

int main(int argc, char *argv[]) {
        uint64_t seed = argc > 1 ? strtoull(argv[1], NULL, 0) : 1; long rounds = argc > 2 ? atol(argv[2]) : 3000;
        state = seed * 0x9E3779B97F4A7C15u + 1;
        for (int i = 3; i < argc && n_inputs < N(inputs); i++) {
                FILE *f = fopen(argv[i], "re"); if (!f) { perror(argv[i]); return 1; }
                length = fread(message, 1, sizeof(message), f); fclose(f);
                inputs[n_inputs].p = memcpy(malloc(length + 1), message, length); inputs[n_inputs++].n = length;
                printf("file %d\n", i - 2); both(143); both(0);
        }
        for (long i = 0; i < rounds; i++) {
                length = 0;
                if (n_inputs && rnd(4) == 0) { size_t k = rnd(n_inputs); add(inputs[k].p, inputs[k].n < 20000 ? inputs[k].n : 20000); }
                else { bool reply = rnd(2); for (uint32_t k = 0, n = 1 + rnd(5); k < n; k++) object(rnd(10) ? reply : !reply); }
                if (rnd(3) == 0) mutate();
                printf("%ld ", i); both(rnd(3) ? 1 + rnd(200) : 0);
        }
        for (size_t i = 0; i < n_inputs; i++) free(inputs[i].p);
        return 0;
}
