use std::cell::RefCell;

use super::*;

fn parse(args: &[&str]) -> (AcquireHomeFlags, bool, Vec<String>) {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let warnings = RefCell::new(Vec::new());
    // As if $SYSTEMD_HOME_SUSPEND was set.
    let mut flags = AcquireHomeFlags::PLEASE_SUSPEND;
    let debug = parse_argv(&args, &mut flags, &|m| {
        warnings.borrow_mut().push(m.to_owned())
    });
    (flags, debug, warnings.into_inner())
}

#[test]
fn arguments_override_the_environment() {
    let suspend = AcquireHomeFlags::PLEASE_SUSPEND;
    assert_eq!(parse(&[]), (suspend, false, vec![]));
    assert_eq!(
        parse(&["suspend=no", "debug"]),
        (AcquireHomeFlags::empty(), true, vec![])
    );
    assert_eq!(parse(&["debug", "debug=0"]), (suspend, false, vec![]));
}

#[test]
fn bad_arguments_are_ignored() {
    let (flags, debug, warnings) = parse(&["suspend=x", "debug=z", "suspend"]);
    assert_eq!((flags, debug), (AcquireHomeFlags::PLEASE_SUSPEND, false));
    assert_eq!(
        warnings,
        [
            "Failed to parse suspend= argument, ignoring: x",
            "Failed to parse debug= argument, ignoring: z",
            "Unknown parameter 'suspend', ignoring."
        ]
    );
}

#[test]
fn messages_name_the_user() {
    assert_eq!(translate(c"Hello %s, %s", "50%"), "Hello 50%, %s");
    assert_eq!(translate(c"Password: ", "waldo"), "Password: ");
}
