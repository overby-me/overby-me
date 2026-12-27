use super::*;
use crate::execute::ExecFlags;

fn oneshot() -> Service {
    Service {
        kind: Some(ServiceType::Oneshot),
        ..Default::default()
    }
}

// From test-load-fragment.c.
#[test]
fn refresh_on_reload() {
    let flags = service_refresh_on_reload_from_string_many("extensions").unwrap();
    assert_eq!(flags, ServiceRefreshOnReload::EXTENSIONS);
    assert_eq!(service_refresh_on_reload_to_strv(flags), ["extensions"]);

    let flags = service_refresh_on_reload_from_string_many("credentials extensions").unwrap();
    assert_eq!(flags, ServiceRefreshOnReload::all());
    assert_eq!(
        service_refresh_on_reload_to_strv(flags),
        ["extensions", "credentials"]
    );

    assert_eq!(
        service_refresh_on_reload_from_string_many("hoge"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn restart_delay_grows_to_the_maximum() {
    let mut s = Service {
        state: ServiceState::AutoRestart,
        restart_usec: USEC_PER_SEC,
        restart_max_delay_usec: 1000 * USEC_PER_SEC,
        restart_steps: 3,
        ..Default::default()
    };
    let delays: Vec<Usec> = (0..6)
        .map(|n| {
            s.n_restarts = n;
            service_restart_usec_next(&s) / USEC_PER_SEC
        })
        .collect();
    assert_eq!(delays, [1, 10, 100, 1000, 1000, 1000]);

    // The restart is counted by then.
    (s.state, s.n_restarts) = (ServiceState::AutoRestartQueued, 2);
    assert_eq!(service_restart_usec_next(&s), 10 * USEC_PER_SEC);

    s.restart_steps = 0;
    assert_eq!(service_restart_usec_next(&s), USEC_PER_SEC);
}

#[test]
fn restart_conditions() {
    let restarts = |restart, result| {
        service_shall_restart(&Service {
            restart,
            result,
            kind: Some(ServiceType::Simple),
            ..Default::default()
        })
        .0
    };
    use ServiceResult as R;
    for (restart, results) in [
        (ServiceRestart::No, vec![]),
        (ServiceRestart::OnSuccess, vec![R::Success]),
        (ServiceRestart::OnWatchdog, vec![R::FailureWatchdog]),
        (
            ServiceRestart::OnAbort,
            vec![R::FailureSignal, R::FailureCoreDump],
        ),
    ] {
        for result in R::ALL {
            assert_eq!(
                restarts(restart, *result),
                results.contains(result),
                "{restart} {result}"
            );
        }
    }
    for result in R::ALL {
        assert_eq!(
            restarts(ServiceRestart::Always, *result),
            *result != R::SkipCondition
        );
        assert_eq!(
            restarts(ServiceRestart::OnFailure, *result),
            !matches!(result, R::Success | R::SkipCondition)
        );
        assert_eq!(
            restarts(ServiceRestart::OnAbnormal, *result),
            !matches!(result, R::Success | R::SkipCondition | R::FailureExitCode)
        );
    }
}

#[test]
fn restart_exceptions() {
    let mut s = oneshot();
    s.main_exec_status.code = libc::CLD_EXITED;
    s.main_exec_status.status = 7;
    s.restart_force_status.status.set(7).unwrap();
    assert_eq!(
        service_shall_restart(&s),
        (false, "service type and exit status")
    );
    s.result = ServiceResult::FailureExitCode;
    assert_eq!(service_shall_restart(&s), (true, "forced by exit status"));
    s.restart_prevent_status.status.set(7).unwrap();
    assert_eq!(
        service_shall_restart(&s),
        (false, "prevented by exit status")
    );
    s.forbid_restart = true;
    assert_eq!(service_shall_restart(&s), (false, "manual stop"));
}

#[test]
fn walking_the_command_list() {
    let mut s = oneshot();
    assert_eq!(s.first_command(ServiceExecCommand::Start), None);
    s.exec_command[ServiceExecCommand::Start as usize] = vec![ExecCommand::default(); 2];
    let first = s.first_command(ServiceExecCommand::Start).unwrap();
    let second = s.next_command(first).unwrap();
    assert_eq!((second.index, s.next_command(second)), (1, None));
}

#[test]
fn flags_of_commands() {
    use ExecFlags as F;
    use ServiceExecCommand::*;
    let mut s = Service::default();
    let sandbox = F::APPLY_SANDBOXING | F::APPLY_CHROOT;
    let control = sandbox | F::IS_CONTROL;
    let none = F::empty();
    assert_eq!(
        service_exec_flags(&s, Condition, none),
        control | F::APPLY_TTY_STDIN | F::SETUP_CREDENTIALS
    );
    assert_eq!(
        service_exec_flags(&s, StartPre, none),
        control | F::APPLY_TTY_STDIN | F::SETUP_CREDENTIALS_FRESH | F::SETENV_MONITOR_RESULT
    );
    assert_eq!(
        service_exec_flags(&s, Start, F::SETUP_CREDENTIALS),
        sandbox
            | F::APPLY_TTY_STDIN
            | F::SETUP_CREDENTIALS
            | F::SETENV_MONITOR_RESULT
            | F::PASS_FDS
            | F::SET_WATCHDOG
    );
    assert_eq!(
        service_exec_flags(&s, StartPost, none),
        control | F::CONTROL_CGROUP | F::SETUP_CREDENTIALS
    );
    assert_eq!(
        service_exec_flags(&s, Reload, none),
        control | F::CONTROL_CGROUP
    );
    s.refreshed_mask = ServiceRefreshOnReload::CREDENTIALS;
    assert_eq!(
        service_exec_flags(&s, Reload, none),
        control | F::CONTROL_CGROUP | F::SETUP_CREDENTIALS
    );
    assert_eq!(
        service_exec_flags(&s, StopPost, none),
        control | F::CONTROL_CGROUP | F::SETENV_RESULT
    );
}

#[test]
fn idle_services_are_active_early() {
    for state in ServiceState::ALL {
        let expected = match (state_translation(Some(ServiceType::Simple), *state), state) {
            (s, ServiceState::AutoRestart | ServiceState::AutoRestartQueued) => s,
            (UnitActiveState::Activating, _) => UnitActiveState::Active,
            (s, _) => s,
        };
        assert_eq!(
            state_translation(Some(ServiceType::Idle), *state),
            expected,
            "{state}"
        );
    }
}

#[test]
fn serialized_command() {
    let command = |args: &[&str]| ExecCommand {
        path: "/bin/echo".to_owned(),
        argv: args.iter().map(|a| (*a).to_owned()).collect(),
        ..Default::default()
    };
    let list = ServiceExecCommand::StartPre;
    let mut s = Service::default();
    s.exec_command[list as usize] = vec![command(&["echo", "a \"b\""]), command(&["echo", "\n"])];

    let serialize = |s: &Service, index| {
        let mut f = String::new();
        service_serialize_exec_command(
            s,
            &mut f,
            "control-command",
            Some(CommandRef { list, index }),
        );
        f.strip_prefix("control-command=")
            .and_then(|f| f.strip_suffix('\n'))
            .unwrap()
            .to_owned()
    };
    let (first, second) = (serialize(&s, 0), serialize(&s, 1));
    assert_eq!(first, r#"ExecStartPre 0 /bin/echo "echo" "a \"b\"""#);
    assert_eq!(second, r#"ExecStartPre +1 /bin/echo "echo" "\n""#);

    let at = |index| Some(CommandRef { list, index });
    assert_eq!(
        service_find_serialized_command(&s, &first),
        Ok((list, at(0), false))
    );
    assert_eq!(
        service_find_serialized_command(&s, &second),
        Ok((list, at(1), true))
    );

    s.exec_command[list as usize].remove(0);
    assert_eq!(
        service_find_serialized_command(&s, &first),
        Ok((list, None, false))
    );
    assert_eq!(
        service_find_serialized_command(&s, &second),
        Ok((list, at(0), true))
    );

    for bad in [
        "",
        "ExecFoo 0 /bin/echo echo",
        "ExecStart",
        "ExecStart x /bin/echo echo",
        "ExecStart 0 /bin/echo",
    ] {
        assert_eq!(
            service_find_serialized_command(&s, bad),
            Err(Errno::EINVAL),
            "{bad}"
        );
    }
}
