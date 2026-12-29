//! Services that we announce by mDNS, from `.dnssd` files and by the bus.

use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_parser::{
    ConfigItem, ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_ip_port,
    config_parse_many, config_parse_uint16,
};
use sd_basic::constants::conf_paths;
use sd_basic::extract_word::{ExtractFlags, extract_first_word_bytes};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::path_util::path_extract_filename;
use sd_basic::specifier::{
    Specifier, SpecifierCallback, SpecifierData, specifier_architecture, specifier_boot_id,
    specifier_hostname, specifier_kernel_release, specifier_machine_id, specifier_os_build_id,
    specifier_os_id, specifier_os_variant_id, specifier_os_version_id, specifier_printf,
};
use sd_basic::utf8::ascii_is_valid;
use sd_basic::{conf_log, conf_log_errno, conf_log_errno_field};
use sd_bus::bus_internal::bus_path_encode;
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add};
use sd_dns::dns_def::DNS_LABEL_MAX;
use sd_dns::dns_domain::{
    DnsLabelFlags, dns_name_concat, dns_name_equal, dns_service_name_is_valid,
    dns_subtype_name_is_valid, dnssd_srv_type_is_valid,
};
use sd_dns::dns_rr::{
    DnsRData, DnsTxtItem, Srv, dns_resource_key_is_dnssd_ptr, dns_resource_record_new_full,
    dns_txt_item_new_empty,
};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT};

use crate::conf::ResolveConfigSource;
use crate::dns_scope::dns_scope_send_goodbye;
use crate::dns_zone::{DnsZoneItemState, MDNS_DEFAULT_TTL, dns_zone_get, dns_zone_remove_rr};
use crate::manager::manager_refresh_rrs;
use crate::prelude::*;

/// `DNSSD_SERVICE_DIRS`, below each of the directories for configuration.
const DNSSD_SERVICE_DIR: &str = "systemd/dnssd";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsTxtItemType {
    Text,
    Data,
}

#[derive(Default)]
pub struct DnssdTxtData {
    pub rr: Ptr<DnsResourceRecord>,
    pub txts: Vec<DnsTxtItem>,
}

/// It is filled in before it is shared.
#[derive(Default)]
pub struct DnssdRegisteredService {
    /// Of the file, `None` if it came by the bus.
    pub path: Option<String>,
    pub id: String,
    /// Another name is chosen if somebody else has the same one, see `manager_next_dnssd_names()`.
    pub name_template: RefCell<Option<String>>,
    pub type_: Option<String>,
    pub subtype: Option<String>,
    pub port: u16,
    pub priority: u16,
    pub weight: u16,

    pub ptr_rr: Ptr<DnsResourceRecord>,
    pub sub_ptr_rr: Ptr<DnsResourceRecord>,
    pub srv_rr: Ptr<DnsResourceRecord>,

    /// RFC 6763 Section 6.8 allows several TXT records.
    pub txt_data_items: Vec<DnssdTxtData>,

    /// The client that registered it. When it leaves the bus, the service goes as well.
    pub bus_track: RefCell<Option<BusTrack>>,

    pub config_source: ResolveConfigSource,

    pub withdrawn: Cell<bool>,
    pub originator: libc::uid_t,
}

impl DnssdRegisteredService {
    /// Those that there are: PTR, selective PTR, SRV and all TXT.
    pub fn records(&self) -> Vec<Rc<DnsResourceRecord>> {
        [&self.ptr_rr, &self.sub_ptr_rr, &self.srv_rr]
            .into_iter()
            .chain(self.txt_data_items.iter().map(|t| &t.rr))
            .filter_map(Ptr::get)
            .collect()
    }
}

/// A service that the manager does not know yet needs not be freed, it only has to be dropped.
pub fn dnssd_registered_service_free(m: &mut Manager, service: &Rc<DnssdRegisteredService>) {
    if same(m.dnssd_registered_services.get(&service.id), Some(service)) {
        m.dnssd_registered_services.shift_remove(&service.id);
    }

    service.bus_track.take();
}

/// The goodbye is only about those records of the service that we asserted ownership of: which are established in the scope's
/// zone, or verified again, during which they are still served. Not about those which are still being probed, were withdrawn
/// after a conflict, or were never published in this scope in the first place.
fn dnssd_registered_service_make_goodbye(
    service: &DnssdRegisteredService,
    scope: &DnsScope,
) -> Result<DnsAnswer> {
    let mut answer = DnsAnswer::default();

    for rr in service.records() {
        let established = dns_zone_get(&scope.zone, &rr).is_some_and(|i| {
            matches!(
                i.state.get(),
                DnsZoneItemState::Established | DnsZoneItemState::Verifying
            )
        });
        if !established {
            continue;
        }

        let mut flags = DnsAnswerFlags::GOODBYE;
        flags.set(
            DnsAnswerFlags::CACHE_FLUSH,
            !dns_resource_key_is_dnssd_ptr(&rr.key),
        );
        dns_answer_add(&mut answer, &rr, 0, flags, None)?;
    }

    Ok(answer)
}

/// Takes the service out of service: sends goodbye messages for it, removes its RRs from all mDNS zones, and drops it from the
/// manager.
pub fn dnssd_registered_service_unregister(m: &mut Manager, service: &Rc<DnssdRegisteredService>) {
    for l in m.links() {
        for scope in [l.mdns_ipv4_scope.get(), l.mdns_ipv6_scope.get()]
            .into_iter()
            .flatten()
        {
            if let Err(r) = dnssd_registered_service_make_goodbye(service, &scope)
                .and_then(|goodbye| dns_scope_send_goodbye(m, &scope, &goodbye))
            {
                log_warning_errno!(r, "Failed to send goodbye messages, ignoring");
            }

            for rr in service.records() {
                dns_zone_remove_rr(m, &scope.zone, Some(&rr));
            }
        }
    }

    // The manager has to forget the service first, or else its records would simply be added again.
    dnssd_registered_service_free(m, service);

    manager_refresh_rrs(m);
}

/// Of the services of the manager.
pub fn dnssd_registered_service_clear_on_reload(m: &mut Manager) {
    let services: Vec<_> = m.dnssd_registered_services.values().cloned().collect();
    for service in services {
        if service.config_source == ResolveConfigSource::File {
            dnssd_registered_service_free(m, &service);
        }
    }
}

fn dnssd_id_from_path(path: &str) -> Result<String> {
    path_extract_filename(path)?
        .strip_suffix(".dnssd")
        .map(str::to_owned)
        .ok_or(Errno::EINVAL)
}

fn dnssd_registered_service_load(manager: &mut Manager, dirs: &[&str], path: &str) -> Result {
    let id = dnssd_id_from_path(path)
        .map_err(|r| log_error_errno!(r, "Failed to extract DNS-SD service id from filename"))?;
    let dropin_dirname = format!("{id}.dnssd.d");

    let mut service = DnssdRegisteredService {
        path: Some(path.into()),
        id,
        ..Default::default()
    };

    config_parse_many(
        &[path.into()],
        dirs,
        &dropin_dirname,
        Some(&["Service"]),
        &resolved_dnssd_gperf_lookup,
        ConfigParseFlags::WARN,
        &mut service,
    )?;

    if service.name_template.borrow().is_none() {
        log_error!("{} doesn't define service instance name", service.id);
        return Err(Errno::EINVAL);
    }

    if service.type_.is_none() {
        log_error!("{} doesn't define service type", service.id);
        return Err(Errno::EINVAL);
    }

    if service.txt_data_items.is_empty() {
        service.txt_data_items.push(DnssdTxtData {
            txts: dns_txt_item_new_empty(),
            ..Default::default()
        });
    }

    if manager.dnssd_registered_services.contains_key(&service.id) {
        return Err(Errno::EEXIST);
    }
    let service = Rc::new(service);
    manager
        .dnssd_registered_services
        .insert(service.id.clone(), service.clone());

    dnssd_update_rrs(manager, &service).inspect_err(|_| {
        dnssd_registered_service_free(manager, &service);
    })
}

fn specifier_dnssd_hostname(
    _specifier: char,
    _data: SpecifierData<'_>,
    _root: Option<&str>,
    m: &Manager,
) -> Result<Option<String>> {
    Ok(m.llmnr_hostname.clone())
}

fn specifier_table<U: ?Sized>(hostname: SpecifierCallback<U>) -> [Specifier<'static, U>; 9] {
    [
        Specifier::plain('a', specifier_architecture),
        Specifier::plain('b', specifier_boot_id),
        Specifier::plain('B', specifier_os_build_id),
        Specifier::plain('H', hostname),
        Specifier::plain('m', specifier_machine_id),
        Specifier::plain('o', specifier_os_id),
        Specifier::plain('v', specifier_kernel_release),
        Specifier::plain('w', specifier_os_version_id),
        Specifier::plain('W', specifier_os_variant_id),
    ]
}

pub fn dnssd_render_instance_name(m: &Manager, s: &DnssdRegisteredService) -> Result<String> {
    let name = specifier_printf(
        s.name_template.borrow().as_deref().ok_or(Errno::EINVAL)?,
        DNS_LABEL_MAX,
        &specifier_table(specifier_dnssd_hostname),
        None,
        m,
    )
    .map_err(|r| log_debug_errno!(r, "Failed to replace specifiers"))?;

    if !dns_service_name_is_valid(&name) {
        log_debug!("Service instance name '{name}' is invalid.");
        return Err(Errno::EINVAL);
    }

    Ok(name)
}

pub fn dnssd_load(manager: &mut Manager) -> Result {
    load_from(manager, &conf_paths(DNSSD_SERVICE_DIR))
}

fn load_from(manager: &mut Manager, dirs: &[String]) -> Result {
    if manager.mdns_support != ResolveSupport::Yes {
        return Ok(());
    }

    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    let files = conf_files_list_strv(Some(".dnssd"), None, ConfFilesFlags::WARN, &dirs)
        .map_err(|r| log_error_errno!(r, "Failed to enumerate .dnssd files"))?;

    for f in files.iter().rev() {
        if let Err(r) = dnssd_registered_service_load(manager, &dirs, f) {
            log_warning_errno!(r, "Failed to load '{f}'");
        }
    }

    Ok(())
}

pub fn dnssd_update_rrs(m: &Manager, s: &DnssdRegisteredService) -> Result {
    s.ptr_rr.take();
    s.sub_ptr_rr.take();
    s.srv_rr.take();
    for txt_data in &s.txt_data_items {
        txt_data.rr.take();
    }

    let concat = |a: &str, b: &str| dns_name_concat(Some(a), Some(b), DnsLabelFlags::empty());
    let n = dnssd_render_instance_name(m, s)?;
    let service_name = concat(s.type_.as_deref().ok_or(Errno::EINVAL)?, "local")?;
    let full_name = concat(&n, &service_name)?;
    let selective_name = match &s.subtype {
        Some(subtype) => Some(concat(subtype, &concat("_sub", &service_name)?)?),
        None => None,
    };

    let new = |type_: u16, name: &str, rdata: DnsRData| {
        let rr = dns_resource_record_new_full(DNS_CLASS_IN, type_, name, rdata);
        rr.ttl.set(MDNS_DEFAULT_TTL);
        Some(rr)
    };

    for txt_data in &s.txt_data_items {
        txt_data.rr.set(new(
            DNS_TYPE_TXT,
            &full_name,
            DnsRData::Txt(txt_data.txts.clone()),
        ));
    }

    s.ptr_rr.set(new(
        DNS_TYPE_PTR,
        &service_name,
        DnsRData::Ptr(full_name.clone()),
    ));

    if let Some(selective_name) = selective_name {
        s.sub_ptr_rr.set(new(
            DNS_TYPE_PTR,
            &selective_name,
            DnsRData::Ptr(full_name.clone()),
        ));
    }

    s.srv_rr.set(new(
        DNS_TYPE_SRV,
        &full_name,
        DnsRData::Srv(Srv {
            name: m.mdns_hostname.clone().unwrap_or_default(),
            priority: s.priority,
            weight: s.weight,
            port: s.port,
        }),
    ));

    Ok(())
}

pub fn dnssd_txt_item_new_from_string(key: &str, value: Option<&str>) -> DnsTxtItem {
    dnssd_txt_item_new_from_data(key, value.unwrap_or_default().as_bytes())
}

pub fn dnssd_txt_item_new_from_data(key: &str, data: &[u8]) -> DnsTxtItem {
    let mut item = key.as_bytes().to_vec();
    if !data.is_empty() {
        item.push(b'=');
        item.extend_from_slice(data);
    }
    item
}

pub fn dnssd_signal_conflict(manager: &mut Manager, name: &str) -> Result {
    let Some(bus) = manager.daemon.bus().filter(|bus| bus.is_ready()) else {
        return Ok(());
    };

    let service = manager.dnssd_registered_services.values().find(|s| {
        !s.withdrawn.get()
            && s.srv_rr
                .get()
                .is_some_and(|rr| dns_name_equal(rr.key.name(), name) == Ok(true))
    });
    let Some(s) = service else { return Ok(()) };

    s.withdrawn.set(true);

    let path = bus_path_encode("/org/freedesktop/resolve1/dnssd", &s.id)
        .map_err(|r| log_error_errno!(r, "Can't get D-BUS object path"))?;

    bus.emit_signal(
        &path,
        "org.freedesktop.resolve1.DnssdService",
        "Conflicted",
        &(),
    )
    .map_err(|r| log_error_errno!(r, "Cannot emit signal"))
}

sd_basic::config_items! {
    fn dnssd_items(s: &mut DnssdRegisteredService) {
        "Service.Name": config_parse_dnssd_name;
        "Service.Type": config_parse_dnssd_type;
        "Service.SubType": config_parse_dnssd_subtype;
        "Service.Port": config_parse_ip_port => s.port;
        "Service.Priority": config_parse_uint16 => s.priority;
        "Service.Weight": config_parse_uint16 => s.weight;
        "Service.TxtText": config_parse_dnssd_txt, DnsTxtItemType::Text as i32;
        "Service.TxtData": config_parse_dnssd_txt, DnsTxtItemType::Data as i32;
    }
}

pub fn resolved_dnssd_gperf_lookup(
    section: Option<&str>,
    lvalue: &str,
) -> Option<ConfigItem<DnssdRegisteredService>> {
    config_item_perf_lookup(dnssd_items)(section, lvalue)
}

pub fn config_parse_dnssd_name(
    c: &ParseContext<'_>,
    s: &mut DnssdRegisteredService,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        s.name_template.take();
        return Ok(true);
    }

    // Only a test: later dnssd_render_instance_name() puts in the hostname that we use.
    let table = specifier_table::<()>(specifier_hostname);
    let name = match specifier_printf(c.rvalue, DNS_LABEL_MAX, &table, None, &()) {
        Ok(name) => name,
        Err(r) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                r,
                "Invalid service instance name template '{}', ignoring assignment",
                c.rvalue
            );
            return Ok(false);
        }
    };

    if !dns_service_name_is_valid(&name) {
        conf_log!(
            c,
            LOG_WARNING,
            "Service instance name template '{}' renders to invalid name '{name}'. Ignoring assignment.",
            c.rvalue
        );
        return Ok(false);
    }

    s.name_template.replace(Some(c.rvalue.into()));
    Ok(true)
}

pub fn config_parse_dnssd_type(
    c: &ParseContext<'_>,
    s: &mut DnssdRegisteredService,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        s.type_ = None;
        return Ok(true);
    }

    if !dnssd_srv_type_is_valid(c.rvalue) {
        conf_log!(c, LOG_WARNING, "Service type is invalid. Ignoring.");
        return Ok(false);
    }

    s.type_ = Some(c.rvalue.into());
    Ok(true)
}

pub fn config_parse_dnssd_subtype(
    c: &ParseContext<'_>,
    s: &mut DnssdRegisteredService,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        s.subtype = None;
        return Ok(true);
    }

    if !dns_subtype_name_is_valid(c.rvalue) {
        conf_log!(c, LOG_WARNING, "Service subtype is invalid. Ignoring.");
        return Ok(false);
    }

    s.subtype = Some(c.rvalue.into());
    Ok(true)
}

/// Every assignment is a TXT record of its own, the latest is the first one.
pub fn config_parse_dnssd_txt(
    c: &ParseContext<'_>,
    s: &mut DnssdRegisteredService,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        s.txt_data_items.clear();
        return Ok(true);
    }

    let mut txts = Vec::new();
    let mut rvalue = Some(c.rvalue);
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_RELAX;
    loop {
        // Escape sequences can stand for any byte, also for such that are not UTF-8.
        let word = match extract_first_word_bytes(&mut rvalue, None, flags) {
            Ok(Some(word)) => word,
            Ok(None) => break,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid syntax, ignoring: {}",
                    rvalue.unwrap_or_default()
                );
                return Ok(false);
            }
        };

        let mut parts = word.splitn(2, |b| *b == b'=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();

        let Some(key) = str::from_utf8(key).ok().filter(|key| ascii_is_valid(key)) else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid key, ignoring: {}",
                String::from_utf8_lossy(key)
            );
            continue;
        };

        if c.ltype == DnsTxtItemType::Data as i32 {
            let decoded = match unbase64mem(value) {
                Ok(v) => v,
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Invalid base64 encoding, ignoring: {}",
                        String::from_utf8_lossy(value)
                    );
                    continue;
                }
            };
            txts.push(dnssd_txt_item_new_from_data(key, &decoded));
        } else {
            txts.push(dnssd_txt_item_new_from_data(key, value));
        }
    }

    if !txts.is_empty() {
        s.txt_data_items.insert(
            0,
            DnssdTxtData {
                txts,
                ..Default::default()
            },
        );
    }

    Ok(true)
}

#[cfg(test)]
#[path = "tests/dnssd.rs"]
mod tests;
