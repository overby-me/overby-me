//! `io.systemd.Repart`

use crate::list_candidate_devices::vl_method_list_candidate_devices;
use crate::repart::disk::acquire_root_devno;
use crate::repart::sources::Restrict;
use crate::repart::types::{Context, EmptyMode};
use nix::fcntl::OFlag;
use sd_basic::id128::Id128;
use sd_basic::json::json;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_varlink::interfaces::varlink_io_systemd_repart::VL_INTERFACE_IO_SYSTEMD_REPART;
use sd_varlink::json::{self, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags, dispatch_table};

pub struct Service {
    daemon: Daemon<Self>,
}

// Whether the client has subscribed to devices already
application!(Service, daemon, Object = (), LinkData = bool);

pub type Link = VarlinkLink<Service>;

fn dispatch_empty_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    empty: &mut Option<EmptyMode>,
) -> Result {
    json::dispatch_enum(name, v, flags, empty, EmptyMode::from_string)
}

struct RunParameters {
    node: Option<String>,
    empty: Option<EmptyMode>,
    dry_run: bool,
    seed: Id128,
    definitions: Vec<String>,
    defer_partitions_empty: bool,
    defer_partitions_factory_reset: bool,
}

fn vl_method_run(_: &mut Service, link: &Link, parameters: &Value, flags: MethodFlags) -> Result {
    const TABLE: &[DispatchField<RunParameters>] = dispatch_table! { RunParameters;
        "node", VariantType::String, json::dispatch_string, node, json::NULLABLE;
        "empty", VariantType::String, dispatch_empty_mode, empty, json::MANDATORY;
        "seed", VariantType::String, json::dispatch_id128, seed, json::NULLABLE;
        "dryRun", VariantType::Boolean, json::dispatch_bool, dry_run, json::MANDATORY;
        "definitions", VariantType::Array, json::dispatch_strv_path, definitions, json::STRICT;
        "deferPartitionsEmpty", VariantType::Boolean, json::dispatch_bool, defer_partitions_empty, json::NULLABLE;
        "deferPartitionsFactoryReset", VariantType::Boolean, json::dispatch_bool, defer_partitions_factory_reset, json::NULLABLE;
    };
    let mut p = RunParameters {
        node: None,
        empty: None,
        dry_run: true,
        seed: Id128::NULL,
        definitions: Vec::new(),
        defer_partitions_empty: false,
        defer_partitions_factory_reset: false,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    // Without a node nothing can be written. Refuse if the caller claims otherwise.
    if p.node.is_none() && !p.dry_run {
        return link.error_invalid_parameter_name("dryRun");
    }

    let empty = p.empty.ok_or(Errno::EINVAL)?;
    let mut context = Context::new(&p.definitions, empty, p.dry_run, p.seed);
    context.defer_partitions_empty = p.defer_partitions_empty;
    context.defer_partitions_factory_reset = p.defer_partitions_factory_reset;
    if flags.contains(MethodFlags::MORE) {
        context.link = Some(link.clone());
    }

    context.context_read_seed(crate::arguments::arg().root.as_deref())?;
    context.context_read_definitions()?;

    if let Some(node) = &p.node {
        let access = if p.dry_run {
            OFlag::O_RDONLY
        } else {
            OFlag::O_RDWR
        };
        let (node, fd) =
            acquire_root_devno(node, None, OFlag::O_CLOEXEC | access).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to open file or determine backing device of {node}"
                )
            })?;
        context.node = Some(node);
        context.backing_fd = fd;
        context.from_scratch = match context.context_load_partition_table() {
            Err(Errno::EHWPOISON) => {
                return link.error("io.systemd.Repart.ConflictingDiskLabelPresent", Value::NULL);
            }
            r => r?,
        };
    } else {
        context.context_load_fallback_metrics();
        context.from_scratch = true;
    }

    context.context_open_copy_block_paths(Restrict::Nothing)?;
    context.context_open_btrfs_filesystems()?;
    context.context_acquire_partition_uuids_and_labels();
    context.context_update_verity_size()?;
    context.context_minimize()?;

    // Without a node just sum up how much space we need.
    if context.node.is_none() {
        let size = context.determine_auto_size(LOG_DEBUG)?;
        return link.reply(json!({"minimalSizeBytes": size.minimal}));
    }

    context.context_verify_eltorito_overlap()?;
    match context.context_ponder() {
        Err(Errno::ENOSPC) => return reply_no_space(link, &context),
        r => r?,
    }

    if p.dry_run {
        let size = context.determine_auto_size(LOG_DEBUG)?;
        let mut reply = json!({
            "minimalSizeBytes": size.minimal,
            "currentSizeBytes": context.total,
        });
        // In the other modes the existing partition table is not read, so we say nothing about it.
        if matches!(context.empty, EmptyMode::Refuse | EmptyMode::Allow) {
            reply["partitionCount"] = context.iter().filter(|p| p.exists()).count().into();
        }
        return link.reply(reply);
    }

    context.context_write_partition_table()?;
    context.context_write_eltorito()?;
    context.disarm_auto_removal();
    link.reply(Value::NULL)
}

/// Whether the disk as a whole is too small, or there is just not enough space on it that is free.
fn reply_no_space(link: &Link, context: &Context) -> Result {
    let size = context.determine_auto_size(LOG_DEBUG)?;
    let needed_size = size.minimal.saturating_sub(size.foreign);
    if needed_size > context.total {
        return link.error(
            "io.systemd.Repart.DiskTooSmall",
            json!({
                "currentSizeBytes": context.total,
                "minimalSizeBytes": size.minimal,
            }),
        );
    }
    let mut parameters = sd_basic::json::Map::new();
    parameters.insert("currentSizeBytes".into(), context.total.into());
    let need_free = size.minimal.saturating_sub(size.current);
    if need_free > 0 {
        parameters.insert("needFreeBytes".into(), need_free.into());
    }
    parameters.insert("minimalSizeBytes".into(), size.minimal.into());
    link.error(
        "io.systemd.Repart.InsufficientFreeSpace",
        Value::from(parameters),
    )
}

/// Serves whoever started us.
pub fn vl_server() -> Result {
    let server: VarlinkServer<Service> =
        varlink_server_new(ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_REPART)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            (
                "io.systemd.Repart.ListCandidateDevices",
                vl_method_list_candidate_devices,
            ),
            ("io.systemd.Repart.Run", vl_method_run),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;

    let mut service = Service {
        daemon: Daemon::new()
            .map_err(|e| log_error_errno!(e, "Failed to allocate Varlink server"))?,
    };
    varlink_server_loop_auto(&mut service, server)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}
