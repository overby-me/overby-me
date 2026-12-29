build:
    cargo build --workspace

# The programs as they are installed, linked to libsystemd-shared-262.so
build-shared *ARGS:
    nu tools/build-shared.nu {{ARGS}}

# Whether all programs can be linked like that, and add what is missing with `just link-shared --write`
link-shared *ARGS:
    nu tools/link-shared.nu . {{ARGS}}

test:
    cargo test --workspace

clippy:
    cargo clippy --workspace

# Random input for the parsers, for a minute each: `just fuzz --corpus SYSTEMD/test/fuzz [NAME...]`
fuzz *ARGS:
    nu tools/fuzz.nu {{ARGS}}

# Run the in-process differential oracles against the C systemd binaries
# (task #22/#21): compare oxidized-systemd against the same input through real
# systemd. Resolves the C binaries from nixpkgs and sets the env vars that gate
# each differential test (they skip when unset), turning upstream drift into a
# failing test without a VM.
differential:
    #!/usr/bin/env bash
    set -euo pipefail
    nix build --no-link 'nixpkgs#systemd'
    sysd=$(nix eval --raw 'nixpkgs#systemd.outPath')
    echo "using C systemd at $sysd"
    # unit-name escaping vs systemd-escape
    SYSTEMD_ESCAPE="$sysd/bin/systemd-escape" \
      cargo test -p systemd-escape --test differential_vs_c -- --nocapture
    # timespan / calendar parsing vs systemd-analyze
    SYSTEMD_ANALYZE="$sysd/bin/systemd-analyze" \
      cargo test -p systemd-analyze --test differential_vs_c -- --nocapture
    # well-known / GPT-partition-type ID table vs systemd-id128
    SYSTEMD_ID128="$sysd/bin/systemd-id128" \
      cargo test -p systemd-id128 --test differential_vs_c -- --nocapture
    # systemd-creds list exit-status (ENXIO) contract vs systemd-creds
    SYSTEMD_CREDS="$sysd/bin/systemd-creds" \
      cargo test -p systemd-creds --test differential_vs_c -- --nocapture
    # kernel-command-line → .network generation vs systemd-network-generator
    SYSTEMD_NETWORK_GENERATOR="$sysd/lib/systemd/systemd-network-generator" \
      cargo test -p systemd-network-generator --test differential_vs_c -- --nocapture
    # fstab → .mount/.swap device-node canonicalization vs systemd-fstab-generator
    SYSTEMD_FSTAB_GENERATOR="$sysd/lib/systemd/system-generators/systemd-fstab-generator" \
      cargo test -p systemd-fstab-generator --test differential_vs_c -- --nocapture
    # --type/--signal/--state=help compiled-in string tables vs systemctl
    SYSTEMD_SYSTEMCTL="$sysd/bin/systemctl" \
      cargo test -p systemctl --test differential_vs_c -- --nocapture
    # tmpfiles.d config-syntax exit codes (EX_DATAERR vs ignorable) vs systemd-tmpfiles
    SYSTEMD_TMPFILES="$sysd/bin/systemd-tmpfiles" \
      cargo test -p systemd-tmpfiles --test differential_vs_c -- --nocapture
    # sysusers.d parse-error exit code (fatal, exit 1) vs systemd-sysusers
    SYSTEMD_SYSUSERS="$sysd/bin/systemd-sysusers" \
      cargo test -p systemd-sysusers --test differential_vs_c -- --nocapture
    # sysctl.d not-an-assignment exit code vs systemd-sysctl
    SYSTEMD_SYSCTL="$sysd/lib/systemd/systemd-sysctl" \
      cargo test -p systemd-sysctl --test differential_vs_c -- --nocapture
