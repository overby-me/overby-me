/* bus-objects.c: objects of sd-bus.h, with a server and a client of the same library in one process: vtables of both formats, fallbacks,
 * enumerators, object managers, all signals about them, and callbacks that change the objects while they are called. */
#include "bus-util.h"

static sd_bus *server, *client;

/* Processes both sides and prints each message that the client gets. */
static void run(void) {
        for (int idle = 0; idle < 2;) {
                int r = settle(server);
                sd_bus_message *m = NULL;
                int q = sd_bus_process(client, &m);
                if (m) {
                        uint8_t type;
                        const sd_bus_error *e = sd_bus_message_get_error(m);
                        sd_bus_message_get_type(m, &type);
                        printf("<- type %d %s %s.%s %s %s: %s\n", type, N(sd_bus_message_get_path(m)), N(sd_bus_message_get_interface(m)), N(sd_bus_message_get_member(m)),
                               sd_bus_message_get_signature(m, 1), e ? e->name : "", e ? N(e->message) : "");
                        const char *s;
                        if (sd_bus_message_has_signature(m, "s") && sd_bus_message_read(m, "s", &s) > 0)
                                printf("%s\n", s);
                        else
                                walk(m, 1);
                        sd_bus_message_unref(m);
                }
                if (r < 0 || q < 0)
                        printf("server %d client %d\n", r, q);
                idle = r > 0 || q > 0 ? 0 : idle + 1;
        }
}

static void call(const char *path, const char *interface, const char *member, const char *types, ...) {
        sd_bus_message *m = NULL;
        uint64_t cookie;
        printf("-> %s %s.%s\n", path, N(interface), member);
        OK(sd_bus_message_new_method_call(client, &m, "a.b", path, interface, member));
        if (types) {
                va_list ap;
                va_start(ap, types);
                OK(sd_bus_message_appendv(m, types, ap));
                va_end(ap);
        }
        OK(sd_bus_send(client, m, &cookie));
        sd_bus_message_unref(m);
        run();
}

static void get(const char *path, const char *interface, const char *name) { call(path, "org.freedesktop.DBus.Properties", "Get", "ss", interface, name); }
static void get_all(const char *path, const char *interface) { call(path, "org.freedesktop.DBus.Properties", "GetAll", "s", interface); }
static void introspect(const char *path) { call(path, "org.freedesktop.DBus.Introspectable", "Introspect", NULL); }
static void managed(const char *path) { call(path, "org.freedesktop.DBus.ObjectManager", "GetManagedObjects", NULL); }

typedef struct Data {
        uint8_t y; int b; int16_t n; uint16_t q; int32_t i; uint32_t u; int64_t x; uint64_t t; double d;
        char *s, *o, *g, **as;
        int h;
        int calls;
} Data;

static void destroyed(void *userdata) { printf("destroyed %s\n", (char *) userdata); }

static void current(sd_bus_message *m, void *userdata) {
        sd_bus *bus = sd_bus_message_get_bus(m);
        sd_bus_slot *slot = sd_bus_get_current_slot(bus);
        printf("current: message %d slot %d handler %d userdata %d; of the slot %d %d %d\n", sd_bus_get_current_message(bus) == m, slot != NULL, sd_bus_get_current_handler(bus) != NULL,
               sd_bus_get_current_userdata(bus) == userdata, sd_bus_slot_get_current_message(slot) == m, sd_bus_slot_get_current_handler(slot) == sd_bus_get_current_handler(bus),
               sd_bus_slot_get_current_userdata(slot) == userdata);
}

static int method(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        Data *d = userdata;
        printf("method %s, call %d, privilege %d %d\n", sd_bus_message_get_member(m), ++d->calls, sd_bus_query_sender_privilege(m, -1), sd_bus_query_sender_privilege(m, 5));
        current(m, userdata);
        return sd_bus_reply_method_return(m, sd_bus_message_get_signature(m, 1)[0] ? "s" : NULL, "result");
}

static int echo(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        sd_bus_message *reply = NULL;
        printf("echo with userdata %d\n", userdata != NULL);
        OK(sd_bus_message_new_method_return(m, &reply));
        R(sd_bus_message_copy(reply, m, 1));
        int r = sd_bus_send(NULL, reply, NULL);
        sd_bus_message_unref(reply);
        return r;
}

static int offset(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        return sd_bus_reply_method_return(m, "t", (uint64_t) (uintptr_t) userdata);
}

static int at(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        return sd_bus_reply_method_return(m, "i", *(int *) userdata);
}

static int fails(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        int how;
        OK(sd_bus_message_read(m, "i", &how));
        switch (how) {
        case 0: return -ENOENT;
        case 1: return sd_bus_error_set(error, "my.Error", "and its text");
        case 2: sd_bus_error_set(error, "my.Error", "and its text"); return 0;
        case 3: sd_bus_error_set(error, "my.Error", NULL); return 1;
        case 4: return sd_bus_error_set_errnof(error, EBUSY, "busy: %m");
        case 5: return sd_bus_reply_method_errorf(m, "my.Other", "%d %s", 5, "five");
        case 6: return sd_bus_reply_method_errno(m, -EIO, NULL);
        case 7: return sd_bus_reply_method_errnof(m, EIO, "io %s", "x");
        case 8: return 0; /* No reply from here, so somebody else may handle it. */
        case 9: return 1; /* None at all. */
        case 10: return sd_bus_reply_method_return(m, "s", "the wrong signature");
        case 11: return sd_bus_reply_method_error(m, &SD_BUS_ERROR_MAKE_CONST("my.Const", "c"));
        case 12: return sd_bus_reply_method_error(m, NULL);
        case 13: R(sd_bus_reply_method_return(m, "i", 1)); return -EIO; /* Two replies. */
        case 14: return sd_bus_reply_method_errno(m, -EIO, &SD_BUS_ERROR_MAKE_CONST("my.Const", "c"));
        }
        return -EINVAL;
}

static int get_property(sd_bus *bus, const char *path, const char *interface, const char *property, sd_bus_message *reply, void *userdata, sd_bus_error *error) {
        printf("get %s %s %s, current slot %d\n", path, interface, property, sd_bus_get_current_slot(bus) != NULL);
        if (strcmp(property, "Fails") == 0)
                return -EBUSY;
        if (strcmp(property, "FailsToo") == 0) {
                sd_bus_error_set(error, "my.Error", "in a property");
                return 1;
        }
        return sd_bus_message_append(reply, "(su)", property, 5);
}

static int set_property(sd_bus *bus, const char *path, const char *interface, const char *property, sd_bus_message *value, void *userdata, sd_bus_error *error) {
        const char *s;
        uint32_t u;
        R(sd_bus_message_read(value, "(su)", &s, &u));
        printf("set %s %s %s to %s %u\n", path, interface, property, s, u);
        return u == 0 ? sd_bus_error_set(error, "my.Error", "not zero") : 1;
}

static const sd_bus_vtable vtable[] = {
        SD_BUS_VTABLE_START(0),
        SD_BUS_METHOD("Method", "s", "s", method, SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_METHOD("Privileged", NULL, NULL, method, 0),
        SD_BUS_METHOD("Capability", "", "", method, SD_BUS_VTABLE_CAPABILITY(3)),
        SD_BUS_METHOD_WITH_NAMES("Echo", "sa{sv}", SD_BUS_PARAM(text) SD_BUS_PARAM(options), "sa{sv}", SD_BUS_PARAM(same) SD_BUS_PARAM(again), echo, SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_DEPRECATED),
        SD_BUS_METHOD_WITH_ARGS("Args", SD_BUS_ARGS("s", in1, "u", in2), SD_BUS_RESULT("b", out1), NULL + 0 ? method : method, SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_METHOD_NO_REPLY),
        SD_BUS_METHOD("Nothing", NULL, NULL, NULL, SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_METHOD("Hidden", NULL, NULL, NULL, SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_HIDDEN),
        SD_BUS_METHOD("Sensitive", "s", "s", method, SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_SENSITIVE),
        SD_BUS_METHOD_WITH_OFFSET("At", NULL, "i", at, offsetof(Data, i), SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_METHOD_WITH_OFFSET("Absolute", NULL, "t", offset, 4711, SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_ABSOLUTE_OFFSET),
        SD_BUS_METHOD("Fails", "i", "i", fails, SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_PROPERTY("Y", "y", NULL, offsetof(Data, y), 0),
        SD_BUS_PROPERTY("B", "b", NULL, offsetof(Data, b), SD_BUS_VTABLE_PROPERTY_CONST),
        SD_BUS_PROPERTY("N", "n", NULL, offsetof(Data, n), SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE),
        SD_BUS_PROPERTY("Q", "q", NULL, offsetof(Data, q), SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION),
        SD_BUS_WRITABLE_PROPERTY("I", "i", NULL, NULL, offsetof(Data, i), SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE | SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_WRITABLE_PROPERTY("U", "u", NULL, NULL, offsetof(Data, u), 0),
        SD_BUS_PROPERTY("X", "x", NULL, offsetof(Data, x), SD_BUS_VTABLE_HIDDEN),
        SD_BUS_PROPERTY("T", "t", NULL, offsetof(Data, t), SD_BUS_VTABLE_PROPERTY_EXPLICIT),
        SD_BUS_PROPERTY("D", "d", NULL, offsetof(Data, d), SD_BUS_VTABLE_DEPRECATED),
        SD_BUS_WRITABLE_PROPERTY("S", "s", NULL, NULL, offsetof(Data, s), SD_BUS_VTABLE_UNPRIVILEGED | SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION),
        SD_BUS_WRITABLE_PROPERTY("O", "o", NULL, NULL, offsetof(Data, o), SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_WRITABLE_PROPERTY("G", "g", NULL, NULL, offsetof(Data, g), SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_PROPERTY("As", "as", NULL, offsetof(Data, as), 0),
        SD_BUS_PROPERTY("H", "h", NULL, offsetof(Data, h), SD_BUS_VTABLE_PROPERTY_EXPLICIT),
        SD_BUS_WRITABLE_PROPERTY("Struct", "(su)", get_property, set_property, 0, SD_BUS_VTABLE_UNPRIVILEGED),
        SD_BUS_PROPERTY("Fails", "s", get_property, 0, SD_BUS_VTABLE_PROPERTY_EXPLICIT),
        SD_BUS_PROPERTY("FailsToo", "s", get_property, 0, SD_BUS_VTABLE_PROPERTY_EXPLICIT),
        SD_BUS_SIGNAL("Signal", "s", 0),
        SD_BUS_SIGNAL_WITH_NAMES("Named", "sa{sv}", SD_BUS_PARAM(one) SD_BUS_PARAM(two), SD_BUS_VTABLE_DEPRECATED),
        SD_BUS_SIGNAL_WITH_ARGS("WithArgs", SD_BUS_ARGS("ay", bytes, "(ss)", pair), 0),
        SD_BUS_SIGNAL("HiddenSignal", NULL, SD_BUS_VTABLE_HIDDEN),
        SD_BUS_VTABLE_END,
};

/* The rest of the interface, and one more. */
static const sd_bus_vtable second[] = {
        SD_BUS_VTABLE_START(SD_BUS_VTABLE_CAPABILITY(1)),
        SD_BUS_METHOD("Second", NULL, NULL, method, 0),
        SD_BUS_PROPERTY("SecondI", "i", NULL, offsetof(Data, i), SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE),
        SD_BUS_VTABLE_END,
};
static const sd_bus_vtable hidden[] = { SD_BUS_VTABLE_START(SD_BUS_VTABLE_HIDDEN | SD_BUS_VTABLE_DEPRECATED), SD_BUS_PROPERTY("I", "i", NULL, offsetof(Data, i), 0), SD_BUS_VTABLE_END };
static const sd_bus_vtable deprecated[] = { SD_BUS_VTABLE_START(SD_BUS_VTABLE_DEPRECATED | SD_BUS_VTABLE_SENSITIVE), SD_BUS_PROPERTY("I", "i", NULL, offsetof(Data, i), 0), SD_BUS_VTABLE_END };
static const sd_bus_vtable small[] = { SD_BUS_VTABLE_START(0), SD_BUS_PROPERTY("I", "i", NULL, offsetof(Data, i), SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE), SD_BUS_METHOD_WITH_OFFSET("At", NULL, "i", at, offsetof(Data, i), 0), SD_BUS_VTABLE_END };

/* What programs had before version 242. */
struct sd_bus_vtable_221 {
        __extension__ uint8_t type:8;
        __extension__ uint64_t flags:56;
        union {
                struct { size_t element_size; } start;
                struct { const char *member, *signature, *result; sd_bus_message_handler_t handler; size_t offset; } method;
                struct { const char *member, *signature; } signal;
                struct { const char *member, *signature; sd_bus_property_get_t get; sd_bus_property_set_t set; size_t offset; } property;
        } x;
};
static const struct sd_bus_vtable_221 old[] = {
        { .type = _SD_BUS_VTABLE_START, .flags = 0, .x.start.element_size = sizeof(struct sd_bus_vtable_221) },
        { .type = _SD_BUS_VTABLE_METHOD, .flags = SD_BUS_VTABLE_UNPRIVILEGED, .x.method = { "Old", "ss", "s", method, 0 } },
        { .type = _SD_BUS_VTABLE_PROPERTY, .flags = 0, .x.property = { "I", "i", NULL, NULL, offsetof(Data, i) } },
        { .type = _SD_BUS_VTABLE_SIGNAL, .flags = 0, .x.signal = { "OldSignal", "s" } },
        { .type = _SD_BUS_VTABLE_END },
};

static Data data;
static void reset(void) {
        static char *as[] = { "one", "two", NULL };
        free(data.s);
        free(data.o);
        free(data.g);
        data = (Data) { 1, 1, -2, 3, -4, 5, -6, 7, 8.5, strdup("text"), strdup("/path"), strdup("a{sv}"), as, 0, 0 };
}

static int find(sd_bus *bus, const char *path, const char *interface, void *userdata, void **ret, sd_bus_error *error) {
        printf("find %s %s %d %d\n", path, interface, userdata == &data, sd_bus_get_current_userdata(bus) == userdata);
        if (strstr(path, "missing"))
                return 0;
        if (strstr(path, "error"))
                return -ESRCH;
        if (strstr(path, "set")) {
                sd_bus_error_set(error, "my.Error", "in find");
                return 0;
        }
        *ret = userdata;
        return 1;
}

static int enumerator(sd_bus *bus, const char *prefix, void *userdata, char ***ret, sd_bus_error *error) {
        printf("enumerate %s %s\n", prefix, (char *) userdata);
        if (strcmp(userdata, "error") == 0)
                return -EIO;
        if (strcmp(userdata, "nothing") == 0)
                return 0;
        char **l = calloc(8, sizeof(char *));
        l[0] = strdup("/fallback/z");
        l[1] = strdup("/fallback/a");
        l[2] = strdup("/fallback/a");
        l[3] = strdup("/elsewhere");
        l[4] = strdup("/fallback/a/b");
        if (strcmp(userdata, "invalid") == 0)
                l[5] = strdup("not a path");
        *ret = l;
        return 1;
}

static int any(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        printf("handler %s for %s %s\n", (char *) userdata, sd_bus_message_get_path(m), sd_bus_message_get_member(m));
        return 0;
}

static void open_pair(void) {
        pair_open(&server, &client);
        OK(sd_bus_start(server));
        OK(sd_bus_start(client));
        pair_settle(server, client);
}

static void close_pair(void) {
        printf("close\n");
        server = sd_bus_flush_close_unref(server);
        client = sd_bus_flush_close_unref(client);
        printf("%p %p\n", (void *) server, (void *) client);
}

static void vtables(void) {
        sd_bus_slot *a = NULL, *b = NULL, *c = NULL;
        open_pair();
        reset();
        call("/", "a.b", "C", NULL);
        R(sd_bus_add_object_vtable(server, &a, "/obj", "an.Interface", vtable, &data));
        R(sd_bus_add_object_vtable(server, &b, "/obj", "an.Interface", vtable, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/obj", "another.Interface", small, &data));
        R(sd_bus_add_object_vtable(server, &c, "/obj", "an.Interface", second, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/obj", "hidden.Interface", hidden, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/obj", "deprecated.Interface", deprecated, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/obj", "old.Interface", (const sd_bus_vtable *) old, &data));
        R(sd_bus_add_fallback_vtable(server, NULL, "/obj", "a.b", small, find, &data));
        OK(sd_bus_slot_set_destroy_callback(a, destroyed));
        sd_bus_slot_set_userdata(a, &data);
        introspect("/obj");
        introspect("/");
        introspect("/obj/child");
        call("/obj", "an.Interface", "Method", "s", "x");
        call("/obj", "an.Interface", "Method", "u", 5);
        call("/obj", "an.Interface", "Privileged", NULL);
        call("/obj", "an.Interface", "Capability", NULL);
        call("/obj", "an.Interface", "Echo", "sa{sv}", "x", 2, "a", "u", 5, "b", "as", 2, "c", "d");
        call("/obj", "an.Interface", "Nothing", NULL);
        call("/obj", "an.Interface", "Hidden", NULL);
        call("/obj", "an.Interface", "Sensitive", "s", "x");
        call("/obj", "an.Interface", "At", NULL);
        call("/obj", "an.Interface", "Absolute", NULL);
        call("/obj", "an.Interface", "Second", NULL);
        call("/obj", "an.Interface", "Unknown", NULL);
        call("/obj", "unknown.Interface", "Unknown", NULL);
        call("/obj", NULL, "Method", "s", "x");
        call("/obj", "another.Interface", "At", NULL);
        call("/obj", "old.Interface", "Old", "ss", "x", "y");
        call("/", "an.Interface", "Method", "s", "x");
        call("/obj/x", "an.Interface", "Method", "s", "x");
        for (int i = 0; i < 16; i++)
                call("/obj", "an.Interface", "Fails", "i", i);
        for (size_t i = 0; i < ELEMENTS(vtable); i++)
                if (vtable[i].type == 'P' || vtable[i].type == 'W')
                        get("/obj", "an.Interface", vtable[i].x.property.member);
        get("/obj", "an.Interface", "Unknown");
        get("/obj", "an.Interface", "Method");
        get("/obj", "", "I");
        get("/obj", "deprecated.Interface", "I");
        get_all("/obj", "an.Interface");
        get_all("/obj", "");
        get_all("/obj", "hidden.Interface");
        get_all("/obj", "unknown.Interface");
        get_all("/obj", "org.freedesktop.DBus.Peer");
        get_all("/", "an.Interface");
        call("/obj", "org.freedesktop.DBus.Properties", "GetAll", "u", 5);
        call("/obj", "org.freedesktop.DBus.Properties", "Get", "s", "x");
        call("/obj", "org.freedesktop.DBus.Properties", "Other", "s", "x");
        call("/obj", "org.freedesktop.DBus.Introspectable", "Introspect", "s", "x");
        call("/obj", "org.freedesktop.DBus.Peer", "Ping", NULL);
        call("/no/such/object", "org.freedesktop.DBus.Peer", "Ping", NULL);
        call("/obj", "org.freedesktop.DBus.Peer", "Other", NULL);
        managed("/obj");

#define SET(name, ...) call("/obj", "org.freedesktop.DBus.Properties", "Set", "ssv", "an.Interface", name, __VA_ARGS__)
        SET("I", "i", 77);
        SET("U", "u", 78);
        SET("S", "s", "new");
        SET("O", "o", "/new");
        SET("G", "g", "as");
        SET("Struct", "(su)", "x", 5);
        SET("Struct", "(su)", "x", 0);
        SET("I", "u", 77);
        SET("Y", "y", 77);
        SET("Unknown", "y", 77);
        call("/obj", "org.freedesktop.DBus.Properties", "Set", "sss", "an.Interface", "I", "x");
        call("/obj", "org.freedesktop.DBus.Properties", "Set", "ss", "an.Interface", "I");
        printf("%d %u %s %s %s\n", data.i, data.u, data.s, data.o, data.g);

        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "N", NULL));
        run();
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "N", "I", "SecondI", NULL));
        run();
        R(sd_bus_emit_properties_changed_strv(server, "/obj", "an.Interface", NULL));
        run();
        /* Upstream's library has a failed assertion if a property that is only invalidated is named and the interface has two vtables. */
        c = sd_bus_slot_unref(c);
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "N", "Q", "I", "S", NULL));
        run();
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "S", NULL));
        run();
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "Y", NULL));
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "Unknown", NULL));
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", "in valid", NULL));
        R(sd_bus_emit_properties_changed(server, "/obj", "an.Interface", NULL));
        R(sd_bus_emit_properties_changed(server, "/obj", "no.Interface", "I", NULL));
        R(sd_bus_emit_properties_changed(server, "/nothing", "an.Interface", "I", NULL));
        R(sd_bus_emit_properties_changed(server, "/obj", "x", "I", NULL));
        R(sd_bus_emit_properties_changed(server, "x", "an.Interface", "I", NULL));
        R(sd_bus_emit_properties_changed(NULL, "/obj", "an.Interface", "I", NULL));
        R(sd_bus_emit_properties_changed_strv(server, "/obj", "an.Interface", NULL));
        run();
        char *names[] = { "I", NULL }, *none[] = { NULL };
        R(sd_bus_emit_properties_changed_strv(server, "/obj", "another.Interface", names));
        R(sd_bus_emit_properties_changed_strv(server, "/obj", "another.Interface", none));
        run();
        R(sd_bus_emit_object_added(server, "/obj"));
        R(sd_bus_emit_object_removed(server, "/obj"));
        R(sd_bus_emit_interfaces_added(server, "/obj", "an.Interface", NULL));
        R(sd_bus_emit_interfaces_removed(server, "/obj", "an.Interface", NULL));

        R(sd_bus_add_object_vtable(server, NULL, "/obj", "an.Interface", second, &data));
        a = sd_bus_slot_unref(a);
        call("/obj", "an.Interface", "Method", "s", "x");
        call("/obj", "an.Interface", "Second", NULL);
        get_all("/obj", "an.Interface");
        introspect("/obj");
        close_pair();
}

static void invalid_vtables(void) {
        open_pair();
#define TRY(...) do { static const sd_bus_vtable v[] = { SD_BUS_VTABLE_START(0), __VA_ARGS__, SD_BUS_VTABLE_END }; printf("%s: %d\n", #__VA_ARGS__, sd_bus_add_object_vtable(server, NULL, "/x", "a.b", v, NULL)); } while (0)
        TRY(SD_BUS_METHOD("In valid", NULL, NULL, method, 0));
        TRY(SD_BUS_METHOD(NULL, NULL, NULL, method, 0));
        TRY(SD_BUS_METHOD("M", "(", NULL, method, 0));
        TRY(SD_BUS_METHOD("M", NULL, "{ss}", method, 0));
        TRY(SD_BUS_METHOD("M", "s", NULL, NULL, 0));
        TRY(SD_BUS_METHOD("M", NULL, NULL, NULL, SD_BUS_VTABLE_PROPERTY_CONST));
        TRY(SD_BUS_METHOD("Twice", NULL, NULL, NULL, 0), SD_BUS_METHOD("Twice", NULL, NULL, NULL, 0));
        TRY(SD_BUS_METHOD_WITH_NAMES("M", "ss", SD_BUS_PARAM(one), NULL, , method, 0));
        TRY(SD_BUS_METHOD_WITH_NAMES("M", "s", SD_BUS_PARAM(one) SD_BUS_PARAM(two), NULL, , method, 0));
        TRY(SD_BUS_METHOD_WITH_NAMES("M", "s", SD_BUS_PARAM(o-ne), NULL, , method, 0));
        TRY(SD_BUS_METHOD_WITH_NAMES("M", "s", SD_BUS_PARAM(one), "s", , method, 0));
        TRY(SD_BUS_PROPERTY("P", "s", NULL, 0, SD_BUS_VTABLE_UNPRIVILEGED));
        TRY(SD_BUS_PROPERTY("P", "ss", get_property, 0, 0));
        TRY(SD_BUS_PROPERTY("P", "(ss)", NULL, 0, 0));
        TRY(SD_BUS_PROPERTY("P", "s", NULL, 0, SD_BUS_VTABLE_METHOD_NO_REPLY));
        TRY(SD_BUS_PROPERTY("P", "s", NULL, 0, SD_BUS_VTABLE_PROPERTY_CONST | SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE));
        TRY(SD_BUS_PROPERTY("P", "s", NULL, 0, SD_BUS_VTABLE_PROPERTY_EXPLICIT | SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE));
        TRY(SD_BUS_PROPERTY("P.Q", "s", NULL, 0, 0));
        TRY(SD_BUS_WRITABLE_PROPERTY("P", "s", NULL, NULL, 0, SD_BUS_VTABLE_PROPERTY_CONST));
        TRY(SD_BUS_WRITABLE_PROPERTY("P", "as", NULL, NULL, 0, 0));
        TRY(SD_BUS_WRITABLE_PROPERTY("P", "as", NULL, set_property, 0, 0), SD_BUS_SIGNAL("P", "?", 0));
        TRY(SD_BUS_SIGNAL("S", "s", SD_BUS_VTABLE_UNPRIVILEGED));
        TRY(SD_BUS_SIGNAL_WITH_NAMES("S", "ss", SD_BUS_PARAM(one), 0));
        TRY(SD_BUS_VTABLE_START(0));
        static const sd_bus_vtable none[] = { SD_BUS_VTABLE_END };
        static const struct sd_bus_vtable_221 size[] = { { .type = _SD_BUS_VTABLE_START, .x.start.element_size = 40 }, { .type = _SD_BUS_VTABLE_END } };
        sd_bus_slot *slot = NULL;
        R(sd_bus_add_object_vtable(server, &slot, "/x", "a.b", none, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "a.b", (const sd_bus_vtable *) size, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "a.b", NULL, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "ab", small, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "x", "a.b", small, NULL));
        R(sd_bus_add_object_vtable(NULL, &slot, "/x", "a.b", small, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "org.freedesktop.DBus.Peer", small, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "org.freedesktop.DBus.Properties", small, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "org.freedesktop.DBus.Introspectable", small, NULL));
        R(sd_bus_add_object_vtable(server, &slot, "/x", "org.freedesktop.DBus.ObjectManager", small, NULL));
        printf("%p\n", (void *) slot);
        R(sd_bus_add_object(server, &slot, "x", any, NULL));
        R(sd_bus_add_object(server, &slot, "/x", NULL, NULL));
        R(sd_bus_add_object(NULL, &slot, "/x", any, NULL));
        R(sd_bus_add_fallback(server, &slot, "x", any, NULL));
        R(sd_bus_add_node_enumerator(server, &slot, "x", enumerator, NULL));
        R(sd_bus_add_node_enumerator(server, &slot, "/x", NULL, NULL));
        R(sd_bus_add_object_manager(server, &slot, "x"));
        R(sd_bus_add_object_manager(NULL, &slot, "/x"));
        /* None of them left anything behind. */
        call("/x", "org.freedesktop.DBus.Introspectable", "Introspect", NULL);
        close_pair();
}

static void trees(void) {
        sd_bus_slot *manager = NULL, *slot = NULL;
        open_pair();
        reset();
        R(sd_bus_add_object_manager(server, &manager, "/fallback"));
        R(sd_bus_slot_set_destroy_callback(manager, destroyed));
        printf("%p\n", sd_bus_slot_set_userdata(manager, "the manager"));
        R(sd_bus_add_fallback_vtable(server, NULL, "/fallback", "a.Fallback", small, find, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/fallback", "a.Object", small, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/fallback/obj/deep", "a.Object", small, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/fallback/obj", "a.Object", small, &data));
        R(sd_bus_add_object_vtable(server, NULL, "/fallback/obj", "a.Fallback", small, &data));
        R(sd_bus_add_fallback_vtable(server, NULL, "/", "a.Root", small, NULL, &data));
        R(sd_bus_add_node_enumerator(server, NULL, "/fallback", enumerator, "one"));
        R(sd_bus_add_node_enumerator(server, NULL, "/fallback", enumerator, "nothing"));
        R(sd_bus_add_fallback(server, NULL, "/fallback", any, "fallback"));
        R(sd_bus_add_fallback(server, NULL, "/", any, "root"));
        R(sd_bus_add_object(server, NULL, "/fallback/obj", any, "object"));
        R(sd_bus_add_object(server, NULL, "/fallback/obj", any, "object, added last"));
        static const char *const l[] = { "/", "/fallback", "/fallback/obj", "/fallback/obj/deep", "/fallback/a", "/fallback/a/b", "/fallback/missing", "/fallback/error", "/fallback/set", "/other" };
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                call(l[i], "a.Fallback", "At", NULL);
                call(l[i], "a.Object", "At", NULL);
                call(l[i], "a.Root", "At", NULL);
                get(l[i], "a.Fallback", "I");
                get_all(l[i], "");
                introspect(l[i]);
                managed(l[i]);
                R(sd_bus_emit_properties_changed(server, l[i], "a.Fallback", "I", NULL));
                R(sd_bus_emit_properties_changed_strv(server, l[i], "a.Root", NULL));
                R(sd_bus_emit_object_added(server, l[i]));
                R(sd_bus_emit_object_removed(server, l[i]));
                R(sd_bus_emit_interfaces_added(server, l[i], "a.Fallback", "a.Root", NULL));
                R(sd_bus_emit_interfaces_added(server, l[i], "a.Unknown", NULL));
                R(sd_bus_emit_interfaces_added(server, l[i], "x", NULL));
                R(sd_bus_emit_interfaces_added(server, l[i], NULL));
                R(sd_bus_emit_interfaces_removed(server, l[i], "a.Fallback", "a.Unknown", NULL));
                run();
        }
        char *names[] = { "a.Fallback", NULL }, *none[] = { NULL };
        R(sd_bus_emit_interfaces_added_strv(server, "/fallback/a", names));
        R(sd_bus_emit_interfaces_removed_strv(server, "/fallback/a", names));
        R(sd_bus_emit_interfaces_added_strv(server, "/fallback/a", none));
        R(sd_bus_emit_interfaces_added_strv(server, "/fallback/a", NULL));
        R(sd_bus_emit_interfaces_removed_strv(server, "/fallback/a", none));
        R(sd_bus_emit_object_added(server, "x"));
        R(sd_bus_emit_object_added(NULL, "/x"));
        run();
        R(sd_bus_add_node_enumerator(server, &slot, "/fallback", enumerator, "invalid"));
        introspect("/fallback");
        managed("/fallback");
        slot = sd_bus_slot_unref(slot);
        R(sd_bus_add_node_enumerator(server, &slot, "/fallback", enumerator, "error"));
        introspect("/fallback");
        slot = sd_bus_slot_unref(slot);
        manager = sd_bus_slot_unref(manager);
        managed("/fallback");
        R(sd_bus_emit_object_added(server, "/fallback/a"));
        close_pair();
}

/* Callbacks that change what is registered. */

static sd_bus_slot *slots[8];
static int step;

static int changes(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        int which = (int) (intptr_t) userdata;
        printf("changes %d, step %d\n", which, step);
        switch (step++) {
        case 0: slots[which] = sd_bus_slot_unref(slots[which]); return 0;
        case 1: slots[1] = sd_bus_slot_unref(slots[1]); return 0;
        case 2: slots[2] = sd_bus_slot_unref(slots[2]); slots[3] = sd_bus_slot_unref(slots[3]); return 0;
        case 3: R(sd_bus_add_object(server, &slots[4], "/c", changes, (void *) 4)); return 0;
        case 4: R(sd_bus_add_object_vtable(server, &slots[5], "/c", "a.b", small, &data)); return 0;
        }
        return 0;
}

static int find_and_change(sd_bus *bus, const char *path, const char *interface, void *userdata, void **ret, sd_bus_error *error) {
        printf("find_and_change %s step %d\n", path, step);
        *ret = &data;
        if (step++ == 0) {
                slots[1] = sd_bus_slot_unref(slots[1]);
                slots[2] = sd_bus_slot_unref(slots[2]);
                OK(sd_bus_add_object_vtable(bus, &slots[2], "/new", "a.New", small, &data));
        } else if (step == 3)
                slots[0] = sd_bus_slot_unref(slots[0]);
        return 1;
}

static int get_and_change(sd_bus *bus, const char *path, const char *interface, const char *property, sd_bus_message *reply, void *userdata, sd_bus_error *error) {
        printf("get_and_change %s step %d\n", property, step);
        if (step++ == 0)
                slots[1] = sd_bus_slot_unref(slots[1]);
        return sd_bus_message_append(reply, "i", step);
}

static const sd_bus_vtable changing[] = {
        SD_BUS_VTABLE_START(0),
        SD_BUS_PROPERTY("A", "i", get_and_change, 0, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE),
        SD_BUS_PROPERTY("B", "i", get_and_change, 0, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE),
        SD_BUS_VTABLE_END,
};

static int forget_self(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        /* The slot of this method itself, and all that belongs to it. */
        printf("forget_self\n");
        slots[0] = sd_bus_slot_unref(slots[0]);
        return sd_bus_reply_method_return(m, "s", "gone");
}
static const sd_bus_vtable forgetting[] = { SD_BUS_VTABLE_START(0), SD_BUS_METHOD("Forget", NULL, "s", forget_self, 0), SD_BUS_VTABLE_END };

static int close_bus(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        printf("close_bus\n");
        sd_bus_reply_method_return(m, NULL);
        sd_bus_close(sd_bus_message_get_bus(m));
        return 1;
}
static int unref_bus(sd_bus_message *m, void *userdata, sd_bus_error *error) {
        printf("unref_bus\n");
        server = sd_bus_unref(server);
        return sd_bus_reply_method_return(m, NULL);
}

static void changing_callbacks(void) {
        open_pair();
        reset();
        for (step = 0; step < 6;) {
                int before = step;
                for (int i = 0; i < 4; i++) {
                        slots[i] = sd_bus_slot_unref(slots[i]);
                        OK(sd_bus_add_object(server, &slots[i], "/c", changes, (void *) (intptr_t) i));
                        OK(sd_bus_slot_set_destroy_callback(slots[i], destroyed));
                        sd_bus_slot_set_destroy_callback(slots[i], NULL);
                }
                call("/c", "a.b", "C", NULL);
                call("/c", "a.b", "At", NULL);
                printf("%d steps\n", step - before);
        }
        for (size_t i = 0; i < ELEMENTS(slots); i++)
                slots[i] = sd_bus_slot_unref(slots[i]);
        introspect("/c");

        for (int what = 0; what < 6; what++) {
                step = 0;
                OK(sd_bus_add_fallback_vtable(server, &slots[0], "/f", "a.F", small, find_and_change, NULL));
                OK(sd_bus_add_fallback_vtable(server, &slots[1], "/f", "a.G", small, find_and_change, NULL));
                switch (what) {
                case 0: call("/f/x", "a.G", "At", NULL); break;
                case 1: introspect("/f/x"); break;
                case 2: get("/f/x", "a.F", "I"); break;
                case 3: get_all("/f/x", ""); break;
                case 4: R(sd_bus_emit_properties_changed(server, "/f/x", "a.F", "I", NULL)); run(); break;
                case 5: call("/f/x", "a.H", "I", NULL); break;
                }
                for (int i = 0; i < 2; i++)
                        slots[i] = sd_bus_slot_unref(slots[i]);
                introspect("/");
        }

        slots[2] = sd_bus_slot_unref(slots[2]);

        OK(sd_bus_add_object_manager(server, NULL, "/"));
        for (int what = 0; what < 7; what++) {
                step = 0;
                OK(sd_bus_add_object_vtable(server, &slots[0], "/p", "a.P", changing, NULL));
                OK(sd_bus_add_object_vtable(server, &slots[1], "/p", "a.Q", small, &data));
                switch (what) {
                case 0: get("/p", "a.P", "A"); break;
                case 1: get_all("/p", "a.P"); break;
                case 2: managed("/"); break;
                case 3: R(sd_bus_emit_object_added(server, "/p")); run(); break;
                case 4: R(sd_bus_emit_properties_changed(server, "/p", "a.P", "A", "B", NULL)); run(); break;
                case 5: R(sd_bus_emit_interfaces_added(server, "/p", "a.P", NULL)); run(); break;
                case 6: R(sd_bus_emit_object_removed(server, "/p")); run(); break;
                }
                for (int i = 0; i < 2; i++)
                        slots[i] = sd_bus_slot_unref(slots[i]);
        }

        OK(sd_bus_add_object_vtable(server, &slots[0], "/g", "a.G", forgetting, NULL));
        call("/g", "a.G", "Forget", NULL);
        call("/g", "a.G", "Forget", NULL);

        OK(sd_bus_add_object(server, NULL, "/close", close_bus, NULL));
        call("/close", "a.b", "C", NULL);
        printf("open %d\n", sd_bus_is_open(server));
        close_pair();

        open_pair();
        OK(sd_bus_add_object(server, NULL, "/unref", unref_bus, NULL));
        sd_bus_message *m = NULL;
        OK(sd_bus_message_new_method_call(client, &m, "a.b", "/unref", "a.b", "C"));
        OK(sd_bus_send(client, m, NULL));
        sd_bus_message_unref(m);
        /* That was the last reference, so it is gone when this returns. */
        while (server)
                R(sd_bus_process(server, NULL));
        R(settle(client));
        client = sd_bus_close_unref(client);
}

/* Over pipes nobody knows who the other side is, and there are no descriptors. */
static void pipes(void) {
        int a[2], b[2];
        if (pipe2(a, O_CLOEXEC | O_NONBLOCK) < 0 || pipe2(b, O_CLOEXEC | O_NONBLOCK) < 0)
                abort();
        OK(sd_bus_new(&server));
        OK(sd_bus_new(&client));
        OK(sd_bus_set_fd(server, a[0], b[1]));
        OK(sd_bus_set_fd(client, b[0], a[1]));
        OK(sd_bus_set_server(server, 1, SD_ID128_MAKE(00, 11, 22, 33, 44, 55, 66, 77, 88, 99, aa, bb, cc, dd, ee, ff)));
        OK(sd_bus_set_anonymous(server, 1));
        OK(sd_bus_set_anonymous(client, 1));
        OK(sd_bus_start(server));
        OK(sd_bus_start(client));
        run();
        R(sd_bus_is_ready(server));
        R(sd_bus_is_ready(client));
        R(sd_bus_get_fd(server));
        R(sd_bus_can_send(client, 'h'));
        reset();
        OK(sd_bus_add_object_vtable(server, NULL, "/obj", "an.Interface", vtable, &data));
        call("/obj", "an.Interface", "Method", "s", "x");
        call("/obj", "an.Interface", "Privileged", NULL);
        SET("U", "u", 78);
        sd_bus_creds *c = NULL;
        R(sd_bus_get_owner_creds(server, SD_BUS_CREDS_PID, &c));
        close_pair();
}

int main(void) {
        begin();
        printf("%u\n", sd_bus_object_vtable_format);
        vtables();
        invalid_vtables();
        trees();
        changing_callbacks();
        pipes();
        return 0;
}
