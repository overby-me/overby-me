/* sd-varlink-idl.c [ROUNDS [FILE...]]: formats and parses interfaces, those that programs define with the macros of the header and texts with and without
 * mistakes, and prints every result. Run once with each library and compare. FILES are texts to start from. */
#define _GNU_SOURCE
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <systemd/sd-varlink-idl.h>

#define N(a) (sizeof(a) / sizeof(*(a)))
#define P(call) printf("%s = %lld\n", #call, (long long) (call))

static SD_VARLINK_DEFINE_ENUM_TYPE(Color, SD_VARLINK_FIELD_COMMENT("The first"), SD_VARLINK_DEFINE_ENUM_VALUE(red), SD_VARLINK_FIELD_COMMENT("One"), SD_VARLINK_FIELD_COMMENT("and two"), SD_VARLINK_DEFINE_ENUM_VALUE(green));
static SD_VARLINK_DEFINE_STRUCT_TYPE(Thing, SD_VARLINK_DEFINE_FIELD(name, SD_VARLINK_STRING, 0), SD_VARLINK_DEFINE_FIELD(number, SD_VARLINK_INT, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_FIELD_BY_TYPE(color, Color, SD_VARLINK_ARRAY | SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_FIELD(reals, SD_VARLINK_FLOAT, SD_VARLINK_MAP));
static SD_VARLINK_DEFINE_METHOD_FULL(Do, SD_VARLINK_SUPPORTS_MORE | SD_VARLINK_REQUIRES_UPGRADE, SD_VARLINK_FIELD_COMMENT("A long comment that has to be broken into several lines if there are not enough columns for it, \xc3\xa4 \xe2\x82\xac \xf0\x9f\x98\x80\nand a second line\n\n  that is indented   "),
        SD_VARLINK_DEFINE_INPUT_BY_TYPE(thing, Thing, 0), SD_VARLINK_DEFINE_INPUT(any, SD_VARLINK_ANY, SD_VARLINK_NULLABLE), SD_VARLINK_DEFINE_OUTPUT(ok, SD_VARLINK_BOOL, 0), SD_VARLINK_DEFINE_OUTPUT(object, SD_VARLINK_OBJECT, SD_VARLINK_ARRAY), SD_VARLINK_FIELD_COMMENT("After all"));
static SD_VARLINK_DEFINE_METHOD_FULL(Watch, SD_VARLINK_REQUIRES_MORE | SD_VARLINK_SUPPORTS_MORE | SD_VARLINK_SUPPORTS_UPGRADE);
static SD_VARLINK_DEFINE_METHOD(Nothing);
static SD_VARLINK_DEFINE_ERROR(Broken, SD_VARLINK_DEFINE_FIELD(why, SD_VARLINK_STRING, SD_VARLINK_NULLABLE));
static SD_VARLINK_DEFINE_ERROR(Empty);
static const sd_varlink_symbol anonymous_struct = { .symbol_type = SD_VARLINK_STRUCT_TYPE, .fields = { SD_VARLINK_DEFINE_FIELD(x, SD_VARLINK_INT, 0), {} } };
static const sd_varlink_symbol anonymous_enum = { .symbol_type = SD_VARLINK_ENUM_TYPE, .fields = { SD_VARLINK_DEFINE_ENUM_VALUE(one), SD_VARLINK_DEFINE_ENUM_VALUE(two), {} } };
static SD_VARLINK_DEFINE_STRUCT_TYPE(Nested, { .name = "inner", .field_type = SD_VARLINK_STRUCT, .symbol = &anonymous_struct }, { .name = "kind", .field_type = SD_VARLINK_ENUM, .symbol = &anonymous_enum, .field_flags = SD_VARLINK_ARRAY });
static SD_VARLINK_DEFINE_INTERFACE(example, "org.example.Test", SD_VARLINK_INTERFACE_COMMENT("About the interface"), &vl_type_Thing, SD_VARLINK_SYMBOL_COMMENT("About the color"), SD_VARLINK_SYMBOL_COMMENT("with \\ backslashes \\\\ and \"quotes\""), &vl_type_Color,
        &vl_method_Do, &vl_error_Broken, SD_VARLINK_INTERFACE_COMMENT("More about it"), &vl_method_Nothing, SD_VARLINK_SYMBOL_COMMENT("Nobody has this comment"), SD_VARLINK_INTERFACE_COMMENT("\n\n"), &vl_error_Empty, &vl_type_Nested, &vl_method_Watch);
static SD_VARLINK_DEFINE_INTERFACE(nothing, "x");
static SD_VARLINK_DEFINE_INTERFACE(bytes, "org.bytes", SD_VARLINK_INTERFACE_COMMENT("no \xff text \\ but\nbytes"), &vl_error_Empty);

static void show(const sd_varlink_interface *i) {
        static const size_t cols[] = { SIZE_MAX, 0, 1, 10, 20, 40, 79 };
        static const sd_varlink_idl_format_flags_t flags[] = { 0, SD_VARLINK_IDL_FORMAT_COLOR, SD_VARLINK_IDL_FORMAT_COLOR_AUTO };
        for (size_t c = 0; c < N(cols); c++)
                for (size_t f = 0; f < N(flags); f++) {
                        char *s = (void *) 1;
                        int r = sd_varlink_idl_format_full(i, flags[f], cols[c], &s);
                        printf("-- format %zd %lld = %d\n%s\n", (ssize_t) cols[c], (long long) flags[f], r, r < 0 ? s == (void *) 1 ? "(untouched)" : "?" : s);
                        if (r >= 0) free(s);
                        printf("-- dump = %d\n", sd_varlink_idl_dump(f ? stdout : NULL, i, flags[f], cols[c]));
                }
}

/* All that a parsed interface consists of. */
static void structure(const sd_varlink_interface *i) {
        printf("interface %s flags %lld\n", i->name, (long long) i->interface_flags);
        for (const sd_varlink_symbol *const *s = i->symbols; *s; s++) {
                printf(" symbol %s type %lld flags %lld\n", (*s)->name ?: "(null)", (long long) (*s)->symbol_type, (long long) (*s)->symbol_flags);
                for (const sd_varlink_field *f = (*s)->fields; f->field_type; f++) {
                        printf("  field %s type %lld flags %lld direction %lld named %s", f->name, (long long) f->field_type, (long long) f->field_flags, (long long) f->field_direction, f->named_type ?: "(null)");
                        printf(" symbol %s type %lld\n", f->symbol ? f->symbol->name ?: "(anonymous)" : "(null)", f->symbol ? (long long) f->symbol->symbol_type : 0);
                }
        }
}

static void parse(const char *text, int verbose) {
        sd_varlink_interface *i = NULL;
        unsigned line = 1, column = 1;
        int r = sd_varlink_idl_parse(text, &line, &column, &i);
        printf("parse %.40s = %d at %u:%u\n", text, r, line, column);
        if (r < 0)
                return;
        structure(i);
        char *s = NULL;
        r = sd_varlink_idl_format(i, &s);
        printf("%d\n%s", r, verbose && r >= 0 ? s : "");
        sd_varlink_interface *j = NULL;
        line = column = 5;
        printf("again %d", sd_varlink_idl_parse(s, &line, &column, &j));
        printf(" at %u:%u\n", line, column);
        char *t = NULL;
        if (j) { r = sd_varlink_idl_format(j, &t); printf("format %d same %d\n", r, !strcmp(s, t)); }
        free(s); free(t);
        printf("free %p %p\n", (void *) sd_varlink_interface_free(i), (void *) sd_varlink_interface_free(j));
}

static uint64_t state = 1;
static unsigned below(unsigned n) { uint64_t z = state += 0x9e3779b97f4a7c15; z = (z ^ z >> 30) * 0xbf58476d1ce4e5b9; z = (z ^ z >> 27) * 0x94d049bb133111eb; return (z ^ z >> 31) % n; }

int main(int argc, char *argv[]) {
        unsigned rounds = argc > 1 ? strtoul(argv[1], NULL, 0) : 3000;
        setvbuf(stdout, NULL, _IOFBF, 1 << 16);
        unsetenv("SYSTEMD_COLORS"); unsetenv("COLORTERM"); setenv("TERM", "dumb", 1);
        show(&vl_interface_example); show(&vl_interface_nothing); show(&vl_interface_bytes);
        P(sd_varlink_idl_dump(stdout, NULL, 0, 0)); P(sd_varlink_idl_format(NULL, NULL)); P(sd_varlink_interface_free(NULL)); P(sd_varlink_idl_parse("interface a", NULL, NULL, NULL));

        #define I "interface a.b\n"
        static const char *const texts[] = { "", " ", "x", "interface", "interface ", "interface\n\n a.b", "interface a.b", "interface a b", "interface a.b-c.D9\n", "interface a_b", "# c\ninterface a", "#c\n#  d\n#\ninterface a", "# \xff\ninterface a", I "# \xff\n", I "#", I "# at the end", I "method", I "method A", I "method A(", I "method A()", I "method A() -", I "method A() ->", I "method A() -> (", I "method A() -> ()",
                I "method A()->()", I "method A() >- ()", I "method A() -- ()", I "method A(a: int) -> (b: int, c: ?string)", I "method A(a: int, a: int) -> (a: int)", I "method A(a) -> ()", I "method A(a: int, b) -> ()", I "method A(a: ) -> ()", I "method A(a: int,) -> ()", I "method A(,) -> ()", I "method A(a int) -> ()", I "method A(a: int # c\n) -> ()", I "method A(# c\n) -> ()", I "method A(# c\n# d\n a: int) -> (#e\nb: int,#f\nc: int)", I "method A(#c",
                I "type T", I "type T ()", I "type T (a)", I "type T (a, b, c)", I "type T (a, b: int)", I "type T (a: int, b)", I "type T (a: int)\ntype U (t: T, u: []T, v: [string]T, w: ?[]T, x: ?[string]?T)", I "type U (t: T)", I "type U (t: ?T)\ntype T (a, b)", I "type U (t: E)\nerror E()", I "type U (t: M)\nmethod M() -> ()", I "type U (u: ?U)", I "type T (a: (b: (c, d), e: [](f: int)))", I "type T (a: ())", I "type T (a: ?[](x, y))", I "type T (a: [string](x: any))",
                I "type T (a: bool, b: int, c: float, d: string, e: object, f: any)", I "type T (a: boolean)", I "type T (a: integer)", I "type T (a: [int)", I "type T (a: ??int)", I "type T (a: [][]int)", I "type T (a: [string] int)", I "type T (a: ? int)", I "type T (a:int)", I "error E", I "error E()", I "error E(a: int)", I "error E()\nerror E()", I "error E()#c\nerror F()", I "error E()\n#c\n\n#d\nerror F()", I "error E() method", I "Method A() -> ()", I "method a() -> ()", I "method 1() -> ()", I "error E(1: int)", I "foo", I "error E()x", I "type\nT\n(\na\n:\nint\n)\n",
                I "method A(\r\n\ta: int\r\n) -> ()\r\n", I "type T (a: \xc3\xa4)", I "type T (a: int)\n\n\n  x", I "interface b" };
        for (size_t i = 0; i < N(texts); i++) parse(texts[i], 1);
        for (int depth = 62; depth < 68; depth++) {
                char text[4096], *p = stpcpy(text, I "type T ");
                for (int i = 0; i < depth; i++) p = stpcpy(p, "(a: ");
                p = stpcpy(p, "int"); for (int i = 0; i < depth; i++) p = stpcpy(p, ")");
                printf("depth %d: ", depth); parse(text, 0);
        }

        /* Mistakes at random places */
        char *base[32]; size_t n_base = 0;
        sd_varlink_idl_format(&vl_interface_example, &base[n_base++]);
        for (int i = 2; i < argc && n_base < N(base); i++) { FILE *f = fopen(argv[i], "re"); if (!f) { perror(argv[i]); return 1; } char *b = calloc(1, 1 << 17); if (fread(b, 1, (1 << 17) - 1, f) > 0) { base[n_base++] = b; parse(b, 1); } fclose(f); }
        for (unsigned k = 0; k < rounds; k++) {
                char *text = strdup(base[below(n_base)]);
                for (unsigned i = below(3) + 1, n = strlen(text); i && n; i--, n = strlen(text)) {
                        size_t at = below(n);
                        switch (below(4)) {
                        case 0: text[at] = "()#:,?[]-> \nabinttypemethoderror\xff"[below(32)]; break;
                        case 1: memmove(text + at, text + at + 1, n - at); break;
                        case 2: text[at] = 0; break;
                        default: { size_t l = below(20); if (at + l < n) memmove(text + at, text + at + l, n - at - l + 1); break; }
                        }
                }
                parse(text, 0); free(text);
        }
        for (size_t i = 0; i < n_base; i++) free(base[i]);
        return 0;
}
