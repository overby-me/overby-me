/// The program that `path` stands for: by its last part, or, if that is an alias such as `halt`, by the one of what it is a link to.
fn find(path: &std::path::Path) -> Option<fn() -> std::process::ExitCode> {
    let mut path = path.to_owned();
    for _ in 0..8 {
        let name = path.file_name()?.to_str()?;
        if let Some(p) = PROGRAMS.iter().find(|p| p.0 == name) {
            return Some(p.1);
        }
        let target = std::fs::read_link(&path).ok()?;
        path = path.parent()?.join(target);
    }
    None
}

fn main() -> std::process::ExitCode {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        safe fn getauxval(kind: u64) -> u64;
    }
    const AT_EXECFN: u64 = 31;
    // The path that was executed. argv[0] is what somebody wants to see in a list of processes, and only counts if the path is a descriptor's.
    let path = getauxval(AT_EXECFN) as *const std::ffi::c_char;
    // SAFETY: the kernel has put the string there for as long as the program runs.
    let path = (!path.is_null())
        .then(|| std::ffi::OsStr::from_bytes(unsafe { std::ffi::CStr::from_ptr(path) }.to_bytes()));
    let argv0 = std::env::args_os().next().unwrap_or_default();
    // `systemd-programs NAME ...` is not there on purpose: programs would find their arguments in the wrong place.
    match path
        .and_then(|p| find(p.as_ref()))
        .or_else(|| find(argv0.as_ref()))
    {
        Some(program) => program(),
        None => {
            eprintln!(
                "{}: no program of this name is in here.",
                argv0.to_string_lossy()
            );
            std::process::ExitCode::from(127)
        }
    }
}
