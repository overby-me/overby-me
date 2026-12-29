//! User and group records, and how to look them up: what of `src/shared` is about users beyond
//! /etc/passwd.

// `dispatch_table!` recurses once per field, and a user record has almost 100.
#![recursion_limit = "256"]

#[macro_use(println)]
extern crate sd_basic;

pub mod group_record;
pub mod user_record;
pub mod user_record_nss;
pub mod user_record_show;
pub mod userdb;
pub mod userdb_dropin;

pub use group_record::GroupRecord;
pub use user_record::{
    UserDBMatch, UserDisposition, UserRecord, UserRecordLoadFlags, UserRecordMask, UserStorage,
};
pub use userdb::{
    UserDBFlags, UserDBIterator, groupdb_all, groupdb_by_gid, groupdb_by_name, membershipdb_all,
    membershipdb_by_group, membershipdb_by_group_strv, membershipdb_by_user, userdb_all,
    userdb_by_name, userdb_by_uid,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
