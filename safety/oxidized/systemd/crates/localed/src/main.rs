//! systemd-localed: `src/locale/localed.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
    suggested: "libxkbcommon.so.0";
}

mod localed_util;
mod xkbcommon_util;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::constants::DEFAULT_EXIT_USEC;
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::errno::strerror;
use sd_basic::label_util::mac_init;
use sd_basic::locale_setup::{
    locale_context_build_env, locale_context_equal, locale_context_merge, locale_context_save,
    locale_context_take,
};
use sd_basic::locale_util::{
    LocaleVariable, LocaleVariables, locale_is_installed, locale_is_valid,
    locale_variables_simplify,
};
use sd_basic::log::LOG_ERR;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::vconsole_util::{
    VCContext, X11Context, find_language_fallback, vc_context_empty_to_null, vc_context_isempty,
    vconsole_convert_to_x11, x11_context_empty_to_null, x11_context_isempty,
    x11_convert_to_vconsole,
};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_notice, log_warning_errno,
};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE, SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::names::{SD_BUS_ERROR_FAILED, SD_BUS_ERROR_INVALID_ARGS};
use sd_bus::{Bus, BusResult, Error, Message, Vtable};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_service_manager_reload;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_daemon_shared::bus_event::{
    bus_attach_event, bus_emit_properties_changed, bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;
use sd_daemon_shared::daemon::{
    bus_event_loop_with_idle, bus_set_exit_on_disconnect, set_signal_exit,
};
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{Daemon, application};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};

use localed_util::{
    Settings, vc_context_verify_and_warn, x11_context_verify, x11_context_verify_and_warn,
};

const PATH: &str = "/org/freedesktop/locale1";
const INTERFACE: &str = "org.freedesktop.locale1";

/// Iterations of the event loop in which the files were looked at, i.e. for which message: for several properties at
/// once, that is once.
#[derive(Default)]
struct ReadAt {
    locale: Option<u64>,
    vconsole: Option<u64>,
    x11: Option<u64>,
}

struct Context {
    daemon: Daemon<Context>,
    settings: Settings,
    read_at: ReadAt,
}

application!(Context, daemon);

impl Context {
    fn locale_read_data(&mut self) -> Result {
        let iteration = Some(self.daemon.event.iteration());
        if std::mem::replace(&mut self.read_at.locale, iteration) == iteration {
            return Ok(());
        }
        self.settings.locale_read_data()
    }

    fn vconsole_read_data(&mut self) -> Result {
        let iteration = Some(self.daemon.event.iteration());
        if std::mem::replace(&mut self.read_at.vconsole, iteration) == iteration {
            return Ok(());
        }
        self.settings.vconsole_read_data()
    }

    fn x11_read_data(&mut self) -> Result {
        let iteration = Some(self.daemon.event.iteration());
        if std::mem::replace(&mut self.read_at.x11, iteration) == iteration {
            return Ok(());
        }
        self.settings.x11_read_data()
    }
}

fn vconsole_reload(bus: &Bus) {
    if let Err(e) = bus_call_method(
        bus,
        &BUS_SYSTEMD_MGR,
        "RestartUnit",
        &("systemd-vconsole-setup.service", "replace"),
    ) {
        log_error_synthetic!(
            e.errno(),
            "Failed to issue method call: {}",
            e.bus_error_message()
        );
    }
}

// Properties

fn property_get_locale(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    c.locale_read_data()?;
    let (l, _) = locale_context_build_env(&c.settings.locale)?;
    Ok(reply.append(&l)?)
}

fn append_string(reply: &mut Message, s: &Option<String>) -> BusResult {
    Ok(reply.append(s.as_deref().unwrap_or(""))?)
}

fn property_get_vconsole_keymap(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    c.vconsole_read_data()?;
    append_string(reply, &c.settings.vc.keymap)
}

fn property_get_vconsole_keymap_toggle(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    c.vconsole_read_data()?;
    append_string(reply, &c.settings.vc.toggle)
}

fn get_xkb(c: &mut Context) -> Result<&X11Context> {
    c.vconsole_read_data()?;
    c.x11_read_data()?;
    Ok(c.settings.x11())
}

fn property_get_x11_layout(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    append_string(reply, &get_xkb(c)?.layout)
}

fn property_get_x11_model(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    append_string(reply, &get_xkb(c)?.model)
}

fn property_get_x11_variant(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    append_string(reply, &get_xkb(c)?.variant)
}

fn property_get_x11_options(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    append_string(reply, &get_xkb(c)?.options)
}

// Methods

fn invalid_args(message: String) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// Logs the failure and turns it into the reply.
fn failed(e: Errno, what: &str) -> Error {
    log_error_errno!(e, "{what}");
    Error::from_errno(e, format!("{what}: {}", strerror(e)))
}

fn verify(c: &mut Context, m: &Message, action: &str, interactive: bool) -> BusResult<bool> {
    let flags = if interactive {
        PolkitFlags::ALLOW_INTERACTIVE
    } else {
        PolkitFlags::empty()
    };
    Ok(bus_verify_polkit_async_full(c, m, action, &[], None, flags)?.is_some())
}

fn process_locale_list_item(assignment: &str, new_locale: &mut LocaleVariables) -> BusResult {
    let parsed = assignment
        .split_once('=')
        .and_then(|(name, e)| Some((LocaleVariable::from_string(name)?, e)));
    let (p, e) = parsed.ok_or_else(|| {
        invalid_args(format!(
            "Locale assignment {assignment} not valid, refusing."
        ))
    })?;
    if !locale_is_valid(e) {
        return Err(invalid_args(format!("Locale {e} is not valid, refusing.")));
    }
    if !locale_is_installed(e).unwrap_or(false) {
        return Err(invalid_args(format!("Locale {e} not installed, refusing.")));
    }
    let l = &mut new_locale[p as usize];
    if l.is_some() {
        return Err(invalid_args(format!(
            "Locale variable {p} set twice, refusing."
        )));
    }
    *l = Some(e.into());
    Ok(())
}

/// The locale is expected to be installed. Upstream can run locale-gen(8) as Debian has it, if told so when it is built.
fn method_set_locale(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let l = m.read_strv().map_err(bus_log_parse_error)?;
    let interactive: bool = m.read().map_err(bus_log_parse_error)?;

    let mut new_locale = LocaleVariables::default();
    match l.as_slice() {
        // A single locale is short for the one of LANG=.
        [lang] if !lang.contains('=') => {
            if !locale_is_valid(lang) {
                return Err(invalid_args(format!(
                    "Invalid locale specification: {lang}"
                )));
            }
            if !locale_is_installed(lang).unwrap_or(false) {
                return Err(invalid_args(format!(
                    "Specified locale is not installed: {lang}"
                )));
            }
            new_locale[LocaleVariable::Lang as usize] = Some((*lang).into());
        }
        l => l
            .iter()
            .try_for_each(|i| process_locale_list_item(i, &mut new_locale))?,
    }

    // Some languages are better replaced by a related one than by English where there is no translation.
    let is_set = |l: &Option<String>| l.as_ref().is_some_and(|l| !l.is_empty());
    if let Some(lang) = new_locale[LocaleVariable::Lang as usize]
        .clone()
        .filter(|l| !l.is_empty())
        && !is_set(&new_locale[LocaleVariable::Language as usize])
        && let Ok(Some(language)) = find_language_fallback(&lang)
    {
        log_debug!("Converted LANG={lang} to LANGUAGE={language}");
        new_locale[LocaleVariable::Language as usize] = Some(language);
    }

    c.locale_read_data().map_err(|e| {
        log_error_errno!(e, "Failed to read locale data");
        Error::new(SD_BUS_ERROR_FAILED, "Failed to read locale data")
    })?;
    locale_context_merge(&c.settings.locale, &mut new_locale);
    locale_variables_simplify(&mut new_locale);
    if locale_context_equal(&c.settings.locale, &new_locale) {
        log_debug!("Locale settings were not modified.");
        return Ok(m.reply_method_return(&())?);
    }

    if !verify(c, m, "org.freedesktop.locale1.set-locale", interactive)? {
        return Ok(());
    }

    locale_context_take(&mut c.settings.locale, new_locale);
    let (l_set, _) = locale_context_save(&mut c.settings.locale)
        .map_err(|e| failed(e, "Failed to set locale"))?;

    // The service manager passes the locale on to new services.
    let bus = m.bus().ok_or(Errno::ENOTCONN)?;
    let _ = bus_service_manager_reload(&bus);

    if l_set.is_empty() {
        log_info!("Changed locale to unset.");
    } else {
        log_info!("Changed locale to {}.", l_set.join(", "));
    }
    bus_emit_properties_changed(c, &bus, PATH, INTERFACE, &["Locale"]);
    Ok(m.reply_method_return(&())?)
}

fn non_null(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("")
}

const X11_PROPERTIES: [&str; 4] = ["X11Layout", "X11Model", "X11Variant", "X11Options"];

fn method_set_vc_keyboard(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let (keymap, toggle, convert, interactive): (String, String, bool, bool) =
        m.read_args().map_err(bus_log_parse_error)?;
    let mut new = VCContext {
        keymap: Some(keymap),
        toggle: Some(toggle),
    };
    vc_context_empty_to_null(&mut new);
    vc_context_verify_and_warn(&new, LOG_ERR)?;

    c.vconsole_read_data()
        .map_err(|e| failed(e, "Failed to read virtual console keymap data"))?;
    c.x11_read_data()
        .map_err(|e| failed(e, "Failed to read X11 keyboard layout data"))?;

    let s = &c.settings;
    // Both files shall have the same layout. Without conversion that is the one there is.
    let x11 = if convert {
        let converted = vconsole_convert_to_x11(&new, Some(&x11_context_verify))
            .map_err(|e| failed(e, "Failed to convert keymap data"))?;
        if x11_context_isempty(&converted) {
            log_notice!(
                "No conversion found for virtual console keymap \"{}\".",
                non_null(&new.keymap)
            );
        } else {
            log_info!(
                "The virtual console keymap '{}' is converted to X11 keyboard layout '{}' model '{}' variant '{}' \
                 options '{}'",
                non_null(&new.keymap),
                non_null(&converted.layout),
                non_null(&converted.model),
                non_null(&converted.variant),
                non_null(&converted.options)
            );
        }
        converted
    } else {
        s.x11().clone()
    };
    let x_needs_update = s.x11_from_vc != x11 || s.x11_from_xorg != x11;

    if s.vc == new && !x_needs_update {
        return Ok(m.reply_method_return(&())?);
    }
    if !verify(c, m, "org.freedesktop.locale1.set-keyboard", interactive)? {
        return Ok(());
    }

    let s = &mut c.settings;
    s.vc = new;
    if x_needs_update {
        s.x11_from_vc = x11.clone();
        s.x11_from_xorg = x11;
    }
    if let Err(e) = s.vconsole_write_data() {
        log_warning_errno!(e, "Failed to write virtual console keymap, ignoring");
    }
    if x_needs_update && let Err(e) = s.x11_write_data() {
        log_warning_errno!(e, "Failed to write X11 keyboard layout, ignoring");
    }
    log_info!(
        "Changed virtual console keymap to '{}' toggle '{}'",
        non_null(&s.vc.keymap),
        non_null(&s.vc.toggle)
    );

    let bus = m.bus().ok_or(Errno::ENOTCONN)?;
    vconsole_reload(&bus);
    let mut changed = vec!["VConsoleKeymap", "VConsoleKeymapToggle"];
    if x_needs_update {
        changed.extend(X11_PROPERTIES);
    }
    bus_emit_properties_changed(c, &bus, PATH, INTERFACE, &changed);
    Ok(m.reply_method_return(&())?)
}

fn method_set_x11_keyboard(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let (layout, model, variant, options, convert, interactive): (
        String,
        String,
        String,
        String,
        bool,
        bool,
    ) = m.read_args().map_err(bus_log_parse_error)?;
    let mut new = X11Context {
        layout: Some(layout),
        model: Some(model),
        variant: Some(variant),
        options: Some(options),
    };
    x11_context_empty_to_null(&mut new);
    x11_context_verify_and_warn(&new, LOG_ERR)?;

    c.vconsole_read_data()
        .map_err(|e| failed(e, "Failed to read virtual console keymap data"))?;
    c.x11_read_data().map_err(|e| {
        log_error_errno!(e, "Failed to read x11 keyboard layout data");
        Error::new(
            SD_BUS_ERROR_FAILED,
            "Failed to read x11 keyboard layout data",
        )
    })?;

    let s = &c.settings;
    let mut vc = None;
    if convert {
        let converted = x11_convert_to_vconsole(&new)
            .map_err(|e| failed(e, "Failed to convert keymap data"))?;
        if vc_context_isempty(&converted) {
            log_notice!(
                "No conversion to virtual console map found for \"{}\".",
                non_null(&new.layout)
            );
        } else {
            log_info!(
                "The X11 keyboard layout '{}' is converted to virtual console keymap '{}'",
                non_null(&new.layout),
                non_null(&converted.keymap)
            );
        }
        vc = Some(converted).filter(|converted| s.vc != *converted);
    }

    if s.x11_from_vc == new && s.x11_from_xorg == new && vc.is_none() {
        return Ok(m.reply_method_return(&())?);
    }
    if !verify(c, m, "org.freedesktop.locale1.set-keyboard", interactive)? {
        return Ok(());
    }

    let s = &mut c.settings;
    s.x11_from_vc = new.clone();
    s.x11_from_xorg = new.clone();
    let convert = vc.is_some();
    if let Some(vc) = vc {
        s.vc = vc;
    }
    if let Err(e) = s.vconsole_write_data() {
        log_warning_errno!(e, "Failed to update vconsole.conf, ignoring");
    }
    if let Err(e) = s.x11_write_data() {
        log_warning_errno!(e, "Failed to write X11 keyboard layout, ignoring");
    }
    log_info!(
        "Changed X11 keyboard layout to '{}' model '{}' variant '{}' options '{}'",
        non_null(&new.layout),
        non_null(&new.model),
        non_null(&new.variant),
        non_null(&new.options)
    );

    let bus = m.bus().ok_or(Errno::ENOTCONN)?;
    let mut changed = X11_PROPERTIES.to_vec();
    if convert {
        changed.extend(["VConsoleKeymap", "VConsoleKeymapToggle"]);
    }
    bus_emit_properties_changed(c, &bus, PATH, INTERFACE, &changed);
    if convert {
        vconsole_reload(&bus);
    }
    Ok(m.reply_method_return(&())?)
}

static LOCALE_VTABLE: Vtable<Context, ()> = Vtable::new(
    0,
    &[
        Vtable::property("Locale", "as", property_get_locale, EMITS_CHANGE),
        Vtable::property("X11Layout", "s", property_get_x11_layout, EMITS_CHANGE),
        Vtable::property("X11Model", "s", property_get_x11_model, EMITS_CHANGE),
        Vtable::property("X11Variant", "s", property_get_x11_variant, EMITS_CHANGE),
        Vtable::property("X11Options", "s", property_get_x11_options, EMITS_CHANGE),
        Vtable::property(
            "VConsoleKeymap",
            "s",
            property_get_vconsole_keymap,
            EMITS_CHANGE,
        ),
        Vtable::property(
            "VConsoleKeymapToggle",
            "s",
            property_get_vconsole_keymap_toggle,
            EMITS_CHANGE,
        ),
        Vtable::method(
            "SetLocale",
            &[("as", "locale"), ("b", "interactive")],
            &[],
            method_set_locale,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetVConsoleKeyboard",
            &[
                ("s", "keymap"),
                ("s", "keymap_toggle"),
                ("b", "convert"),
                ("b", "interactive"),
            ],
            &[],
            method_set_vc_keyboard,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetX11Keyboard",
            &[
                ("s", "layout"),
                ("s", "model"),
                ("s", "variant"),
                ("s", "options"),
                ("b", "convert"),
                ("b", "interactive"),
            ],
            &[],
            method_set_x11_keyboard,
            UNPRIVILEGED,
        ),
    ],
);

static BUS_OBJECTS: [BusObjectImplementation<Context, ()>; 2] = [
    BusObjectImplementation {
        vtables: &[&LOCALE_VTABLE],
        ..BusObjectImplementation::new(PATH, INTERFACE)
    },
    log_control_object(),
];

fn connect_bus(c: &mut Context) -> Result<Bus> {
    let bus = Bus::open_system()
        .map_err(|e| log_error_errno!(e, "Failed to get system bus connection"))?;
    let objects = c.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &()))?;
    bus_attach_event(c, &bus, 0)
        .and_then(|()| bus_set_exit_on_disconnect(c, &bus))
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(c, &bus, INTERFACE, 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;
    Ok(bus)
}

fn context_check_idle(c: &mut Context) -> bool {
    c.daemon.bus_event.polkit_registry.is_empty()
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-localed"],
    "Manage system locale settings and key mappings.",
    &["systemd-localed.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };
    mac_init()?;

    let mut daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    daemon.set_watchdog();
    let mut c = Context {
        daemon,
        settings: Settings::default(),
        read_at: ReadAt::default(),
    };
    set_signal_exit(&mut c)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGINT/SIGTERM handlers"))?;
    let bus = connect_bus(&mut c)?;

    if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
    bus_event_loop_with_idle(
        &mut c,
        &bus,
        INTERFACE,
        DEFAULT_EXIT_USEC,
        context_check_idle,
    )
    .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
