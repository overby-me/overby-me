//! `src/test/test-verbs.c`

use super::*;
use crate::options::{option, option_namespace};

fn noop(_: &[String], _: usize, _: &mut ()) -> Result<i32> {
    Ok(0)
}

const fn entry(name: &'static str, min_args: u32, max_args: u32, flags: VerbFlags) -> Item<()> {
    verb(noop, name, &[], min_args, max_args, flags, "")
}

const NONE: VerbFlags = VerbFlags::empty();

const fn cli(items: &'static [Item<()>]) -> Cli<()> {
    Cli {
        items,
        options: &[],
    }
}

fn dispatch(cli: &Cli<()>, args: &[&str]) -> Result<i32> {
    let args: Vec<_> = args.iter().map(|a| (*a).to_owned()).collect();
    cli.dispatch_verb(&args, &mut ())
}

#[test]
fn verbs() {
    static ITEMS: &[Item<()>] = &[
        entry("help", VERB_ANY, VERB_ANY, NONE),
        entry("list-images", VERB_ANY, 1, NONE),
        entry("list", VERB_ANY, 2, VerbFlags::DEFAULT),
        entry("status", 2, VERB_ANY, NONE),
        verb_group("Group2"),
        entry("show", VERB_ANY, VERB_ANY, NONE),
        entry("terminate", 2, VERB_ANY, NONE),
        verb_group("Group3"),
        entry("login", 2, 2, NONE),
        entry("copy-to", 3, 4, NONE),
    ];
    let cli = cli(ITEMS);
    let refused = Err(Errno::EINVAL);

    assert_eq!(dispatch(&cli, &["command-not-found"]), refused);
    assert_eq!(dispatch(&cli, &["show"]), Ok(0));
    // Too few arguments, enough, too many
    assert_eq!(dispatch(&cli, &["copy-to", "foo"]), refused);
    assert_eq!(dispatch(&cli, &["status", "foo", "bar"]), Ok(0));
    assert_eq!(
        dispatch(&cli, &["copy-to", "foo", "bar", "baz", "quux", "qaax"]),
        refused
    );
    // The default
    assert_eq!(dispatch(&cli, &[]), Ok(0));
    // Titles are not verbs.
    assert_eq!(dispatch(&cli, &["Group2"]), refused);
    assert_eq!(dispatch(&cli, &["Group3"]), refused);
}

#[test]
fn no_default() {
    static ONE: &[Item<()>] = &[entry("help", VERB_ANY, VERB_ANY, NONE)];
    static MANY: &[Item<()>] = &[
        entry("help", VERB_ANY, VERB_ANY, NONE),
        entry("list-images", VERB_ANY, 1, NONE),
        entry("list", VERB_ANY, 2, NONE),
        entry("status", 2, VERB_ANY, NONE),
        verb_group("Specials"),
        entry("show", VERB_ANY, VERB_ANY, NONE),
        entry("terminate", 2, VERB_ANY, NONE),
        entry("login", 2, 2, NONE),
        entry("copy-to", 3, 4, NONE),
    ];
    for items in [ONE, MANY] {
        for args in [
            &[][..],
            &[&"help"[..3]],
            &["helpp"],
            &["hgrejgoraoiosafso"],
            &["Specials"],
        ] {
            assert_eq!(dispatch(&cli(items), args), Err(Errno::EINVAL), "{args:?}");
        }
    }
}

static INTROSPECTED: Cli<()> = Cli {
    items: &[
        command(CommandDescription {
            names: &["test-verbs"],
            abstract_: "Test the verb machinery.",
            man_pages: &["systemd(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            noop,
            "alpha",
            &["FORM1", "FORM2…"],
            VERB_ANY,
            VERB_ANY,
            NONE,
            "Alpha verb",
        )
        .option_namespace("test-verbs-alpha"),
        verb(noop, "beta", &[], VERB_ANY, VERB_ANY, NONE, "Beta verb"),
        verb(
            noop,
            "gamma",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::OPTION_REQUIRED.union(VerbFlags::DEPRECATED),
            "Gamma verb",
        )
        .footer("Gamma footer"),
    ],
    options: &[
        option_namespace("test-verbs-alpha"),
        option("x", "example", "ARG", "An example option"),
    ],
};

#[test]
fn introspection() {
    assert!(INTROSPECTED.introspect_cli(FormatFlags::OFF).is_ok());
}

#[test]
fn help_of_verbs() {
    for name in ["alpha", "beta", "gamma"] {
        assert!(
            INTROSPECTED.command_print_verb_help(name, None).is_ok(),
            "{name}"
        );
    }
}
