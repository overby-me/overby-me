use super::*;
use crate::env_util::set_unset_env;

const USER_VARIABLES: [&str; 13] = [
    "HOME",
    "LD_LIBRARY_PATH",
    "PATH",
    "SYSTEMD_ENVIRONMENT_GENERATOR_PATH",
    "SYSTEMD_GENERATOR_PATH",
    "SYSTEMD_UNIT_PATH",
    "TEMP",
    "TMP",
    "TMPDIR",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    "XDG_RUNTIME_DIR",
    "USER",
];
const HOME_VARIABLES: [&str; 4] = [
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// Runs the test again in a process of its own, with nothing but these variables set. Returns true
/// in that process.
fn alone(name: &str) -> bool {
    const MARKER: &str = "SD_BASIC_TEST_ALONE";
    if std::env::var_os(MARKER).is_some() {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &format!("sd_path::tests::{name}")])
        .env(MARKER, "1");
    for name in USER_VARIABLES.iter().chain(&HOME_VARIABLES) {
        command.env_remove(name);
    }
    let out = command
        .env("HOME", "/x")
        .env("XDG_RUNTIME_DIR", "/run/user/1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
    false
}

/// Printed by upstream's `env -i HOME=/x XDG_RUNTIME_DIR=/run/user/1 systemd-path`.
const PATHS: &str = "\
binfmt: /usr/lib/binfmt.d
catalog: /usr/lib/systemd/catalog
modules-load: /usr/lib/modules-load.d
search-binaries: /x/.local/bin:/usr/local/bin:/usr/bin
search-binaries-default: /usr/local/bin:/usr/bin
search-configuration: /x/.config:/etc
search-configuration-factory: /usr/local/share/factory/etc:/usr/share/factory/etc
search-library-arch: /x/.local/lib/x86_64-linux-gnu:/usr/lib
search-library-private: /x/.local/lib:/usr/local/lib:/usr/lib
search-shared: /x/.local/share:/usr/local/share:/usr/share
search-state-factory: /usr/local/share/factory/var:/usr/share/factory/var
sysctl: /usr/lib/sysctl.d
system-binaries: /usr/bin
system-configuration: /etc
system-configuration-factory: /usr/share/factory/etc
system-credential-store: /etc/credstore
system-credential-store-encrypted: /etc/credstore.encrypted
system-include: /usr/include
system-library-arch: /usr/lib
system-library-private: /usr/lib
system-runtime: /run
system-runtime-logs: /run/log
system-search-configuration: /etc/:/run/:/usr/local/lib/:/usr/lib/
system-search-credential-store: /etc/credstore:/run/credstore:/usr/local/lib/credstore:/usr/lib/credstore
system-search-credential-store-encrypted: /etc/credstore.encrypted:/run/credstore.encrypted:/usr/local/lib/credstore.encrypted:/usr/lib/credstore.encrypted
system-shared: /usr/share
system-state-cache: /var/cache
system-state-factory: /usr/share/factory/var
system-state-logs: /var/log
system-state-private: /var/lib
system-state-spool: /var/spool
systemd-initrd-preset: /usr/lib/systemd/initrd-preset
systemd-search-network: /etc/systemd/network:/run/systemd/network:/usr/local/lib/systemd/network:/usr/lib/systemd/network
systemd-search-system-environment-generator: /run/systemd/system-environment-generators:/etc/systemd/system-environment-generators:/usr/local/lib/systemd/system-environment-generators:/usr/lib/systemd/system-environment-generators
systemd-search-system-generator: /run/systemd/system-generators:/etc/systemd/system-generators:/usr/local/lib/systemd/system-generators:/usr/lib/systemd/system-generators
systemd-search-system-unit: /etc/systemd/system.control:/run/systemd/system.control:/run/systemd/transient:/run/systemd/generator.early:/etc/systemd/system:/etc/systemd/system.attached:/run/systemd/system:/run/systemd/system.attached:/run/systemd/generator:/usr/local/lib/systemd/system:/usr/lib/systemd/system:/run/systemd/generator.late
systemd-search-user-environment-generator: /run/systemd/user-environment-generators:/etc/systemd/user-environment-generators:/usr/local/lib/systemd/user-environment-generators:/usr/lib/systemd/user-environment-generators
systemd-search-user-generator: /run/systemd/user-generators:/etc/systemd/user-generators:/usr/local/lib/systemd/user-generators:/usr/lib/systemd/user-generators
systemd-search-user-unit: /x/.config/systemd/user.control:/run/user/1/systemd/user.control:/run/user/1/systemd/transient:/run/user/1/systemd/generator.early:/x/.config/systemd/user:/x/.config/systemd/user.attached:/etc/systemd/user:/run/user/1/systemd/user:/run/user/1/systemd/user.attached:/run/systemd/user:/run/user/1/systemd/generator:/x/.local/share/systemd/user:/usr/local/share/systemd/user:/usr/share/systemd/user:/usr/local/lib/systemd/user:/usr/lib/systemd/user:/run/user/1/systemd/generator.late
systemd-shutdown: /usr/lib/systemd/system-shutdown
systemd-sleep: /usr/lib/systemd/system-sleep
systemd-system-conf: /etc/systemd/system
systemd-system-environment-generator: /usr/lib/systemd/system-environment-generators
systemd-system-generator: /usr/lib/systemd/system-generators
systemd-system-preset: /usr/lib/systemd/system-preset
systemd-system-unit: /usr/lib/systemd/system
systemd-user-conf: /etc/systemd/user
systemd-user-environment-generator: /usr/lib/systemd/user-environment-generators
systemd-user-generator: /usr/lib/systemd/user-generators
systemd-user-preset: /usr/lib/systemd/user-preset
systemd-user-unit: /usr/lib/systemd/user
systemd-util: /usr/lib/systemd
sysusers: /usr/lib/sysusers.d
temporary: /tmp
temporary-large: /var/tmp
tmpfiles: /usr/lib/tmpfiles.d
user: /x
user-binaries: /x/.local/bin
user-configuration: /x/.config
user-credential-store: /x/.config/credstore
user-credential-store-encrypted: /x/.config/credstore.encrypted
user-desktop: /x/Desktop
user-documents: /x
user-download: /x
user-library-arch: /x/.local/lib/x86_64-linux-gnu
user-library-private: /x/.local/lib
user-music: /x
user-pictures: /x
user-projects: /x
user-public: /x
user-runtime: /run/user/1
user-search-credential-store: /x/.config/credstore:/run/user/1/credstore:/x/.local/lib/credstore
user-search-credential-store-encrypted: /x/.config/credstore.encrypted:/run/user/1/credstore.encrypted:/x/.local/lib/credstore.encrypted
user-shared: /x/.local/share
user-state-cache: /x/.cache
user-state-private: /x/.local/state
user-templates: /x
user-videos: /x
";

#[test]
fn all_paths_are_the_ones_of_upstream() {
    if !alone("all_paths_are_the_ones_of_upstream") {
        return;
    }
    let expected: Vec<_> = PATHS.lines().map(|l| l.split_once(": ").unwrap()).collect();
    assert_eq!(expected.len(), SdPath::COUNT);
    for (name, value) in expected {
        // Debian's name of the architecture is part of some.
        let value = value.replace("x86_64-linux-gnu", LIB_ARCH_TUPLE);
        let path = SdPath::from_string(name).unwrap_or_else(|| panic!("{name} is missing"));
        assert_eq!(sd_path_lookup(path, None).unwrap(), value, "{name}");
        let l = sd_path_lookup_strv(path, None).unwrap();
        assert_eq!(l, value.split(':').collect::<Vec<_>>(), "{name}");
        assert!(
            sd_path_lookup(path, Some("suffix"))
                .unwrap()
                .ends_with("/suffix"),
            "{name}"
        );
        let l = sd_path_lookup_strv(path, Some("suffix")).unwrap();
        assert!(l.iter().all(|p| p.ends_with("/suffix")), "{name}");
    }
}

#[test]
fn the_environment_is_honoured() {
    if !alone("the_environment_is_honoured") {
        return;
    }
    let with = |name: &str, value: &str, path: SdPath| {
        set_unset_env(name, Some(value), true).unwrap();
        let r = sd_path_lookup(path, None);
        set_unset_env(name, None, true).unwrap();
        r.unwrap()
    };
    assert_eq!(
        with("XDG_CONFIG_HOME", "/c", SdPath::UserConfiguration),
        "/c"
    );
    assert_eq!(
        with("XDG_CONFIG_HOME", "relative", SdPath::UserConfiguration),
        "/x/.config"
    );
    assert_eq!(with("PATH", "/a:/b", SdPath::SearchBinaries), "/a:/b");
    assert_eq!(
        with("XDG_DATA_DIRS", "/a:/b", SdPath::SearchShared),
        "/x/.local/share:/a:/b"
    );
    assert_eq!(
        with("XDG_DATA_DIRS", "", SdPath::SearchShared),
        "/x/.local/share"
    );

    set_unset_env("XDG_RUNTIME_DIR", None, true).unwrap();
    assert_eq!(sd_path_lookup(SdPath::UserRuntime, None), Err(Errno::ENXIO));
    assert_eq!(
        sd_path_lookup(SdPath::UserSearchCredentialStore, None).unwrap(),
        "/x/.config/credstore:/x/.local/lib/credstore"
    );
}

#[test]
fn directories_of_the_desktop_are_configured() {
    if !alone("directories_of_the_desktop_are_configured") {
        return;
    }
    let dir = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
    set_unset_env("XDG_CONFIG_HOME", Some(&dir), true).unwrap();
    let content = "# comment\nXDG_MUSIC_DIR=\"$HOME/Music\"\nXDG_VIDEOS_DIR = \"/srv/videos\" \nXDG_PICTURES_DIR=\"$HOME\"\n\
                   XDG_DESKTOP_DIR=\"relative\"\nXDG_DOWNLOAD_DIR=unquoted\n";
    std::fs::write(format!("{dir}/user-dirs.dirs"), content).unwrap();
    for (path, expected) in [
        (SdPath::UserMusic, "/x/Music"),
        (SdPath::UserVideos, "/srv/videos"),
        (SdPath::UserPictures, "/x"),
        (SdPath::UserDesktop, "/x/Desktop"),
        (SdPath::UserDownload, "/x"),
    ] {
        assert_eq!(sd_path_lookup(path, None).unwrap(), expected, "{path}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
