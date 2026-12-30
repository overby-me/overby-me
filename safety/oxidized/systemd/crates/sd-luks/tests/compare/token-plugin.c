/* A token plugin for tests/compare.rs that does what the token says: "result" is what it returns, "pass" the passphrase that it has, and
 * "pin" the PIN that it wants for it. $1 is this file, $2 the symbols of crates/sd-cryptsetup/cryptsetup-token.sym:
 *
 *     cc -shared -fPIC -Wl,--version-script=$2 -o libcryptsetup-token-mock.so $1
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* The context belongs to the library if there is one, and otherwise to the crate, for which compare.rs has this function. */
static int token_json_get(void *cd, int token, const char **json) {
        void *lib = dlopen("libcryptsetup.so.12", RTLD_LAZY | RTLD_NOLOAD);
        int (*f)(void *, int, const char **) =
                lib ? dlsym(lib, "crypt_token_json_get") : dlsym(RTLD_DEFAULT, "mock_token_json_get");
        return f ? f(cd, token, json) : -ENOSYS;
}

static int field(const char *json, const char *name, char *out, size_t size) {
        char key[32];
        snprintf(key, sizeof(key), "\"%s\":\"", name);
        const char *p = strstr(json, key);
        if (!p)
                return 0;
        p += strlen(key);
        size_t n = strcspn(p, "\"");
        if (n >= size)
                return 0;
        memcpy(out, p, n);
        out[n] = 0;
        return 1;
}

const char *cryptsetup_token_version(void) {
        return "1.0 mock";
}

int cryptsetup_token_open_pin(
                void *cd, int token, const char *pin, size_t pin_size, char **password, size_t *password_len, void *usrptr) {
        const char *json = NULL;
        char value[64];
        if (token_json_get(cd, token, &json) != token)
                return -EINVAL;
        fprintf(stderr, "plugin: token %d, PIN %.*s, for %s\n", token, (int) pin_size, pin ? pin : "", usrptr ? (char *) usrptr : "nobody");
        if (field(json, "pin", value, sizeof(value))) {
                if (!pin)
                        return -ENOANO;
                if (pin_size != strlen(value) || memcmp(pin, value, pin_size) != 0)
                        return -EPERM;
        }
        if (field(json, "result", value, sizeof(value)))
                return atoi(value);
        if (!field(json, "pass", value, sizeof(value)))
                return -EINVAL;
        *password_len = strlen(value);
        *password = strdup(value);
        return *password ? 0 : -ENOMEM;
}

int cryptsetup_token_open(void *cd, int token, char **password, size_t *password_len, void *usrptr) {
        return cryptsetup_token_open_pin(cd, token, NULL, 0, password, password_len, usrptr);
}

void cryptsetup_token_buffer_free(void *buffer, size_t buffer_len) {
        fprintf(stderr, "plugin: %zu bytes are freed\n", buffer_len);
        free(buffer);
}

int cryptsetup_token_validate(void *cd, const char *json) {
        (void) cd;
        return strstr(json, "\"invalid\"") ? 1 : 0;
}
