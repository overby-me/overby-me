/* bus-message.c: names, errors and messages of sd-bus.h, without a bus. Prints every result, and messages as they are on the wire. */
#include "bus-util.h"

#include <sys/eventfd.h>

static void names(void) {
        static const char *const l[] = {
                "", "/", "//", "/a", "/a/", "/a//b", "/a_1/B2", "/a-b", "a", "/\xc3\xa6", "a.b", "a.1b", "1a.b", ".a.b", "a..b", "a.b.", ":1.2", ":a", ":",
                "a-b.c-d", "a_b.c_d", "org.freedesktop.DBus", "org", "Method", "Method_1", "1Method", "Me.thod", "Me-thod", "a.b c", "\xff",
        };
        char big[300];
        for (size_t i = 0; i < ELEMENTS(l); i++)
                printf("%s: %d %d %d %d\n", l[i], sd_bus_interface_name_is_valid(l[i]), sd_bus_service_name_is_valid(l[i]),
                       sd_bus_member_name_is_valid(l[i]), sd_bus_object_path_is_valid(l[i]));
        for (int n = 254; n < 258; n++) {
                memset(big, 'a', n);
                big[n] = 0;
                int m = sd_bus_member_name_is_valid(big);
                big[5] = '.';
                printf("%d: %d %d %d\n", n, m, sd_bus_interface_name_is_valid(big), sd_bus_service_name_is_valid(big));
        }
        char *path = malloc(64 * 1024 + 3);
        for (int n = 64 * 1024 - 1; n < 64 * 1024 + 3; n++) {
                memset(path, 'a', n);
                path[0] = '/';
                path[n] = 0;
                printf("%d: %d\n", n, sd_bus_object_path_is_valid(path));
        }
        free(path);
        R(sd_bus_interface_name_is_valid(NULL));
        R(sd_bus_service_name_is_valid(NULL));
        R(sd_bus_member_name_is_valid(NULL));
        R(sd_bus_object_path_is_valid(NULL));
}

static void encode(const char *prefix, const char *id) {
        char *s = (char *) "untouched", *t = NULL;
        int r = sd_bus_path_encode(prefix, id, &s);
        printf("encode(%s, %s) = %d %s\n", N(prefix), N(id), r, N(s));
        if (r < 0)
                return;
        r = sd_bus_path_decode(s, prefix, &t);
        printf("  back = %d %s\n", r, N(t));
        free(s);
        free(t);
}

static void decode(const char *path, const char *prefix) {
        char *s = (char *) "untouched";
        int r = sd_bus_path_decode(path, prefix, &s);
        printf("decode(%s, %s) = %d %s\n", N(path), N(prefix), r, N(s));
        if (r >= 0)
                free(s);
}

static void paths(void) {
        encode("/foo", "bar");
        encode("/", "bar");
        encode("/foo", "");
        encode("/foo", "1ab.c_d-\xff\xc3\xa6 /");
        encode("/foo", "_");
        encode("foo", "bar");
        encode("/foo/", "bar");
        encode(NULL, "bar");
        encode("/foo", NULL);
        R(sd_bus_path_encode("/foo", "bar", NULL));
        decode("/foo/bar", "/foo");
        decode("/foo/bar/x", "/foo");
        decode("/foo", "/foo");
        decode("/foobar", "/foo");
        decode("/foo", "/");
        decode("/", "/");
        decode("/foo/_", "/foo");
        decode("/foo/_41_4_4g_zz_00x", "/foo");
        decode("foo", "/foo");
        decode("/foo", NULL);
        R(sd_bus_path_decode("/foo", "/foo", NULL));

        char *s, *a, *b, *c;
        static const char *const templates[] = { "/foo/%/%/x%y", "%", "/a%/b", "/foo", "" };
        for (size_t i = 0; i < ELEMENTS(templates); i++) {
                s = (char *) "untouched";
                int r = sd_bus_path_encode_many(&s, templates[i], "o ne", "", "3", NULL);
                printf("encode_many(%s) = %d %s\n", templates[i], r, N(s));
                a = b = c = NULL;
                int q = sd_bus_path_decode_many(s, templates[i], &a, NULL, &c);
                printf("  back = %d %s %s %s\n", q, N(a), N(b), N(c));
                free(a);
                free(c);
                if (r >= 0)
                        free(s);
        }
        s = (char *) "untouched";
        R(sd_bus_path_encode_many(&s, "/%/%", "one", NULL));
        puts(s);
        R(sd_bus_path_encode_many(NULL, "/%/%", "one", "two"));
        R(sd_bus_path_encode_many(&s, NULL, "one", "two"));
        static const char *const pairs[][2] = {
                { "/foo/bar/baz", "/foo/%/baz" }, { "/foo/bar/baz", "/foo/%" }, { "/foo/bar", "/foo/%/baz" }, { "/foo/xbary", "/foo/x%y" }, { "/foo/xy", "/foo/x%y" },
                { "/foo/x", "/foo/x%x" }, { "/foo/bar", "/foo/%%" }, { "/foo/b%", "/foo/%%" }, { "/foo", "/foo" }, { "/foo/", "/foo/%" }, { "", "%" }, { "/a/b", "%/%" }, { "x/y", "%/%" },
        };
        for (size_t i = 0; i < ELEMENTS(pairs); i++) {
                a = b = NULL;
                int r = sd_bus_path_decode_many(pairs[i][0], pairs[i][1], &a, &b);
                printf("decode_many(%s, %s) = %d %s %s\n", pairs[i][0], pairs[i][1], r, N(a), N(b));
                free(a);
                free(b);
        }
        R(sd_bus_path_decode_many(NULL, "/%", &a));
        R(sd_bus_path_decode_many("/a", NULL, &a));
}

static int setfv(sd_bus_error *e, const char *name, const char *format, ...) {
        va_list ap;
        va_start(ap, format);
        int r = sd_bus_error_setfv(e, name, format, ap);
        va_end(ap);
        return r;
}

static int set_errnofv(sd_bus_error *e, int error, const char *format, ...) {
        va_list ap;
        va_start(ap, format);
        int r = sd_bus_error_set_errnofv(e, error, format, ap);
        va_end(ap);
        return r;
}

static void errors(void) {
        static const char *const l[] = {
                SD_BUS_ERROR_FAILED, SD_BUS_ERROR_NO_MEMORY, SD_BUS_ERROR_SERVICE_UNKNOWN, SD_BUS_ERROR_NAME_HAS_NO_OWNER, SD_BUS_ERROR_NO_REPLY, SD_BUS_ERROR_IO_ERROR,
                SD_BUS_ERROR_BAD_ADDRESS, SD_BUS_ERROR_NOT_SUPPORTED, SD_BUS_ERROR_LIMITS_EXCEEDED, SD_BUS_ERROR_ACCESS_DENIED, SD_BUS_ERROR_AUTH_FAILED, SD_BUS_ERROR_NO_SERVER,
                SD_BUS_ERROR_TIMEOUT, SD_BUS_ERROR_NO_NETWORK, SD_BUS_ERROR_ADDRESS_IN_USE, SD_BUS_ERROR_DISCONNECTED, SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_FILE_NOT_FOUND,
                SD_BUS_ERROR_FILE_EXISTS, SD_BUS_ERROR_UNKNOWN_METHOD, SD_BUS_ERROR_UNKNOWN_OBJECT, SD_BUS_ERROR_UNKNOWN_INTERFACE, SD_BUS_ERROR_UNKNOWN_PROPERTY,
                SD_BUS_ERROR_PROPERTY_READ_ONLY, SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN, SD_BUS_ERROR_INVALID_SIGNATURE, SD_BUS_ERROR_INCONSISTENT_MESSAGE, SD_BUS_ERROR_TIMED_OUT,
                SD_BUS_ERROR_MATCH_RULE_NOT_FOUND, SD_BUS_ERROR_MATCH_RULE_INVALID, SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED, SD_BUS_ERROR_INVALID_FILE_CONTENT,
                SD_BUS_ERROR_SELINUX_SECURITY_CONTEXT_UNKNOWN, SD_BUS_ERROR_OBJECT_PATH_IN_USE, "org.freedesktop.systemd1.NoSuchUnit", "org.freedesktop.login1.NoSuchSession",
                "org.freedesktop.resolve1.DnsError.NXDOMAIN", "System.Error.ENOANO", "System.Error.EWOULDBLOCK", "System.Error.", "System.Error.500", "System.Error.x\xff", "foo.bar", "", "\xff",
        };
        for (size_t i = 0; i < ELEMENTS(l); i++) {
                sd_bus_error e = SD_BUS_ERROR_NULL;
                int r = sd_bus_error_set(&e, l[i], NULL);
                printf("%d ", r);
                print_error(l[i], &e);
        }
        for (int i = -140; i <= 140; i++) {
                sd_bus_error e = SD_BUS_ERROR_NULL;
                int r = sd_bus_error_set_errno(&e, i);
                printf("%d = %d, negative is %d ", i, r, sd_bus_error_set_errno(NULL, i));
                print_error("set_errno", &e);
                r = sd_bus_error_set_errnof(&e, i, "%s: %m", "text");
                printf("%d ", r);
                print_error("set_errnof", &e);
        }

        sd_bus_error e = SD_BUS_ERROR_NULL, f = SD_BUS_ERROR_NULL, c = SD_BUS_ERROR_MAKE_CONST("a.b", "const");
        R(sd_bus_error_setf(&e, "foo.bar", "%d %d %d %d %d %d %d %f %f %f %f %f %f %f %f %f %s", 1, 2, 3, 4, 5, 6, 7, .1, .2, .3, .4, .5, .6, .7, .8, .9, "end"));
        R(sd_bus_error_setf(&e, "foo.bar", "again"));
        R(sd_bus_error_set(&e, "foo.bar", "again"));
        R(sd_bus_error_set_const(&e, "foo.bar", "again"));
        R(sd_bus_error_set_errno(&e, 5));
        R(sd_bus_error_set_errnof(&e, 5, "x"));
        R(sd_bus_error_copy(&e, &c));
        R(sd_bus_error_copy(&f, &e));
        printf("copied: %d %d\n", f.name != e.name, f.message != e.message);
        print_error("copy", &f);
        R(sd_bus_error_copy(&f, &c));
        printf("copied: %d %d\n", f.name != c.name, f.message != c.message);
        print_error("copy", &f);
        c._need_free = -1;
        R(sd_bus_error_copy(&f, &c));
        printf("copied: %d %d\n", f.name != c.name, f.message != c.message);
        print_error("copy", &f);
        R(sd_bus_error_copy(NULL, &c));
        R(sd_bus_error_copy(&f, NULL));
        R(sd_bus_error_copy(&f, &f));
        const char *name = e.name;
        R(sd_bus_error_move(&f, &e));
        printf("moved: %d\n", f.name == name);
        print_error("moved", &f);
        print_error("moved from", &e);
        f = SD_BUS_ERROR_MAKE_CONST("a.b", "c");
        R(sd_bus_error_move(&f, &e));
        print_error("moved nothing", &f);
        R(sd_bus_error_move(NULL, &e));
        R(sd_bus_error_set(&e, "x.y", "z"));
        R(sd_bus_error_move(NULL, &e));
        print_error("moved to nowhere", &e);
        R(sd_bus_error_setf(&e, "foo.bar", NULL));
        print_error("without a text", &e);
        R(sd_bus_error_setf(&e, NULL, "x"));
        R(sd_bus_error_set(&e, NULL, "x"));
        R(sd_bus_error_set_const(&e, NULL, "x"));
        R(sd_bus_error_set(NULL, "foo.bar", "x"));
        R(sd_bus_error_setf(NULL, SD_BUS_ERROR_NO_REPLY, "x"));
        R(sd_bus_error_set_const(NULL, SD_BUS_ERROR_NO_REPLY, "x"));
        R(setfv(&e, SD_BUS_ERROR_NO_REPLY, "a\tb\n\xff\xc3\xa6 %d", 7));
        print_error("escaped", &e);
        R(set_errnofv(&e, -EUCLEAN, NULL));
        print_error("no format", &e);
        R(set_errnofv(&e, 0, "x"));
        R(set_errnofv(&e, 99999, "%m"));
        print_error("no errno", &e);
        R(sd_bus_error_set_errnof(&e, ENOENT, "%s", "no file"));
        R(sd_bus_error_has_name(&e, SD_BUS_ERROR_FILE_NOT_FOUND));
        R(sd_bus_error_has_name(&e, "x"));
        R(sd_bus_error_has_name(&e, NULL));
        R(sd_bus_error_has_name(NULL, NULL));
        R(sd_bus_error_has_names(&e, "x", "y", SD_BUS_ERROR_FILE_NOT_FOUND));
        R(sd_bus_error_has_names(&e, "x", "y"));
        R(sd_bus_error_has_names_sentinel(&e, NULL));
        R(sd_bus_error_has_names_sentinel(NULL, "x", NULL));
        print_error("last", &e);
        R(sd_bus_error_has_name(&e, NULL));
        R(sd_bus_error_get_errno(NULL));
        R(sd_bus_error_is_set(NULL));
        sd_bus_error_free(NULL);

        static const sd_bus_error_map map[] = { SD_BUS_ERROR_MAP("my.Error", 77), SD_BUS_ERROR_MAP(SD_BUS_ERROR_NO_REPLY, 78), SD_BUS_ERROR_MAP("System.Error.EIO", 79), SD_BUS_ERROR_MAP_END };
        static const sd_bus_error_map empty[] = { SD_BUS_ERROR_MAP_END }, bad[] = { SD_BUS_ERROR_MAP("x", 0), SD_BUS_ERROR_MAP_END }, worse[] = { SD_BUS_ERROR_MAP(NULL, 5), SD_BUS_ERROR_MAP_END };
        R(sd_bus_error_add_map(map));
        R(sd_bus_error_add_map(map));
        R(sd_bus_error_add_map(empty));
        R(sd_bus_error_add_map(bad));
        R(sd_bus_error_add_map(worse));
        R(sd_bus_error_add_map(NULL));
        R(sd_bus_error_set(NULL, "my.Error", NULL));
        R(sd_bus_error_set(NULL, SD_BUS_ERROR_NO_REPLY, NULL));
        R(sd_bus_error_set(NULL, "System.Error.EIO", NULL));
}

static void finish(Raw *r, sd_bus_message *m, uint64_t cookie) {
        R(sd_bus_message_seal(m, cookie, 0));
        describe(m);
        R(sd_bus_message_rewind(m, 1));
        walk(m, 1);
        R(sd_bus_message_rewind(m, 1));
        fflush(stdout);
        R(sd_bus_message_dump(m, stdout, 0));
        json(m);
        R(sd_bus_send(r->bus, m, NULL));
        raw_print(r, "wire");
}

static int appendv(sd_bus_message *m, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_message_appendv(m, types, ap);
        va_end(ap);
        return r;
}

static int readv_(sd_bus_message *m, const char *types, ...) {
        va_list ap;
        va_start(ap, types);
        int r = sd_bus_message_readv(m, types, ap);
        va_end(ap);
        return r;
}

static void build(Raw *raw) {
        sd_bus *bus = raw->bus;
        sd_bus_message *m = NULL;
        OK(sd_bus_message_new_method_call(bus, &m, "a.service", "/an/object", "an.interface", "Member"));
        describe(m);
        R(sd_bus_message_append(m, "ybnqiuxtdsogh", 1, 2, -3, 4, -5, 6U, INT64_C(-7), UINT64_C(8), .9, "ten", "/eleven", "a{sv}", 0));
        R(sd_bus_message_append(m, "as", 0));
        R(sd_bus_message_append(m, "as", 3, "a", "bc", ""));
        R(sd_bus_message_append(m, "ddddddddddtttttttttt", .1, .2, .3, .4, .5, .6, .7, .8, .9, 1., UINT64_C(1), UINT64_C(2), UINT64_C(3), UINT64_C(4), UINT64_C(5), UINT64_C(6), UINT64_C(7), UINT64_C(8), UINT64_C(9), UINT64_C(10)));
        R(sd_bus_message_append(m, "a{sv}", 3, "one", "s", "string", "two", "au", 2, 3, 4, "three", "(yv)", 5, "a{yb}", 1, 6, 7));
        R(sd_bus_message_append(m, "(ii(ss)a(yx))v", 1, 2, "x", "y", 2, 3, INT64_C(4), 5, INT64_C(6), "v", "d", 1e300));
        R(appendv(m, "aai", 2, 3, 1, 2, 3, 0));
        R(sd_bus_message_append(m, "s", NULL));
        R(sd_bus_message_append(m, "g", NULL));
        R(sd_bus_message_append(m, "", 0));
        R(sd_bus_message_append(m, "s", "\xc3\xa6\xe2\x82\xac"));
        finish(raw, m, 1);

        uint8_t y; int b; int16_t n; uint16_t q; int32_t i; uint32_t u; int64_t x; uint64_t t; double d, dd[10] = {}; const char *s, *o, *g, *s1, *s2, *s3; int h; uint64_t tt[10] = {};
        OK(sd_bus_message_rewind(m, 1));
        R(sd_bus_message_read(m, "ybnqiuxtdsogh", &y, &b, &n, &q, &i, &u, &x, &t, &d, &s, &o, &g, &h));
        printf("%d %d %d %d %d %u %" PRIi64 " %" PRIu64 " %g %s %s %s %d\n", y, b, n, q, i, u, x, t, d, s, o, g, h >= 0);
        R(sd_bus_message_read(m, "as", 0));
        R(sd_bus_message_read(m, "as", 2, &s1, &s2));
        /* That was not all of the array, so it is still open. */
        R(sd_bus_message_read(m, "s", &s3));
        R(sd_bus_message_rewind(m, 0));
        R(sd_bus_message_rewind(m, 1));
        R(sd_bus_message_skip(m, "ybnqiuxtdsoghas"));
        R(sd_bus_message_read(m, "as", 3, &s1, &s2, &s3));
        printf("%s %s %s\n", s1, s2, s3);
        R(readv_(m, "ddddddddddtttttttttt", dd, dd + 1, dd + 2, dd + 3, dd + 4, dd + 5, dd + 6, dd + 7, dd + 8, dd + 9, tt, tt + 1, tt + 2, tt + 3, tt + 4, tt + 5, tt + 6, tt + 7, tt + 8, tt + 9));
        for (int k = 0; k < 10; k++)
                printf("%g %" PRIu64 "\n", dd[k], tt[k]);
        uint32_t u1 = 0, u2 = 0;
        R(sd_bus_message_read(m, "a{sv}", 2, &s1, "s", &s2, &s3, "au", 2, &u1, &u2));
        printf("%s %s %s %u %u, %s\n", s1, s2, s3, u1, u2, sd_bus_message_get_signature(m, 0));
        R(sd_bus_message_skip(m, NULL));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_skip(m, "(ii(ss)a(yx))v"));
        R(sd_bus_message_skip(m, "aai"));
        R(sd_bus_message_skip(m, "sg"));
        R(sd_bus_message_read(m, "y", &y));
        R(sd_bus_message_read(m, "s", NULL));
        R(sd_bus_message_read(m, "s", &s));
        R(sd_bus_message_skip(m, NULL));
        R(sd_bus_message_at_end(m, 1));
        R(sd_bus_message_at_end(m, 0));
        OK(sd_bus_message_rewind(m, 1));
        R(sd_bus_message_skip(m, "y"));
        R(sd_bus_message_skip(m, "bnq"));
        R(sd_bus_message_skip(m, "s"));
        R(sd_bus_message_skip(m, "Q"));
        R(sd_bus_message_skip(m, ""));
        R(sd_bus_message_skip(m, "a"));
        R(sd_bus_message_skip(m, "(i"));
        R(sd_bus_message_has_signature(m, "y"));
        R(sd_bus_message_has_signature(m, NULL));
        R(sd_bus_message_has_signature(m, sd_bus_message_get_signature(m, 1)));

        /* A sealed message does not change any more. */
        R(sd_bus_message_append(m, "s", "x"));
        R(sd_bus_message_append_basic(m, 's', "x"));
        R(sd_bus_message_open_container(m, 'a', "s"));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_append_strv(m, NULL));
        R(sd_bus_message_append_array(m, 'y', "x", 1));
        R(sd_bus_message_append_array_iovec(m, 'y', NULL, 0));
        R(sd_bus_message_append_string_iovec(m, NULL, 0));
        R(sd_bus_message_append_string_space(m, 1, (char **) &s));
        R(sd_bus_message_append_array_space(m, 'y', 1, (void **) &s));
        R(sd_bus_message_append_array_memfd(m, 'y', 0, 0, 1));
        R(sd_bus_message_append_string_memfd(m, 0, 0, 1));
        R(sd_bus_message_set_destination(m, "a.b"));
        R(sd_bus_message_set_sender(m, "a.b"));
        R(sd_bus_message_set_expect_reply(m, 1));
        R(sd_bus_message_set_auto_start(m, 1));
        R(sd_bus_message_set_allow_interactive_authorization(m, 1));
        R(sd_bus_message_set_priority(m, 1));
        R(sd_bus_message_seal(m, 1, 1));
        R(sd_bus_message_copy(m, m, 1));
        R(sd_bus_message_sensitive(m));
        sd_bus_message_unref(m);
}

static void containers(Raw *raw) {
        sd_bus_message *m = NULL;
        const char *s;
        OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
        describe(m);
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_open_container(m, 'x', "s"));
        R(sd_bus_message_open_container(m, 'a', "ss"));
        R(sd_bus_message_open_container(m, 'a', ""));
        R(sd_bus_message_open_container(m, 'a', NULL));
        R(sd_bus_message_open_container(m, 'e', "ss"));
        R(sd_bus_message_open_container(m, 'r', "{ss}"));
        R(sd_bus_message_open_container(m, 'v', "{ss}"));
        R(sd_bus_message_open_container(m, 'v', "ss"));
        R(sd_bus_message_open_container(m, 'r', "sa{sv}"));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_append_basic(m, 'y', "x"));
        R(sd_bus_message_append_basic(m, 's', "in a struct"));
        R(sd_bus_message_open_container(m, 'a', "{sx}"));
        R(sd_bus_message_open_container(m, 'a', "{sv}"));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_append_basic(m, 's', "too much"));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_append_basic(m, 's', "\xff"));
        R(sd_bus_message_append_basic(m, 'o', "no path"));
        R(sd_bus_message_append_basic(m, 'o', NULL));
        R(sd_bus_message_append_basic(m, 'g', "no signature"));
        R(sd_bus_message_append_basic(m, 'h', NULL));
        int bad = -1, high = 12345;
        R(sd_bus_message_append_basic(m, 'h', &bad));
        R(sd_bus_message_append_basic(m, 'h', &high));
        R(sd_bus_message_append_basic(m, 'v', "x"));
        R(sd_bus_message_append_basic(m, 0, "x"));
        printf("%s\n", sd_bus_message_get_signature(m, 1));
        R(sd_bus_message_append(m, "v", NULL));
        R(sd_bus_message_append(m, "a", 1));
        R(sd_bus_message_append(m, "(s", "x"));
        R(sd_bus_message_append(m, "()", "x"));
        R(sd_bus_message_append(m, "Q", "x"));
        R(sd_bus_message_append(m, NULL, "x"));
        printf("%s\n", sd_bus_message_get_signature(m, 1));
        R(sd_bus_message_read(m, "s", &s));
        R(sd_bus_message_read_basic(m, 's', &s));
        R(sd_bus_message_peek_type(m, NULL, NULL));
        R(sd_bus_message_enter_container(m, 'a', "s"));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_at_end(m, 0));
        R(sd_bus_message_rewind(m, 0));
        R(sd_bus_message_skip(m, NULL));
        R(sd_bus_message_verify_type(m, 's', NULL));
        finish(raw, m, 2);
        sd_bus_message_unref(m);

        m = NULL;
        OK(sd_bus_message_new_signal_to(raw->bus, &m, ":1.5", "/", "a.b", "C"));
        OK(sd_bus_message_append(m, "sa{sv}(ay)", "x", 1, "k", "i", 7, 3, 1, 2, 3));
        R(sd_bus_message_open_container(m, 'a', "s"));
        R(sd_bus_message_seal(m, 3, 0));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_seal(m, UINT64_C(1) << 32, 0));
        finish(raw, m, 3);
        const char *contents;
        char type;
        R(sd_bus_message_rewind(m, 1));
        R(sd_bus_message_verify_type(m, 's', NULL));
        R(sd_bus_message_verify_type(m, 'u', NULL));
        R(sd_bus_message_verify_type(m, 0, NULL));
        R(sd_bus_message_verify_type(m, 'Q', NULL));
        R(sd_bus_message_verify_type(m, 's', "s"));
        R(sd_bus_message_verify_type(m, 'a', "("));
        R(sd_bus_message_enter_container(m, 'a', "{sv}"));
        R(sd_bus_message_enter_container(m, 0, "{sv}"));
        R(sd_bus_message_skip(m, "s"));
        R(sd_bus_message_verify_type(m, 'a', NULL));
        R(sd_bus_message_verify_type(m, 'a', "{sv}"));
        R(sd_bus_message_verify_type(m, 0, "{sv}"));
        R(sd_bus_message_verify_type(m, 'a', "s"));
        R(sd_bus_message_enter_container(m, 'a', "{ss}"));
        R(sd_bus_message_enter_container(m, 'v', NULL));
        R(sd_bus_message_enter_container(m, 'x', "s"));
        R(sd_bus_message_enter_container(m, 'a', NULL));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_rewind(m, 0));
        R(sd_bus_message_enter_container(m, 0, NULL));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_read_basic(m, 's', &s));
        R(sd_bus_message_peek_type(m, &type, &contents));
        printf("%c %s\n", type, contents);
        R(sd_bus_message_peek_type(m, NULL, &contents));
        R(sd_bus_message_peek_type(m, &type, NULL));
        R(sd_bus_message_enter_container(m, 'v', "s"));
        R(sd_bus_message_enter_container(m, 'v', "ii"));
        R(sd_bus_message_enter_container(m, 'v', "{ii}"));
        R(sd_bus_message_enter_container(m, 'v', "i"));
        R(sd_bus_message_exit_container(m));
        int32_t i;
        R(sd_bus_message_read_basic(m, 'i', &i));
        R(sd_bus_message_read_basic(m, 'i', &i));
        R(sd_bus_message_peek_type(m, &type, &contents));
        R(sd_bus_message_rewind(m, 0));
        R(sd_bus_message_read_basic(m, 'i', &i));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_read_basic(m, 's', &s));
        R(sd_bus_message_enter_container(m, 'e', "sv"));
        R(sd_bus_message_exit_container(m));
        R(sd_bus_message_enter_container(m, 'r', "au"));
        R(sd_bus_message_enter_container(m, 'r', "ay"));
        const void *p;
        size_t size;
        R(sd_bus_message_read_array(m, 'q', &p, &size));
        R(sd_bus_message_read_array(m, 's', &p, &size));
        R(sd_bus_message_read_array(m, 'y', NULL, &size));
        R(sd_bus_message_read_array(m, 'y', &p, NULL));
        R(sd_bus_message_read_array(m, 'y', &p, &size));
        hex("array", p, size);
        R(sd_bus_message_read_array(m, 'y', &p, &size));
        R(sd_bus_message_exit_container(m));
        char **l = (void *) -1;
        R(sd_bus_message_read_strv(m, &l));
        printf("%p\n", (void *) l);
        R(sd_bus_message_read_strv(m, &l));
        R(sd_bus_message_exit_container(m));
        sd_bus_message_unref(m);
}

static void arrays(Raw *raw) {
        sd_bus_message *m = NULL;
        void *p;
        char *s;
        OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
        uint64_t t[] = { 1, 2, 3 };
        R(sd_bus_message_append_basic(m, 'y', "x"));
        R(sd_bus_message_append_array(m, 't', t, sizeof t));
        R(sd_bus_message_append_array(m, 't', t, 7));
        R(sd_bus_message_append_array(m, 't', NULL, 0));
        R(sd_bus_message_append_array(m, 't', NULL, 8));
        R(sd_bus_message_append_array(m, 's', t, 8));
        R(sd_bus_message_append_array(m, 'b', t, 8));
        R(sd_bus_message_append_basic(m, 'y', "x"));
        R(sd_bus_message_append_array_space(m, 'q', 6, &p));
        printf("aligned %d\n", (uintptr_t) p % 2 == 0);
        memcpy(p, "abcdef", 6);
        R(sd_bus_message_append_array_space(m, 'q', 6, NULL));
        R(sd_bus_message_append_string_space(m, 5, &s));
        memcpy(s, "hello", 5);
        R(sd_bus_message_append_string_space(m, 5, NULL));
        struct iovec iov[] = { { "ab", 2 }, { NULL, 3 }, { "c", 1 } }, huge[] = { { "a", SIZE_MAX }, { "b", 5 } };
        R(sd_bus_message_append_string_iovec(m, iov, 3));
        R(sd_bus_message_append_string_iovec(m, NULL, 0));
        R(sd_bus_message_append_string_iovec(m, NULL, 1));
        R(sd_bus_message_append_string_iovec(m, huge, 2));
        R(sd_bus_message_append_array_iovec(m, 'y', iov, 3));
        R(sd_bus_message_append_array_iovec(m, 'u', iov, 3));
        R(sd_bus_message_append_array_iovec(m, 'y', huge, 2));
        R(sd_bus_message_append_array_iovec(m, 'y', NULL, 1));
        char *l[] = { "one", "", "three", NULL }, *invalid[] = { "x", "\xff", NULL };
        R(sd_bus_message_append_strv(m, l));
        R(sd_bus_message_append_strv(m, NULL));

        int fd = memfd_create("test", MFD_ALLOW_SEALING | MFD_CLOEXEC), plain = memfd_create("test", MFD_CLOEXEC);
        OK(write(fd, "0123456789abcdefghijklmnopqrstuvwxyz", 37));
        R(sd_bus_message_append_basic(m, 'y', "x"));
        R(sd_bus_message_append_array_memfd(m, 'u', fd, 3, 8));
        R(sd_bus_message_append_array_memfd(m, 'u', fd, 4, 9));
        R(sd_bus_message_append_array_memfd(m, 'u', fd, 4, 8));
        R(sd_bus_message_append_array_memfd(m, 'u', fd, 36, 8));
        R(sd_bus_message_append_array_memfd(m, 'u', -1, 0, 8));
        R(sd_bus_message_append_array_memfd(m, 'u', plain, 0, 8));
        R(sd_bus_message_append_array_memfd(m, 'y', fd, 0, 0));
        R(sd_bus_message_append_array_memfd(m, 'y', fd, 0, UINT64_MAX));
        R(sd_bus_message_append_array_memfd(m, 's', fd, 0, 1));
        R(sd_bus_message_append_string_memfd(m, fd, 30, 7));
        R(sd_bus_message_append_string_memfd(m, fd, 30, 8));
        R(sd_bus_message_append_string_memfd(m, fd, 0, UINT64_MAX));
        R(sd_bus_message_append_string_memfd(m, fd, 0, 0));
        R(sd_bus_message_append(m, "ys", 9, "after"));
        printf("seals %d\n", fcntl(fd, F_GET_SEALS));
        finish(raw, m, 4);
        R(sd_bus_message_rewind(m, 1));
        const void *q;
        size_t size;
        uint8_t y;
        R(sd_bus_message_read_basic(m, 'y', &y));
        R(sd_bus_message_read_array(m, 't', &q, &size));
        hex("t", q, size);
        R(sd_bus_message_read_array(m, 't', &q, &size));
        printf("%zu %d\n", size, q != NULL);
        sd_bus_message_unref(m);
        close(fd);
        close(plain);

        m = NULL;
        OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
        R(sd_bus_message_append_strv(m, invalid));
        R(sd_bus_message_append(m, "s", "x"));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_append(m, "aoag", 2, "/a", "/b", 1, "sss"));
        R(sd_bus_message_append_string_space(m, UINT32_MAX, &s));
        R(sd_bus_message_append(m, "s", "x"));
        R(sd_bus_message_append_string_space(m, 1, &s));
        R(sd_bus_message_append_array(m, 't', NULL, 0));
        R(sd_bus_message_append_array_space(m, 't', 0, &p));
        R(sd_bus_message_append_array_iovec(m, 'y', NULL, 0));
        R(sd_bus_message_append_string_iovec(m, NULL, 0));
        R(sd_bus_message_append_strv(m, l));
        R(sd_bus_message_open_container(m, 'a', "s"));
        R(sd_bus_message_close_container(m));
        R(sd_bus_message_set_destination(m, "a.b"));
        R(sd_bus_message_seal(m, 1, 0));
        sd_bus_message_unref(m);

        m = NULL;
        OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
        OK(sd_bus_message_append(m, "asaoagas", 2, "a", "b", 1, "/x", 1, "g", 0));
        OK(sd_bus_message_append(m, "auas", 1, 1, 1, "z"));
        OK(sd_bus_message_seal(m, 1, 0));
        char **strv = NULL;
        for (int i = 0; i < 7; i++) {
                int r = sd_bus_message_read_strv_extend(m, &strv);
                printf("read_strv_extend = %d:", r);
                for (char **k = strv; k && *k; k++)
                        printf(" %s", *k);
                printf("\n");
                if (r == -ENXIO)
                        R(sd_bus_message_skip(m, NULL));
        }
        for (char **k = strv; *k; k++)
                free(*k);
        free(strv);
        R(sd_bus_message_read_strv(m, NULL));
        sd_bus_message_unref(m);
}

static void replies(Raw *raw) {
        sd_bus *bus = raw->bus;
        sd_bus_message *call = NULL, *m = NULL;
        OK(sd_bus_message_new_method_call(bus, &call, "a.b", "/", NULL, "M"));
        R(sd_bus_message_set_destination(call, "c.d"));
        R(sd_bus_message_set_destination(call, NULL));
        R(sd_bus_message_set_destination(call, "x"));
        R(sd_bus_message_set_sender(call, "x"));
        R(sd_bus_message_set_sender(call, NULL));
        R(sd_bus_message_set_sender(call, ":1.77"));
        R(sd_bus_message_set_sender(call, ":1.78"));
        R(sd_bus_message_new_method_return(call, &m));
        R(sd_bus_message_new_method_error(call, &m, &SD_BUS_ERROR_MAKE_CONST("a.b", "c")));
        R(sd_bus_message_set_allow_interactive_authorization(call, 1));
        R(sd_bus_message_set_auto_start(call, 0));
        R(sd_bus_message_set_priority(call, 5));
        finish(raw, call, 77);
        int64_t priority = 5;
        R(sd_bus_message_get_priority(call, &priority));
        printf("%d\n", (int) priority);
        R(sd_bus_message_new_method_return(call, NULL));
        R(sd_bus_message_new_method_error(call, &m, NULL));
        R(sd_bus_message_new_method_error(call, NULL, &SD_BUS_ERROR_MAKE_CONST("a.b", "c")));
        R(sd_bus_message_new_method_error(NULL, &m, &SD_BUS_ERROR_MAKE_CONST("a.b", "c")));
        R(sd_bus_message_new_method_errorf(call, &m, NULL, "x"));
        R(sd_bus_message_new_method_errorf(call, NULL, "x.y", "x"));
        R(sd_bus_message_new_method_return(NULL, &m));

        OK(sd_bus_message_new_method_return(call, &m));
        R(sd_bus_message_set_expect_reply(m, 1));
        OK(sd_bus_message_append(m, "s", "result"));
        finish(raw, m, 5);
        R(sd_bus_message_new_method_return(m, &call));
        R(sd_bus_message_is_method_call(m, NULL, NULL));
        R(sd_bus_message_is_signal(m, NULL, NULL));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_error(call, &m, &SD_BUS_ERROR_MAKE_CONST(SD_BUS_ERROR_NO_REPLY, "the text")));
        finish(raw, m, 6);
        R(sd_bus_message_is_method_error(m, NULL));
        R(sd_bus_message_is_method_error(m, SD_BUS_ERROR_NO_REPLY));
        R(sd_bus_message_is_method_error(m, "x"));
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_errorf(call, &m, "x.y", "%d %s", 5, "six"));
        finish(raw, m, 7);
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_errno(call, &m, -ENOENT, NULL));
        finish(raw, m, 8);
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_errno(call, &m, -ENOENT, &SD_BUS_ERROR_MAKE_CONST("a.b", NULL)));
        finish(raw, m, 9);
        m = sd_bus_message_unref(m);
        OK(sd_bus_message_new_method_errnof(call, &m, EUCLEAN, "%m: %s", "x"));
        finish(raw, m, 10);
        m = sd_bus_message_unref(m);
        R(sd_bus_message_new_method_errno(call, &m, 0, NULL));
        R(sd_bus_message_is_method_call(call, NULL, "M"));
        R(sd_bus_message_is_method_call(call, "x", "M"));
        R(sd_bus_message_is_method_call(call, NULL, "N"));
        R(sd_bus_message_is_method_error(call, NULL));
        sd_bus_message_unref(call);

        OK(sd_bus_message_new_signal(bus, &m, "/a", "a.b", "C"));
        OK(sd_bus_message_seal(m, 1, 0));
        R(sd_bus_message_is_signal(m, NULL, NULL));
        R(sd_bus_message_is_signal(m, "a.b", "C"));
        R(sd_bus_message_is_signal(m, "a.b", "D"));
        R(sd_bus_message_is_signal(m, "a.c", NULL));
        m = sd_bus_message_unref(m);

        for (int type = 0; type < 6; type++) {
                m = NULL;
                int r = sd_bus_message_new(bus, &m, type);
                printf("new(%d) = %d\n", type, r);
                if (r < 0)
                        continue;
                R(sd_bus_message_append(m, "u", 5));
                R(sd_bus_message_set_expect_reply(m, 0));
                finish(raw, m, 11 + type);
                sd_bus_message_unref(m);
        }
        m = NULL;
        R(sd_bus_message_new(NULL, &m, 1));
        R(sd_bus_message_new(bus, NULL, 1));
        R(sd_bus_message_new_signal(bus, &m, "x", "a.b", "C"));
        R(sd_bus_message_new_signal(bus, &m, NULL, "a.b", "C"));
        R(sd_bus_message_new_signal(bus, &m, "/", "a", "C"));
        R(sd_bus_message_new_signal(bus, &m, "/", "a.b", "C.D"));
        R(sd_bus_message_new_signal(bus, NULL, "/", "a.b", "C"));
        R(sd_bus_message_new_signal(NULL, &m, "/", "a.b", "C"));
        R(sd_bus_message_new_signal_to(bus, &m, "x", "/", "a.b", "C"));
        R(sd_bus_message_new_method_call(bus, &m, "x", "/", "a.b", "C"));
        R(sd_bus_message_new_method_call(bus, &m, "x.y", "", "a.b", "C"));
        R(sd_bus_message_new_method_call(bus, &m, "x.y", "/", "", "C"));
        R(sd_bus_message_new_method_call(bus, &m, "x.y", "/", "a.b", NULL));
        R(sd_bus_message_new_method_call(bus, NULL, "x.y", "/", "a.b", "C"));
        R(sd_bus_message_new_method_call(SD_BUS_DEFAULT_USER, &m, "x.y", "/", "a.b", "C"));
        sd_bus *unset;
        OK(sd_bus_new(&unset));
        R(sd_bus_message_new(unset, &m, 1));
        R(sd_bus_message_new_method_call(unset, &m, "x.y", "/", "a.b", "C"));
        sd_bus_unref(unset);
}

static void nulls(void) {
        uint8_t type;
        uint64_t u;
        int64_t x;
        const char *s;
        char **l;
        R(sd_bus_message_get_type(NULL, &type));
        R(sd_bus_message_get_cookie(NULL, &u));
        R(sd_bus_message_get_reply_cookie(NULL, &u));
        R(sd_bus_message_get_priority(NULL, &x));
        R(sd_bus_message_get_expect_reply(NULL));
        R(sd_bus_message_get_auto_start(NULL));
        R(sd_bus_message_get_allow_interactive_authorization(NULL));
        R(sd_bus_message_get_errno(NULL));
        R(sd_bus_message_get_monotonic_usec(NULL, &u));
        R(sd_bus_message_get_realtime_usec(NULL, &u));
        R(sd_bus_message_get_seqnum(NULL, &u));
        R(sd_bus_message_is_signal(NULL, NULL, NULL));
        R(sd_bus_message_is_method_call(NULL, NULL, NULL));
        R(sd_bus_message_is_method_error(NULL, NULL));
        R(sd_bus_message_is_empty(NULL));
        R(sd_bus_message_has_signature(NULL, ""));
        R(sd_bus_message_set_expect_reply(NULL, 1));
        R(sd_bus_message_set_auto_start(NULL, 1));
        R(sd_bus_message_set_allow_interactive_authorization(NULL, 1));
        R(sd_bus_message_set_destination(NULL, "a.b"));
        R(sd_bus_message_set_sender(NULL, "a.b"));
        R(sd_bus_message_set_priority(NULL, 1));
        R(sd_bus_message_append(NULL, "s", "x"));
        R(sd_bus_message_append_basic(NULL, 's', "x"));
        R(sd_bus_message_append_array(NULL, 'y', "x", 1));
        R(sd_bus_message_append_array_space(NULL, 'y', 1, NULL));
        R(sd_bus_message_append_array_iovec(NULL, 'y', NULL, 0));
        R(sd_bus_message_append_array_memfd(NULL, 'y', 0, 0, 1));
        R(sd_bus_message_append_string_space(NULL, 1, NULL));
        R(sd_bus_message_append_string_iovec(NULL, NULL, 0));
        R(sd_bus_message_append_string_memfd(NULL, 0, 0, 1));
        R(sd_bus_message_append_strv(NULL, NULL));
        R(sd_bus_message_open_container(NULL, 'a', "s"));
        R(sd_bus_message_close_container(NULL));
        R(sd_bus_message_copy(NULL, NULL, 1));
        R(sd_bus_message_read(NULL, "s", &s));
        R(sd_bus_message_read_basic(NULL, 's', &s));
        R(sd_bus_message_read_array(NULL, 'y', NULL, NULL));
        R(sd_bus_message_read_strv(NULL, &l));
        R(sd_bus_message_skip(NULL, NULL));
        R(sd_bus_message_enter_container(NULL, 'a', "s"));
        R(sd_bus_message_exit_container(NULL));
        R(sd_bus_message_peek_type(NULL, NULL, NULL));
        R(sd_bus_message_verify_type(NULL, 's', NULL));
        R(sd_bus_message_at_end(NULL, 1));
        R(sd_bus_message_rewind(NULL, 1));
        R(sd_bus_message_sensitive(NULL));
        R(sd_bus_message_dump(NULL, NULL, 0));
        R(sd_bus_message_dump_json(NULL, 0, NULL));
        R(sd_bus_message_seal(NULL, 1, 1));
        R(sd_bus_message_send(NULL));
        printf("%p %p %p %p %p %p %p %p %p %p %p\n", (void *) sd_bus_message_get_signature(NULL, 1), (void *) sd_bus_message_get_path(NULL), (void *) sd_bus_message_get_interface(NULL),
               (void *) sd_bus_message_get_member(NULL), (void *) sd_bus_message_get_destination(NULL), (void *) sd_bus_message_get_sender(NULL), (void *) sd_bus_message_get_error(NULL),
               (void *) sd_bus_message_get_bus(NULL), (void *) sd_bus_message_get_creds(NULL), (void *) sd_bus_message_ref(NULL), (void *) sd_bus_message_unref(NULL));
}

static void copies(Raw *raw) {
        sd_bus_message *a = NULL, *b = NULL;
        OK(sd_bus_message_new_signal(raw->bus, &a, "/", "a.b", "C"));
        OK(sd_bus_message_append(a, "ybnqiuxtdsoghasa{sv}(yv)ai", 1, 1, -3, 4, -5, 6U, INT64_C(-7), UINT64_C(8), .9, "ten", "/eleven", "a{sv}", 0, 2, "x", "y", 1, "k", "u", 5, 1, "s", "z", 0));
        OK(sd_bus_message_new_signal(raw->bus, &b, "/", "a.b", "D"));
        R(sd_bus_message_copy(b, a, 1));
        OK(sd_bus_message_seal(a, 1, 0));
        R(sd_bus_message_copy(b, NULL, 1));
        R(sd_bus_message_copy(b, a, 0));
        R(sd_bus_message_skip(a, "b"));
        R(sd_bus_message_copy(b, a, 1));
        R(sd_bus_message_copy(b, a, 1));
        finish(raw, b, 20);
        sd_bus_message_unref(a);
        sd_bus_message_unref(b);
}

/* What was read stays where it is as long as the message is there, no matter what happens in between. */
static void pointers(Raw *raw) {
        sd_bus_message *m = NULL;
        const char *a, *b, *contents, *again;
        char type;
        OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
        OK(sd_bus_message_append(m, "sa{sv}s", "one", 1, "k", "s", "v", "two"));
        OK(sd_bus_message_seal(m, 1, 0));
        OK(sd_bus_message_read(m, "s", &a));
        OK(sd_bus_message_peek_type(m, &type, &contents));
        OK(sd_bus_message_peek_type(m, &type, &again));
        printf("same %d\n", contents == again);
        OK(sd_bus_message_skip(m, NULL));
        OK(sd_bus_message_read(m, "s", &b));
        OK(sd_bus_message_rewind(m, 1));
        OK(sd_bus_message_read(m, "s", &again));
        printf("%s %s same %d\n", a, b, a == again);
        sd_bus_message *n = sd_bus_message_ref(m);
        printf("ref %d, bus %d\n", n == m, sd_bus_message_get_bus(m) == raw->bus);
        printf("unref %p\n", (void *) sd_bus_message_unref(m));
        puts(sd_bus_message_get_path(n));
        sd_bus_message_unref(n);
}

static void as_json(Raw *raw) {
        sd_bus_message *m = NULL;
        sd_json_variant *v = NULL;
        OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
        R(sd_bus_message_dump_json(m, 0, &v));
        R(sd_bus_message_dump_json(m, 4, &v));
        R(sd_bus_message_dump_json(m, 0, NULL));
        /* Keys that are no strings, twice the same one, and numbers that are none for JSON. */
        OK(sd_bus_message_append(m, "a{yv}a{bs}a{ds}a{os}a{gs}a{xs}a{ss}", 2, 1, "s", "x", 200, "v", "ad", 2, 1.5, -0., 2, 0, "no", 1, "yes", 2, 1e300, "large", .1, "small", 1, "/path", "x", 1, "ay", "y", 1, INT64_MIN, "z", 2, "same", "1", "same", "2"));
        OK(sd_bus_message_append(m, "dddtxanaqay", 0. / 0., 1. / 0., -0., UINT64_MAX, INT64_MIN, 2, -1, 1, 0, 1, 255));
        OK(sd_bus_message_append(m, "a{s(a{sa{sv}}v)}", 1, "deep", 1, "er", 1, "key", "u", 5, "(sv)", "x", "s", "\"\\\n\xc3\xa6"));
        finish(raw, m, 30);
        const char *s;
        OK(sd_bus_message_rewind(m, 1));
        OK(sd_bus_message_skip(m, "a{yv}a{bs}a{ds}a{os}"));
        /* Only from here on, as far as the container goes. */
        R(sd_bus_message_dump_json(m, SD_BUS_MESSAGE_DUMP_SUBTREE_ONLY, &v));
        OK(sd_bus_message_rewind(m, 1));
        OK(sd_bus_message_enter_container(m, 'a', "{yv}"));
        OK(sd_bus_message_enter_container(m, 'e', "yv"));
        json(m);
        OK(sd_bus_message_rewind(m, 1));
        R(sd_bus_message_read(m, "s", &s));
        sd_json_variant_unref(v);
        m = sd_bus_message_unref(m);

        /* Descriptors: a directory, a device, something without a name, and as keys. */
        static const char *const paths[] = { "/", "/dev/null" };
        for (size_t i = 0; i < 4; i++) {
                int fd = i < ELEMENTS(paths) ? open(paths[i], O_RDONLY | O_CLOEXEC) : i == 2 ? eventfd(0, EFD_CLOEXEC) : dup(0);
                OK(sd_bus_message_new_signal(raw->bus, &m, "/", "a.b", "C"));
                OK(i == 3 ? sd_bus_message_append(m, "a{hs}", 1, fd, "x") : sd_bus_message_append(m, "h", fd));
                OK(sd_bus_message_seal(m, 31, 0));
                json(m);
                m = sd_bus_message_unref(m);
                close(fd);
        }
}

int main(void) {
        begin();
        Raw raw;
        names();
        paths();
        errors();
        nulls();
        raw_open(&raw, true, false);
        raw_print(&raw, "authentication");
        build(&raw);
        containers(&raw);
        arrays(&raw);
        replies(&raw);
        copies(&raw);
        pointers(&raw);
        as_json(&raw);
        raw_close(&raw);
        return 0;
}
