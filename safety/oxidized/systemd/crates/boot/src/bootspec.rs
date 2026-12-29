//! `src/fundamental/bootspec.c`

use crate::efi_string::CString16;

/// The fields of os-release(5) that name an image.
#[derive(Default)]
pub struct OsRelease {
    pub PRETTY_NAME: Option<CString16>,
    pub IMAGE_ID: Option<CString16>,
    pub NAME: Option<CString16>,
    pub ID: Option<CString16>,
    pub IMAGE_VERSION: Option<CString16>,
    pub VERSION: Option<CString16>,
    pub VERSION_ID: Option<CString16>,
    pub BUILD_ID: Option<CString16>,
}

/// The best title, version and sort key for a boot entry: precise before vague, for people before for machines. None if there is nothing to
/// show.
pub fn bootspec_pick_name_version_sort_key(
    os: &OsRelease,
) -> Option<(CString16, Option<CString16>, Option<CString16>)> {
    let name = [&os.PRETTY_NAME, &os.IMAGE_ID, &os.NAME, &os.ID];
    let version = [&os.IMAGE_VERSION, &os.VERSION, &os.VERSION_ID, &os.BUILD_ID];
    let first = |fields: &[&Option<CString16>]| fields.iter().find_map(|f| (*f).clone());
    Some((
        first(&name)?,
        first(&version),
        first(&[&os.IMAGE_ID, &os.ID]),
    ))
}
