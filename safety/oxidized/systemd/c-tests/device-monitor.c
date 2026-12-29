/* device-monitor.c: uevents, the database of udev, and writing to attributes, in namespaces of its own. Run once with each library and
 * compare. With $ALL_DEVICES it also asks the kernel for events of real devices and waits for what udevd makes of them, which only a
 * virtual machine is there for. */
#define _GNU_SOURCE
#include "namespace.h"
#include <endian.h>
#include <linux/netlink.h>
#include <poll.h>
#include <stdint.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <libudev.h>
#include <systemd/sd-device.h>
#include <systemd/sd-event.h>

#define P(call) printf("%-90s = %lld\n", #call, (long long) (call))
#define ELEMENTS(a) (sizeof(a) / sizeof(*(a)))

static const char *or_null(const char *s) {
        return s ? s : "(null)";
}

static int compare(const void *a, const void *b) {
        return strcmp(*(char *const *) a, *(char *const *) b);
}

static void words(const char *what, const char *value, const char *separators) {
        char *l[256], *copy = strdup(value), *state = NULL;
        size_t n = 0;
        for (char *w = strtok_r(copy, separators, &state); w && n < ELEMENTS(l); w = strtok_r(NULL, separators, &state))
                l[n++] = w;
        qsort(l, n, sizeof(*l), compare);
        printf("%s", what);
        for (size_t i = 0; i < n; i++)
                printf(" [%s]", l[i]);
        putchar('\n');
        free(copy);
}

static void show(sd_device *d) {
        const char *key, *value;
        uint64_t n = 0;
        sd_device_action_t action = 42;
        sd_id128_t id = SD_ID128_NULL;
        P(sd_device_get_action(d, &action)); P(action); P(sd_device_get_seqnum(d, &n)); P(n > 0); P(sd_device_get_is_initialized(d));
        P(sd_device_get_trigger_uuid(d, &id)); P(sd_id128_is_null(id)); P(sd_device_get_usec_initialized(d, &n));
        for (key = sd_device_get_property_first(d, &value); key; key = sd_device_get_property_next(d, &value)) {
                char what[256];
                snprintf(what, sizeof(what), "    %s", key);
                if (!strcmp(key, "DEVLINKS"))
                        words(what, value, " ");
                else if (!strcmp(key, "TAGS") || !strcmp(key, "CURRENT_TAGS"))
                        words(what, value, ":");
                else if (!strcmp(key, "SEQNUM") || !strcmp(key, "SYNTH_UUID"))
                        printf("%s\n", what);
                else
                        printf("%s=%s\n", what, value);
        }
}

/* MurmurHash2 with seed 0, and what udevd makes of it. */
static uint32_t hash(const char *s) {
        const uint32_t m = 0x5bd1e995;
        size_t l = strlen(s);
        uint32_t h = l;
        for (; l >= 4; s += 4, l -= 4) {
                uint32_t k;
                memcpy(&k, s, 4);
                k *= m;
                k ^= k >> 24;
                h = h * m ^ k * m;
        }
        if (l > 2) h ^= (uint32_t) (unsigned char) s[2] << 16;
        if (l > 1) h ^= (uint32_t) (unsigned char) s[1] << 8;
        if (l > 0) h = (h ^ (unsigned char) s[0]) * m;
        h = (h ^ h >> 13) * m;
        return h ^ h >> 15;
}

static uint64_t bloom(const char *s) {
        uint32_t h = hash(s);
        return 1ULL << (h & 63) | 1ULL << (h >> 6 & 63) | 1ULL << (h >> 12 & 63) | 1ULL << (h >> 18 & 63);
}

struct header {
        char prefix[8];
        uint32_t magic, header_size, properties_off, properties_len, subsystem_hash, devtype_hash, bloom_hi, bloom_lo;
};

/* As udevd does it. A '|' stands for a NUL byte. */
static size_t message(char *buf, const char *subsystem, const char *devtype, const char *tag, const char *properties) {
        uint64_t bits = tag ? bloom(tag) : 0;
        size_t l = strlen(properties);
        struct header h = {
                .prefix = "libudev", .magic = htobe32(0xfeedcafe), .header_size = sizeof(h), .properties_off = sizeof(h), .properties_len = l, .subsystem_hash = htobe32(hash(subsystem)),
                .devtype_hash = devtype ? htobe32(hash(devtype)) : 0, .bloom_hi = htobe32(bits >> 32), .bloom_lo = htobe32((uint32_t) bits),
        };
        memcpy(buf, &h, sizeof(h));
        for (size_t i = 0; i < l; i++)
                buf[sizeof(h) + i] = properties[i] == '|' ? 0 : properties[i];
        return sizeof(h) + l;
}

static int out;

static void send_to(uint32_t pid, uint32_t groups, const void *buf, size_t l) {
        struct sockaddr_nl a = { .nl_family = AF_NETLINK, .nl_pid = pid, .nl_groups = groups };
        if (sendto(out, buf, l, 0, (void *) &a, sizeof(a)) < 0)
                printf("send: errno %d\n", errno);
}

static void receive(sd_device_monitor *m) {
        for (;;) {
                sd_device *d = (void *) -1;
                int r = sd_device_monitor_receive(m, &d);
                printf("  receive = %d, %s\n", r, d == (void *) -1 ? "untouched" : d ? "a device" : "nothing");
                if (r > 0)
                        show(d);
                if (d != (void *) -1)
                        sd_device_unref(d);
                struct pollfd p = { .fd = sd_device_monitor_get_fd(m), .events = POLLIN };
                if (poll(&p, 1, 0) <= 0)
                        return;
        }
}

#define LO "DEVPATH=/devices/virtual/net/lo|SUBSYSTEM=net|INTERFACE=lo|IFINDEX=1|"
#define NULL_ "DEVPATH=/devices/virtual/mem/null|SUBSYSTEM=mem|MAJOR=1|MINOR=3|DEVNAME=/dev/null|"

static void messages(sd_device_monitor *m) {
        char buf[8192];
        size_t l;
        struct sockaddr_nl a = {};
        socklen_t al = sizeof(a);
        static const struct { const char *subsystem, *devtype, *tag, *properties; } good[] = {
                { "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO },
                { "mem", "a type", "seat", "ACTION=change|SEQNUM=2|" NULL_ "DEVTYPE=a type|TAGS=:seat:x:|CURRENT_TAGS=:seat:|DEVLINKS=/dev/a /dev/b|USEC_INITIALIZED=5|" },
                { "mem", NULL, "x", "ACTION=remove|SEQNUM=3|" NULL_ "TAGS=:x:|" },
                { "mem", NULL, NULL, "ACTION=move|SEQNUM=4|" NULL_ "WITH_NEWLINE=x\nrest|" },
                { "x", NULL, NULL, "ACTION=bind|SEQNUM=5|DEVPATH=/devices/nonexistent|SUBSYSTEM=x|" },
                /* These are not complete, or wrong. */
                { "net", NULL, NULL, "ACTION=add|" LO }, { "net", NULL, NULL, "SEQNUM=1|" LO }, { "net", NULL, NULL, "ACTION=add|SEQNUM=1|SUBSYSTEM=net|IFINDEX=1|" },
                { "net", NULL, NULL, "ACTION=add|SEQNUM=1|DEVPATH=/devices/virtual/net/lo|" }, { "net", NULL, NULL, "ACTION=explode|SEQNUM=1|" LO }, { "net", NULL, NULL, "ACTION=add|SEQNUM=1|x|" LO },
                { "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO "no end" }, { "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO "|" }, { "net", NULL, NULL, "" }, { "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO "X=\xff|" },
        };
        for (size_t i = 0; i < ELEMENTS(good); i++) {
                printf("message %zu\n", i);
                l = message(buf, good[i].subsystem, good[i].devtype, good[i].tag, good[i].properties);
                send_to(0, 2, buf, l);
                receive(m);
        }
        puts("not from udevd");
        l = message(buf, "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO);
        ((struct header *) buf)->magic = 0; send_to(0, 2, buf, l); receive(m);
        l = message(buf, "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO);
        ((struct header *) buf)->properties_off = l; send_to(0, 2, buf, l); receive(m);
        ((struct header *) buf)->properties_off = l - 32; send_to(0, 2, buf, l); receive(m);
        ((struct header *) buf)->properties_off = l - 31; send_to(0, 2, buf, l); receive(m);
        send_to(0, 2, "libudev", 8); receive(m);
        send_to(0, 2, "no NUL byte in it, but long enough", 34); receive(m);
        static const char kernel[] = "add@/devices/virtual/net/lo\0ACTION=add\0DEVPATH=/devices/virtual/net/lo\0SUBSYSTEM=net\0IFINDEX=1\0SEQNUM=9";
        send_to(0, 2, kernel, sizeof(kernel)); receive(m);
        send_to(0, 2, "neither udevd nor the kernel\0ACTION=add\0", 41); receive(m);
        send_to(0, 2, "add@/devices/virtual/net/lo-and-nothing", 40); receive(m);
        puts("directly to the monitor");
        getsockname(sd_device_monitor_get_fd(m), (void *) &a, &al);
        l = message(buf, "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO);
        send_to(a.nl_pid, 0, buf, l); receive(m);
}

static void filters(void) {
        sd_device *mem = NULL, *net = NULL;
        sd_device_new_from_syspath(&mem, "/sys/devices/virtual/mem");
        sd_device_new_from_syspath(&net, "/sys/class/net/lo");
        for (int i = 0; i < 12; i++) {
                sd_device_monitor *m = NULL;
                const char *s = (void *) -1;
                printf("filter %d\n", i);
                P(sd_device_monitor_new(&m));
                switch (i) {
                case 0:
                        P(sd_device_monitor_ref(m) == m); P(sd_device_monitor_unref(m));
                        P(sd_device_monitor_get_events(m)); uint64_t t = 1; P(sd_device_monitor_get_timeout(m, &t)); P(t); P(sd_device_monitor_get_timeout(m, NULL));
                        P(sd_device_monitor_get_description(m, &s)); puts(or_null(s)); P(sd_device_monitor_set_description(m, "a monitor \xff")); P(sd_device_monitor_set_description(m, "a monitor \xff"));
                        P(sd_device_monitor_get_description(m, &s)); puts(or_null(s)); P(sd_device_monitor_set_description(m, NULL)); P(sd_device_monitor_set_description(m, NULL));
                        P(sd_device_monitor_get_description(m, NULL)); P(sd_device_monitor_receive(m, NULL));
                        P(sd_device_monitor_set_receive_buffer_size(m, 1 << 20)); P(sd_device_monitor_set_receive_buffer_size(m, 1ULL << 40));
                        break;
                case 1: P(sd_device_monitor_filter_add_match_subsystem_devtype(m, "mem", NULL)); break;
                case 2: P(sd_device_monitor_filter_add_match_subsystem_devtype(m, "mem", "a type")); P(sd_device_monitor_filter_add_match_subsystem_devtype(m, "net", NULL)); break;
                case 3: P(sd_device_monitor_filter_add_match_subsystem_devtype(m, "mem", "another type")); break;
                case 4: P(sd_device_monitor_filter_add_match_tag(m, "x")); P(sd_device_monitor_filter_add_match_tag(m, "x")); break;
                case 5: P(sd_device_monitor_filter_add_match_tag(m, "seat")); P(sd_device_monitor_filter_add_match_tag(m, "a")); P(sd_device_monitor_filter_add_match_tag(m, "b")); break;
                case 6: P(sd_device_monitor_filter_add_match_sysattr(m, "mtu", "65536", 1)); P(sd_device_monitor_filter_add_match_sysattr(m, "mtu", "65536", 1)); break;
                case 7: P(sd_device_monitor_filter_add_match_sysattr(m, "mtu", NULL, 0)); P(sd_device_monitor_filter_add_match_sysattr(m, "mtu", NULL, 0)); break;
                case 8: P(sd_device_monitor_filter_add_match_parent(m, net, 1)); P(sd_device_monitor_filter_add_match_parent(m, net, 1)); break;
                case 9: P(sd_device_monitor_filter_add_match_parent(m, net, 0)); P(sd_device_monitor_filter_add_match_parent(m, mem, 1)); break;
                case 10: P(sd_device_monitor_filter_add_match_tag(m, "x")); P(sd_device_monitor_filter_update(m)); P(sd_device_monitor_filter_remove(m)); break;
                case 11: P(sd_device_monitor_filter_add_match_tag(m, "x")); P(sd_device_monitor_filter_add_match_subsystem_devtype(m, "mem", NULL)); break;
                }
                /* First the library looks at each message, then the kernel does. */
                messages(m);
                P(sd_device_monitor_filter_update(m)); P(sd_device_monitor_filter_update(m));
                messages(m);
                P(sd_device_monitor_unref(m));
        }
        sd_device_unref(mem);
        sd_device_unref(net);
}

static void null_monitor(void) {
        P(sd_device_monitor_new(NULL)); P(sd_device_monitor_ref(NULL)); P(sd_device_monitor_unref(NULL)); P(sd_device_monitor_get_fd(NULL)); P(sd_device_monitor_get_events(NULL));
        P(sd_device_monitor_get_timeout(NULL, NULL)); P(sd_device_monitor_set_receive_buffer_size(NULL, 1)); P(sd_device_monitor_set_description(NULL, "x")); P(sd_device_monitor_get_description(NULL, NULL));
        P(sd_device_monitor_receive(NULL, NULL)); P(sd_device_monitor_filter_add_match_subsystem_devtype(NULL, "x", NULL)); P(sd_device_monitor_filter_add_match_tag(NULL, "x"));
        P(sd_device_monitor_filter_add_match_sysattr(NULL, "x", NULL, 1)); P(sd_device_monitor_filter_add_match_parent(NULL, NULL, 1)); P(sd_device_monitor_filter_update(NULL)); P(sd_device_monitor_filter_remove(NULL));
        sd_device_monitor *m = NULL;
        P(sd_device_monitor_new(&m)); P(sd_device_monitor_filter_add_match_subsystem_devtype(m, NULL, NULL)); P(sd_device_monitor_filter_add_match_tag(m, NULL)); P(sd_device_monitor_filter_add_match_sysattr(m, NULL, NULL, 1));
        P(sd_device_monitor_filter_add_match_parent(m, NULL, 1)); P(sd_device_monitor_unref(m));
}

struct state {
        sd_event *event;
        int n, stop_at, free_at, fail_at;
};

static int handler(sd_device_monitor *m, sd_device *d, void *userdata) {
        struct state *s = userdata;
        const char *path = NULL;
        sd_device_get_syspath(d, &path);
        printf("  callback %d: %s, running %d\n", ++s->n, path, sd_device_monitor_is_running(m));
        P(sd_device_monitor_get_event(m) == s->event);
        if (s->n == s->stop_at) {
                P(sd_device_monitor_stop(m)); P(sd_device_monitor_is_running(m));
        }
        if (s->n == s->free_at) {
                P(sd_device_monitor_unref(m));
                P(sd_device_get_syspath(d, &path)); puts(path);
        }
        return s->n == s->fail_at ? -EIO : 7;
}

static int other_handler(sd_device_monitor *m, sd_device *d, void *userdata) {
        printf("  the other callback, userdata %d\n", *(int *) userdata);
        return 0;
}

static void run(sd_event *e) {
        for (int r; (r = sd_event_run(e, 0)) != 0;) {
                printf("  run = %d\n", r);
                if (r < 0)
                        return;
        }
}

/* The monitor in an event loop: callbacks that stop and free it, errors of theirs, and everything out of order. */
static void loop(void) {
        char buf[8192];
        size_t l = message(buf, "net", NULL, NULL, "ACTION=add|SEQNUM=1|" LO);
        sd_event *e = NULL;
        sd_device_monitor *m = NULL;
        const char *description = NULL;
        int number = 42, enabled = 0;

        P(sd_device_monitor_attach_event(NULL, NULL)); P(sd_device_monitor_detach_event(NULL)); P(sd_device_monitor_get_event(NULL)); P(sd_device_monitor_get_event_source(NULL));
        P(sd_device_monitor_is_running(NULL)); P(sd_device_monitor_start(NULL, NULL, NULL)); P(sd_device_monitor_stop(NULL));

        P(sd_event_new(&e)); P(sd_device_monitor_new(&m));
        struct state s = { .event = e };
        P(sd_device_monitor_get_event(m)); P(sd_device_monitor_get_event_source(m)); P(sd_device_monitor_is_running(m)); P(sd_device_monitor_detach_event(m));
        P(sd_device_monitor_attach_event(m, e)); P(sd_device_monitor_attach_event(m, e)); P(sd_device_monitor_attach_event(m, NULL)); P(sd_device_monitor_get_event(m) == e);
        P(sd_device_monitor_start(m, handler, &s)); P(sd_device_monitor_is_running(m));
        P(sd_event_source_get_description(sd_device_monitor_get_event_source(m), &description)); puts(or_null(description));
        P(sd_device_monitor_set_description(m, "renamed")); P(sd_event_source_get_description(sd_device_monitor_get_event_source(m), &description)); puts(or_null(description));
        P(sd_event_source_get_io_fd(sd_device_monitor_get_event_source(m)) == sd_device_monitor_get_fd(m)); P(sd_event_source_get_userdata(sd_device_monitor_get_event_source(m)) == m);
        send_to(0, 2, buf, l); send_to(0, 2, buf, l); run(e);
        send_to(0, 2, "nonsense that is long enough to be read", 40); run(e);

        puts("stopped");
        P(sd_device_monitor_stop(m)); P(sd_device_monitor_stop(m)); P(sd_device_monitor_is_running(m));
        send_to(0, 2, buf, l); run(e);
        P(sd_device_monitor_start(m, other_handler, &number)); P(sd_device_monitor_is_running(m)); run(e);
        send_to(0, 2, buf, l); run(e);
        P(sd_device_monitor_start(m, handler, &s)); send_to(0, 2, buf, l); run(e);
        puts("without a callback");
        P(sd_device_monitor_start(m, NULL, NULL)); send_to(0, 2, buf, l); run(e);
        puts("turned off behind its back");
        P(sd_event_source_set_enabled(sd_device_monitor_get_event_source(m), SD_EVENT_OFF)); send_to(0, 2, buf, l); P(sd_device_monitor_start(m, handler, &s)); run(e);
        send_to(0, 2, buf, l); run(e);
        puts("detached");
        P(sd_device_monitor_detach_event(m)); P(sd_device_monitor_is_running(m)); P(sd_device_monitor_get_event(m)); P(sd_device_monitor_get_event_source(m)); send_to(0, 2, buf, l); run(e);
        P(sd_device_monitor_attach_event(m, e)); P(sd_device_monitor_start(m, handler, &s)); run(e);
        puts("stopped in its callback");
        s.stop_at = s.n + 1; send_to(0, 2, buf, l); send_to(0, 2, buf, l); run(e); P(sd_device_monitor_is_running(m));
        P(sd_device_monitor_start(m, handler, &s)); run(e);
        puts("an error of the callback");
        s.fail_at = s.n + 1; send_to(0, 2, buf, l); run(e);
        P(sd_event_source_get_enabled(sd_device_monitor_get_event_source(m), &enabled)); P(enabled);
        P(sd_device_monitor_start(m, handler, &s)); send_to(0, 2, buf, l); run(e);
        puts("freed in its callback");
        s.free_at = s.n + 1; send_to(0, 2, buf, l); send_to(0, 2, buf, l); run(e);

        puts("stopped before it was started");
        P(sd_device_monitor_new(&m)); P(sd_device_monitor_attach_event(m, e)); P(sd_device_monitor_stop(m)); P(sd_device_monitor_start(m, handler, &s)); P(sd_device_monitor_is_running(m));
        send_to(0, 2, buf, l); run(e);
        P(sd_device_monitor_stop(m)); P(sd_device_monitor_start(m, handler, &s)); send_to(0, 2, buf, l); run(e);
        P(sd_device_monitor_unref(m));
        puts("the default loop, and one that outlives the reference to its loop");
        P(sd_device_monitor_new(&m)); P(sd_device_monitor_start(m, other_handler, &number));
        sd_event *d = NULL;
        P(sd_event_default(&d)); P(sd_device_monitor_get_event(m) == d); send_to(0, 2, buf, l); run(d); P(sd_event_unref(d)); P(sd_event_unref(e));
        P(sd_device_monitor_is_running(m)); P(sd_device_monitor_unref(m)); P(sd_event_default(NULL));
}

/* The kernel's own events, which only libudev can listen to. */
static void show_kernel(struct udev_monitor *m) {
        struct pollfd p = { .fd = udev_monitor_get_fd(m), .events = POLLIN };
        while (poll(&p, 1, 100) > 0) {
                struct udev_device *d = udev_monitor_receive_device(m);
                printf("  from the kernel: %s %s %s %s, number %d, initialized %d, uuid %d\n", d ? udev_device_get_action(d) : "nothing", d ? udev_device_get_syspath(d) : "", d ? udev_device_get_sysname(d) : "",
                       d ? udev_device_get_subsystem(d) : "", d && udev_device_get_seqnum(d) > 0, d && udev_device_get_is_initialized(d),
                       d && udev_device_get_property_value(d, "SYNTH_UUID") ? (int) strlen(udev_device_get_property_value(d, "SYNTH_UUID")) : -1);
                udev_device_unref(d);
        }
}

static void attribute(sd_device *d, const char *name) {
        const char *cached = NULL, *read = NULL;
        sd_device *fresh = NULL;
        const char *syspath;
        sd_device_get_syspath(d, &syspath);
        int r = sd_device_get_sysattr_value(d, name, &cached), r2 = -1;
        if (sd_device_new_from_syspath(&fresh, syspath) >= 0)
                r2 = sd_device_get_sysattr_value(fresh, name, &read);
        printf("  %s is %d %s, and really %d %s\n", name, r, or_null(cached), r2, or_null(read));
        sd_device_unref(fresh);
}

static void writes(void) {
        struct udev_monitor *k = udev_monitor_new_from_netlink(NULL, "kernel");
        P(udev_monitor_enable_receiving(k));
        sd_device *lo = NULL;
        sd_id128_t id = SD_ID128_NULL;
        P(sd_device_new_from_syspath(&lo, "/sys/class/net/lo"));
        attribute(lo, "mtu");
        P(sd_device_set_sysattr_value(lo, "mtu", "1500")); attribute(lo, "mtu");
        P(sd_device_set_sysattr_value(lo, "mtu", "1501\n\r\n")); attribute(lo, "mtu");
        P(sd_device_set_sysattr_value(lo, "mtu", "nonsense")); attribute(lo, "mtu");
        P(sd_device_set_sysattr_value(lo, "./power/../mtu", "1502")); attribute(lo, "mtu"); attribute(lo, "power/../mtu");
        P(sd_device_set_sysattr_value(lo, "ifindex", "3")); attribute(lo, "ifindex");
        P(sd_device_set_sysattr_value(lo, "ifalias", "\xff alias")); attribute(lo, "ifalias");
        P(sd_device_set_sysattr_value(lo, "ifalias", "")); attribute(lo, "ifalias");
        P(sd_device_set_sysattr_value(lo, "ifalias", "\n")); attribute(lo, "ifalias");
        char *longer = malloc(6000);
        memset(longer, 'x', 5999);
        longer[5999] = 0;
        P(sd_device_set_sysattr_value(lo, "ifalias", longer)); attribute(lo, "ifalias");
        longer[255] = 0;
        P(sd_device_set_sysattr_value(lo, "ifalias", longer)); attribute(lo, "ifalias");
        free(longer);
        P(sd_device_set_sysattr_valuef(lo, "mtu", "%d%s%c", 15, "0", '3')); attribute(lo, "mtu");
        /* More than fit into registers, of both kinds. */
        P(sd_device_set_sysattr_valuef(lo, "ifalias", "%d %s %ld %.1f %u %c %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %.1f %d %s", 1, "two", 3L, 4.5, 5U, '6', 7., 8., 9., 10., 11., 12., 13., 14., 15.5, 16, "end"));
        attribute(lo, "ifalias");
        P(sd_device_set_sysattr_value(lo, "statistics", "x")); P(sd_device_set_sysattr_value(lo, "nonexistent", "x")); P(sd_device_set_sysattr_value(lo, "uevent", "nonsense"));
        struct udev_device *u = udev_device_new_from_syspath(NULL, "/sys/class/net/lo");
        P(udev_device_set_sysattr_value(u, "mtu", "1504")); puts(or_null(udev_device_get_sysattr_value(u, "mtu"))); P(udev_device_set_sysattr_value(u, "mtu", "x")); P(udev_device_set_sysattr_value(u, "mtu", NULL));
        puts(or_null(udev_device_get_sysattr_value(u, "mtu"))); P(udev_device_set_sysattr_value(u, NULL, "x"));
        udev_device_unref(u);
        show_kernel(k);

        for (sd_device_action_t a = 0; a < _SD_DEVICE_ACTION_MAX; a++)
                printf("trigger %d: %d\n", (int) a, sd_device_trigger(lo, a));
        P(sd_device_trigger_with_uuid(lo, SD_DEVICE_CHANGE, &id)); P(sd_id128_is_null(id));
        P(sd_device_set_sysattr_value(lo, "uevent", "change"));
        show_kernel(k);
        P(sd_device_get_sysattr_value(lo, "uevent", NULL));
        sd_device_unref(lo);
        P(udev_monitor_filter_add_match_subsystem_devtype(k, "nonexistent", NULL));
        P(udev_monitor_filter_update(k));
        sd_device_new_from_syspath(&lo, "/sys/class/net/lo");
        P(sd_device_trigger(lo, SD_DEVICE_CHANGE)); P(sd_device_trigger(lo, SD_DEVICE_CHANGE));
        /* None of the two passes the filter. */
        errno = 0; P(udev_monitor_receive_device(k)); P(errno);
        sd_device_unref(lo);
        udev_monitor_unref(k);
}

static void database(void) {
        sd_device *lo = NULL;
        const char *s = NULL, *address = NULL, *subsystem, *again, *tag, *key;
        mkdir("/run/udev/data", 0755);
        P(sd_device_new_from_syspath(&lo, "/sys/class/net/lo"));
        P(sd_device_get_is_initialized(lo)); P(sd_device_get_usec_initialized(lo, NULL)); P(sd_device_get_property_value(lo, "ID_X", &s)); P(sd_device_get_tag_first(lo));
        P(sd_device_get_property_value(lo, "IFINDEX", &address)); P(sd_device_get_subsystem(lo, &subsystem));
        /* The entry appears while the device is in use, as at boot. */
        tag = sd_device_get_tag_first(lo);
        key = sd_device_get_property_first(lo, NULL);
        write_file("/run/udev/data/n1", "I:1234\nE:ID_X=x\nE:IFINDEX=7\nE:EMPTY=\nE:nothing\nE:with space=1\nE:.HIDDEN=1\nG:seat\nQ:seat\nG:old\nQ:in valid\nS:net/lo\nS:/absolute\nS:../up\nL:-5\nW:7\nV:1\nX:unknown\n"
                                        "nonsense\n\n\nK\nE:ID_Y=with=equals\nE:ID_Z=\xff\nE:ID_W=not complete");
        printf("%d %d\n", tag == NULL, key != NULL);
        /* The database changed what there is, so there is no next one. */
        P(sd_device_get_property_next(lo, NULL)); P(sd_device_get_tag_next(lo));
        P(sd_device_get_property_value(lo, "ID_X", &s)); puts(or_null(s));
        P(sd_device_get_subsystem(lo, &again)); P(again == subsystem);
        show(lo);
        char links[256] = "";
        for (s = sd_device_get_devlink_first(lo); s; s = sd_device_get_devlink_next(lo))
                strcat(strcat(links, s), " ");
        words("links", links, " ");
        P(sd_device_has_tag(lo, "old")); P(sd_device_has_current_tag(lo, "old")); P(sd_device_has_current_tag(lo, "seat"));
        /* It is read once. */
        write_file("/run/udev/data/n1", "E:ID_X=changed\n");
        P(sd_device_get_property_value(lo, "ID_X", &s)); puts(or_null(s));
        sd_device_unref(lo);
        P(sd_device_new_from_syspath(&lo, "/sys/class/net/lo")); P(sd_device_get_property_value(lo, "ID_X", &s)); puts(or_null(s)); P(sd_device_get_usec_initialized(lo, NULL)); P(sd_device_get_usec_since_initialized(lo, NULL));
        sd_device_unref(lo);

        struct udev_device *u = udev_device_new_from_syspath(NULL, "/sys/class/net/lo");
        unlink("/run/udev/data/n1");
        struct udev_list_entry *e = udev_device_get_properties_list_entry(u), *next = udev_list_entry_get_next(e);
        P(udev_device_get_tags_list_entry(u));
        write_file("/run/udev/data/n1", "E:ID_X=x\nG:one\nG:two\nQ:two\nS:b\nS:a\n");
        P(udev_device_get_is_initialized(u));
        /* The old list still is there, and a new one is made when somebody asks for it. */
        puts(udev_list_entry_get_name(e)); P(udev_list_entry_get_next(e) == next);
        udev_list_entry_foreach(e, udev_device_get_properties_list_entry(u))
                if (strcmp(udev_list_entry_get_name(e), "TAGS") && strcmp(udev_list_entry_get_name(e), "DEVLINKS"))
                        printf("%s=%s\n", udev_list_entry_get_name(e), udev_list_entry_get_value(e));
        udev_list_entry_foreach(e, udev_device_get_tags_list_entry(u))
                printf("tag %s\n", udev_list_entry_get_name(e));
        udev_list_entry_foreach(e, udev_device_get_current_tags_list_entry(u))
                printf("current tag %s\n", udev_list_entry_get_name(e));
        udev_list_entry_foreach(e, udev_device_get_devlinks_list_entry(u))
                printf("link %s\n", udev_list_entry_get_name(e));
        udev_device_unref(u);

        /* Without udevd. */
        struct udev_queue *q = udev_queue_new(NULL);
        P(udev_queue_get_udev_is_active(q)); P(udev_queue_get_queue_is_empty(q));
        int fd = udev_queue_get_fd(q);
        write_file("/run/udev/queue", ""); P(udev_queue_get_queue_is_empty(q));
        struct pollfd p = { .fd = fd, .events = POLLIN };
        P(poll(&p, 1, 0)); unlink("/run/udev/queue"); P(poll(&p, 1, 0)); P(udev_queue_flush(q)); P(poll(&p, 1, 0)); P(udev_queue_get_queue_is_empty(q));
        udev_queue_unref(q);
        mkdir("/run/udev/tags", 0755); mkdir("/run/udev/tags/one", 0755);
        write_file("/run/udev/tags/one/n1", ""); write_file("/run/udev/tags/one/n99", ""); write_file("/run/udev/tags/one/c1:3", ""); write_file("/run/udev/tags/one/junk", ""); write_file("/run/udev/tags/one/.x", "");
        sd_device_enumerator *en = NULL;
        P(sd_device_enumerator_new(&en)); P(sd_device_enumerator_allow_uninitialized(en)); P(sd_device_enumerator_add_match_tag(en, "one"));
        /* An entry is wrong. The first call says so, the second one has found something nevertheless. */
        for (int i = 0; i < 2; i++)
                for (sd_device *d = sd_device_enumerator_get_device_first(en); d; d = sd_device_enumerator_get_device_next(en)) {
                        sd_device_get_syspath(d, &s);
                        printf("%d: %s\n", i, s);
                }
        P(sd_device_enumerator_unref(en));
}

/* From the kernel over udevd to both monitors. */
static void with_udevd(void) {
        static const char *const paths[] = { "/sys/devices/virtual/mem/null", "/sys/class/net/lo", "/sys/devices/virtual/tty/tty1", "/sys/devices/virtual/mem/zero" };
        for (size_t i = 0; i < ELEMENTS(paths); i++) {
                sd_device *d = NULL, *e = NULL;
                sd_device_monitor *m = NULL;
                sd_id128_t sent = SD_ID128_NULL, got = SD_ID128_NULL;
                struct udev_monitor *u = udev_monitor_new_from_netlink(NULL, "udev");
                printf("%s\n", paths[i]);
                P(sd_device_new_from_syspath(&d, paths[i])); P(sd_device_monitor_new(&m)); P(sd_device_monitor_filter_add_match_parent(m, d, 1)); P(sd_device_monitor_filter_update(m)); P(udev_monitor_enable_receiving(u));
                P(sd_device_trigger_with_uuid(d, SD_DEVICE_CHANGE, &sent));
                struct pollfd p = { .fd = sd_device_monitor_get_fd(m), .events = POLLIN }, q = { .fd = udev_monitor_get_fd(u), .events = POLLIN };
                int r = 0;
                while (r <= 0 && poll(&p, 1, 10000) > 0)
                        r = sd_device_monitor_receive(m, &e);
                P(r);
                if (r > 0) {
                        P(sd_device_get_trigger_uuid(e, &got)); P(sd_id128_equal(sent, got));
                        show(e);
                }
                for (struct udev_device *f; poll(&q, 1, 10000) > 0; udev_device_unref(f)) {
                        f = udev_monitor_receive_device(u);
                        const char *id = f ? udev_device_get_property_value(f, "SYNTH_UUID") : NULL;
                        if (!id || !sd_id128_string_equal(id, sent))
                                continue;
                        struct udev_list_entry *l;
                        printf("  %s %s initialized %d\n", udev_device_get_action(f), udev_device_get_syspath(f), udev_device_get_is_initialized(f));
                        udev_list_entry_foreach(l, udev_device_get_tags_list_entry(f))
                                printf("  tag %s\n", udev_list_entry_get_name(l));
                        udev_device_unref(f);
                        break;
                }
                sd_device_unref(e); sd_device_unref(d); sd_device_monitor_unref(m); udev_monitor_unref(u);
        }
}

int main(void) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        if (getenv("ALL_DEVICES"))
                with_udevd();
        enter_namespaces();
        mount_new("sysfs", "/sys");
        mount_new("tmpfs", "/run/udev");
        out = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT);
        null_monitor();
        filters();
        loop();
        writes();
        database();
        return 0;
}
