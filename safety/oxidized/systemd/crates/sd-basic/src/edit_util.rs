//! `src/shared/edit-util.c`: lets the user edit configuration files, in temporary ones that only
//! replace the real ones if something is in them afterwards.

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fchmod};

use crate::copy::{CopyFlags, copy_file_atomic_at, copy_file_fd};
use crate::env_util::getenv;
use crate::errno::errno_of;
use crate::fd_util::AT_FDCWD;
use crate::fileio::{WriteStringFileFlags, read_full_file_string, write_string_file};
use crate::label_util::{label_ops_post, label_ops_pre};
use crate::mkdir::mkdir_parents_label;
use crate::path_util::{path_equal, path_extract_directory, path_in_set};
use crate::process_util::{ForkFlags, ForkResult, execvp_safe, pidref_safe_fork};
use crate::string_util::{WHITESPACE, skip_leading_chars, strstrip};
use crate::strv::strv_split;
use crate::tmpfile_util::fopen_temporary;
use crate::{Errno, Result};

pub const DROPIN_MARKER_START: &str =
    "### Anything between here and the comment below will become the contents of the drop-in file";
pub const DROPIN_MARKER_END: &str = "### Edits below this comment will be discarded";

struct EditFile {
    path: String,
    /// What to start from if there is no file yet, or always with `overwrite_with_origin`.
    original_path: Option<String>,
    /// Files to show as comments below the part to be edited.
    comment_paths: Option<Vec<String>>,
    temp: Option<String>,
    /// Where to put the cursor.
    line: u32,
}

/// Temporary files that are left are deleted when it is dropped.
#[derive(Default)]
pub struct EditFileContext {
    files: Vec<EditFile>,
    /// If set, only what is between the markers becomes the contents of the file. Files with comments
    /// need them.
    pub markers: Option<(&'static str, &'static str)>,
    /// Remove the directories of the files if they are empty in the end.
    pub remove_parent: bool,
    pub overwrite_with_origin: bool,
    /// Take the contents from standard input instead of starting an editor.
    pub read_from_stdin: bool,
}

impl Drop for EditFileContext {
    fn drop(&mut self) {
        for i in &self.files {
            if let Some(temp) = &i.temp {
                let _ = nix::unistd::unlink(temp.as_str());
            }
            if !self.remove_parent {
                continue;
            }
            match path_extract_directory(&i.path) {
                Ok(parent) => {
                    if let Err(e) = std::fs::remove_dir(&parent)
                        && !matches!(errno_of(&e), Errno::ENOENT | Errno::ENOTEMPTY)
                    {
                        log_debug_errno!(
                            e,
                            "Failed to remove parent directory '{parent}', ignoring"
                        );
                    }
                }
                Err(e) => {
                    log_debug_errno!(e, "Failed to extract directory from '{}', ignoring", i.path);
                }
            }
        }
    }
}

pub fn edit_files_contains(context: &EditFileContext, path: &str) -> bool {
    context.files.iter().any(|f| path_equal(&f.path, path))
}

/// Returns false if the file is there already.
pub fn edit_files_add(
    context: &mut EditFileContext,
    path: &str,
    original_path: Option<&str>,
    comment_paths: Option<&[String]>,
) -> bool {
    if edit_files_contains(context, path) {
        return false;
    }
    context.files.push(EditFile {
        path: path.into(),
        original_path: original_path.map(Into::into),
        comment_paths: comment_paths.map(Into::into),
        temp: None,
        line: 1,
    });
    true
}

impl EditFile {
    fn populate_temp_file(
        &mut self,
        f: &mut std::fs::File,
        filename: &str,
        markers: Option<(&str, &str)>,
        overwrite_with_origin: bool,
    ) -> Result {
        let has_target = Path::new(&self.path).exists();
        let original = self
            .original_path
            .as_deref()
            .filter(|p| Path::new(p).exists());
        let source = match original {
            Some(original) if !has_target || overwrite_with_origin => Some(original),
            _ if has_target => Some(self.path.as_str()),
            _ => None,
        };

        let Some(comment_paths) = &self.comment_paths else {
            return match source {
                Some(source) => copy_file_fd(source, f.as_fd(), CopyFlags::empty()).map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to copy file '{source}' to temporary file '{filename}'"
                    )
                }),
                None => Ok(()),
            };
        };

        let source_contents = match source {
            Some(source) => read_full_file_string(source)
                .map_err(|e| log_error_errno!(e, "Failed to read source file '{source}'"))?,
            None => String::new(),
        };
        let (marker_start, marker_end) = markers.ok_or(Errno::EINVAL)?;
        let mut text = format!(
            "### Editing {}\n{marker_start}\n\n{source_contents}",
            self.path
        );
        if !source_contents.ends_with('\n') {
            text.push('\n');
        }
        text += &format!("\n{marker_end}\n");

        let shown = [Some(self.path.as_str()), source];
        for path in comment_paths {
            // Not once more what is being edited.
            if path_in_set(path, &shown.into_iter().flatten().collect::<Vec<_>>()) {
                continue;
            }
            let comment = read_full_file_string(path)
                .map_err(|e| log_error_errno!(e, "Failed to read comment file '{path}'"))?;
            text += &format!("\n\n### {path}");
            if !comment.is_empty() {
                text += &format!("\n# {}", strstrip(&comment).replace('\n', "\n# "));
            }
        }
        self.line = 4;
        // As upstream's, the error shows when the file is flushed.
        f.write_all(text.as_bytes())
            .map_err(|e| log_error_errno!(e, "Failed to write to temporary file '{filename}'"))
    }

    fn create_temp_file(
        &mut self,
        contents: Option<&[u8]>,
        markers: Option<(&str, &str)>,
        overwrite_with_origin: bool,
    ) -> Result {
        if self.temp.is_some() {
            return Ok(());
        }
        let path = &self.path;
        mkdir_parents_label(path, 0o755)
            .map_err(|e| log_error_errno!(e, "Failed to create parent directories for '{path}'"))?;

        let created = label_ops_pre(AT_FDCWD, path, libc::S_IFREG).and_then(|()| {
            let r = fopen_temporary(path);
            label_ops_post(
                AT_FDCWD,
                r.as_ref().map_or(path, |(_, temp)| temp),
                r.is_ok(),
            )
            .and(r)
        });
        let (mut f, temp) = created
            .map_err(|e| log_error_errno!(e, "Failed to create temporary file for '{path}'"))?;
        self.temp = Some(temp.clone());

        fchmod(&f, Mode::from_bits_truncate(0o644))
            .map_err(|e| log_error_errno!(e, "Failed to change mode of temporary file '{temp}'"))?;

        match contents {
            Some(contents) => f.write_all(contents).map_err(|_e| {
                log_error!("Failed to write stdin data to temporary file '{temp}'.");
                Errno::EIO
            }),
            None => self.populate_temp_file(&mut f, &temp, markers, overwrite_with_origin),
        }
    }

    /// Returns false if nothing is left, i.e. the file is not to be changed.
    fn strip_temp_file(&self, markers: Option<(&str, &str)>) -> Result<bool> {
        let temp = self.temp.as_deref().ok_or(Errno::EINVAL)?;
        let old_contents = read_full_file_string(temp)
            .map_err(|e| log_error_errno!(e, "Failed to read temporary file '{temp}'"))?;

        let stripped = strip_to_markers(&old_contents, markers);
        if stripped.is_empty() {
            if markers.is_some() && has_modifications(&old_contents) {
                log_warning!(
                    "Found modifications outside of the staging area, which would be discarded."
                );
            }
            return Ok(false);
        }

        let new_contents = format!("{stripped}\n");
        if new_contents != old_contents {
            write_string_file(
                temp,
                &new_contents,
                WriteStringFileFlags::TRUNCATE | WriteStringFileFlags::AVOID_NEWLINE,
            )
            .map_err(|e| log_error_errno!(e, "Failed to strip temporary file '{temp}'"))?;
        }
        Ok(true)
    }

    fn install(&mut self, markers: Option<(&str, &str)>) -> Result<bool> {
        if !self.strip_temp_file(markers)? {
            return Ok(false);
        }
        let temp = self.temp.as_deref().ok_or(Errno::EINVAL)?;
        std::fs::rename(temp, &self.path).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to rename temporary file '{temp}' to target file '{}'",
                self.path
            )
        })?;
        self.temp = None;
        Ok(true)
    }

    /// `done` is the file that was installed first. The others are copies of it.
    fn install_stdin(&mut self, contents: &[u8], done: &mut Option<OwnedFd>) -> Result<bool> {
        if contents.is_empty() {
            return Ok(false);
        }
        let path = &self.path;
        if let Some(fd) = done {
            mkdir_parents_label(path, 0o755).map_err(|e| {
                log_error_errno!(e, "Failed to create parent directories for '{path}'")
            })?;
            let flags = CopyFlags::REPLACE | CopyFlags::MAC_CREATE;
            copy_file_atomic_at(fd.as_fd(), "", AT_FDCWD, path, 0o644, flags)
                .map_err(|e| log_error_errno!(e, "Failed to copy stdin contents to '{path}'"))?;
            return Ok(true);
        }

        self.create_temp_file(Some(contents), None, false)?;
        let temp = self.temp.as_deref().ok_or(Errno::EINVAL)?;
        let tfd = nix::fcntl::open(temp, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to pin temporary file '{temp}'"))?;
        if !self.install(None)? {
            return Ok(false);
        }
        *done = Some(tfd);
        Ok(true)
    }
}

/// What is between the markers, or everything that the user left of them.
fn strip_to_markers<'a>(contents: &'a str, markers: Option<(&str, &str)>) -> &'a str {
    let Some((start, end)) = markers else {
        return strstrip(contents);
    };
    let contents = contents
        .split_once(start)
        .map_or(contents, |(_, rest)| rest);
    strstrip(
        contents
            .split_once(end)
            .map_or(contents, |(before, _)| before),
    )
}

/// Whether there is a line that is not a comment.
fn has_modifications(contents: &str) -> bool {
    contents
        .split('\n')
        .map(|l| skip_leading_chars(l, WHITESPACE))
        .any(|l| !l.is_empty() && !l.starts_with('#'))
}

/// Only returns if there is no editor.
fn run_editor_child(context: &EditFileContext) -> Errno {
    let editor = ["SYSTEMD_EDITOR", "EDITOR", "VISUAL"]
        .iter()
        .find_map(|e| getenv(e).filter(|m| !m.is_empty()))
        .map_or_else(Vec::new, |m| strv_split(&m, Some(WHITESPACE)));

    let mut args = Vec::new();
    if let [file] = context.files.as_slice()
        && file.line > 1
    {
        args.push(format!("+{}", file.line));
    }
    args.extend(context.files.iter().filter_map(|f| f.temp.clone()));

    if let Some(name) = editor.first() {
        let e = execvp_safe(name, &[&editor[..], &args].concat());
        log_warning_errno!(
            e,
            "Specified editor '{name}' not available, trying fallbacks"
        );
    }

    for name in ["editor", "nano", "vim", "vi"] {
        match execvp_safe(name, &[&[name.to_owned()][..], &args].concat()) {
            Errno::ENOENT => {}
            e @ Errno::ENOTDIR => {
                crate::log_full_errno_field!(
                    crate::log::LOG_DEBUG,
                    e,
                    "Failed to execute '{name}': a path component is not a directory, skipping..."
                );
            }
            e => return log_error_errno!(e, "Failed to execute '{name}'"),
        }
    }

    log_error!(
        "Cannot edit files, no editor available. Please set either $SYSTEMD_EDITOR, $EDITOR or $VISUAL."
    );
    Errno::ENOENT
}

fn run_editor(context: &EditFileContext) -> Result {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::REOPEN_LOG
        | ForkFlags::LOG
        | ForkFlags::WAIT;
    if let ForkResult::Child(_) = pidref_safe_fork("(editor)", flags)? {
        run_editor_child(context);
        // SAFETY: ends the child without running what belongs to the parent.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
    Ok(())
}

pub fn do_edit_files_and_install(context: &mut EditFileContext) -> Result {
    if context.files.is_empty() {
        log_debug!("Got no files to edit.");
        return Err(Errno::ENOENT);
    }
    let markers = context.markers;

    if context.read_from_stdin {
        let mut data = Vec::new();
        std::io::stdin()
            .read_to_end(&mut data)
            .map_err(|e| log_error_errno!(e, "Failed to read stdin"))?;
        let mut done = None;
        for i in &mut context.files {
            if !i.install_stdin(&data, &mut done)? {
                log_notice!("Stripped stdin content is empty, not writing file.");
                return Ok(());
            }
            log_info!("Successfully installed edited file '{}'.", i.path);
        }
        return Ok(());
    }

    let overwrite_with_origin = context.overwrite_with_origin;
    for i in &mut context.files {
        i.create_temp_file(None, markers, overwrite_with_origin)?;
    }
    run_editor(context)?;
    for i in &mut context.files {
        if i.install(markers)? {
            log_info!("Successfully installed edited file '{}'.", i.path);
        } else {
            log_notice!(
                "{}: after editing, new contents are empty, not writing file.",
                i.path
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKERS: Option<(&str, &str)> = Some((DROPIN_MARKER_START, DROPIN_MARKER_END));

    #[test]
    fn markers() {
        let text = format!(
            "### Editing x\n{DROPIN_MARKER_START}\n\n[Unit]\nA=b\n\n{DROPIN_MARKER_END}\n\n# c\n"
        );
        assert_eq!(strip_to_markers(&text, MARKERS), "[Unit]\nA=b");
        assert_eq!(strip_to_markers("  a\nb \n", None), "a\nb");
        assert_eq!(strip_to_markers("foo\n", MARKERS), "foo");
        assert_eq!(
            strip_to_markers(
                &format!("{DROPIN_MARKER_START}\n\n{DROPIN_MARKER_END}\nfoo"),
                MARKERS
            ),
            ""
        );
    }

    #[test]
    fn modifications() {
        assert!(!has_modifications("# a\n\n  # b\n#c"));
        assert!(has_modifications("# a\n x\n"));
        assert!(!has_modifications(""));
    }

    #[test]
    fn edit() {
        let dir = crate::tmpfile_util::mkdtemp_malloc(Some("/tmp/test-edit-util-XXXXXX")).unwrap();
        let (a, b) = (format!("{dir}/a.d/override.conf"), format!("{dir}/vendor"));
        std::fs::write(&b, "[Unit]\nDescription=vendor\n").unwrap();

        let mut c = EditFileContext::default();
        (c.markers, c.remove_parent, c.overwrite_with_origin) = (MARKERS, true, true);
        assert!(edit_files_add(
            &mut c,
            &a,
            None,
            Some(std::slice::from_ref(&b))
        ));
        assert!(!edit_files_add(&mut c, &a, None, None));

        c.files[0].create_temp_file(None, MARKERS, true).unwrap();
        let temp = c.files[0].temp.clone().unwrap();
        let text = std::fs::read_to_string(&temp).unwrap();
        assert_eq!(
            text,
            format!(
                "### Editing {a}\n{DROPIN_MARKER_START}\n\n\n\n{DROPIN_MARKER_END}\n\n\n\
                 ### {b}\n# [Unit]\n# Description=vendor"
            )
        );
        assert!(!c.files[0].install(MARKERS).unwrap());

        std::fs::write(
            &temp,
            text.replacen("\n\n\n\n", "\n\n[Unit]\nDescription=mine\n\n", 1),
        )
        .unwrap();
        assert!(c.files[0].install(MARKERS).unwrap());
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "[Unit]\nDescription=mine\n"
        );

        drop(c);
        assert!(!Path::new(&temp).exists());
        assert!(Path::new(&a).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
