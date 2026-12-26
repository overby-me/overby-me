//! The table of [`crate::seccomp_util`], generated from upstream's.

/// A named group of system calls.
#[derive(Debug)]
pub struct SyscallFilterSet {
    pub name: &'static str,
    pub help: &'static str,
    value: &'static str,
}

impl SyscallFilterSet {
    /// The names of system calls and of other groups.
    pub fn items(&self) -> impl Iterator<Item = &'static str> + use<> {
        self.value.split_ascii_whitespace()
    }
}

/// `@default` is the first and `@known` the last, the others are sorted.
pub static SYSCALL_FILTER_SETS: [SyscallFilterSet; 30] = [
    SyscallFilterSet {
        name: "@default",
        help: "System calls that are always permitted",
        value: "@sandbox arch_prctl brk cacheflush clock_getres clock_getres_time64 clock_gettime \
            clock_gettime64 clock_nanosleep clock_nanosleep_time64 execve exit exit_group futex \
            futex_time64 futex_waitv get_robust_list get_thread_area getegid getegid32 geteuid \
            geteuid32 getgid getgid32 getgroups getgroups32 getpgid getpgrp getpid getppid getrandom \
            getresgid getresgid32 getresuid getresuid32 getrlimit getsid gettid gettimeofday getuid \
            getuid32 lsm_get_self_attr lsm_list_modules membarrier mmap mmap2 mprotect mseal munmap \
            nanosleep pause prlimit64 restart_syscall riscv_flush_icache riscv_hwprobe rseq \
            rt_sigreturn sched_getaffinity sched_yield set_robust_list set_thread_area \
            set_tid_address set_tls sigreturn time ugetrlimit uretprobe",
    },
    SyscallFilterSet {
        name: "@aio",
        help: "Asynchronous IO",
        value: "io_cancel io_destroy io_getevents io_pgetevents io_pgetevents_time64 io_setup io_submit \
            io_uring_enter io_uring_register io_uring_setup",
    },
    SyscallFilterSet {
        name: "@basic-io",
        help: "Basic IO",
        value: "_llseek close close_range dup dup2 dup3 llseek lseek pread64 preadv preadv2 pwrite64 \
            pwritev pwritev2 read readv write writev",
    },
    SyscallFilterSet {
        name: "@chown",
        help: "Change ownership of files and directories",
        value: "chown chown32 fchown fchown32 fchownat lchown lchown32",
    },
    SyscallFilterSet {
        name: "@clock",
        help: "Change the system time",
        value: "adjtimex clock_adjtime clock_adjtime64 clock_settime clock_settime64 settimeofday",
    },
    SyscallFilterSet {
        name: "@cpu-emulation",
        help: "System calls for CPU emulation functionality",
        value: "modify_ldt subpage_prot switch_endian vm86 vm86old",
    },
    SyscallFilterSet {
        name: "@debug",
        help: "Debugging, performance monitoring and tracing functionality",
        value: "lookup_dcookie perf_event_open pidfd_getfd ptrace rtas s390_runtime_instr \
            sys_debug_setcontext",
    },
    SyscallFilterSet {
        name: "@file-system",
        help: "File system operations",
        value: "access chdir chmod close creat faccessat faccessat2 fallocate fchdir fchmod fchmodat \
            fchmodat2 fcntl fcntl64 fgetxattr file_getattr file_setattr flistxattr fremovexattr \
            fsetxattr fstat fstat64 fstatat fstatat64 fstatfs fstatfs64 ftruncate ftruncate64 \
            futimesat getcwd getdents getdents64 getxattr getxattrat inotify_add_watch inotify_init \
            inotify_init1 inotify_rm_watch lgetxattr link linkat listmount listxattr listxattrat \
            llistxattr lremovexattr lsetxattr lstat lstat64 mkdir mkdirat mknod mknodat newfstat \
            newfstatat oldfstat oldlstat oldstat open open_tree openat openat2 readlink readlinkat \
            removexattr removexattrat rename renameat renameat2 rmdir setxattr setxattrat stat \
            stat64 statfs statfs64 statmount statx symlink symlinkat truncate truncate64 unlink \
            unlinkat utime utimensat utimensat_time64 utimes",
    },
    SyscallFilterSet {
        name: "@io-event",
        help: "Event loop system calls",
        value: "_newselect epoll_create epoll_create1 epoll_ctl epoll_ctl_old epoll_pwait epoll_pwait2 \
            epoll_wait epoll_wait_old eventfd eventfd2 poll ppoll ppoll_time64 pselect6 \
            pselect6_time64 select",
    },
    SyscallFilterSet {
        name: "@ipc",
        help: "SysV IPC, POSIX Message Queues or other IPC",
        value: "ipc memfd_create mq_getsetattr mq_notify mq_open mq_timedreceive mq_timedreceive_time64 \
            mq_timedsend mq_timedsend_time64 mq_unlink msgctl msgget msgrcv msgsnd pipe pipe2 \
            process_madvise process_vm_readv process_vm_writev semctl semget semop semtimedop \
            semtimedop_time64 shmat shmctl shmdt shmget",
    },
    SyscallFilterSet {
        name: "@keyring",
        help: "Kernel keyring access",
        value: "add_key keyctl request_key",
    },
    SyscallFilterSet {
        name: "@memlock",
        help: "Memory locking control",
        value: "mlock mlock2 mlockall munlock munlockall",
    },
    SyscallFilterSet {
        name: "@module",
        help: "Loading and unloading of kernel modules",
        value: "delete_module finit_module init_module",
    },
    SyscallFilterSet {
        name: "@mount",
        help: "Mounting and unmounting of file systems",
        value: "chroot fsconfig fsmount fsopen fspick mount mount_setattr move_mount open_tree_attr \
            pivot_root umount umount2",
    },
    SyscallFilterSet {
        name: "@network-io",
        help: "Network or Unix socket IO, should not be needed if not network facing",
        value: "accept accept4 bind connect getpeername getsockname getsockopt listen recv recvfrom \
            recvmmsg recvmmsg_time64 recvmsg send sendmmsg sendmsg sendto setsockopt shutdown socket \
            socketcall socketpair",
    },
    SyscallFilterSet {
        name: "@obsolete",
        help: "Unusual, obsolete or unimplemented system calls",
        value: "_sysctl afs_syscall bdflush break create_module ftime get_kernel_syms getpmsg gtty idle \
            lock mpx prof profil putpmsg query_module security sgetmask ssetmask stime stty sysfs \
            tuxcall ulimit uselib ustat vserver",
    },
    SyscallFilterSet {
        name: "@pkey",
        help: "System calls used for memory protection keys",
        value: "pkey_alloc pkey_free pkey_mprotect",
    },
    SyscallFilterSet {
        name: "@privileged",
        help: "All system calls which need super-user capabilities",
        value: "@chown @clock @module @raw-io @reboot @swap _sysctl acct bpf capset chroot fanotify_init \
            fanotify_mark nfsservctl open_by_handle_at pivot_root quotactl quotactl_fd setdomainname \
            setfsuid setfsuid32 setgroups setgroups32 sethostname setresuid setresuid32 setreuid \
            setreuid32 setuid setuid32 vhangup",
    },
    SyscallFilterSet {
        name: "@process",
        help: "Process control, execution, namespacing operations",
        value: "capget clone clone3 execveat fork getrusage kill pidfd_open pidfd_send_signal prctl \
            rt_sigqueueinfo rt_tgsigqueueinfo setns swapcontext tgkill times tkill unshare vfork \
            wait4 waitid waitpid",
    },
    SyscallFilterSet {
        name: "@raw-io",
        help: "Raw I/O port access",
        value: "ioperm iopl pciconfig_iobase pciconfig_read pciconfig_write s390_pci_mmio_read \
            s390_pci_mmio_write",
    },
    SyscallFilterSet {
        name: "@reboot",
        help: "Reboot and reboot preparation/kexec",
        value: "kexec_file_load kexec_load reboot",
    },
    SyscallFilterSet {
        name: "@resources",
        help: "Alter resource settings",
        value: "ioprio_set mbind migrate_pages move_pages nice sched_setaffinity sched_setattr \
            sched_setparam sched_setscheduler set_mempolicy set_mempolicy_home_node setpriority \
            setrlimit",
    },
    SyscallFilterSet {
        name: "@sandbox",
        help: "Sandbox functionality",
        value: "landlock_add_rule landlock_create_ruleset landlock_restrict_self seccomp",
    },
    SyscallFilterSet {
        name: "@setuid",
        help: "Operations for changing user/group credentials",
        value: "setgid setgid32 setgroups setgroups32 setregid setregid32 setresgid setresgid32 \
            setresuid setresuid32 setreuid setreuid32 setuid setuid32",
    },
    SyscallFilterSet {
        name: "@signal",
        help: "Process signal handling",
        value: "rt_sigaction rt_sigpending rt_sigprocmask rt_sigsuspend rt_sigtimedwait \
            rt_sigtimedwait_time64 sigaction sigaltstack signal signalfd signalfd4 sigpending \
            sigprocmask sigsuspend",
    },
    SyscallFilterSet {
        name: "@swap",
        help: "Enable/disable swap devices",
        value: "swapoff swapon",
    },
    SyscallFilterSet {
        name: "@sync",
        help: "Synchronize files and memory to storage",
        value: "fdatasync fsync msync sync sync_file_range sync_file_range2 syncfs",
    },
    SyscallFilterSet {
        name: "@system-service",
        help: "General system service operations",
        value: "@aio @basic-io @chown @default @file-system @io-event @ipc @keyring @memlock @network-io \
            @process @resources @setuid @signal @sync @timer arm_fadvise64_64 capget capset \
            copy_file_range fadvise64 fadvise64_64 flock get_mempolicy getcpu getpriority ioctl \
            ioprio_get kcmp madvise mremap name_to_handle_at oldolduname olduname personality \
            readahead readdir remap_file_pages sched_get_priority_max sched_get_priority_min \
            sched_getattr sched_getparam sched_getscheduler sched_rr_get_interval \
            sched_rr_get_interval_time64 sched_yield sendfile sendfile64 setfsgid setfsgid32 \
            setfsuid setfsuid32 setpgid setsid splice sysinfo tee umask uname userfaultfd vmsplice",
    },
    SyscallFilterSet {
        name: "@timer",
        help: "Schedule operations by time",
        value: "alarm getitimer setitimer timer_create timer_delete timer_getoverrun timer_gettime \
            timer_gettime64 timer_settime timer_settime64 timerfd_create timerfd_gettime \
            timerfd_gettime64 timerfd_settime timerfd_settime64 times",
    },
    SyscallFilterSet {
        name: "@known",
        help: "All known syscalls declared in the kernel",
        value: "@obsolete _llseek _newselect accept accept4 access acct add_key adjtimex alarm \
            arc_gettls arc_settls arc_usr_cmpxchg arch_prctl arm_fadvise64_64 atomic_barrier \
            atomic_cmpxchg_32 bind bpf breakpoint brk cachectl cacheflush cachestat capget capset \
            chdir chmod chown chown32 chroot clock_adjtime clock_adjtime64 clock_getres \
            clock_getres_time64 clock_gettime clock_gettime64 clock_nanosleep clock_nanosleep_time64 \
            clock_settime clock_settime64 clone clone3 close close_range connect copy_file_range \
            creat delete_module dipc dup dup2 dup3 epoll_create epoll_create1 epoll_ctl \
            epoll_ctl_old epoll_pwait epoll_pwait2 epoll_wait epoll_wait_old eventfd eventfd2 \
            exec_with_loader execv execve execveat exit exit_group faccessat faccessat2 fadvise64 \
            fadvise64_64 fallocate fanotify_init fanotify_mark fchdir fchmod fchmodat fchmodat2 \
            fchown fchown32 fchownat fchroot fcntl fcntl64 fdatasync fgetxattr file_getattr \
            file_setattr finit_module flistxattr flock fork fremovexattr fsconfig fsetxattr fsmount \
            fsopen fspick fstat fstat64 fstatat64 fstatfs fstatfs64 fsync ftruncate ftruncate64 \
            futex futex_requeue futex_time64 futex_wait futex_waitv futex_wake futimesat \
            get_mempolicy get_robust_list get_thread_area get_tls getcpu getcwd getdents getdents64 \
            getdomainname getdtablesize getegid getegid32 geteuid geteuid32 getgid getgid32 \
            getgroups getgroups32 gethostname getitimer getpagesize getpeername getpgid getpgrp \
            getpid getppid getpriority getrandom getresgid getresgid32 getresuid getresuid32 \
            getrlimit getrusage getsid getsockname getsockopt gettid gettimeofday getuid getuid32 \
            getxattr getxattrat getxgid getxpid getxuid init_module inotify_add_watch inotify_init \
            inotify_init1 inotify_rm_watch io_cancel io_destroy io_getevents io_pgetevents \
            io_pgetevents_time64 io_setup io_submit io_uring_enter io_uring_register io_uring_setup \
            ioctl ioperm iopl ioprio_get ioprio_set ipc kcmp kern_features kexec_file_load \
            kexec_load keyctl kill landlock_add_rule landlock_create_ruleset landlock_restrict_self \
            lchown lchown32 lgetxattr link linkat listen listmount listns listxattr listxattrat \
            llistxattr llseek lookup_dcookie lremovexattr lseek lsetxattr lsm_get_self_attr \
            lsm_list_modules lsm_set_self_attr lstat lstat64 madvise map_shadow_stack mbind \
            membarrier memfd_create memfd_secret memory_ordering migrate_pages mincore mkdir mkdirat \
            mknod mknodat mlock mlock2 mlockall mmap mmap2 modify_ldt mount mount_setattr move_mount \
            move_pages mprotect mq_getsetattr mq_notify mq_open mq_timedreceive \
            mq_timedreceive_time64 mq_timedsend mq_timedsend_time64 mq_unlink mremap mseal msgctl \
            msgget msgrcv msgsnd msync multiplexer munlock munlockall munmap name_to_handle_at \
            nanosleep newfstatat nice old_adjtimex oldfstat oldlstat oldolduname oldstat oldumount \
            olduname open open_by_handle_at open_tree open_tree_attr openat openat2 or1k_atomic \
            osf_fstat osf_fstatfs osf_fstatfs64 osf_getdirentries osf_getdomainname osf_getitimer \
            osf_getrusage osf_getsysinfo osf_gettimeofday osf_lstat osf_mount osf_proplist_syscall \
            osf_select osf_set_program_attributes osf_setitimer osf_setsysinfo osf_settimeofday \
            osf_shmat osf_sigprocmask osf_sigstack osf_stat osf_statfs osf_statfs64 osf_swapon \
            osf_syscall osf_sysinfo osf_usleep_thread osf_utimes osf_utsname osf_wait4 pause \
            pciconfig_iobase pciconfig_read pciconfig_write perf_event_open perfctr personality \
            pidfd_getfd pidfd_open pidfd_send_signal pipe pipe2 pivot_root pkey_alloc pkey_free \
            pkey_mprotect poll ppoll ppoll_time64 prctl pread64 preadv preadv2 prlimit64 \
            process_madvise process_mrelease process_vm_readv process_vm_writev pselect6 \
            pselect6_time64 ptrace pwrite64 pwritev pwritev2 quotactl quotactl_fd read readahead \
            readdir readlink readlinkat readv reboot recv recvfrom recvmmsg recvmmsg_time64 recvmsg \
            remap_file_pages removexattr removexattrat rename renameat renameat2 request_key \
            restart_syscall riscv_flush_icache riscv_hwprobe rmdir rseq rseq_slice_yield \
            rt_sigaction rt_sigpending rt_sigprocmask rt_sigqueueinfo rt_sigreturn rt_sigsuspend \
            rt_sigtimedwait rt_sigtimedwait_time64 rt_tgsigqueueinfo rtas s390_guarded_storage \
            s390_pci_mmio_read s390_pci_mmio_write s390_runtime_instr s390_sthyi sched_get_affinity \
            sched_get_priority_max sched_get_priority_min sched_getaffinity sched_getattr \
            sched_getparam sched_getscheduler sched_rr_get_interval sched_rr_get_interval_time64 \
            sched_set_affinity sched_setaffinity sched_setattr sched_setparam sched_setscheduler \
            sched_yield seccomp select semctl semget semop semtimedop semtimedop_time64 send \
            sendfile sendfile64 sendmmsg sendmsg sendto set_mempolicy set_mempolicy_home_node \
            set_robust_list set_thread_area set_tid_address set_tls setdomainname setfsgid \
            setfsgid32 setfsuid setfsuid32 setgid setgid32 setgroups setgroups32 sethae sethostname \
            setitimer setns setpgid setpgrp setpriority setregid setregid32 setresgid setresgid32 \
            setresuid setresuid32 setreuid setreuid32 setrlimit setsid setsockopt settimeofday \
            setuid setuid32 setxattr setxattrat sgetmask shmat shmctl shmdt shmget shutdown \
            sigaction sigaltstack signal signalfd signalfd4 sigpending sigprocmask sigreturn \
            sigsuspend socket socketcall socketpair splice spu_create spu_run ssetmask stat stat64 \
            statfs statfs64 statmount statx stime subpage_prot swapcontext swapoff swapon \
            switch_endian symlink symlinkat sync sync_file_range sync_file_range2 syncfs \
            sys_debug_setcontext syscall sysfs sysinfo syslog sysmips tee tgkill time timer_create \
            timer_delete timer_getoverrun timer_gettime timer_gettime64 timer_settime \
            timer_settime64 timerfd timerfd_create timerfd_gettime timerfd_gettime64 timerfd_settime \
            timerfd_settime64 times tkill truncate truncate64 ugetrlimit umask umount umount2 uname \
            unlink unlinkat unshare uprobe uretprobe userfaultfd usr26 usr32 ustat utime utimensat \
            utimensat_time64 utimes utrap_install vfork vhangup vm86 vm86old vmsplice wait4 waitid \
            waitpid write writev",
    },
];
