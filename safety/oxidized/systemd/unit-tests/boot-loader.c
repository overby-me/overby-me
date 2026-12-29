/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* Upstream's boot loader as a library for Linux: its functions for strings, files and tables, without a firmware. crates/boot compares
 * itself with them for random input. ./default.nix compiles this, see ../docs/TESTING.md.
 *
 * Every function returns text or a number, so that there are no structures to agree on. */

/* What is static in these is needed below. */
#include "boot.c"
#include "smbios.c"
#include "util.c"

#include "chid.h"
#include "efi-firmware.h"

#define _public_ __attribute__((visibility("default")))

typedef void *jmp[5];
static jmp asserted;

/* From libc, whose headers do not go together with those for UEFI. */
extern void *calloc(size_t, size_t);

static EFIAPI EFI_STATUS allocate_pool(EFI_MEMORY_TYPE type, size_t size, void **ret) {
        *ret = calloc(1, size + 16);
        return EFI_SUCCESS;
}

static EFIAPI EFI_STATUS free_pool(void *p) {
        return EFI_SUCCESS; /* Whoever calls this is short-lived. */
}

static EFIAPI void copy_mem(void *to, void *from, size_t n) {
        __builtin_memmove(to, from, 0);
        for (size_t i = 0; i < n; i++)
                ((uint8_t*) to)[i] = ((uint8_t*) from)[i];
}

static EFIAPI void set_mem(void *p, size_t n, uint8_t value) {
        for (size_t i = 0; i < n; i++)
                ((volatile uint8_t*) p)[i] = value;
}

/* A failed assertion ends in freeze(), which waits a minute again and again. */
static EFIAPI EFI_STATUS stall(size_t usec) {
        if (usec == 60 * 1000 * 1000)
                __builtin_longjmp(asserted, 1);
        return EFI_SUCCESS;
}

static EFIAPI EFI_STATUS not_found(void) {
        return EFI_NOT_FOUND;
}

static EFIAPI EFI_STATUS nothing(void) {
        return EFI_SUCCESS;
}

static __typeof__(*((EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL*) 0)->Mode) console_mode;
static EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL console;
static EFI_BOOT_SERVICES boot_services;
static EFI_RUNTIME_SERVICES runtime_services;
static __typeof__(*((EFI_SYSTEM_TABLE*) 0)->ConfigurationTable) tables[1];
static EFI_SYSTEM_TABLE system_table;
static Smbios3EntryPoint entry_point = { .anchor_string = "_SM3_", .entry_point_length = sizeof(entry_point) };

static void init(void) {
        console.Mode = &console_mode;
        console.OutputString = (void*) nothing;
        console.SetAttribute = (void*) nothing;
        boot_services.AllocatePool = allocate_pool;
        boot_services.FreePool = free_pool;
        boot_services.CopyMem = copy_mem;
        boot_services.SetMem = set_mem;
        boot_services.Stall = stall;
        boot_services.LocateProtocol = (void*) not_found;
        boot_services.HandleProtocol = (void*) not_found;
        runtime_services.GetVariable = (void*) not_found;
        runtime_services.SetVariable = (void*) nothing;
        tables[0].VendorGuid = *MAKE_GUID_PTR(SMBIOS3_TABLE);
        tables[0].VendorTable = &entry_point;
        system_table.ConOut = &console;
        system_table.BootServices = BS = &boot_services;
        system_table.RuntimeServices = RT = &runtime_services;
        system_table.ConfigurationTable = tables;
        system_table.NumberOfTableEntries = 1;
        ST = &system_table;
}

/* What a function returns whose C counterpart fails an assertion. */
#define ENTER(on_assert)                        \
        init();                                 \
        if (__builtin_setjmp(asserted))         \
                return on_assert;

#define ASSERTED u"ASSERTED"

_public_ int o_fnmatch(const char16_t *pattern, const char16_t *haystack) {
        ENTER(-1);
        return efi_fnmatch(pattern, haystack);
}

_public_ int o_strverscmp(const char16_t *a, const char16_t *b) {
        ENTER(-2);
        int r = strverscmp_improved(a, b);
        return CMP(r, 0);
}

/* Changes the string, too. */
_public_ const char16_t *o_text(int op, char *s) {
        ENTER(ASSERTED);
        char16_t *t = xstr8_to_16(s);
        switch (op) {
        case 0:
                return t;
        case 1:
                return xstr8_to_path(s);
        case 2:
                return mangle_stub_cmdline(t);
        case 3:
                return url_replace_last_component(t, u"new") ?: u"(null)";
        case 4:
                remove_boot_count(t);
                return t;
        case 7: {
                uint64_t n = 0, m = 0;
                const char16_t *tail = u"none";
                bool with_tail = parse_number16(t, &n, &tail), alone = parse_number8(s, &m, NULL), b = false;
                int boolean = parse_boolean(s, &b) ? b : -1;
                return xasprintf("%lu %ls %lu %i", with_tail ? n : 0, tail, alone ? m : 0, boolean);
        }
        default: {
                const char *sep = op == 5 ? "=" : " \t";
                char16_t *r = xstrdup16(u"");
                char *key, *value;
                size_t pos = 0;
                while (line_get_key_value(s, sep, &pos, &key, &value))
                        r = xasprintf("%ls<%ls|%ls>", r, xstr8_to_16(key), xstr8_to_16(value));
                return r;
        }
        }
}

_public_ const char16_t *o_tries(const char16_t *file) {
        ENTER(ASSERTED);
        BootEntry e = { .tries_left = -1, .tries_done = -1 };
        boot_entry_parse_tries(&e, u"dir", file, u".conf");
        if (e.tries_left < 0)
                return u"none";
        return xasprintf("%ls %i %i %ls", e.id, e.tries_left, e.tries_done, e.next_name);
}

_public_ const char16_t *o_config(char *content) {
        ENTER(ASSERTED);
        Config c = {
                .editor = true, .auto_entries = true, .auto_firmware = true, .reboot_on_error = REBOOT_AUTO,
                .secure_boot_enroll = ENROLL_IF_SAFE, .secure_boot_enroll_action = ENROLL_ACTION_REBOOT,
                .secure_boot_enroll_timeout_sec = ENROLL_TIMEOUT_DEFAULT, .console_mode = CONSOLE_MODE_KEEP,
                .timeout_sec_config = TIMEOUT_UNSET,
        };
        log_set_max_level(LOG_INFO);
        config_defaults_load_from_file(&c, content);
        return xasprintf(
                        "%lu %lu %ls %ls %u%u%u%u%u%u%u %s %s %s %lu %li %s",
                        c.timeout_sec, c.timeout_sec_config,
                        c.entry_default_config ?: u"-", c.entry_preferred_config ?: u"-",
                        c.editor, c.auto_entries, c.auto_firmware, c.auto_poweroff, c.auto_reboot, c.beep, c.reboot_for_bitlocker,
                        reboot_on_error_to_string(c.reboot_on_error),
                        secure_boot_enroll_to_string(c.secure_boot_enroll),
                        secure_boot_enroll_action_to_string(c.secure_boot_enroll_action),
                        c.secure_boot_enroll_timeout_sec, c.console_mode, log_level_to_string(log_get_max_level()));
}

_public_ const char16_t *o_bcd(uint8_t *bcd, size_t len) {
        ENTER(ASSERTED);
        return get_bcd_title(bcd, len) ?: u"(null)";
}

_public_ const char16_t *o_pe(const uint8_t *image, size_t len, unsigned profile) {
        ENTER(ASSERTED);
        const PeSectionHeader *table;
        size_t n, size;
        EFI_STATUS err = pe_section_table_from_base(image, len, &table, &n, &size);
        char16_t *r;
        if (err != EFI_SUCCESS)
                r = xasprintf_status(err, "%m");
        else {
                static const char *const names[] = { ".osrel", ".cmdline", ".profile", ".linux", NULL };
                PeSectionVector v[4] = {};
                (void) pe_locate_profile_sections(table, n, names, UINT_MAX, (size_t) image, size, v);
                err = pe_locate_profile_sections(table, n, names, profile, (size_t) image, size, v);
                r = xasprintf_status(err, "%zu %m", size);
                FOREACH_ELEMENT(i, v)
                        r = xasprintf("%ls %zu+%zu %lu+%lu", r, i->memory_offset, i->memory_size, i->file_offset, i->file_size);
        }
        uint32_t entry = 0, compat = 0, alignment = 0;
        size = 0;
        err = pe_kernel_info(image, len, &entry, &compat, &size, &alignment);
        r = xasprintf_status(err, "%ls kernel %m", r);
        if (err == EFI_SUCCESS)
                r = xasprintf("%ls %u %u %zu %u", r, entry, compat, size, alignment);
        return r;
}

_public_ const char16_t *o_devicetree(const void *dtb, size_t len, const char *compat) {
        ENTER(ASSERTED);
        return xasprintf_status(devicetree_match_by_compatible(dtb, len, compat), "%m");
}

_public_ const char16_t *o_efifw(const void *blob, size_t len, const char *fwid) {
        ENTER(ASSERTED);
        return xasprintf_status(efi_firmware_match_by_fwid(blob, len, fwid), "%m");
}

static bool add_structure(const SmbiosHeader *header, size_t size, void *userdata) {
        char16_t **r = userdata;
        *r = xasprintf("%ls %u:%zu", *r, header->type, size);
        return true;
}

static const char *or_none(const char *s) {
        return s ?: "-";
}

_public_ const char16_t *o_smbios(const void *table, size_t len) {
        ENTER(ASSERTED);
        entry_point.table_maximum_size = len;
        entry_point.table_address = (uint64_t) table;
        RawSmbiosInfo i = {};
        smbios_raw_info_populate(&i);
        char16_t *r = xasprintf(
                        "%u|%s|%s|%s|%s|%s|%s|", smbios_in_hypervisor(), or_none(i.manufacturer), or_none(i.product_name),
                        or_none(i.product_sku), or_none(i.family), or_none(i.baseboard_product), or_none(i.baseboard_manufacturer));
        for (const char *after = NULL; (after = smbios_find_oem_string("a=", after));)
                r = xasprintf("%ls<%s>", r, after);
        smbios_foreach(add_structure, &r);
        return r;
}

/* Which device it is, without a screen. */
_public_ const char16_t *o_chid(const void *hwids, size_t len, uint32_t type, const void *table, size_t table_len) {
        ENTER(ASSERTED);
        /* The strings are read once and kept, so one table has to do for all calls. */
        entry_point.table_maximum_size = table_len;
        entry_point.table_address = (uint64_t) table;
        const Device *d = NULL;
        EFI_STATUS err = chid_match(hwids, len, type, &d);
        if (err != EFI_SUCCESS)
                return xasprintf_status(err, "%m");
        return xasprintf("%zu", ((const uint8_t*) d - (const uint8_t*) hwids) / sizeof(Device));
}

/* Each line of `entries`: the sort key, the version, the machine ID, the title, the tries that are left and done or -1, the profile, and the
 * ID, separated by a '|'. Empty is NULL. The result has the IDs in the order of the menu, the titles, and which one is the default. */
_public_ const char16_t *o_menu(char *entries, char *config_file, int sysfail) {
        ENTER(ASSERTED);
        Config c = { .idx_default_efivar = IDX_INVALID, .sysfail_occurred = sysfail };
        config_defaults_load_from_file(&c, config_file);
        strtolower16(c.entry_default_config);
        strtolower16(c.entry_preferred_config);
        for (char *line = entries; *line;) {
                char16_t *f[8] = {};
                for (size_t i = 0; i < 8; i++) {
                        char *e = line;
                        while (*e != '|' && *e != '\n')
                                e++;
                        *e = 0;
                        f[i] = *line ? xstr8_to_16(line) : NULL;
                        line = e + 1;
                }
                uint64_t left = 0, done = 0, profile = 0;
                (void) parse_number16(f[4], &left, NULL);
                (void) parse_number16(f[5], &done, NULL);
                (void) parse_number16(f[6], &profile, NULL);
                BootEntry *e = xnew(BootEntry, 1);
                *e = (BootEntry) {
                        .sort_key = f[0], .version = f[1], .machine_id = f[2], .title = f[3], .id = f[7], .type = LOADER_LINUX,
                        .tries_left = f[4] ? (int) left : -1, .tries_done = f[4] ? (int) done : -1, .profile = profile,
                };
                if (profile > 0) {
                        e->id_without_profile = e->id;
                        e->id = xasprintf("%ls@%u", e->id, e->profile);
                }
                config_add_entry(&c, e);
        }
        sort_pointer_array((void**) c.entries, c.n_entries, (compare_pointer_func_t) boot_entry_compare);
        generate_boot_entry_titles(&c);
        config_select_default_entry(&c);
        char16_t *r = xasprintf("%zu", c.idx_default);
        for (size_t i = 0; i < c.n_entries; i++)
                r = xasprintf("%ls\n%ls=%ls", r, c.entries[i]->id, c.entries[i]->title_show);
        return r;
}
