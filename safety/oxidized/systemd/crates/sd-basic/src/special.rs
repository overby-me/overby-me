//! `src/basic/special.h`: units with a meaning to the manager itself.

pub const FALLBACK_DEFAULT_TARGET: &str = "graphical.target";

pub const SPECIAL_DEFAULT_TARGET: &str = "default.target";
pub const SPECIAL_INITRD_TARGET: &str = "initrd.target";

// Shutdown targets
pub const SPECIAL_UMOUNT_TARGET: &str = "umount.target";
pub const SPECIAL_SHUTDOWN_TARGET: &str = "shutdown.target";
pub const SPECIAL_HALT_TARGET: &str = "halt.target";
pub const SPECIAL_POWEROFF_TARGET: &str = "poweroff.target";
pub const SPECIAL_REBOOT_TARGET: &str = "reboot.target";
pub const SPECIAL_SOFT_REBOOT_TARGET: &str = "soft-reboot.target";
pub const SPECIAL_KEXEC_TARGET: &str = "kexec.target";
pub const SPECIAL_EXIT_TARGET: &str = "exit.target";
pub const SPECIAL_SUSPEND_TARGET: &str = "suspend.target";
pub const SPECIAL_HIBERNATE_TARGET: &str = "hibernate.target";
pub const SPECIAL_HYBRID_SLEEP_TARGET: &str = "hybrid-sleep.target";
pub const SPECIAL_SUSPEND_THEN_HIBERNATE_TARGET: &str = "suspend-then-hibernate.target";
pub const SPECIAL_FACTORY_RESET_TARGET: &str = "factory-reset.target";

// Special boot targets
pub const SPECIAL_RESCUE_TARGET: &str = "rescue.target";
pub const SPECIAL_EMERGENCY_TARGET: &str = "emergency.target";
pub const SPECIAL_MULTI_USER_TARGET: &str = "multi-user.target";
pub const SPECIAL_GRAPHICAL_TARGET: &str = "graphical.target";

// Early boot targets
pub const SPECIAL_SYSINIT_TARGET: &str = "sysinit.target";
pub const SPECIAL_SOCKETS_TARGET: &str = "sockets.target";
pub const SPECIAL_TIMERS_TARGET: &str = "timers.target";
pub const SPECIAL_PATHS_TARGET: &str = "paths.target";
pub const SPECIAL_LOCAL_FS_TARGET: &str = "local-fs.target";
pub const SPECIAL_LOCAL_FS_PRE_TARGET: &str = "local-fs-pre.target";
pub const SPECIAL_INITRD_FS_TARGET: &str = "initrd-fs.target";
pub const SPECIAL_INITRD_ROOT_DEVICE_TARGET: &str = "initrd-root-device.target";
pub const SPECIAL_INITRD_ROOT_FS_TARGET: &str = "initrd-root-fs.target";
pub const SPECIAL_INITRD_USR_FS_TARGET: &str = "initrd-usr-fs.target";
pub const SPECIAL_REMOTE_FS_TARGET: &str = "remote-fs.target";
pub const SPECIAL_REMOTE_FS_PRE_TARGET: &str = "remote-fs-pre.target";
pub const SPECIAL_SWAP_TARGET: &str = "swap.target";
pub const SPECIAL_NETWORK_ONLINE_TARGET: &str = "network-online.target";
pub const SPECIAL_TIME_SYNC_TARGET: &str = "time-sync.target";
pub const SPECIAL_TIME_SET_TARGET: &str = "time-set.target";
pub const SPECIAL_BASIC_TARGET: &str = "basic.target";
pub const SPECIAL_TPM2_TARGET: &str = "tpm2.target";

// LSB compatibility
pub const SPECIAL_NETWORK_TARGET: &str = "network.target";
pub const SPECIAL_NSS_LOOKUP_TARGET: &str = "nss-lookup.target";
pub const SPECIAL_RPCBIND_TARGET: &str = "rpcbind.target";

// Magic early boot services
pub const SPECIAL_FSCK_SERVICE: &str = "systemd-fsck@.service";
pub const SPECIAL_FSCK_ROOT_SERVICE: &str = "systemd-fsck-root.service";
pub const SPECIAL_FSCK_USR_SERVICE: &str = "systemd-fsck-usr.service";
pub const SPECIAL_QUOTACHECK_SERVICE: &str = "systemd-quotacheck@.service";
pub const SPECIAL_QUOTACHECK_ROOT_SERVICE: &str = "systemd-quotacheck-root.service";
pub const SPECIAL_QUOTAON_SERVICE: &str = "quotaon@.service";
pub const SPECIAL_QUOTAON_ROOT_SERVICE: &str = "quotaon-root.service";
pub const SPECIAL_REMOUNT_FS_SERVICE: &str = "systemd-remount-fs.service";
pub const SPECIAL_VOLATILE_ROOT_SERVICE: &str = "systemd-volatile-root.service";
pub const SPECIAL_UDEVD_SERVICE: &str = "systemd-udevd.service";
pub const SPECIAL_GROWFS_SERVICE: &str = "systemd-growfs@.service";
pub const SPECIAL_GROWFS_ROOT_SERVICE: &str = "systemd-growfs-root.service";
pub const SPECIAL_PCRFS_SERVICE: &str = "systemd-pcrfs@.service";
pub const SPECIAL_PCRFS_ROOT_SERVICE: &str = "systemd-pcrfs-root.service";
pub const SPECIAL_VALIDATEFS_SERVICE: &str = "systemd-validatefs@.service";
pub const SPECIAL_HIBERNATE_RESUME_SERVICE: &str = "systemd-hibernate-resume.service";

// Services systemd relies on
pub const SPECIAL_DBUS_SERVICE: &str = "dbus.service";
pub const SPECIAL_DBUS_SOCKET: &str = "dbus.socket";
pub const SPECIAL_JOURNALD_SOCKET: &str = "systemd-journald.socket";
pub const SPECIAL_JOURNALD_SERVICE: &str = "systemd-journald.service";
pub const SPECIAL_TMPFILES_SETUP_SERVICE: &str = "systemd-tmpfiles-setup.service";

// Magic init signals
pub const SPECIAL_KBREQUEST_TARGET: &str = "kbrequest.target";
pub const SPECIAL_SIGPWR_TARGET: &str = "sigpwr.target";
pub const SPECIAL_CTRL_ALT_DEL_TARGET: &str = "ctrl-alt-del.target";

// The unit to use as fallback if ctrl-alt-del.target (which is usually an alias) cannot be loaded.
pub const FALLBACK_CTRL_ALT_DEL_TARGET: &str = "reboot.target";

// Where we add all our system units, users and machines by default
pub const SPECIAL_SYSTEM_SLICE: &str = "system.slice";
pub const SPECIAL_USER_SLICE: &str = "user.slice";
pub const SPECIAL_MACHINE_SLICE: &str = "machine.slice";
pub const SPECIAL_ROOT_SLICE: &str = "-.slice";

// The scope unit systemd itself lives in.
pub const SPECIAL_INIT_SCOPE: &str = "init.scope";

// The root directory.
pub const SPECIAL_ROOT_MOUNT: &str = "-.mount";

// Special slices valid for the user instance
pub const SPECIAL_SESSION_SLICE: &str = "session.slice";
pub const SPECIAL_APP_SLICE: &str = "app.slice";
pub const SPECIAL_BACKGROUND_SLICE: &str = "background.slice";
