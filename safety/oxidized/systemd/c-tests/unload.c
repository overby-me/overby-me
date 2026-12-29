/* unload.c: loads libudev like a plugin, uses it in several threads, and closes it while one of them goes on. Whatever the library left
 * behind for the end of a thread or of the program would crash here. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <semaphore.h>
#include <stdio.h>
#include <string.h>
#include <libudev.h>

static void *library;
static int priority;
static sem_t used, closed;

#define F(name) __typeof__(name) *name##_ = (__typeof__(name) *) dlsym(library, #name)

static size_t use(int priority) {
        F(udev_new); F(udev_unref); F(udev_enumerate_new); F(udev_enumerate_scan_devices); F(udev_enumerate_get_list_entry); F(udev_enumerate_unref); F(udev_enumerate_add_match_subsystem);
        F(udev_list_entry_get_next); F(udev_list_entry_get_name); F(udev_device_new_from_syspath); F(udev_device_get_properties_list_entry); F(udev_device_unref);
        F(udev_device_get_sysattr_value); F(udev_device_get_parent); F(udev_monitor_new_from_netlink); F(udev_monitor_receive_device); F(udev_monitor_unref); F(udev_hwdb_new); F(udev_hwdb_unref);
        F(udev_device_new_from_device_id); F(udev_set_log_priority);
        size_t n = 0;
        udev_set_log_priority_(NULL, priority);
        struct udev *udev = udev_new_();
        struct udev_enumerate *e = udev_enumerate_new_(udev);
        udev_enumerate_add_match_subsystem_(e, "input");
        udev_enumerate_add_match_subsystem_(e, "mem");
        udev_enumerate_scan_devices_(e);
        for (struct udev_list_entry *i = udev_enumerate_get_list_entry_(e); i; i = udev_list_entry_get_next_(i)) {
                struct udev_device *d = udev_device_new_from_syspath_(udev, udev_list_entry_get_name_(i));
                if (!d)
                        continue;
                for (struct udev_list_entry *p = udev_device_get_properties_list_entry_(d); p; p = udev_list_entry_get_next_(p))
                        n++;
                udev_device_get_sysattr_value_(d, "uevent");
                udev_device_get_parent_(d);
                udev_device_unref_(d);
        }
        udev_enumerate_unref_(e);
        struct udev_monitor *m = udev_monitor_new_from_netlink_(udev, "udev");
        udev_device_unref_(udev_monitor_receive_device_(m));
        udev_monitor_unref_(m);
        udev_device_unref_(udev_device_new_from_device_id_(udev, "n1"));
        udev_device_unref_(udev_device_new_from_syspath_(udev, "/nonexistent"));
        udev_hwdb_unref_(udev_hwdb_new_(udev));
        udev_unref_(udev);
        return n;
}

static void *thread(void *stay) {
        size_t n = use(priority);
        sem_post(&used);
        if (stay)
                sem_wait(&closed);
        return (void *) n;
}

static int is_mapped(void) {
        char line[4096];
        int found = 0;
        FILE *f = fopen("/proc/self/maps", "re");
        while (f && fgets(line, sizeof(line), f))
                found |= strstr(line, "libudev") != NULL;
        fclose(f);
        return found;
}

int main(void) {
        setvbuf(stdout, NULL, _IOLBF, 0);
        sem_init(&used, 0, 0);
        sem_init(&closed, 0, 0);
        for (int round = 0; round < 3; round++) {
                pthread_t t[4];
                void *n[4];
                library = dlopen("libudev.so.1", RTLD_NOW);
                if (!library)
                        return puts(dlerror()), 1;
                /* In the last round it logs what it does. */
                priority = round == 2 ? 7 : 6;
                size_t mine = round == 1 ? 0 : use(priority);
                for (int i = 0; i < 4; i++) {
                        pthread_create(t + i, NULL, thread, i % 2 ? library : NULL);
                        sem_wait(&used);
                }
                pthread_join(t[0], n);
                printf("close: %d\n", dlclose(library));
                printf("found: %d\n", mine > 0 || round == 1);
                /* It may stay for a reason of the C library, but not be gone while somebody needs it. */
                fprintf(stderr, "round %d: still there: %d\n", round, is_mapped());
                sem_post(&closed);
                sem_post(&closed);
                for (int i = 1; i < 4; i++) {
                        pthread_join(t[i], n + i);
                        printf("the same in thread %d: %d\n", i, n[0] == n[i]);
                }
                fprintf(stderr, "round %d: in the end: %d\n", round, is_mapped());
        }
        return 0;
}
