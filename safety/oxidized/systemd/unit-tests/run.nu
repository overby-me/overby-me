#!/usr/bin/env nu
# run.nu SOURCE LOGS IMAGES: run every unit test of the port, in the virtual machine of ./default.nix, which sets the variables. First as
# `cargo test` does it, once as an ordinary user and once as root, since some tests leave something out for one of them. Then those that
# are ignored there, as root and one at a time.
#
# Writes LOGS/PACKAGE.TARGET.{user,root,ignored}.log and LOGS/results.tsv, and exits with 1 if a test program failed.

const USER = "alice"

# A TPM of its own for each program, since the tests change its state. The path of a socket has to be short. With `through` a driver in C is in
# between.
def with-tpm [name: string, through: string, run: closure] {
    let dir = (mktemp --directory --tmpdir-path /run tpm.XXXXXX)
    let localca = (which swtpm_localca | get 0.path)
    [$"create_certs_tool = ($localca)" $"create_certs_tool_config = ($dir)/ca.conf" $"create_certs_tool_options = ($dir)/ca.options" ""]
    | str join "\n" | save $"($dir)/setup.conf"
    [$"statedir = ($dir)" $"signingkey = ($dir)/key.pem" $"issuercert = ($dir)/cert.pem" $"certserial = ($dir)/serial" ""]
    | str join "\n" | save $"($dir)/ca.conf"
    "--platform-manufacturer X\n--platform-version 1\n--platform-model X\n" | save $"($dir)/ca.options"
    (
        ^swtpm_setup --tpm2 --tpmstate $dir --config $"($dir)/setup.conf" --create-ek-cert
            --pcr-banks "sha1,sha256,sha384,sha512" --lock-nvram o+e> $"($dir)/setup.log"
    )
    (
        ^systemd-run --quiet --collect --service-type=exec $"--unit=swtpm-($name)"
            (which swtpm | get 0.path) socket --tpm2 --tpmstate $"dir=($dir)" --server $"type=unixio,path=($dir)/s"
            --ctrl $"type=unixio,path=($dir)/s.ctrl" --flags "not-need-init,startup-clear"
    )
    while not ($"($dir)/s.ctrl" | path exists) { sleep 50ms }
    let result = (with-env {SYSTEMD_TPM2_DEVICE_TEST: $"($through)swtpm:path=($dir)/s", TCTI_PCAP_FILE: /dev/null} $run)
    ^systemctl stop $"swtpm-($name).service"
    $result
}

# Disks that are not aligned to their physical sectors, for sd-fdisk. Its other tests load that module as well, and unload it.
def with-disks [run: closure] {
    try { ^modprobe --remove --quiet scsi_debug }
    ^modprobe scsi_debug dev_size_mb=9 physblk_exp=3 lowest_aligned=7
    ^udevadm settle
    let disks = (
        ls --short-names /sys/block
        | get name
        | where {|name| $name starts-with "sd" and (open --raw $"/sys/block/($name)/device/model" | str trim) == "scsi_debug" }
        | each {|name| $"/dev/($name)" }
    )
    with-env {FDISK_DEVICES: ($disks | str join ":")} $run
}

# What the program says in the end. Before that there can be the same from tests that start the program again. None from programs
# that do without the test harness.
def verdict [log: path] {
    let found = (
        open --raw $log | decode utf-8
        | parse --regex 'test result: \w+\. (?<passed>\d+) passed; (?<failed>\d+) failed; (?<ignored>\d+) ignored'
        | into int passed failed ignored
    )
    if ($found | is-empty) { {passed: 0, failed: 0, ignored: 0} } else { $found | last }
}

def main [source: path, logs: path, images: path] {
    mkdir $logs ($source | path dirname)
    ^cp --recursive --no-preserve=mode $env.UNIT_TEST_SOURCE $source
    # Tests also write there, some as the root of a user namespace, who may not write to the directories of others.
    ^mkdir --parents --mode 1777 $"($source)/target/tmp"
    ls $"($env.UNIT_TEST_PROGRAMS)/target" | get name | each {|entry| ^ln -s $entry $"($source)/target/" }
    ^chown --recursive $"($USER):users" $"($source)/crates"

    let interfaces = (mktemp --directory --tmpdir-path /run bus-interfaces.XXXXXX)
    let environment = {
        LD_LIBRARY_PATH: $env.UNIT_TEST_LIBRARIES
        DUMP_BUS_INTERFACES: $interfaces
        BLKID_IMAGES: $images
        FDISK_IMAGES: $images
        FUZZ_OUTPUT: $logs
        NSS_NAMES: "root nobody alice systemd-network nosuch wheel users"
        NSS_IDS: "0 65534 1000 100 1 61500 4294967294"
        NSS_BUFSIZE_MAX: "300"
        NSS_STACK: "262144"
        NSS_RESOLVE_LOOKUPS: "localhost machine 127.0.0.1 ::1 _gateway nosuch.invalid"
    }
    let uid = (^id --user $USER | into int)
    let modes = [
        [mode arguments prefix environment];
        [user [] [setpriv $"--reuid=($uid)" --regid=users --init-groups --] {HOME: $"/home/($USER)", USER: $USER, XDG_RUNTIME_DIR: $"/run/user/($uid)"}]
        [root [] [] {HOME: /root, USER: root, XDG_RUNTIME_DIR: /run/user/0}]
        [ignored [--ignored "--test-threads=1"] [] {HOME: /root, USER: root, XDG_RUNTIME_DIR: /run/user/0}]
    ]

    let results = (
        open --raw $"($env.UNIT_TEST_PROGRAMS)/tests.tsv"
        | from tsv --noheaders
        | rename manifest target executable
        | sort-by manifest target
        | each {|test|
            let directory = ($test.manifest | path dirname)
            let package = ($directory | path basename)
            let name = $"($package).($test.target)"
            let run = {|name|
                $modes | each {|mode|
                    let log = $"($logs)/($name).($mode.mode).log"
                    let start = (date now)
                    let status = (
                        with-env ($environment | merge $mode.environment) {
                            try {
                                ^env -C $directory timeout 1800 ...$mode.prefix $test.executable --nocapture ...$mode.arguments o+e> $log
                                0
                            } catch {|error| $error.exit_code? | default 1 }
                        }
                    )
                    let result = (
                        {name: $name, mode: $mode.mode, status: $status, seconds: (((date now) - $start) / 1sec | math round)}
                        | merge (verdict $log)
                    )
                    if $status != 0 {
                        print $"FAILED: ($name) as ($mode.mode), exit status ($status)"
                        open --raw $log | decode utf-8 | lines | where $it =~ '\.\.\. FAILED|panicked at' | first 20 | each {|line| print $"    ($line)" }
                    }
                    $result
                }
            }
            if $package == "sd-tpm2" {
                (with-tpm $name "" {|| do $run $name }) ++ (with-tpm $"($name).driver" "pcap:" {|| do $run $"($name).driver" })
            } else if $name == "sd-fdisk.versus_libfdisk" {
                with-disks {|| do $run $name }
            } else {
                do $run $name
            }
        }
        | flatten
    )
    $results | to tsv | save $"($logs)/results.tsv"

    print ($results | group-by mode --to-table | each {|group|
        {
            mode: $group.mode
            programs: ($group.items | length)
            passed: ($group.items.passed | math sum)
            failed: ($group.items.failed | math sum)
            ignored: ($group.items.ignored | math sum)
            "failed programs": ($group.items | where status != 0 | length)
        }
    } | table)
    if ($results | any {|result| $result.status != 0 }) { exit 1 }
}
