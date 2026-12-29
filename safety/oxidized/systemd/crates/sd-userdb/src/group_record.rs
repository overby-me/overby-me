//! `src/shared/group-record.c`: records about groups as JSON objects, see docs/GROUP_RECORD.md.

use libc::gid_t;
use sd_basic::id128::Id128;
use sd_basic::uid_classification::{
    gid_is_container, gid_is_dynamic, gid_is_foreign, gid_is_system,
};
use sd_basic::user_util::{GID_INVALID, GID_NOBODY, NOBODY_GROUP_NAME, gid_is_valid};
use sd_basic::{Errno, Result};
use sd_varlink::dispatch_table;
use sd_varlink::json::{self, DispatchField, DispatchFlags, Value, VariantType};

use crate::user_record::{
    UserDBMatch, UserDisposition, UserRecordLoadFlags, UserRecordMask, dispatch_for_this_machine,
    dispatch_per_machine, json_dispatch_gecos, json_dispatch_realm, json_dispatch_user_disposition,
    json_dispatch_user_group_list, record_name_matches_alias_realm, refuse,
    user_group_record_mangle, user_name_fuzzy_match,
};

#[derive(Clone, Debug)]
pub struct GroupRecord {
    pub mask: UserRecordMask,
    /// Parts are missing since we may not see them.
    pub incomplete: bool,

    pub group_name: Option<String>,
    pub realm: Option<String>,
    /// NAME@REALM, if there is a realm.
    pub group_name_and_realm_auto: Option<String>,
    pub aliases: Vec<String>,
    pub uuid: Id128,

    pub description: Option<String>,

    pub disposition: Option<UserDisposition>,
    pub last_change_usec: u64,

    pub gid: gid_t,

    pub members: Vec<String>,

    pub service: Option<String>,

    /// These two are `sg_adm` and `sg_passwd` of /etc/gshadow, and nothing uses them.
    pub administrators: Vec<String>,
    pub hashed_password: Vec<String>,

    pub json: Value,
}

impl Default for GroupRecord {
    fn default() -> Self {
        Self::new()
    }
}

const PRIVILEGED_DISPATCH_TABLE: &[DispatchField<GroupRecord>] = dispatch_table! { GroupRecord;
    "hashedPassword", _, json::dispatch_strv, hashed_password, json::STRICT;
};

const BINDING_DISPATCH_TABLE: &[DispatchField<GroupRecord>] = dispatch_table! { GroupRecord;
    "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
};

const PER_MACHINE_DISPATCH_TABLE: &[DispatchField<GroupRecord>] = dispatch_table! { GroupRecord;
    "matchMachineId", _;
    "matchHostname", _;
    "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    "aliases", VariantType::Array, json_dispatch_user_group_list, aliases, json::RELAX;
    "members", VariantType::Array, json_dispatch_user_group_list, members, json::RELAX;
    "administrators", VariantType::Array, json_dispatch_user_group_list, administrators, json::RELAX;
};

const STATUS_DISPATCH_TABLE: &[DispatchField<GroupRecord>] = dispatch_table! { GroupRecord;
    "service", VariantType::String, json::dispatch_string, service, json::STRICT;
};

const GROUP_DISPATCH_TABLE: &[DispatchField<GroupRecord>] = dispatch_table! { GroupRecord;
    "groupName", VariantType::String, json::dispatch_user_group_name, group_name, json::RELAX;
    "aliases", VariantType::Array, json_dispatch_user_group_list, aliases, json::RELAX;
    "realm", VariantType::String, json_dispatch_realm, realm, 0;
    "uuid", VariantType::String, json::dispatch_id128, uuid, 0;
    "description", VariantType::String, json_dispatch_gecos, description, 0;
    "disposition", VariantType::String, json_dispatch_user_disposition, disposition, 0;
    "service", VariantType::String, json::dispatch_string, service, json::STRICT;
    "lastChangeUSec", _, json::dispatch_uint64, last_change_usec, 0;
    "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    "members", VariantType::Array, json_dispatch_user_group_list, members, json::RELAX;
    "administrators", VariantType::Array, json_dispatch_user_group_list, administrators, json::RELAX;

    // Groups have no secrets. This is for a sensible error message.
    "secret", VariantType::Object, json::dispatch_unsupported, service, 0;

    // These come later, `perMachine`, `binding` and `status` since they override what is above.
    "privileged", VariantType::Object;
    "perMachine", VariantType::Array;
    "binding", VariantType::Object;
    "status", VariantType::Object;
    // Whoever cares about the signature asks for it.
    "signature", VariantType::Array;
};

impl GroupRecord {
    pub fn new() -> Self {
        Self {
            mask: UserRecordMask::empty(),
            incomplete: false,
            group_name: None,
            realm: None,
            group_name_and_realm_auto: None,
            aliases: Vec::new(),
            uuid: Id128::NULL,
            description: None,
            disposition: None,
            last_change_usec: u64::MAX,
            gid: GID_INVALID,
            members: Vec::new(),
            service: None,
            administrators: Vec::new(),
            hashed_password: Vec::new(),
            json: Value::NULL,
        }
    }

    /// `group_record_load()`
    pub fn load(v: &Value, load_flags: UserRecordLoadFlags) -> Result<Self> {
        let json_flags = load_flags.to_json_dispatch_flags();
        if load_flags
            .require_mask()
            .intersects(UserRecordMask::SECRET | UserRecordMask::PRIVILEGED)
        {
            refuse!(
                v,
                json_flags,
                EINVAL,
                "Secret and privileged section currently not available for groups, refusing."
            );
        }

        let mut h = Self::new();
        let (json, mask) = user_group_record_mangle(v, load_flags)?;
        h.mask = mask;

        let extensible = json_flags | DispatchFlags::ALLOW_EXTENSIONS;
        json::dispatch(&json, GROUP_DISPATCH_TABLE, extensible, &mut h)?;
        if let Some(privileged) = json.get("privileged").filter(|p| p.is_object()) {
            json::dispatch_nested(privileged, PRIVILEGED_DISPATCH_TABLE, extensible, &mut h)?;
        }
        dispatch_per_machine(
            json.get("perMachine"),
            PER_MACHINE_DISPATCH_TABLE,
            json_flags,
            &mut h,
        )?;
        dispatch_for_this_machine(
            "binding",
            json.get("binding"),
            BINDING_DISPATCH_TABLE,
            json_flags,
            &mut h,
        )?;
        dispatch_for_this_machine(
            "status",
            json.get("status"),
            STATUS_DISPATCH_TABLE,
            json_flags,
            &mut h,
        )?;

        h.json = json;
        if h.mask.contains(UserRecordMask::REGULAR) {
            let Some(group_name) = &h.group_name else {
                refuse!(
                    &h.json,
                    json_flags,
                    EINVAL,
                    "Group name field missing, refusing."
                );
            };
            if let Some(realm) = &h.realm {
                h.group_name_and_realm_auto = Some(format!("{group_name}@{realm}"));
            }
        }
        Ok(h)
    }

    /// `group_record_build()`
    pub fn build(v: impl Into<Value>) -> Result<Self> {
        Self::load(&v.into(), UserRecordLoadFlags::LOAD_FULL)
    }

    /// `group_record_clone()`: what `flags` leave of the record.
    pub fn clone_with(&self, flags: UserRecordLoadFlags) -> Result<Self> {
        Self::load(&self.json, flags)
    }

    /// The name with the realm, if there is one.
    pub fn group_name_and_realm(&self) -> Option<&str> {
        self.group_name_and_realm_auto
            .as_deref()
            .or(self.group_name.as_deref())
    }

    /// What the record says, or else follows from the GID. `None` if there is neither.
    pub fn disposition(&self) -> Option<UserDisposition> {
        if self.disposition.is_some() {
            return self.disposition;
        }
        if !gid_is_valid(self.gid) {
            return None;
        }
        Some(if self.gid == 0 || self.gid == GID_NOBODY {
            UserDisposition::Intrinsic
        } else if gid_is_system(self.gid) {
            UserDisposition::System
        } else if gid_is_dynamic(self.gid) {
            UserDisposition::Dynamic
        } else if gid_is_container(self.gid) {
            UserDisposition::Container
        } else if gid_is_foreign(self.gid) {
            UserDisposition::Foreign
        } else if self.gid > i32::MAX as gid_t {
            UserDisposition::Reserved
        } else {
            UserDisposition::Regular
        })
    }

    /// Whether `group_name` is the name or an alias, with or without the realm.
    pub fn matches_group_name(&self, group_name: &str) -> bool {
        self.group_name.as_deref() == Some(group_name)
            || self.group_name_and_realm_auto.as_deref() == Some(group_name)
            || self.aliases.iter().any(|a| a == group_name)
            || record_name_matches_alias_realm(group_name, &self.aliases, self.realm.as_deref())
    }

    /// `group_record_match()`
    pub fn matches(&self, m: Option<&UserDBMatch>) -> bool {
        let Some(m) = m else { return true };
        if !gid_is_valid(self.gid) || !(m.uid_min..=m.uid_max).contains(&self.gid) {
            return false;
        }
        if !m.has_disposition(self.disposition()) || (!m.uuid.is_null() && m.uuid != self.uuid) {
            return false;
        }
        if m.fuzzy_names.is_empty() {
            return true;
        }
        let names = [
            self.group_name.as_deref(),
            self.group_name_and_realm(),
            self.description.as_deref(),
        ];
        user_name_fuzzy_match(names.into_iter().flatten(), &m.fuzzy_names)
            || user_name_fuzzy_match(self.aliases.iter().map(String::as_str), &m.fuzzy_names)
    }

    pub fn is_root(&self) -> bool {
        self.gid == 0 || self.group_name.as_deref() == Some("root")
    }

    pub fn is_nobody(&self) -> bool {
        self.gid == GID_NOBODY || self.group_name.as_deref() == Some(NOBODY_GROUP_NAME)
    }
}
