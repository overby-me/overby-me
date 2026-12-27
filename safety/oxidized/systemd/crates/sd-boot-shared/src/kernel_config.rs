//! `src/shared/kernel-config.c`: install.conf of kernel-install(8).

use std::os::fd::BorrowedFd;

use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigParserCallback, ConfigTableItem, config_item_table_lookup,
    config_parse_many_full, config_parse_standard_file_with_dropins_full, config_parse_string,
};
use sd_basic::path_util::path_join;
use sd_basic::{Errno, Result};

#[derive(Clone, Debug, Default)]
pub struct KernelInstallConf {
    pub machine_id: Option<String>,
    pub boot_root: Option<String>,
    pub layout: Option<String>,
    pub initrd_generator: Option<String>,
    pub uki_generator: Option<String>,
    pub entry_name_format: Option<String>,
}

const fn item(
    lvalue: &'static str,
    parse: ConfigParserCallback<KernelInstallConf>,
) -> ConfigTableItem<KernelInstallConf> {
    ConfigTableItem {
        section: None,
        lvalue,
        parse,
        ltype: 0,
    }
}

const ITEMS: &[ConfigTableItem<KernelInstallConf>] = &[
    item("MACHINE_ID", |c, d| {
        config_parse_string(c, &mut d.machine_id)
    }),
    item("BOOT_ROOT", |c, d| config_parse_string(c, &mut d.boot_root)),
    item("layout", |c, d| config_parse_string(c, &mut d.layout)),
    item("initrd_generator", |c, d| {
        config_parse_string(c, &mut d.initrd_generator)
    }),
    item("uki_generator", |c, d| {
        config_parse_string(c, &mut d.uki_generator)
    }),
    item("entry_name_format", |c, d| {
        config_parse_string(c, &mut d.entry_name_format)
    }),
];

/// `None` if there is no such file. With `conf_root`, which `$KERNEL_INSTALL_CONF_ROOT` sets, only that directory is
/// looked at.
pub fn load_kernel_install_conf_at(
    root: Option<&str>,
    root_fd: Option<BorrowedFd<'_>>,
    conf_root: Option<&str>,
) -> Result<Option<KernelInstallConf>> {
    let lookup = config_item_table_lookup(ITEMS);
    let mut conf = KernelInstallConf::default();
    let r = match conf_root {
        Some(conf_root) => config_parse_many_full(
            &[path_join(&[conf_root, "install.conf"])],
            &[conf_root],
            "install.conf.d",
            root,
            root_fd,
            None,
            &lookup,
            ConfigParseFlags::WARN,
            &mut conf,
        ),
        None => config_parse_standard_file_with_dropins_full(
            root,
            root_fd,
            "kernel/install.conf",
            None,
            &lookup,
            ConfigParseFlags::WARN,
            &mut conf,
        ),
    };
    match r {
        Err(Errno::ENOENT) => Ok(None),
        r => r.map(|_| Some(conf)),
    }
}
