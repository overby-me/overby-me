//! The parameters of the methods, which are the same for all providers.

use sd_basic::Result;
use sd_machine_shared::storage_util::{
    CreateMode, VolumeType, json_dispatch_create_mode, json_dispatch_volume_type,
};
use sd_varlink::json::{self, DispatchField, DispatchFlags, MANDATORY, Value, VariantType};
use sd_varlink::{Link, dispatch_table};

fn dispatch_name(name: &str, v: &Value, flags: DispatchFlags, s: &mut String) -> Result {
    let mut value = None;
    json::dispatch_string(name, v, flags, &mut value)?;
    *s = value.unwrap_or_default();
    Ok(())
}

pub struct AcquireParameters {
    pub name: String,
    pub create_mode: Option<CreateMode>,
    pub template: Option<String>,
    pub read_only: Option<bool>,
    pub request_as: Option<VolumeType>,
    /// `u64::MAX` if not given.
    pub create_size: u64,
}

impl AcquireParameters {
    /// The client is told about errors.
    pub fn dispatch<U>(link: &Link<U>, parameters: &Value) -> Result<Self> {
        const TABLE: &[DispatchField<AcquireParameters>] = dispatch_table! { AcquireParameters;
            "name", VariantType::String, dispatch_name, name, MANDATORY;
            "createMode", VariantType::String, json_dispatch_create_mode, create_mode, 0;
            "template", VariantType::String, json::dispatch_string, template, 0;
            "readOnly", VariantType::Boolean, json::dispatch_tristate, read_only, 0;
            "requestAs", VariantType::String, json_dispatch_volume_type, request_as, 0;
            "createSizeBytes", _, json::dispatch_uint64, create_size, 0;
            "allowInteractiveAuthentication", VariantType::Boolean;
        };
        let mut p = Self {
            name: String::new(),
            create_mode: Some(CreateMode::Any),
            template: None,
            read_only: None,
            request_as: None,
            create_size: u64::MAX,
        };
        link.dispatch(parameters, TABLE, &mut p)?;
        Ok(p)
    }

    /// Sizes of files are signed.
    pub fn create_size_is_valid(&self) -> bool {
        self.create_size == u64::MAX || i64::try_from(self.create_size).is_ok()
    }
}

/// `matchName` of the methods that list something.
pub fn dispatch_match_name<U>(link: &Link<U>, parameters: &Value) -> Result<Option<String>> {
    struct Parameters {
        match_name: Option<String>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "matchName", VariantType::String, json::dispatch_string, match_name, 0;
    };
    let mut p = Parameters { match_name: None };
    link.dispatch(parameters, TABLE, &mut p)?;
    Ok(p.match_name)
}
