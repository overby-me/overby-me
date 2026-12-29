/* sd-json.c: calls every function of sd-json.h and prints every result. Run once with each library and compare. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <float.h>
#include <locale.h>
#include <math.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#include <systemd/sd-id128.h>
#include <systemd/sd-json.h>

typedef sd_json_variant V;
#define N(a) (sizeof(a) / sizeof(*(a)))
#define U(v) (v = sd_json_variant_unref(v))
#define P(call) printf("%s = %lld\n", #call, (long long) (call))

/* Pointers are compared by programs, so say which constant it is. */
static const char *kind(V *v) {
        static char buf[8][16];
        static unsigned i;
        char *b = buf[i++ % 8];
        if (!v)
                return "NULL";
        if ((uintptr_t) v < 4096)
                snprintf(b, 16, "#%u", (unsigned) (uintptr_t) v);
        else
                strcpy(b, (uintptr_t) v & 1 ? "odd" : "ptr");
        return b;
}

static void show_text(const char *s, long n) {
        for (long i = 0; i < n; i++)
                if ((unsigned char) s[i] < 32 && s[i] != '\n')
                        printf("\\x%02x", (unsigned char) s[i]);
                else
                        putchar(s[i]);
        putchar('\n');
}

static void show_format(V *v, sd_json_format_flags_t flags) {
        char *s = NULL;
        int r = sd_json_variant_format(v, flags, &s);
        printf("  format %#llx = %d: ", (unsigned long long) flags, r);
        if (r >= 0) {
                printf("%s", strlen(s) == (size_t) r ? "" : "(bad length) ");
                show_text(s, r);
        } else
                puts("");
        free(s);
}

/* Everything that can be asked about one variant. */
static void show(const char *what, V *v) {
        const char *source = (void *) 1;
        unsigned line = 77, column = 77;
        const char *s = sd_json_variant_string(v);
        printf("%s: %s type %lld", what, kind(v), (long long) sd_json_variant_type(v));
        for (sd_json_variant_type_t t = -1; t < 10; t++)
                printf("%c", sd_json_variant_has_type(v, t) ? 'y' : '.');
        printf(" is %d%d%d%d%d%d%d%d%d", sd_json_variant_is_string(v), sd_json_variant_is_integer(v), sd_json_variant_is_unsigned(v),
               sd_json_variant_is_real(v), sd_json_variant_is_number(v), sd_json_variant_is_boolean(v), sd_json_variant_is_array(v),
               sd_json_variant_is_object(v), sd_json_variant_is_null(v));
        printf(" neg %d blank %d%d norm %d sorted %d sens %d%d n %zu", sd_json_variant_is_negative(v), sd_json_variant_is_blank_object(v),
               sd_json_variant_is_blank_array(v), sd_json_variant_is_normalized(v), sd_json_variant_is_sorted(v), sd_json_variant_is_sensitive(v),
               sd_json_variant_is_sensitive_recursive(v), sd_json_variant_elements(v));
        printf(" i %lld u %llu r %a b %d s %s", (long long) sd_json_variant_integer(v), (unsigned long long) sd_json_variant_unsigned(v),
               sd_json_variant_real(v), sd_json_variant_boolean(v), s ? s : "(null)");
        int r = sd_json_variant_get_source(v, &source, &line, &column);
        printf(" source %d %s:%u:%u\n", r, source == (void *) 1 ? "(untouched)" : source ? source : "(null)", line, column);
}

static void tree(V *v, int depth) {
        char what[32];
        snprintf(what, sizeof(what), "%*s-", depth * 2, "");
        show(what, v);
        for (size_t i = 0; i < sd_json_variant_elements(v); i++)
                tree(sd_json_variant_by_index(v, i), depth + 1);
}

static void constructors(void) {
        V *v = (void *) 99, *w;
        const char *const strings[] = { "", "a", "1234567", "12345678", "a longer string than that", "\xc3\xa4", "\xff", "a\xc3", "\xed\xa0\x80", "\xef\xbf\xbf", "\xf4\x90\x80\x80", "\xc0\x80", "\x01\x7f\"\\/\b\f\n\r\t", "\xf0\x9f\x98\x80" };
        for (size_t i = 0; i < N(strings); i++) {
                v = (void *) 99;
                printf("new_string %zu = %d\n", i, sd_json_variant_new_string(&v, strings[i]));
                if (v != (void *) 99) {
                        show("string", v);
                        show_format(v, 0);
                        U(v);
                }
        }
        P(sd_json_variant_new_string(NULL, "x")); P(sd_json_variant_new_string(&v, NULL)); puts(kind(v));
        P(sd_json_variant_new_stringn(&v, NULL, 0)); P(sd_json_variant_new_stringn(&v, NULL, SIZE_MAX)); P(sd_json_variant_new_stringn(&v, NULL, 1));
        P(sd_json_variant_new_stringn(&v, "abc", 2)); show("ab", v); U(v);
        P(sd_json_variant_new_stringn(&v, "a\0c", 3)); P(sd_json_variant_new_stringn(&v, "abc", 0)); puts(kind(v));
        P(sd_json_variant_new_stringn(&v, "abc", SIZE_MAX)); show("abc", v); U(v);
        P(sd_json_variant_new_stringn(NULL, NULL, 5));

        static const int64_t integers[] = { 0, 1, -1, 42, INT64_MAX, INT64_MIN, INT64_MIN + 1, 1LL << 53, (1LL << 53) + 1, -(1LL << 53) - 1, INT64_MAX - 512, INT64_MAX - 1023, 9223372036854774784LL };
        for (size_t i = 0; i < N(integers); i++) {
                P(sd_json_variant_new_integer(&v, integers[i])); show("integer", v); show_format(v, 0); U(v);
                P(sd_json_variant_new_unsigned(&v, integers[i])); show("unsigned", v); show_format(v, 0); U(v);
        }
        P(sd_json_variant_new_integer(NULL, 1)); P(sd_json_variant_new_unsigned(NULL, 1)); P(sd_json_variant_new_real(NULL, 1));

        static const double reals[] = { 0.0, -0.0, 1.0, -1.0, 0.5, -0.5, 1.5, 1e10, 9223372036854775808.0, -9223372036854775808.0, 18446744073709551616.0, 9223372036854774784.0,
                18446744073709549568.0, -9223372036854777856.0, 1e19, 1e300, -1e300, DBL_MAX, -DBL_MAX, DBL_MIN, DBL_TRUE_MIN, -DBL_TRUE_MIN, NAN, INFINITY, -INFINITY, M_PI, 0.1, 1.0 / 3, 123456789.125, 1e-7, 1e22, 1e23, 4294967296.0, 2.5 };
        for (size_t i = 0; i < N(reals); i++) {
                P(sd_json_variant_new_real(&v, reals[i])); show("real", v); show_format(v, 0); U(v);
        }
        P(sd_json_variant_new_boolean(&v, 0)); show("false", v); show_format(v, 0); P(sd_json_variant_new_boolean(&v, -7)); show("true", v); show_format(v, 0); P(sd_json_variant_new_boolean(NULL, 1));
        P(sd_json_variant_new_null(&v)); show("null", v); show_format(v, 0); P(sd_json_variant_new_null(NULL));
        show("NULL", NULL);

        for (size_t n = 0; n < 9; n++) {
                static const uint8_t bytes[] = { 0, 255, 'a', '"', '\\', 127, 128, 31, 5 };
                P(sd_json_variant_new_base64(&v, bytes, n)); show_format(v, 0); U(v);
                P(sd_json_variant_new_base32hex(&v, bytes, n)); show_format(v, 0); U(v);
                P(sd_json_variant_new_hex(&v, bytes, n)); show_format(v, 0); U(v);
                P(sd_json_variant_new_octescape(&v, bytes, n)); show_format(v, 0); U(v);
                P(sd_json_variant_new_array_bytes(&v, bytes, n)); show_format(v, 0); tree(v, 0); U(v);
        }
        P(sd_json_variant_new_base64(&v, NULL, 0)); P(sd_json_variant_new_base64(&v, NULL, 1)); P(sd_json_variant_new_base64(NULL, "a", 1)); P(sd_json_variant_new_base32hex(&v, NULL, 1));
        P(sd_json_variant_new_base32hex(NULL, "a", 1)); P(sd_json_variant_new_hex(&v, NULL, 1)); P(sd_json_variant_new_hex(NULL, "a", 1)); P(sd_json_variant_new_octescape(&v, NULL, 1));
        P(sd_json_variant_new_octescape(NULL, "a", 1)); P(sd_json_variant_new_array_bytes(&v, NULL, 1)); P(sd_json_variant_new_array_bytes(NULL, "a", 1)); P(sd_json_variant_new_array_bytes(&v, NULL, 0));

        sd_id128_t id = SD_ID128_MAKE(01,23,45,67,89,ab,cd,ef,01,23,45,67,89,ab,cd,ef);
        P(sd_json_variant_new_id128(&v, id)); show("id128", v); U(v);
        P(sd_json_variant_new_uuid(&v, id)); show("uuid", v); U(v);
        P(sd_json_variant_new_id128(NULL, id)); P(sd_json_variant_new_uuid(NULL, id));

        char *l[] = { (char *) "a", (char *) "", (char *) "1234567", (char *) "12345678", (char *) "\xc3\xa4", NULL }, *bad1[] = { (char *) "a", (char *) "\xff", NULL }, *bad2[] = { (char *) "a", (char *) "\xff 12345678", NULL };
        P(sd_json_variant_new_array_strv(&v, l)); tree(v, 0); show_format(v, 0); U(v);
        P(sd_json_variant_new_array_strv(&v, bad1)); P(sd_json_variant_new_array_strv(&v, bad2)); P(sd_json_variant_new_array_strv(&v, NULL)); puts(kind(v)); P(sd_json_variant_new_array_strv(&v, l + 5)); P(sd_json_variant_new_array_strv(NULL, l));

        V *a[8];
        sd_json_variant_new_string(&a[0], "key"); sd_json_variant_new_integer(&a[1], -5); sd_json_variant_new_string(&a[2], "a longer key"); sd_json_variant_new_real(&a[3], 1.5);
        a[4] = NULL; sd_json_variant_new_array_strv(&a[5], l); sd_json_variant_new_object(&a[6], a, 4); sd_json_variant_new_string(&a[7], "");
        for (size_t n = 0; n <= 8; n++) {
                P(sd_json_variant_new_array(&v, a, n)); tree(v, 0); show_format(v, 0); U(v);
        }
        for (size_t n = 0; n <= 6; n++) {
                v = (void *) 99;
                P(sd_json_variant_new_object(&v, a, n));
                if (v != (void *) 99) { tree(v, 0); show_format(v, 0); U(v); }
        }
        P(sd_json_variant_new_array(&v, NULL, 0)); P(sd_json_variant_new_array(&v, NULL, 1)); P(sd_json_variant_new_array(NULL, a, 1)); P(sd_json_variant_new_object(&v, NULL, 0)); P(sd_json_variant_new_object(&v, NULL, 2)); P(sd_json_variant_new_object(NULL, a, 2));
        V *same[] = { a[0], a[1], a[0], a[3] }, *empty[] = { a[7], a[1] };
        P(sd_json_variant_new_object(&v, same, 4)); show("same key", v); show_format(v, 0); show("first", sd_json_variant_by_key(v, "key")); U(v);
        P(sd_json_variant_new_object(&v, empty, 2)); show("empty key", v); show_format(v, 0); show("empty", sd_json_variant_by_key(v, "")); U(v);
        P(sd_json_variant_new_array(&v, a, 8));
        for (size_t i = 0; i < 8; i++) U(a[i]);
        /* The elements live on in the array, and elements keep the array alive. */
        w = sd_json_variant_ref(sd_json_variant_by_index(v, 6));
        V *x = sd_json_variant_ref(sd_json_variant_by_index(v, 1));
        U(v); tree(w, 0); show("element", x); U(w); U(x);
        V **many = malloc(3 * sizeof(V *));
        sd_json_variant_new_integer(&many[0], 7); many[1] = NULL; sd_json_variant_new_string(&many[2], "abc");
        sd_json_variant_unref_many(many, 3); sd_json_variant_unref_many(NULL, 0);
        puts(kind(sd_json_variant_ref(NULL))); puts(kind(sd_json_variant_unref(NULL))); puts(kind(sd_json_variant_ref((V *) 3))); puts(kind(sd_json_variant_unref((V *) 3)));
}

static void access_(void) {
        V *v = NULL, *k = (void *) 99;
        P(sd_json_parse("{\"b\":1,\"a\":[1,2,{\"x\":null}],\"a\":3,\"a longer key than 7\":\"y\",\"\":0}", 0, &v, NULL, NULL));
        static const char *const keys[] = { "a", "b", "c", "", "a longer key than 7", "a longer key than 8" };
        for (int round = 0; round < 2; round++) {
                for (size_t i = 0; i < N(keys); i++) {
                        k = (void *) 99;
                        show(keys[i], sd_json_variant_by_key(v, keys[i])); show("full", sd_json_variant_by_key_full(v, keys[i], &k)); show("key", k);
                }
                for (size_t i = 0; i < 12; i++) show("by_index", sd_json_variant_by_index(v, i));
                U(v);
                P(sd_json_parse("{\"\":0,\"a\":1,\"a longer key than 7\":2,\"b\":[],\"c\":{}}", 0, &v, NULL, NULL));
        }
        V *a = sd_json_variant_by_key(v, "a");
        puts(kind(sd_json_variant_by_key(v, NULL))); puts(kind(sd_json_variant_by_key(NULL, "a"))); k = (void *) 99; puts(kind(sd_json_variant_by_key_full(a, "a", &k))); puts(kind(k));
        k = (void *) 99; puts(kind(sd_json_variant_by_key_full(v, NULL, &k))); puts(kind(k));
        puts(kind(sd_json_variant_by_index(a, 0))); puts(kind(sd_json_variant_by_index(NULL, 0))); puts(kind(sd_json_variant_by_index((V *) 9, 0))); puts(kind(sd_json_variant_by_index((V *) 1, 0))); puts(kind(sd_json_variant_by_key((V *) 9, "a")));
        P(sd_json_variant_get_source(v, NULL, NULL, NULL)); P(sd_json_variant_get_source(NULL, NULL, NULL, NULL));
        U(v);
        for (sd_json_variant_type_t t = -2; t < 11; t++) { const char *s = sd_json_variant_type_to_string(t); printf("type %lld %s %lld\n", (long long) t, s ? s : "(null)", (long long) sd_json_variant_type_from_string(s)); }
        P(sd_json_variant_type_from_string("")); P(sd_json_variant_type_from_string("String")); P(sd_json_variant_type_to_string(_SD_JSON_VARIANT_TYPE_INVALID) == NULL); P(sd_json_variant_type_to_string(INT64_MIN) == NULL);
}

static void equality(void) {
        static const char *const texts[] = { "0", "0.0", "-0", "1", "1.0", "-1", "-1.0", "18446744073709551615", "18446744073709551616", "\"a\"", "\"\"", "null", "true", "false", "[]", "{}", "[1]", "[1,2]", "[2,1]", "[1.0]",
                "{\"a\":1}", "{\"a\":2}", "{\"a\":1,\"b\":2}", "{\"b\":2,\"a\":1}", "{\"a\":1,\"a\":1}", "{\"a\":1,\"a\":2}", "{\"a\":2,\"a\":1}", "{\"\":1}", "{\"a longer key\":{\"b\":[1,{\"c\":null}]}}", "[null]", "[[]]", "0.1", "0.10000000000000001", "1e2", "100" };
        V *v[N(texts)] = {};
        for (size_t i = 0; i < N(texts); i++)
                if (sd_json_parse(texts[i], 0, &v[i], NULL, NULL) < 0)
                        puts("?");
        for (size_t i = 0; i < N(texts); i++) {
                printf("%-40s ", texts[i]);
                for (size_t j = 0; j < N(texts); j++)
                        putchar(sd_json_variant_equal(v[i], v[j]) ? '1' : '0');
                printf(" %d%d\n", sd_json_variant_equal(v[i], NULL), sd_json_variant_equal(NULL, v[i]));
        }
        P(sd_json_variant_equal(NULL, NULL));
        for (size_t i = 0; i < N(texts); i++) U(v[i]);
}

#define F0 "{\"a\":[1,-2,3.25,true,false,null,\"\\u0001\\\"x\\u00e4\"],\"object\":{\"\":{},\"l\":[]},\"s\":\"\"}"

static void formats(void) {
        static const sd_json_format_flags_t flags[] = { 0, SD_JSON_FORMAT_OFF, SD_JSON_FORMAT_NEWLINE, SD_JSON_FORMAT_PRETTY, SD_JSON_FORMAT_PRETTY_AUTO, SD_JSON_FORMAT_COLOR, SD_JSON_FORMAT_COLOR | SD_JSON_FORMAT_PRETTY, SD_JSON_FORMAT_COLOR_AUTO, SD_JSON_FORMAT_SOURCE,
                SD_JSON_FORMAT_SOURCE | SD_JSON_FORMAT_PRETTY, SD_JSON_FORMAT_SSE, SD_JSON_FORMAT_SEQ, SD_JSON_FORMAT_SSE | SD_JSON_FORMAT_SEQ, SD_JSON_FORMAT_FLUSH, SD_JSON_FORMAT_EMPTY_ARRAY, SD_JSON_FORMAT_EMPTY_OBJECT, SD_JSON_FORMAT_EMPTY_ARRAY | SD_JSON_FORMAT_EMPTY_OBJECT,
                SD_JSON_FORMAT_CENSOR_SENSITIVE, SD_JSON_FORMAT_CENSOR_SENSITIVE | SD_JSON_FORMAT_COLOR, SD_JSON_FORMAT_PRETTY | SD_JSON_FORMAT_NEWLINE | SD_JSON_FORMAT_SSE, 1 << 20 };
        V *v[6] = {};
        P(sd_json_parse(F0, 0, &v[0], NULL, NULL)); P(sd_json_parse_with_source(F0 "\n", "some/file", 0, &v[1], NULL, NULL));
        P(sd_json_parse_with_source("\n\n\n\n\n\n\n\n\n\n  {\n\"a\" : [ 1,\n 2 ],\n\n\"b\":{\"c\"\n:1.5}}", "f", 0, &v[2], NULL, NULL)); P(sd_json_build(&v[3], SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR("x", SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_REAL(1.5), SD_JSON_BUILD_NULL)))));
        P(sd_json_parse("[\"secret\",{\"a\":\"another\"}]", 0, &v[4], NULL, NULL)); sd_json_variant_sensitive(sd_json_variant_by_index(v[4], 0)); sd_json_variant_sensitive(sd_json_variant_by_key(sd_json_variant_by_index(v[4], 1), "a"));
        for (size_t i = 0; i < N(v); i++)
                for (size_t j = 0; j < N(flags); j++)
                        show_format(v[i], flags[j]);
        P(sd_json_variant_format(v[0], 0, NULL)); P(sd_json_format_enabled(0)); P(sd_json_format_enabled(SD_JSON_FORMAT_OFF));
        fflush(stdout);
        P(sd_json_variant_dump(v[0], SD_JSON_FORMAT_NEWLINE, NULL, NULL)); P(sd_json_variant_dump(v[0], SD_JSON_FORMAT_PRETTY | SD_JSON_FORMAT_FLUSH, stdout, "prefix ")); P(sd_json_variant_dump(v[0], SD_JSON_FORMAT_OFF, stdout, NULL)); P(sd_json_variant_dump(NULL, 0, stdout, NULL)); P(sd_json_variant_dump(NULL, SD_JSON_FORMAT_EMPTY_OBJECT | SD_JSON_FORMAT_PRETTY, stdout, "p"));
        FILE *full = fopen("/dev/full", "we"), *ro = fopen("/dev/null", "re");
        if (full && ro) {
                P(sd_json_variant_dump(v[0], 0, full, NULL)); P(sd_json_variant_dump(v[0], SD_JSON_FORMAT_FLUSH, full, NULL)); P(sd_json_variant_dump(v[0], SD_JSON_FORMAT_FLUSH, ro, NULL));
                fclose(full); fclose(ro);
        }
        for (size_t i = 0; i < N(v); i++) U(v[i]);
}

static void parse_one(const char *text, const char *source, sd_json_parse_flags_t flags) {
        V *v = (void *) 99;
        unsigned line = 7, column = 7;
        int r = sd_json_parse_with_source(text, source, flags, &v, &line, &column);
        printf("parse %.60s flags %lld = %d %u:%u %s\n", text ? text : "(null)", (long long) flags, r, line, column, r < 0 ? kind(v) : "");
        if (r >= 0) {
                tree(v, 1);
                show_format(v, 0);
                show_format(v, SD_JSON_FORMAT_PRETTY | SD_JSON_FORMAT_SOURCE);
                U(v);
        }
}

static void parse(void) {
        static const char *const texts[] = {
                "", " ", "x", "0", "-0", "-", "-x", "00", "01", "1", "-1", "9223372036854775807", "9223372036854775808", "-9223372036854775808", "-9223372036854775809", "18446744073709551615", "18446744073709551616", "18446744073709551619", "99999999999999999999999",
                "-99999999999999999999999", "0.", "0.0", "-0.0", "1.", "1.5", ".5", "+1", "1e", "1e+", "1e5", "1E5", "1e-5", "1e+5", "1.5e3", "1e400", "-1e400", "1e-400", "1e99999999999999999999", "1e-99999999999999999999", "0e5", "0e", "123456789012345678901234567890.123456789e-12",
                "0.1", "0.2", "0.3", "2.2250738585072014e-308", "4.9e-324", "1.7976931348623157e308", "1.7976931348623159e308", "3.141592653589793238462643383279502884197", "5e22", "5e23", "5e-23", "1 2", "1,", "true", "false", "null", "nul", "truex", "nullnull", "True",
                "\"\"", "\"a\"", "\"a", "\"", "\"\\", "\"\\\"", "\"\\x\"", "\"\\\"\\\\\\/\\b\\f\\n\\r\\t\"", "\"\\u0041\"", "\"\\u00e4\\u20ac\"", "\"\\u0000\"", "\"\\u\"", "\"\\u12\"", "\"\\u123g\"", "\"\\ud83d\\ude00\"", "\"\\ud83d\"", "\"\\ud83dx\"", "\"\\ud83d\\n\"", "\"\\ude00\"", "\"\\ud83d\\u0041\"", "\"\\uffff\"", "\"\\ufdd0\"", "\"\\ufffd\"",
                "\"\n\"", "\"\x01\"", "\"\x7f\"", "\"\xc3\xa4\"", "\"\xc3\"", "\"\xff\"", "\"\xef\xbf\xbf\"", "\"\xed\xa0\x80\"", "\"\xf8\x88\x80\x80\x80\"", "\"\xf0\x9f\x98\x80 and more\"", "'a'",
                "[]", "[", "]", "[1", "[1,", "[1,]", "[,1]", "[1 2]", "[1:2]", "[1}", "[[],[[]],[{}]]", "[1,2.5,\"x\",null,true,[],{}]", " \t\r\n[ \n 1 , \n 2 ] \n", "[1] x", "[1][2]",
                "{}", "{", "}", "{1:2}", "{\"a\"}", "{\"a\":}", "{\"a\":1", "{\"a\":1,}", "{\"a\":1,\"b\"", "{,}", "{\"a\",1}", "{\"a\":1:2}", "{\"a\":1 \"b\":2}", "{\"a\":1]", "{\"a\":{\"b\":{\"c\":[1,{\"d\":2}]}}}", "{ \"b\" : 1 ,\n \"a\" : 2 }", "{\"a\":1,\"a\":2}", "{null:1}", "{\"\":\"\"}",
                "// comment", "[1]//", "\xef\xbb\xbf[]", "[\"\xc3\xa4\xc3\xb6\", 1, \"\xe2\x82\xac\", 2,\n\"x\"]", "[1,\n\n  nul]", "[\"\xc3\xa4\", \"\xff\"]", "\x0b[]", "\x0c[]", "[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20]" };
        for (size_t i = 0; i < N(texts); i++) {
                parse_one(texts[i], NULL, 0);
                parse_one(texts[i], "/a/source", SD_JSON_PARSE_SENSITIVE);
                for (sd_json_parse_flags_t f = 0; f < 4; f++) {
                        V *v = NULL;
                        printf("%d ", sd_json_parse(texts[i], f * SD_JSON_PARSE_MUST_BE_OBJECT, i % 2 ? NULL : &v, NULL, NULL));
                        U(v);
                }
                /* What is left of the text. */
                const char *p = texts[i];
                unsigned line = 5, column = 5;
                int r;
                for (int n = 0; n < 4; n++) {
                        V *v = NULL;
                        r = sd_json_parse_with_source_continue(&p, n ? "x" : NULL, 0, &v, &line, &column);
                        printf(" | %d at %d %u:%u", r, (int) (p - texts[i]), line, column);
                        U(v);
                        if (r < 0)
                                break;
                }
                puts("");
        }
        parse_one(NULL, NULL, 0); P(sd_json_parse_continue(NULL, 0, NULL, NULL, NULL)); P(sd_json_parse_with_source_continue(NULL, "x", 0, NULL, NULL, NULL));

        /* How deep it can be */
        for (int depth = 2045; depth < 2052; depth++)
                for (int object = 0; object < 2; object++) {
                        char *s = malloc(depth * 7 + 2), *p = s;
                        for (int i = 0; i < depth; i++) p = stpcpy(p, object ? "{\"a\":" : "[");
                        p = stpcpy(p, "1");
                        for (int i = 0; i < depth; i++) p = stpcpy(p, object ? "}" : "]");
                        V *v = NULL, *w = NULL;
                        unsigned line, column;
                        int r = sd_json_parse(s, 0, &v, &line, &column);
                        printf("depth %d%s = %d at %u:%u, %zu elements", depth, object ? " of objects" : "", r, line, column, sd_json_variant_elements(v));
                        for (int i = 0; i < 3 && r >= 0; i++, v = w, w = NULL) { printf(", in an array %d", sd_json_variant_new_array(&w, &v, 1)); U(v); }
                        puts("");
                        U(v); free(s);
                }
}

static int temporary(const char *text, size_t n) {
        int fd = memfd_create("json", MFD_CLOEXEC);
        if (write(fd, text, n) != (ssize_t) n) abort();
        lseek(fd, 0, SEEK_SET);
        return fd;
}

static void files(void) {
        static const char text[] = "{\"a\":\n1}", nul[] = "{\"a\":\0 1}";
        V *v = NULL;
        unsigned line, column;
        int fd = temporary(text, sizeof(text) - 1), z = temporary(nul, sizeof(nul) - 1), empty = temporary("", 0), pipes[2];
        char path[64];
        snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
        FILE *f = fopen(path, "re");
        P(sd_json_parse_file(f, "name", 0, &v, &line, &column)); show_format(v, SD_JSON_FORMAT_PRETTY | SD_JSON_FORMAT_SOURCE); U(v);
        P(sd_json_parse_file(f, "name", 0, &v, &line, &column)); P(sd_json_parse_file(f, "name", SD_JSON_PARSE_SEEK0, &v, &line, &column)); U(v);
        fseek(f, 5, SEEK_SET); P(sd_json_parse_file(f, NULL, 0, &v, &line, &column)); printf("%u:%u\n", line, column); show("rest", v); U(v);
        P(sd_json_parse_file(NULL, path, 0, &v, NULL, NULL)); U(v);
        P(sd_json_parse_file(NULL, "/nonexistent", 0, &v, NULL, NULL)); P(sd_json_parse_file(NULL, "/", 0, &v, NULL, NULL)); P(sd_json_parse_file(NULL, NULL, 0, &v, NULL, NULL)); P(sd_json_parse_file(NULL, "", 0, &v, NULL, NULL)); P(sd_json_parse_file(NULL, "/dev/null", 0, &v, NULL, NULL));
        int dir = open("/proc/self/fd", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        snprintf(path, sizeof(path), "%d", fd);
        P(sd_json_parse_file_at(NULL, dir, path, 0, &v, NULL, NULL)); show_format(v, 0); U(v); P(sd_json_parse_file_at(NULL, dir, "nonexistent", 0, &v, NULL, NULL)); P(sd_json_parse_file_at(NULL, fd, NULL, 0, &v, NULL, NULL)); U(v); P(sd_json_parse_file_at(NULL, dir, NULL, 0, &v, NULL, NULL)); P(sd_json_parse_file_at(NULL, 999, "x", 0, &v, NULL, NULL)); P(sd_json_parse_file_at(NULL, 999, NULL, 0, &v, NULL, NULL));
        lseek(fd, 0, SEEK_SET);
        P(sd_json_parse_fd("path", fd, 0, &v, &line, &column)); show("fd", v); U(v); P((int) lseek(fd, 0, SEEK_CUR));
        P(sd_json_parse_fd("path", fd, 0, &v, &line, &column)); P(sd_json_parse_fd("path", fd, SD_JSON_PARSE_SEEK0, &v, &line, &column)); U(v);
        P(sd_json_parse_fd("path", fd, SD_JSON_PARSE_REOPEN_FD, &v, &line, &column)); U(v); P(sd_json_parse_fd(NULL, fd, SD_JSON_PARSE_REOPEN_FD | SD_JSON_PARSE_SEEK0, &v, &line, &column)); show("reopened", v); U(v);
        P(sd_json_parse_fd("path", fd, SD_JSON_PARSE_REOPEN_FD | SD_JSON_PARSE_DONATE_FD, &v, &line, &column)); P(fcntl(fd, F_GETFD) >= 0);
        P(sd_json_parse_fd("path", fd, SD_JSON_PARSE_SEEK0 | SD_JSON_PARSE_DONATE_FD, &v, &line, &column)); U(v); P(fcntl(fd, F_GETFD));
        P(sd_json_parse_fd("nul", z, 0, &v, NULL, NULL)); P(sd_json_parse_fd("empty", empty, SD_JSON_PARSE_DONATE_FD, &v, NULL, NULL)); P(fcntl(empty, F_GETFD));
        P(sd_json_parse_fd("x", -1, 0, &v, NULL, NULL)); P(sd_json_parse_fd("x", 999, 0, &v, NULL, NULL)); P(sd_json_parse_fd("x", 999, SD_JSON_PARSE_REOPEN_FD, &v, NULL, NULL)); P(sd_json_parse_fd("x", dir, 0, &v, NULL, NULL));
        int wo = open("/dev/null", O_WRONLY | O_CLOEXEC); P(sd_json_parse_fd("x", wo, 0, &v, NULL, NULL)); P(sd_json_parse_fd("x", wo, SD_JSON_PARSE_DONATE_FD, &v, NULL, NULL)); P(fcntl(wo, F_GETFD));
        if (pipe2(pipes, O_CLOEXEC) == 0) {
                P(write(pipes[1], "[1]", 3)); close(pipes[1]);
                P(sd_json_parse_fd("pipe", pipes[0], SD_JSON_PARSE_SEEK0, &v, NULL, NULL)); P(sd_json_parse_fd("pipe", pipes[0], 0, &v, NULL, NULL)); show_format(v, 0); U(v); close(pipes[0]);
        }
        fclose(f); close(z); close(dir);
}

static char **strv(int n, ...) {
        static char *l[4][16];
        static unsigned i;
        char **p = l[i++ % 4];
        va_list ap;
        va_start(ap, n);
        for (int j = 0; j < n; j++) p[j] = va_arg(ap, char *);
        va_end(ap);
        p[n] = NULL;
        return p;
}

static void edit(void) {
        static const char *const starts[] = { NULL, "null", "{}", "{\"a\":1}", "{\"a\":1,\"b\":2,\"a\":3,\"a longer key\":4}", "[]", "[1,\"x\"]", "\"s\"", "5" };
        sd_id128_t id = SD_ID128_MAKE(01,23,45,67,89,ab,cd,ef,01,23,45,67,89,ab,cd,ef);
        for (size_t i = 0; i < N(starts); i++)
                for (int sensitive = 0; sensitive < 2; sensitive++) {
                        V *v = NULL, *w = NULL, *value = NULL;
                        #define START ({ U(v); if (starts[i]) sd_json_parse_with_source(starts[i], "src", sensitive ? SD_JSON_PARSE_SENSITIVE : 0, &v, NULL, NULL); })
                        #define E(call) do { START; w = sd_json_variant_ref(v); printf("%s: %s = %d, %s\n", starts[i] ? starts[i] : "(null)", #call, call, v == w ? "same" : "other"); show("after", v); show_format(v, SD_JSON_FORMAT_SOURCE | SD_JSON_FORMAT_PRETTY); show_format(w, 0); U(w); } while (0)
                        #define E1(call) do { START; printf("%s: %s = %d, %d\n", starts[i] ? starts[i] : "(null)", #call, call, 0); tree(v, 0); show_format(v, 0); } while (0)
                        sd_json_parse("{\"v\":[true]}", 0, &value, NULL, NULL);
                        E(sd_json_variant_set_field(&v, "a", value)); E(sd_json_variant_set_field(&v, "new", value)); E(sd_json_variant_set_field(&v, "new", NULL)); E(sd_json_variant_set_field(&v, "\xff", value)); E(sd_json_variant_set_field(&v, NULL, value)); E(sd_json_variant_set_field(NULL, "a", value)); E(sd_json_variant_set_field(&v, "self", v));
                        E(sd_json_variant_set_field_string(&v, "a longer key", "text")); E(sd_json_variant_set_field_string(&v, "x", NULL)); E(sd_json_variant_set_field_string(&v, "x", "\xff")); E(sd_json_variant_set_field_id128(&v, "x", id)); E(sd_json_variant_set_field_uuid(&v, "x", id)); E(sd_json_variant_set_field_integer(&v, "x", -5)); E(sd_json_variant_set_field_integer(&v, "x", 0));
                        E(sd_json_variant_set_field_unsigned(&v, "x", UINT64_MAX)); E(sd_json_variant_set_field_boolean(&v, "x", 5)); E(sd_json_variant_set_field_boolean(&v, "x", 0)); E(sd_json_variant_set_field_strv(&v, "x", strv(2, "a", "bb"))); E(sd_json_variant_set_field_strv(&v, "x", NULL)); E(sd_json_variant_set_field_strv(&v, "x", strv(1, "\xff")));
                        E(sd_json_variant_set_fieldb(&v, "x", SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_INTEGER(1), SD_JSON_BUILD_STRING("two")))); E(sd_json_variant_set_fieldbo(&v, "a", SD_JSON_BUILD_PAIR_STRING("k", "v"))); E(sd_json_variant_set_fieldb(&v, "x", SD_JSON_BUILD_LITERAL("{")));
                        E(sd_json_variant_filter(&v, strv(1, "a"))); E(sd_json_variant_filter(&v, strv(3, "x", "b", "a longer key"))); E(sd_json_variant_filter(&v, strv(1, "x"))); E(sd_json_variant_filter(&v, NULL)); E(sd_json_variant_filter(&v, strv(0))); E(sd_json_variant_filter(NULL, NULL)); E(sd_json_variant_filter(&v, strv(3, "a", "b", "a longer key")));
                        E(sd_json_variant_merge_object(&v, value)); E(sd_json_variant_merge_object(&v, NULL)); E(sd_json_variant_merge_object(&v, (V *) 9)); E(sd_json_variant_merge_object(&v, v)); E(sd_json_variant_merge_object(&v, sd_json_variant_by_key(value, "v")));
                        E(sd_json_variant_merge_objectb(&v, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_STRING("a", "A"), SD_JSON_BUILD_PAIR_STRING("z", "Z")))); E(sd_json_variant_merge_objectbo(&v, SD_JSON_BUILD_PAIR_NULL("b"))); E(sd_json_variant_merge_objectb(&v, SD_JSON_BUILD_NULL)); E(sd_json_variant_merge_objectb(&v, SD_JSON_BUILD_STRING("x")));
                        E(sd_json_variant_append_array(&v, value)); E1(sd_json_variant_append_array(&v, value)); E(sd_json_variant_append_array(&v, v)); E1(sd_json_variant_append_array(&v, v)); E(sd_json_variant_append_array(&v, NULL)); E(sd_json_variant_append_array(NULL, value)); E1(sd_json_variant_append_array(&v, sd_json_variant_by_index(v, 0) ?: value));
                        E1(sd_json_variant_append_arrayb(&v, SD_JSON_BUILD_REAL(1.5))); E1(sd_json_variant_append_arraybo(&v, SD_JSON_BUILD_PAIR_STRING("k", "v"))); E1(sd_json_variant_append_arrayb(&v, SD_JSON_BUILD_LITERAL("{"))); E(sd_json_variant_append_array_nodup(&v, value)); E1(sd_json_variant_append_array_nodup(&v, sd_json_variant_by_index(v, 0) ?: value)); E(sd_json_variant_append_array_nodup(NULL, value));
                        E(sd_json_variant_sort(&v)); E(sd_json_variant_normalize(&v)); E(sd_json_variant_sort(NULL)); E(sd_json_variant_normalize(NULL));
                        START; show("find", sd_json_variant_find(v, sd_json_variant_by_index(v, 1))); show("find nothing", sd_json_variant_find(v, value)); show("find NULL", sd_json_variant_find(v, NULL));
                        U(v); U(value);
                }
        V *v = NULL;
        for (int i = 0; i < 40; i++) {
                V *e = NULL;
                sd_json_parse_with_source(i % 3 ? "\"abc\"" : "[1.5,\"a longer string\"]", "e", 0, &e, NULL, NULL);
                printf("append %d = %d", i, sd_json_variant_append_array(&v, e)); U(e);
                V *shared = i % 5 == 4 ? sd_json_variant_ref(sd_json_variant_by_index(v, 0)) : NULL;
                printf(" and %d", sd_json_variant_append_arrayb(&v, SD_JSON_BUILD_INTEGER(i))); printf(", %zu elements, normalized %d, shared %s\n", sd_json_variant_elements(v), sd_json_variant_is_normalized(v), kind(shared)); U(shared);
        }
        show_format(v, 0); tree(v, 0);
        for (size_t i = 0; i < sd_json_variant_elements(v); i++) { V *e = sd_json_variant_ref(sd_json_variant_by_index(v, i)); U(e); }
        U(v);
        static const char *const objects[] = { "{\"c\":1,\"a\":{\"z\":1,\"y\":2},\"b\":[{\"b\":1,\"a\":2}]}", "{\"c\":1.5,\"a\":2}", "{\"b\":1,\"a\":{\"x\":1,\"x\":2}}", "[{\"b\":1,\"a\":2},3]", "[\"d\",1,\"a\",{\"b\":1,\"a\":2},\"c\",3]", "[\"d\",1,\"a\",2]", "[\"b\",{\"b\":1,\"a\":2},\"b\",1,\"b\",2,\"a\",3,\"z\"]", "{\"a\":1,\"b\":{\"c\":[]}}", "{\"b\":1.0,\"a\":[2.0]}", "{\"b\":1,\"a\":2,\"b\":3}", "1.5", "\"x\"" };
        for (size_t i = 0; i < N(objects); i++) {
                P(sd_json_parse(objects[i], 0, &v, NULL, NULL)); printf("sort %d, ", sd_json_variant_sort(&v)); show("sorted", v); show_format(v, 0); printf("normalize %d, ", sd_json_variant_normalize(&v)); show("normalized", v); show_format(v, 0); printf("again %d %d\n", sd_json_variant_sort(&v), sd_json_variant_normalize(&v)); U(v);
        }
}

static int callback(V **ret, const char *name, void *userdata) {
        long n = (long) userdata;
        printf("callback for %s with %ld\n", name ? name : "(null)", n);
        if (n < 0)
                return (int) n;
        if (n == 0)
                return 0;
        if (n == 1)
                return sd_json_variant_new_string(ret, name);
        /* Calls the library again, in the middle of the arguments. */
        return sd_json_build(ret, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_INTEGER("n", n), SD_JSON_BUILD_PAIR_CALLBACK("nested", callback, (void *) (n - 1))));
}

static int two(V **a, V **b, ...) {
        va_list ap;
        va_start(ap, b);
        int r = sd_json_buildv(a, ap);
        printf("first %d", r);
        r = sd_json_buildv(b, ap);
        printf(", second %d, then %d\n", r, va_arg(ap, int));
        va_end(ap);
        return r;
}

static void build(void) {
        V *v = NULL, *w = NULL;
        sd_id128_t id = SD_ID128_MAKE(01,23,45,67,89,ab,cd,ef,01,23,45,67,89,ab,cd,ef);
        #define B(...) do { v = (void *) 99; int r = sd_json_build(&v, __VA_ARGS__); printf("build %.70s = %d\n", #__VA_ARGS__, r); if (r >= 0) { show("built", v); show_format(v, 0); U(v); } else puts(kind(v)); } while (0)
        B(SD_JSON_BUILD_STRING("x")); B(SD_JSON_BUILD_STRING(NULL)); B(SD_JSON_BUILD_STRING("\xff")); B(SD_JSON_BUILD_INTEGER(-7)); B(SD_JSON_BUILD_UNSIGNED(UINT64_MAX)); B(SD_JSON_BUILD_REAL(2.5)); B(SD_JSON_BUILD_REAL(NAN)); B(SD_JSON_BUILD_BOOLEAN(3)); B(SD_JSON_BUILD_NULL);
        B(SD_JSON_BUILD_EMPTY_ARRAY); B(SD_JSON_BUILD_EMPTY_OBJECT); B(SD_JSON_BUILD_LITERAL("[1, {\"a\": 2}]")); B(SD_JSON_BUILD_LITERAL(NULL)); B(SD_JSON_BUILD_LITERAL("[")); B(SD_JSON_BUILD_LITERAL("")); B(SD_JSON_BUILD_VARIANT(NULL));
        B(SD_JSON_BUILD_STRV(strv(3, "a", "b", "a longer string"))); B(SD_JSON_BUILD_STRV(NULL)); B(SD_JSON_BUILD_STRV(strv(1, "\xff"))); B(SD_JSON_BUILD_BASE64("abc", 3)); B(SD_JSON_BUILD_BASE32HEX("abc", 3)); B(SD_JSON_BUILD_HEX("abc", 3)); B(SD_JSON_BUILD_OCTESCAPE("a\n\"", 3)); B(SD_JSON_BUILD_BYTE_ARRAY("abc", 3)); B(SD_JSON_BUILD_BASE64(NULL, 3)); B(SD_JSON_BUILD_BYTE_ARRAY(NULL, 0));
        B(SD_JSON_BUILD_ID128(id)); B(SD_JSON_BUILD_UUID(id));
        P(sd_json_build(&w, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR("one", SD_JSON_BUILD_INTEGER(7)), SD_JSON_BUILD_PAIR("two", SD_JSON_BUILD_REAL(2.0)), SD_JSON_BUILD_PAIR("three", SD_JSON_BUILD_INTEGER(0)))));
        V *array[] = { w, NULL, w, (V *) 1 };
        B(SD_JSON_BUILD_VARIANT(w)); B(SD_JSON_BUILD_VARIANT_ARRAY(array, 4)); B(SD_JSON_BUILD_VARIANT_ARRAY(NULL, 0)); B(SD_JSON_BUILD_VARIANT_ARRAY(NULL, 1)); B(SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_VARIANT(w), SD_JSON_BUILD_VARIANT(sd_json_variant_by_key(w, "two"))));
        /* More of each kind than there are registers */
        B(SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_REAL(1.5), SD_JSON_BUILD_REAL(2.5), SD_JSON_BUILD_INTEGER(-1), SD_JSON_BUILD_REAL(3.5), SD_JSON_BUILD_REAL(4.5), SD_JSON_BUILD_STRING("s"), SD_JSON_BUILD_REAL(5.5), SD_JSON_BUILD_REAL(6.5), SD_JSON_BUILD_REAL(7.5), SD_JSON_BUILD_REAL(8.5), SD_JSON_BUILD_REAL(9.5), SD_JSON_BUILD_UNSIGNED(1), SD_JSON_BUILD_REAL(10.5), SD_JSON_BUILD_BOOLEAN(true), SD_JSON_BUILD_REAL(11.5), SD_JSON_BUILD_NULL));
        B(SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_STRING("s", "text"), SD_JSON_BUILD_PAIR_INTEGER("i", INT64_MIN), SD_JSON_BUILD_PAIR_UNSIGNED("u", 5), SD_JSON_BUILD_PAIR_REAL("r", 0.1), SD_JSON_BUILD_PAIR_BOOLEAN("b", false), SD_JSON_BUILD_PAIR_ARRAY("l", SD_JSON_BUILD_INTEGER(1), SD_JSON_BUILD_INTEGER(2)), SD_JSON_BUILD_PAIR_EMPTY_ARRAY("el"), SD_JSON_BUILD_PAIR_OBJECT("o", SD_JSON_BUILD_PAIR_NULL("n")), SD_JSON_BUILD_PAIR_EMPTY_OBJECT("eo"),
                SD_JSON_BUILD_PAIR_VARIANT("v", w), SD_JSON_BUILD_PAIR_VARIANT_ARRAY("va", array, 2), SD_JSON_BUILD_PAIR_LITERAL("lit", "true"), SD_JSON_BUILD_PAIR_STRV("strv", strv(1, "x")), SD_JSON_BUILD_PAIR_BASE64("b64", "xyz", 2), SD_JSON_BUILD_PAIR_BASE32HEX("b32", "xyz", 2), SD_JSON_BUILD_PAIR_HEX("hex", "xyz", 2), SD_JSON_BUILD_PAIR_OCTESCAPE("oct", "\1", 1), SD_JSON_BUILD_PAIR_BYTE_ARRAY("ba", "xyz", 2), SD_JSON_BUILD_PAIR_ID128("id", id), SD_JSON_BUILD_PAIR_UUID("uuid", id), SD_JSON_BUILD_PAIR_CALLBACK("cb", callback, (void *) 1)));
        B(SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_CONDITION(false, "a", SD_JSON_BUILD_INTEGER(1)), SD_JSON_BUILD_PAIR_CONDITION(true, "b", SD_JSON_BUILD_INTEGER(2)), SD_JSON_BUILD_PAIR_CONDITION(false, "c", SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_CONDITION(false, "x", SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_REAL(1.5), SD_JSON_BUILD_STRING("\xff"))), SD_JSON_BUILD_PAIR_STRV("y", NULL), SD_JSON_BUILD_PAIR_CONDITION(true, "z", SD_JSON_BUILD_NULL))), SD_JSON_BUILD_PAIR("d", SD_JSON_BUILD_EMPTY_ARRAY),
                SD_JSON_BUILD_PAIR_CONDITION(false, "e", SD_JSON_BUILD_VARIANT(w)), SD_JSON_BUILD_PAIR_CONDITION(false, "f", SD_JSON_BUILD_CALLBACK(callback, (void *) -5)), SD_JSON_BUILD_PAIR_CONDITION(false, "g", SD_JSON_BUILD_ID128(id)), SD_JSON_BUILD_PAIR_CONDITION(false, "h", SD_JSON_BUILD_BASE64("a", 1)), SD_JSON_BUILD_PAIR_CONDITION(false, "i", SD_JSON_BUILD_LITERAL("1")), SD_JSON_BUILD_PAIR_CONDITION(false, "\xff", SD_JSON_BUILD_VARIANT_ARRAY(array, 1)), SD_JSON_BUILD_PAIR("last", SD_JSON_BUILD_BOOLEAN(true))));
        B(SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_CONDITION(false, "i", SD_JSON_BUILD_LITERAL("[")))); B(SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR("\xff", SD_JSON_BUILD_NULL))); B(SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR(NULL, SD_JSON_BUILD_NULL)));
        B(SD_JSON_BUILD_CALLBACK(callback, (void *) 1)); B(SD_JSON_BUILD_CALLBACK(callback, NULL)); B(SD_JSON_BUILD_CALLBACK(NULL, NULL)); B(SD_JSON_BUILD_CALLBACK(callback, (void *) -4711)); B(SD_JSON_BUILD_CALLBACK(callback, (void *) 5));
        B(SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_ARRAY("name", SD_JSON_BUILD_CALLBACK(callback, (void *) 1), SD_JSON_BUILD_CALLBACK(callback, (void *) 1)), SD_JSON_BUILD_PAIR_CALLBACK("x", callback, NULL), SD_JSON_BUILD_PAIR_CONDITION(true, "y", SD_JSON_BUILD_CALLBACK(callback, (void *) 1))));
        /* What the macros do not allow */
        B(_SD_JSON_BUILD_ARRAY_END); B(_SD_JSON_BUILD_OBJECT_END); B(_SD_JSON_BUILD_PAIR, "x"); B(_SD_JSON_BUILD_PAIR_CONDITION, 1, "x"); B(_SD_JSON_BUILD_OBJECT_BEGIN, _SD_JSON_BUILD_ARRAY_END); B(_SD_JSON_BUILD_OBJECT_BEGIN, _SD_JSON_BUILD_STRING, "x"); B(_SD_JSON_BUILD_ARRAY_BEGIN, _SD_JSON_BUILD_OBJECT_END); B(_SD_JSON_BUILD_ARRAY_BEGIN, _SD_JSON_BUILD_PAIR, "x"); B(_SD_JSON_BUILD_OBJECT_BEGIN, _SD_JSON_BUILD_PAIR, "x", _SD_JSON_BUILD_OBJECT_END); B(_SD_JSON_BUILD_OBJECT_BEGIN, _SD_JSON_BUILD_PAIR, "x", _SD_JSON_BUILD_PAIR, "y"); B(_SD_JSON_BUILD_OBJECT_BEGIN, _SD_JSON_BUILD_ARRAY_BEGIN);
        P(sd_json_build(NULL, SD_JSON_BUILD_NULL)); P(sd_json_buildo(&v, SD_JSON_BUILD_PAIR_STRING("a", "b"))); show_format(v, 0); U(v);
        V *a = NULL, *b = NULL;
        two(&a, &b, SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_REAL(1.5), SD_JSON_BUILD_STRING("x")), SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_REAL("r", 2.5)), 4711); show_format(a, 0); show_format(b, 0); U(a); U(b);
        P(sd_json_buildo(&v, SD_JSON_BUILD_PAIR_VARIANT("a", w), SD_JSON_BUILD_PAIR_VARIANT("b", w))); U(w); tree(v, 0); U(v);
}

struct target {
        bool b; int ib, tri; int64_t i64; uint64_t u64; uint32_t u32; int32_t i32; uint16_t u16; int16_t i16; uint8_t u8; int8_t i8; double d; uid_t uid; sd_id128_t id; int sig; char *s; const char *cs; char **l; V *v, *vn;
};

static void show_target(const struct target *t) {
        printf("  b %d ib %d tri %d i64 %lld u64 %llu u32 %u i32 %d u16 %u i16 %d u8 %u i8 %d d %a uid %u id " SD_ID128_FORMAT_STR " sig %d s %s cs %s v %s vn %s l", t->b, t->ib, t->tri, (long long) t->i64, (unsigned long long) t->u64, t->u32, t->i32, t->u16, t->i16, t->u8, t->i8, t->d, t->uid, SD_ID128_FORMAT_VAL(t->id), t->sig, t->s ?: "(null)", t->cs ?: "(null)", kind(t->v), kind(t->vn));
        if (!t->l) printf(" (null)");
        for (char **i = t->l; i && *i; i++) printf(" [%s]", *i);
        puts("");
}

static void done_target(struct target *t) {
        free(t->s); for (char **i = t->l; i && *i; i++) free(*i); free(t->l); U(t->v); *t = (struct target) {};
}

static int print_field(const char *name, V *v, sd_json_dispatch_flags_t flags, void *userdata) {
        printf("  %s flags %lld userdata %s: ", name, (long long) flags, userdata ? "set" : "NULL"); show_format(v, 0);
        return !strncmp(name, "bad", 3) ? -4711 : 7;
}

static void dispatch(void) {
        #define T(field, f) { #field, _SD_JSON_VARIANT_TYPE_INVALID, sd_json_dispatch_##f, offsetof(struct target, field), 0 }
        static const sd_json_dispatch_field table[] = {
                T(b, stdbool), T(ib, intbool), T(tri, tristate), T(i64, int64), T(u64, uint64), T(u32, uint32), T(i32, int32), T(u16, uint16), T(i16, int16), T(u8, uint8), T(i8, int8), T(d, double), T(uid, uid_gid), T(id, id128), T(sig, signal), T(s, string), T(cs, const_string), T(l, strv), T(v, variant), T(vn, variant_noref), {} };
        static const char *const values[] = { "null", "true", "false", "0", "1", "-1", "127", "128", "-128", "-129", "255", "256", "32767", "32768", "-32769", "65535", "65536", "2147483647", "2147483648", "-2147483649", "4294967295", "4294967296", "9223372036854775808", "18446744073709551615", "18446744073709551616", "1.0", "1.5", "-5.0", "1e300", "\"\"", "\"5\"", "\"-5\"", "\" 7\"", "\"0x10\"", "\"5x\"", "\"1.5\"", "\"nan\"", "\"-inf\"", "\"Infinity\"", "\"SIGTERM\"", "\"HUP\"", "\"RTMIN+2\"", "\"65\"", "\"text\"",
                "\"a\\nb\"", "\"a`$b\"", "\"glob*\"", "\"\\u00e4\"", "\"0123456789abcdef0123456789abcdef\"", "\"01234567-89ab-cdef-0123-456789abcdef\"", "\"99999999999999999999\"", "[]", "[\"a\",\"b\"]", "[\"a\",1]", "[\"a\\nb\"]", "{}", "{\"x\":1}" };
        static const sd_json_dispatch_flags_t all_flags[] = { 0, SD_JSON_PERMISSIVE, SD_JSON_STRICT, SD_JSON_LOG, SD_JSON_LOG | SD_JSON_DEBUG, SD_JSON_LOG | SD_JSON_WARNING, SD_JSON_LOG | SD_JSON_PERMISSIVE, SD_JSON_NULLABLE, SD_JSON_REFUSE_NULL, SD_JSON_RELAX };
        for (size_t i = 0; i < N(values); i++)
                for (size_t j = 0; table[j].name; j++) {
                        V *v = NULL, *o = NULL;
                        sd_json_parse_with_source(values[i], j % 3 == 1 ? "file" : NULL, 0, &v, NULL, NULL);
                        if (j % 3 == 2) { V *w = NULL; sd_json_build(&w, SD_JSON_BUILD_LITERAL(values[i])); U(v); v = w; }
                        sd_json_build(&o, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_VARIANT(table[j].name, v)));
                        for (size_t k = 0; k < N(all_flags); k++) {
                                struct target t = { .u8 = 9, .u16 = 9, .u32 = 9, .i64 = 9, .d = 9, .s = strdup("old"), .cs = "old", .sig = 9 };
                                const char *bad = "(untouched)";
                                int r = sd_json_dispatch_full(o, table, NULL, all_flags[k], &t, &bad);
                                printf("%s = %s flags %lld: %d %s\n", table[j].name, values[i], (long long) all_flags[k], r, bad ?: "(null)");
                                show_target(&t); done_target(&t);
                                /* Directly, as other callbacks do it. The place is aligned for everything. */
                                union { char bytes[16]; void *p; } place = {};
                                if (j >= 15) continue;
                                printf("  %d", table[j].callback(k % 2 ? "name" : NULL, v, all_flags[k], &place));
                                for (size_t b = 0; b < 16; b++) printf(" %02x", (unsigned char) place.bytes[b]);
                                puts("");
                        }
                        U(o); U(v);
                }
        for (size_t j = 0; table[j].name; j++) printf("%s: %d %d %d\n", table[j].name, table[j].callback("n", NULL, 0, &j), table[j].callback("n", (V *) 3, 0, NULL), table[j].callback(NULL, NULL, 0, NULL));
        P(sd_json_dispatch_unsupported("n", (V *) 3, 0, NULL)); P(sd_json_dispatch_unsupported(NULL, NULL, SD_JSON_LOG, NULL)); P(sd_json_dispatch_unsupported("x", (V *) 1, SD_JSON_LOG, NULL));
        /* The same text stays where it is. */
        char *s = strdup("same"), *before = s; V *v = NULL; sd_json_variant_new_string(&v, "same"); P(sd_json_dispatch_string("x", v, 0, &s)); P(s == before); U(v); sd_json_variant_new_string(&v, "other"); P(sd_json_dispatch_string("x", v, 0, &s)); puts(s); U(v); P(sd_json_dispatch_string("x", (V *) 3, 0, &s)); P(s == NULL);
        char **l = NULL; sd_json_build(&v, SD_JSON_BUILD_STRV(strv(2, "a", "b"))); P(sd_json_dispatch_strv("x", v, 0, &l)); P(l && !strcmp(l[1], "b")); U(v); P(sd_json_dispatch_strv("x", (V *) 8, 0, &l)); P(l == NULL); P(sd_json_dispatch_strv("x", (V *) 7, 0, &l)); P(l && l[0] && !l[0][0]); P(sd_json_dispatch_strv("x", (V *) 3, 0, &l)); P(l == NULL);

        static const sd_json_dispatch_field typed[] = {
                { "string", SD_JSON_VARIANT_STRING, print_field, 0, 0 }, { "number", SD_JSON_VARIANT_NUMBER, print_field, 8, SD_JSON_PERMISSIVE }, { "must", SD_JSON_VARIANT_OBJECT, print_field, 0, SD_JSON_MANDATORY }, { "nullable", SD_JSON_VARIANT_ARRAY, print_field, 0, SD_JSON_NULLABLE },
                { "notnull", _SD_JSON_VARIANT_TYPE_INVALID, print_field, 0, SD_JSON_REFUSE_NULL }, { "nothing", _SD_JSON_VARIANT_TYPE_INVALID, NULL, 0, 0 }, { "bad", _SD_JSON_VARIANT_TYPE_INVALID, print_field, 0, 0 }, { "badok", _SD_JSON_VARIANT_TYPE_INVALID, print_field, 0, SD_JSON_PERMISSIVE }, {} };
        static const sd_json_dispatch_field any[] = { { "first", SD_JSON_VARIANT_STRING, print_field, 0, 0 }, { (const char *) UINTPTR_MAX, _SD_JSON_VARIANT_TYPE_INVALID, print_field, 0, 0 }, {} };
        static const char *const objects[] = { "{}", "{\"must\":{}}", "{\"must\":1}", "{\"must\":{},\"string\":1}", "{\"must\":{},\"number\":\"x\"}", "{\"must\":{},\"number\":1.5,\"nullable\":null}", "{\"must\":{},\"nullable\":3}", "{\"must\":{},\"notnull\":null}", "{\"must\":{},\"notnull\":1,\"nothing\":2}", "{\"must\":{},\"string\":\"a\",\"string\":\"b\"}", "{\"must\":{},\"number\":1,\"number\":2}",
                "{\"must\":{},\"bad\":1}", "{\"must\":{},\"badok\":1,\"nothing\":1}", "{\"must\":{},\"unknown\":1}", "{\"unknown\":1}", "[]", "1", "null", "{\"bad thing\":1,\"must\":{}}", "{\"first\":\"x\",\"other\":1}", "{\"other\":1}", "{\"first\":1}" };
        for (size_t i = 0; i < N(objects); i++) {
                sd_json_parse_with_source(objects[i], "obj", 0, &v, NULL, NULL);
                static const sd_json_dispatch_flags_t f[] = { 0, SD_JSON_PERMISSIVE, SD_JSON_ALLOW_EXTENSIONS, SD_JSON_LOG, SD_JSON_LOG | SD_JSON_PERMISSIVE, SD_JSON_LOG | SD_JSON_WARNING, SD_JSON_MANDATORY };
                for (size_t k = 0; k < N(f); k++)
                        for (int with_bad = 0; with_bad < 2; with_bad++) {
                                const char *bad = "(untouched)"; char data[64];
                                printf("%s flags %lld\n", objects[i], (long long) f[k]);
                                int r = sd_json_dispatch_full(v, typed, with_bad ? print_field : NULL, f[k], data, &bad);
                                printf("  = %d, bad %s\n", r, bad ?: "(null)");
                                bad = "(untouched)"; r = sd_json_dispatch_full(v, any, NULL, f[k], NULL, &bad); printf("  any = %d, bad %s\n", r, bad == (const char *) UINTPTR_MAX ? "(max)" : bad ?: "(null)");
                                P(sd_json_dispatch(v, typed, f[k], data)); P(sd_json_dispatch(v, NULL, f[k], NULL)); P(sd_json_dispatch_full(v, NULL, NULL, f[k], NULL, NULL));
                        }
                U(v);
        }
        P(sd_json_dispatch(NULL, NULL, 0, NULL)); P(sd_json_dispatch(NULL, typed, 0, NULL));
}

static void out(void) {
        static const char *const texts[] = { "\"\"", "\"YWJj\"", "\"YWI=\"", "\"YQ==\"", "\"YQ=\"", "\"YR==\"", "\"Y W\\nJj\"", "\"YWJj*\"", "\"YQ==x\"", "\"6162\"", "\"616\"", "\"61 62\"", "\"6g\"", "\"FFfe\"", "[]", "[\"a\",\"\",\"b\"]", "[\"a\",1]", "null", "{}", "5" };
        for (size_t i = 0; i < N(texts); i++)
                for (int sensitive = 0; sensitive < 2; sensitive++) {
                        V *v = NULL; void *p = (void *) 1; size_t n = 99; char **l = (void *) 1;
                        sd_json_parse(texts[i], sensitive, &v, NULL, NULL);
                        int r = sd_json_variant_unbase64(v, &p, &n); printf("%s: unbase64 %d", texts[i], r); if (r >= 0) { printf(" %zu, NUL after %d:", n, ((char *) p)[n] == 0); for (size_t j = 0; j < n; j++) printf(" %02x", ((unsigned char *) p)[j]); free(p); } else printf(" %s %zu", p == (void *) 1 ? "(untouched)" : "?", n);
                        p = (void *) 1; n = 99; r = sd_json_variant_unhex(v, &p, &n); printf(", unhex %d", r); if (r >= 0) { printf(" %zu, NUL after %d:", n, ((char *) p)[n] == 0); for (size_t j = 0; j < n; j++) printf(" %02x", ((unsigned char *) p)[j]); free(p); } else printf(" %s %zu", p == (void *) 1 ? "(untouched)" : "?", n);
                        r = sd_json_variant_strv(v, &l); printf(", strv %d", r); if (r >= 0) { for (char **j = l; *j; j++) { printf(" [%s]", *j); free(*j); } free(l); } else printf(" %s", l == (void *) 1 ? "(untouched)" : "?");
                        printf(", NULL %d %d %d\n", sd_json_variant_unbase64(v, NULL, NULL), sd_json_variant_unhex(v, NULL, NULL), sd_json_variant_strv(v, NULL)); U(v);
                }
        char **l; P(sd_json_variant_strv(NULL, &l)); P(l[0] == NULL); free(l); P(sd_json_variant_unbase64(NULL, NULL, NULL)); P(sd_json_variant_unhex(NULL, NULL, NULL));
}

static void sensitive(void) {
        V *v = NULL, *w = NULL;
        sd_json_variant_sensitive(NULL); sd_json_variant_sensitive((V *) 1); P(sd_json_variant_is_sensitive((V *) 1));
        P(sd_json_parse("{\"a\":{\"b\":[\"a longer string\",\"short\",1]},\"c\":2}", 0, &v, NULL, NULL)); tree(v, 0);
        sd_json_variant_sensitive(sd_json_variant_by_index(sd_json_variant_by_key(sd_json_variant_by_key(v, "a"), "b"), 0)); tree(v, 0); P(sd_json_variant_is_sensitive_recursive(v)); tree(v, 0); U(v);
        P(sd_json_build(&v, SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_STRING("a longer string"), SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_STRING("x"))))); sd_json_variant_sensitive(sd_json_variant_by_index(v, 1)); tree(v, 0); U(v);
        P(sd_json_build(&v, SD_JSON_BUILD_STRING("a secret"))); sd_json_variant_sensitive(v); P(sd_json_build(&w, SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_VARIANT("k", v)))); tree(w, 0);
        /* Its own copy stays, and is not sensitive if only the object that has it is. */
        const char *s = sd_json_variant_string(v); sd_json_variant_ref(v); U(w); puts(s); sd_json_variant_unref(v); puts(s); U(v);
        P(sd_json_variant_new_string(&v, "inner text")); P(sd_json_variant_new_array(&w, &v, 1)); sd_json_variant_sensitive(w); P(sd_json_variant_is_sensitive(v)); U(w); P(sd_json_variant_is_sensitive(v)); puts(sd_json_variant_string(v)); U(v);
}

int main(int argc, char *argv[]) {
        static const struct { const char *name; void (*f)(void); } all[] = { { "constructors", constructors }, { "access", access_ }, { "equality", equality }, { "formats", formats }, { "parse", parse }, { "files", files }, { "edit", edit }, { "build", build }, { "dispatch", dispatch }, { "out", out }, { "sensitive", sensitive } };
        setvbuf(stdout, NULL, _IOFBF, 1 << 16);
        unsetenv("SYSTEMD_COLORS"); unsetenv("NO_COLOR"); unsetenv("COLORTERM"); setenv("TERM", "dumb", 1);
        for (size_t i = 0; i < N(all); i++)
                if (argc < 2 || !strcmp(argv[1], all[i].name)) { printf("== %s\n", all[i].name); all[i].f(); }
        return 0;
}
