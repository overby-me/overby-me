//! `src/shared/vconsole-util.c`: keyboard layouts of X11 and keymaps of the virtual console, and how to
//! get from one to the other.

use std::io::BufReader;

use crate::efivars::{efi_get_variable_string, efi_loader_variable, is_efi_boot};
use crate::env_util::{getenv, strv_env_assign};
use crate::errno::{Errno, Result, errno_of};
use crate::extract_word::ExtractFlags;
use crate::fileio::{LONG_LINE_MAX, read_stripped_line};
use crate::kbd_util::keymap_directories;
use crate::string_util::{
    StringSafeFlags, empty_or_dash, streq_skip_trailing_chars, string_is_safe,
};
use crate::strv::strv_split_full;

const SYSTEMD_KBD_MODEL_MAP: &str = "/usr/share/systemd/kbd-model-map";
const SYSTEMD_LANGUAGE_FALLBACK_MAP: &str = "/usr/share/systemd/language-fallback-map";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct X11Context {
    pub layout: Option<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub options: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VCContext {
    pub keymap: Option<String>,
    pub toggle: Option<String>,
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// Makes `dest` equal to `src`, and tells whether it was not.
fn replace_if_different<T: PartialEq + Clone>(dest: &mut T, src: &T) -> bool {
    let modified = dest != src;
    if modified {
        dest.clone_from(src);
    }
    modified
}

impl X11Context {
    fn fields(&self) -> [&Option<String>; 4] {
        [&self.layout, &self.model, &self.variant, &self.options]
    }
}

pub fn x11_context_isempty(xc: &X11Context) -> bool {
    xc.fields().iter().all(|s| non_empty(s).is_none())
}

pub fn x11_context_empty_to_null(xc: &mut X11Context) {
    for s in [
        &mut xc.layout,
        &mut xc.model,
        &mut xc.variant,
        &mut xc.options,
    ] {
        s.take_if(|s| s.is_empty());
    }
}

pub fn x11_context_is_safe(xc: &X11Context) -> bool {
    xc.fields()
        .into_iter()
        .flatten()
        .all(|s| string_is_safe(s, StringSafeFlags::empty()))
}

/// Returns whether anything changed.
pub fn x11_context_copy(dest: &mut X11Context, src: &X11Context) -> bool {
    replace_if_different(dest, src)
}

pub fn vc_context_isempty(vc: &VCContext) -> bool {
    non_empty(&vc.keymap).is_none() && non_empty(&vc.toggle).is_none()
}

pub fn vc_context_empty_to_null(vc: &mut VCContext) {
    vc.keymap.take_if(|s| s.is_empty());
    vc.toggle.take_if(|s| s.is_empty());
}

/// Returns whether anything changed.
pub fn vc_context_copy(dest: &mut VCContext, src: &VCContext) -> bool {
    replace_if_different(dest, src)
}

/// The lines of a table with at least `min` and at most `max` fields, without comments.
struct Mappings {
    filename: String,
    file: BufReader<std::fs::File>,
    line: u32,
    min: usize,
    max: usize,
}

impl Mappings {
    fn open(variable: &str, default: &str, min: usize, max: usize) -> Result<Self> {
        let filename = getenv(variable).unwrap_or_else(|| default.into());
        let file = std::fs::File::open(&filename).map_err(|e| errno_of(&e))?;
        Ok(Self {
            filename,
            file: BufReader::new(file),
            line: 0,
            min,
            max,
        })
    }

    fn kbd_model_map() -> Result<Self> {
        Self::open(
            "SYSTEMD_KBD_MODEL_MAP",
            SYSTEMD_KBD_MODEL_MAP,
            5,
            usize::MAX,
        )
    }

    fn next(&mut self) -> Result<Option<Vec<String>>> {
        while let Some(line) = read_stripped_line(&mut self.file, LONG_LINE_MAX)? {
            self.line += 1;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields = strv_split_full(&line, None, ExtractFlags::UNQUOTE)?;
            if (self.min..=self.max).contains(&fields.len()) {
                return Ok(Some(fields));
            }
            log_debug!("Invalid line {}:{}, ignoring.", self.filename, self.line);
        }
        Ok(None)
    }
}

/// Checks a layout, for example by compiling it.
pub type X11VerifyCallback<'a> = &'a dyn Fn(&X11Context) -> Result;

/// Empty if there is no layout for the keymap.
pub fn vconsole_convert_to_x11(
    vc: &VCContext,
    verify: Option<X11VerifyCallback<'_>>,
) -> Result<X11Context> {
    let Some(keymap) = non_empty(&vc.keymap) else {
        return Ok(X11Context::default());
    };
    let verified = |xc: &X11Context| verify.is_none_or(|verify| verify(xc).is_ok());

    let mut map = Mappings::kbd_model_map()?;
    while let Some(a) = map.next()? {
        if a[0] != keymap {
            continue;
        }
        let field = |i: usize| (!empty_or_dash(&a[i])).then(|| a[i].clone());
        let xc = X11Context {
            layout: field(1),
            model: field(2),
            variant: field(3),
            options: field(4),
        };
        if verified(&xc) {
            return Ok(xc);
        }
    }

    // Is this one of the keymaps that were converted from an X11 layout? Those are named after it.
    let (layout, variant) = match keymap.split_once('-') {
        Some((layout, variant)) => (layout, Some(variant.to_owned())),
        None => (keymap, None),
    };
    let mut xc = X11Context {
        layout: Some(layout.into()),
        // The same as pc105 but with media keys.
        model: Some("microsoftpro".into()),
        variant,
        options: Some("terminate:ctrl_alt_bksp".into()),
    };
    let mut converted = find_converted_keymap(&xc)?;
    if converted.is_none() && xc.variant.is_some() {
        // Without the variant it is still better than nothing.
        xc.variant = None;
        converted = find_converted_keymap(&xc)?;
    }
    if converted.is_none() || !verified(&xc) {
        return Ok(X11Context::default());
    }
    Ok(xc)
}

/// The keymap that was converted from exactly this layout and variant, if it is installed.
pub fn find_converted_keymap(xc: &X11Context) -> Result<Option<String>> {
    let layout = non_empty(&xc.layout).ok_or(Errno::EINVAL)?;
    let n = match &xc.variant {
        Some(variant) => format!("{layout}-{variant}"),
        None => layout.into(),
    };
    for dir in keymap_directories() {
        let path = std::path::Path::new(&dir);
        match path.metadata() {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                log_debug_errno!(Errno::ENOTDIR, "Failed to open {dir}, ignoring");
                continue;
            }
            Err(e) => {
                if errno_of(&e) != Errno::ENOENT {
                    log_debug_errno!(errno_of(&e), "Failed to open {dir}, ignoring");
                }
                continue;
            }
        }
        for p in [format!("xkb/{n}.map"), format!("xkb/{n}.map.gz")] {
            if path.join(&p).exists() {
                log_debug!("Found converted keymap {n} at {dir}/{p}");
                return Ok(Some(n));
            }
        }
    }
    Ok(None)
}

fn startswith_comma(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(','))
}

fn first_of_list(s: &str) -> &str {
    s.split(',').next().unwrap_or_default()
}

/// How well a line of the table matches, 0 if not at all.
fn score(xc: &X11Context, a: &[String]) -> u32 {
    let layout = xc.layout.as_deref().unwrap_or_default();
    let reversed = || {
        a[1].split(',')
            .filter(|s| !s.is_empty())
            .rev()
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut matching = if layout == a[1] {
        10
    } else if layout == reversed() {
        9
    } else if startswith_comma(layout, &a[1]) {
        // The entry stands for the first of several layouts.
        5
    } else if startswith_comma(layout, first_of_list(&a[1])) {
        1
    } else {
        return 0;
    };
    if non_empty(&xc.model).is_none_or(|model| model == a[2]) {
        matching += 1;
        let no_variant = xc
            .variant
            .as_deref()
            .is_none_or(|v| streq_skip_trailing_chars(v, "", ","));
        if xc.variant.as_deref() == Some(&a[3]) || (no_variant && a[3] == "-") {
            matching += 1;
            if xc.options.as_deref() == Some(&a[4]) {
                matching += 1;
            }
        }
    }
    matching
}

/// The best match among the keymaps that are not named after an X11 layout.
pub fn find_legacy_keymap(xc: &X11Context) -> Result<Option<String>> {
    let mut best_matching = 0;
    let mut new_keymap = None;
    let mut map = Mappings::kbd_model_map()?;
    while let Some(a) = map.next()? {
        let matching = score(xc, &a);
        if matching >= best_matching.max(1) {
            log_debug!("Found legacy keymap {} with score {matching}", a[0]);
            if matching > best_matching {
                best_matching = matching;
                new_keymap = Some(a[0].clone());
            }
        }
    }

    if best_matching < 9
        && let Some(layout) = non_empty(&xc.layout)
    {
        // The best match is about the first layout only, so a converted keymap for that is better.
        let first = X11Context {
            layout: Some(first_of_list(layout).into()),
            variant: non_empty(&xc.variant).map(|v| first_of_list(v).into()),
            ..Default::default()
        };
        if let Some(converted) = find_converted_keymap(&first)? {
            new_keymap = Some(converted);
        }
    }
    Ok(new_keymap)
}

/// Empty if there is no keymap for the layout.
pub fn x11_convert_to_vconsole(xc: &X11Context) -> Result<VCContext> {
    if non_empty(&xc.layout).is_none() {
        return Ok(VCContext::default());
    }
    let mut keymap = find_converted_keymap(xc)?;
    if keymap.is_none() {
        keymap = find_legacy_keymap(xc)?;
        if keymap.is_none() && xc.variant.is_some() {
            // Without the variant it is still better than nothing.
            keymap = find_converted_keymap(&X11Context {
                layout: xc.layout.clone(),
                ..Default::default()
            })?;
        }
    }
    Ok(VCContext {
        keymap,
        toggle: None,
    })
}

/// The value for `$LANGUAGE` that helps speakers of a language with few translations.
pub fn find_language_fallback(lang: &str) -> Result<Option<String>> {
    let mut map = Mappings::open(
        "SYSTEMD_LANGUAGE_FALLBACK_MAP",
        SYSTEMD_LANGUAGE_FALLBACK_MAP,
        2,
        2,
    )?;
    while let Some(mut a) = map.next()? {
        if a[0] == lang {
            return Ok(a.pop());
        }
    }
    Ok(None)
}

/// The keymap for a language tag such as "de-DE", according to the optional sixth column of the
/// table. Without an exact match, the first keymap for the language alone.
pub fn find_vconsole_keymap_for_bcp47(tag: &str) -> Result<Option<String>> {
    let primary = tag.split('-').next().unwrap_or_default();
    if primary.is_empty() {
        return Ok(None);
    }

    let mut fallback = None;
    let mut map = Mappings::kbd_model_map()?;
    while let Some(a) = map.next()? {
        let Some(tags) = a.get(5).filter(|tags| !empty_or_dash(tags)) else {
            continue;
        };
        for t in strv_split_full(tags, Some(","), ExtractFlags::empty())? {
            if t.eq_ignore_ascii_case(tag) {
                log_debug!(
                    "Found vconsole keymap '{}' for BCP 47 tag '{tag}' (exact match).",
                    a[0]
                );
                return Ok(Some(a[0].clone()));
            }
            if fallback.is_none() && t.eq_ignore_ascii_case(primary) {
                fallback = Some(a[0].clone());
            }
        }
    }
    if let Some(keymap) = &fallback {
        log_debug!(
            "Found vconsole keymap '{keymap}' for BCP 47 tag '{tag}' (primary subtag match)."
        );
    }
    Ok(fallback)
}

/// The keymap for the keyboard layout the firmware uses, if the boot loader tells.
pub fn vconsole_keymap_from_efi() -> Result<Option<String>> {
    if !is_efi_boot() {
        return Ok(None);
    }
    let tag = match efi_get_variable_string(&efi_loader_variable("LoaderKeyboardLayout")) {
        Ok(tag) => tag,
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to read LoaderKeyboardLayout EFI variable"
            ));
        }
    };
    find_vconsole_keymap_for_bcp47(&tag).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to look up vconsole keymap for firmware tag '{tag}'"
        )
    })
}

/// Updates the settings of vconsole.conf in `env`, removing those that are not set.
pub fn vconsole_serialize(vc: &VCContext, xc: &X11Context, env: &mut Vec<String>) -> Result {
    for (key, value) in [
        ("KEYMAP", &vc.keymap),
        ("KEYMAP_TOGGLE", &vc.toggle),
        ("XKBLAYOUT", &xc.layout),
        ("XKBMODEL", &xc.model),
        ("XKBVARIANT", &xc.variant),
        ("XKBOPTIONS", &xc.options),
    ] {
        strv_env_assign(env, key, non_empty(value))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/vconsole_util.rs"]
mod tests;
