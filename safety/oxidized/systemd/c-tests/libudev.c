/* libudev.c: calls every function of the libudev it is linked to and prints the results, with errno where the function promises one. Run
 * once with each library and compare. Reads only: the monitors listen, and nothing is written to an attribute that exists. With
 * $ALL_DEVICES it goes over all devices of the computer, which has to be a virtual machine then. With $DEBUG the library logs on standard
 * error what it does. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include <linux/netlink.h>
#include <libudev.h>

#define P(call) printf("%-90s = %lld\n", #call, (long long) (call))
/* With errno, for functions that set it on failure. */
#define E(call) do { errno = 0; long long r_ = (long long) (call); int e_ = errno; printf("%-90s = %s, errno %d\n", #call, r_ ? "something" : "nothing", r_ ? 0 : e_); } while (0)
#define ELEMENTS(a) (sizeof(a) / sizeof(*(a)))

static const char *or_null(const char *s) {
        return s ? s : "(null)";
}

static int compare(const void *a, const void *b) {
        return strcmp(*(char *const *) a, *(char *const *) b);
}

/* These are made out of sets, so their words have no order. */
static void words(const char *what, const char *value, const char *separators) {
        char *l[1024], *copy = strdup(value), *state = NULL;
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

static void property(const char *name, const char *value) {
        char what[4096];
        snprintf(what, sizeof(what), "    %s", name);
        if (!strcmp(name, "DEVLINKS"))
                words(what, value, " ");
        else if (!strcmp(name, "TAGS") || !strcmp(name, "CURRENT_TAGS"))
                words(what, value, ":");
        else
                printf("%s=%s\n", what, or_null(value));
}

/* libudev sorts the lists by name. */
static void list(const char *what, struct udev_list_entry *first) {
        struct udev_list_entry *e;
        size_t n = 0;
        printf("  %s\n", what);
        udev_list_entry_foreach(e, first) {
                const char *name = udev_list_entry_get_name(e);
                property(name, udev_list_entry_get_value(e));
                if (udev_list_entry_get_by_name(first, name) != e)
                        n++;
        }
        printf("  not found by name: %zu, and %p\n", n, (void *) udev_list_entry_get_by_name(first, "nonexistent"));
}

static const char *const attributes[] = {
        "uevent", "subsystem", "driver", "module", "modalias", "dev", "size", "address", "ifindex", "vendor", "idVendor", "product", "name", "", "nonexistent", "\xff", "power",
};

#define TEXT(f) do { errno = 0; const char *s_ = f(d); int e_ = errno; printf("  %s = %s, errno %d\n", #f, or_null(s_), s_ ? 0 : e_); } while (0)

static void show(struct udev_device *d, int all) {
        TEXT(udev_device_get_syspath);
        TEXT(udev_device_get_devpath);
        TEXT(udev_device_get_sysname);
        TEXT(udev_device_get_subsystem);
        TEXT(udev_device_get_driver);
        TEXT(udev_device_get_devnode);
        printf("  devtype %s, number %s, action %s\n", or_null(udev_device_get_devtype(d)), or_null(udev_device_get_sysnum(d)), or_null(udev_device_get_action(d)));
        P(udev_device_get_devnum(d)); P(udev_device_get_seqnum(d)); P(udev_device_get_is_initialized(d));
        P(udev_device_has_tag(d, "seat")); P(udev_device_has_current_tag(d, "seat")); P(udev_device_has_tag(d, NULL)); P(udev_device_has_current_tag(d, NULL));
        E(udev_device_get_usec_since_initialized(d));

        struct udev_list_entry *properties = udev_device_get_properties_list_entry(d);
        list("properties", properties);
        list("links", udev_device_get_devlinks_list_entry(d));
        list("tags", udev_device_get_tags_list_entry(d));
        list("current tags", udev_device_get_current_tags_list_entry(d));
        /* A list stays while the others are asked for, and is the same again. */
        P(udev_device_get_properties_list_entry(d) == properties);
        P(udev_device_get_tags_list_entry(d) == udev_device_get_tags_list_entry(d));
        struct udev_list_entry *e;
        udev_list_entry_foreach(e, properties) {
                const char *name = udev_list_entry_get_name(e), *value = udev_device_get_property_value(d, name);
                if (!value || strcmp(value, udev_list_entry_get_value(e)))
                        printf("  %s is %s\n", name, or_null(value));
        }
        E(udev_device_get_property_value(d, "NONEXISTENT")); E(udev_device_get_property_value(d, "")); E(udev_device_get_property_value(d, NULL));
        E(udev_device_get_sysattr_value(d, NULL));
        if (!all)
                return;
        list("attributes", udev_device_get_sysattr_list_entry(d));
        for (size_t i = 0; i < ELEMENTS(attributes); i++) {
                errno = 0;
                const char *v = udev_device_get_sysattr_value(d, attributes[i]);
                int e_ = errno;
                printf("  attr{%s} = %s, errno %d, the same again: %d\n", attributes[i], or_null(v), v ? 0 : e_, udev_device_get_sysattr_value(d, attributes[i]) == v);
        }
}

static void one(struct udev *udev, const char *what, struct udev_device *d, int e) {
        printf("%s = %s, errno %d\n", what, d ? "a device" : "nothing", d ? 0 : e);
        if (!d)
                return;
        show(d, 1);
        P(udev_device_get_udev(d) == udev);
        P(udev_device_ref(d) == d); P(udev_device_unref(d));
        size_t n = 0;
        for (struct udev_device *p = udev_device_get_parent(d); p; p = udev_device_get_parent(p), n++) {
                printf(" parent %zu\n", n);
                show(p, 0);
                P(udev_device_get_udev(p) == udev);
        }
        E(udev_device_get_parent(d));
        P(udev_device_get_parent(d) == udev_device_get_parent(d));
        static const char *const parents[][2] = { { "usb", "usb_device" }, { "pci", NULL }, { "block", "disk" }, { "", NULL }, { "nonexistent", NULL }, { NULL, NULL } };
        for (size_t i = 0; i < ELEMENTS(parents); i++) {
                errno = 0;
                struct udev_device *p = udev_device_get_parent_with_subsystem_devtype(d, parents[i][0], parents[i][1]);
                int e_ = errno, found = 0;
                for (struct udev_device *q = d; q; q = udev_device_get_parent(q))
                        found |= q == p;
                printf("  parent %s %s = %s, errno %d, one of those above: %d\n", or_null(parents[i][0]), or_null(parents[i][1]), p ? udev_device_get_syspath(p) : "(null)", p ? 0 : e_, found);
        }
        P(udev_device_unref(d));
}
#define NEW(f, ...) do { errno = 0; struct udev_device *d_ = f(udev, __VA_ARGS__); one(udev, #f "(" #__VA_ARGS__ ")", d_, errno); } while (0)

/* Reading an attribute can wake a device, and some drivers do not take that well, so this is for a virtual machine only. */
static int all_devices(void) {
        return getenv("ALL_DEVICES") != NULL;
}

static void devices(struct udev *udev) {
        static const char *const syspaths[] = {
                "/sys/class/mem/null", "/sys//devices/./virtual/mem/zero/", "/sys/class/net/lo", "/sys/class/tty/tty1", "/sys", "/sys/devices", "/sys/nonexistent", "/dev/null", "", "/sys/bus/usb",
                "/sys/bus/usb/drivers/hub", "/sys/class/mem/\xff", "/sys/module/kernel", NULL, "/sys/bus/usb/devices/usb1", "/sys/class/input/event0", "/sys/class/input/mouse0", "/sys/class/drm/card0",
                "/sys/class/drm/card1", "/sys/class/sound/card0", "/sys/class/sound/controlC0",
        };
        for (size_t i = 0; i < ELEMENTS(syspaths); i++) {
                if (!syspaths[i] && !all_devices())
                        break;
                if (!syspaths[i])
                        continue;
                printf("%s: ", syspaths[i]);
                NEW(udev_device_new_from_syspath, syspaths[i]);
        }
        errno = 0;
        P(udev_device_new_from_syspath(udev, NULL)); P(errno);
        NEW(udev_device_new_from_devnum, 'c', makedev(1, 3)); NEW(udev_device_new_from_devnum, 'b', makedev(1, 3)); NEW(udev_device_new_from_devnum, 'x', makedev(1, 3));
        NEW(udev_device_new_from_devnum, 'c', 0);
        NEW(udev_device_new_from_subsystem_sysname, "mem", "null"); NEW(udev_device_new_from_subsystem_sysname, "subsystem", "pci"); NEW(udev_device_new_from_subsystem_sysname, "drivers", "usb:hub");
        NEW(udev_device_new_from_subsystem_sysname, "module", "kernel"); NEW(udev_device_new_from_subsystem_sysname, NULL, "null"); NEW(udev_device_new_from_subsystem_sysname, "mem", NULL);
        NEW(udev_device_new_from_subsystem_sysname, "mem", "..");
        NEW(udev_device_new_from_device_id, "c1:3"); NEW(udev_device_new_from_device_id, "n1"); NEW(udev_device_new_from_device_id, "+mem:null"); NEW(udev_device_new_from_device_id, "x");
        NEW(udev_device_new_from_device_id, NULL);
}

/* What udevd gives to a program that a rule runs. */
static void environment(struct udev *udev) {
        static const char *const complete[] = {
                "ACTION=change", "DEVPATH=/devices/virtual/mem/null", "SUBSYSTEM=mem", "SEQNUM=4711", "MAJOR=1", "MINOR=3", "DEVNAME=null", "DEVMODE=0666", "DEVTYPE=a type", "DRIVER=a driver",
                "DEVLINKS=/dev/b /dev/a /dev/with\\x20escape", "TAGS=:seat:uaccess:", "CURRENT_TAGS=:seat:", "USEC_INITIALIZED=1", "IFINDEX=7", "DISKSEQ=3", "DEVUID=0", "DEVGID=6",
                "UDEV_DATABASE_VERSION=1", "MIXED=\xff", "with space=x", "EMPTY=", "ID_X=y=z", ".HIDDEN=1", "SYNTH_UUID=0", "ID_Y=\"quoted\" *",
        };
        static const char *const more[][2] = {
                { "nothing", NULL }, { "action", "ACTION=nonsense" }, { "seqnum", "SEQNUM=0" }, { "devpath", "DEVPATH=relative" }, { "devname", "DEVNAME=/etc/passwd" }, { "mode", "DEVMODE=99999" },
                { "drivers", "SUBSYSTEM=drivers" }, { "major", "MAJOR=x" }, { "no major", "MAJOR=0" }, { "ifindex", "IFINDEX=-1" }, { "link", "DEVLINKS=/etc/passwd" }, { "tag", "TAGS=:a b:" },
                { "driver", "DEVPATH=/bus/usb/drivers/hub" }, { "version", "UDEV_DATABASE_VERSION=x" }, { "time", "USEC_INITIALIZED=x" }, { "sys", "DEVPATH=" }, { "uid", "DEVUID=root" },
                { "not utf-8", "DEVTYPE=\xff" },
        };
        for (size_t i = 0; i < ELEMENTS(more); i++) {
                clearenv();
                /* Copies, since C writes into the environment. */
                char *copies[ELEMENTS(complete) + 1] = {};
                for (size_t j = 0; j < ELEMENTS(complete); j++)
                        putenv(copies[j] = strdup(complete[j]));
                if (more[i][1])
                        putenv(copies[ELEMENTS(complete)] = strdup(more[i][1]));
                printf("%s: ", more[i][0]);
                errno = 0;
                struct udev_device *d = udev_device_new_from_environment(udev);
                one(udev, "udev_device_new_from_environment()", d, errno);
                clearenv();
                for (size_t j = 0; j < ELEMENTS(copies); j++)
                        free(copies[j]);
        }
        setenv("ACTION", "add", 1);
        E(udev_device_new_from_environment(udev));
}

static size_t count(struct udev_enumerate *e, int details) {
        size_t n = 0;
        errno = 0;
        struct udev_list_entry *i, *first = udev_enumerate_get_list_entry(e);
        printf("first: %s, errno %d\n", first ? "something" : "nothing", first ? 0 : errno);
        udev_list_entry_foreach(i, first) {
                const char *syspath = udev_list_entry_get_name(i);
                printf("%4zu %s %s\n", n++, syspath, or_null(udev_list_entry_get_value(i)));
                if (details) {
                        struct udev_device *d = udev_device_new_from_syspath(udev_enumerate_get_udev(e), syspath);
                        if (d)
                                show(d, 0);
                        udev_device_unref(d);
                }
        }
        /* This list may have duplicates, so there is no index. */
        P(udev_list_entry_get_by_name(first, first ? udev_list_entry_get_name(first) : "x"));
        P(udev_enumerate_get_list_entry(e) == first);
        return n;
}

static void enumerate(struct udev *udev) {
        struct udev_enumerate *e = udev_enumerate_new(udev);
        P(udev_enumerate_get_udev(e) == udev);
        if (!all_devices()) {
                struct udev_device *null = udev_device_new_from_syspath(udev, "/sys/devices/virtual/mem/null");
                P(udev_enumerate_add_match_parent(e, null)); udev_device_unref(null);
                count(e, 0); P(udev_enumerate_scan_devices(e)); count(e, 0); P(udev_enumerate_add_match_sysname(e, "null")); P(udev_enumerate_scan_devices(e)); count(e, 1);
                P(udev_enumerate_add_syspath(e, "/sys/class/mem/zero")); count(e, 0); P(udev_enumerate_unref(e));
                return;
        }
        /* Before a scan there is nothing, and after a scan still not, until there is a condition. */
        count(e, 0);
        P(udev_enumerate_scan_devices(e));
        count(e, 0);
        P(udev_enumerate_add_match_subsystem(e, "*"));
        count(e, 0);
        P(udev_enumerate_scan_devices(e));
        count(e, 1);
        P(udev_enumerate_scan_subsystems(e));
        count(e, 0);
        P(udev_enumerate_add_match_is_initialized(e));
        P(udev_enumerate_scan_subsystems(e));
        count(e, 0);
        P(udev_enumerate_ref(e) == e); P(udev_enumerate_unref(e)); P(udev_enumerate_unref(e));

        static const struct { int (*add)(struct udev_enumerate *, const char *); const char *what, *names[4]; } names[] = {
                { udev_enumerate_add_match_subsystem, "subsystem", { "net", "input", "net", NULL } },
                { udev_enumerate_add_nomatch_subsystem, "not subsystem", { "[a-s]*", "x86cpu", "\xff", NULL } },
                { udev_enumerate_add_match_sysname, "sysname", { "[ln]*", "event?", "", NULL } },
                { udev_enumerate_add_match_tag, "tag", { "seat", "seat", "uaccess", NULL } },
        };
        for (size_t i = 0; i < ELEMENTS(names); i++) {
                e = udev_enumerate_new(udev);
                for (size_t j = 0; j < ELEMENTS(names[i].names); j++) {
                        printf("%s %s: %d\n", names[i].what, or_null(names[i].names[j]), names[i].add(e, names[i].names[j]));
                        P(udev_enumerate_scan_devices(e));
                        count(e, 0);
                }
                udev_enumerate_unref(e);
        }
        static const struct { int (*add)(struct udev_enumerate *, const char *, const char *); const char *what, *pairs[4][2]; } pairs[] = {
                { udev_enumerate_add_match_sysattr, "sysattr", { { "ro", "1" }, { "ro", NULL }, { NULL, "x" }, { "removable", "0" } } },
                { udev_enumerate_add_nomatch_sysattr, "not sysattr", { { "dev", NULL }, { "type", "[0-9]*" }, { NULL, NULL }, { "nonexistent", "" } } },
                { udev_enumerate_add_match_property, "property", { { "ID_BUS", "usb" }, { "ID_INPUT", NULL }, { NULL, "x" }, { "ID_INPUT*", "1" } } },
        };
        for (size_t i = 0; i < ELEMENTS(pairs); i++) {
                e = udev_enumerate_new(udev);
                for (size_t j = 0; j < ELEMENTS(pairs[i].pairs); j++) {
                        const char *a = pairs[i].pairs[j][0], *b = pairs[i].pairs[j][1];
                        printf("%s %s %s: %d\n", pairs[i].what, or_null(a), or_null(b), pairs[i].add(e, a, b));
                        P(udev_enumerate_scan_devices(e));
                        count(e, 0);
                }
                udev_enumerate_unref(e);
        }

        e = udev_enumerate_new(udev);
        struct udev_device *usb = udev_device_new_from_syspath(udev, "/sys/bus/usb/devices/usb1");
        P(udev_enumerate_add_match_parent(e, NULL)); P(udev_enumerate_add_match_parent(e, usb));
        udev_device_unref(usb);
        P(udev_enumerate_scan_devices(e));
        count(e, 0);
        /* These are added whatever the conditions are, in the right order, and once. */
        P(udev_enumerate_add_syspath(e, "/sys/class/mem/zero")); P(udev_enumerate_add_syspath(e, "/sys/class/mem/null")); P(udev_enumerate_add_syspath(e, "/sys/class/mem/null"));
        P(udev_enumerate_add_syspath(e, NULL)); P(udev_enumerate_add_syspath(e, "/sys/nonexistent")); P(udev_enumerate_add_syspath(e, "/etc"));
        count(e, 0);
        P(udev_enumerate_scan_devices(e));
        count(e, 0);
        udev_enumerate_unref(e);
        /* Without a scan they do not come out at all. */
        e = udev_enumerate_new(udev);
        P(udev_enumerate_add_syspath(e, "/sys/class/mem/zero"));
        count(e, 0);
        udev_enumerate_unref(e);
}

static void queue(struct udev *udev) {
        struct udev_queue *q = udev_queue_new(udev);
        P(udev_queue_get_udev(q) == udev); P(udev_queue_flush(q)); P(udev_queue_get_kernel_seqnum(q)); P(udev_queue_get_udev_seqnum(q)); P(udev_queue_get_udev_is_active(q));
        P(udev_queue_get_queue_is_empty(q)); P(udev_queue_get_seqnum_is_finished(q, 1)); P(udev_queue_get_seqnum_sequence_is_finished(q, 1, 2)); E(udev_queue_get_queued_list_entry(q));
        int fd = udev_queue_get_fd(q);
        P(fd >= 0); P(udev_queue_get_fd(q) == fd); P(udev_queue_flush(q));
        P(udev_queue_ref(q) == q); P(udev_queue_unref(q)); P(udev_queue_unref(q));
}

static void hwdb(struct udev *udev) {
        errno = 0;
        struct udev_hwdb *h = udev_hwdb_new(udev);
        printf("hardware database: %d, errno %d\n", h != NULL, h ? 0 : errno);
        if (!h)
                return;
        static const char *const modaliases[] = { "usb:v1D6Bp0001*", "usb:v046DpC52B*", "pci:v00008086d00001C2D*", "nonexistent", "", "\xff" };
        for (size_t i = 0; i < ELEMENTS(modaliases); i++) {
                errno = 0;
                struct udev_list_entry *e = udev_hwdb_get_properties_list_entry(h, modaliases[i], i);
                printf("%s: errno %d\n", modaliases[i], e ? 0 : errno);
                list("properties", e);
        }
        E(udev_hwdb_get_properties_list_entry(h, NULL, 0));
        P(udev_hwdb_ref(h) == h); P(udev_hwdb_unref(h)); P(udev_hwdb_unref(h));
}

static void monitor(struct udev *udev) {
        static const char *const names[] = { "udev", "kernel", "", "nonexistent", NULL };
        for (size_t i = 0; i < ELEMENTS(names); i++) {
                errno = 0;
                struct udev_monitor *m = udev_monitor_new_from_netlink(udev, names[i]);
                printf("monitor %s: %d, errno %d\n", or_null(names[i]), m != NULL, m ? 0 : errno);
                if (!m)
                        continue;
                int fd = udev_monitor_get_fd(m), size = 0;
                socklen_t l = sizeof(size);
                struct sockaddr_nl a = {};
                P(udev_monitor_get_udev(m) == udev); P(fd >= 0); P(udev_monitor_get_fd(m) == fd);
                getsockopt(fd, SOL_SOCKET, SO_RCVBUF, &size, &l);
                printf("buffer %d\n", size);
                P(udev_monitor_set_receive_buffer_size(m, 4096)); P(udev_monitor_set_receive_buffer_size(m, 4096)); P(udev_monitor_set_receive_buffer_size(m, -1)); P(udev_monitor_set_receive_buffer_size(m, 0));
                l = sizeof(size);
                getsockopt(fd, SOL_SOCKET, SO_RCVBUF, &size, &l);
                printf("buffer %d\n", size);
                l = sizeof(a);
                getsockname(fd, (struct sockaddr *) &a, &l);
                printf("groups %u\n", a.nl_groups);
                P(udev_monitor_filter_add_match_subsystem_devtype(m, "nonexistent", NULL)); P(udev_monitor_filter_add_match_subsystem_devtype(m, "nonexistent", NULL));
                P(udev_monitor_filter_add_match_subsystem_devtype(m, "nonexistent", "x")); P(udev_monitor_filter_add_match_subsystem_devtype(m, NULL, "x"));
                P(udev_monitor_filter_add_match_tag(m, "nonexistent")); P(udev_monitor_filter_add_match_tag(m, "nonexistent")); P(udev_monitor_filter_add_match_tag(m, NULL));
                P(udev_monitor_filter_update(m)); P(udev_monitor_filter_update(m)); P(udev_monitor_enable_receiving(m));
                E(udev_monitor_receive_device(m));
                P(udev_monitor_filter_remove(m)); P(udev_monitor_filter_remove(m)); P(udev_monitor_enable_receiving(m));
                /* More than a socket filter can hold. */
                for (int j = 0; j < 200; j++) {
                        char tag[32];
                        snprintf(tag, sizeof(tag), "tag%d", j);
                        udev_monitor_filter_add_match_tag(m, tag);
                }
                P(udev_monitor_filter_update(m));
                P(udev_monitor_ref(m) == m); P(udev_monitor_unref(m)); P(udev_monitor_unref(m));
        }
}

static void encode(void) {
        static const char *const texts[] = { "", "plain", "a b", "\xc3\xa9t\xc3\xa9", "\xff\xfe", "/dev/x\\y", "\xe2\x82\xac", "#+-.:=@_!", "\x01\x7f" };
        for (size_t i = 0; i < ELEMENTS(texts); i++)
                for (size_t l = 0; l < 40; l++) {
                        char buf[64];
                        memset(buf, 'X', sizeof(buf));
                        int r = udev_util_encode_string(texts[i], buf, l);
                        buf[sizeof(buf) - 1] = 0;
                        printf("encode(%s, %zu) = %d %s, then %s\n", texts[i], l, r, buf, buf + strlen(buf) + (l > 0));
                }
        char c[2];
        P(udev_util_encode_string(NULL, c, 2)); P(udev_util_encode_string("x", NULL, 2));
}

static void nothing(void) {
        P(udev_ref(NULL)); P(udev_unref(NULL)); P(udev_get_userdata(NULL)); udev_set_userdata(NULL, NULL); udev_set_log_fn(NULL, NULL); P(udev_get_log_priority(NULL));
        P(udev_list_entry_get_next(NULL)); P(udev_list_entry_get_by_name(NULL, "x")); P(udev_list_entry_get_by_name(NULL, NULL)); P(udev_list_entry_get_name(NULL)); P(udev_list_entry_get_value(NULL));
        P(udev_device_ref(NULL)); P(udev_device_unref(NULL)); E(udev_device_get_udev(NULL)); E(udev_device_get_parent(NULL)); E(udev_device_get_parent_with_subsystem_devtype(NULL, "x", NULL));
        E(udev_device_get_devpath(NULL)); E(udev_device_get_subsystem(NULL)); E(udev_device_get_devtype(NULL)); E(udev_device_get_syspath(NULL)); E(udev_device_get_sysname(NULL)); E(udev_device_get_sysnum(NULL));
        E(udev_device_get_devnode(NULL)); P(udev_device_get_is_initialized(NULL)); E(udev_device_get_devlinks_list_entry(NULL)); E(udev_device_get_properties_list_entry(NULL));
        E(udev_device_get_tags_list_entry(NULL)); E(udev_device_get_current_tags_list_entry(NULL)); E(udev_device_get_sysattr_list_entry(NULL)); E(udev_device_get_property_value(NULL, "x"));
        E(udev_device_get_driver(NULL)); E(udev_device_get_devnum(NULL)); E(udev_device_get_action(NULL)); E(udev_device_get_seqnum(NULL)); P(udev_device_get_usec_since_initialized(NULL));
        E(udev_device_get_sysattr_value(NULL, "x")); P(udev_device_set_sysattr_value(NULL, "x", "y")); P(udev_device_has_tag(NULL, "x")); P(udev_device_has_current_tag(NULL, "x"));
        P(udev_monitor_ref(NULL)); P(udev_monitor_unref(NULL)); P(udev_monitor_get_udev(NULL)); P(udev_monitor_enable_receiving(NULL)); P(udev_monitor_set_receive_buffer_size(NULL, 1)); P(udev_monitor_get_fd(NULL));
        P(udev_monitor_receive_device(NULL)); P(udev_monitor_filter_add_match_subsystem_devtype(NULL, "x", NULL)); P(udev_monitor_filter_add_match_tag(NULL, "x")); P(udev_monitor_filter_update(NULL));
        P(udev_monitor_filter_remove(NULL));
        P(udev_enumerate_ref(NULL)); P(udev_enumerate_unref(NULL)); E(udev_enumerate_get_udev(NULL)); P(udev_enumerate_add_match_subsystem(NULL, "x")); P(udev_enumerate_add_nomatch_subsystem(NULL, "x"));
        P(udev_enumerate_add_match_sysattr(NULL, "x", NULL)); P(udev_enumerate_add_nomatch_sysattr(NULL, "x", NULL)); P(udev_enumerate_add_match_property(NULL, "x", NULL)); P(udev_enumerate_add_match_sysname(NULL, "x"));
        P(udev_enumerate_add_match_tag(NULL, "x")); P(udev_enumerate_add_match_parent(NULL, NULL)); P(udev_enumerate_add_match_is_initialized(NULL)); P(udev_enumerate_add_syspath(NULL, "/sys/class/mem/null"));
        P(udev_enumerate_scan_devices(NULL)); P(udev_enumerate_scan_subsystems(NULL)); E(udev_enumerate_get_list_entry(NULL));
        P(udev_queue_ref(NULL)); P(udev_queue_unref(NULL)); E(udev_queue_get_udev(NULL)); P(udev_queue_get_kernel_seqnum(NULL)); P(udev_queue_get_udev_seqnum(NULL)); P(udev_queue_get_udev_is_active(NULL));
        P(udev_queue_get_queue_is_empty(NULL)); P(udev_queue_get_seqnum_is_finished(NULL, 1)); P(udev_queue_get_seqnum_sequence_is_finished(NULL, 1, 2)); P(udev_queue_get_fd(NULL)); P(udev_queue_flush(NULL));
        E(udev_queue_get_queued_list_entry(NULL)); P(udev_hwdb_ref(NULL)); P(udev_hwdb_unref(NULL)); E(udev_hwdb_get_properties_list_entry(NULL, "x", 0));
}

/* An object may go from one thread to another. */
static void *in_a_thread(void *p) {
        struct udev_device *d = p;
        list("properties", udev_device_get_properties_list_entry(d));
        struct udev_device *parent = udev_device_get_parent(d);
        if (parent)
                list("properties of the parent", udev_device_get_properties_list_entry(parent));
        return udev_device_unref(d);
}

int main(void) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        nothing();
        struct udev *udev = udev_new();
        int userdata;
        P(udev_get_userdata(udev)); udev_set_userdata(udev, &userdata); P(udev_get_userdata(udev) == &userdata); P(udev_ref(udev) == udev); P(udev_unref(udev) == udev);
        P(udev_get_log_priority(udev)); udev_set_log_priority(udev, 3); P(udev_get_log_priority(udev)); udev_set_log_priority(udev, getenv("DEBUG") ? 7 : 6);
        encode();
        devices(udev);
        devices(NULL);
        enumerate(udev);
        queue(udev);
        hwdb(udev);
        monitor(udev);
        struct udev_device *lo = udev_device_new_from_syspath(udev, all_devices() ? "/sys/bus/usb/devices/usb1" : "/sys/class/net/lo");
        pthread_t t;
        void *r = udev;
        if (lo) {
                pthread_create(&t, NULL, in_a_thread, lo);
                pthread_join(t, &r);
                P(r);
        }
        environment(udev);
        P(udev_unref(udev));
        return 0;
}
