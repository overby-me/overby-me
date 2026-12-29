/* bus-calls.c: a client of sd-bus.h and a server in another process, which may use other libraries: $PEER_LIBRARIES is where they are.
 * A relay between both writes down all that goes over the wire. Then filters, matches, timeouts, slots, an event loop, and what is not
 * allowed after fork(). */
#include "bus-util.h"

#define DEST "a.server"
#define PATH "/obj"
#define IFACE "an.Interface"
#define ID SD_ID128_MAKE(00, 11, 22, 33, 44, 55, 66, 77, 88, 99, aa, bb, cc, dd, ee, ff)

/* The server */

static int echo(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        sd_bus_message *reply = NULL;
        OK(sd_bus_message_new_method_return(m, &reply));
        OK(sd_bus_message_copy(reply, m, 1));
        int r = sd_bus_message_send(reply);
        sd_bus_message_unref(reply);
        return r;
}

static int returnv(sd_bus_message *m, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_reply_method_returnv(m, types, ap);
        va_end(ap);
        return r;
}

static int errorfv(sd_bus_message *m, const char *name, const char *format, ...) {
        va_list ap;
        va_start(ap, format);
        int r = sd_bus_reply_method_errorfv(m, name, format, ap);
        va_end(ap);
        return r;
}

static int errnofv(sd_bus_message *m, int error, const char *format, ...) {
        va_list ap;
        va_start(ap, format);
        int r = sd_bus_reply_method_errnofv(m, error, format, ap);
        va_end(ap);
        return r;
}

static int signalv(sd_bus *bus, const char *path, const char *interface, const char *member, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_emit_signalv(bus, path, interface, member, types, ap);
        va_end(ap);
        return r;
}

static int signal_tov(sd_bus *bus, const char *destination, const char *path, const char *interface, const char *member, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_emit_signal_tov(bus, destination, path, interface, member, types, ap);
        va_end(ap);
        return r;
}

static int does(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        sd_bus *bus = sd_bus_message_get_bus(m);
        static sd_bus_message *kept;
        const char *what;
        OK(sd_bus_message_read(m, "s", &what));
        if (strcmp(what, "nothing") == 0)
                return 1;
        if (strcmp(what, "keep") == 0) {
                kept = sd_bus_message_ref(m);
                return 1;
        }
        if (strcmp(what, "reply to kept") == 0) {
                OK(sd_bus_reply_method_return(kept, "s", "late"));
                kept = sd_bus_message_unref(kept);
                return sd_bus_reply_method_return(m, "s", "after");
        }
        if (strcmp(what, "close") == 0) {
                sd_bus_close(bus);
                return 1;
        }
        if (strcmp(what, "returnv") == 0)
                return returnv(m, "iiiiiiiddddddddds", 1, 2, 3, 4, 5, 6, 7, .1, .2, .3, .4, .5, .6, .7, .8, .9, "x");
        if (strcmp(what, "errorfv") == 0)
                return errorfv(m, "my.Error", "%d %f %s", 1, 2., "three");
        if (strcmp(what, "errnofv") == 0)
                return errnofv(m, ENOENT, "%d %f %s", 1, 2., "three");
        if (strcmp(what, "descriptor") == 0)
                return sd_bus_reply_method_return(m, "hh", 0, 1);
        if (strcmp(what, "two replies") == 0) {
                OK(sd_bus_reply_method_return(m, "s", "one"));
                return sd_bus_reply_method_return(m, "s", "two");
        }
        if (strcmp(what, "wrong cookie") == 0) {
                sd_bus_message *reply = NULL;
                OK(sd_bus_message_new_method_return(m, &reply));
                /* A reply that nobody waits for comes first. */
                sd_bus_message *other = NULL;
                OK(sd_bus_message_new_method_call(bus, &other, NULL, "/x", "a.b", "C"));
                OK(sd_bus_message_seal(other, 77777, 0));
                sd_bus_message *stray = NULL;
                OK(sd_bus_message_new_method_return(other, &stray));
                OK(sd_bus_send(bus, stray, NULL));
                sd_bus_message_unref(stray);
                sd_bus_message_unref(other);
                OK(sd_bus_send(bus, reply, NULL));
                sd_bus_message_unref(reply);
                return 1;
        }
        if (strcmp(what, "signals") == 0) {
                OK(sd_bus_emit_signal(bus, "/a", "a.b", "One", NULL));
                OK(sd_bus_emit_signal(bus, "/a", "a.b", "Two", "iiiiiiiddddddddds", 1, 2, 3, 4, 5, 6, 7, .1, .2, .3, .4, .5, .6, .7, .8, .9, "x"));
                OK(signalv(bus, "/a", "a.b", "Three", "s", "x"));
                OK(sd_bus_emit_signal_to(bus, "x.y", "/a", "a.b", "Four", "s", "x"));
                OK(signal_tov(bus, "x.y", "/a", "a.b", "Five", "su", "x", 5));
                return sd_bus_reply_method_return(m, NULL);
        }
        if (strcmp(what, "call back") == 0) {
                const char *s;
                sd_bus_message *reply = NULL;
                sd_bus_error e = SD_BUS_ERROR_NULL;
                OK(sd_bus_call_method(bus, NULL, "/client", "a.Client", "Ask", &e, &reply, "s", "what?"));
                OK(sd_bus_message_read(reply, "s", &s));
                int r = sd_bus_reply_method_return(m, "s", s);
                sd_bus_message_unref(reply);
                return r;
        }
        return -EOPNOTSUPP;
}

/* No vtable, since those check the signatures. */
static int object(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        if (sd_bus_message_is_method_call(m, IFACE, "Echo"))
                return echo(m, userdata, error);
        return sd_bus_message_is_method_call(m, IFACE, "Do") ? does(m, userdata, error) : 0;
}

static uint32_t level = 5;
static char *text;
static int get_list(sd_bus *bus, const char *path, const char *interface, const char *property, sd_bus_message *reply, void *userdata, sd_bus_error *error) {
        return sd_bus_message_append(reply, "as", 3, "a", "", "c");
}
static const sd_bus_vtable vtable[] = {
        SD_BUS_VTABLE_START(0),
        SD_BUS_METHOD("EchoAll", "ybnqiuxtdsogasa{sv}(ii)v", "ybnqiuxtdsogasa{sv}(ii)v", echo, SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_WRITABLE_PROPERTY("Level", "u", NULL, NULL, 0, SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_PROPERTY("List", "as", get_list, 0, 0),
        SD_BUS_VTABLE_END,
};
static const sd_bus_vtable texts[] = { SD_BUS_VTABLE_START(0), SD_BUS_WRITABLE_PROPERTY("Text", "s", NULL, NULL, 0, SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE), SD_BUS_VTABLE_END };

static int serve(int fd) {
        sd_bus *bus;
        dup2(STDERR_FILENO, STDOUT_FILENO);
        text = strdup("some text");
        OK(sd_bus_new(&bus));
        OK(sd_bus_set_fd(bus, fd, fd));
        OK(sd_bus_set_server(bus, 1, ID));
        OK(sd_bus_negotiate_fds(bus, 1));
        OK(sd_bus_start(bus));
        OK(sd_bus_add_object(bus, NULL, PATH, object, NULL));
        OK(sd_bus_add_object_vtable(bus, NULL, PATH, IFACE, vtable, &level));
        OK(sd_bus_add_object_vtable(bus, NULL, PATH, "a.Text", texts, &text));
        for (;;) {
                int r = sd_bus_process(bus, NULL);
                if (r == 0)
                        r = sd_bus_wait(bus, UINT64_MAX);
                if (r < 0)
                        break;
        }
        sd_bus_flush_close_unref(bus);
        free(text);
        return 0;
}

/* The relay */

typedef struct Direction { int from, to; uint8_t *data; size_t n, n_fds; } Direction;

static bool relay_once(Direction *d) {
        static uint8_t buf[256 * 1024];
        int fds[16];
        size_t n_fds;
        Raw r = { NULL, d->from };
        size_t n = raw_read_fds(&r, buf, sizeof buf, fds, &n_fds);
        if (n == 0)
                return false;
        d->data = realloc(d->data, d->n + n);
        memcpy(d->data + d->n, buf, n);
        d->n += n;
        d->n_fds += n_fds;
        r.fd = d->to;
        if (n_fds > 0)
                raw_send_fds(&r, buf, n, fds, n_fds);
        else if (send(d->to, buf, n, MSG_NOSIGNAL) != (ssize_t) n)
                return false;
        for (size_t i = 0; i < n_fds; i++)
                close(fds[i]);
        return true;
}

/* Prints what came from the client and then what came from the server, after both are gone. */
static void relay(int client, int server) {
        Direction a = { client, server }, b = { server, client };
        fcntl(client, F_SETFL, 0);
        fcntl(server, F_SETFL, 0);
        for (bool open_a = true, open_b = true; open_a || open_b;) {
                struct pollfd p[] = { { open_a ? client : -1, POLLIN }, { open_b ? server : -1, POLLIN } };
                poll(p, 2, -1);
                if (p[0].revents && !relay_once(&a)) {
                        open_a = false;
                        shutdown(server, SHUT_WR);
                }
                if (p[1].revents && !relay_once(&b)) {
                        open_b = false;
                        shutdown(client, SHUT_WR);
                }
        }
        hex("client", a.data, a.n);
        hex("server", b.data, b.n);
        printf("%zu %zu descriptors\n", a.n_fds, b.n_fds);
        fflush(stdout);
}

static pid_t relay_pid;

static sd_bus *open_server(const char *program) {
        int c[2], s[2];
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, c) < 0 || socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, s) < 0)
                abort();
        fflush(stdout);
        if (fork() == 0) {
                char fd[16];
                close(c[0]);
                close(c[1]);
                close(s[0]);
                fcntl(s[1], F_SETFD, 0);
                snprintf(fd, sizeof fd, "%d", s[1]);
                if (getenv("PEER_LIBRARIES"))
                        setenv("LD_LIBRARY_PATH", getenv("PEER_LIBRARIES"), 1);
                execl(program, program, "server", fd, NULL);
                _exit(99);
        }
        close(s[1]);
        relay_pid = fork();
        if (relay_pid == 0) {
                close(c[0]);
                relay(c[1], s[0]);
                _exit(0);
        }
        close(c[1]);
        close(s[0]);
        sd_bus *bus;
        OK(sd_bus_new(&bus));
        OK(sd_bus_set_fd(bus, c[0], c[0]));
        OK(sd_bus_negotiate_fds(bus, 1));
        OK(sd_bus_start(bus));
        return bus;
}

static void close_server(sd_bus *bus) {
        printf("%p\n", (void *) sd_bus_flush_close_unref(bus));
        fflush(stdout);
        while (waitpid(relay_pid, NULL, 0) < 0 && errno == EINTR);
        while (waitpid(-1, NULL, 0) > 0);
}

/* Calls that wait */

static int callv(sd_bus *bus, const char *member, sd_bus_error *e, sd_bus_message **reply, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_call_methodv(bus, DEST, PATH, IFACE, member, e, reply, types, ap);
        va_end(ap);
        return r;
}

static int setv(sd_bus *bus, sd_bus_error *e, const char *type, ...) {
        va_list ap;
        va_start(ap, type);
        int r = sd_bus_set_propertyv(bus, DEST, PATH, IFACE, "Level", e, type, ap);
        va_end(ap);
        return r;
}

static void result(int r, sd_bus_error *e, sd_bus_message **reply) {
        printf("= %d ", r);
        print_error("error", e);
        if (*reply) {
                describe(*reply);
                walk(*reply, 1);
                *reply = sd_bus_message_unref(*reply);
        } else
                printf("no reply\n");
}

#define CALL(call) do { sd_bus_error e = SD_BUS_ERROR_NULL; sd_bus_message *reply = NULL; printf("%s ", #call); result((call), &e, &reply); } while (0)

static int ask(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        const char *s;
        OK(sd_bus_message_read(m, "s", &s));
        printf("asked: %s\n", s);
        return sd_bus_reply_method_return(m, "s", "an answer");
}

static int incoming(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        const char *s = NULL;
        printf("incoming %s: %s %s\n", (char *) userdata, N(sd_bus_message_get_member(m)), N(sd_bus_message_get_signature(m, 1)));
        if (sd_bus_message_has_signature(m, "s"))
                R(sd_bus_message_read(m, "s", &s));
        return 0;
}

static void process_all(sd_bus *bus) {
        int r;
        while ((r = sd_bus_process(bus, NULL)) != 0)
                if (r < 0) {
                        printf("process = %d\n", r);
                        return;
                }
}

static void sync_calls(const char *program) {
        sd_bus *bus = open_server(program);
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", &e, &reply, "s", "hello"));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, NULL, PATH, IFACE, "Echo", &e, &reply, ""));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "EchoAll", &e, &reply, "ybnqiuxtdsogasa{sv}(ii)v", 1, 1, -3, 4, -5, 6U, INT64_C(-7), UINT64_C(8), .9, "ten", "/eleven", "a{sv}", 2, "x", "y", 1, "k", "u", 5, 6, 7, "s", "v"));
        CALL(callv(bus, "Echo", &e, &reply, "iiiiiiiddddddddds", 1, 2, 3, 4, 5, 6, 7, .1, .2, .3, .4, .5, .6, .7, .8, .9, "x"));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Unknown", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, "/no/object", IFACE, "Echo", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", NULL, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", NULL, NULL, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Unknown", NULL, NULL, NULL));
        CALL(sd_bus_call_method(bus, "x", PATH, IFACE, "Echo", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, "x", IFACE, "Echo", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, "x", "Echo", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "in valid", &e, &reply, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", &e, &reply, "Q", 1));
        CALL(sd_bus_call_method(NULL, DEST, PATH, IFACE, "Echo", &e, &reply, NULL));
        static const char *const l[] = { "returnv", "errorfv", "errnofv", "descriptor", "two replies", "wrong cookie", "signals", "other" };
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                printf("%s: ", l[i]);
                CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Do", &e, &reply, "s", l[i]));
        }
        uint64_t u = 0;
        R(sd_bus_get_n_queued_read(bus, &u));
        printf("%" PRIu64 " wait\n", u);
        sd_bus_slot *filter = NULL;
        OK(sd_bus_add_filter(bus, &filter, incoming, "filter"));
        process_all(bus);
        sd_bus_slot_unref(filter);

        /* Properties */
        CALL(sd_bus_get_property(bus, DEST, PATH, IFACE, "Level", &e, &reply, "u"));
        CALL(sd_bus_get_property(bus, DEST, PATH, IFACE, "Level", &e, &reply, "s"));
        CALL(sd_bus_get_property(bus, DEST, PATH, IFACE, "Level", &e, &reply, "uu"));
        CALL(sd_bus_get_property(bus, DEST, PATH, IFACE, "Level", &e, NULL, "u"));
        CALL(sd_bus_get_property(bus, DEST, PATH, IFACE, "Unknown", &e, &reply, "u"));
        CALL(sd_bus_get_property(bus, DEST, PATH, "x", "Level", &e, &reply, "u"));
        CALL(sd_bus_get_property(bus, DEST, PATH, IFACE, "x y", &e, &reply, "u"));
        CALL(sd_bus_get_property(NULL, DEST, PATH, IFACE, "Level", &e, &reply, "u"));
        uint32_t v = 42;
        char *s = (char *) "untouched", **list = NULL;
        CALL(sd_bus_get_property_trivial(bus, DEST, PATH, IFACE, "Level", &e, 'u', &v));
        printf("%u\n", v);
        CALL(sd_bus_get_property_trivial(bus, DEST, PATH, IFACE, "Level", &e, 'i', &v));
        CALL(sd_bus_get_property_trivial(bus, DEST, PATH, IFACE, "Level", &e, 's', &v));
        CALL(sd_bus_get_property_trivial(bus, DEST, PATH, IFACE, "Level", &e, 'u', NULL));
        CALL(sd_bus_get_property_trivial(bus, DEST, PATH, IFACE, "Unknown", &e, 'u', &v));
        CALL(sd_bus_get_property_string(bus, DEST, PATH, "a.Text", "Text", &e, &s));
        puts(s);
        free(s);
        CALL(sd_bus_get_property_string(bus, DEST, PATH, "a.Text", "Text", &e, NULL));
        CALL(sd_bus_get_property_string(bus, DEST, PATH, IFACE, "Level", &e, &s));
        CALL(sd_bus_get_property_strv(bus, DEST, PATH, IFACE, "List", &e, &list));
        for (char **k = list; k && *k; k++) {
                printf("'%s'\n", *k);
                free(*k);
        }
        free(list);
        CALL(sd_bus_get_property_strv(bus, DEST, PATH, IFACE, "Level", &e, &list));
        CALL(sd_bus_get_property_strv(bus, DEST, PATH, IFACE, "List", &e, NULL));
        CALL(sd_bus_set_property(bus, DEST, PATH, IFACE, "Level", &e, "u", 77));
        CALL(sd_bus_set_property(bus, DEST, PATH, IFACE, "Level", &e, "s", "x"));
        CALL(sd_bus_set_property(bus, DEST, PATH, IFACE, "Level", &e, "uu", 1, 2));
        CALL(sd_bus_set_property(bus, DEST, PATH, IFACE, "List", &e, "as", 0));
        CALL(setv(bus, &e, "u", 78));
        CALL(setv(bus, NULL, "u", 79));
        CALL(setv(NULL, &e, "u", 78));
        CALL(sd_bus_get_property_trivial(bus, DEST, PATH, IFACE, "Level", &e, 'u', &v));
        printf("%u\n", v);
        CALL(sd_bus_set_property(bus, DEST, PATH, "a.Text", "Text", &e, "s", "changed"));

        /* sd_bus_call() itself */
        sd_bus_message *m = NULL;
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Do"));
        OK(sd_bus_message_append(m, "s", "nothing"));
        CALL(sd_bus_call(bus, m, 10000, &e, &reply));
        CALL(sd_bus_call(bus, m, 10000, &e, &reply));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Echo"));
        OK(sd_bus_message_set_expect_reply(m, 0));
        CALL(sd_bus_call(bus, m, 0, &e, &reply));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_signal(bus, &m, "/", "a.b", "C"));
        CALL(sd_bus_call(bus, m, 0, &e, &reply));
        CALL(sd_bus_call(bus, NULL, 0, &e, &reply));
        sd_bus_error set = SD_BUS_ERROR_MAKE_CONST("a.b", "c");
        R(sd_bus_call(bus, m, 0, &set, NULL));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Echo"));
        CALL(sd_bus_call(NULL, m, 0, &e, &reply));
        m = sd_bus_message_unref(m);
        R(sd_bus_set_method_call_timeout(bus, 5000));
        R(sd_bus_get_method_call_timeout(bus, &u));
        printf("%" PRIu64 "\n", u);
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Do", &e, &reply, "s", "nothing"));
        R(sd_bus_set_method_call_timeout(bus, 0));
        R(sd_bus_get_method_call_timeout(bus, &u));
        printf("%" PRIu64 "\n", u);

        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Do", &e, &reply, "s", "close"));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", &e, &reply, NULL));
        R(sd_bus_is_open(bus));
        R(sd_bus_is_ready(bus));
        process_all(bus);
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", &e, &reply, NULL));
        close_server(bus);
}

/* Calls that do not wait */

static sd_bus_slot *slots[4];
static int replies;

static void destroyed(void *userdata) { printf("destroyed %s\n", N((char *) userdata)); }

static int reply(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        const char *what = userdata ?: "nobody";
        sd_bus *bus = sd_bus_message_get_bus(m);
        const sd_bus_error *e = sd_bus_message_get_error(m);
        replies++;
        printf("reply for %s: %s %s %s, slot %d\n", what, sd_bus_message_get_signature(m, 1), e ? e->name : "", e ? N(e->message) : "", sd_bus_get_current_slot(bus) != NULL);
        if (strcmp(what, "unref") == 0)
                slots[0] = sd_bus_slot_unref(slots[0]);
        if (strcmp(what, "unref others") == 0)
                for (int i = 1; i < 4; i++)
                        slots[i] = sd_bus_slot_unref(slots[i]);
        if (strcmp(what, "nested") == 0) {
                sd_bus_message *r = NULL;
                R(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", NULL, &r, "s", "x"));
                sd_bus_message_unref(r);
                R(sd_bus_process(bus, NULL));
                R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Echo", reply, "from inside", "s", "x"));
        }
        if (strcmp(what, "error") == 0)
                return -EIO;
        if (strcmp(what, "set error") == 0)
                return sd_bus_error_set(error, "my.Error", "x");
        if (strcmp(what, "positive") == 0)
                return 5;
        return 0;
}

static int call_asyncv(sd_bus *bus, sd_bus_slot **slot, const char *member, sd_bus_message_handler_t callback, void *userdata, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_call_method_asyncv(bus, slot, DEST, PATH, IFACE, member, callback, userdata, types, ap);
        va_end(ap);
        return r;
}

/* Until there are n replies. */
static void wait_for(sd_bus *bus, int n) {
        for (replies = 0; replies < n;) {
                int r = sd_bus_process(bus, NULL);
                /* After a timeout that is what the callback returned, so there may have been one even if it is 0. */
                if (r == 0 && replies < n)
                        r = sd_bus_wait(bus, UINT64_MAX);
                if (r < 0) {
                        printf("wait_for: %d\n", r);
                        return;
                }
        }
        printf("pending %d\n", sd_bus_pending_method_calls(bus));
}

static void async_calls(const char *program) {
        sd_bus *bus = open_server(program);
        sd_bus_message *m = NULL;
        uint64_t cookie = 0, usec = 0;
        R(sd_bus_get_timeout(bus, &usec));
        R(sd_bus_call_method_async(bus, &slots[0], DEST, PATH, IFACE, "Echo", reply, "one", "s", "x"));
        R(sd_bus_get_timeout(bus, &usec));
        R(sd_bus_pending_method_calls(bus));
        OK(sd_bus_slot_set_destroy_callback(slots[0], destroyed));
        R(sd_bus_slot_get_floating(slots[0]));
        printf("bus %d userdata %s\n", sd_bus_slot_get_bus(slots[0]) == bus, (char *) sd_bus_slot_get_userdata(slots[0]));
        const char *d = "untouched";
        R(sd_bus_slot_get_description(slots[0], &d));
        R(sd_bus_slot_set_description(slots[0], "a description"));
        R(sd_bus_slot_get_description(slots[0], &d));
        puts(d);
        R(sd_bus_slot_set_description(slots[0], NULL));
        R(sd_bus_slot_get_description(slots[0], &d));
        sd_bus_destroy_t callback;
        R(sd_bus_slot_get_destroy_callback(slots[0], &callback));
        printf("%d\n", callback == destroyed);
        R(sd_bus_slot_get_destroy_callback(slots[0], NULL));
        wait_for(bus, 1);
        slots[0] = sd_bus_slot_unref(slots[0]);
        R(sd_bus_get_timeout(bus, &usec));

        static const char *const l[] = { "floating", "nested", "error", "set error", "positive" };
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Echo", reply, (void *) l[i], NULL));
                wait_for(bus, i == 1 ? 2 : 1);
        }
        R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Unknown", reply, "unknown", NULL));
        wait_for(bus, 1);
        /* The server asks us before it replies. */
        OK(sd_bus_add_object(bus, NULL, "/client", ask, NULL));
        R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Do", reply, "a question", "s", "call back"));
        wait_for(bus, 1);
        R(sd_bus_call_method_async(bus, &slots[0], DEST, PATH, IFACE, "Echo", reply, "unref", NULL));
        wait_for(bus, 1);
        R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Echo", reply, "unref others", NULL));
        for (int i = 1; i < 4; i++) {
                R(sd_bus_call_method_async(bus, &slots[i], DEST, PATH, IFACE, "Echo", reply, "never", NULL));
                OK(sd_bus_slot_set_destroy_callback(slots[i], destroyed));
        }
        R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Echo", reply, "last", NULL));
        wait_for(bus, 2);
        R(call_asyncv(bus, NULL, "Echo", reply, "asyncv", "iiiiiiiddddddddds", 1, 2, 3, 4, 5, 6, 7, .1, .2, .3, .4, .5, .6, .7, .8, .9, "x"));
        wait_for(bus, 1);
        R(sd_bus_call_method_async(bus, &slots[0], DEST, PATH, IFACE, "Echo", NULL, NULL, NULL));
        printf("%d\n", slots[0] != NULL);
        slots[0] = sd_bus_slot_unref(slots[0]);
        R(sd_bus_call_method_async(bus, NULL, DEST, PATH, IFACE, "Echo", NULL, NULL, NULL));
        R(sd_bus_call_method_async(bus, NULL, "x", PATH, IFACE, "Echo", reply, NULL, NULL));
        R(sd_bus_call_method_async(NULL, NULL, DEST, PATH, IFACE, "Echo", reply, NULL, NULL));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Echo", &e, &reply, NULL));

        /* Timeouts, the last one first, and one that arrives late. */
        for (int i = 3; i > 0; i--) {
                static const char *const names[] = { "", "first timeout", "second timeout", "third timeout" };
                OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Do"));
                OK(sd_bus_message_append(m, "s", i == 1 ? "keep" : "nothing"));
                R(sd_bus_call_async(bus, NULL, m, reply, (void *) names[i], i * 20000));
                m = sd_bus_message_unref(m);
        }
        R(sd_bus_get_timeout(bus, &usec));
        printf("%d %d\n", usec > 0, usec < UINT64_MAX);
        wait_for(bus, 3);
        R(sd_bus_get_timeout(bus, &usec));
        printf("%d\n", usec == UINT64_MAX);
        sd_bus_slot *filter = NULL;
        OK(sd_bus_add_filter(bus, &filter, incoming, "filter"));
        CALL(sd_bus_call_method(bus, DEST, PATH, IFACE, "Do", &e, &reply, "s", "reply to kept"));
        process_all(bus);
        sd_bus_slot_unref(filter);

        /* The kinds of messages that are no calls */
        OK(sd_bus_message_new_signal(bus, &m, "/", "a.b", "C"));
        R(sd_bus_call_async(bus, NULL, m, reply, NULL, 0));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Echo"));
        OK(sd_bus_message_set_expect_reply(m, 0));
        R(sd_bus_call_async(bus, NULL, m, reply, NULL, 0));
        R(sd_bus_call_async(bus, NULL, NULL, reply, NULL, 0));
        R(sd_bus_send(bus, m, &cookie));
        R(sd_bus_send(bus, m, NULL));
        R(sd_bus_send(NULL, m, NULL));
        R(sd_bus_send(bus, NULL, NULL));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_call(bus, &m, NULL, PATH, IFACE, "Echo"));
        cookie = 5;
        R(sd_bus_send_to(bus, m, "x", &cookie));
        R(sd_bus_send_to(bus, m, DEST, NULL));
        R(sd_bus_send_to(bus, m, DEST, NULL));
        R(sd_bus_send_to(bus, m, "other.name", NULL));
        printf("%" PRIu64 " %s\n", cookie, sd_bus_message_get_destination(m));
        m = sd_bus_message_unref(m);
        /* Without a cookie to return nobody waits for a reply. */
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Echo"));
        R(sd_bus_send(bus, m, NULL));
        printf("expects %d\n", sd_bus_message_get_expect_reply(m));
        m = sd_bus_message_unref(m);

        /* Floating slots */
        R(sd_bus_add_filter(bus, &slots[0], incoming, "slot"));
        OK(sd_bus_slot_set_destroy_callback(slots[0], destroyed));
        R(sd_bus_slot_set_floating(slots[0], 0));
        R(sd_bus_slot_set_floating(slots[0], 1));
        R(sd_bus_slot_get_floating(slots[0]));
        R(sd_bus_slot_set_floating(slots[0], 1));
        printf("%s %s\n", (char *) sd_bus_slot_set_userdata(slots[0], "new"), (char *) sd_bus_slot_get_userdata(slots[0]));
        R(sd_bus_add_filter(bus, NULL, incoming, "floating"));
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Do"));
        OK(sd_bus_message_append(m, "s", "nothing"));
        R(sd_bus_call_async(bus, &slots[1], m, reply, "pending", 0));
        OK(sd_bus_slot_set_destroy_callback(slots[1], destroyed));
        R(sd_bus_slot_set_floating(slots[1], 1));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, "Do"));
        OK(sd_bus_message_append(m, "s", "close"));
        R(sd_bus_call_async(bus, &slots[2], m, reply, "closes", 0));
        m = sd_bus_message_unref(m);
        wait_for(bus, 2);
        process_all(bus);
        R(sd_bus_get_timeout(bus, &usec));
        sd_bus_slot_unref(slots[2]);
        close_server(bus);
}

/* Matches */

static int matched(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        printf("  %s\n", (char *) userdata);
        return 0;
}

static int installed(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        printf("  installed %s: %d\n", (char *) userdata, m != NULL);
        return 0;
}

static void matches(void) {
        static char *const l[] = {
                "", "type='signal'", "type='method_call'", "type='error'", "type='method_return'", "type='x'", "type=signal", "sender='a.b'", "sender=':1.5'", "destination='x.y'", "destination=':1.7'",
                "interface='a.b'", "interface='a.c'", "member='One'", "member='Two'", "path='/a'", "path='/a/b'", "path_namespace='/a'", "path_namespace='/'", "path_namespace='/a/b/c'", "path_namespace='/a/'",
                "arg0='x'", "arg0='y'", "arg1='y'", "arg63='x'", "arg64='x'", "arg00='x'", "arg='x'", "arg0path='/a/'", "arg0path='/a/b'", "arg0path='/'", "arg0path='x'", "arg0namespace='a.b'", "arg0namespace='a'",
                "arg0has='one'", "arg0has='three'", "arg1has='x'", "arg0hasx='x'", "type='signal',interface='a.b',member='One',path='/a',arg0='x'", "member='One',type='signal'", " type='signal' , member='One'",
                "member='One',member='One'", "member='One',member='Two'", "member='One',", ",member='One'", "member='One", "member=One'", "member='O'n'e'", "member='One\\''", "member=", "member=''", "member",
                "foo='x'", "eavesdrop='true'", "eavesdrop='x'", "arg0=x", "arg0='\\'", "arg0='a,b'", "arg0=a,b", "arg0=''", "path='x'", "interface='x'", "sender='x'", "destination=''", "member='a.b'", "path_namespace='x'",
                "arg0namespace='x..y'", "arg0namespace='/x'", "type='signal',type='error'", "=", "='x'", "'", "member = 'One'",
        };
        sd_bus *server, *bus;
        sd_bus_slot *s[ELEMENTS(l) + 1] = {};
        pair_open(&server, &bus);
        OK(sd_bus_start(server));
        OK(sd_bus_start(bus));
        pair_settle(server, bus);
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                int r = sd_bus_add_match(bus, &s[i], l[i], matched, l[i]);
                printf("%s: %d %d\n", l[i], r, s[i] != NULL);
        }
        R(sd_bus_add_match(bus, NULL, "type='signal'", matched, "floating"));
        R(sd_bus_add_match(bus, NULL, "type='signal'", NULL, "without a callback"));
        R(sd_bus_add_match(bus, NULL, NULL, matched, NULL));
        R(sd_bus_add_match(NULL, NULL, "type='signal'", matched, NULL));
        R(sd_bus_add_match_async(bus, &s[ELEMENTS(l)], "member='One'", matched, installed, "async"));
        R(sd_bus_add_match_async(bus, NULL, "member='One'", matched, NULL, "async, floating"));
        R(sd_bus_add_match_async(bus, NULL, "x", matched, NULL, NULL));
        R(sd_bus_match_signal(bus, NULL, "a.b", "/a", "a.b", "One", matched, "match_signal"));
        R(sd_bus_match_signal(bus, NULL, NULL, NULL, NULL, NULL, matched, "match_signal for all"));
        R(sd_bus_match_signal(bus, NULL, "x", "/a", "a.b", "One", matched, NULL));
        R(sd_bus_match_signal(bus, NULL, "a.b", "x", "a.b", "One", matched, NULL));
        R(sd_bus_match_signal(bus, NULL, "a.b", "/x", "x", "One", matched, NULL));
        R(sd_bus_match_signal(bus, NULL, "a.b", "/x", "a.b", "a.b", matched, NULL));
        R(sd_bus_match_signal(NULL, NULL, "a.b", "/x", "a.b", "a", matched, NULL));
        R(sd_bus_match_signal_async(bus, NULL, "a.b", "/a", "a.b", "One", matched, installed, "match_signal_async"));
        R(sd_bus_match_signal_async(bus, NULL, "a.b", "/x", "a.b", "a.b", matched, installed, NULL));
        pair_settle(server, bus);

        static const struct { const char *sender, *destination, *path, *interface, *member, *types, *a, *b; } signals[] = {
                { "a.b", NULL, "/a", "a.b", "One", "ss", "x", "y" }, { ":1.5", "x.y", "/a/b", "a.c", "Two", "ss", "a.b", "" }, { NULL, ":1.7", "/", "a.b", "One", "oo", "/a/b", "/" }, { "a.b", NULL, "/ab", "a.b", "One", "s", "a.b.c", NULL },
                { "a.b", NULL, "/a/b/c", "a.b", "One", "s", "/a/", NULL }, { "a.b", NULL, "/a/b/c/d", "a.b", "One", "s", "ab", NULL }, { "a.b", NULL, "/a", "a.b", "One", "s", "One", NULL }, { "a.b", NULL, "/a", "a.b", "One", "s", "a,b", NULL },
                { "a.b", NULL, "/a", "a.b", "One", "s", "", NULL }, { "a.b", NULL, "/a", "a.b", "One", "sas", "one", (void *) 1 }, { "a.b", NULL, "/a", "a.b", "One", "as", (void *) 1, "x" }, { "a.b", NULL, "/a", "a.b", "One", "as", (void *) 2, "three" }, { "a.b", NULL, "/a", "a.b", "One", "u", (void *) 7, NULL },
                { "a.b", NULL, "/a", "a.b", "One", NULL, NULL, NULL }, { "a.b", NULL, "/a", "a.b", "One", "s", "'", NULL }, { "a.b", NULL, "/a", "a.b", "One", "s", "\\", NULL },
        };
        for (int round = 0; round < 2; round++) {
                for (size_t i = 0; i < ELEMENTS(signals); i++) {
                        sd_bus_message *m = NULL;
                        printf("signal %zu\n", i);
                        OK(sd_bus_message_new_signal(server, &m, signals[i].path, signals[i].interface, signals[i].member));
                        if (signals[i].sender)
                                OK(sd_bus_message_set_sender(m, signals[i].sender));
                        if (signals[i].destination)
                                OK(sd_bus_message_set_destination(m, signals[i].destination));
                        const char *types = signals[i].types;
                        if (types && strcmp(types, "sas") == 0)
                                OK(sd_bus_message_append(m, types, signals[i].a, 1, "x"));
                        else if (types && strcmp(types, "as") == 0)
                                OK(sd_bus_message_append(m, types, (int) (intptr_t) signals[i].a, "one", signals[i].b));
                        else if (types)
                                OK(sd_bus_message_append(m, types, signals[i].a, signals[i].b));
                        OK(sd_bus_send(server, m, NULL));
                        sd_bus_message_unref(m);
                        pair_settle(server, bus);
                }
                /* Every second one goes away. */
                for (size_t i = 0; i < ELEMENTS(s); i += 2)
                        s[i] = sd_bus_slot_unref(s[i]);
        }

        /* A program without a bus does not see what is not for it, but calls and errors can be matched as well. */
        R(sd_bus_call_method_async(server, NULL, "x.y", "/a", "a.b", "One", NULL, NULL, "s", "x"));
        pair_settle(server, bus);

        /* Rules with random errors. */
        uint64_t state = 88172645463325252;
        for (int i = 0; i < 20000; i++) {
                static const char *const good[] = { "type='signal',sender='a.b',interface='a.b',member='One',path='/a'", "path_namespace='/a',arg0='x',arg12path='/a/'", "arg0namespace='a.b',arg1has='x',eavesdrop='true',destination=':1.5'" };
                char rule[128];
                strcpy(rule, good[i % 3]);
                for (int k = i % 4; k >= 0; k--) {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        rule[(state >> 8) % strlen(rule)] = "',=\\ .:/arg01taOy_x"[(state >> 32) % 19];
                }
                sd_bus_slot *slot = NULL;
                int r = sd_bus_add_match(bus, &slot, rule, matched, NULL);
                printf("%d %s\n", r, rule);
                sd_bus_slot_unref(slot);
        }
        for (size_t i = 0; i < ELEMENTS(s); i++)
                sd_bus_slot_unref(s[i]);
        sd_bus_flush_close_unref(server);
        sd_bus_flush_close_unref(bus);
}

/* Callbacks of filters and matches that change them */

static sd_bus_slot *filters[8];
static int which;

static int filter(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        int me = (int) (intptr_t) userdata;
        sd_bus *bus = sd_bus_message_get_bus(m);
        const char *s;
        printf("filter %d: %s", me, N(sd_bus_message_get_member(m)));
        /* Each one reads the message from the begin. */
        if (sd_bus_message_has_signature(m, "s") && sd_bus_message_read(m, "s", &s) > 0)
                printf(" %s", s);
        printf("\n");
        if (me != 2)
                return 0;
        switch (which) {
        case 0: filters[2] = sd_bus_slot_unref(filters[2]); break;
        case 1: filters[1] = sd_bus_slot_unref(filters[1]); break;
        case 2: filters[3] = sd_bus_slot_unref(filters[3]); break;
        case 3: if (!filters[4]) OK(sd_bus_add_filter(bus, &filters[4], filter, (void *) 4)); break;
        case 4: return 1;
        case 5: return -EIO;
        case 6: return sd_bus_error_set(error, "my.Error", "from a filter");
        case 7: if (!filters[5]) OK(sd_bus_add_match(bus, &filters[5], "type='signal'", filter, (void *) 5)); break;
        case 8: sd_bus_close(bus); break;
        }
        return 0;
}

static void changing(void) {
        for (int match = 0; match < 2; match++)
                for (which = 0; which < 9; which++) {
                        sd_bus *server, *bus;
                        pair_open(&server, &bus);
                        OK(sd_bus_start(server));
                        OK(sd_bus_start(bus));
                        pair_settle(server, bus);
                        printf("changing %d %d\n", match, which);
                        for (int i = 1; i < 4; i++)
                                if (match)
                                        OK(sd_bus_add_match(bus, &filters[i], "type='signal'", filter, (void *) (intptr_t) i));
                                else
                                        OK(sd_bus_add_filter(bus, &filters[i], filter, (void *) (intptr_t) i));
                        for (int i = 0; i < 2; i++) {
                                R(sd_bus_emit_signal(server, "/", "a.b", "C", "s", "text"));
                                R(sd_bus_call_method_async(server, NULL, NULL, "/", "a.b", "Call", reply, "a call", "s", "text"));
                                pair_settle(server, bus);
                        }
                        for (size_t i = 0; i < ELEMENTS(filters); i++)
                                filters[i] = sd_bus_slot_unref(filters[i]);
                        sd_bus_flush_close_unref(server);
                        sd_bus_flush_close_unref(bus);
                }
}

/* Setters and getters */

static void state(sd_bus *b) {
        const char *s = "untouched";
        uint64_t u = 42;
        pid_t tid;
        int r = sd_bus_get_description(b, &s);
        printf("description %d %s", r, N(s));
        s = "untouched";
        r = sd_bus_get_address(b, &s);
        printf(" address %d %s", r, N(s));
        s = "untouched";
        r = sd_bus_get_scope(b, &s);
        printf(" scope %d %s", r, N(s));
        s = "untouched";
        r = sd_bus_get_sender(b, &s);
        printf(" sender %d %s", r, N(s));
        r = sd_bus_get_creds_mask(b, &u);
        printf(" mask %d %" PRIu64, r, u);
        r = sd_bus_get_method_call_timeout(b, &u);
        printf(" timeout %d %" PRIu64 "\n", r, u);
        printf("client %d server %d anonymous %d trusted %d monitor %d interactive %d exit %d close %d watch %d connected %d open %d ready %d tid %d events %d timeout %d fd %d\n",
               sd_bus_is_bus_client(b), sd_bus_is_server(b), sd_bus_is_anonymous(b), sd_bus_is_trusted(b), sd_bus_is_monitor(b), sd_bus_get_allow_interactive_authorization(b),
               sd_bus_get_exit_on_disconnect(b), sd_bus_get_close_on_exit(b), sd_bus_get_watch_bind(b), sd_bus_get_connected_signal(b), sd_bus_is_open(b), sd_bus_is_ready(b),
               sd_bus_get_tid(b, &tid), sd_bus_get_events(b), sd_bus_get_timeout(b, &u), sd_bus_get_fd(b) >= 0 ? 0 : sd_bus_get_fd(b));
}

static void set(sd_bus *b, int x) {
        R(sd_bus_set_bus_client(b, x));
        R(sd_bus_set_server(b, x, ID));
        R(sd_bus_set_server(b, 0, ID));
        R(sd_bus_set_server(b, 0, SD_ID128_NULL));
        R(sd_bus_set_anonymous(b, x));
        R(sd_bus_set_trusted(b, x));
        R(sd_bus_set_monitor(b, x));
        R(sd_bus_set_allow_interactive_authorization(b, x));
        R(sd_bus_set_exit_on_disconnect(b, x));
        R(sd_bus_set_close_on_exit(b, x));
        R(sd_bus_set_watch_bind(b, x));
        R(sd_bus_set_connected_signal(b, x));
        R(sd_bus_set_sender(b, "a.sender"));
        R(sd_bus_set_sender(b, "x"));
        R(sd_bus_set_sender(b, x ? "b.sender" : NULL));
        R(sd_bus_set_description(b, x ? "described" : NULL));
        R(sd_bus_set_method_call_timeout(b, x));
        R(sd_bus_negotiate_fds(b, x));
        R(sd_bus_negotiate_timestamp(b, x));
        R(sd_bus_negotiate_creds(b, x, SD_BUS_CREDS_PID | SD_BUS_CREDS_COMM));
        R(sd_bus_negotiate_creds(b, x, UINT64_MAX));
        R(sd_bus_set_address(b, "unix:path=/x"));
        R(sd_bus_set_address(b, NULL));
        R(sd_bus_set_exec(b, "/x", NULL));
        R(sd_bus_set_exec(b, NULL, NULL));
        R(sd_bus_set_fd(b, -1, 0));
        R(sd_bus_set_fd(b, 0, -1));
}

static void setters(void) {
        sd_bus *b, *server;
        R(sd_bus_new(NULL));
        OK(sd_bus_new(&b));
        state(b);
        set(b, 1);
        state(b);
        set(b, 5);
        state(b);
        set(b, 0);
        state(b);
        R(sd_bus_get_events(b));
        R(sd_bus_process(b, NULL));
        R(sd_bus_wait(b, 0));
        R(sd_bus_flush(b));
        R(sd_bus_try_close(b));
        R(sd_bus_can_send(b, 'h'));
        sd_id128_t id;
        R(sd_bus_get_bus_id(b, &id));
        uint64_t u;
        R(sd_bus_get_n_queued_read(b, &u));
        R(sd_bus_get_n_queued_write(b, &u));
        const char *s;
        R(sd_bus_get_unique_name(b, &s));
        sd_bus_close(b);
        state(b);
        sd_bus *same = sd_bus_ref(b);
        printf("%d %p %p\n", same == b, (void *) sd_bus_unref(b), (void *) sd_bus_unref(same));

        pair_open(&server, &b);
        OK(sd_bus_start(server));
        OK(sd_bus_start(b));
        state(b);
        state(server);
        pair_settle(server, b);
        state(b);
        state(server);
        set(b, 1);
        state(b);
        R(sd_bus_start(b));
        R(sd_bus_get_bus_id(b, &id));
        printf("%s\n", SD_ID128_TO_STRING(id));
        R(sd_bus_get_bus_id(b, NULL));
        R(sd_bus_get_unique_name(b, &s));
        R(sd_bus_can_send(b, 's'));
        R(sd_bus_can_send(b, 'h'));
        R(sd_bus_can_send(b, 'Q'));
        /* The sender that was set is in messages that do not have one. */
        OK(sd_bus_emit_signal(b, "/", "a.b", "C", NULL));
        sd_bus_message *m = NULL;
        while (sd_bus_process(server, &m) > 0 && !m);
        puts(N(sd_bus_message_get_sender(m)));
        sd_bus_message_unref(m);
        R(sd_bus_try_close(b));
        R(sd_bus_wait(b, 1000));
        R(sd_bus_flush(b));
        sd_bus_close_unref(server);
        sd_bus_close_unref(b);

        /* Starting without anything on the other side. */
        static const char *const l[] = {
                "", ";", "unix", "unix:", "unix:path=/nonexistent/bus", "unix:path=x", "unix:path=/tmp/%zz", "unix:path=/nonexistent/%62us", "unix:abstract=oxidized-nothing", "unix:abstract=a,path=/b", "unix:foo=bar", "unix:path=/x,path=/y",
                "unix:path=/nonexistent;unix:abstract=oxidized-nothing", "unix:path=/nonexistent,guid=00112233445566778899aabbccddeeff", "unix:path=/nonexistent,guid=zz", "foo:bar=x", "foo:bar=x;unix:path=/nonexistent", "unix:path=/nonexistent;",
                "tcp:", "tcp:host=127.0.0.1", "tcp:port=1", "tcp:host=127.0.0.1,port=1,family=x", "unixexec:", "unixexec:argv1=x", "unixexec:path=/x,argv2=a", "unixexec:path=/x,argv99999=a", "x-machine-unix:", "x-machine-unix:machine=a/b", "x-machine-unix:pid=x", "x-machine-unix:pid=0", "kernel:path=/x",
        };
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                OK(sd_bus_new(&b));
                R(sd_bus_set_address(b, l[i]));
                int r = sd_bus_start(b);
                printf("%s: %d\n", l[i], r);
                R(sd_bus_is_open(b));
                R(sd_bus_start(b));
                sd_bus_unref(b);
        }

}

/* A program that is the server. */
static void programs(void) {
        sd_bus *b;
        const char *s;
        char *argv[] = { "sh", "-c", "read x; printf 'DATA\\r\\nOK 00112233445566778899aabbccddeeff\\r\\nERROR\\r\\n'; exec cat >/dev/null", NULL };
        OK(sd_bus_new(&b));
        R(sd_bus_set_exec(b, "sh", argv));
        R(sd_bus_get_address(b, &s));
        R(sd_bus_start(b));
        OK(sd_bus_close_unref(b) != NULL);
        OK(sd_bus_new(&b));
        R(sd_bus_set_exec(b, "/bin/sh", argv));
        R(sd_bus_get_address(b, &s));
        R(sd_bus_start(b));
        int r = 0;
        while (sd_bus_is_ready(b) == 0 && r >= 0)
                r = sd_bus_process(b, NULL) ?: sd_bus_wait(b, UINT64_MAX);
        printf("%d\n", r < 0 ? r : 0);
        R(sd_bus_is_ready(b));
        state(b);
        sd_bus_flush_close_unref(b);

        /* The address with characters that have to be escaped, and arguments. */
        OK(sd_bus_new(&b));
        R(sd_bus_set_address(b, "unixexec:path=/bin/sh,argv0=sh,argv1=-c,argv2=read%20x%3b%20printf%20%27DATA%5cr%5cnOK%2000112233445566778899aabbccddeeff%5cr%5cnERROR%5cr%5cn%27%3b%20exec%20cat%20%3e/dev/null"));
        R(sd_bus_start(b));
        r = 0;
        while (sd_bus_is_ready(b) == 0 && r >= 0)
                r = sd_bus_process(b, NULL) ?: sd_bus_wait(b, UINT64_MAX);
        R(sd_bus_is_ready(b));
        sd_bus_flush_close_unref(b);
}

/* Queues */

static void queues(void) {
        sd_bus *server, *b;
        uint64_t u;
        sd_bus_message *m = NULL;
        pair_open(&server, &b);
        OK(sd_bus_start(server));
        /* Before the connection is ready everything waits. */
        OK(sd_bus_start(b));
        for (int i = 0; i < 3; i++)
                R(sd_bus_emit_signal(b, "/", "a.b", "Early", "i", i));
        R(sd_bus_get_n_queued_write(b, &u));
        printf("%" PRIu64 "\n", u);
        pair_settle(server, b);
        R(sd_bus_get_n_queued_write(b, &u));
        printf("%" PRIu64 "\n", u);

        /* More than fits into the socket. */
        static char big[100000];
        memset(big, 'x', sizeof big - 1);
        for (int i = 0; i < 300; i++)
                OK(sd_bus_emit_signal(b, "/", "a.b", "Big", "s", big));
        R(sd_bus_get_n_queued_write(b, &u));
        printf("waiting %d\n", u > 0);
        R(sd_bus_try_close(b));
        R(sd_bus_get_events(b));
        for (int n = 0; n < 300;) {
                OK(sd_bus_process(b, NULL));
                OK(sd_bus_process(server, &m));
                if (m) {
                        const char *s;
                        OK(sd_bus_message_read(m, "s", &s));
                        if (strcmp(s, big) != 0)
                                puts("different");
                        n++;
                }
                m = sd_bus_message_unref(m);
        }
        R(sd_bus_get_n_queued_write(b, &u));
        printf("waiting %d\n", u > 0);

        /* Messages that were put back */
        for (int i = 0; i < 3; i++)
                OK(sd_bus_emit_signal(server, "/", "a.b", "Queued", "i", i));
        while (sd_bus_process(b, &m) > 0 && !m);
        printf("%s\n", sd_bus_message_get_member(m));
        R(sd_bus_enqueue_for_read(b, m));
        R(sd_bus_get_n_queued_read(b, &u));
        printf("%" PRIu64 "\n", u);
        R(sd_bus_enqueue_for_read(b, NULL));
        R(sd_bus_enqueue_for_read(NULL, m));
        m = sd_bus_message_unref(m);
        for (int r; (r = sd_bus_process(b, &m)) != 0 || m;) {
                int i;
                if (!m)
                        continue;
                R(sd_bus_message_rewind(m, 1));
                R(sd_bus_message_read(m, "i", &i));
                printf("queued %d\n", i);
                m = sd_bus_message_unref(m);
        }
        R(sd_bus_process_priority(b, 0, NULL));
        R(sd_bus_flush(b));

        /* A call that nobody handles gets an error, and one that the caller took does not. */
        OK(sd_bus_call_method_async(server, NULL, NULL, "/", "a.b", "C", reply, "taken", NULL));
        while (sd_bus_process(b, &m) > 0 && !m);
        printf("%s\n", sd_bus_message_get_member(m));
        m = sd_bus_message_unref(m);
        OK(sd_bus_call_method_async(server, NULL, NULL, "/", "a.b", "C", reply, "unhandled", NULL));
        pair_settle(server, b);
        sd_bus_flush_close_unref(b);
        pair_settle(server, server);
        sd_bus_flush_close_unref(server);
}

/* An event loop */

static int leave(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        sd_event *e = sd_bus_get_event(sd_bus_message_get_bus(m));
        reply(m, userdata, error);
        R(sd_event_exit(e, 7));
        return 0;
}

static int on_exit_(sd_event_source *s, void *userdata) {
        printf("exit handler, open %d\n", sd_bus_is_open(userdata));
        return 0;
}

static void event_loop(void) {
        sd_event *e = NULL, *other = NULL;
        sd_bus *server, *b;
        OK(sd_event_new(&e));
        OK(sd_event_new(&other));
        for (int mode = 0; mode < 5; mode++) {
                printf("mode %d\n", mode);
                pair_open(&server, &b);
                OK(sd_bus_start(server));
                R(sd_bus_attach_event(server, e, 5));
                R(sd_bus_attach_event(server, e, 5));
                R(sd_bus_attach_event(server, other, 5));
                R(sd_bus_attach_event(b, e, 0));
                printf("%d %d\n", sd_bus_get_event(server) == e, sd_bus_get_event(b) == e);
                OK(sd_bus_start(b));
                if (mode == 0) {
                        /* Everything at once, with one that has a timeout. */
                        OK(sd_bus_add_object(server, NULL, "/ignored", matched, "nobody replies here"));
                        R(sd_bus_call_method_async(b, NULL, NULL, "/x", "org.freedesktop.DBus.Peer", "Ping", reply, "ping", NULL));
                        R(sd_bus_call_method_async(b, NULL, NULL, "/x", "org.freedesktop.DBus.Peer", "GetMachineId", leave, "machine id", NULL));
                        R(sd_event_loop(e));
                } else if (mode < 3) {
                        /* The other side goes away, with and without the end of the loop. */
                        OK(sd_bus_set_exit_on_disconnect(b, mode == 1));
                        OK(sd_bus_call_method_async(b, NULL, NULL, "/x", "org.freedesktop.DBus.Peer", "Ping", reply, "ping", NULL));
                        for (replies = 0; replies == 0;)
                                OK(sd_event_run(e, UINT64_MAX));
                        sd_bus_close(server);
                        for (int i = 0, r = 1; r > 0 && i < 20; i++) {
                                r = sd_event_run(e, 0);
                                if (r <= 0 || sd_event_get_state(e) == SD_EVENT_FINISHED)
                                        break;
                        }
                        R(sd_event_get_state(e));
                } else {
                        /* The end of the loop closes the connection, or not. */
                        sd_event_source *s = NULL;
                        OK(sd_bus_set_close_on_exit(b, mode == 3));
                        OK(sd_event_add_exit(e, &s, on_exit_, b));
                        OK(sd_event_source_set_priority(s, 100));
                        OK(sd_event_exit(e, 0));
                        R(sd_event_loop(e));
                        sd_event_source_disable_unref(s);
                }
                R(sd_bus_is_open(b));
                R(sd_bus_detach_event(server));
                R(sd_bus_detach_event(server));
                printf("%p\n", (void *) sd_bus_get_event(server));
                R(sd_bus_attach_event(server, other, 5));
                sd_bus_flush_close_unref(server);
                sd_bus_flush_close_unref(b);
                e = sd_event_unref(e);
                OK(sd_event_new(&e));
        }
        /* The default event loop, and one that ends while the connection is still there. */
        pair_open(&server, &b);
        R(sd_bus_attach_event(server, NULL, 0));
        sd_event *d = NULL;
        OK(sd_event_default(&d));
        printf("%d\n", sd_bus_get_event(server) == d);
        sd_event_unref(d);
        R(sd_bus_attach_event(NULL, e, 0));
        R(sd_bus_detach_event(NULL));
        sd_bus_flush_close_unref(server);
        sd_bus_flush_close_unref(b);
        printf("%p\n", (void *) sd_event_unref(e));
        sd_event_unref(other);
}

/* Without a server, over a socket somebody listens on: the event loop has to notice the connection, and sd_bus_set_watch_bind() the name. */
static void listening(void) {
        char dir[] = "/tmp/oxidized-bus-XXXXXX", address[128];
        struct { sa_family_t family; char path[108]; } sa = { AF_UNIX };
        if (!mkdtemp(dir))
                abort();
        snprintf(sa.path, sizeof sa.path, "%s/bus", dir);
        snprintf(address, sizeof address, "unix:path=%s", sa.path);
        for (int late = 0; late < 2; late++) {
                sd_bus *b, *server;
                int l = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
                if (!late && (bind(l, (void *) &sa, sizeof sa) < 0 || listen(l, 5) < 0))
                        abort();
                OK(sd_bus_new(&b));
                OK(sd_bus_set_address(b, address));
                OK(sd_bus_set_watch_bind(b, late));
                OK(sd_bus_set_connected_signal(b, 1));
                OK(sd_bus_add_match(b, NULL, "type='signal'", incoming, "connected"));
                R(sd_bus_start(b));
                R(sd_bus_is_open(b));
                R(sd_bus_get_events(b));
                R(settle(b));
                if (late && (bind(l, (void *) &sa, sizeof sa) < 0 || listen(l, 5) < 0))
                        abort();
                R(settle(b));
                OK(sd_bus_new(&server));
                int fd = accept4(l, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
                OK(sd_bus_set_fd(server, fd, fd));
                OK(sd_bus_set_server(server, 1, ID));
                OK(sd_bus_start(server));
                pair_settle(b, server);
                R(sd_bus_is_ready(b));
                R(sd_bus_is_ready(server));
                sd_bus_flush_close_unref(b);
                sd_bus_flush_close_unref(server);
                close(l);
                unlink(sa.path);
        }
        rmdir(dir);
}

/* After fork() */

/* As much of a bus as a client asks for before it is ready. */
static int hello(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        printf("%s\n", sd_bus_message_get_member(m));
        return sd_bus_message_is_method_call(m, "org.freedesktop.DBus", "Hello") ? sd_bus_reply_method_return(m, "s", ":1.7") : 0;
}

static void forked(void) {
        sd_bus *server, *b;
        sd_bus_slot *slot = NULL;
        sd_bus_message *m = NULL, *call = NULL, *n = NULL;
        sd_bus_track *t = NULL;
        sd_bus_creds *c = NULL;
        const char *s;
        uint64_t u;
        sd_id128_t id;
        pair_open(&server, &b);
        OK(sd_bus_set_bus_client(b, 1));
        OK(sd_bus_add_object(server, NULL, "/org/freedesktop/DBus", hello, NULL));
        OK(sd_bus_start(server));
        OK(sd_bus_start(b));
        pair_settle(server, b);
        OK(sd_bus_get_unique_name(b, &s));
        puts(s);
        OK(sd_bus_add_filter(b, &slot, incoming, "x"));
        OK(sd_bus_track_new(b, &t, NULL, NULL));
        OK(sd_bus_call_method_async(server, NULL, NULL, "/", "a.b", "C", NULL, NULL, "s", "x"));
        while (sd_bus_process(b, &call) > 0 && !call);
        OK(sd_bus_message_new_signal(b, &m, "/", "a.b", "C"));
        fflush(stdout);
        if (fork() == 0) {
                state(b);
                set(b, 1);
                R(sd_bus_start(b));
                R(sd_bus_get_bus_id(b, &id));
                R(sd_bus_can_send(b, 'h'));
                R(sd_bus_get_unique_name(b, &s));
                R(sd_bus_get_n_queued_read(b, &u));
                R(sd_bus_get_n_queued_write(b, &u));
                R(sd_bus_try_close(b));
                R(sd_bus_process(b, NULL));
                R(sd_bus_wait(b, 0));
                R(sd_bus_flush(b));
                R(sd_bus_pending_method_calls(b));
                R(sd_bus_send(b, m, NULL));
                R(sd_bus_send_to(b, m, "a.b", NULL));
                R(sd_bus_message_send(m));
                R(sd_bus_enqueue_for_read(b, m));
                R(sd_bus_call(b, m, 0, NULL, NULL));
                R(sd_bus_call_async(b, NULL, m, NULL, NULL, 0));
                R(sd_bus_call_method(b, "a.b", "/", "a.b", "C", NULL, NULL, NULL));
                R(sd_bus_call_method_async(b, NULL, "a.b", "/", "a.b", "C", NULL, NULL, NULL));
                R(sd_bus_get_property(b, "a.b", "/", "a.b", "C", NULL, &n, "s"));
                R(sd_bus_get_property_trivial(b, "a.b", "/", "a.b", "C", NULL, 'u', &u));
                R(sd_bus_get_property_string(b, "a.b", "/", "a.b", "C", NULL, (char **) &s));
                R(sd_bus_get_property_strv(b, "a.b", "/", "a.b", "C", NULL, (char ***) &s));
                R(sd_bus_set_property(b, "a.b", "/", "a.b", "C", NULL, "s", "x"));
                R(sd_bus_emit_signal(b, "/", "a.b", "C", NULL));
                R(sd_bus_emit_signal_to(b, "a.b", "/", "a.b", "C", NULL));
                R(sd_bus_emit_properties_changed(b, "/", "a.b", "C", NULL));
                R(sd_bus_emit_object_added(b, "/"));
                R(sd_bus_emit_object_removed(b, "/"));
                R(sd_bus_emit_interfaces_added(b, "/", "a.b", NULL));
                R(sd_bus_emit_interfaces_removed(b, "/", "a.b", NULL));
                R(sd_bus_add_filter(b, NULL, incoming, NULL));
                R(sd_bus_add_match(b, NULL, "", incoming, NULL));
                R(sd_bus_add_match_async(b, NULL, "", incoming, NULL, NULL));
                R(sd_bus_match_signal(b, NULL, NULL, NULL, NULL, NULL, incoming, NULL));
                R(sd_bus_add_object(b, NULL, "/", incoming, NULL));
                R(sd_bus_add_fallback(b, NULL, "/", incoming, NULL));
                R(sd_bus_add_object_vtable(b, NULL, "/", "a.b", texts, NULL));
                R(sd_bus_add_fallback_vtable(b, NULL, "/", "a.b", texts, NULL, NULL));
                R(sd_bus_add_object_manager(b, NULL, "/"));
                R(sd_bus_request_name(b, "a.b", 0));
                R(sd_bus_request_name_async(b, NULL, "a.b", 0, NULL, NULL));
                R(sd_bus_release_name(b, "a.b"));
                R(sd_bus_release_name_async(b, NULL, "a.b", NULL, NULL));
                R(sd_bus_list_names(b, (char ***) &s, NULL));
                R(sd_bus_get_name_creds(b, "a.b", 1, &c));
                R(sd_bus_get_owner_creds(b, 1, &c));
                R(sd_bus_get_name_machine_id(b, "a.b", &id));
                /* Not sd_bus_track_new(): in C it works, and then crashes in sd_bus_track_unref(). */
                R(sd_bus_attach_event(b, NULL, 0));
                R(sd_bus_detach_event(b));
                R(sd_bus_message_new(b, &n, 1));
                R(sd_bus_message_new_signal(b, &n, "/", "a.b", "C"));
                R(sd_bus_message_new_method_call(b, &n, "a.b", "/", "a.b", "C"));
                R(sd_bus_message_new_method_return(call, &n));
                R(sd_bus_reply_method_return(call, NULL));
                R(sd_bus_reply_method_errno(call, 5, NULL));
                R(sd_bus_reply_method_errorf(call, "a.b", "x"));
                R(sd_bus_query_sender_creds(call, SD_BUS_CREDS_UID, &c));
                R(sd_bus_query_sender_privilege(call, -1));
                R(sd_bus_message_append(m, "s", "x"));
                R(sd_bus_message_seal(m, 1, 0));
                R(sd_bus_message_read(call, "s", &s));
                puts(s);
                /* The objects of the parent can be freed here, without any effect on the parent. */
                sd_bus_slot_unref(slot);
                sd_bus_track_unref(t);
                sd_bus_message_unref(m);
                sd_bus_message_unref(call);
                printf("%p\n", (void *) sd_bus_flush_close_unref(b));
                fflush(stdout);
                _exit(0);
        }
        int status = 0;
        wait(&status);
        printf("the child: status %d, signal %d\n", WEXITSTATUS(status), WIFSIGNALED(status) ? WTERMSIG(status) : 0);
        R(sd_bus_is_open(b));
        OK(sd_bus_reply_method_return(call, "s", "fine"));
        pair_settle(server, b);
        sd_bus_slot_unref(slot);
        sd_bus_track_unref(t);
        sd_bus_message_unref(m);
        sd_bus_message_unref(call);
        sd_bus_flush_close_unref(b);
        sd_bus_flush_close_unref(server);
}

static void nulls(void) {
        uint64_t u;
        const char *s;
        sd_id128_t id;
        sd_bus_destroy_t callback;
        pid_t tid;
        state(NULL);
        set(NULL, 1);
        R(sd_bus_get_tid(NULL, &tid));
        R(sd_bus_get_bus_id(NULL, &id));
        R(sd_bus_get_unique_name(NULL, &s));
        R(sd_bus_get_n_queued_read(NULL, &u));
        R(sd_bus_get_n_queued_write(NULL, &u));
        R(sd_bus_can_send(NULL, 's'));
        R(sd_bus_start(NULL));
        R(sd_bus_try_close(NULL));
        sd_bus_close(NULL);
        R(sd_bus_flush(NULL));
        R(sd_bus_wait(NULL, 0));
        R(sd_bus_process(NULL, NULL));
        R(sd_bus_process_priority(NULL, 0, NULL));
        R(sd_bus_pending_method_calls(NULL));
        R(sd_bus_add_filter(NULL, NULL, incoming, NULL));
        R(sd_bus_emit_signal(NULL, "/", "a.b", "C", NULL));
        R(sd_bus_emit_signal_to(NULL, "a.b", "/", "a.b", "C", NULL));
        R(sd_bus_slot_get_description(NULL, &s));
        R(sd_bus_slot_set_description(NULL, "x"));
        R(sd_bus_slot_get_floating(NULL));
        R(sd_bus_slot_set_floating(NULL, 1));
        R(sd_bus_slot_get_destroy_callback(NULL, &callback));
        R(sd_bus_slot_set_destroy_callback(NULL, destroyed));
        R(sd_bus_reply_method_return(NULL, NULL));
        R(sd_bus_reply_method_error(NULL, NULL));
        R(sd_bus_reply_method_errorf(NULL, "a.b", "x"));
        R(sd_bus_reply_method_errno(NULL, 5, NULL));
        R(sd_bus_reply_method_errnof(NULL, 5, "x"));
        R(sd_bus_query_sender_creds(NULL, 0, NULL));
        R(sd_bus_query_sender_privilege(NULL, 0));
        printf("%p %p %p %p %p %p %p %p %p %p %p %p %p %p\n", (void *) sd_bus_ref(NULL), (void *) sd_bus_unref(NULL), (void *) sd_bus_close_unref(NULL), (void *) sd_bus_flush_close_unref(NULL),
               (void *) sd_bus_get_event(NULL), (void *) sd_bus_get_current_message(NULL), (void *) sd_bus_get_current_slot(NULL), sd_bus_get_current_userdata(NULL), (void *) sd_bus_slot_ref(NULL),
               (void *) sd_bus_slot_unref(NULL), (void *) sd_bus_slot_get_bus(NULL), sd_bus_slot_get_userdata(NULL), sd_bus_slot_set_userdata(NULL, NULL), (void *) sd_bus_slot_get_current_message(NULL));
        sd_bus_default_flush_close();
}

int main(int argc, char **argv) {
        begin();
        if (argc > 2)
                return serve(atoi(argv[2]));
        sync_calls(argv[0]);
        async_calls(argv[0]);
        if (getenv("PEER_LIBRARIES"))
                return 0;
        matches();
        changing();
        setters();
        /* valgrind cannot wait for them with a pidfd. */
        if (!getenv("WITHOUT_PROGRAMS"))
                programs();
        queues();
        event_loop();
        listening();
        forked();
        nulls();
        return 0;
}
