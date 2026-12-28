//! `src/import/pull-oci.c`: the download of an OCI container image, one directory per layer.

use sd_basic::stdio::stdout;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write;
use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag};
use nix::unistd::symlinkat;
use sd_basic::architecture::native_architecture;
use sd_basic::escape::{cescape, shell_escape};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fs_util::{open_mkdir_at, xopenat};
use sd_basic::hexdecoct::unhexmem;
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_get_max_level};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::path_util::{path_equal, path_join};
use sd_basic::pidref::KillOnDrop;
use sd_basic::rm_rf::RemoveOnDrop;
use sd_basic::sha256::{SHA256_DIGEST_SIZE, sha256_direct};
use sd_basic::signal_util::signal_to_string;
use sd_basic::stat_util::is_dir;
use sd_basic::string_util::{in_charset, startswith_no_case};
use sd_basic::strv::strv_split_full;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, link_tmpfile, open_tmpfile_linkable, tempfn_random, tempfn_random_child,
};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_notice,
    log_warning,
};
use sd_dissect::dissect_image::{DissectImageFlags, mountfsd_make_directory_fd};
use sd_shared::install_file::{InstallFileFlags, install_file};
use sd_shared::log_error_synthetic;
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, DispatchField, DispatchFlags, FormatFlags, MANDATORY, ParseFlags, Value, VariantType,
    dispatch, dispatch_path, dispatch_signal, dispatch_string, dispatch_strv,
    dispatch_strv_environment, dispatch_uint32, dispatch_uint64, dispatch_unbase64,
    dispatch_user_group_name, dispatch_variant, json_log,
};
use systemd_import::import_common::{
    ImportFlags, import_make_foreign_userns, import_remove_tree, import_validate_local,
};
use systemd_import::oci_util::{
    go_arch_from_string, oci_digest_string, oci_make_blob_url, oci_make_manifest_url,
    oci_ref_normalize, oci_ref_parse, urlescape,
};

use crate::Manager;
use crate::pull_common::{UnlinkOnDrop, if_flag};
use crate::pull_job::{JobIdx, pull_job_begin, pull_job_new, pull_job_restart, pull_job_unref};
use crate::pull_tar::{make_tree, wait_for_tar};

const LAYER_MAX: usize = 4096;
const ACTIVE_LAYERS_MAX: usize = 5;

const ALPHANUMERICAL: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// What belongs to the job of a layer.
#[derive(Default)]
struct OciLayerState {
    tar_pid: Option<KillOnDrop>,
    temp_path: Option<String>,
    final_path: String,
    tree_fd: Option<OwnedFd>,
}

#[derive(Default)]
pub struct OciPull {
    flags: ImportFlags,
    image_root: String,

    protocol: String,
    repository: String,
    image: String,
    tag: String,

    manifest_job: Option<JobIdx>,
    bearer_token_job: Option<JobIdx>,
    config_job: Option<JobIdx>,
    queued_layer_jobs: VecDeque<JobIdx>,
    active_layer_jobs: Vec<JobIdx>,
    done_layer_jobs: Vec<JobIdx>,
    layers: BTreeMap<JobIdx, OciLayerState>,

    /// We have seen an index already, and do not take another one.
    refuse_index: bool,

    bearer_token: Option<String>,

    local: Option<String>,

    layer_digests: Vec<Vec<u8>>,

    config: Vec<u8>,
    userns_fd: Option<OwnedFd>,
}

impl OciPull {
    pub fn new(image_root: &str) -> Self {
        Self {
            image_root: image_root.into(),
            ..Self::default()
        }
    }

    /// Where something goes that is named after the image.
    fn path(&self, suffix: &str) -> String {
        let name = self
            .local
            .as_ref()
            .map_or_else(String::new, |local| format!("{local}{suffix}"));
        path_join(&[&self.image_root, &name])
    }
}

/// `oci_pull_unref()`: stops everything and removes what is not finished.
pub fn oci_pull_unref(m: &mut Manager) {
    let mut i = std::mem::take(&mut m.oci);
    for j in [i.manifest_job, i.bearer_token_job, i.config_job] {
        pull_job_unref(m, j);
    }
    for j in i
        .queued_layer_jobs
        .iter()
        .chain(&i.active_layer_jobs)
        .chain(&i.done_layer_jobs)
    {
        pull_job_unref(m, Some(*j));
    }
    for (_, mut st) in std::mem::take(&mut i.layers) {
        st.tar_pid = None;
        if let Some(temp_path) = &st.temp_path {
            let _ = import_remove_tree(temp_path, &mut i.userns_fd, i.flags);
        }
    }
}

fn parse_json_object(data: &[u8], nul: &str, what: &str) -> Result<Value> {
    if data.contains(&0) {
        return Err(log_error_synthetic!(Errno::EBADMSG, "{nul}"));
    }
    json::parse(data, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
        log_error_errno!(
            e.errno,
            "Failed to parse {what} at position {}:{}",
            e.line,
            e.column
        )
    })
}

fn pull_job_payload_as_json_object(m: &Manager, j: JobIdx) -> Result<Value> {
    let v = parse_json_object(
        &m.jobs[j].payload,
        "Embedded NUL byte in JSON data, refusing.",
        "JSON",
    )?;
    if log_get_max_level() >= LOG_DEBUG {
        let _ = json::dump(
            Some(&v),
            FormatFlags::COLOR_AUTO | FormatFlags::PRETTY_AUTO,
            &mut stdout(),
        );
    }
    Ok(v)
}

/// The index and the parts of a manifest refer to files by these three, plus something of their own.
#[derive(Default)]
struct OciDescriptor {
    media_type: Option<String>,
    digest: Vec<u8>,
    size: u64,

    os: Option<String>,
    architecture: Option<String>,
    variant: Option<String>,
    urls: Vec<String>,

    data: Vec<u8>,
}

impl OciDescriptor {
    fn media_type(&self) -> &str {
        self.media_type.as_deref().unwrap_or("(null)")
    }
}

fn oci_index_entry_match(entry: &OciDescriptor) -> bool {
    if entry.os.as_ref().is_some_and(|os| os != "linux") {
        return false;
    }
    entry
        .architecture
        .as_ref()
        .is_none_or(|a| go_arch_from_string(a) == Some(native_architecture()))
}

fn json_dispatch_oci_digest(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    field: &mut Vec<u8>,
) -> Result {
    let mut s = None;
    dispatch_string(name, v, flags, &mut s)?;
    let s = s.unwrap_or_default();
    let Some(h) = s.strip_prefix("sha256:") else {
        json_log(
            flags,
            format_args!("Unsupported hash algorithm used in '{s}', refusing."),
        );
        return Err(Errno::EOPNOTSUPP);
    };
    let d = unhexmem(h).inspect_err(|_| {
        json_log(
            flags,
            format_args!("Failed to decode hash '{s}', refusing."),
        );
    })?;
    if d.len() != SHA256_DIGEST_SIZE {
        json_log(flags, format_args!("Hash '{s}' has wrong size, refusing."));
        return Err(Errno::EINVAL);
    }
    *field = d;
    Ok(())
}

fn json_dispatch_oci_platform(
    _: &str,
    v: &Value,
    flags: DispatchFlags,
    entry: &mut OciDescriptor,
) -> Result {
    static TABLE: &[DispatchField<OciDescriptor>] = dispatch_table! { OciDescriptor;
        "os", VariantType::String, dispatch_string, os, 0;
        "architecture", VariantType::String, dispatch_string, architecture, 0;
        "variant", VariantType::String, dispatch_string, variant, 0;
    };
    dispatch(v, TABLE, flags | DispatchFlags::ALLOW_EXTENSIONS, entry)?;
    Ok(())
}

const DISPATCH_FLAGS: DispatchFlags = DispatchFlags::ALLOW_EXTENSIONS.union(DispatchFlags::LOG);

/// Returns None for an entry that we skip.
fn json_dispatch_oci_index_entry(v: &Value) -> Result<Option<OciDescriptor>> {
    static TABLE: &[DispatchField<OciDescriptor>] = &[
        DispatchField {
            name: "mediaType",
            field_type: Some(VariantType::String),
            callback: Some(|n, v, f, t| dispatch_string(n, v, f, &mut t.media_type)),
            flags: DispatchFlags::MANDATORY,
        },
        DispatchField {
            name: "digest",
            field_type: Some(VariantType::String),
            callback: Some(|n, v, f, t| json_dispatch_oci_digest(n, v, f, &mut t.digest)),
            flags: DispatchFlags::MANDATORY,
        },
        DispatchField {
            name: "size",
            field_type: Some(VariantType::Unsigned),
            callback: Some(|n, v, f, t| dispatch_uint64(n, v, f, &mut t.size)),
            flags: DispatchFlags::MANDATORY,
        },
        DispatchField {
            name: "urls",
            field_type: Some(VariantType::Array),
            callback: Some(|n, v, f, t| dispatch_strv(n, v, f, &mut t.urls)),
            flags: DispatchFlags::empty(),
        },
        DispatchField {
            name: "platform",
            field_type: Some(VariantType::Object),
            callback: Some(json_dispatch_oci_platform),
            flags: DispatchFlags::empty(),
        },
    ];
    let mut entry = OciDescriptor::default();
    dispatch(v, TABLE, DISPATCH_FLAGS, &mut entry)?;
    if entry.media_type() != "application/vnd.oci.image.manifest.v1+json" {
        json_log(
            DispatchFlags::LOG,
            format_args!(
                "Unexpected manifest index entry with media type '{}', skipping.",
                entry.media_type()
            ),
        );
        return Ok(None);
    }
    Ok(Some(entry))
}

/// We have an index and found the right manifest in it, so get that one.
fn oci_pull_redirect_manifest(m: &mut Manager, entry: &OciDescriptor) -> Result {
    let i = &m.oci;
    let p = oci_digest_string(&entry.digest);
    let url = oci_make_manifest_url(&i.protocol, &i.repository, &i.image, &p);

    let j = pull_job_new(m, &url);
    let job = &mut m.jobs[j];
    job.set_accept(&["application/vnd.oci.image.manifest.v1+json"]);
    if let Some(token) = &m.oci.bearer_token {
        job.set_bearer_token(token);
    }
    job.on_finished = Some(oci_pull_job_on_finished_manifest);
    job.calc_checksum = true;
    job.expected_checksum.clone_from(&entry.digest);
    job.description = Some(format!("Image Manifest ({url})"));

    if let Err(e) = pull_job_begin(m, j) {
        pull_job_unref(m, Some(j));
        return Err(e);
    }

    let old = m.oci.manifest_job.replace(j);
    pull_job_unref(m, old);
    Ok(())
}

#[derive(Default)]
struct OciToplevel {
    schema_version: u32,
    media_type: Option<String>,
    manifests: Value,
    config: Option<Value>,
    layers: Value,
}

fn dispatch_optional_variant(
    _: &str,
    v: &Value,
    _: DispatchFlags,
    target: &mut Option<Value>,
) -> Result {
    *target = Some(v.clone());
    Ok(())
}

fn elements(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// <https://github.com/opencontainers/image-spec/blob/main/image-index.md>
fn oci_pull_process_index(m: &mut Manager, j: JobIdx) -> Result {
    static TABLE: &[DispatchField<OciToplevel>] = dispatch_table! { OciToplevel;
        "schemaVersion", VariantType::Integer, dispatch_uint32, schema_version, MANDATORY;
        "mediaType", VariantType::String, dispatch_string, media_type, 0;
        "manifests", VariantType::Array, dispatch_variant, manifests, MANDATORY;
    };

    let v = pull_job_payload_as_json_object(m, j)?;
    let mut index_data = OciToplevel::default();
    dispatch(&v, TABLE, DISPATCH_FLAGS, &mut index_data)?;

    if index_data.schema_version != 2 {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "OCI image index has unsupported schema version {}, refusing.",
            index_data.schema_version
        ));
    }
    if let Some(t) = &index_data.media_type
        && t != "application/vnd.oci.image.index.v1+json"
    {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "OCI image index has unexpected media type '{t}', refusing."
        ));
    }

    for e in elements(&index_data.manifests) {
        if let Some(entry) = json_dispatch_oci_index_entry(e)?
            && oci_index_entry_match(&entry)
        {
            return oci_pull_redirect_manifest(m, &entry);
        }
    }
    Err(log_error_synthetic!(
        Errno::ENOENT,
        "No suitable OCI image manifest found for local system."
    ))
}

fn oci_pull_job_on_open_disk(m: &mut Manager, j: JobIdx) -> Result {
    let i = &mut m.oci;
    let st = i.layers.get_mut(&j).ok_or(Errno::EINVAL)?;

    let temp_path = match st.temp_path.take() {
        Some(path) => path,
        None => tempfn_random_child(Some(&i.image_root), Some("oci"))?,
    };
    let temp_path = st.temp_path.insert(temp_path);

    let _ = mkdir_parents_label(temp_path, 0o700);

    let (tree_fd, disk_fd, tar_pid) =
        make_tree(temp_path, &i.image_root, &mut i.userns_fd, i.flags)?;
    st.tree_fd = Some(tree_fd);
    st.tar_pid = Some(tar_pid);
    m.jobs[j].disk_fd = Some(disk_fd);
    Ok(())
}

fn oci_layer_dirname_for_digest(digest: &[u8]) -> String {
    format!(".oci-{}", oci_digest_string(digest))
}

fn oci_pull_queue_layer(m: &mut Manager, layer: &OciDescriptor) -> Result {
    let i = &m.oci;
    let url = oci_make_blob_url(&i.protocol, &i.repository, &i.image, &layer.digest);
    let final_path = path_join(&[&i.image_root, &oci_layer_dirname_for_digest(&layer.digest)]);

    match is_dir(&final_path, true) {
        Err(Errno::ENOENT) => (),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine if directory '{final_path}' exists"
            ));
        }
        Ok(_) => {
            log_debug!("Layer '{final_path}' already exists, skipping download.");
            return Ok(());
        }
    }

    let j = pull_job_new(m, &url);
    let job = &mut m.jobs[j];
    job.set_accept(&[layer.media_type()]);
    if let Some(token) = &m.oci.bearer_token {
        job.set_bearer_token(token);
    }
    job.on_finished = Some(oci_pull_job_on_finished_layer);
    job.on_open_disk = Some(oci_pull_job_on_open_disk);
    job.expected_content_length = layer.size;
    job.calc_checksum = true;
    job.expected_checksum.clone_from(&layer.digest);

    m.oci.layers.insert(
        j,
        OciLayerState {
            final_path,
            ..OciLayerState::default()
        },
    );
    m.oci.queued_layer_jobs.push_back(j);
    Ok(())
}

/// Returns None for a layer that we skip.
fn json_dispatch_oci_manifest_layer(v: &Value) -> Result<Option<OciDescriptor>> {
    static TABLE: &[DispatchField<OciDescriptor>] = dispatch_table! { OciDescriptor;
        "mediaType", VariantType::String, dispatch_string, media_type, MANDATORY;
        "digest", VariantType::String, json_dispatch_oci_digest, digest, MANDATORY;
        "size", VariantType::Unsigned, dispatch_uint64, size, MANDATORY;
    };
    let mut layer = OciDescriptor::default();
    dispatch(v, TABLE, DISPATCH_FLAGS, &mut layer)?;
    if !matches!(
        layer.media_type(),
        "application/vnd.oci.image.layer.v1.tar"
            | "application/vnd.oci.image.layer.v1.tar+gzip"
            | "application/vnd.oci.image.layer.v1.tar+zstd"
    ) {
        json_log(
            DispatchFlags::LOG,
            format_args!(
                "Unexpected manifest layer with media type '{}', skipping.",
                layer.media_type()
            ),
        );
        return Ok(None);
    }
    Ok(Some(layer))
}

fn oci_pull_fetch_config(m: &mut Manager, config: &OciDescriptor) -> Result {
    let i = &m.oci;
    if i.config_job.is_some() {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Two configs requested, refusing."
        ));
    }

    let url = oci_make_blob_url(&i.protocol, &i.repository, &i.image, &config.digest);
    let j = pull_job_new(m, &url);
    m.oci.config_job = Some(j);
    let job = &mut m.jobs[j];
    job.set_accept(&[config.media_type()]);
    if let Some(token) = &m.oci.bearer_token {
        job.set_bearer_token(token);
    }
    job.on_finished = Some(oci_pull_job_on_finished_config);
    job.expected_content_length = config.size;
    job.calc_checksum = true;
    job.expected_checksum.clone_from(&config.digest);
    job.description = Some(format!("Image configuration ({url})"));

    pull_job_begin(m, j)
}

fn json_dispatch_oci_manifest_config(v: &Value) -> Result<OciDescriptor> {
    static TABLE: &[DispatchField<OciDescriptor>] = dispatch_table! { OciDescriptor;
        "mediaType", VariantType::String, dispatch_string, media_type, MANDATORY;
        "digest", VariantType::String, json_dispatch_oci_digest, digest, MANDATORY;
        "size", VariantType::Unsigned, dispatch_uint64, size, MANDATORY;
        "data", VariantType::String, dispatch_unbase64, data, 0;
    };
    let mut config = OciDescriptor::default();
    dispatch(v, TABLE, DISPATCH_FLAGS, &mut config)?;

    if config.media_type() != "application/vnd.oci.image.config.v1+json" {
        json_log(
            DispatchFlags::LOG,
            format_args!(
                "Unexpected manifest config with media type '{}', skipping.",
                config.media_type()
            ),
        );
        // It is not skipped, but downloaded, by upstream as well.
        return Ok(config);
    }

    if !config.data.is_empty() {
        let refuse = |message: &str| {
            json_log(DispatchFlags::LOG, format_args!("{message}"));
            Err(Errno::EBADMSG)
        };
        if config.data.len() as u64 != config.size {
            return refuse("Manifest config size mismatch.");
        }
        if sha256_direct(&config.data)[..] != config.digest {
            return refuse("Manifest data size mismatch.");
        }
    }
    Ok(config)
}

fn oci_pull_fetch_layers(m: &mut Manager) -> Result {
    while m.oci.active_layer_jobs.len() < ACTIVE_LAYERS_MAX {
        let Some(j) = m.oci.queued_layer_jobs.pop_front() else {
            return Ok(());
        };
        // Whatever happens, it is freed with the others.
        m.oci.active_layer_jobs.push(j);
        pull_job_begin(m, j)?;
    }
    Ok(())
}

/// <https://github.com/opencontainers/image-spec/blob/main/manifest.md>, returns whether to go on.
#[expect(clippy::panic_in_result_fn, reason = "an assertion that C has, too")]
fn oci_pull_process_manifest(m: &mut Manager, j: JobIdx) -> Result<bool> {
    static TABLE: &[DispatchField<OciToplevel>] = dispatch_table! { OciToplevel;
        "schemaVersion", VariantType::Integer, dispatch_uint32, schema_version, MANDATORY;
        "mediaType", VariantType::String, dispatch_string, media_type, 0;
        "config", VariantType::Object, dispatch_optional_variant, config, 0;
        "layers", VariantType::Array, dispatch_variant, layers, MANDATORY;
    };

    let v = pull_job_payload_as_json_object(m, j)?;
    let mut manifest_data = OciToplevel::default();
    dispatch(&v, TABLE, DISPATCH_FLAGS, &mut manifest_data)?;

    if manifest_data.schema_version != 2 {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "OCI image manifest has unsupported schema version {}, refusing.",
            manifest_data.schema_version
        ));
    }
    if let Some(t) = &manifest_data.media_type
        && t != "application/vnd.oci.image.manifest.v1+json"
    {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "OCI image manifest has unexpected media type '{t}', refusing."
        ));
    }

    if let Some(config) = &manifest_data.config {
        let config = json_dispatch_oci_manifest_config(config)?;
        if config.data.is_empty() {
            oci_pull_fetch_config(m, &config)?;
        } else {
            m.oci.config = config.data;
        }
    }

    for l in elements(&manifest_data.layers) {
        let Some(layer) = json_dispatch_oci_manifest_layer(l)? else {
            continue;
        };
        let n_layers = m.oci.layer_digests.len();
        if n_layers >= LAYER_MAX {
            return Err(log_error_synthetic!(
                Errno::E2BIG,
                "Too many layers in manifest (> {n_layers}), refusing."
            ));
        }
        m.oci.layer_digests.push(layer.digest.clone());
        oci_pull_queue_layer(m, &layer)?;
    }

    let i = &m.oci;
    let n_layers = i.layer_digests.len();
    if n_layers == 0 {
        return Err(log_error_synthetic!(
            Errno::EPROTO,
            "Manifest has no recognized file system layers, refusing."
        ));
    }

    assert!(
        n_layers >= i.queued_layer_jobs.len(),
        "there is a digest for every job"
    );
    let present_layers = n_layers - i.queued_layer_jobs.len();
    log_info!(
        "Image {}/{}:{} has {n_layers} layers, {present_layers} already present.",
        i.repository,
        i.image,
        i.tag
    );

    for (k, j) in (present_layers + 1..).zip(&i.queued_layer_jobs) {
        let job = &mut m.jobs[*j];
        job.description = Some(format!("Layer {k}/{n_layers} ({})", job.url));
    }

    oci_pull_work(m)
}

fn oci_pull_is_done(m: &Manager) -> bool {
    let i = &m.oci;
    [i.manifest_job, i.bearer_token_job, i.config_job]
        .into_iter()
        .flatten()
        .all(|j| m.jobs[j].is_complete())
        && i.queued_layer_jobs.is_empty()
        && i.active_layer_jobs.is_empty()
}

struct OciConfiguration {
    user: Option<String>,
    env: Vec<String>,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    working_dir: Option<String>,
    stop_signal: i32,
}

fn dispatch_unsupported<T>(name: &str, _: &Value, flags: DispatchFlags, _: &mut T) -> Result {
    json_log(
        flags | DispatchFlags::WARNING,
        format_args!(
            "OCI image specification field '{name}' cannot be be translated to any corresponding .nspawn setting, skipping."
        ),
    );
    Ok(())
}

/// Buildah has an empty string where there is no value.
fn is_empty_string(v: &Value) -> bool {
    v.as_str().is_some_and(str::is_empty)
}

fn json_dispatch_oci_user(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    user: &mut Option<String>,
) -> Result {
    if is_empty_string(v) {
        *user = None;
        return Ok(());
    }
    dispatch_user_group_name(name, v, flags, user)
}

fn json_dispatch_oci_working_dir(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    working_dir: &mut Option<String>,
) -> Result {
    if is_empty_string(v) {
        *working_dir = None;
        return Ok(());
    }
    dispatch_path(name, v, flags, working_dir)
}

/// The "configuration" object of the image specification as .nspawn file. None if there is none, which is not the same as null.
fn nspawn_settings(config: Option<&Value>) -> Result<String> {
    static TABLE: &[DispatchField<OciConfiguration>] = dispatch_table! { OciConfiguration;
        "User", VariantType::String, json_dispatch_oci_user, user, 0;
        "Env", VariantType::Array, dispatch_strv_environment, env, 0;
        "Entrypoint", VariantType::Array, dispatch_strv, entrypoint, 0;
        "Cmd", VariantType::Array, dispatch_strv, cmd, 0;
        "WorkingDir", VariantType::String, json_dispatch_oci_working_dir, working_dir, 0;
        "StopSignal", VariantType::String, dispatch_signal, stop_signal, 0;

        "ExposedPorts", _, dispatch_unsupported, user, 0;
        "Volumes", _, dispatch_unsupported, user, 0;
        "Labels", _, dispatch_unsupported, user, 0;
        "ArgsEscaped", _, dispatch_unsupported, user, 0;
        "Memory", _, dispatch_unsupported, user, 0;
        "MemorySwap", _, dispatch_unsupported, user, 0;
        "CpuShares", _, dispatch_unsupported, user, 0;
        "Healthcheck", _, dispatch_unsupported, user, 0;
    };

    let mut c = OciConfiguration {
        user: None,
        env: Vec::new(),
        entrypoint: Vec::new(),
        cmd: Vec::new(),
        working_dir: None,
        stop_signal: libc::SIGTERM,
    };
    if config.is_some_and(Value::is_null) {
        json_log(
            DispatchFlags::LOG,
            format_args!("JSON variant is not an object."),
        );
        return Err(Errno::EINVAL);
    }
    dispatch(
        config.unwrap_or(&Value::Null),
        TABLE,
        DISPATCH_FLAGS,
        &mut c,
    )?;

    let mut f = format!(
        "# Generated from OCI configuration object\n[Exec]\nBoot=no\nKillSignal={}\n",
        signal_to_string(c.stop_signal)
    );
    let mut print_pair_escaped = |field: &str, value: &str| {
        let _ = writeln!(f, "{field}={}", cescape(value));
    };
    if let Some(user) = &c.user
        && !matches!(user.as_str(), "root" | "0")
    {
        print_pair_escaped("User", user);
    }
    if let Some(working_dir) = &c.working_dir
        && !path_equal(working_dir, "/")
    {
        print_pair_escaped("WorkingDirectory", working_dir);
    }
    for e in &c.env {
        print_pair_escaped("Environment", e);
    }

    let charset = format!("{ALPHANUMERICAL}=+-_/;.:,;");
    let cmdline: Vec<String> = c
        .entrypoint
        .iter()
        .chain(&c.cmd)
        .map(|z| {
            if z.is_empty() || !in_charset(z, &charset) {
                format!("\"{}\"", shell_escape(z, "\""))
            } else {
                z.clone()
            }
        })
        .collect();
    if !cmdline.is_empty() {
        let _ = writeln!(f, "Parameters={}", cmdline.join(" "));
    }
    Ok(f)
}

/// Replaces the file in one step. `written` tells which message an error of write() gets.
fn save(j: &str, data: &[u8], flags: ImportFlags, write_failed: &str) -> Result {
    let (fd, tmpfile) = open_tmpfile_linkable(j, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create '{j}'"))?;
    let mut tmpfile = UnlinkOnDrop(tmpfile);
    loop_write(fd.as_fd(), data).map_err(|e| log_error_errno!(e, "{write_failed}"))?;
    link_tmpfile(
        fd.as_fd(),
        tmpfile.0.as_deref(),
        j,
        LinkTmpfileFlags::REPLACE | if_flag(flags, ImportFlags::SYNC, LinkTmpfileFlags::SYNC),
    )
    .map_err(|e| log_error_errno!(e, "Failed to move '{j}' into place"))?;
    tmpfile.0 = None;
    Ok(())
}

fn oci_pull_save_nspawn_settings(i: &OciPull) -> Result {
    let v = parse_json_object(
        &i.config,
        "Embedded NUL by in JSON config data, refusing.",
        "JSON config data",
    )?;
    let settings = nspawn_settings(v.get("config"))?;

    let j = i.path(".nspawn");
    let write_failed = format!("Failed to move '{j}' into place");
    save(&j, settings.as_bytes(), i.flags, &write_failed)?;
    log_info!("systemd-nspawn settings file written to '{j}'.");
    Ok(())
}

fn oci_pull_save_oci_config(i: &OciPull) -> Result {
    let j = i.path(".oci-config");
    save(&j, &i.config, i.flags, &format!("Failed to write '{j}'"))?;
    log_info!("OCI config written to '{j}'.");
    Ok(())
}

fn oci_pull_save_mstack(i: &mut OciPull) -> Result {
    let j = i.path(".mstack");
    log_notice!("Creating '{j}'");

    let t = tempfn_random(&j, Some("oci"))?;
    let dir_fd = xopenat(
        AT_FDCWD,
        &t,
        OFlag::O_DIRECTORY | OFlag::O_CREAT | OFlag::O_CLOEXEC,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create '{j}'"))?;
    let mut jt = RemoveOnDrop(Some(t.clone()));

    for (k, digest) in i.layer_digests.iter().enumerate() {
        let sl = format!("layer@{k}");
        let target = path_join(&["..", &oci_layer_dirname_for_digest(digest)]);
        symlinkat(target.as_str(), &dir_fd, sl.as_str())
            .map_err(|e| log_error_errno!(e, "Failed to make symlink for layer '{sl}'"))?;
    }

    if !i.flags.contains(ImportFlags::READ_ONLY) {
        // The upper layer of the stack, for a container that can be changed.
        if i.flags.contains(ImportFlags::FOREIGN_UID) {
            import_make_foreign_userns(&mut i.userns_fd)?;
            mountfsd_make_directory_fd(
                None,
                dir_fd.as_fd(),
                "rw",
                Some(0o755),
                DissectImageFlags::empty(),
            )?;
        } else {
            open_mkdir_at(
                dir_fd.as_fd(),
                "rw",
                OFlag::O_EXCL | OFlag::O_CLOEXEC,
                0o755,
            )
            .map_err(|e| log_error_errno!(e, "Failed to create 'rw' layer"))?;
        }
    }

    install_file(
        AT_FDCWD,
        &t,
        AT_FDCWD,
        Some(&j),
        if_flag(i.flags, ImportFlags::FORCE, InstallFileFlags::REPLACE)
            | if_flag(
                i.flags,
                ImportFlags::SYNC,
                InstallFileFlags::SYNCFS | InstallFileFlags::GRACEFUL,
            ),
    )
    .map_err(|e| log_error_errno!(e, "Failed to move '{j}' into place"))?;
    jt.0 = None;

    log_info!("Mount stack written to '{j}'.");
    Ok(())
}

fn oci_pull_make_local(i: &mut OciPull) -> Result {
    oci_pull_save_mstack(i)?;

    if i.config.is_empty() || i.config == b"{}" {
        log_info!("Image has no configuration, not saving.");
    } else {
        oci_pull_save_nspawn_settings(i)?;
        oci_pull_save_oci_config(i)?;
    }
    Ok(())
}

/// Returns whether to go on, false if everything is done.
fn oci_pull_work(m: &mut Manager) -> Result<bool> {
    oci_pull_fetch_layers(m)?;
    if !oci_pull_is_done(m) {
        return Ok(true);
    }
    oci_pull_make_local(&mut m.oci)?;
    log_info!("Everything done.");
    Ok(false)
}

fn oci_pull_finish_unless_going_on(m: &mut Manager, r: Result<bool>) {
    match r {
        Ok(true) => (),
        Ok(false) => m.on_finished(Ok(())),
        Err(e) => m.on_finished(Err(e)),
    }
}

fn layer_finished(m: &mut Manager, j: JobIdx) -> Result<bool> {
    let job = &mut m.jobs[j];
    if let Some(e) = job.error {
        return Err(log_error_errno!(e, "Failed to retrieve layer file"));
    }
    job.close_disk_fd();

    let st = m.oci.layers.get_mut(&j).ok_or(Errno::EINVAL)?;
    wait_for_tar(&mut st.tar_pid)?;

    install_file(
        AT_FDCWD,
        st.temp_path.as_deref().ok_or(Errno::ENOENT)?,
        AT_FDCWD,
        Some(&st.final_path),
        InstallFileFlags::READ_ONLY | InstallFileFlags::GRACEFUL,
    )
    .map_err(|e| log_error_errno!(e, "Failed to rename final image name to {}", st.final_path))?;
    st.temp_path = None;

    m.oci.done_layer_jobs.push(j);
    m.oci.active_layer_jobs.retain(|a| *a != j);

    oci_pull_work(m)
}

fn oci_pull_job_on_finished_layer(m: &mut Manager, j: JobIdx) {
    let r = layer_finished(m, j);
    oci_pull_finish_unless_going_on(m, r);
}

/// Logs that `what` could not be downloaded, with a hint for HTTP 404.
fn retrieve_failed(e: Errno, what: &str) -> Errno {
    if e == Errno::ENOMEDIUM {
        log_full_errno_field!(LOG_ERR, e, "Failed to retrieve {what}. (Wrong URL?)")
    } else {
        log_error_errno!(e, "Failed to retrieve {what}")
    }
}

fn oci_pull_job_on_finished_config(m: &mut Manager, j: JobIdx) {
    let job = &mut m.jobs[j];
    let r = match job.error {
        Some(e) => Err(retrieve_failed(e, "config object")),
        None => {
            m.oci.config = std::mem::take(&mut job.payload);
            oci_pull_work(m)
        }
    };
    oci_pull_finish_unless_going_on(m, r);
}

fn bearer_token_finished(m: &mut Manager, j: JobIdx) -> Result {
    if let Some(e) = m.jobs[j].error {
        return Err(retrieve_failed(e, "bearer token"));
    }

    let v = pull_job_payload_as_json_object(m, j)?;
    let Some(tv) = v.get("token") else {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Bearer token lacks 'token' field."
        ));
    };
    let Some(token) = tv.as_str() else {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "'token' field of bearer token is not a string."
        ));
    };
    m.oci.bearer_token = Some(token.into());

    let manifest_job = m.oci.manifest_job.ok_or(Errno::EINVAL)?;
    m.jobs[manifest_job].set_bearer_token(token);
    pull_job_restart(m, manifest_job, None)
}

fn oci_pull_job_on_finished_bearer_token(m: &mut Manager, j: JobIdx) {
    let r = bearer_token_finished(m, j).map(|()| true);
    oci_pull_finish_unless_going_on(m, r);
}

fn make_bearer_token_url(realm: &str, service: &str, scope: &str) -> String {
    format!(
        "{realm}?service={}&scope={}",
        urlescape(service),
        urlescape(scope)
    )
}

/// The URL that gives us the token which the server asks for with this `WWW-Authenticate:` header.
fn parse_authentication_challenge(challenge: &str) -> Result<String> {
    let Some(e) = startswith_no_case(challenge, "bearer ") else {
        return Err(log_error_synthetic!(
            Errno::ENOKEY,
            "Authentication mechanism not recognized, cannot authenticate."
        ));
    };
    let l = strv_split_full(e.trim_start(), Some(","), ExtractFlags::KEEP_QUOTE)
        .map_err(|e| log_error_errno!(e, "Failed to split bearer token parameters"))?;

    let mut fields = [("realm=\"", None), ("scope=\"", None), ("service=\"", None)];
    for k in &l {
        let mut found = false;
        for (name, value) in &mut fields {
            let Some(v) = startswith_no_case(k, name) else {
                continue;
            };
            let Some(v) = v.strip_suffix('"') else {
                log_warning!("Field isn't quoted properly: {k}");
                continue;
            };
            *value = Some(v);
            found = true;
            break;
        }
        if !found {
            log_debug!("Ignoring bearer token challenge field: {k}");
        }
    }

    let [(_, Some(realm)), (_, Some(scope)), (_, Some(service))] = fields else {
        return Err(log_error_synthetic!(
            Errno::ENOKEY,
            "Incomplete bearer token fields"
        ));
    };
    if startswith_no_case(realm, "https://").is_none() {
        return Err(log_error_synthetic!(
            Errno::ENOKEY,
            "Authentication realm is not an URL, don't know how to proceed."
        ));
    }
    Ok(make_bearer_token_url(realm, service, scope))
}

fn oci_pull_process_authentication_challenge(m: &mut Manager, challenge: &str) -> Result {
    if startswith_no_case(challenge, "bearer ").is_some() && m.oci.bearer_token_job.is_some() {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Two bearer token challenges requested, refusing."
        ));
    }
    let url = parse_authentication_challenge(challenge)?;

    let j = pull_job_new(m, &url);
    m.oci.bearer_token_job = Some(j);
    let job = &mut m.jobs[j];
    job.on_finished = Some(oci_pull_job_on_finished_bearer_token);
    job.description = Some(format!("Bearer token ({url})"));
    pull_job_begin(m, j)
}

fn manifest_finished(m: &mut Manager, j: JobIdx) -> Result<bool> {
    let job = &m.jobs[j];
    if let Some(e) = job.error {
        if e != Errno::ENOKEY {
            return Err(retrieve_failed(e, "manifest/index file"));
        }
        // HTTP 401
        let Some(challenge) = job.authentication_challenge.clone() else {
            return Err(log_full_errno_field!(
                LOG_ERR,
                e,
                "Failed to retrieve manifest/index file. (Needing authentication.)"
            ));
        };
        return oci_pull_process_authentication_challenge(m, &challenge).map(|()| true);
    }

    match job.content_type.as_deref() {
        // Without a type we take it for a manifest. This is so for file:// URLs, which are good for tests.
        Some("application/vnd.oci.image.manifest.v1+json") | None => {
            oci_pull_process_manifest(m, j)
        }
        Some("application/vnd.oci.image.index.v1+json") => {
            if m.oci.refuse_index {
                return Err(log_error_synthetic!(
                    Errno::EPROTO,
                    "Already processed an OCI index, refusing to process another one."
                ));
            }
            m.oci.refuse_index = true;
            oci_pull_process_index(m, j).map(|()| true)
        }
        Some(t) => Err(log_error_synthetic!(
            Errno::EPROTO,
            "Unexpected content type '{t}', refusing."
        )),
    }
}

fn oci_pull_job_on_finished_manifest(m: &mut Manager, j: JobIdx) {
    let r = manifest_finished(m, j);
    oci_pull_finish_unless_going_on(m, r);
}

pub fn oci_pull_start(
    m: &mut Manager,
    ref_: &str,
    local: Option<&str>,
    flags: ImportFlags,
) -> Result {
    let mut r = oci_ref_parse(ref_)?;
    let mut protocol = None;
    oci_ref_normalize(&mut protocol, &mut r.registry, &mut r.image, &mut r.tag)?;

    if local.is_some_and(|l| !import_validate_local(l, flags)) {
        return Err(Errno::EINVAL);
    }
    if m.oci.manifest_job.is_some() {
        return Err(Errno::EBUSY);
    }

    let i = &mut m.oci;
    i.protocol = protocol.unwrap_or_default();
    i.repository = r.registry.unwrap_or_default();
    i.image = r.image;
    i.tag = r.tag.unwrap_or_default();
    i.local = local.map(Into::into);
    i.flags = flags;

    let url = oci_make_manifest_url(&i.protocol, &i.repository, &i.image, &i.tag);
    let j = pull_job_new(m, &url);
    m.oci.manifest_job = Some(j);
    let job = &mut m.jobs[j];
    job.set_accept(&[
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.oci.image.index.v1+json",
    ]);
    job.on_finished = Some(oci_pull_job_on_finished_manifest);
    job.description = Some(format!("Image Index ({url})"));
    pull_job_begin(m, j)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn challenges() {
        let parse = parse_authentication_challenge;
        assert_eq!(
            parse(r#"Bearer realm="https://a.b/token",service="a b",scope="repository:x/y:pull""#),
            Ok("https://a.b/token?service=a%20b&scope=repository%3ax%2fy%3apull".into())
        );
        assert_eq!(
            parse(r#"bearer  Scope="b",foo=1,SERVICE="a",realm="HTTPS://x""#),
            Ok("HTTPS://x?service=a&scope=b".into())
        );
        for challenge in [
            "Basic realm=\"x\"",
            r#"Bearer realm="https://x",service="a""#,
            r#"Bearer realm="https://x",service="a",scope=b"#,
            r#"Bearer realm="http://x",service="a",scope="b""#,
        ] {
            assert_eq!(parse(challenge), Err(Errno::ENOKEY), "{challenge}");
        }
    }

    #[test]
    fn settings() {
        const HEAD: &str = "# Generated from OCI configuration object\n[Exec]\nBoot=no\n";
        assert_eq!(
            nspawn_settings(Some(&json!({
                "User": "waldo",
                "Env": ["A=b c", "B=\t", "A=2"],
                "Entrypoint": ["/bin/sh", "-c"],
                "Cmd": ["echo \"x\"", ""],
                "WorkingDir": "/srv",
                "StopSignal": "SIGINT",
                "Labels": {},
            }))),
            Ok(format!(
                "{HEAD}KillSignal=INT\nUser=waldo\nWorkingDirectory=/srv\nEnvironment=A=2\nEnvironment=B=\\t\n\
                 Parameters=/bin/sh -c \"echo \\\"x\\\"\" \"\"\n"
            ))
        );
        for config in [
            json!({}),
            json!({"User": "", "WorkingDir": ""}),
            json!({"User": "root", "WorkingDir": "//"}),
        ] {
            assert_eq!(
                nspawn_settings(Some(&config)),
                Ok(format!("{HEAD}KillSignal=TERM\n")),
                "{config}"
            );
        }
        assert_eq!(nspawn_settings(Some(&Value::Null)), Err(Errno::EINVAL));
        assert_eq!(
            nspawn_settings(None),
            Ok(format!("{HEAD}KillSignal=TERM\n"))
        );
        assert_eq!(
            nspawn_settings(Some(&json!({"Env": ["foo"]}))),
            Err(Errno::EINVAL)
        );
    }

    #[test]
    fn index_entries() {
        let digest = format!("sha256:{}", "00".repeat(32));
        let entry = |platform: Value| {
            json_dispatch_oci_index_entry(&json!({
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": digest,
                "size": 7,
                "platform": platform,
            }))
            .unwrap()
            .unwrap()
        };
        assert!(oci_index_entry_match(&entry(json!({}))));
        assert!(!oci_index_entry_match(&entry(json!({"os": "windows"}))));
        assert!(!oci_index_entry_match(&entry(
            json!({"os": "linux", "architecture": "waldo"})
        )));

        let other = json!({"mediaType": "x/y", "digest": digest, "size": 7});
        assert!(json_dispatch_oci_index_entry(&other).unwrap().is_none());
        let short = json!({"mediaType": "x/y", "digest": "sha256:00", "size": 7});
        assert_eq!(
            json_dispatch_oci_index_entry(&short).err(),
            Some(Errno::EINVAL)
        );
    }

    #[test]
    fn manifest_configurations() {
        let config = |data: &str, size: u64, digest: &[u8]| {
            json_dispatch_oci_manifest_config(&json!({
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": oci_digest_string(digest),
                "size": size,
                "data": data,
            }))
            .map(|c| c.data)
        };
        let digest = sha256_direct(b"{}");
        assert_eq!(config("e30=", 2, &digest), Ok(b"{}".to_vec()));
        assert_eq!(config("e30=", 3, &digest), Err(Errno::EBADMSG));
        assert_eq!(config("e30=", 2, &[0; 32]), Err(Errno::EBADMSG));
    }
}
