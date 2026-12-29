/* sd-json-random.c [SEED [ROUNDS [FILE...]]]: random texts and random changes to random variants. Prints every result, to compare the output with each
 * library. FILES are texts to start from. */
#define _GNU_SOURCE
#include <float.h>
#include <inttypes.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <systemd/sd-json.h>

typedef sd_json_variant V;
#define N(a) (sizeof(a) / sizeof(*(a)))
#define U(v) (v = sd_json_variant_unref(v))

static uint64_t state;
static uint64_t rnd(void) { /* splitmix64 */
        uint64_t z = state += 0x9e3779b97f4a7c15;
        z = (z ^ z >> 30) * 0xbf58476d1ce4e5b9; z = (z ^ z >> 27) * 0x94d049bb133111eb;
        return z ^ z >> 31;
}
static unsigned below(unsigned n) { return rnd() % n; }

/* Not the text itself, that would be too long, but enough to see that it is another one. */
static void digest(const char *s) {
        uint64_t h = 1469598103934665603;
        for (const char *p = s; *p; p++) h = (h ^ (unsigned char) *p) * 1099511628211;
        printf(" %016" PRIx64, h);
        if (strlen(s) < 60) printf(" %s", s);
}

static void show(V *v) {
        static const sd_json_format_flags_t flags[] = { 0, SD_JSON_FORMAT_PRETTY | SD_JSON_FORMAT_SOURCE, SD_JSON_FORMAT_CENSOR_SENSITIVE, SD_JSON_FORMAT_PRETTY };
        char *s = NULL;
        int r = sd_json_variant_format(v, flags[below(N(flags))], &s);
        printf("  %d", r);
        if (r >= 0) digest(s);
        printf(" %d%d%d\n", sd_json_variant_is_normalized(v), sd_json_variant_is_sorted(v), sd_json_variant_is_sensitive_recursive(v));
        free(s);
}

static size_t put(char *p, const char *s) { size_t n = strlen(s); memcpy(p, s, n); return n; }

/* Mostly valid. There has to be room for 64 bytes for each level and element. */
static size_t text(char *p, unsigned depth) {
        static const char *const scalars[] = { "null", "true", "false", "0", "1", "-1", "0.5", "1e3", "\"\"", "\"a\"", "\"\\u00e4\\n\"", "\"1234567\"", "\"12345678\"", "18446744073709551615", "-9223372036854775808", "1.0", "\"\xc3\xa4\xe2\x82\xac\"", "1e-7", "\"\\ud83d\\ude00\"" };
        static const char *const keys[] = { "\"a\"", "\"b\"", "\"c\"", "\"\"", "\"a longer key\"", "\"\\u0061\"", "\"z\"" };
        static const char *const spaces[] = { "", "", "", " ", "\n", "\t ", "\r\n" };
        size_t n = put(p, spaces[below(N(spaces))]);
        unsigned kind = below(depth > 5 ? 6 : 10);
        if (kind < 5) n += put(p + n, scalars[below(N(scalars))]);
        else if (kind == 5) {
                union { uint64_t u; double d; } x = { rnd() };
                switch (below(5)) {
                case 0: n += sprintf(p + n, "%" PRIu64, x.u >> below(64)); break;
                case 1: n += sprintf(p + n, "%" PRIi64, (int64_t) x.u >> below(64)); break;
                case 2: n += sprintf(p + n, "%.*g", below(20) + 1, isfinite(x.d) ? x.d : 1.5); break;
                case 3: n += sprintf(p + n, "%u.%ue%d", below(1000), below(100000), (int) below(640) - 330); break;
                default: n += sprintf(p + n, "%.17g", (double) (x.u >> below(64)) / (1u << below(20))); break;
                }
        } else {
                unsigned m = below(6);
                int object = kind > 7;
                p[n++] = object ? '{' : '[';
                for (unsigned i = 0; i < m; i++) {
                        if (i) p[n++] = ',';
                        if (object) { n += put(p + n, keys[below(N(keys))]); n += put(p + n, spaces[below(N(spaces))]); p[n++] = ':'; }
                        n += text(p + n, depth + 1);
                }
                p[n++] = object ? '}' : ']';
        }
        return n + put(p + n, spaces[below(N(spaces))]);
}

static size_t mutate(char *p, size_t n) {
        static const char interesting[] = "{}[]:,\"\\u0123456789.eE+-tfn \n\x7f\x80\xc3\xa4\xff";
        for (unsigned i = below(4) + 1; i && n; i--) {
                size_t at = below(n);
                switch (below(5)) {
                case 0: p[at] = rnd(); break;
                case 1: p[at] = interesting[below(sizeof(interesting) - 1)]; break;
                case 2: memmove(p + at, p + at + 1, n - at - 1); n--; break;
                case 3: { size_t l = below(n - at) + 1; if (l > 30) l = 30; memmove(p + at + l, p + at, n - at); n += l; break; }
                default: n = at; break;
                }
        }
        return n;
}

static int visit(const char *name, V *v, sd_json_dispatch_flags_t flags, void *userdata) { return below(8) ? 0 : -5; }

int main(int argc, char *argv[]) {
        state = argc > 1 ? strtoull(argv[1], NULL, 0) : 1;
        unsigned rounds = argc > 2 ? strtoul(argv[2], NULL, 0) : 30000;
        size_t size = 16 << 20;
        char *p = malloc(size);
        V *pool[16] = {};
        setvbuf(stdout, NULL, _IOFBF, 1 << 16);
        for (unsigned round = 0; round < rounds; round++) {
                size_t n;
                if (argc > 3 && below(2)) {
                        FILE *f = fopen(argv[3 + below(argc - 3)], "re");
                        n = fread(p, 1, 1 << 20, f);
                        fclose(f);
                } else
                        n = text(p, 0);
                if (below(3) == 0) n = mutate(p, n);
                p[n] = 0;
                char *exact = strdup(p); /* so that reading beyond the end can be noticed */
                V **slot = &pool[below(N(pool))], *v = NULL;
                unsigned line = 0, column = 0;
                int r;
                if (below(4)) {
                        r = sd_json_parse_with_source(exact, below(2) ? "src" : NULL, below(16), &v, &line, &column);
                        printf("%u parse %d %u:%u", round, r, line, column);
                } else {
                        const char *q = exact;
                        r = sd_json_parse_continue(&q, below(4), &v, &line, &column);
                        printf("%u continue %d %u:%u at %td", round, r, line, column, q - exact);
                }
                show(v);
                if (r >= 0) { U(*slot); *slot = v; }
                free(exact);

                V *other = pool[below(N(pool))], *held = sd_json_variant_ref(sd_json_variant_by_index(other, below(6)));
                /* No empty one: C crashes when it compares objects with such a key that was not parsed. */
                static const char *const keys[] = { "a", "b", "c", "A", "a longer key", "z", "new" };
                const char *key = keys[below(N(keys))];
                union { uint64_t u; double d; } x = { rnd() };
                switch (below(16)) {
                case 0: r = sd_json_variant_set_field(slot, key, held); break;
                case 1: r = sd_json_variant_append_array(slot, held); break;
                case 2: r = sd_json_variant_append_array_nodup(slot, held); break;
                case 3: r = sd_json_variant_merge_object(slot, held); break;
                case 4: r = sd_json_variant_merge_object(slot, other); break;
                case 5: r = sd_json_variant_sort(slot); break;
                case 6: r = sd_json_variant_filter(slot, (char *[]) { (char *) key, (char *) "b", NULL }); break;
                case 7: if (below(8) == 0) sd_json_variant_sensitive(held); r = 0; break;
                case 8: r = sd_json_variant_equal(held, *slot) * 2 + sd_json_variant_equal(sd_json_variant_by_key(other, key), sd_json_variant_by_key(*slot, key)); break;
                case 9: r = sd_json_build(&v, SD_JSON_BUILD_ARRAY(SD_JSON_BUILD_VARIANT(held), SD_JSON_BUILD_REAL(x.d), SD_JSON_BUILD_VARIANT(*slot), SD_JSON_BUILD_OBJECT(SD_JSON_BUILD_PAIR_CONDITION(x.u & 1, key, SD_JSON_BUILD_VARIANT(other)), SD_JSON_BUILD_PAIR_REAL("r", ldexp(x.u, -(int) below(80)))))); U(*slot); *slot = v; break;
                case 10: r = sd_json_variant_set_field_strv(slot, key, (char *[]) { (char *) "one", (char *) "and a longer one", NULL }); break;
                case 11: { const char *bad = "-"; static const sd_json_dispatch_field t[] = { { "a", SD_JSON_VARIANT_NUMBER, visit, 0, SD_JSON_NULLABLE }, { "b", _SD_JSON_VARIANT_TYPE_INVALID, visit, 0, SD_JSON_MANDATORY }, { "", SD_JSON_VARIANT_STRING, NULL, 0, 0 }, {} };
                        r = sd_json_dispatch_full(*slot, t, below(2) ? visit : NULL, below(2) ? SD_JSON_PERMISSIVE : below(2) ? SD_JSON_ALLOW_EXTENSIONS : 0, NULL, &bad); printf(" bad %s", bad ?: "(null)"); break; }
                case 12: r = sd_json_variant_find(*slot, held) == NULL; break;
                case 13: r = sd_json_variant_append_arrayb(slot, SD_JSON_BUILD_VARIANT(*slot)); break;
                /* An array of odd pairs is sorted by address, which differs from run to run. */
                case 14: r = sd_json_variant_is_object(*slot) ? sd_json_variant_sort(slot) : 0; break;
                default: r = sd_json_variant_set_field_unsigned(slot, key, x.u); break;
                }
                printf(" => %d", r);
                show(*slot);
                U(held);
                /* They grow without an end otherwise. */
                if (sd_json_variant_elements(*slot) > 60 || below(12) == 0) U(*slot);
        }
        for (size_t i = 0; i < N(pool); i++) U(pool[i]);
        free(p);
        return 0;
}
