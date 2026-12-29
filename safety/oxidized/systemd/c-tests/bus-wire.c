/* bus-wire.c: what sd-bus.h makes of bytes that somebody else wrote: authentication from both sides, and messages in both byte orders, whole,
 * in pieces, and with random errors. The random numbers are the same each time. */
#include "bus-util.h"

static uint64_t state = 88172645463325252;
static uint32_t rnd(uint32_t n) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        return (uint32_t) (state >> 32) % n;
}

/* The descriptor that is sent, since what is known about it is in the output. */
static int null;

/* Marshalling */

typedef struct Buffer {
        uint8_t data[4096];
        size_t n;
        bool big;
} Buffer;

static void put8(Buffer *b, uint8_t x) { b->data[b->n++] = x; }
static void align(Buffer *b, size_t a) { while (b->n % a != 0) put8(b, 0); }
static void put_n(Buffer *b, uint64_t x, size_t size) {
        align(b, size);
        for (size_t i = 0; i < size; i++)
                put8(b, x >> 8 * (b->big ? size - 1 - i : i));
}
static void put_s(Buffer *b, const char *s) { put_n(b, strlen(s), 4); memcpy(b->data + b->n, s, strlen(s) + 1); b->n += strlen(s) + 1; }
static void put_g(Buffer *b, const char *s) { put8(b, strlen(s)); memcpy(b->data + b->n, s, strlen(s) + 1); b->n += strlen(s) + 1; }
static void set32(Buffer *b, size_t at, uint32_t x) { size_t n = b->n; b->n = at; put_n(b, x, 4); b->n = n; }

static void field(Buffer *b, uint8_t code, const char *type) { align(b, 8); put8(b, code); put_g(b, type); }
static void field_s(Buffer *b, uint8_t code, const char *type, const char *s) { if (s) { field(b, code, type); put_s(b, s); } }

static void header(Buffer *b, bool big, uint8_t type, uint8_t flags, uint32_t serial) {
        b->n = 0;
        b->big = big;
        put8(b, big ? 'B' : 'l');
        put8(b, type);
        put8(b, flags);
        put8(b, 1);
        put_n(b, 0, 4);
        put_n(b, serial, 4);
        put_n(b, 0, 4);
}

static size_t begin_body(Buffer *b, const char *signature) {
        if (signature) {
                field(b, 8, "g");
                put_g(b, signature);
        }
        set32(b, 12, b->n - 16);
        align(b, 8);
        return b->n;
}

static void end_body(Buffer *b, size_t begin) { set32(b, 4, b->n - begin); }

/* A few messages with everything in them. The body begins at a multiple of 8, so alignment can be counted from the begin of the message. */
static void message(Buffer *b, int which, bool big) {
        size_t begin, at;
        switch (which) {
        case 0:
                header(b, big, SD_BUS_MESSAGE_METHOD_CALL, 0, 7);
                field_s(b, 1, "o", "/an/object");
                field_s(b, 2, "s", "an.interface");
                field_s(b, 3, "s", "Member");
                field_s(b, 6, "s", ":1.5");
                field_s(b, 7, "s", ":1.7");
                begin = begin_body(b, "sybnqiuxtdog");
                put_s(b, "text"); put8(b, 200); put_n(b, 1, 4); put_n(b, -5, 2); put_n(b, 6, 2); put_n(b, -7, 4); put_n(b, 8, 4); put_n(b, -9, 8); put_n(b, 10, 8);
                put_n(b, 0x3ff8000000000000, 8); put_s(b, "/a/b"); put_g(b, "a{sv}");
                end_body(b, begin);
                break;
        case 1:
                header(b, big, SD_BUS_MESSAGE_SIGNAL, 1, 8);
                field_s(b, 1, "o", "/");
                field_s(b, 2, "s", "a.b");
                field_s(b, 3, "s", "C");
                begin = begin_body(b, "a{sv}(ay)as");
                put_n(b, 0, 4); at = b->n - 4; align(b, 8);
                size_t first = b->n;
                put_s(b, "one"); put_g(b, "u"); put_n(b, 1, 4);
                align(b, 8); put_s(b, "two"); put_g(b, "(yas)"); align(b, 8); put8(b, 5); put_n(b, 9, 4); put_s(b, "nest");
                set32(b, at, b->n - first);
                align(b, 8); put_n(b, 3, 4); put8(b, 1); put8(b, 2); put8(b, 3);
                put_n(b, 0, 4);
                end_body(b, begin);
                break;
        case 2:
                header(b, big, SD_BUS_MESSAGE_METHOD_RETURN, 1, 9);
                field(b, 5, "u"); put_n(b, 55, 4);
                begin = begin_body(b, NULL);
                end_body(b, begin);
                break;
        case 3:
                header(b, big, SD_BUS_MESSAGE_METHOD_ERROR, 1, 10);
                field_s(b, 4, "s", "org.freedesktop.DBus.Error.NoReply");
                field(b, 5, "u"); put_n(b, 56, 4);
                begin = begin_body(b, "s");
                put_s(b, "the text");
                end_body(b, begin);
                break;
        case 4: /* Fields that nobody knows, and a type of message as well. */
                header(b, big, 77, 0xff, 11);
                field_s(b, 99, "s", "whatever");
                field(b, 100, "v"); put_g(b, "ai"); put_n(b, 4, 4); put_n(b, 1, 4);
                field(b, 101, "a{sv}"); put_n(b, 0, 4); align(b, 8);
                field(b, 102, "g"); put_g(b, "a{sv}");
                field(b, 103, "t"); put_n(b, 1, 8);
                field_s(b, 104, "o", "/x");
                begin = begin_body(b, "u");
                put_n(b, 1, 4);
                end_body(b, begin);
                break;
        case 5: /* An array with more than one element, and a struct, which C does not skip. */
                header(b, big, SD_BUS_MESSAGE_METHOD_RETURN, 0, 12);
                field(b, 5, "u"); put_n(b, 56, 4);
                field(b, 101, "ay"); put_n(b, 3, 4); put8(b, 1); put8(b, 2); put8(b, 3);
                begin = begin_body(b, NULL);
                end_body(b, begin);
                break;
        case 6:
                header(b, big, SD_BUS_MESSAGE_METHOD_RETURN, 0, 13);
                field(b, 5, "u"); put_n(b, 56, 4);
                field(b, 101, "(y)"); align(b, 8); put8(b, 1);
                begin = begin_body(b, NULL);
                end_body(b, begin);
                break;
        case 7: /* With descriptors. */
                header(b, big, SD_BUS_MESSAGE_SIGNAL, 0, 14);
                field_s(b, 1, "o", "/");
                field_s(b, 2, "s", "a.b");
                field_s(b, 3, "s", "C");
                field(b, 9, "u"); put_n(b, 2, 4);
                begin = begin_body(b, "ahh");
                put_n(b, 8, 4); put_n(b, 0, 4); put_n(b, 1, 4); put_n(b, 5, 4);
                end_body(b, begin);
                break;
        }
}

static void show(Raw *raw, bool details) {
        for (;;) {
                sd_bus_message *m = NULL;
                int r = sd_bus_process(raw->bus, &m);
                printf("process = %d%s\n", r, m ? " with a message" : "");
                if (r <= 0)
                        return;
                if (!m)
                        continue;
                describe(m);
                if (details) {
                        walk(m, 1);
                        json(m);
                }
                sd_bus_message_unref(m);
        }
}

static void messages(void) {
        for (int which = 0; which < 8; which++)
                for (int big = 0; big < 2; big++) {
                        Buffer b;
                        Raw raw;
                        message(&b, which, big);
                        raw_open(&raw, true, false);
                        raw_send(&raw, "", 0);
                        printf("message %d %d\n", which, big);
                        if (which == 7) {
                                int fds[] = { null, null };
                                raw_send_fds(&raw, b.data, b.n, fds, 2);
                        } else
                                raw_send(&raw, b.data, b.n);
                        show(&raw, true);

                        /* The number of descriptors does not fit. */
                        for (int n = 0; n < 4; n++) {
                                int fds[] = { null, null, null };
                                printf("%d descriptors\n", n);
                                if (n > 0)
                                        raw_send_fds(&raw, b.data, b.n, fds, n);
                                else
                                        raw_send(&raw, b.data, b.n);
                                show(&raw, false);
                        }

                        /* Byte by byte, and two at once. */
                        printf("in pieces\n");
                        for (size_t i = 0; which != 7 && i < b.n; i++) {
                                raw_send(&raw, b.data + i, 1);
                                int r = settle(raw.bus);
                                if (r != 1)
                                        printf("%zu: %d\n", i, r);
                        }
                        if (which != 7) {
                                uint8_t twice[2 * sizeof b.data];
                                memcpy(twice, b.data, b.n);
                                memcpy(twice + b.n, b.data, b.n);
                                raw_send(&raw, twice, 2 * b.n);
                                show(&raw, true);
                        }
                        raw_close(&raw);
                }
}

static void random_errors(void) {
        for (int i = 0; i < 6000; i++) {
                Buffer b;
                Raw raw;
                message(&b, i % 8, i / 8 % 2);
                size_t n = b.n;
                for (uint32_t k = 1 + rnd(3); k > 0; k--)
                        switch (rnd(6)) {
                        case 0: b.data[rnd(b.n)] = rnd(256); break;
                        case 1: b.data[rnd(b.n)] ^= 1 << rnd(8); break;
                        case 2: b.data[rnd(b.n)]++; break;
                        case 3: b.data[rnd(b.n)] = "aybnqiuxtdsogv(){}h:/._\0"[rnd(24)]; break;
                        case 4: b.data[4 + rnd(12)] = rnd(32); break;
                        case 5: n = b.n + 8 * rnd(3); memset(b.data + b.n, rnd(2), 24); break;
                        }
                raw_open(&raw, i % 8 == 7, false);
                printf("random %d\n", i);
                if (i % 8 == 7) {
                        int fds[] = { null, null };
                        raw_send_fds(&raw, b.data, n, fds, 2);
                } else
                        raw_send(&raw, b.data, n);
                show(&raw, true);
                printf("open %d ready %d\n", sd_bus_is_open(raw.bus), sd_bus_is_ready(raw.bus));
                raw_close(&raw);
        }
}

/* Authentication */

static void server_script(const char *what, const void *script, size_t n, bool anonymous, bool fds, bool in_pieces) {
        Raw raw;
        int s[2];
        char uid[32], buf[512];
        size_t m = 0;
        /* @ is our UID: its decimal digits as hexadecimal bytes. */
        snprintf(uid, sizeof uid, "%u", getuid());
        for (size_t i = 0; i < n; i++)
                if (((const char *) script)[i] == '@')
                        for (char *c = uid; *c; c++)
                                m += sprintf(buf + m, "%02x", *c);
                else
                        buf[m++] = ((const char *) script)[i];
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, s) < 0)
                abort();
        raw.fd = s[1];
        OK(sd_bus_new(&raw.bus));
        OK(sd_bus_set_fd(raw.bus, s[0], s[0]));
        OK(sd_bus_set_server(raw.bus, 1, SD_ID128_MAKE(00, 11, 22, 33, 44, 55, 66, 77, 88, 99, aa, bb, cc, dd, ee, ff)));
        OK(sd_bus_set_anonymous(raw.bus, anonymous));
        OK(sd_bus_negotiate_fds(raw.bus, fds));
        printf("server %s, anonymous %d, fds %d, in pieces %d\n", what, anonymous, fds, in_pieces);
        R(sd_bus_start(raw.bus));
        for (size_t i = 0; i < m; i += in_pieces ? 1 : m) {
                raw_send(&raw, buf + i, in_pieces ? 1 : m);
                int r = settle(raw.bus);
                if (!in_pieces || r < 0)
                        printf("settle = %d\n", r);
        }
        char reply[1024] = {};
        ssize_t k = recv(raw.fd, reply, sizeof reply - 1, 0);
        printf("reply %d: %s\n", (int) (k < 0 ? -errno : k), reply);
        printf("events %d open %d ready %d can send %d\n", sd_bus_get_events(raw.bus), sd_bus_is_open(raw.bus), sd_bus_is_ready(raw.bus), sd_bus_is_ready(raw.bus) > 0 ? sd_bus_can_send(raw.bus, 'h') : -1);
        raw_close(&raw);
}

static void client_script(const char *script, bool anonymous, bool fds, bool with_id) {
        Raw raw;
        int s[2], lines = 0;
        for (const char *c = script; (c = strstr(c, "\r\n")); c += 2)
                lines++;
        /* Upstream's library has a failed assertion if there are more lines than it waits for. */
        if (lines > (anonymous ? 1 : 2) + fds)
                return;
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, s) < 0)
                abort();
        raw.fd = s[1];
        OK(sd_bus_new(&raw.bus));
        OK(sd_bus_set_fd(raw.bus, s[0], s[0]));
        if (with_id) /* Only for a server in practice, but nobody checks that. */
                OK(sd_bus_set_server(raw.bus, 0, SD_ID128_NULL));
        OK(sd_bus_set_anonymous(raw.bus, anonymous));
        OK(sd_bus_negotiate_fds(raw.bus, fds));
        printf("client, anonymous %d, fds %d: %s\n", anonymous, fds, script);
        R(sd_bus_start(raw.bus));
        raw_print(&raw, "sent");
        raw_send(&raw, script, strlen(script));
        R(settle(raw.bus));
        sd_id128_t id = SD_ID128_NULL;
        if (sd_bus_is_ready(raw.bus) > 0) {
                R(sd_bus_get_bus_id(raw.bus, &id));
                R(sd_bus_can_send(raw.bus, 'h'));
        }
        printf("id %s, events %d open %d ready %d\n", SD_ID128_TO_STRING(id), sd_bus_get_events(raw.bus), sd_bus_is_open(raw.bus), sd_bus_is_ready(raw.bus));
        raw_close(&raw);
}

static void authentication(void) {
#define SCRIPT(s) { s, s, sizeof(s) - 1 }
        static const struct { const char *what, *script; size_t n; } l[] = {
                SCRIPT("\0AUTH EXTERNAL @\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n"),
                SCRIPT("\0AUTH EXTERNAL\r\nDATA\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n"),
                SCRIPT("\0AUTH EXTERNAL\r\nDATA @\r\nBEGIN\r\n"),
                SCRIPT("\0AUTH EXTERNAL 3939393939\r\nBEGIN\r\n"),
                SCRIPT("\0AUTH EXTERNAL 393\r\n"),
                SCRIPT("\0AUTH EXTERNAL zz\r\n"),
                SCRIPT("\0AUTH EXTERNAL 00\r\n"),
                SCRIPT("\0AUTH EXTERNAL \r\n"),
                SCRIPT("\0AUTH EXTERNALX\r\n"),
                SCRIPT("\0AUTH ANONYMOUS\r\nDATA\r\nBEGIN\r\n"),
                SCRIPT("\0AUTH ANONYMOUS 616e6f6e\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n"),
                SCRIPT("\0AUTH ANONYMOUS ff\r\n"),
                SCRIPT("\0AUTH\r\nAUTH FOO\r\nAUTH EXTERNAL @\r\nCANCEL\r\nBEGIN\r\nAUTH EXTERNAL @\r\nERROR what\r\nDATA\r\n"),
                SCRIPT("\0BEGIN\r\n"),
                SCRIPT("\0NEGOTIATE_UNIX_FD\r\nfoo\r\n\r\n"),
                SCRIPT("AUTH EXTERNAL\r\n"),
                SCRIPT("\0"),
                SCRIPT("\0AUTH EXTERNAL @\r\nBEGIN\r\nl\1\0\1"),
        };
        for (size_t i = 0; i < ELEMENTS(l); i++)
                for (int k = 0; k < 8; k++)
                        server_script(l[i].what[0] ? l[i].what : l[i].what + 1, l[i].script, l[i].n, k & 1, k & 2, k & 4);
#define ID "00112233445566778899aabbccddeeff"
        static const char *const replies[] = {
                "DATA\r\nOK " ID "\r\nAGREE_UNIX_FD\r\n", "DATA\r\nOK " ID "\r\n", "DATA\r\nOK " ID "\r\nERROR\r\n", "DATA\r\nOK " ID "\r\nERROR no\r\n", "OK " ID "\r\nOK " ID "\r\nAGREE_UNIX_FD\r\n",
                "OK " ID "\r\nAGREE_UNIX_FD\r\n", "OK " ID "\r\n", "REJECTED\r\n", "REJECTED\r\nOK " ID "\r\nAGREE_UNIX_FD\r\n", "DATA\r\nOK zz112233445566778899aabbccddeeff\r\nERROR\r\n",
                "DATA\r\nOK 0011\r\nERROR\r\n", "DATA\r\nOX " ID "\r\nERROR\r\n", "", "DATA",
        };
        for (size_t i = 0; i < ELEMENTS(replies); i++)
                for (int k = 0; k < 4; k++)
                        client_script(replies[i], k & 1, k & 2, i % 2);

        /* A line that does not end. */
        Raw raw;
        int s[2];
        char *big = malloc(100000);
        memset(big, 'x', 100000);
        big[0] = 0;
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, s) < 0)
                abort();
        raw.fd = s[1];
        OK(sd_bus_new(&raw.bus));
        OK(sd_bus_set_fd(raw.bus, s[0], s[0]));
        OK(sd_bus_set_server(raw.bus, 1, SD_ID128_MAKE(00, 11, 22, 33, 44, 55, 66, 77, 88, 99, aa, bb, cc, dd, ee, ff)));
        OK(sd_bus_start(raw.bus));
        raw_send(&raw, big, 100000);
        R(settle(raw.bus));
        free(big);
        raw_close(&raw);

        /* The other side goes away. */
        for (int ready = 0; ready < 2; ready++) {
                if (ready)
                        raw_open(&raw, true, false);
                else {
                        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0, s) < 0)
                                abort();
                        raw.fd = s[1];
                        OK(sd_bus_new(&raw.bus));
                        OK(sd_bus_set_fd(raw.bus, s[0], s[0]));
                        OK(sd_bus_start(raw.bus));
                }
                close(raw.fd);
                raw.fd = -1;
                show(&raw, true);
                show(&raw, true);
                raw_close(&raw);
        }

        /* A server cannot be a client of a bus, and one without a place to go to nothing at all. */
        sd_bus *b;
        OK(sd_bus_new(&b));
        R(sd_bus_start(b));
        R(sd_bus_start(b));
        sd_bus_unref(b);
        OK(sd_bus_new(&b));
        OK(sd_bus_set_bus_client(b, 1));
        OK(sd_bus_set_server(b, 1, SD_ID128_NULL));
        R(sd_bus_start(b));
        sd_bus_unref(b);
}

int main(void) {
        begin();
        null = OK(open("/dev/null", O_RDWR | O_CLOEXEC));
        authentication();
        messages();
        random_errors();
        return 0;
}
