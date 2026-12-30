//! Puts an image together: `make_uki()` of upstream.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nix::sys::stat::{Mode, umask};
use sd_basic::config::LIBEXECDIR;

use crate::env_file::read_env_file;
use crate::error::{Error, Kind, Result};
use crate::hwids::{parse_efifw_dir, parse_hwid_dir};
use crate::json::{dumps, loads};
use crate::kernel::{maybe_decompress, scrape_uname};
use crate::measure::{apply_signatures, call_systemd_measure, combine_signatures};
use crate::options::{Namespace, Source};
use crate::pe::{
    self, DLLCHARACTERISTICS_NX_COMPAT, FileField, OptionalField, Pe, clip, round_up, strip_zeros,
};
use crate::python::{self, repr};
use crate::section::{Contents, Section, Uki};
use crate::sign::{SignTool, asserted, from};
use crate::tempfile::TempFile;
use crate::tools::check_output;

const SBAT_HEADER: &str =
    "sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md";
const STUB_SBAT: &str =
    "sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md
uki,1,UKI,uki,1,https://uapi-group.org/specifications/specs/unified_kernel_image/
";
const ADDON_SBAT: &str = "sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md
uki-addon,1,UKI Addon,addon,1,https://www.freedesktop.org/software/systemd/man/latest/systemd-stub.html
";

/// What is taken over from the image of a profile
const PROFILE_SECTIONS: [&str; 11] = [
    ".linux", ".osrel", ".cmdline", ".initrd", ".efifw", ".ucode", ".splash", ".dtb", ".uname",
    ".sbat", ".profile",
];

/// By the specification. Upstream does not check it, and fills gigabytes with zeros.
const FILE_ALIGNMENT_MAX: u64 = 0x1_0000;

fn pe_error(message: String) -> Error {
    Error::other("PEError", message)
}

/// The initrds one after the other, each at a multiple of four bytes. None if there are none, or nothing in them.
fn join_initrds(initrds: &[PathBuf]) -> Result<Option<Vec<u8>>> {
    let mut joined = Vec::new();
    for file in initrds {
        joined.append(&mut python::read_bytes(file)?);
        joined.resize(joined.len().next_multiple_of(4), 0);
    }
    Ok((!joined.is_empty()).then_some(joined))
}

/// Makes room for more sections in the headers, and removes what is in the way of them.
fn prepare(mut pe: Pe) -> Result<Pe> {
    // Old stubs have a table of symbols, which an image should not have. It only goes if nothing is behind it.
    let symbols = pe.file(FileField::PointerToSymbolTable);
    if symbols != 0 {
        let table = 18 * pe.file(FileField::NumberOfSymbols);
        let strings = clip(&pe.data, symbols + table, 4)
            .first_chunk()
            .map_or(0, |b| u64::from(u32::from_le_bytes(*b)));
        if symbols + table + strings == pe.data.len() as u64 {
            pe.data.truncate(symbols as usize);
            pe.clear_file(FileField::PointerToSymbolTable);
            pe.clear_file(FileField::NumberOfSymbols);
        }
    }

    // Old stubs may have been stripped, which left data that are not aligned.
    let alignment = pe.optional(OptionalField::FileAlignment);
    if alignment > FILE_ALIGNMENT_MAX {
        return Err(pe_error(format!(
            "FileAlignment is 0x{alignment:x}, which is not allowed"
        )));
    }
    for i in 0..pe.section_count() {
        let section = pe.section(i)?;
        let (pointer, size) = (section.pointer_to_raw_data, section.size_of_raw_data);
        let (new_pointer, new_size) = (round_up(pointer, alignment)?, round_up(size, alignment)?);
        let (before, behind) = (new_pointer - pointer, new_size - size);
        if let Some(section) = pe.section_mut(i) {
            section.pointer_to_raw_data = new_pointer;
            section.size_of_raw_data = new_size;
        }
        for later in i + 1..pe.section_count() {
            if let Some(later) = pe.section_mut(later) {
                later.pointer_to_raw_data += before + behind;
            }
        }
        for (at, zeros) in [(pointer + size, behind), (pointer, before)] {
            let at = usize::try_from(at).map_or(pe.data.len(), |at| at.min(pe.data.len()));
            if zeros > 0 {
                pe.data
                    .splice(at..at, std::iter::repeat_n(0, zeros as usize));
            }
        }
    }

    let headers = pe.optional(OptionalField::SizeOfHeaders);
    pe.set_optional(OptionalField::SizeOfHeaders, round_up(headers, alignment)?)?;
    Pe::parse(pe.write()?)
}

/// The stub has to be flawless, apart from sections that are larger than pefile likes.
fn check(pe: &Pe, joining: bool) -> Result {
    let serious = |w: &String| {
        !w.contains("VirtualSize is extremely large") && !w.contains("VirtualAddress is beyond")
    };
    if pe.warnings.iter().any(serious) {
        let warnings: Vec<_> = pe.warnings.iter().map(|w| repr(w)).collect();
        return Err(pe_error(format!(
            "pefile warnings treated as errors: [{}]",
            warnings.join(", ")
        )));
    }
    // An image that is complete but for the signatures of PCR values may be signed.
    if !joining && pe.security_directory()? != 0 {
        return Err(pe_error("Stub image is signed, refusing".into()));
    }
    Ok(())
}

/// Firmware may enforce one day that data cannot be executed. Then image and kernel have to agree about that.
fn take_over_nx(pe: &mut Pe, kernel: &[u8], executable: &Path) -> Result {
    match Pe::parse(kernel.to_vec()) {
        Ok(kernel) if kernel.dll_characteristics() & DLLCHARACTERISTICS_NX_COMPAT == 0 => {
            pe.set_dll_characteristics(pe.dll_characteristics() & !DLLCHARACTERISTICS_NX_COMPAT);
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind == Kind::PeFormat => {
            eprintln!(
                ".linux in {} is not a valid PE, ignoring",
                executable.display()
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// `start..end` of the file becomes `data` with zeros behind them.
fn replace(pe: &mut Pe, start: u64, end: u64, data: &[u8], zeros: u64) {
    let size = pe.data.len();
    let at = |n: u64| usize::try_from(n).map_or(size, |n| n.min(size));
    let (start, end) = (at(start), at(end));
    let zeros = std::iter::repeat_n(0, zeros as usize);
    pe.data
        .splice(start..end.max(start), data.iter().copied().chain(zeros));
}

/// Mostly for `.sbat`, which the stub has already: what it has is replaced. Returns whether there was such a section among the first
/// `count` ones.
fn swap_section(pe: &mut Pe, count: usize, name: &str, data: &[u8]) -> Result<bool> {
    for i in 0..count {
        let section = pe.section(i)?;
        if section.name()? != name || name == ".dtbauto" {
            continue;
        }
        let (pointer, room) = (section.pointer_to_raw_data, section.size_of_raw_data);
        let size = data.len() as u64;
        if size > room {
            return Err(pe_error(format!(
                "Not enough space in existing section {name} to append new data (need {size}, have {room})"
            )));
        }
        let next = pe.section(i + 1)?.pointer_to_raw_data;
        // What is behind this section begins where the next one does, or would if the data of both overlap.
        let behind = clip(&pe.data, next, u64::MAX).to_vec();
        let end = pe.data.len() as u64;
        replace(pe, pointer, end, data, room - size);
        pe.data.extend(behind);
        if let Some(section) = pe.section_mut(i) {
            section.virtual_size = size;
        }
        return Ok(true);
    }
    Ok(false)
}

fn append_section(pe: &mut Pe, section: &Section, executable: &Path, original: usize) -> Result {
    let last = pe.last_section()?;
    let offset = last.offset + 40;
    let address = last.virtual_address + last.virtual_size;
    if (offset + 40) as u64 > pe.optional(OptionalField::SizeOfHeaders) {
        return Err(pe_error(format!(
            "Not enough header space to add section {}.",
            section.name
        )));
    }

    let data = python::read_bytes(section.path()?)?;
    let size = data.len() as u64;
    let alignment = pe.optional(OptionalField::FileAlignment);
    let mut new = pe::Section::new(offset, &section.name);
    new.virtual_size = size;
    new.pointer_to_raw_data = round_up(pe.data.len() as u64, alignment)?;
    new.size_of_raw_data = round_up(size, alignment)?;
    new.virtual_address = round_up(address, pe.optional(OptionalField::SectionAlignment))?;
    new.characteristics = pe::SCN_MEM_READ;
    if section.name == ".linux" {
        // Old kernels that use the EFI handover protocol are executed where they are.
        new.characteristics |= pe::SCN_CNT_CODE;
        take_over_nx(pe, &data, executable)?;
    } else {
        new.characteristics |= pe::SCN_CNT_INITIALIZED_DATA;
    }

    if swap_section(pe, original, &section.name, &data)? {
        return Ok(());
    }
    // Everything has to fit into 32 bits in the end, so what does not is not even begun.
    let end = new.pointer_to_raw_data + new.size_of_raw_data;
    let end = u32::try_from(end).ok().ok_or_else(|| {
        Error::other(
            "struct.error",
            "'I' format requires 0 <= number <= 4294967295",
        )
    })?;
    pe.data.resize(new.pointer_to_raw_data as usize, 0);
    pe.data.extend(data);
    pe.data.resize(end as usize, 0);
    let initialized = pe.optional(OptionalField::SizeOfInitializedData);
    pe.set_optional(OptionalField::SizeOfInitializedData, initialized + size)?;
    pe.push_section(new)
}

/// Puts signatures that were made elsewhere into the section `.pcrsig`, which was made with room for them.
fn attach_signatures(pe: &mut Pe, signatures: &str) -> Result {
    let signatures = loads(signatures)?;
    for i in 0..pe.section_count() {
        let section = pe.section(i)?;
        if section.name()? != ".pcrsig" {
            continue;
        }
        let (pointer, room) = (section.pointer_to_raw_data, section.size_of_raw_data);
        let mut policies = loads(python::decode(strip_zeros(clip(&pe.data, pointer, room)))?)?;
        apply_signatures(&mut policies, &signatures)?;
        let encoded = dumps(&policies, None);
        let size = encoded.len() as u64;
        if size > room {
            return Err(pe_error(format!(
                "Not enough space in existing section .pcrsig of size {room} to append new data of size {size}"
            )));
        }
        if let Some(section) = pe.section_mut(i) {
            section.virtual_size = size;
        }
        replace(pe, pointer, pointer + room, encoded.as_bytes(), room - size);
    }
    Ok(())
}

fn pe_add_sections(ns: &Namespace, uki: &Uki, output: &Path) -> Result {
    let signatures = ns.pcrsig.as_ref().filter(|s| s.is_set());
    let mut pe = prepare(Pe::open(&uki.executable)?)?;
    check(&pe, signatures.is_some())?;

    let original = pe.section_count();
    for section in &uki.sections {
        append_section(&mut pe, section, &uki.executable, original)?;
    }
    if let Some(signatures) = signatures {
        attach_signatures(&mut pe, python::encode(signatures.as_os_str())?)?;
    }

    pe.set_optional(OptionalField::CheckSum, 0)?;
    let last = pe.last_section()?;
    let end = last.virtual_address + last.virtual_size;
    let alignment = pe.optional(OptionalField::SectionAlignment);
    pe.set_optional(OptionalField::SizeOfImage, round_up(end, alignment)?)?;
    fs::write(output, pe.write()?).map_err(|e| Error::io(&e, output))
}

/// All lines but the first of each, which has to be one for this format.
fn merge_sbat(images: &[&Path], texts: &[&OsStr]) -> Result<String> {
    let mut lines: Vec<String> = vec![SBAT_HEADER.into()];
    let mut add = |text: &str, name: &dyn Fn() -> String| {
        let split = python::splitlines(text, false);
        let first = split
            .first()
            .ok_or_else(|| Error::other("IndexError", "list index out of range"))?;
        if first.starts_with("sbat,") {
            lines.extend(split[1..].iter().map(|l| (*l).to_owned()));
        } else {
            eprintln!(
                "{} does not contain a valid SBAT section, skipping.",
                name()
            );
        }
        Ok::<_, Error>(())
    };
    for image in images {
        let pe = match Pe::open(image) {
            Ok(pe) => pe,
            Err(e) if e.kind == Kind::PeFormat => {
                eprintln!(
                    "{} is not a valid PE file, not extracting SBAT section.",
                    image.display()
                );
                continue;
            }
            Err(e) => return Err(e),
        };
        for section in pe.sections() {
            if section.name()? == ".sbat" {
                let data = strip_zeros(pe.section_data(section, None));
                add(python::decode(data)?, &|| image.display().to_string())?;
            }
        }
    }
    for text in texts {
        let text = match text.as_bytes().strip_prefix(b"@") {
            Some(path) => python::read_text(&python::path(OsStr::from_bytes(path)))?,
            None => python::encode(text)?.to_owned(),
        };
        add(&text, &|| text.clone())?;
    }
    // For the end of the last line
    lines.push(String::new());
    Ok(lines.join("\n"))
}

/// What becomes a section, if there is anything
enum Content {
    None,
    Data(Vec<u8>),
    File(PathBuf),
}

impl From<Option<PathBuf>> for Content {
    fn from(path: Option<PathBuf>) -> Self {
        path.map_or(Self::None, Self::File)
    }
}

impl From<Option<Vec<u8>>> for Content {
    fn from(data: Option<Vec<u8>>) -> Self {
        data.map_or(Self::None, Self::Data)
    }
}

impl Content {
    fn from_source(source: Option<&Source>) -> Result<Self> {
        Ok(match source {
            Some(Source::Path(path)) => Self::File(path.clone()),
            Some(Source::Text(text)) => Self::Data(python::encode(text)?.as_bytes().to_vec()),
            None => Self::None,
        })
    }
}

/// The kernel, in files of our own where it has to be changed
struct Kernel {
    path: PathBuf,
    _files: Vec<TempFile>,
}

/// Some distributions compress the kernel, which firmware cannot load.
fn prepare_kernel(ns: &Namespace, linux: &Path) -> Result<Kernel> {
    let mut path = linux.to_owned();
    let mut files = Vec::new();
    match Pe::open(linux) {
        Ok(_) => {}
        Err(e) if e.kind == Kind::PeFormat => match maybe_decompress(python::read_bytes(linux)?) {
            Ok(image) => {
                eprintln!(
                    "{} is compressed and cannot be loaded by UEFI, decompressing",
                    linux.display()
                );
                let file = TempFile::new("linux-decompressed", &image)?;
                path = file.path().into();
                files.push(file);
            }
            Err(e) if e.kind == Kind::NotImplemented => eprintln!(
                "{} is not a valid PE file and cannot be decompressed either",
                linux.display()
            ),
            Err(e) => return Err(e),
        },
        Err(e) => return Err(e),
    }

    if ns.is_signed() {
        let tool = SignTool::from_name(ns.signtool.as_ref())?;
        let sign = match ns.sign_kernel {
            Some(sign) => sign,
            None => tool.verify(&path, ns)?,
        };
        if sign {
            let file = TempFile::new("linux-signed", b"")?;
            tool.sign(&path, file.path().as_os_str(), ns)?;
            path = file.path().into();
            files.push(file);
        }
    }
    Ok(Kernel {
        path,
        _files: files,
    })
}

/// The public key for `.pcrpkey`, if none was given: that of the only key which PCR values are signed with.
fn find_pcrpkey(ns: &Namespace) -> Result<Content> {
    if let Some(path) = &ns.pcrpkey {
        return Ok(Content::File(path.clone()));
    }
    let only = |list: &Option<Vec<Option<std::ffi::OsString>>>| match list.as_deref() {
        Some([key]) => Some(key.clone().unwrap_or_else(|| "None".into())),
        _ => None,
    };
    let is_set = |s: &Option<std::ffi::OsString>| s.as_ref().is_some_and(|s| !s.is_empty());
    let tools = ns.tools.clone().unwrap_or_default();
    let mut cmd = vec![
        tools.find("systemd-keyutil", Some("systemd-keyutil"), None)?,
        "extract-public".into(),
    ];
    let mut certificate = |key: std::ffi::OsString| {
        cmd.extend(["--certificate".into(), key]);
        if let Some(provider) = ns.certificate_provider.as_ref().filter(|p| !p.is_empty()) {
            cmd.extend(["--certificate-source".into(), from("provider", provider)]);
        }
    };
    if let Some(key) = only(&ns.pcr_public_keys) {
        // An engine or a provider wants a certificate instead of the key.
        if !is_set(&ns.signing_engine) && !is_set(&ns.signing_provider) {
            return Ok(Content::File(python::path(key)));
        }
        certificate(key);
    } else if let Some(key) = only(&ns.pcr_certificates) {
        certificate(key);
    } else if let Some(key) = only(&ns.pcr_private_keys) {
        cmd.extend(["--private-key".into(), python::path(key).into()]);
        for (kind, name) in [
            ("engine", &ns.signing_engine),
            ("provider", &ns.signing_provider),
        ] {
            if let Some(name) = name.as_ref().filter(|n| !n.is_empty()) {
                cmd.extend(["--private-key-source".into(), from(kind, name)]);
            }
        }
    } else {
        return Ok(Content::None);
    }
    Ok(Content::Data(check_output(&cmd)?))
}

fn find_hwids(ns: &Namespace) -> Result<Option<Vec<u8>>> {
    match &ns.hwids {
        Some(dir) if dir.is_empty() => Ok(None),
        Some(dir) => parse_hwid_dir(&python::path(dir)).map(Some),
        None => {
            let arch = ns.efi_arch.as_ref().map(|a| a.to_string_lossy());
            let dir = format!("{LIBEXECDIR}/boot/hwids/{}", arch.unwrap_or_default());
            if !Path::new(&dir).is_dir() {
                return Ok(None);
            }
            eprintln!("Automatically building .hwids section from {dir}");
            parse_hwid_dir(Path::new(&dir)).map(Some)
        }
    }
}

/// What `ID=` says in the description of a profile
fn profile_id(profile: &str) -> Result<Option<String>> {
    Ok(read_env_file(profile)?.swap_remove("ID"))
}

fn is_signed_profile(ns: &Namespace, id: Option<&str>) -> bool {
    id.is_some_and(|id| ns.sign_profiles.iter().any(|p| p == id))
}

/// Adds the sections of an image that has nothing but a profile.
fn join_profile(ns: &Namespace, uki: &mut Uki, path: &OsStr) -> Result<bool> {
    let pe = Pe::open(path)?;
    let osrel = ns.os_release.as_ref().is_some_and(Source::is_set);
    let wanted = |name: &str| PROFILE_SECTIONS.contains(&name) && (osrel || name != ".osrel");
    let mut names = Vec::new();
    for section in pe.sections() {
        names.push(section.name()?);
    }
    let names: Vec<_> = names.into_iter().filter(|n| wanted(n)).collect();
    let shown = path.to_string_lossy();
    match names.first() {
        None => {
            return Err(Error::value(format!(
                "Found no valid sections in PE profile binary {shown}"
            )));
        }
        Some(&".profile") => {}
        Some(name) => {
            return Err(Error::value(format!(
                "Expected .profile section as first valid section in PE profile binary {shown} but got {name}"
            )));
        }
    }
    if names.iter().filter(|n| **n == ".profile").count() > 1 {
        return Err(Error::value(format!(
            "Profile PE binary {shown} contains multiple .profile sections"
        )));
    }

    let mut id = None;
    for section in pe.sections() {
        let name = section.name()?;
        if !wanted(name) {
            continue;
        }
        eprintln!(
            "Copying section '{name}' from '{shown}': {} bytes",
            section.size()
        );
        let data = pe.section_data(section, Some(section.size()));
        uki.add_section(Section::new(name, &Contents::Data(data), true)?)?;
        if name == ".profile" && !ns.sign_profiles.is_empty() {
            id = Some(profile_id(python::decode(data)?)?);
        }
    }
    if let Some(id) = id
        && !is_signed_profile(ns, id.as_deref())
    {
        eprintln!(
            "Not signing expected PCR measurements for \"{}\" profile",
            id.as_deref().unwrap_or("None")
        );
        return Ok(false);
    }
    Ok(true)
}

fn add_sections(ns: &mut Namespace, uki: &mut Uki, linux: Option<&Path>) -> Result {
    let initrds = ns.initrd.as_deref().unwrap_or_default();
    let initrd = match initrds {
        [initrd] => Content::File(initrd.clone()),
        initrds => join_initrds(initrds)?.into(),
    };
    let pcrpkey = find_pcrpkey(ns)?;
    let hwids = find_hwids(ns)?;

    let uname = ns.uname.clone().map(Source::Text);
    let mut sections: Vec<(&str, Content, bool)> = vec![
        (
            ".osrel",
            Content::from_source(ns.os_release.as_ref())?,
            true,
        ),
        (".cmdline", Content::from_source(ns.cmdline.as_ref())?, true),
        (".dtb", ns.devicetree.clone().into(), true),
    ];
    for dtb in &ns.devicetree_auto {
        sections.push((".dtbauto", Content::File(dtb.clone()), true));
    }
    sections.extend([
        (".hwids", hwids.into(), true),
        (".uname", Content::from_source(uname.as_ref())?, true),
        (".splash", ns.splash.clone().into(), true),
        (".pcrpkey", pcrpkey, true),
        (".linux", linux.map(Path::to_owned).into(), true),
        (".initrd", initrd, true),
    ]);
    for firmware in &ns.efifw {
        sections.push((".efifw", Content::Data(parse_efifw_dir(firmware)?), false));
    }
    sections.push((".ucode", ns.microcode.clone().into(), true));

    for (name, content, measure) in &sections {
        let contents = match content {
            Content::None => continue,
            Content::Data(data) if data.is_empty() => continue,
            Content::Data(data) => Contents::Data(data),
            Content::File(path) => Contents::File(path),
        };
        uki.add_section(Section::new(name, &contents, *measure)?)?;
    }
    // systemd-measure does not know these.
    for section in std::mem::take(&mut ns.sections) {
        uki.add_section(section)?;
    }
    Ok(())
}

/// Applies the mode that the process gives to new programs.
fn make_executable(path: &Path) -> Result {
    let mask = umask(Mode::empty());
    umask(mask);
    fs::set_permissions(path, fs::Permissions::from_mode(0o777 & !mask.bits()))
        .map_err(|e| Error::io(&e, path))
}

pub fn make_uki(ns: &mut Namespace) -> Result {
    let output = asserted(ns.output.clone())?;
    let signed = ns.is_signed();
    let attaching = ns.pcrsig.as_ref().is_some_and(Source::is_set);
    let joining = !ns.join_profiles.is_empty();

    let kernel = match &ns.linux {
        Some(linux) => Some(prepare_kernel(ns, linux)?),
        None => None,
    };
    let linux = kernel.as_ref().map(|k| k.path.as_path());
    if let (None, Some(linux)) = (&ns.uname, linux) {
        eprintln!("Kernel version not specified, starting autodetection 😖.");
        let tools = ns.tools.clone().unwrap_or_default();
        ns.uname = scrape_uname(linux, &tools)?.map(Into::into);
    }

    let joined = ns.join_pcrsig.as_ref().filter(|j| !j.is_empty());
    let stub = ns.stub.as_ref().map(|s| PathBuf::from(s.as_os_str()));
    let mut uki = Uki {
        executable: match joined {
            Some(image) => image.into(),
            None => asserted(stub.clone())?,
        },
        sections: Vec::new(),
    };

    let profile = match &ns.profile {
        Some(p) if p.is_set() => Some(python::encode(p.as_os_str())?.to_owned()),
        _ => None,
    };
    let add_profile = |uki: &mut Uki| match &profile {
        Some(p) => uki.add_section(Section::new(
            ".profile",
            &Contents::Data(p.as_bytes()),
            true,
        )?),
        None => Ok(()),
    };

    // An image with nothing but a profile begins with it.
    if !joining {
        add_profile(&mut uki)?;
    }
    add_sections(ns, &mut uki, linux)?;

    // An image with a profile only has none of its own.
    let complete = joining || profile.is_none();
    if complete && !attaching {
        // What is revoked can be the stub or the kernel, so both count.
        let images: Vec<&Path> = match linux {
            Some(linux) => stub.as_deref().into_iter().chain([linux]).collect(),
            None => Vec::new(),
        };
        if ns.sbat.is_empty() {
            let default = if linux.is_some() {
                STUB_SBAT
            } else {
                ADDON_SBAT
            };
            ns.sbat = vec![default.into()];
        }
        let texts: Vec<_> = ns.sbat.iter().map(|s| s.as_os_str()).collect();
        let sbat = merge_sbat(&images, &texts)?;
        let sbat = Contents::Data(sbat.as_bytes());
        uki.add_section(Section::new(".sbat", &sbat, linux.is_some())?)?;
    }
    // Everything before the first one of several profiles belongs to all of them.
    if joining {
        add_profile(&mut uki)?;
    }

    let mut combined = "{}".to_owned();
    let is_wanted = || match &profile {
        _ if ns.sign_profiles.is_empty() => Ok(true),
        Some(p) => Ok(is_signed_profile(ns, profile_id(p)?.as_deref())),
        None => Ok::<_, Error>(false),
    };
    if !attaching && complete && is_wanted()? {
        combined = call_systemd_measure(&mut uki, ns, 0)?.unwrap_or_default();
    }

    for path in &ns.join_profiles {
        let start = uki.sections.len();
        if !join_profile(ns, &mut uki, path)? {
            continue;
        }
        if let Some(signatures) = call_systemd_measure(&mut uki, ns, start)? {
            let all = vec![loads(&combined)?, loads(&signatures)?];
            combined = dumps(&combine_signatures(all)?, None);
        }
    }

    let path = Path::new(output.as_os_str());
    if signed {
        let unsigned = TempFile::new("uki", b"")?;
        pe_add_sections(ns, &uki, unsigned.path())?;
        SignTool::from_name(ns.signtool.as_ref())?.sign(unsigned.path(), path.as_os_str(), ns)?;
        // The tools leave a file that is not executable.
        make_executable(path)?;
    } else {
        pe_add_sections(ns, &uki, path)?;
    }
    let kind = if signed { "signed" } else { "unsigned" };
    eprintln!("Wrote {kind} {}", path.display());
    if ns.policy_digest == Some(true) {
        println!("{combined}");
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/uki.rs"]
mod tests;
