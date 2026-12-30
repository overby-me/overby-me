/* What tests use on the way to a function that our library has, and what it does not have itself, as no program in Rust calls it. Linked into the
 * tests only. It is no part of the library, and a test about one of these functions does not count: see build.nu. */
#define _GNU_SOURCE
#include <errno.h>
#include <fenv.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

/* This has no declaration if the other strerror_r() is wanted. */
int __xpg_strerror_r(int e, char *text, size_t size);

char *strerror(int e)
{
	static char text[128];
	__xpg_strerror_r(e, text, sizeof text);
	return text;
}

int vfprintf(FILE *f, const char *format, va_list args)
{
	char text[16384];
	int n = vsnprintf(text, sizeof text, format, args);
	if (n < 0 || (size_t)n >= sizeof text)
		abort();
	return fwrite(text, 1, n, f) == (size_t)n ? n : -1;
}

int putchar(int c)
{
	return fputc(c, stdout);
}

static unsigned long seed = 1;

void srand(unsigned s)
{
	seed = s;
}

int rand(void)
{
	seed = seed * 6364136223846793005UL + 1;
	return seed >> 33;
}

int select(int n, fd_set *r, fd_set *w, fd_set *e, struct timeval *t)
{
	return syscall(SYS_select, n, r, w, e, t);
}

int execl(const char *path, const char *first, ...)
{
	char *args[64] = {(char *)first};
	va_list l;
	va_start(l, first);
	for (int i = 0; args[i]; i++) {
		if (i == 62)
			abort();
		args[i + 1] = va_arg(l, char *);
	}
	va_end(l);
	return execv(path, args);
}

static int mask_one(int how, int s)
{
	sigset_t set;
	sigemptyset(&set);
	if (sigaddset(&set, s))
		return -1;
	return sigprocmask(how, &set, 0);
}

int sighold(int s)
{
	return mask_one(SIG_BLOCK, s);
}

int sigrelse(int s)
{
	return mask_one(SIG_UNBLOCK, s);
}

int sigignore(int s)
{
	return signal(s, SIG_IGN) == SIG_ERR ? -1 : 0;
}

/* Nobody is cancelled, since a test that calls pthread_cancel() is not linked. */
int pthread_setcancelstate(int state, int *old)
{
	if (old)
		*old = PTHREAD_CANCEL_ENABLE;
	return state == PTHREAD_CANCEL_ENABLE || state == PTHREAD_CANCEL_DISABLE ? 0 : EINVAL;
}

static int *value_of(sem_t *s)
{
	return (int *)s;
}

int sem_init(sem_t *s, int shared, unsigned value)
{
	(void)shared;
	*value_of(s) = value;
	return 0;
}

int sem_destroy(sem_t *s)
{
	(void)s;
	return 0;
}

int sem_getvalue(sem_t *s, int *value)
{
	*value = __atomic_load_n(value_of(s), __ATOMIC_SEQ_CST);
	return 0;
}

int sem_post(sem_t *s)
{
	int saved = errno;
	__atomic_add_fetch(value_of(s), 1, __ATOMIC_SEQ_CST);
	syscall(SYS_futex, value_of(s), FUTEX_WAKE, 1, 0, 0, 0);
	errno = saved;
	return 0;
}

int sem_trywait(sem_t *s)
{
	int v = __atomic_load_n(value_of(s), __ATOMIC_SEQ_CST);
	while (v > 0)
		if (__atomic_compare_exchange_n(value_of(s), &v, v - 1, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST))
			return 0;
	errno = EAGAIN;
	return -1;
}

int sem_timedwait(sem_t *s, const struct timespec *until)
{
	while (sem_trywait(s))
		if (syscall(SYS_futex, value_of(s), FUTEX_WAIT_BITSET | FUTEX_CLOCK_REALTIME, 0, until, 0, FUTEX_BITSET_MATCH_ANY) && errno != EAGAIN)
			return -1;
	return 0;
}

int sem_wait(sem_t *s)
{
	return sem_timedwait(s, 0);
}

/* The rest is for libc-test's mtest.c, which measures errors as a long double and looks at the state of the processor. */
long double copysignl(long double x, long double y)
{
	return __builtin_copysignl(x, y);
}

long double scalbnl(long double x, int n)
{
	__asm__("fscale" : "+t"(x) : "u"((long double)n));
	return x;
}

static unsigned mxcsr(void)
{
	unsigned v;
	__asm__("stmxcsr %0" : "=m"(v));
	return v;
}

int feclearexcept(int which)
{
	unsigned v = mxcsr() & ~(which & FE_ALL_EXCEPT);
	__asm__("fnclex; ldmxcsr %0" : : "m"(v));
	return 0;
}

int fetestexcept(int which)
{
	unsigned short x87;
	__asm__("fnstsw %0" : "=m"(x87));
	return (mxcsr() | x87) & which & FE_ALL_EXCEPT;
}

int fegetround(void)
{
	return mxcsr() >> 3 & 0xc00;
}

int fesetround(int mode)
{
	unsigned short x87;
	unsigned v;
	if (mode & ~0xc00)
		return -1;
	__asm__("fnstcw %0" : "=m"(x87));
	x87 = (x87 & ~0xc00) | mode;
	v = (mxcsr() & ~0x6000) | mode << 3;
	__asm__("fldcw %0; ldmxcsr %1" : : "m"(x87), "m"(v));
	return 0;
}
