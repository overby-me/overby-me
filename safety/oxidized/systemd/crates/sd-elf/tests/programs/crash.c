// crash.c: many ways to die, see main().
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <unistd.h>

volatile int sink;
volatile int *nothing;
#define NOINLINE __attribute__((noinline))
#define INLINE static inline __attribute__((always_inline))

INLINE void inner_inline(int x) { sink += x; *nothing = x; sink--; }
INLINE void outer_inline(int x) { sink += 2; inner_inline(x * 3); sink++; }
NOINLINE void dereference(int x) { outer_inline(x); sink += 5; }
static NOINLINE void static_function(int x) { dereference(x + 1); sink++; }
NOINLINE void with_alloca(int n) { char *p = __builtin_alloca(n); memset(p, n, n); sink += p[n / 2]; static_function(n); sink += p[1]; }
NOINLINE void many_registers(long a, long b, long c, long d, long e, long f, long g, long h) {
    long x[40];
    for (int i = 0; i < 40; i++) x[i] = a * i + b;
    with_alloca((int) (x[3] % 100) + 200);
    sink += x[c % 40] + d * e + f * g + h;
}
NOINLINE void recurse(int n) { if (n == 0) many_registers(1, 2, 3, 4, 5, 6, 7, 8); else recurse(n - 1); sink++; }

static NOINLINE void handler(int sig) { sink += sig; many_registers(1, 2, 3, 4, 5, 6, 7, 8); sink++; }
NOINLINE void raise_it(void) { raise(SIGUSR1); sink++; }
NOINLINE void loop_until_signal(void) { for (;;) sink++; }
NOINLINE __attribute__((noreturn)) void ends_with_a_call(void) { abort(); }
NOINLINE void calls_noreturn(void) { sink++; ends_with_a_call(); }

static pthread_barrier_t barrier;
static NOINLINE void *waiting(void *arg) { pthread_barrier_wait(&barrier); for (;;) pause(); return arg; }
static NOINLINE void *spinning(void *arg) { pthread_barrier_wait(&barrier); for (;;) sink += (int) (intptr_t) arg; return arg; }
static NOINLINE void *dying(void *arg) { pthread_barrier_wait(&barrier); usleep(100000); recurse(3); return arg; }
static NOINLINE void threads(int n) {
    pthread_t t;
    pthread_barrier_init(&barrier, NULL, n + 1);
    for (int i = 0; i < n; i++)
        pthread_create(&t, NULL, i == n - 1 ? dying : i % 2 ? spinning : waiting, (void *) (intptr_t) i);
    waiting(NULL);
}

static int compare(const void *a, const void *b) { recurse(2); return *(const int *) a - *(const int *) b; }

int main(int argc, char **argv) {
    const char *how = argc > 1 ? argv[1] : "plain";
    if (!strcmp(how, "plain")) recurse(3);
    if (!strcmp(how, "deep")) recurse(100);
    if (!strcmp(how, "signal")) { signal(SIGUSR1, handler); raise_it(); }
    if (!strcmp(how, "altstack")) {
        static char stack[65536];
        stack_t ss = { .ss_sp = stack, .ss_size = sizeof(stack) };
        struct sigaction sa = { .sa_handler = handler, .sa_flags = SA_ONSTACK };
        sigaltstack(&ss, NULL);
        sigaction(SIGUSR1, &sa, NULL);
        raise_it();
    }
    if (!strcmp(how, "timer")) {
        struct itimerval it = { .it_value = { .tv_usec = 50000 } };
        signal(SIGALRM, handler);
        setitimer(ITIMER_REAL, &it, NULL);
        loop_until_signal();
    }
    if (!strcmp(how, "null")) { void (*volatile f)(void) = NULL; f(); }
    if (!strcmp(how, "wild")) { void (*volatile f)(void) = (void (*)(void)) 0x123456789ab; f(); }
    if (!strcmp(how, "stack")) { int x; void (*volatile f)(void) = (void (*)(void)) &x; f(); }
    if (!strcmp(how, "abort")) calls_noreturn();
    if (!strcmp(how, "assert")) { free((void *) &argc); }
    if (!strcmp(how, "qsort")) { int a[] = { 3, 1, 2 }; qsort(a, 3, sizeof(int), compare); }
    if (!strcmp(how, "threads")) threads(5);
    if (!strcmp(how, "manythreads")) threads(80);
    if (!strcmp(how, "smash")) { long a[2]; for (volatile int i = 0; i < 40; i++) a[i] = 0x4141414141414141; __asm__ volatile("" : : "r"(a) : "memory"); return 0; }
    if (!strcmp(how, "dlopen")) {
        void *d = dlopen(argv[2], RTLD_NOW);
        void (*f)(void (*)(int), int) = (void (*)(void (*)(int), int)) dlsym(d, "library_calls_back");
        f(recurse, 2);
    }
    if (!strcmp(how, "syscall")) { syscall(SYS_tgkill, getpid(), gettid(), SIGSEGV); }
    if (!strcmp(how, "sleep")) { alarm(1); signal(SIGALRM, SIG_DFL); sleep(100); }
    puts("still alive");
    return 1;
}
