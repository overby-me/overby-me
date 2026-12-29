/* journal-read.c: reads the journal files that journal-data.nu has made, in the directory $JOURNAL_DATA, with every function that reads.
 * Run once with each library and compare. With an argument it reads the journal of the computer instead, up to that time in seconds. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <systemd/sd-journal.h>

#define P(call) printf("%-90s = %lld\n", #call, (long long) (call))
#define NO ((void *) -1)
#define ELEMENTS(a) (sizeof(a) / sizeof(*(a)))

static const char *data_dir;
static const sd_id128_t boots[] = {
        SD_ID128_MAKE(01,23,45,67,89,ab,cd,ef,01,23,45,67,89,ab,cd,ef), SD_ID128_MAKE(fe,dc,ba,98,76,54,32,10,fe,dc,ba,98,76,54,32,10), SD_ID128_MAKE(11,11,11,11,11,11,11,11,11,11,11,11,11,11,11,11),
};

static uint64_t sum(const void *p, size_t n) {
        const unsigned char *s = p;
        uint64_t r = n;
        for (size_t i = 0; i < n; i++)
                r = r * 31 + s[i];
        return r;
}

static void field(const char *what, int r, const void *p, size_t n) {
        printf("  %s = %d", what, r);
        if (r < 0 || p == NO) {
                printf(" %s %zu\n", p == NO ? "untouched" : "touched", n);
                return;
        }
        printf(" %zu %llx ", n, (unsigned long long) sum(p, n));
        for (size_t i = 0; i < n && i < 60; i++) {
                unsigned char c = ((const unsigned char *) p)[i];
                printf(c >= ' ' && c < 127 ? "%c" : "\\%02x", c);
        }
        putchar('\n');
}

#define DATA(f, ...) do { const void *p_ = NO; size_t n_ = 42; int r_ = f(j __VA_OPT__(,) __VA_ARGS__, &p_, &n_); field(#f "(" #__VA_ARGS__ ")", r_, p_, n_); } while (0)

/* All about the current entry. */
static void entry(sd_journal *j, int all) {
        char *cursor = NO;
        uint64_t t = 42, m = 42, seqnum = 42;
        sd_id128_t boot = SD_ID128_NULL, id = SD_ID128_NULL;
        const void *p;
        size_t n;
        int r = sd_journal_get_cursor(j, &cursor);
        printf("cursor = %d %s\n", r, cursor == NO ? "untouched" : cursor);
        if (r >= 0) {
                P(sd_journal_test_cursor(j, cursor));
                free(cursor);
        }
        r = sd_journal_get_realtime_usec(j, &t); printf("  realtime = %d %llu\n", r, (unsigned long long) t);
        r = sd_journal_get_monotonic_usec(j, &m, &boot); printf("  monotonic = %d %llu " SD_ID128_FORMAT_STR "\n", r, (unsigned long long) m, SD_ID128_FORMAT_VAL(boot));
        r = sd_journal_get_seqnum(j, &seqnum, &id); printf("  seqnum = %d %llu " SD_ID128_FORMAT_STR "\n", r, (unsigned long long) seqnum, SD_ID128_FORMAT_VAL(id));
        if (!all)
                return;
        P(sd_journal_get_monotonic_usec(j, &m, NULL)); P(sd_journal_get_cursor(j, NULL)); P(sd_journal_get_realtime_usec(j, NULL)); P(sd_journal_get_seqnum(j, NULL, NULL));
        SD_JOURNAL_FOREACH_DATA(j, p, n)
                field("data", 1, p, n);
        DATA(sd_journal_enumerate_data); DATA(sd_journal_enumerate_available_data);
        sd_journal_restart_data(j);
        DATA(sd_journal_enumerate_data);
        DATA(sd_journal_get_data, "MESSAGE"); DATA(sd_journal_get_data, "TWICE"); DATA(sd_journal_get_data, "BINARY"); DATA(sd_journal_get_data, "LARGE"); DATA(sd_journal_get_data, "LARGER"); DATA(sd_journal_get_data, "MISSING");
        P(sd_journal_get_data(j, "MESSAGE", NULL, NULL)); P(sd_journal_get_data(j, "MESSAGE", &p, NULL)); P(sd_journal_get_data(j, "MESSAGE", NULL, &n));
        /* It goes on where it was. */
        DATA(sd_journal_enumerate_data);
        /* Several fields at a time, as many programs do it. That works for what is not compressed. */
        const void *a = NULL, *b = NULL;
        size_t na = 0, nb = 0;
        sd_journal_get_data(j, "MESSAGE", &a, &na); sd_journal_get_data(j, "LARGE", &p, &n); sd_journal_get_data(j, "PRIORITY", &b, &nb);
        printf("  together: %llx %llx\n", (unsigned long long) sum(a, na), (unsigned long long) sum(b, nb));
}

static void walk(sd_journal *j) {
        size_t n = 0;
        SD_JOURNAL_FOREACH(j) {
                printf("%zu: ", n++);
                entry(j, 0);
                DATA(sd_journal_get_data, "MESSAGE");
        }
        P(sd_journal_next(j)); P(sd_journal_previous(j));
        DATA(sd_journal_get_data, "MESSAGE");
        size_t back = 0;
        SD_JOURNAL_FOREACH_BACKWARDS(j) {
                back++;
                if (back % 10 == 1)
                        DATA(sd_journal_get_data, "MESSAGE");
        }
        printf("backwards %zu\n", back);
        P(sd_journal_previous(j)); P(sd_journal_next(j));
        DATA(sd_journal_get_data, "MESSAGE");
}

/* Where it is, in one line. */
static void where(sd_journal *j) {
        DATA(sd_journal_get_data, "MESSAGE");
}

static void moves(sd_journal *j) {
        char *cursor = NULL, text[512];
        puts("moving");
        P(sd_journal_get_cursor(j, &cursor)); free(cursor); cursor = NULL; P(sd_journal_get_realtime_usec(j, NULL)); P(sd_journal_get_monotonic_usec(j, NULL, NULL)); P(sd_journal_get_seqnum(j, NULL, NULL)); DATA(sd_journal_enumerate_data); where(j);
        P(sd_journal_seek_head(j)); where(j); P(sd_journal_step_one(j, 0)); where(j); P(sd_journal_step_one(j, 1)); where(j); P(sd_journal_step_one(j, 0)); where(j); P(sd_journal_previous(j)); where(j);
        P(sd_journal_seek_tail(j)); P(sd_journal_step_one(j, 1)); where(j); P(sd_journal_step_one(j, 0)); where(j); P(sd_journal_step_one(j, 7)); where(j);
        P(sd_journal_seek_head(j)); P(sd_journal_next_skip(j, 0)); where(j); P(sd_journal_next_skip(j, 10)); where(j); P(sd_journal_previous_skip(j, 3)); where(j); P(sd_journal_next_skip(j, 100000)); where(j);
        P(sd_journal_previous_skip(j, 100000)); where(j); P(sd_journal_next_skip(j, 1ULL << 40)); P(sd_journal_previous_skip(j, 0)); P(sd_journal_seek_tail(j)); P(sd_journal_previous_skip(j, 5)); where(j);

        static const uint64_t times[] = { 0, 1700000000000000, 1700000033000001, 1700000050000000, 1700009999000000, UINT64_MAX };
        for (size_t i = 0; i < ELEMENTS(times); i++) {
                P(sd_journal_seek_realtime_usec(j, times[i])); P(sd_journal_next(j)); where(j);
                P(sd_journal_seek_realtime_usec(j, times[i])); P(sd_journal_previous(j)); where(j);
                for (size_t b = 0; b < ELEMENTS(boots); b++) {
                        uint64_t t = times[i] > 1700000000000000 && times[i] < UINT64_MAX ? times[i] - 1700000000000000 : times[i];
                        P(sd_journal_seek_monotonic_usec(j, boots[b], t)); P(sd_journal_next(j)); where(j);
                        P(sd_journal_seek_monotonic_usec(j, boots[b], t)); P(sd_journal_previous(j)); where(j);
                }
        }

        sd_journal_seek_head(j); sd_journal_next_skip(j, 23);
        where(j);
        P(sd_journal_get_cursor(j, &cursor));
        P(sd_journal_next_skip(j, 20)); P(sd_journal_test_cursor(j, cursor)); P(sd_journal_seek_cursor(j, cursor)); P(sd_journal_test_cursor(j, cursor)); P(sd_journal_next(j)); P(sd_journal_test_cursor(j, cursor)); where(j);
        P(sd_journal_seek_cursor(j, cursor)); P(sd_journal_previous(j)); where(j); P(sd_journal_seek_cursor(j, cursor)); P(sd_journal_step_one(j, 0)); where(j);
        /* Each part of it, and parts that are wrong. */
        for (char *part = strtok(cursor, ";"); part; part = strtok(NULL, ";")) {
                printf("%s: %d %d\n", part, sd_journal_seek_cursor(j, part), sd_journal_next(j));
                where(j);
                P(sd_journal_test_cursor(j, part));
        }
        static const char *const cursors[] = { "", "x", "s", "s=", "s=x", "i=", "i=x", "i= 0x5z", "t=60a24181e4000", "t=60a24181e4000;t=0", ";", ";;", "t=60a24181e4000;", "q=5", "m=5", "m=5;b=0123456789abcdef0123456789abcdef", "b=x", "t=-1",
                                               "t=60a24181e4000;x=0", "\xff=1;t=60a24181e4000", "t=99999999999999999999999", "tt=1", "t=60a24181e4000;b" };
        for (size_t i = 0; i < ELEMENTS(cursors); i++) {
                int r = sd_journal_seek_cursor(j, cursors[i]);
                printf("cursor '%s': seek %d, next %d, test %d\n", cursors[i], r, sd_journal_next(j), sd_journal_test_cursor(j, cursors[i]));
                where(j);
        }
        snprintf(text, sizeof(text), "s=%s;i=5", "00000000000000000000000000000000");
        P(sd_journal_seek_cursor(j, text)); P(sd_journal_next(j)); where(j);
        free(cursor);
}

static size_t count(sd_journal *j) {
        size_t n = 0;
        uint64_t s = 0;
        const void *p;
        size_t l;
        SD_JOURNAL_FOREACH(j) {
                n++;
                if (sd_journal_get_data(j, "MESSAGE", &p, &l) >= 0)
                        s = s * 7 + sum(p, l);
        }
        size_t back = 0;
        SD_JOURNAL_FOREACH_BACKWARDS(j)
                back++;
        printf("  %zu entries, %zu backwards, %llx\n", n, back, (unsigned long long) s);
        return n;
}
#define M(s) do { P(sd_journal_add_match(j, s, 0)); count(j); } while (0)

static void matches(sd_journal *j) {
        puts("matching");
        P(sd_journal_add_disjunction(j)); P(sd_journal_add_conjunction(j));
        M("PRIORITY=1"); M("PRIORITY=2"); M("PRIORITY=2"); M("FILE=system"); P(sd_journal_add_disjunction(j)); P(sd_journal_add_disjunction(j)); count(j); M("_PID=3"); M("TWICE=one");
        P(sd_journal_add_conjunction(j)); P(sd_journal_add_conjunction(j)); count(j); M("SAME=value"); M("FILE=user-1000"); P(sd_journal_add_disjunction(j)); M("BINARY"); M("_PID=4");
        /* They hold when it moves otherwise as well. */
        P(sd_journal_seek_realtime_usec(j, 1700000050000000)); P(sd_journal_next(j)); where(j); P(sd_journal_previous_skip(j, 2)); where(j); P(sd_journal_seek_monotonic_usec(j, boots[1], 0)); P(sd_journal_next(j)); where(j);
        sd_journal_flush_matches(j); count(j);
        P(sd_journal_add_match(j, "BINARY=\0\1\xff\n\0", 12)); count(j); sd_journal_flush_matches(j);
        P(sd_journal_add_match(j, "TWICE=one plus", 9)); count(j); sd_journal_flush_matches(j);
        P(sd_journal_add_match(j, "TWICE=one", SIZE_MAX)); count(j); P(sd_journal_add_match(j, "TWICE=3", 0)); count(j); sd_journal_flush_matches(j);
        static const char *const wrong[] = { "", "=", "X", "=x", "lower=x", "X Y=1", "\xff=1", "1X=1", "__CURSOR=1", "X=", "MISSING=1" };
        for (size_t i = 0; i < ELEMENTS(wrong); i++) {
                printf("%s: %d\n", wrong[i], sd_journal_add_match(j, wrong[i], 0));
                count(j);
                sd_journal_flush_matches(j);
        }
        P(sd_journal_add_match(j, NULL, 0)); P(sd_journal_add_match(j, "X=1", 1)); P(sd_journal_add_match(j, "X=1", 2)); count(j);
        sd_journal_flush_matches(j); sd_journal_flush_matches(j);
}

static void values(sd_journal *j) {
        const void *p;
        const char *f;
        size_t n;
        puts("values and names");
        DATA(sd_journal_enumerate_unique); DATA(sd_journal_enumerate_available_unique);
        static const char *const fields[] = { "FILE", "PRIORITY", "TWICE", "BINARY", "LARGE", "LARGER", "MISSING", "", "lower", "__CURSOR", "X=Y", "\xff" };
        for (size_t i = 0; i < ELEMENTS(fields); i++) {
                printf("%s: %d\n", fields[i], sd_journal_query_unique(j, fields[i]));
                SD_JOURNAL_FOREACH_UNIQUE(j, p, n)
                        field("value", 1, p, n);
                /* After the last one it begins again. */
                DATA(sd_journal_enumerate_unique); DATA(sd_journal_enumerate_unique);
                sd_journal_restart_unique(j);
                DATA(sd_journal_enumerate_unique);
        }
        for (int i = 0; i < 2; i++) {
                SD_JOURNAL_FOREACH_FIELD(j, f)
                        printf("  field %s\n", f);
                f = NO; P(sd_journal_enumerate_fields(j, &f)); puts(f == NO ? "untouched" : f ? f : "(null)");
        }
        /* While it looks for values it can move and look at others. */
        P(sd_journal_query_unique(j, "PRIORITY")); P(sd_journal_seek_head(j)); P(sd_journal_next_skip(j, 8));
        for (int i = 0; i < 4; i++) {
                DATA(sd_journal_enumerate_unique); P(sd_journal_next(j)); where(j); DATA(sd_journal_enumerate_data);
        }
}

static void thresholds(sd_journal *j) {
        static const size_t sizes[] = { 0, 1, 8, 100, 5000, 70000, SIZE_MAX };
        size_t sz = 42;
        puts("thresholds");
        P(sd_journal_get_data_threshold(j, &sz)); P(sz);
        for (size_t i = 0; i < ELEMENTS(sizes); i++) {
                P(sd_journal_set_data_threshold(j, sizes[i])); P(sd_journal_get_data_threshold(j, &sz)); P(sz == sizes[i]);
                P(sd_journal_seek_head(j)); P(sd_journal_next_skip(j, 8));
                DATA(sd_journal_get_data, "MESSAGE"); DATA(sd_journal_get_data, "LARGE"); DATA(sd_journal_get_data, "LARGER");
                const void *p;
                size_t n;
                SD_JOURNAL_FOREACH_DATA(j, p, n)
                        field("data", 1, p, n);
                P(sd_journal_query_unique(j, "LARGE")); DATA(sd_journal_enumerate_unique); DATA(sd_journal_enumerate_available_unique);
                sd_journal_restart_fields(j);
                const char *f = NULL;
                P(sd_journal_enumerate_fields(j, &f)); puts(f ? f : "(null)");
        }
        P(sd_journal_set_data_threshold(j, 65536));
}

static void about(sd_journal *j) {
        uint64_t from = 42, to = 42, bytes = 42, t = 42;
        puts("about the files");
        P(sd_journal_get_cutoff_realtime_usec(j, &from, &to)); P(from); P(to); P(sd_journal_get_cutoff_realtime_usec(j, &from, NULL)); P(sd_journal_get_cutoff_realtime_usec(j, NULL, &to)); P(sd_journal_get_cutoff_realtime_usec(j, NULL, NULL));
        P(sd_journal_get_cutoff_realtime_usec(j, &to, &to));
        for (size_t b = 0; b < ELEMENTS(boots); b++) {
                from = to = 42;
                P(sd_journal_get_cutoff_monotonic_usec(j, boots[b], &from, &to)); P(from); P(to);
        }
        P(sd_journal_get_cutoff_monotonic_usec(j, boots[0], NULL, NULL)); P(sd_journal_get_cutoff_monotonic_usec(j, boots[0], &from, NULL)); P(sd_journal_get_cutoff_monotonic_usec(j, boots[0], NULL, &to));
        P(sd_journal_get_usage(j, &bytes)); P(bytes); P(sd_journal_get_usage(j, NULL)); P(sd_journal_has_runtime_files(j)); P(sd_journal_has_persistent_files(j)); P(sd_journal_reliable_fd(j));
        P(sd_journal_process(j)); P(sd_journal_get_timeout(j, NULL));
        int fd = sd_journal_get_fd(j);
        printf("fd %d, the same again: %d\n", fd < 0 ? fd : 0, sd_journal_get_fd(j) == fd);
        P(sd_journal_get_events(j)); P(sd_journal_get_timeout(j, &t)); P(t); P(sd_journal_process(j)); P(sd_journal_wait(j, 0)); P(sd_journal_wait(j, 1000));
}

static void catalog(sd_journal *j) {
        char *text, path[4096];
        puts("catalog");
        for (int i = 0; i < 2; i++) {
                int n = 0;
                SD_JOURNAL_FOREACH(j) {
                        text = NO;
                        int r = sd_journal_get_catalog(j, &text);
                        if (r != -ENOENT || n++ == 0)
                                printf("%d %s\n", r, text == NO ? "untouched" : text);
                        if (text != NO)
                                free(text);
                }
                snprintf(path, sizeof(path), "%s/root/var/lib/systemd/catalog/database", data_dir);
                setenv("SYSTEMD_CATALOG", path, 1);
        }
        unsetenv("SYSTEMD_CATALOG");
        P(sd_journal_get_catalog(j, NULL)); P(sd_journal_get_catalog_for_message_id(boots[0], NULL)); text = NO; P(sd_journal_get_catalog_for_message_id(boots[2], &text)); P(text == NO);
}

/* Every function on a journal of the parent. */
static void child(sd_journal *j) {
        uint64_t u = 42;
        const void *p = NO;
        const char *s;
        char *c;
        size_t n;
        puts("in a child");
        P(sd_journal_next(j)); P(sd_journal_previous(j)); P(sd_journal_step_one(j, 1)); P(sd_journal_next_skip(j, 1)); P(sd_journal_previous_skip(j, 1)); P(sd_journal_get_realtime_usec(j, &u)); P(sd_journal_get_monotonic_usec(j, &u, NULL));
        P(sd_journal_get_seqnum(j, &u, NULL)); P(sd_journal_set_data_threshold(j, 1)); P(sd_journal_get_data_threshold(j, &n)); P(sd_journal_get_data(j, NULL, NULL, NULL)); P(sd_journal_enumerate_data(j, NULL, NULL)); P(sd_journal_enumerate_available_data(j, &p, &n));
        P(sd_journal_add_match(j, NULL, 0)); P(sd_journal_add_disjunction(j)); P(sd_journal_add_conjunction(j)); P(sd_journal_seek_head(j)); P(sd_journal_seek_tail(j)); P(sd_journal_seek_monotonic_usec(j, boots[0], 0)); P(sd_journal_seek_realtime_usec(j, 0));
        P(sd_journal_seek_cursor(j, NULL)); P(sd_journal_get_cursor(j, &c)); P(sd_journal_test_cursor(j, NULL)); P(sd_journal_get_cutoff_realtime_usec(j, NULL, NULL)); P(sd_journal_get_cutoff_monotonic_usec(j, boots[0], NULL, NULL)); P(sd_journal_get_usage(j, NULL));
        P(sd_journal_query_unique(j, NULL)); P(sd_journal_enumerate_unique(j, NULL, NULL)); P(sd_journal_enumerate_available_unique(j, &p, &n)); P(sd_journal_enumerate_fields(j, NULL)); P(sd_journal_enumerate_fields(j, &s)); P(sd_journal_get_fd(j)); P(sd_journal_get_events(j));
        P(sd_journal_get_timeout(j, NULL)); P(sd_journal_process(j)); P(sd_journal_wait(j, 0)); P(sd_journal_reliable_fd(j)); P(sd_journal_get_catalog(j, NULL)); P(sd_journal_has_runtime_files(j)); P(sd_journal_has_persistent_files(j)); P(p == NO);
        sd_journal_restart_data(j); sd_journal_restart_unique(j); sd_journal_restart_fields(j); sd_journal_flush_matches(j); sd_journal_close(j);
        fflush(stdout);
        _exit(0);
}

static void everything(sd_journal *j) {
        walk(j);
        P(sd_journal_seek_head(j));
        for (int i = 0; i < 12; i++) {
                P(sd_journal_next(j));
                entry(j, 1);
        }
        moves(j); matches(j); values(j); thresholds(j); catalog(j); about(j);
        fflush(stdout);
        pid_t pid = fork();
        if (pid == 0)
                child(j);
        waitpid(pid, NULL, 0);
        P(sd_journal_seek_head(j)); P(sd_journal_next(j)); where(j);
}

static const char *in(const char *name) {
        static char paths[8][4096];
        static int i;
        i = (i + 1) % 8;
        snprintf(paths[i], sizeof(paths[i]), "%s/%s", data_dir, name);
        return paths[i];
}

static void opened(const char *what, int r, sd_journal *j, int all) {
        printf("%s = %d\n", what, r);
        if (r < 0) {
                P(j == NO);
                return;
        }
        if (all)
                everything(j);
        else {
                count(j);
                P(sd_journal_get_fd(j) >= 0); P(sd_journal_process(j)); P(sd_journal_wait(j, 0)); P(sd_journal_get_events(j));
        }
        sd_journal_close(j);
}
#define OPEN(all, f, ...) do { sd_journal *j_ = NO; int r_ = f(&j_, __VA_ARGS__); opened(#f "(" #__VA_ARGS__ ")", r_, j_, all); } while (0)

/* A descriptor may belong to the journal afterwards, or not. */
static int is_open(int fd) {
        return fcntl(fd, F_GETFD) >= 0;
}

static void descriptors(void) {
        sd_journal *j = NO;
        int dir = open(in("files"), O_RDONLY | O_DIRECTORY | O_CLOEXEC), file = open(in("files/system.journal"), O_RDONLY | O_CLOEXEC), text = open(in("bad/text.journal"), O_RDONLY | O_CLOEXEC), other = open(in("files/user-1000.journal"), O_RDONLY | O_CLOEXEC);
        puts("descriptors");
        P(sd_journal_open_directory_fd(NULL, dir, 0)); P(sd_journal_open_directory_fd(&j, -1, 0)); P(sd_journal_open_directory_fd(&j, 999, 0)); P(sd_journal_open_directory_fd(&j, file, SD_JOURNAL_TAKE_DIRECTORY_FD)); P(is_open(file));
        P(sd_journal_open_directory_fd(&j, dir, SD_JOURNAL_LOCAL_ONLY | SD_JOURNAL_TAKE_DIRECTORY_FD)); P(is_open(dir)); P(j == NO);
        P(sd_journal_open_directory_fd(&j, dir, 0)); count(j); P(sd_journal_get_fd(j) >= 0); P(sd_journal_has_runtime_files(j)); sd_journal_close(j); P(is_open(dir));
        P(sd_journal_open_directory_fd(&j, dir, SD_JOURNAL_SYSTEM)); count(j); sd_journal_close(j); P(is_open(dir));
        P(sd_journal_open_directory_fd(&j, dir, SD_JOURNAL_TAKE_DIRECTORY_FD)); P(is_open(dir)); count(j); sd_journal_close(j); P(is_open(dir));
        int root = open(in("root"), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        P(sd_journal_open_directory_fd(&j, root, SD_JOURNAL_OS_ROOT | SD_JOURNAL_TAKE_DIRECTORY_FD)); count(j); sd_journal_close(j); P(is_open(root));

        j = NO;
        int one[] = { file }, two[] = { file, other }, bad[] = { file, text, other }, negative[] = { file, -1 }, first[] = { -1, file }, closed[] = { file, 999 };
        P(sd_journal_open_files_fd(NULL, one, 1, 0)); P(sd_journal_open_files_fd(&j, NULL, 0, 0)); P(sd_journal_open_files_fd(&j, one, 0, 7)); P(sd_journal_open_files_fd(&j, one, 1, SD_JOURNAL_SYSTEM)); P(sd_journal_open_files_fd(&j, first, 2, SD_JOURNAL_SYSTEM));
        P(sd_journal_open_files_fd(&j, bad, 3, 0)); P(sd_journal_open_files_fd(&j, negative, 2, 0)); P(sd_journal_open_files_fd(&j, first, 2, 0)); P(sd_journal_open_files_fd(&j, closed, 2, 0));
        /* The same one twice is -EEXIST with ours. C uses freed memory. */
        P(is_open(file)); P(is_open(text)); P(is_open(other)); P(j == NO);
        P(sd_journal_open_files_fd(&j, two, 2, 0)); P(is_open(file)); count(j); P(sd_journal_get_fd(j)); P(sd_journal_process(j)); P(sd_journal_wait(j, 0)); uint64_t t; P(sd_journal_get_timeout(j, &t)); sd_journal_close(j); P(is_open(file)); P(is_open(other));
        close(text);
}

/* Files that come and go while somebody waits. */
static void changes(void) {
        char dir[] = "/tmp/oxidized-journal-XXXXXX", path[4096], command[9000];
        sd_journal *j = NULL;
        puts("changes");
        if (!mkdtemp(dir))
                return;
        P(sd_journal_open_directory(&j, dir, 0));
        P(sd_journal_seek_head(j)); P(sd_journal_next(j)); P(sd_journal_wait(j, 0)); P(sd_journal_wait(j, 1000));
        struct pollfd p = { .fd = sd_journal_get_fd(j), .events = sd_journal_get_events(j) };
        for (int i = 0; i < 2; i++) {
                snprintf(command, sizeof(command), "cp '%s' '%s/new-%d'; mv '%s/new-%d' '%s/new-%d.journal'", in(i ? "files/user-1000.journal" : "files/system.journal"), dir, i, dir, i, dir, i);
                P(system(command) == 0);
                P(poll(&p, 1, 5000)); P(sd_journal_process(j)); P(sd_journal_process(j)); count(j);
        }
        P(sd_journal_seek_head(j)); P(sd_journal_next(j)); where(j); P(sd_journal_query_unique(j, "FILE")); DATA(sd_journal_enumerate_unique);
        const char *f = NO;
        P(sd_journal_enumerate_fields(j, &f));
        snprintf(path, sizeof(path), "%s/new-0.journal", dir); P(unlink(path)); P(sd_journal_wait(j, 5000000)); where(j); count(j); DATA(sd_journal_enumerate_unique); f = NO; P(sd_journal_enumerate_fields(j, &f)); P(f == NO);
        sd_journal_restart_unique(j); DATA(sd_journal_enumerate_unique); sd_journal_restart_fields(j); P(sd_journal_enumerate_fields(j, &f));
        snprintf(path, sizeof(path), "%s/new-1.journal", dir); P(unlink(path)); P(sd_journal_wait(j, 5000000)); count(j); f = NO; P(sd_journal_enumerate_fields(j, &f)); P(f == NO);
        sd_journal_close(j);
        P(rmdir(dir));
}

/* The same with names that are not UTF-8, two of which only differ in such a byte. */
static void raw_names(void) {
        char dir[] = "/tmp/oxidized-\xff-XXXXXX", paths[3][64], command[4352];
        static const char *const from[] = { "files/system.journal", "files/user-1000.journal", "files/system@old.journal" };
        sd_journal *j = NULL;
        puts("raw names");
        if (!mkdtemp(dir))
                return;
        for (int i = 0; i < 3; i++)
                snprintf(paths[i], sizeof(paths[i]), "%s/a%c.journal", dir, 0xfd + i);
        for (int i = 0; i < 2; i++) {
                snprintf(command, sizeof(command), "cp '%s' '%s'", in(from[i]), paths[i]); P(system(command) == 0);
        }
        P(sd_journal_open_directory(&j, dir, 0)); count(j); P(sd_journal_wait(j, 0));
        snprintf(command, sizeof(command), "cp '%s' '%s/new'; mv '%s/new' '%s'", in(from[2]), dir, dir, paths[2]); P(system(command) == 0);
        P(sd_journal_wait(j, 5000000)); P(sd_journal_process(j)); count(j);
        P(unlink(paths[0])); P(sd_journal_wait(j, 5000000)); count(j);
        sd_journal_close(j);
        const char *files[] = { paths[1], paths[2], NULL };
        P(sd_journal_open_files(&j, files, 0)); count(j); sd_journal_close(j);
        P(sd_journal_open_files(&j, (const char*[]) { paths[0], NULL }, 0));
        for (int i = 1; i < 3; i++)
                P(unlink(paths[i]));
        P(rmdir(dir)); P(sd_journal_open_directory(&j, dir, 0));
}

static void open_all(void) {
        const char *all[] = { in("files/system.journal"), in("files/user-1000.journal"), in("files/system@old.journal"), NULL }, *none[] = { NULL };
        static const char *const names[] = { "files/system.journal", "files/user-1000.journal", "files/system@old.journal" };
        for (size_t i = 0; i < ELEMENTS(names); i++) {
                const char *one[] = { in(names[i]), NULL };
                printf("%s: ", names[i]);
                OPEN(1, sd_journal_open_files, one, 0);
        }
        OPEN(1, sd_journal_open_files, all, 0); OPEN(0, sd_journal_open_files, all, SD_JOURNAL_ASSUME_IMMUTABLE); OPEN(0, sd_journal_open_files, none, 0); OPEN(0, sd_journal_open_files, NULL, 0); OPEN(0, sd_journal_open_files, all, SD_JOURNAL_SYSTEM);
        static const char *const bad[] = { "bad/cut-off.journal", "bad/empty.journal", "bad/text.journal", "bad/overwritten.journal", "bad/missing.journal", "bad", "bad/\xff.journal" };
        for (size_t i = 0; i < ELEMENTS(bad); i++) {
                const char *files[] = { in(names[1]), in(bad[i]), NULL }, *alone[] = { in(bad[i]), NULL };
                printf("%s: ", bad[i]);
                OPEN(0, sd_journal_open_files, files, 0); OPEN(0, sd_journal_open_files, alone, 0);
        }
        const char *overwritten[] = { in("bad/overwritten.journal"), NULL };
        sd_journal *j = NULL;
        if (sd_journal_open_files(&j, overwritten, 0) >= 0) {
                walk(j); values(j);
                sd_journal_close(j);
        }
        OPEN(1, sd_journal_open_directory, in("files"), 0); OPEN(0, sd_journal_open_directory, in("files"), SD_JOURNAL_SYSTEM); OPEN(0, sd_journal_open_directory, in("files"), SD_JOURNAL_CURRENT_USER); OPEN(0, sd_journal_open_directory, in("files"), SD_JOURNAL_SYSTEM | SD_JOURNAL_CURRENT_USER);
        OPEN(0, sd_journal_open_directory, in("files"), SD_JOURNAL_ASSUME_IMMUTABLE); OPEN(0, sd_journal_open_directory, in("files"), SD_JOURNAL_LOCAL_ONLY); OPEN(0, sd_journal_open_directory, in("files"), 1 << 20); OPEN(0, sd_journal_open_directory, in("files"), -1);
        OPEN(0, sd_journal_open_directory, in("missing"), 0); OPEN(0, sd_journal_open_directory, in("bad"), 0); OPEN(0, sd_journal_open_directory, in("files/system.journal"), 0); OPEN(0, sd_journal_open_directory, "", 0); OPEN(0, sd_journal_open_directory, in("root"), SD_JOURNAL_OS_ROOT);
        OPEN(0, sd_journal_open_directory, in("root/var/log/journal"), 0); OPEN(0, sd_journal_open_directory, in("root"), SD_JOURNAL_OS_ROOT | SD_JOURNAL_SYSTEM); OPEN(0, sd_journal_open_directory, in("missing"), SD_JOURNAL_OS_ROOT);
        OPEN(0, sd_journal_open, 1 << 20); OPEN(0, sd_journal_open, SD_JOURNAL_OS_ROOT); OPEN(0, sd_journal_open, SD_JOURNAL_TAKE_DIRECTORY_FD); OPEN(0, sd_journal_open_namespace, "missing", 0); OPEN(0, sd_journal_open_namespace, "missing", SD_JOURNAL_OS_ROOT);
        OPEN(0, sd_journal_open_container, "missing", 0); OPEN(0, sd_journal_open_container, "in valid", 0); OPEN(0, sd_journal_open_container, "missing", SD_JOURNAL_RUNTIME_ONLY); OPEN(0, sd_journal_open_container, NULL, 0);
        P(sd_journal_open(NULL, 0)); P(sd_journal_open_namespace(NULL, NULL, 0)); P(sd_journal_open_directory(NULL, "/", 0)); P(sd_journal_open_files(NULL, NULL, 0)); P(sd_journal_open_container(NULL, "x", 0)); sd_journal *no = NO; P(sd_journal_open_directory(&no, NULL, 0)); P(no == NO);
}

static void nothing(void) {
        uint64_t u;
        const void *p;
        const char *s;
        char *c;
        size_t n;
        sd_journal *j = NULL;
        P(sd_journal_next(j)); P(sd_journal_previous(j)); P(sd_journal_step_one(j, 1)); P(sd_journal_next_skip(j, 1)); P(sd_journal_previous_skip(j, 1)); P(sd_journal_get_realtime_usec(j, &u)); P(sd_journal_get_monotonic_usec(j, &u, NULL)); P(sd_journal_get_seqnum(j, &u, NULL));
        P(sd_journal_set_data_threshold(j, 1)); P(sd_journal_get_data_threshold(j, &n)); P(sd_journal_get_data(j, "X", &p, &n)); P(sd_journal_enumerate_data(j, &p, &n)); P(sd_journal_enumerate_available_data(j, &p, &n)); P(sd_journal_add_match(j, "X=1", 0)); P(sd_journal_add_disjunction(j));
        P(sd_journal_add_conjunction(j)); P(sd_journal_seek_head(j)); P(sd_journal_seek_tail(j)); P(sd_journal_seek_monotonic_usec(j, boots[0], 0)); P(sd_journal_seek_realtime_usec(j, 0)); P(sd_journal_seek_cursor(j, "x")); P(sd_journal_get_cursor(j, &c)); P(sd_journal_test_cursor(j, "x"));
        P(sd_journal_get_cutoff_realtime_usec(j, &u, NULL)); P(sd_journal_get_cutoff_monotonic_usec(j, boots[0], &u, NULL)); P(sd_journal_get_usage(j, &u)); P(sd_journal_query_unique(j, "X")); P(sd_journal_enumerate_unique(j, &p, &n)); P(sd_journal_enumerate_available_unique(j, &p, &n));
        P(sd_journal_enumerate_fields(j, &s)); P(sd_journal_get_fd(j)); P(sd_journal_get_events(j)); P(sd_journal_get_timeout(j, &u)); P(sd_journal_process(j)); P(sd_journal_wait(j, 0)); P(sd_journal_reliable_fd(j)); P(sd_journal_get_catalog(j, &c)); P(sd_journal_has_runtime_files(j));
        P(sd_journal_has_persistent_files(j)); sd_journal_restart_data(j); sd_journal_restart_unique(j); sd_journal_restart_fields(j); sd_journal_flush_matches(j); sd_journal_close(j);
        const char *files[] = { in("files/system.journal"), NULL };
        P(sd_journal_open_files(&j, files, 0)); P(sd_journal_next(j)); P(sd_journal_get_data(j, NULL, &p, &n)); P(sd_journal_get_data(j, "", &p, &n)); P(sd_journal_get_data(j, "lower", &p, &n)); P(sd_journal_get_data(j, "\xff", &p, &n)); P(sd_journal_get_data(j, "__X", &p, &n));
        P(sd_journal_enumerate_data(j, NULL, &n)); P(sd_journal_enumerate_data(j, &p, NULL)); P(sd_journal_enumerate_unique(j, &p, &n)); P(sd_journal_query_unique(j, "X")); P(sd_journal_enumerate_unique(j, NULL, &n)); P(sd_journal_enumerate_unique(j, &p, NULL)); P(sd_journal_enumerate_fields(j, NULL));
        P(sd_journal_get_data_threshold(j, NULL)); P(sd_journal_seek_cursor(j, NULL)); P(sd_journal_test_cursor(j, NULL)); P(sd_journal_get_catalog(j, NULL));
        sd_journal_close(j);
}

/* What was in the journal of the computer before a point in time. Only for comparing: this may be anything. */
static void computer(uint64_t until) {
        sd_journal *j = NULL;
        const void *p;
        size_t l, n = 0;
        P(sd_journal_open(&j, SD_JOURNAL_LOCAL_ONLY)); P(sd_journal_seek_realtime_usec(j, until));
        while (n++ < 20000 && sd_journal_previous(j) > 0) {
                entry(j, 0);
                SD_JOURNAL_FOREACH_DATA(j, p, l)
                        field("data", 1, p, l);
        }
        P(n);
        P(sd_journal_add_match(j, "PRIORITY=3", 0)); P(sd_journal_seek_realtime_usec(j, until));
        for (n = 0; n < 2000 && sd_journal_previous(j) > 0; n++)
                entry(j, 0);
        P(n);
        sd_journal_close(j);
}

int main(int argc, char *argv[]) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        if (argc > 1) {
                computer(strtoull(argv[1], NULL, 10) * 1000000);
                return 0;
        }
        data_dir = getenv("JOURNAL_DATA");
        if (!data_dir) {
                puts("no $JOURNAL_DATA");
                return 0;
        }
        nothing();
        open_all();
        descriptors();
        changes();
        raw_names();
        return 0;
}
