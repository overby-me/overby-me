//! Compares what runs in the child process, setting up credentials and picking dynamic UIDs, with
//! what upstream's executor does for the same settings. `exec_child`, as root in a virtual machine
//! that upstream's PID 1 runs.

use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::rc::Rc;

use sd_basic::acl_util::Acl;
use sd_basic::capability_util::{CAP_SYS_ADMIN, drop_capability};
use sd_basic::pidref::{PidRef, pidref_set_pid};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::socket_util::socketpair;
use sd_basic::stat_util::xstatfsat;
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::user_util::getpwnam_malloc;
use systemd_core::cgroup::CGroupContext;
use systemd_core::dynamic_user::*;
use systemd_core::exec_credential::*;
use systemd_core::execute::*;
use systemd_core::manager::{ManagerTestRunFlags, manager_new};
use systemd_core::unit::unit_new_for_name;

/// Runs a service with upstream's PID 1, and `f` while it is active.
fn with_upstream<T>(unit: &str, settings: &[&str], f: impl FnOnce() -> T) -> T {
    let mut command = Command::new("systemd-run");
    command.args(["--unit", unit, "--service-type=exec", "--quiet"]);
    for s in settings {
        command.args(["-p", s]);
    }
    let status = command.args(["sleep", "infinity"]).status().unwrap();
    assert!(status.success(), "systemd-run failed");
    let r = f();
    Command::new("systemctl")
        .args(["stop", unit])
        .status()
        .unwrap();
    r
}

fn main_pid(unit: &str) -> i32 {
    let out = Command::new("systemctl")
        .args(["show", "-pMainPID", "--value", unit])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Name, mode, owner, access control list and contents of everything in the directory, which comes
/// first, along with the type and the flags of its file system.
fn describe(dir: &str) -> Vec<String> {
    let inode = |path: &str| {
        let f = std::fs::File::open(path).unwrap();
        let st = f.metadata().unwrap();
        let acl = Acl::get_fd(f.as_fd())
            .map(|a| format!("{:?}", a.entries))
            .unwrap_or_else(|e| e.to_string());
        let contents = if st.is_file() {
            std::fs::read(path).unwrap()
        } else {
            Vec::new()
        };
        format!(
            "{:o} {}:{} {acl} {}",
            st.mode(),
            st.uid(),
            st.gid(),
            contents.escape_ascii()
        )
    };
    let f = std::fs::File::open(dir).unwrap();
    let fs = xstatfsat(f.as_fd(), "").unwrap();
    let flags = nix::sys::statvfs::fstatvfs(&f).unwrap().flags();
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let mut l = vec![format!("{:x} {flags:?} {}", fs.f_type, inode(dir))];
    l.extend(
        names
            .iter()
            .map(|n| format!("{n}: {}", inode(&format!("{dir}/{n}")))),
    );
    l
}

fn compare(what: &str, theirs: &[String], ours: &[String]) -> bool {
    if theirs == ours {
        println!("CHILD: {what}: same as upstream, {} entries", ours.len());
        return true;
    }
    println!("CHILD: {what}: differs");
    for l in theirs.iter().filter(|l| !ours.contains(l)) {
        println!("CHILD: - {l}");
    }
    for l in ours.iter().filter(|l| !theirs.contains(l)) {
        println!("CHILD: + {l}");
    }
    false
}

/// `systemd-creds encrypt` with the null key, so that nothing of the machine is needed.
fn encrypted_file() -> &'static str {
    const PATH: &str = "/run/creds-test/encrypted";
    std::fs::write("/run/creds-test/plain", "deep secret").unwrap();
    let args = [
        "encrypt",
        "--with-key=null",
        "--allow-null",
        "--name=enc",
        "/run/creds-test/plain",
        PATH,
    ];
    let status = Command::new("systemd-creds").args(args).status().unwrap();
    assert!(status.success(), "systemd-creds failed");
    PATH
}

fn credentials() -> bool {
    std::fs::create_dir_all("/run/creds-test/dir/sub").unwrap();
    std::fs::write("/run/creds-test/file", b"from a file\0").unwrap();
    std::fs::write("/run/creds-test/dir/a", "A").unwrap();
    std::fs::write("/run/creds-test/dir/sub/b", "B").unwrap();
    std::fs::create_dir_all("/run/credstore").unwrap();
    std::fs::write("/run/credstore/glob.one", "1").unwrap();
    std::fs::write("/run/credstore/glob.two", "2").unwrap();
    std::fs::write("/run/credstore/inherited", "from the store").unwrap();
    let encrypted = encrypted_file();

    let mut c = ExecContext::default();
    let load = |c: &mut ExecContext, id, path, enc| {
        exec_context_put_load_credential(c, id, path, enc).unwrap()
    };
    load(&mut c, "file", "/run/creds-test/file", false);
    load(&mut c, "dir", "/run/creds-test/dir", false);
    load(&mut c, "inherited", "inherited", false);
    load(&mut c, "missing", "missing", false);
    load(&mut c, "enc", encrypted, true);
    exec_context_put_import_credential(&mut c, "glob.*", None).unwrap();
    exec_context_put_import_credential(&mut c, "glob.*", Some("renamed.")).unwrap();
    exec_context_put_set_credential(&mut c, "literal", b"text".to_vec(), false).unwrap();
    exec_context_put_set_credential(&mut c, "file", b"only a default".to_vec(), false).unwrap();
    let settings = [
        "User=daemon",
        "LoadCredential=file:/run/creds-test/file",
        "LoadCredential=dir:/run/creds-test/dir",
        "LoadCredential=inherited:inherited",
        "LoadCredential=missing:missing",
        "LoadCredentialEncrypted=enc:/run/creds-test/encrypted",
        "ImportCredential=glob.*",
        "ImportCredential=glob.*:renamed.",
        "SetCredential=literal:text",
        "SetCredential=file:only a default",
    ];
    let theirs = with_upstream("creds-theirs", &settings, || {
        describe("/run/credentials/creds-theirs.service")
    });

    let mut p = ExecParameters {
        runtime_scope: Some(RuntimeScope::System),
        flags: ExecFlags::SETUP_CREDENTIALS,
        unit_id: Some("creds-ours.service".into()),
        ..Default::default()
    };
    p.prefix[ExecDirectoryType::Runtime as usize] = Some("/run/creds-ours".into());
    std::fs::create_dir_all("/run/creds-ours/systemd").unwrap();
    let dir = "/run/creds-ours/credentials/creds-ours.service";
    let cgroup = CGroupContext::default();
    let user = getpwnam_malloc("daemon").unwrap();
    let setup = |c: &ExecContext, p: &ExecParameters| {
        exec_setup_credentials(c, Some(&cgroup), p, user.uid, user.gid)
    };

    if let Err(e) = setup(&c, &p) {
        println!("CHILD: credentials: {e}");
        return false;
    }
    let mut ok = compare("credentials", &theirs, &describe(dir));

    // Without a request for fresh ones what is there stays.
    exec_context_put_set_credential(&mut c, "literal", b"changed".to_vec(), false).unwrap();
    ok &= setup(&c, &p).is_ok()
        && compare(
            "credentials that are there already",
            &theirs,
            &describe(dir),
        );
    p.flags |= ExecFlags::SETUP_CREDENTIALS_FRESH;
    let r = setup(&c, &p);
    let literal = std::fs::read(format!("{dir}/literal")).unwrap_or_default();
    println!(
        "CHILD: fresh credentials: {r:?}, {:?}",
        String::from_utf8_lossy(&literal)
    );
    ok &= r.is_ok() && literal == b"changed";

    exec_context_destroy_credentials(&c, Some("/run/creds-ours"), "creds-ours.service").unwrap();
    let gone = !std::path::Path::new(dir).exists();
    println!("CHILD: credentials are removed: {gone}");
    ok &= gone;

    // The rest without the privilege to mount something, as in a user manager.
    drop_capability(CAP_SYS_ADMIN).unwrap();
    for (what, value) in [
        ("plain directory", "changed"),
        ("plain directory, exchanged", "again"),
    ] {
        exec_context_put_set_credential(&mut c, "literal", value.as_bytes().to_vec(), false)
            .unwrap();
        let r = setup(&c, &p);
        let ours = if r.is_ok() { describe(dir) } else { Vec::new() };
        let literal = std::fs::read(format!("{dir}/literal")).unwrap_or_default();
        println!(
            "CHILD: {what}: {r:?}, {:?}",
            String::from_utf8_lossy(&literal)
        );
        for l in ours.iter().take(2) {
            println!("CHILD:   {l}");
        }
        let workspaces = std::fs::read_dir("/run/creds-ours/systemd/temporary-credentials")
            .unwrap()
            .count();
        println!("CHILD:   {workspaces} workspaces are left");
        ok &= r.is_ok()
            && literal == value.as_bytes()
            && workspaces == 0
            && ours.len() == theirs.len();
    }
    ok
}

/// Replaces the credentials of a running service of upstream's, which has a mount namespace of its own.
fn refresh() -> bool {
    const UNIT: &str = "creds-refresh.service";
    let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    let mut m = manager_new(RuntimeScope::System, flags).unwrap();
    let u = unit_new_for_name(&mut m, UNIT).unwrap();
    m.prefix[ExecDirectoryType::Runtime as usize] = Some("/run".into());
    exec_context_put_set_credential(m[u].exec_mut(), "x", b"new".to_vec(), false).unwrap();

    let settings = [
        "PrivateMounts=yes",
        "User=daemon",
        "SetCredential=x:old",
        "SetCredential=y:gone",
    ];
    let ok = with_upstream("creds-refresh", &settings, || {
        let pid = main_pid("creds-refresh");
        m[u].service_mut().main_pid = pidref_set_pid(pid).unwrap();
        let user = getpwnam_malloc("daemon").unwrap();
        (m[u].ref_uid, m[u].ref_gid) = (Some(user.uid), Some(user.gid));
        let look = |root: &str| {
            let dir = format!("{root}/run/credentials/{UNIT}");
            (
                std::fs::read_to_string(format!("{dir}/x")).ok(),
                std::fs::exists(format!("{dir}/y")).unwrap(),
            )
        };
        let inside = format!("/proc/{pid}/root");
        let before = look(&inside);
        let r = unit_refresh_credentials(&mut m, u);
        let after = (look(""), look(&inside));
        println!("CHILD: refresh: {before:?} becomes {after:?}, {r:?}");
        let new = (Some("new".to_string()), false);
        r == Ok(true) && before == (Some("old".into()), true) && after == (new.clone(), new)
    });
    m[u].service_mut().main_pid = PidRef::NULL;
    ok
}

fn new_user(name: &str) -> Rc<DynamicUser> {
    let (a, b) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).unwrap();
    Rc::new(DynamicUser {
        name: name.into(),
        storage_socket: [a, b],
    })
}

fn dynamic_users() -> bool {
    let mut ok = true;
    for name in ["dynone", "dyntwo", "daemon"] {
        let user = format!("User={name}");
        let theirs = with_upstream("dyn-theirs", &["DynamicUser=yes", &user], || {
            let st = std::fs::metadata(format!("/proc/{}", main_pid("dyn-theirs"))).unwrap();
            let lock = std::fs::read_to_string(format!("/run/systemd/dynamic-uid/{}", st.uid()));
            (st.uid(), st.gid(), lock.ok())
        });
        let user = new_user(name);
        let creds = DynamicCreds {
            user: Some(user.clone()),
            group: Some(user),
        };
        let r = dynamic_creds_realize(&creds, &[]);
        let again = dynamic_creds_realize(&creds, &[]);
        let ours = r.map(|(uid, gid)| {
            (
                uid,
                gid,
                std::fs::read_to_string(format!("/run/systemd/dynamic-uid/{uid}")).ok(),
            )
        });
        let same = ours.as_ref() == Ok(&theirs) && again == r;
        println!(
            "CHILD: user {name}: upstream {theirs:?}, ours {ours:?}, {}",
            if same { "same" } else { "differs" }
        );
        ok &= same;
        dynamic_creds_destroy(Some(creds));
        let gone =
            !std::path::Path::new(&format!("/run/systemd/dynamic-uid/{}", theirs.0)).exists();
        println!("CHILD:   lock file is gone: {gone}");
        ok &= gone;
    }

    // The owner of a directory of the service is preferred.
    std::fs::create_dir_all("/run/dyn-suggested").unwrap();
    std::os::unix::fs::chown("/run/dyn-suggested", Some(62000), Some(62000)).unwrap();
    let suggested = [
        "/run/nope".to_string(),
        "/run".into(),
        "/run/dyn-suggested".into(),
    ];
    let first = DynamicCreds {
        user: Some(new_user("dynthree")),
        group: Some(new_user("dynfour")),
    };
    let r = dynamic_creds_realize(&first, &suggested);
    println!("CHILD: suggested UID, and another one for the group: {r:?}");
    ok &= r.is_ok_and(|(uid, gid)| uid == 62000 && gid != 62000);
    dynamic_creds_destroy(Some(first));
    ok
}

fn main() {
    // The last one gives up a privilege that the others need.
    let results = [dynamic_users(), refresh(), credentials()];
    let ok = results.iter().all(|r| *r);
    println!("CHILD: {}", if ok { "all is well" } else { "FAILED" });
    std::process::exit(i32::from(!ok));
}
