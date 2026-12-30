/* What test_progs.c does for the tests of the kernel's tools/testing/selftests/bpf/prog_tests, for one of them: $TEST with the subtest in the first
 * argument, and a status that says whether anything has failed. */
#include "test_progs.h"

struct test_env env;
int env_verbosity;

static const char *wanted;
static int started, failed;

bool test__start_subtest_with_desc(const char *name, const char *description) {
        if (wanted && strcmp(wanted, name) != 0)
                return false;
        started++;
        return true;
}

bool test__start_subtest(const char *name) {
        return test__start_subtest_with_desc(name, NULL);
}

void test__end_subtest(void) {}
void test__force_log(void) {}

void test__fail(void) {
        failed++;
}

void test__skip(void) {
        printf("skipped\n");
        failed++;
}

void TEST(void);

int main(int argc, char *argv[]) {
        wanted = argc > 1 ? argv[1] : NULL;
        TEST();
        if (wanted && !started) {
                printf("There is no such subtest\n");
                return 2;
        }
        return failed != 0;
}
