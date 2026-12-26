//! Replacing `%x` in strings.

use crate::architecture::uname_architecture;
use crate::chase::{ChaseFlags, chase};
use crate::errno::{Errno, Result};
use crate::fs_util::{tmp_dir, var_tmp_dir};
use crate::hostname_setup::{gethostname_malloc, gethostname_short_malloc};
use crate::hostname_util::get_pretty_hostname;
use crate::id128::{Id128, id128_get_boot, id128_get_machine};
use crate::os_util::parse_os_release;
use crate::path_util::path_extract_directory;
use crate::runtime_scope::RuntimeScope;
use crate::user_util::{get_home_dir, get_shell, gid_to_name, uid_to_name};

/// What a specifier stands for, or what its function needs to know to find that out.
#[derive(Clone, Copy, Debug, Default)]
pub enum SpecifierData<'a> {
    #[default]
    None,
    Str(Option<&'a str>),
    Id128(Id128),
    U64(u64),
    Scope(RuntimeScope),
}

impl<'a> From<&'a str> for SpecifierData<'a> {
    fn from(s: &'a str) -> Self {
        Self::Str(Some(s))
    }
}

impl<'a> From<Option<&'a str>> for SpecifierData<'a> {
    fn from(s: Option<&'a str>) -> Self {
        Self::Str(s)
    }
}

/// Takes the specifier, its data, the root directory and the user data. `None` is replaced by
/// nothing.
pub type SpecifierCallback<U> =
    fn(char, SpecifierData<'_>, Option<&str>, &U) -> Result<Option<String>>;

pub struct Specifier<'a, U: ?Sized = ()> {
    pub specifier: char,
    pub lookup: SpecifierCallback<U>,
    pub data: SpecifierData<'a>,
}

impl<'a, U: ?Sized> Specifier<'a, U> {
    pub fn new(
        specifier: char,
        lookup: SpecifierCallback<U>,
        data: impl Into<SpecifierData<'a>>,
    ) -> Self {
        Self {
            specifier,
            lookup,
            data: data.into(),
        }
    }

    /// Without data.
    pub const fn plain(specifier: char, lookup: SpecifierCallback<U>) -> Self {
        Self {
            specifier,
            lookup,
            data: SpecifierData::None,
        }
    }
}

impl<U: ?Sized> Clone for Specifier<'_, U> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<U: ?Sized> Copy for Specifier<'_, U> {}

/// `EBADSLT` for a letter or digit that is not in the table, `ENAMETOOLONG` if the result has more
/// than `max_length` bytes. The first match in the table counts.
pub fn specifier_printf<U: ?Sized>(
    text: &str,
    max_length: usize,
    table: &[Specifier<'_, U>],
    root: Option<&str>,
    userdata: &U,
) -> Result<String> {
    let mut result = String::with_capacity(text.len());
    let mut percent = false;
    for f in text.chars() {
        if percent {
            percent = false;
            if f == '%' {
                result.push('%');
            } else if let Some(i) = table.iter().find(|i| i.specifier == f) {
                result.push_str(&(i.lookup)(f, i.data, root, userdata)?.unwrap_or_default());
            } else if f.is_ascii_alphanumeric() {
                return Err(Errno::EBADSLT);
            } else {
                result.extend(['%', f]);
            }
        } else if f == '%' {
            percent = true;
        } else {
            result.push(f);
        }
        if result.len() > max_length {
            return Err(Errno::ENAMETOOLONG);
        }
    }
    if percent {
        result.push('%');
        if result.len() > max_length {
            return Err(Errno::ENAMETOOLONG);
        }
    }
    Ok(result)
}

macro_rules! callbacks {
    ($($(#[$meta:meta])* $name:ident($data:pat, $root:pat) $body:block)*) => {
        $($(#[$meta])*
        pub fn $name<U: ?Sized>(_: char, $data: SpecifierData<'_>, $root: Option<&str>, _: &U) -> Result<Option<String>> $body)*
    };
}

fn string(data: SpecifierData<'_>) -> Option<&str> {
    match data {
        SpecifierData::Str(s) => s,
        _ => None,
    }
}

fn real_path(data: SpecifierData<'_>, root: Option<&str>) -> Result<String> {
    let path = string(data).ok_or(Errno::ENOENT)?;
    Ok(chase(path, root, ChaseFlags::empty())?.path)
}

/// Not even an empty value if the file is missing, since something is seriously wrong then.
fn os_release_field(root: Option<&str>, id: &str) -> Result<Option<String>> {
    match parse_os_release(root, [id]) {
        Ok([v]) => Ok(v),
        Err(Errno::ENOENT) => Err(Errno::EUNATCH),
        Err(e) => Err(e),
    }
}

/// `own` is the user or group of the process, which counts for the user scope only.
fn id_of_scope(data: SpecifierData<'_>, own: u32) -> Result<u32> {
    match data {
        SpecifierData::Scope(RuntimeScope::User) => Ok(own),
        SpecifierData::Scope(RuntimeScope::System) => Ok(0),
        _ => Err(Errno::EUNATCH),
    }
}

fn own_uid() -> u32 {
    nix::unistd::getuid().as_raw()
}

fn own_gid() -> u32 {
    nix::unistd::getgid().as_raw()
}

callbacks! {
    specifier_string(data, _) {
        Ok(string(data).filter(|s| !s.is_empty()).map(Into::into))
    }

    /// The path in `data` with symlinks resolved.
    specifier_real_path(data, root) {
        real_path(data, root).map(Some)
    }

    specifier_real_directory(data, root) {
        path_extract_directory(&real_path(data, root)?).map(Some)
    }

    specifier_id128(data, _) {
        match data {
            SpecifierData::Id128(id) => Ok(Some(id.to_string())),
            _ => Err(Errno::EINVAL),
        }
    }

    specifier_uuid(data, _) {
        match data {
            SpecifierData::Id128(id) => Ok(Some(id.to_uuid_string())),
            _ => Err(Errno::EINVAL),
        }
    }

    specifier_uint64(data, _) {
        match data {
            SpecifierData::U64(n) => Ok(Some(n.to_string())),
            _ => Err(Errno::EINVAL),
        }
    }

    specifier_machine_id(_, root) {
        match id128_get_machine(root) {
            Ok(id) => Ok(Some(id.to_string())),
            Err(Errno::ENOENT) => Err(Errno::EUNATCH),
            Err(e) => Err(e),
        }
    }

    specifier_boot_id(_, _) {
        Ok(Some(id128_get_boot()?.to_string()))
    }

    specifier_hostname(_, _) {
        Ok(Some(gethostname_malloc()))
    }

    specifier_short_hostname(_, _) {
        Ok(Some(gethostname_short_malloc()))
    }

    specifier_pretty_hostname(_, _) {
        Ok(Some(get_pretty_hostname().unwrap_or_else(|_| gethostname_short_malloc())))
    }

    specifier_kernel_release(_, _) {
        Ok(Some(nix::sys::utsname::uname()?.release().to_string_lossy().into_owned()))
    }

    specifier_architecture(_, _) {
        Ok(Some(uname_architecture().to_string()))
    }

    specifier_os_id(_, root) {
        os_release_field(root, "ID")
    }

    specifier_os_version_id(_, root) {
        os_release_field(root, "VERSION_ID")
    }

    specifier_os_build_id(_, root) {
        os_release_field(root, "BUILD_ID")
    }

    specifier_os_variant_id(_, root) {
        os_release_field(root, "VARIANT_ID")
    }

    specifier_os_image_id(_, root) {
        os_release_field(root, "IMAGE_ID")
    }

    specifier_os_image_version(_, root) {
        os_release_field(root, "IMAGE_VERSION")
    }

    specifier_group_name(data, _) {
        Ok(Some(gid_to_name(id_of_scope(data, own_gid())?)))
    }

    specifier_group_id(data, _) {
        Ok(Some(id_of_scope(data, own_gid())?.to_string()))
    }

    // For root the lookup of names does not involve NSS, which PID 1 must not use. $USER is not
    // looked at, to be consistent with the user ID.
    specifier_user_name(data, _) {
        Ok(Some(uid_to_name(id_of_scope(data, own_uid())?)))
    }

    specifier_user_id(data, _) {
        Ok(Some(id_of_scope(data, own_uid())?.to_string()))
    }

    specifier_user_home(_, _) {
        get_home_dir().map(Some)
    }

    specifier_user_shell(_, _) {
        get_shell().map(Some)
    }

    /// $TMPDIR and the like are honoured only without a root directory.
    specifier_tmp_dir(_, root) {
        Ok(Some(if root.is_some() { "/tmp".into() } else { tmp_dir()? }))
    }

    specifier_var_tmp_dir(_, root) {
        Ok(Some(if root.is_some() { "/var/tmp".into() } else { var_tmp_dir()? }))
    }
}

/// `COMMON_SYSTEM_SPECIFIERS`: %a architecture, %A OS image version, %b boot ID, %B OS build ID,
/// %H hostname, %l short hostname, %q pretty hostname, %m machine ID, %M OS image ID, %o OS ID,
/// %v kernel version, %w OS version ID, %W OS variant ID.
pub fn common_system_specifiers<U: ?Sized>() -> [Specifier<'static, U>; 13] {
    [
        Specifier::plain('a', specifier_architecture),
        Specifier::plain('A', specifier_os_image_version),
        Specifier::plain('b', specifier_boot_id),
        Specifier::plain('B', specifier_os_build_id),
        Specifier::plain('H', specifier_hostname),
        Specifier::plain('l', specifier_short_hostname),
        Specifier::plain('q', specifier_pretty_hostname),
        Specifier::plain('m', specifier_machine_id),
        Specifier::plain('M', specifier_os_image_id),
        Specifier::plain('o', specifier_os_id),
        Specifier::plain('v', specifier_kernel_release),
        Specifier::plain('w', specifier_os_version_id),
        Specifier::plain('W', specifier_os_variant_id),
    ]
}

/// `COMMON_CREDS_SPECIFIERS`: %g and %G are the name and ID of the group, %u and %U of the user.
pub fn common_creds_specifiers<U: ?Sized>(scope: RuntimeScope) -> [Specifier<'static, U>; 4] {
    let data = SpecifierData::Scope(scope);
    [
        Specifier {
            specifier: 'g',
            lookup: specifier_group_name,
            data,
        },
        Specifier {
            specifier: 'G',
            lookup: specifier_group_id,
            data,
        },
        Specifier {
            specifier: 'u',
            lookup: specifier_user_name,
            data,
        },
        Specifier {
            specifier: 'U',
            lookup: specifier_user_id,
            data,
        },
    ]
}

/// `COMMON_TMP_SPECIFIERS`: %T is the directory for temporary files, %V the one for large and
/// persistent ones.
pub fn common_tmp_specifiers<U: ?Sized>() -> [Specifier<'static, U>; 2] {
    [
        Specifier::plain('T', specifier_tmp_dir),
        Specifier::plain('V', specifier_var_tmp_dir),
    ]
}

pub fn system_and_tmp_specifier_table<U: ?Sized>() -> Vec<Specifier<'static, U>> {
    common_system_specifiers()
        .into_iter()
        .chain(common_tmp_specifiers())
        .collect()
}

pub fn specifier_escape(string: &str) -> String {
    string.replace('%', "%%")
}

pub fn specifier_escape_strv<T: AsRef<str>>(l: &[T]) -> Vec<String> {
    l.iter().map(|s| specifier_escape(s.as_ref())).collect()
}

#[cfg(test)]
#[path = "tests/specifier.rs"]
mod tests;
