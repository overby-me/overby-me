//! `src/shared/resolve-hook-util.c`: the parameters of `io.systemd.Resolve.Hook.ResolveRecord()`.

use sd_varlink::dispatch_table;
use sd_varlink::json::{DispatchField, MANDATORY, VariantType};

use crate::dns_question::{DnsQuestion, dns_json_dispatch_question};

#[derive(Clone, Debug, Default)]
pub struct ResolveRecordParameters {
    pub question: DnsQuestion,
}

pub const RESOLVE_RECORD_PARAMETERS_DISPATCH_TABLE: &[DispatchField<ResolveRecordParameters>] = dispatch_table! {
    ResolveRecordParameters;
    "question", VariantType::Array, dns_json_dispatch_question, question, MANDATORY;
};

#[cfg(test)]
#[path = "tests/resolve_hook_util.rs"]
mod tests;
