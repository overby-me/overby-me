// A library with metadata of its package and of what it may load, and a name that is not that of its file.
extern volatile int library_sink;
volatile int library_sink;
__asm__(
    ".pushsection .note.dlopen,\"a\",@note\n.balign 4\n.long 4\n.long 1f-0f\n.long 0x407c0c0a\n.asciz \"FDO\"\n"
    "0: .asciz \"[{\\\"soname\\\":[\\\"libz.so.1\\\"],\\\"feature\\\":\\\"z\\\",\\\"description\\\":\\\"Compression\\\",\\\"priority\\\":\\\"suggested\\\"}]\"\n1:\n.balign 4\n.popsection\n");
static __attribute__((noinline)) void hidden(void (*f)(int), int n) { f(n); library_sink++; }
void library_calls_back(void (*f)(int), int n) { hidden(f, n); library_sink++; }
