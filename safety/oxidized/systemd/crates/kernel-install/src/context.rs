//! `Context` of `src/kernel-install/kernel-install.c`: what is known about an installation, from the command line, the
//! environment, the configuration and the file systems, in this order.

use std::io::BufReader;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{UnlinkatFlags, geteuid, unlinkat};
use sd_basic::chase::{ChaseFlags, chase_and_openat, chaseat};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv_at};
use sd_basic::env_file::parse_env_file_fd;
use sd_basic::env_util::{getenv, getenv_bool};
use sd_basic::exec_util::{ExecDirFlags, execute_strv};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::fs_util::var_tmp_dir;
use sd_basic::id128::{
    Id128, errno_is_machine_id_unset, id128_get_machine_at, sd_id128_from_string,
    sd_id128_randomize,
};
use sd_basic::locale_setup::SYSTEMD_DEFAULT_LOCALE;
use sd_basic::path_util::{NAME_MAX, filename_is_valid, path_join, path_make_absolute_cwd};
use sd_basic::rm_rf::{RemoveFlags, rm_rf, rm_rf_children};
use sd_basic::specifier::{
    Specifier, SpecifierData, specifier_architecture, specifier_hostname, specifier_id128,
    specifier_os_build_id, specifier_os_id, specifier_os_image_id, specifier_os_image_version,
    specifier_os_variant_id, specifier_os_version_id, specifier_pretty_hostname, specifier_printf,
    specifier_short_hostname, specifier_string,
};
use sd_basic::stat_util::path_is_root;
use sd_basic::string_util::one_zero;
use sd_basic::strv::{strv_join, strv_split_full};
use sd_basic::time::USEC_INFINITY;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning_errno,
    log_warning_errno_field,
};
use sd_boot_shared::boot_entry::{BootEntryToken, boot_entry_token_ensure_at};
use sd_boot_shared::bootspec::BootEntryType;
use sd_boot_shared::find_esp::{BootPartition, find_esp_and_warn_at, find_xbootldr_and_warn_at};
use sd_boot_shared::kernel_config::load_kernel_install_conf_at;
use sd_boot_shared::kernel_image::{KernelImageType, inspect_kernel};
use sd_shared::log_error_synthetic;

use crate::Args;

/// The longest that plugins append to the name of an entry, see 90-uki-copy.install.
const ENTRY_NAME_SUFFIX_MAX: usize = ".efi.extra.d".len();

const DEFAULT_ENTRY_NAME_FORMAT: &str = "%e-%v";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Add,
    Remove,
    Inspect,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Layout {
    Auto,
    Uki,
    Bls,
    /// With the name that the administrator gave it, if so.
    Other(Option<String>),
}

impl Layout {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Uki => "uki",
            Self::Bls => "bls",
            Self::Other(name) => name.as_deref().unwrap_or("other"),
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "auto" | "" => Self::Auto,
            "uki" => Self::Uki,
            "bls" => Self::Bls,
            "other" => Self::Other(None),
            s => Self::Other(Some(s.to_owned())),
        }
    }
}

/// A directory for the plugins that is removed at the end. For [`Action::Inspect`] only its name is made up.
struct StagingArea {
    path: String,
    created: bool,
}

impl Drop for StagingArea {
    fn drop(&mut self) {
        if self.created {
            let flags = RemoveFlags::ROOT
                | RemoveFlags::PHYSICAL
                | RemoveFlags::SUBVOLUME
                | RemoveFlags::MISSING_OK;
            let _ = rm_rf(&self.path, flags);
        }
    }
}

pub struct Context<'a> {
    args: &'a Args,
    /// `None` for the root of this system.
    rfd: Option<Rc<OwnedFd>>,
    action: Action,
    pub machine_id: Id128,
    machine_id_is_random: bool,
    pub kernel_image_type: KernelImageType,
    pub layout: Option<Layout>,
    conf_root: Option<String>,
    pub boot_root: Option<String>,
    pub entry_token: BootEntryToken,
    pub entry_dir: Option<String>,
    pub version: Option<String>,
    pub kernel: Option<String>,
    pub initrds: Vec<String>,
    pub initrd_generator: Option<String>,
    pub uki_generator: Option<String>,
    entry_name_format: Option<String>,
    pub entry_name: Option<String>,
    staging_area: Option<StagingArea>,
    pub plugins: Vec<String>,
    pub argv: Vec<String>,
    pub envp: Vec<String>,
}

/// Unless there is a value already, which has precedence.
fn context_set_string(dest: &mut Option<String>, s: Option<String>, source: &str, name: &str) {
    if dest.is_none()
        && let Some(s) = s
    {
        log_debug!("{name} ({s}) set via {source}.");
        *dest = Some(s);
    }
}

impl<'a> Context<'a> {
    pub fn from_cmdline(args: &'a Args, action: Action) -> Result<Self> {
        let mut c = Self {
            args,
            rfd: None,
            action,
            machine_id: Id128::NULL,
            machine_id_is_random: false,
            kernel_image_type: KernelImageType::Unknown,
            layout: None,
            conf_root: None,
            boot_root: None,
            entry_token: args.entry_token.clone(),
            entry_dir: None,
            version: None,
            kernel: None,
            initrds: Vec::new(),
            initrd_generator: None,
            uki_generator: None,
            entry_name_format: None,
            entry_name: None,
            staging_area: None,
            plugins: Vec::new(),
            argv: Vec::new(),
            envp: Vec::new(),
        };
        c.setup()?;
        Ok(c)
    }

    /// For another kernel, before anything about one is set.
    pub fn copy(&self) -> Self {
        Self {
            args: self.args,
            rfd: self.rfd.clone(),
            action: self.action,
            machine_id: self.machine_id,
            machine_id_is_random: self.machine_id_is_random,
            kernel_image_type: self.kernel_image_type,
            layout: self.layout.clone(),
            conf_root: self.conf_root.clone(),
            boot_root: self.boot_root.clone(),
            entry_token: self.entry_token.clone(),
            entry_dir: self.entry_dir.clone(),
            version: self.version.clone(),
            kernel: self.kernel.clone(),
            initrds: self.initrds.clone(),
            initrd_generator: self.initrd_generator.clone(),
            uki_generator: self.uki_generator.clone(),
            entry_name_format: self.entry_name_format.clone(),
            entry_name: None,
            staging_area: None,
            plugins: self.plugins.clone(),
            argv: self.argv.clone(),
            envp: self.envp.clone(),
        }
    }

    pub fn rfd(&self) -> BorrowedFd<'_> {
        self.rfd.as_ref().map_or(XAT_FDROOT, |fd| fd.as_fd())
    }

    fn root(&self) -> Option<&str> {
        self.args.root.as_deref()
    }

    pub fn layout_name(&self) -> &str {
        self.layout.as_ref().map_or("(null)", Layout::as_str)
    }

    pub fn entry_name_format(&self) -> &str {
        self.entry_name_format
            .as_deref()
            .unwrap_or(DEFAULT_ENTRY_NAME_FORMAT)
    }

    fn boot_root(&self) -> &str {
        self.boot_root.as_deref().unwrap_or_default()
    }

    fn token(&self) -> &str {
        self.entry_token.token.as_deref().unwrap_or_default()
    }

    fn open_root(&mut self) -> Result {
        let Some(root) = self.root().filter(|r| !r.is_empty()) else {
            return Ok(());
        };
        if path_is_root(root).map_err(|e| {
            log_error_errno!(e, "Failed to determine if '{root}' is the root directory")
        })? {
            return Ok(());
        }
        let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
        let fd = open(root, flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open root directory '{root}'"))?;
        self.rfd = Some(Rc::new(fd));
        Ok(())
    }

    fn set_layout(&mut self, s: Option<String>, source: &str) {
        if self.layout.is_none()
            && let Some(s) = s
        {
            self.layout = Some(Layout::parse(&s));
            log_debug!("layout={} set via {source}", self.layout_name());
        }
    }

    fn set_machine_id(&mut self, s: Option<String>, source: &str) {
        if self.machine_id != Id128::NULL {
            return;
        }
        let Some(s) = s else {
            return;
        };
        match sd_id128_from_string(&s) {
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Failed to parse machine ID specified via {source}, ignoring."
                );
            }
            Ok(Id128::NULL) => {}
            Ok(id) => {
                self.machine_id = id;
                log_debug!("MACHINE_ID={id} set via {source}.");
            }
        }
    }

    /// Resolves the path, within the root directory if there is one.
    fn resolve_path(&self, s: &str, source: &str, name: &str, ignoring: &str) -> Result<String> {
        if self.rfd.is_some() {
            chaseat(self.rfd(), self.rfd(), s, ChaseFlags::empty())
                .map(|c| c.path)
                .map_err(|e| {
                    log_warning_errno!(
                        e,
                        "Failed to chase path {s} for {name} specified via {source}{ignoring}"
                    )
                })
        } else {
            path_make_absolute_cwd(s).map_err(|e| {
                log_warning_errno!(
                    e,
                    "Failed to make path '{s}' for {name} specified via {source} absolute, ignoring"
                )
            })
        }
    }

    fn set_boot_root(&mut self, s: Option<String>, source: &str) {
        if self.boot_root.is_none()
            && let Some(s) = s
            && let Ok(p) = self.resolve_path(&s, source, "BOOT_ROOT", ", ignoring")
        {
            context_set_string(&mut self.boot_root, Some(p), source, "BOOT_ROOT");
        }
    }

    fn set_conf_root(&mut self, s: Option<String>, source: &str) {
        if self.conf_root.is_none()
            && let Some(s) = s
            && let Ok(p) = self.resolve_path(&s, source, "CONF_ROOT", ", ignoring")
        {
            context_set_string(&mut self.conf_root, Some(p), source, "CONF_ROOT");
        }
    }

    pub fn set_version(&mut self, s: Option<&str>) -> Result {
        if let Some(s) = s
            && !filename_is_valid(s)
        {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid version specified: {s}"
            ));
        }
        let s = s.map(str::to_owned);
        context_set_string(&mut self.version, s, "command line", "kernel version");
        Ok(())
    }

    pub fn set_kernel(&mut self, s: Option<&str>) -> Result {
        let (source, name) = ("command line", "kernel image file");
        if self.kernel.is_none()
            && let Some(s) = s
        {
            let p = self.resolve_path(s, source, name, ", ignoring")?;
            context_set_string(&mut self.kernel, Some(p), source, name);
        }
        Ok(())
    }

    fn resolve_paths(&self, strv: &[String], source: &str, name: &str) -> Result<Vec<String>> {
        let w = strv
            .iter()
            .map(|s| self.resolve_path(s, source, name, ""))
            .collect::<Result<Vec<_>>>()?;
        if !w.is_empty() {
            log_debug!("{name} set via {source}");
        }
        Ok(w)
    }

    fn set_plugins(&mut self, s: Option<&str>, source: &str) -> Result {
        if let Some(s) = s
            && self.plugins.is_empty()
        {
            let v = strv_split_full(s, None, ExtractFlags::UNQUOTE)
                .map_err(|e| log_error_errno!(e, "Failed to parse plugin paths from {source}"))?;
            self.plugins = self.resolve_paths(&v, source, "plugins")?;
        }
        Ok(())
    }

    pub fn set_initrds(&mut self, strv: &[String]) -> Result {
        if self.initrds.is_empty() {
            self.initrds = self.resolve_paths(strv, "command line", "initrds")?;
        }
        Ok(())
    }

    fn set_entry_name_format(&mut self, s: Option<String>, source: &str) {
        let name = "ENTRY_NAME_FORMAT";
        context_set_string(&mut self.entry_name_format, s, source, name);
    }

    fn resolve_entry_name(&mut self) -> Result {
        if self.entry_name.is_some() {
            return Ok(());
        }
        let format = self.entry_name_format();
        let version = self.version.as_deref().unwrap_or("KERNEL_VERSION");
        let table = [
            Specifier::new('e', specifier_string, self.entry_token.token.as_deref()),
            Specifier {
                specifier: 'm',
                lookup: specifier_id128,
                data: SpecifierData::Id128(self.machine_id),
            },
            Specifier::new('v', specifier_string, version),
            Specifier::plain('a', specifier_architecture),
            Specifier::plain('A', specifier_os_image_version),
            Specifier::plain('B', specifier_os_build_id),
            Specifier::plain('H', specifier_hostname),
            Specifier::plain('l', specifier_short_hostname),
            Specifier::plain('q', specifier_pretty_hostname),
            Specifier::plain('M', specifier_os_image_id),
            Specifier::plain('o', specifier_os_id),
            Specifier::plain('w', specifier_os_version_id),
            Specifier::plain('W', specifier_os_variant_id),
        ];
        let max = NAME_MAX - ENTRY_NAME_SUFFIX_MAX;
        let resolved = specifier_printf(format, max, &table, self.root(), &())
            .map_err(|e| log_error_errno!(e, "Failed to expand entry name format '{format}'"))?;
        if resolved.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Entry name format '{format}' resolved to empty string."
            ));
        }
        if !filename_is_valid(&resolved) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Entry name format '{format}' resolved to invalid filename: {resolved}"
            ));
        }
        log_debug!("Using entry name: {resolved}");
        self.entry_name = Some(resolved);
        Ok(())
    }

    /// What is wrong with a variable has been logged, and does not matter further.
    fn load_environment(&mut self) {
        let source = "environment";
        self.set_machine_id(getenv("MACHINE_ID"), source);
        self.set_boot_root(getenv("BOOT_ROOT"), source);
        self.set_conf_root(getenv("KERNEL_INSTALL_CONF_ROOT"), source);
        let _ = self.set_plugins(getenv("KERNEL_INSTALL_PLUGINS").as_deref(), source);
        self.set_entry_name_format(getenv("KERNEL_INSTALL_ENTRY_NAME_FORMAT"), source);
    }

    fn load_install_conf(&mut self) -> Result {
        let conf = match &self.conf_root {
            Some(conf_root) => load_kernel_install_conf_at(None, Some(XAT_FDROOT), Some(conf_root)),
            None => load_kernel_install_conf_at(self.root(), Some(self.rfd()), None),
        }?;
        let Some(conf) = conf else {
            return Ok(());
        };
        let source = "config";
        self.set_machine_id(conf.machine_id, source);
        self.set_boot_root(conf.boot_root, source);
        self.set_layout(conf.layout, source);
        context_set_string(
            &mut self.initrd_generator,
            conf.initrd_generator,
            source,
            "INITRD_GENERATOR",
        );
        context_set_string(
            &mut self.uki_generator,
            conf.uki_generator,
            source,
            "UKI_GENERATOR",
        );
        self.set_entry_name_format(conf.entry_name_format, source);
        log_debug!("Loaded config.");
        Ok(())
    }

    /// An explicit machine ID for our purpose only, for compatibility.
    fn load_machine_info(&mut self) -> Result {
        let path = "/etc/machine-info";
        if self.machine_id != Id128::NULL && self.layout.is_some() {
            return Ok(());
        }
        // For tests, that must not depend on the host's.
        match getenv_bool("KERNEL_INSTALL_READ_MACHINE_INFO") {
            Ok(false) => {
                log_debug!("Skipping reading of /etc/machine-info.");
                return Ok(());
            }
            Ok(true) | Err(Errno::ENXIO) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read $KERNEL_INSTALL_READ_MACHINE_INFO, assuming yes"
                );
            }
        }
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
        let fd = match chase_and_openat(self.rfd(), self.rfd(), path, ChaseFlags::empty(), flags) {
            Err(Errno::ENOENT) => return Ok(()),
            r => r.map_err(|e| log_error_errno!(e, "Failed to chase {path}"))?,
        };
        log_debug!("Loading {path}…");
        let keys = ["KERNEL_INSTALL_MACHINE_ID", "KERNEL_INSTALL_LAYOUT"];
        let [machine_id, layout] = parse_env_file_fd(fd.as_fd(), path, keys)
            .map_err(|e| log_error_errno!(e, "Failed to parse '{path}'"))?;
        self.set_machine_id(machine_id, path);
        self.set_layout(layout, path);
        Ok(())
    }

    fn ensure_machine_id(&mut self) -> Result {
        if self.machine_id != Id128::NULL {
            return Ok(());
        }
        match id128_get_machine_at(self.rfd()) {
            Ok(id) => {
                self.machine_id = id;
                log_debug!("MACHINE_ID={id} set via /etc/machine-id.");
                return Ok(());
            }
            Err(e) if errno_is_machine_id_unset(e) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to load machine ID from /etc/machine-id"
                ));
            }
        }
        self.machine_id = sd_id128_randomize();
        self.machine_id_is_random = true;
        log_debug!("New machine ID '{}' generated.", self.machine_id);
        Ok(())
    }

    fn acquire_partition(
        &mut self,
        found: Result<BootPartition>,
        messages: [&str; 2],
        what: &str,
    ) -> Result<bool> {
        match found {
            Ok(p) => {
                log_debug!("Using {what} at {} as $BOOT_ROOT.", p.path);
                self.boot_root = Some(p.path);
                Ok(true)
            }
            Err(Errno::ENOKEY) => {
                log_debug!("{}", messages[0]);
                Ok(false)
            }
            Err(Errno::EACCES) if !geteuid().is_root() => {
                Err(log_error_errno!(Errno::EACCES, "{}", messages[1]))
            }
            Err(e) => Err(e),
        }
    }

    fn ensure_boot_root(&mut self) -> Result {
        if self.boot_root.is_some() {
            return Ok(());
        }
        let r = find_xbootldr_and_warn_at(self.rfd(), self.args.xbootldr_path.as_deref(), None);
        let messages = [
            "Couldn't find an XBOOTLDR partition.",
            "Failed to determine XBOOTLDR partition",
        ];
        if self.acquire_partition(r, messages, "XBOOTLDR partition")? {
            return Ok(());
        }
        let r = find_esp_and_warn_at(self.rfd(), self.args.esp_path.as_deref(), None);
        let messages = [
            "Couldn't find EFI system partition, ignoring.",
            "Failed to determine EFI system partition",
        ];
        if self.acquire_partition(r, messages, "EFI System Partition")? {
            return Ok(());
        }

        let mut boot = "/boot".to_owned();
        if self.rfd.is_some() {
            boot = chaseat(self.rfd(), self.rfd(), &boot, ChaseFlags::empty())
                .map_err(|e| log_error_errno!(e, "Failed to chase '/boot/'"))?
                .path;
        }
        log_debug!(
            "KERNEL_INSTALL_BOOT_ROOT autodetection yielded no candidates, using \"{boot}\"."
        );
        self.boot_root = Some(boot);
        Ok(())
    }

    /// The name of the directory on the boot partition, and the start of the names of entries. Usually the machine ID.
    fn ensure_entry_token(&mut self) -> Result {
        let rfd = self.rfd.as_ref().map_or(XAT_FDROOT, |fd| fd.as_fd());
        boot_entry_token_ensure_at(
            rfd,
            self.conf_root.as_deref(),
            self.machine_id,
            self.machine_id_is_random,
            &mut self.entry_token,
        )?;
        log_debug!("Using entry token: {}", self.token());
        Ok(())
    }

    fn load_plugins(&mut self) -> Result {
        if self.plugins.is_empty() {
            self.plugins = conf_files_list_strv_at(
                Some(".install"),
                self.rfd(),
                ConfFilesFlags::EXECUTABLE
                    | ConfFilesFlags::REGULAR
                    | ConfFilesFlags::FILTER_MASKED
                    | ConfFilesFlags::WARN,
                &["/etc/kernel/install.d", "/usr/lib/kernel/install.d"],
            )
            .map_err(|e| log_error_errno!(e, "Failed to find plugins"))?;
        }
        Ok(())
    }

    fn setup(&mut self) -> Result {
        self.open_root()?;
        self.load_environment();
        self.load_install_conf()?;
        self.load_machine_info()?;
        self.ensure_machine_id()?;
        self.ensure_boot_root()?;
        self.ensure_entry_token()?;
        self.load_plugins()
    }

    fn inspect_kernel(&mut self) -> Result {
        if let Some(kernel) = &self.kernel {
            self.kernel_image_type = inspect_kernel(self.rfd(), kernel)
                .map_err(|e| log_error_errno!(e, "Failed to inspect kernel image '{kernel}'"))?
                .kind;
        }
        Ok(())
    }

    /// If the administrator did not configure a layout, what is on the boot partition tells which one it is.
    fn ensure_layout(&mut self) -> Result {
        if self.layout.as_ref().is_some_and(|l| *l != Layout::Auto) {
            return Ok(());
        }
        if self.kernel_image_type == KernelImageType::Uki {
            self.layout = Some(Layout::Uki);
            log_debug!(
                "Kernel image type is {}, using layout={}.",
                self.kernel_image_type,
                self.layout_name()
            );
            return Ok(());
        }

        let srel_path = path_join(&[self.boot_root(), "loader/entries.srel"]);
        let regular = ChaseFlags::MUST_BE_REGULAR;
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
        match chase_and_openat(self.rfd(), self.rfd(), &srel_path, regular, flags) {
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to open '{srel_path}'")),
            Ok(fd) => {
                let srel = read_line(&mut BufReader::new(std::fs::File::from(fd)), LONG_LINE_MAX)
                    .map_err(|e| log_error_errno!(e, "Failed to read {srel_path}"))?
                    .unwrap_or_default();
                // Either the boot loader implements the specification of Type #1 entries, or something else owns the
                // directory, from which we better stay away.
                self.layout = Some(if srel == "type1" {
                    Layout::Bls
                } else {
                    Layout::Other(None)
                });
                log_debug!(
                    "{srel_path} with '{srel}' found, using layout={}.",
                    self.layout_name()
                );
                return Ok(());
            }
        }

        let entry_token_path = path_join(&[self.boot_root(), self.token()]);
        let directory = ChaseFlags::MUST_BE_DIRECTORY;
        match chaseat(self.rfd(), self.rfd(), &entry_token_path, directory) {
            Ok(_) => {
                self.layout = Some(Layout::Bls);
                log_debug!(
                    "{entry_token_path} exists, using layout={}.",
                    self.layout_name()
                );
            }
            Err(Errno::ENOENT | Errno::ENOTDIR) => {
                self.layout = Some(Layout::Other(None));
                log_debug!(
                    "Entry-token directory {entry_token_path} not found, using layout={}.",
                    self.layout_name()
                );
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to check if '{entry_token_path}' exists and is a directory"
                ));
            }
        }
        Ok(())
    }

    fn set_up_staging_area(&mut self) -> Result {
        if self.staging_area.is_some() {
            return Ok(());
        }
        let d = var_tmp_dir()
            .map_err(|e| log_error_errno!(e, "Failed to determine temporary directory location"))?;
        let template = path_join(&[&d, "kernel-install.staging.XXXXXX"]);
        let created = self.action != Action::Inspect;
        let path = if created {
            mkdtemp_malloc(Some(&template))
                .map_err(|e| log_error_errno!(e, "Failed to create staging area"))?
        } else {
            template
        };
        self.staging_area = Some(StagingArea { path, created });
        Ok(())
    }

    fn build_entry_dir(&mut self) {
        if self.entry_dir.is_none() {
            let version = self.version.as_deref().unwrap_or("KERNEL_VERSION");
            let entry_dir = path_join(&[self.boot_root(), self.token(), version]);
            log_debug!("Using ENTRY_DIR={entry_dir}");
            self.entry_dir = Some(entry_dir);
        }
    }

    /// The directory tells plugins whether to follow the boot loader specification.
    fn should_make_entry_dir(&self) -> bool {
        self.args
            .make_entry_directory
            .unwrap_or(self.layout == Some(Layout::Bls))
    }

    fn entry_dir(&self) -> &str {
        self.entry_dir.as_deref().unwrap_or_default()
    }

    fn make_entry_dir(&self) -> Result {
        if self.action != Action::Add || !self.should_make_entry_dir() {
            return Ok(());
        }
        let entry_dir = self.entry_dir();
        log_debug!("mkdir -p {entry_dir}");
        let flags = OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_DIRECTORY | OFlag::O_PATH;
        let mkdir = ChaseFlags::MKDIR_0755;
        chase_and_openat(self.rfd(), self.rfd(), entry_dir, mkdir, flags)
            .map(drop)
            .map_err(|e| log_error_errno!(e, "Failed to make directory '{entry_dir}'"))
    }

    fn remove_entry_dir(&self) -> Result {
        if self.action != Action::Remove || !self.should_make_entry_dir() {
            return Ok(());
        }
        let entry_dir = self.entry_dir();
        log_debug!("rm -rf {entry_dir}");
        let flags = ChaseFlags::MUST_BE_DIRECTORY;
        let chased = match chaseat(self.rfd(), self.rfd(), entry_dir, flags) {
            Err(Errno::ENOTDIR | Errno::ENOENT) => return Ok(()),
            r => r.map_err(|e| {
                log_debug_errno!(e, "Failed to chase and open {entry_dir}, ignoring")
            })?,
        };
        let p = chased.path.clone();
        let fd = chased
            .into_fd()
            .and_then(|fd| {
                sd_basic::fd_util::fd_reopen(fd.as_fd(), OFlag::O_CLOEXEC | OFlag::O_DIRECTORY)
            })
            .map_err(|e| log_debug_errno!(e, "Failed to chase and open {entry_dir}, ignoring"))?;
        let st = fstat(&fd).map_err(|e| log_debug_errno!(e, "Failed to stat {p}"))?;
        let flags = RemoveFlags::PHYSICAL | RemoveFlags::MISSING_OK | RemoveFlags::CHMOD;
        if let Err(e) = rm_rf_children(fd, flags, Some(&st)) {
            log_debug_errno!(e, "Failed to remove children of {p}, ignoring");
        }
        if let Err(e) = unlinkat(self.rfd(), p.as_str(), UnlinkatFlags::RemoveDir) {
            log_debug_errno!(e, "Failed to remove {p}, ignoring");
        }
        Ok(())
    }

    fn build_arguments(&mut self) {
        if !self.argv.is_empty() {
            return;
        }
        let verb = match self.action {
            Action::Add => "add",
            Action::Remove => "remove",
            Action::Inspect => "add|remove",
        };
        // The first is replaced by the path of the plugin.
        let mut a = vec![
            "dummy-arg".to_owned(),
            verb.to_owned(),
            self.version.as_deref().unwrap_or("KERNEL_VERSION").into(),
            self.entry_dir().to_owned(),
        ];
        match self.action {
            Action::Add => {
                a.extend(self.kernel.clone());
                a.extend(self.initrds.iter().cloned());
            }
            Action::Remove => {}
            Action::Inspect => {
                a.push(self.kernel.as_deref().unwrap_or("[KERNEL_IMAGE]").into());
                a.push("[INITRD...]".into());
            }
        }
        self.argv = a;
    }

    fn build_environment(&mut self) -> Result {
        if !self.envp.is_empty() {
            return Ok(());
        }
        self.resolve_entry_name()?;
        let machine_id = self.machine_id.to_string();
        let staging_area = self.staging_area.as_ref().map(|s| s.path.as_str());
        let env = [
            ("LC_COLLATE", Some(SYSTEMD_DEFAULT_LOCALE)),
            ("KERNEL_INSTALL_VERBOSE", Some(one_zero(self.args.verbose))),
            (
                "KERNEL_INSTALL_IMAGE_TYPE",
                Some(self.kernel_image_type.as_str()),
            ),
            ("KERNEL_INSTALL_MACHINE_ID", Some(machine_id.as_str())),
            (
                "KERNEL_INSTALL_ENTRY_TOKEN",
                self.entry_token.token.as_deref(),
            ),
            ("KERNEL_INSTALL_BOOT_ROOT", self.boot_root.as_deref()),
            ("KERNEL_INSTALL_LAYOUT", Some(self.layout_name())),
            (
                "KERNEL_INSTALL_INITRD_GENERATOR",
                Some(self.initrd_generator.as_deref().unwrap_or_default()),
            ),
            (
                "KERNEL_INSTALL_UKI_GENERATOR",
                Some(self.uki_generator.as_deref().unwrap_or_default()),
            ),
            (
                "KERNEL_INSTALL_BOOT_ENTRY_TYPE",
                self.args.boot_entry_type.map(BootEntryType::as_str),
            ),
            ("KERNEL_INSTALL_STAGING_AREA", staging_area),
            ("KERNEL_INSTALL_ENTRY_NAME", self.entry_name.as_deref()),
        ];
        // Without a value a variable is not set at all.
        self.envp = env
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| format!("{k}={v}")))
            .collect();
        Ok(())
    }

    pub fn prepare_execution(&mut self) -> Result {
        self.inspect_kernel()?;
        self.ensure_layout()?;
        self.set_up_staging_area()?;
        self.build_entry_dir();
        self.build_arguments();
        self.build_environment()
    }

    /// 0, or the exit status of the plugin that failed.
    pub fn execute(&self) -> Result<i32> {
        self.make_entry_dir()?;

        let list = |l: &[String]| {
            l.iter()
                .map(|s| format!("\n  {s}"))
                .collect::<Vec<_>>()
                .concat()
        };
        log_debug!("Using plugins: {}", list(&self.plugins));
        log_debug!("Plugin environment: {}", list(&self.envp));
        log_debug!(
            "Plugin arguments: {}",
            strv_join(self.argv.get(1..).unwrap_or_default(), " ")
        );

        let ret = execute_strv(
            "plugins",
            &self.plugins,
            None,
            USEC_INFINITY,
            None,
            &self.argv,
            &self.envp,
            ExecDirFlags::SKIP_REMAINING,
        );
        self.remove_entry_dir()?;
        ret
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        assert_eq!(Layout::parse("").as_str(), "auto");
        assert_eq!(Layout::parse("uki").as_str(), "uki");
        assert_eq!(Layout::parse("other").as_str(), "other");
        assert_eq!(Layout::parse("grub").as_str(), "grub");
        assert!(Layout::parse("grub") == Layout::Other(Some("grub".into())));
    }
}
