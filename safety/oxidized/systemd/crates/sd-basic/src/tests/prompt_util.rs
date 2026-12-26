//! On a pty, like the tests of terminal_util. The expected output is what upstream's functions print.

use super::*;
use crate::terminal_util::tests::{Terminal, run_child};

const PROMPT: &str = "\x1b[0;1;39m‣ Pick one: \x1b[0m";

#[test]
fn child() {
    run_child(|role| {
        crate::log::log_set_max_level(crate::log::LOG_INFO);
        let items = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match role {
            "yes-no" => format!("{:?}", prompt_loop_yes_no("Sure", None)),
            "chrome" => {
                let r = chrome_show("The top", Some("The bottom"), |_, _| unreachable!());
                chrome_hide();
                format!("{r}")
            }
            _ => {
                let mut refresh = || {
                    Ok((
                        items(&["new1", "new2"]),
                        Some(items(&["new1", "new2", "new3"])),
                    ))
                };
                let accepted = items(&["alpha", "beta", "gamma!", "delta"]);
                let r = prompt_loop(Prompt {
                    text: "Pick one",
                    emoji: Some(Glyph::Rocket),
                    menu: &items(&["alpha", "beta", "gamma!"]),
                    accepted: Some(&accepted),
                    ellipsize_percentage: 60,
                    n_columns: Some(2),
                    column_width: Some(10),
                    is_valid: Some(&mut |s| Ok(!s.contains('!'))),
                    refresh: Some(&mut refresh),
                    flags: match role {
                        "skip" => PromptFlags::MAY_SKIP,
                        "menu-now" => PromptFlags::SHOW_MENU_NOW | PromptFlags::HIDE_MENU_HINT,
                        _ => PromptFlags::SHOW_MENU | PromptFlags::HIDE_MENU_HINT,
                    },
                    ..Default::default()
                });
                format!("{r:?}")
            }
        }
    });
}

fn terminal(role: &str) -> Terminal {
    let env = [("LC_ALL", "C.UTF-8"), ("SYSTEMD_EMOJI", "0")];
    Terminal::spawn("prompt_util::tests::child", role, &env)
}

#[test]
fn test_prompt_loop() {
    let mut t = terminal("list");
    t.expect(PROMPT);
    for (input, message) in [
        ("\r", "No data entered, try again."),
        ("alpa\r", "Invalid input 'alpa', did you mean 'alpha'?"),
        // Accepted, but not valid.
        ("gamma!\r", "Invalid input 'gamma!', did you mean 'gamma!'?"),
        ("0\r", "Specified entry number out of range."),
        ("4\r", "Specified entry number out of range."),
    ] {
        t.send(input);
        let output = t.expect(PROMPT);
        assert!(output.contains(message), "{output:?}");
    }

    // Shows the new lists, which are the ones that count from now on.
    t.send("list\r");
    let menu =
        "list\r\n\r\n\x1b[0;90m   1)\x1b[0m new1      \x1b[0;90m   2)\x1b[0m new2      \r\n\r\n";
    assert_eq!(t.expect(PROMPT), menu);
    // What they have in common is entered already.
    t.expect("new");
    t.send("\x15alpha\r");
    let output = t.expect(PROMPT);
    assert!(output.contains("Invalid input 'alpha'"), "{output:?}");
    t.expect("new");
    t.send("3\r");
    assert_eq!(t.result().1, "Ok(Some(\"new3\"))");

    let mut t = terminal("list");
    t.expect(PROMPT);
    t.send("2\r");
    let (output, result) = t.result();
    assert!(output.contains("Selected 'beta'."), "{output:?}");
    assert_eq!(result, "Ok(Some(\"beta\"))");
}

#[test]
fn test_prompt_loop_flags() {
    let mut t = terminal("skip");
    t.expect("\x1b[0;1;39m‣ Pick one (\"list\" to list options, empty to skip): \x1b[0m");
    t.send("\r");
    let (output, result) = t.result();
    assert!(output.contains("No data entered, skipping."), "{output:?}");
    assert_eq!(result, "Ok(None)");

    let mut t = terminal("menu-now");
    let menu = t.expect(PROMPT);
    assert!(
        menu.contains("alpha") && menu.contains("gamma!") && menu.ends_with("\r\n\r\n"),
        "{menu:?}"
    );
    t.send("\x04");
    assert_eq!(t.result().1, "Err(ECANCELED)");
}

#[test]
fn test_prompt_loop_yes_no() {
    for (input, expected) in [
        ("yes\r", "Some(true)"),
        ("n\r", "Some(false)"),
        ("1\r", "Some(true)"),
        ("\r", "None"),
    ] {
        let mut t = terminal("yes-no");
        t.expect("\x1b[0;1;39m‣ Sure: \x1b[0m");
        t.send(input);
        assert_eq!(t.result().1, format!("Ok({expected})"), "{input:?}");
    }
}

#[test]
fn test_chrome() {
    let mut t = terminal("chrome");
    let bar = "\x1b[0;44;1;37m";
    assert_eq!(
        t.expect("\x1b[6n"),
        format!(
            "\x1b[H\x1b[2J\
             \x1b[1;1H{bar}\x1b[K\r\n{bar}     The top\x1b[K\r\n{bar}\x1b[K\r\n\x1b[0m\x1b[K\
             \x1b[21;1H\x1b[0m\x1b[K\r\n{bar}\x1b[K\r\n{bar}    The bottom\x1b[K\r\n{bar}\x1b[K\x1b[0m\
             \x1b[5;20r\x1b[5;1H"
        )
    );
    // In the bar at the bottom, where the cursor must not stay.
    t.send("\x1b[23;1R");
    let output = "\x1b[22;1H\x1b[0m\x1b[K\r\n\x1b[0m\x1b[K\r\n\x1b[0m\x1b[K\x1b[r\r\n\x1b[20;1H";
    assert_eq!(t.result(), (output.into(), "true".into()));
}
