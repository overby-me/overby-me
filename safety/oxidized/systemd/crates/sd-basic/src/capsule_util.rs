//! `src/basic/capsule-util.c`

use crate::path_util::filename_is_valid;
use crate::user_util::{ValidUserFlags, valid_user_group_name};

pub fn capsule_name_is_valid(name: &str) -> bool {
    filename_is_valid(name) && valid_user_group_name(&format!("c-{name}"), ValidUserFlags::empty())
}
