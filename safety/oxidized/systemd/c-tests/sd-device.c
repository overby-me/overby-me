/* sd-device.c: asks the libsystemd it is linked to about devices and prints every result: about some virtual ones, and with $ALL_DEVICES
 * about all of the computer, which has to be a virtual machine then. Run once with each library and compare. Reads only. What C keeps in
 * hash tables has no order, so it is sorted here. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include <systemd/sd-device.h>

#define P(call) printf("%-90s = %lld\n", #call, (long long) (call))
#define NO ((void *) -1)
#define ELEMENTS(a) (sizeof(a) / sizeof(*(a)))

static const char *or_null(const char *s) {
        return s == NO ? "(untouched)" : s ? s : "(null)";
}

static int compare(const void *a, const void *b) {
        return strcmp(*(char *const *) a, *(char *const *) b);
}

/* Prints the texts in order, and frees the copies. */
static void sorted(const char *what, char **l, size_t n) {
        if (n > 0)
                qsort(l, n, sizeof(*l), compare);
        printf("  %s: %zu", what, n);
        for (size_t i = 0; i < n; i++) {
                printf(" [%s]", l[i]);
                free(l[i]);
        }
        free(l);
        putchar('\n');
}

static void add(char ***l, size_t *n, const char *s) {
        *l = realloc(*l, (*n + 1) * sizeof(**l));
        (*l)[(*n)++] = strdup(s);
}

/* DEVLINKS and TAGS are made out of sets, so their words have no order either. */
static void words(const char *what, const char *value, const char *separators) {
        char **l = NULL, *copy = strdup(value), *state = NULL;
        size_t n = 0;
        for (char *w = strtok_r(copy, separators, &state); w; w = strtok_r(NULL, separators, &state))
                add(&l, &n, w);
        free(copy);
        sorted(what, l, n);
}

static void text(const char *what, int r, const char *s) {
        printf("  %s = %d %s\n", what, r, or_null(s));
}
#define TEXT(f) do { const char *s_ = NO; int r_ = f(d, &s_); text(#f, r_, s_); } while (0)
#define NUMBER(t, f) do { t v_ = 42; int r_ = f(d, &v_); printf("  %s = %d %llu\n", #f, r_, (unsigned long long) v_); } while (0)
#define LIST(first, next) do { \
                char **l_ = NULL; size_t n_ = 0; \
                for (const char *s_ = first(d); s_; s_ = next(d)) add(&l_, &n_, s_); \
                sorted(#first, l_, n_); \
                P(next(d)); \
        } while (0)

/* Those that do not change while the computer is used, some of them binary, some links, some of other devices, some that cannot exist. */
static const char *const attributes[] = {
        "uevent", "subsystem", "driver", "module", "modalias", "dev", "size", "ro", "removable", "address", "ifindex", "type", "vendor", "device",
        "class", "idVendor", "idProduct", "bcdDevice", "manufacturer", "product", "name", "model", "phys", "uniq", "queue/rotational",
        "queue/logical_block_size", "device/model", "device/vendor", "device/subsystem", "../uevent", "./uevent", "power/../uevent", "descriptors",
        "config", "edid", "", ".", "/uevent", "nonexistent", "nonexistent/nonexistent", "power", "id/vendor", "properties", "mtu", "\xff\xfe",
        "../../../../../../../../../../etc/passwd", "statistics", "bConfigurationValue", "bInterfaceClass", "label", "partition", "start",
};

static void show(sd_device *d, int all) {
        const char *s, *v = NO, *v2;
        sd_device *p = NO;
        size_t size;

        TEXT(sd_device_get_syspath);
        TEXT(sd_device_get_devpath);
        TEXT(sd_device_get_sysname);
        TEXT(sd_device_get_sysnum);
        TEXT(sd_device_get_subsystem);
        TEXT(sd_device_get_driver_subsystem);
        TEXT(sd_device_get_devtype);
        TEXT(sd_device_get_driver);
        TEXT(sd_device_get_devname);
        TEXT(sd_device_get_device_id);
        NUMBER(dev_t, sd_device_get_devnum);
        NUMBER(int, sd_device_get_ifindex);
        NUMBER(uint64_t, sd_device_get_diskseq);
        NUMBER(uint64_t, sd_device_get_seqnum);
        NUMBER(uint64_t, sd_device_get_usec_initialized);
        NUMBER(sd_device_action_t, sd_device_get_action);
        P(sd_device_get_is_initialized(d));
        P(sd_device_get_usec_since_initialized(d, NULL));
        P(sd_device_get_trigger_uuid(d, NULL));

        LIST(sd_device_get_tag_first, sd_device_get_tag_next);
        LIST(sd_device_get_current_tag_first, sd_device_get_current_tag_next);
        LIST(sd_device_get_devlink_first, sd_device_get_devlink_next);
        LIST(sd_device_get_sysattr_first, sd_device_get_sysattr_next);

        for (s = sd_device_get_property_first(d, &v); s; s = sd_device_get_property_next(d, &v)) {
                const char *again = NULL;
                int r = sd_device_get_property_value(d, s, &again);
                if (r != 0 || strcmp(again, v))
                        printf("  property %s is %s in the list, and %d %s\n", s, v, r, again);
                if (!strcmp(s, "DEVLINKS"))
                        words(s, v, " ");
                else if (!strcmp(s, "TAGS") || !strcmp(s, "CURRENT_TAGS"))
                        words(s, v, ":");
                else
                        printf("  %s=%s\n", s, v);
        }
        printf("  after the last property: %s\n", or_null(v));
        v = NO;
        s = sd_device_get_property_next(d, &v);
        printf("  after that: %s %s\n", or_null(s), or_null(v));
        P(sd_device_get_property_value(d, "NONEXISTENT", &v));
        P(sd_device_get_property_value(d, "", &v));
        P(sd_device_get_property_value(d, "\xff", &v));
        P(sd_device_has_tag(d, "seat"));
        P(sd_device_has_current_tag(d, "seat"));
        P(sd_device_has_tag(d, ""));
        P(sd_device_has_tag(d, "\xff"));

        for (size_t i = 0; i < (all ? ELEMENTS(attributes) : 9); i++) {
                const char *a = attributes[i];
                v = NO;
                int r = sd_device_get_sysattr_value(d, a, &v);
                printf("  attr{%s} = %d %s\n", a, r, or_null(v));
                size = 42;
                v2 = NO;
                r = sd_device_get_sysattr_value_with_size(d, a, &v2, &size);
                uint64_t sum = 0;
                for (size_t j = 0; r >= 0 && j <= size; j++)
                        sum = sum * 31 + (unsigned char) v2[j];
                printf("  with size: %d %zu %llx\n", r, size, (unsigned long long) sum);
                /* The first one still is where it was, and it is the same again. */
                s = NO;
                r = sd_device_get_sysattr_value(d, a, &s);
                if (r < 0 ? s != NO : s != v || strlen(s) > size)
                        printf("  another pointer for the same value\n");
        }

        int r = sd_device_get_parent(d, &p);
        printf("  parent = %d", r);
        if (r >= 0) {
                sd_device *q = NULL;
                sd_device_get_syspath(p, &s);
                sd_device_get_parent(d, &q);
                printf(" %s, the same again: %d", s, p == q);
        }
        putchar('\n');
        static const char *const parents[][2] = { { "usb", "usb_device" }, { "pci", NULL }, { "block", "disk" }, { "usb", "" }, { "", NULL }, { "input", NULL } };
        for (size_t i = 0; i < ELEMENTS(parents); i++) {
                p = NO;
                s = NULL;
                r = sd_device_get_parent_with_subsystem_devtype(d, parents[i][0], parents[i][1], &p);
                if (r >= 0)
                        sd_device_get_syspath(p, &s);
                printf("  parent %s %s = %d %s\n", parents[i][0], or_null(parents[i][1]), r, p == NO ? "(untouched)" : s);
        }
        if (all) {
                char **l = NULL;
                size_t n = 0, good = 0;
                for (sd_device *c = sd_device_get_child_first(d, &s); c; c = sd_device_get_child_next(d, &s)) {
                        sd_device *same = NULL;
                        const char *path, *child;
                        add(&l, &n, s);
                        r = sd_device_new_child(&same, d, s);
                        sd_device_get_syspath(d, &path);
                        sd_device_get_syspath(c, &child);
                        good += r == 0 && same == c && strlen(child) > 0;
                        sd_device_unref(same);
                }
                printf("  after the last child: %s\n", or_null(s));
                sorted("children", l, n);
                P(good == n);
                P(sd_device_get_child_next(d, NULL));
        }
}

static void one(const char *what, int r, sd_device *d) {
        printf("%s = %d\n", what, r);
        if (r >= 0)
                show(d, 1);
        else if (d != NO)
                puts("  a device in spite of the error");
        if (d != NO)
                sd_device_unref(d);
}
#define NEW(f, ...) do { sd_device *d_ = NO; int r_ = f(&d_, __VA_ARGS__); one(#f "(" #__VA_ARGS__ ")", r_, d_); } while (0)

static void constructors(void) {
        struct stat st;
        stat("/dev/null", &st);
        NEW(sd_device_new_from_stat_rdev, &st);
        stat("/etc", &st);
        NEW(sd_device_new_from_stat_rdev, &st);
        P(sd_device_new_from_stat_rdev(NULL, &st));
        P(sd_device_new_from_stat_rdev(NO, NULL));

        static const char *const syspaths[] = {
                "/sys/class/mem/null", "/sys/devices/virtual/mem/null", "/sys//devices/./virtual/mem/zero/", "/sys/devices/virtual/mem/null/power", "/sys",
                "/sys/", "/sys/devices", "/sys/bus/pci", "/sys/bus/usb/drivers/hub", "/sys/bus/usb/drivers", "/sys/module/kernel", "/sys/class/net/lo", "/sys/nonexistent",
                "/sysx", "/dev/null", "", "sys/class/mem/null", "/sys/class/mem/null/uevent", "/sys/class/mem/null/uevent/x", "/sys/fs/cgroup", "/sys/kernel",
                "/sys/class", "/sys/class/mem/\xff", "/proc/device-tree", "/sys/firmware/efi", "/sys/class/tty/tty1", "/sys/devices/virtual/tty/tty1/subsystem",
                "/sys/class/../class/mem/null", "/sys/bus/cpu/devices/cpu0", "/sys/class/bdi", "/sys/dev/char/1:3",
        };
        for (size_t i = 0; i < ELEMENTS(syspaths); i++) {
                printf("%s: ", syspaths[i]);
                NEW(sd_device_new_from_syspath, syspaths[i]);
                NEW(sd_device_new_from_path, syspaths[i]);
                NEW(sd_device_new_from_devname, syspaths[i]);
        }
        static const char *const devnames[] = {
                "/dev/null", "/dev/char/1:3", "/dev/block/1:3", "/dev/char/999:3", "/dev/char/x", "/dev/", "/dev", "/dev/nonexistent", "/dev/tty", "/dev/stdin", "/dev/shm",
                "/dev/../dev/zero", "/dev/char/1:3/", "/dev/\xff", "/dev/pts/0", "/dev/char/", "/dev/null/x", "null",
        };
        for (size_t i = 0; i < ELEMENTS(devnames); i++) {
                printf("%s: ", devnames[i]);
                NEW(sd_device_new_from_devname, devnames[i]);
                NEW(sd_device_new_from_path, devnames[i]);
        }
        static const char *const ids[] = {
                "c1:3", "b1:3", "c1:3x", "c", "b", "", "n1", "n0", "n-1", "n", "n999999", "nlo", "+mem:null", "+module:kernel", "+drivers:usb:hub", "+drivers:usb:drivers",
                "+drivers:usb:", "+drivers:hub", "+subsystem:pci", "+subsystem:mem", "+", "+:", "+mem", "+mem:", "+:null", "x1:3", "+usb:usb1", "c4:1", "+\xff:x", "+mem:../null", "+pci:pci",
                "c0:0", "c1:99999999999",
        };
        for (size_t i = 0; i < ELEMENTS(ids); i++) {
                printf("%s: ", ids[i]);
                NEW(sd_device_new_from_device_id, ids[i]);
        }
        static const char *const names[][2] = {
                { "mem", "null" }, { "subsystem", "pci" }, { "subsystem", "net" }, { "drivers", "usb:hub" }, { "drivers", "usb:drivers" }, { "drivers", "hub" }, { "drivers", "" },
                { "module", "kernel" }, { "", "" }, { "mem", "" }, { "..", "null" }, { "mem", ".." }, { "net", "lo" }, { "nonexistent", "null" }, { "\xff", "null" }, { "mem", "\xff" },
                { "gpio", "gpiochip0" }, { "cpu", "cpu0" }, { "efi", "efivars" }, { "usb", "usb1" }, { "drivers", "platform:" }, { "drivers", ":x" }, { "mem", "a/b" },
        };
        for (size_t i = 0; i < ELEMENTS(names); i++) {
                printf("%s, %s: ", names[i][0], names[i][1]);
                NEW(sd_device_new_from_subsystem_sysname, names[i][0], names[i][1]);
        }
        NEW(sd_device_new_from_devnum, 'c', makedev(1, 3));
        NEW(sd_device_new_from_devnum, 'b', makedev(1, 3));
        NEW(sd_device_new_from_devnum, 'c', makedev(0, 3));
        NEW(sd_device_new_from_devnum, 'x', makedev(1, 3));
        NEW(sd_device_new_from_devnum, 'c', makedev(511, 3));
        NEW(sd_device_new_from_ifname, "lo");
        NEW(sd_device_new_from_ifname, "1");
        NEW(sd_device_new_from_ifname, "");
        NEW(sd_device_new_from_ifname, "nonexistent");
        NEW(sd_device_new_from_ifname, "a/b");
        NEW(sd_device_new_from_ifname, "\xff");
        NEW(sd_device_new_from_ifname, "a name that is longer than one of an interface can be, and longer than an alternative one can be, "
                                       "which are 127 characters at the most, so it needs some more");
        NEW(sd_device_new_from_ifindex, 1);
        NEW(sd_device_new_from_ifindex, 0);
        NEW(sd_device_new_from_ifindex, -1);
        NEW(sd_device_new_from_ifindex, 999999);
}

static void null_arguments(void) {
        sd_device *d = NULL, *p;
        const char *s = NO;
        size_t n;
        P(sd_device_new_from_syspath(NULL, "/sys/class/mem/null"));
        P(sd_device_new_from_syspath(&d, NULL));
        P(sd_device_new_from_devnum(NULL, 'c', 1));
        P(sd_device_new_from_subsystem_sysname(NULL, "a", "b"));
        P(sd_device_new_from_subsystem_sysname(&d, NULL, "b"));
        P(sd_device_new_from_subsystem_sysname(&d, "a", NULL));
        P(sd_device_new_from_device_id(NULL, "c1:3"));
        P(sd_device_new_from_device_id(&d, NULL));
        P(sd_device_new_from_devname(NULL, "/dev/null"));
        P(sd_device_new_from_devname(&d, NULL));
        P(sd_device_new_from_path(NULL, "/dev/null"));
        P(sd_device_new_from_path(&d, NULL));
        P(sd_device_new_from_ifname(NULL, "lo"));
        P(sd_device_new_from_ifname(&d, NULL));
        P(sd_device_new_from_ifindex(NULL, 1));
        P(sd_device_new_child(&d, NULL, "x"));
        P(d);
        P(sd_device_ref(NULL));
        P(sd_device_unref(NULL));
        P(sd_device_get_parent(NULL, &p));
        P(sd_device_get_parent_with_subsystem_devtype(NULL, "a", NULL, &p));
        P(sd_device_get_syspath(NULL, &s)); P(sd_device_get_devpath(NULL, &s)); P(sd_device_get_sysname(NULL, &s)); P(sd_device_get_sysnum(NULL, &s));
        P(sd_device_get_subsystem(NULL, &s)); P(sd_device_get_driver_subsystem(NULL, &s)); P(sd_device_get_devtype(NULL, &s)); P(sd_device_get_driver(NULL, &s));
        P(sd_device_get_devname(NULL, &s)); P(sd_device_get_device_id(NULL, &s)); P(sd_device_get_devnum(NULL, NULL)); P(sd_device_get_ifindex(NULL, NULL));
        P(sd_device_get_action(NULL, NULL)); P(sd_device_get_seqnum(NULL, NULL)); P(sd_device_get_diskseq(NULL, NULL)); P(sd_device_get_is_initialized(NULL));
        P(sd_device_get_usec_initialized(NULL, NULL)); P(sd_device_get_usec_since_initialized(NULL, NULL)); P(sd_device_get_trigger_uuid(NULL, NULL));
        P(sd_device_get_tag_first(NULL)); P(sd_device_get_tag_next(NULL)); P(sd_device_get_current_tag_first(NULL)); P(sd_device_get_current_tag_next(NULL));
        P(sd_device_get_devlink_first(NULL)); P(sd_device_get_devlink_next(NULL)); P(sd_device_get_property_first(NULL, &s)); P(sd_device_get_property_next(NULL, &s));
        P(sd_device_get_sysattr_first(NULL)); P(sd_device_get_sysattr_next(NULL)); P(sd_device_has_tag(NULL, "x")); P(sd_device_has_current_tag(NULL, "x"));
        P(sd_device_get_property_value(NULL, "x", &s)); P(sd_device_get_sysattr_value(NULL, "x", &s)); P(sd_device_get_sysattr_value_with_size(NULL, "x", &s, &n));
        P(sd_device_set_sysattr_value(NULL, "x", "y")); P(sd_device_set_sysattr_valuef(NULL, "x", "%s", "y")); P(sd_device_trigger(NULL, SD_DEVICE_CHANGE));
        P(sd_device_trigger_with_uuid(NULL, SD_DEVICE_CHANGE, NULL)); P(sd_device_open(NULL, 0));
        P(s == NO);

        if (sd_device_new_from_syspath(&d, "/sys/class/net/lo") < 0)
                return;
        /* Before the first element there is no next one. */
        P(sd_device_get_tag_next(d)); P(sd_device_get_current_tag_next(d)); P(sd_device_get_devlink_next(d)); P(sd_device_get_property_next(d, &s)); P(sd_device_get_sysattr_next(d));
        P(sd_device_get_child_next(d, &s));
        P(sd_device_get_syspath(d, NULL)); P(sd_device_get_devpath(d, NULL)); P(sd_device_get_sysname(d, NULL)); P(sd_device_get_sysnum(d, NULL)); P(sd_device_get_subsystem(d, NULL));
        P(sd_device_get_driver_subsystem(d, NULL)); P(sd_device_get_devtype(d, NULL)); P(sd_device_get_driver(d, NULL)); P(sd_device_get_devname(d, NULL));
        P(sd_device_get_device_id(d, NULL)); P(sd_device_get_devnum(d, NULL)); P(sd_device_get_ifindex(d, NULL)); P(sd_device_get_parent(d, NULL));
        P(sd_device_get_parent_with_subsystem_devtype(d, NULL, NULL, &p)); P(sd_device_get_parent_with_subsystem_devtype(d, "x", NULL, NULL));
        P(sd_device_has_tag(d, NULL)); P(sd_device_has_current_tag(d, NULL)); P(sd_device_get_property_value(d, NULL, &s)); P(sd_device_get_property_value(d, "IFINDEX", NULL));
        P(sd_device_get_sysattr_value(d, NULL, &s)); P(sd_device_get_sysattr_value(d, "ifindex", NULL)); P(sd_device_get_sysattr_value_with_size(d, "ifindex", NULL, &n)); P(n);
        P(sd_device_get_sysattr_value_with_size(d, "ifindex", &s, NULL)); puts(s);
        P(sd_device_new_child(NULL, d, "x")); P(sd_device_new_child(&p, d, NULL)); P(sd_device_new_child(&p, d, "nonexistent")); P(sd_device_new_child(&p, d, "../x"));
        P(sd_device_new_child(&p, d, "")); P(sd_device_new_child(&p, d, "/x"));
        P(sd_device_set_sysattr_value(d, NULL, "x")); P(sd_device_set_sysattr_valuef(d, NULL, "x"));
        P(sd_device_trigger(d, _SD_DEVICE_ACTION_INVALID)); P(sd_device_trigger(d, _SD_DEVICE_ACTION_MAX)); P(sd_device_trigger_with_uuid(d, 1LL << 32, NULL));
        P(sd_device_get_property_first(d, NULL) != NULL); P(sd_device_get_property_next(d, NULL) != NULL);
        P(sd_device_get_child_first(d, NULL) != NULL);

        /* Forgets what it knows of an attribute, and writes nothing. */
        P(sd_device_get_sysattr_value(d, "mtu", &s)); puts(s);
        P(sd_device_set_sysattr_value(d, "mtu", NULL)); P(sd_device_set_sysattr_valuef(d, "mtu", NULL)); P(sd_device_set_sysattr_value(d, "nonexistent", NULL));
        P(sd_device_set_sysattr_value(d, "../../../../../etc/passwd", NULL));
        P(sd_device_get_sysattr_value(d, "mtu", &s)); puts(s);
        /* These do not exist, or cannot be written by anybody. */
        P(sd_device_set_sysattr_value(d, "nonexistent", "x")); P(sd_device_set_sysattr_value(d, "", "x"));
        P(sd_device_unref(d));
}

/* Of the device files that everybody may open and that do nothing on that. */
static void opens(void) {
        static const char *const paths[] = { "/sys/class/mem/null", "/sys/class/mem/zero", "/sys/class/net/lo", "/sys/class/mem/mem", "/sys/bus/usb/drivers/hub" };
        static const int flags[] = { O_RDONLY, O_RDWR | O_CLOEXEC, O_PATH, O_PATH | O_NOFOLLOW, O_NOFOLLOW, O_WRONLY | O_NONBLOCK, O_RDONLY | O_DIRECTORY, O_PATH | O_CLOEXEC | O_DIRECTORY };
        for (size_t i = 0; i < ELEMENTS(paths); i++) {
                sd_device *d = NULL;
                if (sd_device_new_from_syspath(&d, paths[i]) < 0)
                        continue;
                for (size_t j = 0; j < ELEMENTS(flags); j++) {
                        int fd = sd_device_open(d, flags[j]);
                        struct stat st = {};
                        if (fd >= 0)
                                fstat(fd, &st);
                        printf("open(%s, %x) = %d %llu fl %x fd %x\n", paths[i], flags[j], fd < 0 ? fd : 0, (unsigned long long) st.st_rdev, fd < 0 ? 0 : fcntl(fd, F_GETFL),
                               fd < 0 ? 0 : fcntl(fd, F_GETFD));
                        if (fd >= 0)
                                close(fd);
                }
                sd_device_unref(d);
        }
}

static size_t list(sd_device_enumerator *e, int subsystems, int details) {
        size_t n = 0;
        const char *s;
        for (sd_device *d = subsystems ? sd_device_enumerator_get_subsystem_first(e) : sd_device_enumerator_get_device_first(e); d;
             d = subsystems ? sd_device_enumerator_get_subsystem_next(e) : sd_device_enumerator_get_device_next(e)) {
                sd_device_get_syspath(d, &s);
                printf("%4zu %s\n", n++, s);
                if (details)
                        show(d, 0);
        }
        /* Neither goes on, nor starts again. */
        P(subsystems ? sd_device_enumerator_get_subsystem_next(e) : sd_device_enumerator_get_device_next(e));
        P(subsystems ? sd_device_enumerator_get_device_next(e) : sd_device_enumerator_get_subsystem_next(e));
        return n;
}

/* Reading an attribute can wake a device, and some drivers do not take that well, so this is for a virtual machine only. */
static int all_devices(void) {
        return getenv("ALL_DEVICES") != NULL;
}

static void enumerate(void) {
        sd_device_enumerator *e = NULL;
        sd_device *d, *first, *parent = NULL;
        const char *s;

        P(sd_device_enumerator_ref(NULL)); P(sd_device_enumerator_unref(NULL)); P(sd_device_enumerator_get_device_first(NULL)); P(sd_device_enumerator_get_device_next(NULL));
        P(sd_device_enumerator_get_subsystem_first(NULL)); P(sd_device_enumerator_get_subsystem_next(NULL)); P(sd_device_enumerator_add_match_subsystem(NULL, "x", 1));
        P(sd_device_enumerator_add_match_sysattr(NULL, "x", NULL, 1)); P(sd_device_enumerator_add_match_property(NULL, "x", NULL));
        P(sd_device_enumerator_add_match_property_required(NULL, "x", NULL)); P(sd_device_enumerator_add_match_sysname(NULL, "x")); P(sd_device_enumerator_add_nomatch_sysname(NULL, "x"));
        P(sd_device_enumerator_add_match_tag(NULL, "x")); P(sd_device_enumerator_add_match_parent(NULL, NULL)); P(sd_device_enumerator_allow_uninitialized(NULL));
        P(sd_device_enumerator_add_all_parents(NULL));

        P(sd_device_enumerator_new(&e));
        P(sd_device_enumerator_add_match_subsystem(e, NULL, 1)); P(sd_device_enumerator_add_match_sysattr(e, NULL, NULL, 1)); P(sd_device_enumerator_add_match_property(e, NULL, NULL));
        P(sd_device_enumerator_add_match_property_required(e, NULL, NULL)); P(sd_device_enumerator_add_match_sysname(e, NULL)); P(sd_device_enumerator_add_nomatch_sysname(e, NULL));
        P(sd_device_enumerator_add_match_tag(e, NULL)); P(sd_device_enumerator_add_match_parent(e, NULL));
        /* Nothing was looked for yet. */
        P(sd_device_enumerator_get_device_next(e)); P(sd_device_enumerator_get_subsystem_next(e));
        if (!all_devices()) {
                P(sd_device_new_from_syspath(&parent, "/sys/devices/virtual/mem/null")); P(sd_device_enumerator_add_match_parent(e, parent)); P(sd_device_unref(parent));
                list(e, 0, 1);
                P(sd_device_enumerator_allow_uninitialized(e)); P(sd_device_enumerator_add_match_sysname(e, "x")); P(sd_device_enumerator_add_match_sysname(e, "null"));
                list(e, 0, 1);
                P(sd_device_enumerator_unref(e));
                return;
        }
        puts("everything that is initialized");
        list(e, 0, 1);
        puts("subsystems");
        list(e, 1, 1);
        puts("really everything");
        P(sd_device_enumerator_allow_uninitialized(e)); P(sd_device_enumerator_allow_uninitialized(e));
        list(e, 0, 0);
        P(sd_device_enumerator_add_all_parents(e));
        list(e, 0, 1);
        P(sd_device_enumerator_unref(e));

        puts("some subsystems");
        P(sd_device_enumerator_new(&e)); P(sd_device_enumerator_allow_uninitialized(e));
        P(sd_device_enumerator_add_match_subsystem(e, "mem", 1)); P(sd_device_enumerator_add_match_subsystem(e, "mem", 1)); P(sd_device_enumerator_add_match_subsystem(e, "n[ef]t", 7));
        P(sd_device_enumerator_add_match_subsystem(e, "\xff*", 1));
        list(e, 0, 0);
        /* What was found stays, although there is a new condition, but there is no next one. */
        first = sd_device_enumerator_get_device_first(e); d = sd_device_enumerator_get_device_next(e);
        P(sd_device_enumerator_get_device_first(e) == first); P(sd_device_enumerator_get_device_next(e) == d);
        P(sd_device_enumerator_add_match_sysname(e, "[nlz]*")); P(sd_device_enumerator_add_match_sysname(e, "[nlz]*"));
        P(sd_device_get_syspath(first, &s)); puts(s); P(sd_device_get_syspath(d, &s)); puts(s);
        P(sd_device_enumerator_get_device_next(e));
        list(e, 0, 0);
        P(sd_device_enumerator_add_nomatch_sysname(e, "zero")); P(sd_device_enumerator_add_nomatch_sysname(e, "zero"));
        list(e, 0, 0);
        P(sd_device_enumerator_add_match_subsystem(e, "net", 0)); P(sd_device_enumerator_add_match_subsystem(e, "net", 0));
        list(e, 0, 0);
        /* A device outlives the enumerator that found it. */
        d = sd_device_ref(sd_device_enumerator_get_device_first(e));
        P(sd_device_enumerator_ref(e) == e); P(sd_device_enumerator_unref(e)); P(sd_device_enumerator_unref(e));
        if (d)
                show(d, 1);
        P(sd_device_unref(d));

        static const struct { const char *sysattr, *value; int match; } sysattrs[] = {
                { "ro", "0", 1 }, { "ro", "0", 1 }, { "ro", "1", 1 }, { "ro", NULL, 1 }, { "ro", NULL, 1 }, { "size", "0", 0 }, { "size", "", 0 }, { "size", "\xff", 0 }, { "removable", "[01]", 1 },
                { "nonexistent", NULL, 0 }, { "loop/backing_file", NULL, 0 }, { "device/type", "0", 1 }, { "nonexistent", "", 1 },
        };
        P(sd_device_enumerator_new(&e)); P(sd_device_enumerator_add_match_subsystem(e, "block", 1));
        for (size_t i = 0; i < ELEMENTS(sysattrs); i++) {
                printf("%s=%s, %d: %d\n", sysattrs[i].sysattr, or_null(sysattrs[i].value), sysattrs[i].match,
                       sd_device_enumerator_add_match_sysattr(e, sysattrs[i].sysattr, sysattrs[i].value, sysattrs[i].match));
                list(e, 0, 0);
        }
        P(sd_device_enumerator_unref(e));

        static const char *const properties[][2] = {
                { "ID_BUS", "usb" }, { "ID_BUS", "usb" }, { "ID_BUS", "pci" }, { "ID_INPUT*", "1" }, { "MAJOR", NULL }, { "MAJOR", NULL }, { "MAJOR", "1" }, { "NONEXISTENT", NULL }, { "\xff", "\xff" },
        };
        for (int required = 0; required < 2; required++) {
                P(sd_device_enumerator_new(&e));
                for (size_t i = 0; i < ELEMENTS(properties); i++) {
                        const char *p = properties[i][0], *v = properties[i][1];
                        printf("%s=%s: %d\n", p, or_null(v), required ? sd_device_enumerator_add_match_property_required(e, p, v) : sd_device_enumerator_add_match_property(e, p, v));
                        list(e, 0, 0);
                }
                P(sd_device_enumerator_unref(e));
        }

        P(sd_device_enumerator_new(&e)); P(sd_device_enumerator_add_match_tag(e, "seat")); P(sd_device_enumerator_add_match_tag(e, "seat"));
        list(e, 0, 0);
        P(sd_device_enumerator_add_match_tag(e, "uaccess")); P(sd_device_enumerator_add_match_tag(e, "nonexistent"));
        list(e, 0, 0);
        P(sd_device_enumerator_add_match_subsystem(e, "input", 1));
        list(e, 0, 0);
        list(e, 1, 0);
        P(sd_device_enumerator_unref(e));

        static const char *const parents[] = { "/sys/bus/usb/devices/usb1", "/sys/devices/virtual/mem", "/sys/class/mem/null", "/sys/bus/usb" };
        P(sd_device_enumerator_new(&e)); P(sd_device_enumerator_allow_uninitialized(e));
        for (size_t i = 0; i < ELEMENTS(parents); i++) {
                int r = sd_device_new_from_syspath(&parent, parents[i]);
                printf("parent %s: %d\n", parents[i], r);
                if (r < 0)
                        continue;
                P(sd_device_enumerator_add_match_parent(e, parent)); P(sd_device_enumerator_add_match_parent(e, parent));
                P(sd_device_unref(parent));
                list(e, 0, 0);
                list(e, 1, 0);
        }
        P(sd_device_enumerator_unref(e));
}

int main(void) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        null_arguments();
        constructors();
        opens();
        enumerate();
        return 0;
}
