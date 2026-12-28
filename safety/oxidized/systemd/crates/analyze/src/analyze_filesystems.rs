//! `src/analyze/analyze-filesystems.c`

use std::collections::BTreeSet;
use std::io::Write;

use sd_basic::ansi_color::{ansi_grey, ansi_highlight, ansi_normal, ansi_underline};
use sd_basic::fileio::read_full_file;
use sd_basic::filesystems::{
    FILESYSTEM_SETS, FilesystemGroup, FilesystemSet, filesystem_set, filesystem_set_find,
    fs_type_from_string, fs_type_to_string,
};
use sd_basic::string_util::WHITESPACE;
use sd_basic::{Errno, Result, log_debug, log_notice_errno};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;

use crate::analyze::Args;

fn load_available_kernel_filesystems() -> Result<BTreeSet<String>> {
    let t = read_full_file("/proc/filesystems")?;
    let t = String::from_utf8_lossy(&t);
    Ok(t.lines()
        .filter_map(|line| line.find('\t').map(|i| &line[i..]))
        .map(|p| p.trim_start_matches(|c| WHITESPACE.contains(c)).to_string())
        .collect())
}

/// The names in the set, without those of other sets.
fn members(set: &FilesystemSet) -> impl Iterator<Item = &'static str> {
    set.value.iter().copied().filter(|f| !f.starts_with('@'))
}

fn filesystem_set_remove(s: &mut BTreeSet<String>, set: &FilesystemSet) {
    for filesystem in members(set) {
        s.remove(filesystem);
    }
}

fn dump_filesystem_set(set: &FilesystemSet) {
    println!(
        "{}{}{}\n    # {}",
        ansi_highlight(),
        set.name,
        ansi_normal(),
        set.help
    );

    for filesystem in set.value {
        if filesystem.starts_with('@') {
            println!("    {}{filesystem}{}", ansi_underline(), ansi_normal());
            continue;
        }
        print!("    {filesystem}");
        let magic = fs_type_from_string(filesystem).unwrap_or_default();
        for (i, m) in magic.iter().enumerate() {
            if i == 0 {
                print!(" {}(magic: ", ansi_grey());
            } else {
                print!(", ");
            }
            print!("{m:#x}");
            if let Some(primary) = fs_type_to_string(*m).filter(|p| p != filesystem) {
                print!("[{primary}]");
            }
            if i + 1 == magic.len() {
                print!("){}", ansi_normal());
            }
        }
        println!();
    }
}

fn show_ungrouped(known: &BTreeSet<String>) {
    println!(
        "\n# {}Ungrouped filesystems{} (known but not included in any of the groups except @known):",
        ansi_highlight(),
        ansi_normal()
    );
    for filesystem in known {
        let is_primary = fs_type_from_string(filesystem)
            .unwrap_or_default()
            .iter()
            .any(|m| fs_type_to_string(*m) == Some(filesystem));
        if is_primary {
            println!("#   {filesystem}");
        } else {
            log_debug!(
                "Skipping ungrouped file system '{filesystem}', because it's an alias for another one."
            );
        }
    }
}

fn show_unlisted(kernel: Result<BTreeSet<String>>) {
    match kernel {
        Err(e) => {
            println!();
            let _ = sd_basic::stdio::stdout().flush();
            log_notice_errno!(
                e,
                "# Not showing unlisted filesystems, couldn't retrieve kernel filesystem list"
            );
        }
        Ok(kernel) if !kernel.is_empty() => {
            println!(
                "\n# {}Unlisted filesystems{} (available to the local kernel, but not included in any of the groups listed above):",
                ansi_highlight(),
                ansi_normal()
            );
            for filesystem in kernel {
                println!("#   {filesystem}");
            }
        }
        Ok(_) => {}
    }
}

pub fn verb_filesystems(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    if argv.len() > 1 {
        for (i, name) in argv.iter().enumerate().skip(1) {
            if i > 1 {
                println!();
            }
            let Some(set) = filesystem_set_find(name) else {
                // The error has to come after the output.
                let _ = sd_basic::stdio::stdout().flush();
                return Err(log_error_synthetic!(
                    Errno::ENOENT,
                    "Filesystem set \"{name}\" not found."
                ));
            };
            dump_filesystem_set(set);
        }
        return Ok(0);
    }

    let all = filesystem_set(FilesystemGroup::Known);
    let mut known: BTreeSet<String> = all.value.iter().map(ToString::to_string).collect();
    let mut kernel = load_available_kernel_filesystems();
    for (i, set) in FILESYSTEM_SETS.iter().enumerate() {
        if i > 0 {
            println!();
        }
        dump_filesystem_set(set);
        if let Ok(kernel) = &mut kernel {
            filesystem_set_remove(kernel, set);
        }
        if set.name != all.name {
            filesystem_set_remove(&mut known, set);
        }
    }

    if args.quiet {
        return Ok(0);
    }
    if !known.is_empty() {
        show_ungrouped(&known);
    }
    show_unlisted(kernel);
    Ok(0)
}
