/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Takes the place of a kernel in ./compare.nu: says what it is given by the boot loader and the stub, and what the firmware has for it, on a
 * port of QEMU (isa-debugcon). Each line is `@KEY VALUE`, and a number or bytes are hexadecimal, with {N} for N zeros.
 *
 * Words on the command line: test.return=STATUS returns to the caller, test.hang never ends, test.quiet leaves out all but the command line.
 *
 * systemd-stub refuses kernels that have to be relocated, so there must be no pointers in data here. That is why this is no Rust. */

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

typedef struct {
        u32 a;
        u16 b, c;
        u8 d[8];
} Guid;

typedef struct {
        u64 signature;
        u32 revision, size, crc32, reserved;
} TableHeader;

typedef struct {
        TableHeader header;
        void *raise_tpl, *restore_tpl, *allocate_pages, *free_pages;
        u64 (*get_memory_map)(u64 *size, u8 *map, u64 *key, u64 *entry_size, u32 *version);
        u64 (*allocate_pool)(u32 type, u64 size, void **ret);
        void *free_pool, *events[6], *install_protocol, *reinstall_protocol, *uninstall_protocol;
        u64 (*handle_protocol)(void *handle, const Guid *protocol, void **ret);
        void *reserved, *register_protocol_notify, *locate_handle;
        u64 (*locate_device_path)(const Guid *protocol, void **path, void **ret);
        void *install_configuration_table, *images[5], *get_next_monotonic_count, *stall, *set_watchdog_timer;
        void *connect_controller, *disconnect_controller, *open_protocol, *close_protocol, *open_protocol_information;
        void *protocols_per_handle, *locate_handle_buffer;
        u64 (*locate_protocol)(const Guid *protocol, void *registration, void **ret);
} BootServices;

typedef struct {
        TableHeader header;
        void *time[4], *virtual_memory[2];
        u64 (*get_variable)(u16 *name, const Guid *vendor, u32 *attributes, u64 *size, void *data);
        u64 (*get_next_variable_name)(u64 *size, u16 *name, Guid *vendor);
        void *set_variable, *get_next_high_monotonic_count;
        void (*reset_system)(u32 type, u64 status, u64 size, void *data);
} RuntimeServices;

typedef struct {
        TableHeader header;
        u16 *vendor;
        u32 vendor_revision;
        void *consoles[6];
        RuntimeServices *runtime;
        BootServices *boot;
        u64 n_tables;
        struct {
                Guid guid;
                void *table;
        } *tables;
} SystemTable;

typedef struct {
        u32 revision;
        void *parent;
        SystemTable *system_table;
        void *device;
        u8 *file_path;
        void *reserved;
        u32 options_size;
        u16 *options;
        u8 *base;
        u64 size;
        u32 code_type, data_type;
        void *unload;
} LoadedImage;

typedef struct LoadFile2 {
        u64 (*load_file)(struct LoadFile2 *this, void *path, u8 boot_policy, u64 *size, void *buffer);
} LoadFile2;

typedef struct Tcg2 {
        void *get_capability;
        u64 (*get_event_log)(struct Tcg2 *this, u32 format, u64 *first, u64 *last, u8 *truncated);
} Tcg2;

typedef struct MemoryAttribute {
        u64 (*get)(struct MemoryAttribute *this, u64 base, u64 size, u64 *attributes);
} MemoryAttribute;

static const Guid LOADED_IMAGE = { 0x5b1b31a1, 0x9562, 0x11d2, { 0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b } };
static const Guid DEVICE_PATH = { 0x09576e91, 0x6d3f, 0x11d2, { 0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b } };
static const Guid LOAD_FILE2 = { 0x4006c0c1, 0xfcb3, 0x403e, { 0x99, 0x6d, 0x4a, 0x6c, 0x87, 0x24, 0xe0, 0x6d } };
static const Guid TCG2 = { 0x607f766c, 0x7455, 0x42be, { 0x93, 0x0b, 0xe4, 0xd7, 0x6d, 0xb2, 0x72, 0x0f } };
static const Guid MEMORY_ATTRIBUTE = { 0xf4560cf6, 0x40ec, 0x4b4a, { 0xa1, 0x92, 0xbf, 0x1d, 0x57, 0xd0, 0xb1, 0x89 } };
static const Guid LOADER = { 0x4a67b082, 0x0a4c, 0x41cf, { 0xb6, 0xc7, 0x44, 0x0b, 0x29, 0xbb, 0x8c, 0x4f } };
static const Guid SHIM_LOCK = { 0x605dab50, 0xe046, 0x4300, { 0xab, 0xb6, 0x3d, 0xd8, 0x10, 0xdd, 0x8b, 0x23 } };
static const Guid DTB_TABLE = { 0xb1b621d5, 0xf19c, 0x41a5, { 0x83, 0x0b, 0xd9, 0x15, 0x2c, 0x69, 0xaa, 0xe0 } };
static const Guid SEED_TABLE = { 0x1ce1e5bc, 0x7ceb, 0x42f2, { 0x81, 0xe5, 0x8a, 0xad, 0xf1, 0x80, 0xf5, 0x7b } };
/* LINUX_INITRD_MEDIA_GUID and the end of the path */
static const u8 INITRD_PATH[24] = { 4, 3, 20, 0, 0x27, 0xe4, 0x68, 0x55, 0xfc, 0x68, 0x3d, 0x4f, 0xac, 0x74, 0xca, 0x55, 0x52, 0x31, 0xcc, 0x68, 0x7f, 0xff, 4, 0 };

/* Is the image loaded with all that it has? */
static volatile u32 initialized = 0x12345678;
static u8 zeros[64 * 1024];

static u8 out[4096];
static u64 filled;

static void flush(void) {
        const u8 *p = out;
        u64 n = filled;
        /* In one piece: each access to a port costs an exit to the host. */
        __asm__ volatile("rep outsb" : "+S"(p), "+c"(n) : "d"((u16) 0x502) : "memory");
        filled = 0;
}

static void put(char c) {
        out[filled++] = c;
        if (filled == sizeof(out))
                flush();
}

static void put_text(const char *s) {
        while (*s)
                put(*s++);
}

static void put_number(u64 n) {
        int shift = 60;
        while (shift > 0 && !(n >> shift))
                shift -= 4;
        for (; shift >= 0; shift -= 4)
                put("0123456789abcdef"[(n >> shift) & 15]);
}

static void put_bytes(const u8 *p, u64 n) {
        for (u64 i = 0; i < n; i++) {
                u64 run = 0;
                while (i + run < n && !p[i + run])
                        run++;
                if (run > 64) {
                        put('{');
                        put_number(run);
                        put('}');
                        i += run - 1;
                } else {
                        put("0123456789abcdef"[p[i] >> 4]);
                        put("0123456789abcdef"[p[i] & 15]);
                }
        }
}

static void put_key(const char *key) {
        put('@');
        put_text(key);
        put(' ');
}

static void say(const char *key, u64 n) {
        put_key(key);
        put_number(n);
        put('\n');
}

static void say_bytes(const char *key, const void *p, u64 n) {
        put_key(key);
        put_bytes(p, n);
        put('\n');
}

static int equal(const Guid *a, const Guid *b) {
        for (int i = 0; i < 16; i++)
                if (((const u8 *) a)[i] != ((const u8 *) b)[i])
                        return 0;
        return 1;
}

/* Where a word ends in a string of `n` characters, or 0. */
static u64 find(const u16 *s, u64 n, const char *word) {
        for (u64 i = 0; s && i < n; i++) {
                u64 k = 0;
                while (word[k] && i + k < n && s[i + k] == (u16) word[k])
                        k++;
                if (!word[k])
                        return i + k;
        }
        return 0;
}

static int is(const u16 *s, const char *word) {
        while (*word && *s == (u16) *word)
                s++, word++;
        return !*word && !*s;
}

static u64 path_size(const u8 *path) {
        u64 at = 0;
        while (path[at] != 0x7f)
                at += path[at + 2] | path[at + 3] << 8;
        return at + 4;
}

/* The type of the memory that `p` is in */
static u64 type_of(BootServices *bs, const void *p) {
        static u8 map[32768];
        u64 size = sizeof(map), key, entry_size;
        u32 version;
        if (bs->get_memory_map(&size, map, &key, &entry_size, &version))
                return 0xff;
        for (u64 at = 0; at < size; at += entry_size) {
                u64 start = *(u64 *) (map + at + 8), pages = *(u64 *) (map + at + 24);
                if ((u64) p >= start && (u64) p < start + pages * 4096)
                        return *(u32 *) (map + at);
        }
        return 0xfe;
}

static void say_image(BootServices *bs, LoadedImage *image) {
        if (image->options)
                say_bytes("options", image->options, image->options_size);
        else
                say("options-null", image->options_size);

        void *device_path = 0;
        if (image->device && !bs->handle_protocol(image->device, &DEVICE_PATH, &device_path) && device_path)
                say_bytes("device", device_path, path_size(device_path));
        else
                say("device-null", 0);
        /* Hardware, in memory: where that is is nobody's business, but how much. */
        const u8 *path = image->file_path;
        if (!path)
                say("file-null", 0);
        else if (path[0] == 1 && path[1] == 3) {
                say("file-memory-type", type_of(bs, path));
                say("file-memory-size", *(u64 *) (path + 16) - *(u64 *) (path + 8) + 1);
                say_bytes("file-memory", path, 8);
        } else
                say_bytes("file", path, path_size(path));

        say("image-size", image->size);
        say("image-type", type_of(bs, image->base));
        say("image-alignment", (u64) image->base & 4095);
        u64 not_zero = 0;
        for (u64 i = 0; i < sizeof(zeros); i++)
                not_zero += zeros[i] != 0;
        say("image-data", initialized);
        say("image-not-zero", not_zero);
        if (image->options)
                say("options-type", type_of(bs, image->options));
}

static void say_attributes(BootServices *bs, void *code) {
        void *attribute = 0;
        u64 attributes = 0;
        if (bs->locate_protocol(&MEMORY_ATTRIBUTE, 0, &attribute))
                return;
        say("text-status", ((MemoryAttribute *) attribute)->get(attribute, (u64) code & ~4095ULL, 4096, &attributes));
        say("text-attributes", attributes);
}

static void say_initrd(BootServices *bs) {
        void *path = (void *) INITRD_PATH, *handle = 0, *interface = 0;
        u64 status = bs->locate_device_path(&LOAD_FILE2, &path, &handle);
        if (status || bs->handle_protocol(handle, &LOAD_FILE2, &interface)) {
                say("initrd-none", status);
                return;
        }
        LoadFile2 *file = interface;
        u64 size = 0;
        say("initrd-without-buffer", file->load_file(file, path, 0, &size, 0));
        say("initrd-boot-policy", file->load_file(file, path, 1, &size, 0));
        void *buffer = 0;
        if (!size || bs->allocate_pool(2, size, &buffer))
                return;
        u64 n = size - 1;
        say("initrd-too-small", file->load_file(file, path, 0, &n, buffer));
        n = size;
        say("initrd-status", file->load_file(file, path, 0, &n, buffer));
        say_bytes("initrd", buffer, n);
}

static void say_tables(BootServices *bs, SystemTable *st) {
        for (u64 i = 0; i < st->n_tables; i++) {
                const u8 *p = st->tables[i].table;
                if (equal(&st->tables[i].guid, &DTB_TABLE) && p) {
                        u64 size = p[4] << 24 | p[5] << 16 | p[6] << 8 | p[7];
                        say("dtb-type", type_of(bs, p));
                        say_bytes("dtb", p, size > 65536 ? 64 : size);
                }
                if (equal(&st->tables[i].guid, &SEED_TABLE)) {
                        say("seed-type", type_of(bs, p));
                        say_bytes("seed", p + 4, *(u32 *) p);
                }
        }
}

static void say_variables(RuntimeServices *rt) {
        static u16 name[512];
        static u8 data[16384];
        Guid vendor = LOADER;
        for (;;) {
                u64 size = sizeof(name);
                if (rt->get_next_variable_name(&size, name, &vendor))
                        return;
                int firmware = is(name, "BootNext") || is(name, "OsIndications") || is(name, "SetupMode") || is(name, "SecureBoot") || is(name, "CustomMode");
                if (!firmware && !equal(&vendor, &LOADER) && !equal(&vendor, &SHIM_LOCK))
                        continue;
                u32 attributes = 0;
                size = sizeof(data);
                u64 status = rt->get_variable(name, &vendor, &attributes, &size, data);
                put_key("var");
                for (u16 *c = name; *c; c++)
                        put((char) *c);
                put(' ');
                put_number(attributes);
                put(' ');
                if (status)
                        put_number(status);
                else
                        put_bytes(data, size);
                put('\n');
        }
}

static void say_event_log(BootServices *bs) {
        enum { TCG_2 = 2 };
        void *interface = 0;
        u64 first = 0, last = 0;
        u8 truncated = 0;
        if (bs->locate_protocol(&TCG2, 0, &interface))
                return;
        Tcg2 *tcg = interface;
        u64 status = tcg->get_event_log(tcg, TCG_2, &first, &last, &truncated);
        if (status || !first) {
                say("log-none", status);
                return;
        }
        /* The last event: PCR, type, number of digests, digests, size, event */
        const u8 *end = (const u8 *) last + 12;
        for (u32 i = 0; i < ((const u32 *) last)[2]; i++) {
                u16 algorithm = *(const u16 *) end;
                end += 2 + (algorithm == 0x4 ? 20 : algorithm == 0xc ? 48 : algorithm == 0xd ? 64 : 32);
        }
        end += 4 + *(const u32 *) end;
        say_bytes("log", (const void *) first, (u64) end - first);
}

u64 efi_main(void *handle, SystemTable *st) {
        BootServices *bs = st->boot;
        void *interface = 0;

        filled = 0;
        put_text("@@KERNEL\n");
        u64 status = bs->handle_protocol(handle, &LOADED_IMAGE, &interface);
        if (status) {
                say("no-loaded-image", status);
                flush();
                return status;
        }
        LoadedImage *image = interface;
        const u16 *options = image->options;
        u64 n = image->options_size / 2;

        say_image(bs, image);
        say_attributes(bs, (void *) efi_main);
        if (!find(options, n, "test.quiet")) {
                say_initrd(bs);
                say_tables(bs, st);
                say_variables(st->runtime);
                say_event_log(bs);
        }
        put_text("@@END\n");
        flush();

        while (find(options, n, "test.hang"))
                ;
        u64 at = find(options, n, "test.return=");
        if (!at) {
                st->runtime->reset_system(2, 0, 0, 0);
                for (;;)
                        ;
        }
        for (status = 0; at < n; at++) {
                u16 c = options[at];
                if (c >= '0' && c <= '9')
                        status = status << 4 | (c - '0');
                else if (c >= 'a' && c <= 'f')
                        status = status << 4 | (c - 'a' + 10);
                else
                        break;
        }
        return status;
}
