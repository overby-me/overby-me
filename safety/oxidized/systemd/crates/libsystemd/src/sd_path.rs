//! `sd-path.h`

use std::borrow::Cow;
use std::ffi::{c_char, c_int};

use sd_basic::path_util::path_to_bytes;
use sd_basic::sd_path::{self, SdPath};
use sd_basic::{Errno, Result};

use crate::ffi::{IntoC, assert_return, neg, path_text, strdup, strv};

/// By their numbers in the header, which are part of the interface. `SdPath` has another order.
const PATHS: &[SdPath] = &[
    SdPath::Temporary,
    SdPath::TemporaryLarge,
    SdPath::SystemBinaries,
    SdPath::SystemInclude,
    SdPath::SystemLibraryPrivate,
    SdPath::SystemLibraryArch,
    SdPath::SystemShared,
    SdPath::SystemConfigurationFactory,
    SdPath::SystemStateFactory,
    SdPath::SystemConfiguration,
    SdPath::SystemRuntime,
    SdPath::SystemRuntimeLogs,
    SdPath::SystemStatePrivate,
    SdPath::SystemStateLogs,
    SdPath::SystemStateCache,
    SdPath::SystemStateSpool,
    SdPath::SystemSearchConfiguration,
    SdPath::UserBinaries,
    SdPath::UserLibraryPrivate,
    SdPath::UserLibraryArch,
    SdPath::UserShared,
    SdPath::UserConfiguration,
    SdPath::UserRuntime,
    SdPath::UserStateCache,
    SdPath::User,
    SdPath::UserDocuments,
    SdPath::UserMusic,
    SdPath::UserPictures,
    SdPath::UserVideos,
    SdPath::UserDownload,
    SdPath::UserPublic,
    SdPath::UserTemplates,
    SdPath::UserDesktop,
    SdPath::SearchBinaries,
    SdPath::SearchBinariesDefault,
    SdPath::SearchLibraryPrivate,
    SdPath::SearchLibraryArch,
    SdPath::SearchShared,
    SdPath::SearchConfigurationFactory,
    SdPath::SearchStateFactory,
    SdPath::SearchConfiguration,
    SdPath::SystemdUtil,
    SdPath::SystemdSystemUnit,
    SdPath::SystemdSystemPreset,
    SdPath::SystemdSystemConf,
    SdPath::SystemdUserUnit,
    SdPath::SystemdUserPreset,
    SdPath::SystemdUserConf,
    SdPath::SystemdInitrdPreset,
    SdPath::SystemdSearchSystemUnit,
    SdPath::SystemdSearchUserUnit,
    SdPath::SystemdSystemGenerator,
    SdPath::SystemdUserGenerator,
    SdPath::SystemdSearchSystemGenerator,
    SdPath::SystemdSearchUserGenerator,
    SdPath::SystemdSleep,
    SdPath::SystemdShutdown,
    SdPath::Tmpfiles,
    SdPath::Sysusers,
    SdPath::Sysctl,
    SdPath::Binfmt,
    SdPath::ModulesLoad,
    SdPath::Catalog,
    SdPath::SystemdSearchNetwork,
    SdPath::SystemdSystemEnvironmentGenerator,
    SdPath::SystemdUserEnvironmentGenerator,
    SdPath::SystemdSearchSystemEnvironmentGenerator,
    SdPath::SystemdSearchUserEnvironmentGenerator,
    SdPath::UserStatePrivate,
    SdPath::SystemCredentialStore,
    SdPath::SystemSearchCredentialStore,
    SdPath::SystemCredentialStoreEncrypted,
    SdPath::SystemSearchCredentialStoreEncrypted,
    SdPath::UserCredentialStore,
    SdPath::UserSearchCredentialStore,
    SdPath::UserCredentialStoreEncrypted,
    SdPath::UserSearchCredentialStoreEncrypted,
    SdPath::UserProjects,
];

/// # Safety
///
/// `suffix` is NULL or a C string that outlives the result.
unsafe fn opt_path<'a>(suffix: *const c_char) -> Option<Cow<'a, str>> {
    // SAFETY: see above.
    (!suffix.is_null()).then(|| unsafe { path_text(suffix) })
}

/// C asks for the suffix only once it knows the type.
fn path(type_: u64) -> Result<SdPath> {
    let path = usize::try_from(type_).ok().and_then(|i| PATHS.get(i));
    path.copied().ok_or(Errno::EOPNOTSUPP)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_path_lookup(
    type_: u64,
    suffix: *const c_char,
    ret: *mut *mut c_char,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string or NULL, and a place for the result.
    unsafe {
        path(type_)
            .and_then(|path| sd_path::sd_path_lookup(path, opt_path(suffix).as_deref()))
            .and_then(|p| strdup(path_to_bytes(&p)))
            .map(|s| ret.write(s))
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_path_lookup_strv(
    type_: u64,
    suffix: *const c_char,
    ret: *mut *mut *mut c_char,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string or NULL, and a place for the result.
    unsafe {
        path(type_)
            .and_then(|path| sd_path::sd_path_lookup_strv(path, opt_path(suffix).as_deref()))
            .and_then(|l| strv(&l.iter().map(|p| path_to_bytes(p)).collect::<Vec<_>>()))
            .map(|l| ret.write(l))
            .into_c()
    }
}
