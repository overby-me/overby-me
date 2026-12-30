//! A small tree of files, and what comes of changes to it. `library.rs` asks libxkbcommon about them as well.

use std::path::Path;

pub const FILES: &[(&str, &str)] = &[
    (
        "rules/evdev",
        "! $nice = us de
! model = keycodes types compat symbols
  *     = evdev    basic basic  pc
! layout  variant = symbols
  $nice   <any>   = +%l%(v)
! layout[any] variant[any] = symbols
  $nice <any>              = +%l[%i]%(v[%i]):%i
! option = symbols
  ctrl:nocaps = +ctrl(nocaps)
  all:layouts = +extra:all
",
    ),
    (
        "keycodes/evdev",
        "default xkb_keycodes \"evdev\" { minimum = 8; <AE01> = 10; alias <X1> = <AE01>; indicator 1 = \"Caps Lock\"; };",
    ),
    (
        "types/basic",
        "xkb_types \"basic\" {
    virtual_modifiers LevelThree, NumLock = Mod2;
    type \"ONE_LEVEL\" { modifiers = None; map[None] = Level1; level_name[Level1] = \"Any\"; };
    type \"FOUR\" { modifiers = Shift+LevelThree; map[Shift] = 2; map[LevelThree] = Level3; preserve[Shift] = Shift; };
};",
    ),
    (
        "compat/basic",
        "xkb_compatibility \"basic\" {
    virtual_modifiers LevelThree;
    interpret.repeat = False;
    setMods.clearLocks = True;
    interpret Num_Lock+AnyOf(all) { virtualModifier = LevelThree; action = LockMods(modifiers=NumLock); };
    interpret Any+Exactly(Lock) { action = SetMods(modifiers=modMapMods, !clearLocks); useModMapMods = level1; };
    indicator \"Caps Lock\" { whichModState = Locked; modifiers = Lock; };
};",
    ),
    (
        "symbols/pc",
        "default partial alphanumeric_keys xkb_symbols \"pc\" {
    key <ESC> { [ Escape ] };
    modifier_map Lock { Caps_Lock, <CAPS> };
    include \"ctrl\"
};",
    ),
    (
        "symbols/ctrl",
        "xkb_symbols \"basic\" { key <LCTL> { type = \"ONE_LEVEL\", symbols[Group1] = [ Control_L ], actions[1] = [ NoAction() ] }; };
partial xkb_symbols \"nocaps\" { replace key <CAPS> { [ Control_L ] }; };",
    ),
    ("symbols/extra", "xkb_symbols { key <I1> { [ {a, \"b\"}, \"cd\", {} ] }; };"),
    (
        "symbols/us",
        "default xkb_symbols \"basic\" { name[Group1] = \"English\"; key <AE01> { [ 1, exclam ] }; };
xkb_symbols \"intl\" { include \"us(basic)\" key <AE02> { [], [ 2, at ] }; };",
    ),
    ("symbols/de", "default xkb_symbols \"basic\" { include \"us\" name[Group1] = \"German\"; };"),
    ("symbols/two", "xkb_symbols { name[Group1] = \"One\"; name[Group2] = \"Two\"; };"),
];

/// Layout, variant and options, and a part of a message if there is no such keymap.
pub const NAMES: &[(&str, &str, &str, Option<&str>)] = &[
    ("", "", "", None),
    ("us", "", "", None),
    ("us", "intl", "", None),
    ("us,de", "intl,basic", "ctrl:nocaps,all:layouts", None),
    ("de,us,de", ",,", "ctrl:nocaps!2", None),
    (
        "us",
        "none",
        "",
        Some("Couldn't process include statement for 'us(none)'"),
    ),
    (
        "us,de",
        "none",
        "",
        Some("Couldn't process include statement for 'us(none)'"),
    ),
    // Without a rule it is ignored.
    ("fr", "", "", None),
    ("us", "", "nothing:here", None),
    (
        "us",
        "intl)(",
        "",
        Some("Failed to generate parsed XKB file from components"),
    ),
];

/// The new contents of a file, and a part of the message if nothing comes of it.
pub const CHANGES: &[(&str, &str, Option<&str>)] = &[
    ("symbols/de", "", Some("Couldn't read XKB file de")),
    (
        "symbols/de",
        "xkb_symbols { }; xkb_symbols \"b\" { foo; };",
        None,
    ),
    (
        "symbols/de",
        "# nothing",
        Some("Couldn't process include statement for 'de'"),
    ),
    (
        "symbols/de",
        "xkb_types { };",
        Some("Include file of wrong type"),
    ),
    (
        "symbols/de",
        "xkb_symbols { }",
        Some("unexpected end of file"),
    ),
    (
        "symbols/de",
        "xkb_symbols { }; and more",
        Some("unexpected identifier"),
    ),
    ("symbols/de", "default xkb_symbols { }; and more", None),
    (
        "symbols/de",
        "xkb_symbols \"a\" { }; xkb_symbols { foo };",
        Some("unexpected }"),
    ),
    ("symbols/de", "\u{feff}xkb_symbols { };", None),
    (
        "symbols/de",
        "\u{e9}",
        Some("unexpected non-ASCII character."),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { [ a, SetMods() ] }; };",
        Some("unexpected ("),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { [ {}, SetMods() ] }; };",
        None,
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { [ {}, {} ], repeat = no, vmods = LevelThree }; };",
        None,
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { vmods = Shift }; };",
        Some("Expected a virtual modifier mask"),
    ),
    // An action that is not right is left out.
    (
        "symbols/de",
        "xkb_symbols { key <A> { [ Foo(a=1), SetMods(x) ] }; };",
        None,
    ),
    (
        "symbols/de",
        "xkb_symbols { SetMods.x = 1; };",
        Some("Field x is not defined"),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { [a], symbols[1] = [b] }; };",
        Some("already defined"),
    ),
    (
        "symbols/de",
        "xkb_symbols { key.repeat = yes; key <A> { [a] }; };",
        None,
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { symbols[33] = [b] }; };",
        Some("Group index 33 is out of range"),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { foo = 1 }; };",
        Some("Unknown field \"foo\""),
    ),
    (
        "symbols/de",
        "xkb_symbols { modifier_map LevelThree { <A> }; };",
        Some("non-modifier \"LevelThree\""),
    ),
    ("symbols/de", "xkb_symbols { include \"us:33\" };", None),
    ("symbols/de", "xkb_symbols { include \"us(\" };", None),
    (
        "symbols/de",
        "xkb_symbols { include \"de\" };",
        Some("Exceeded include depth threshold"),
    ),
    (
        "symbols/de",
        "xkb_symbols { include \"two\" };",
        Some("Failed to compile xkb_symbols"),
    ),
    (
        "symbols/de",
        "xkb_symbols { include \"%H/there/is/none\" };",
        Some("Couldn't process include statement for '%H"),
    ),
    (
        "symbols/de",
        "xkb_symbols { include \"%x\" };",
        Some("unknown % format"),
    ),
    (
        "symbols/de",
        "xkb_symbols { virtual_modifiers A = Shift, B, Lock; };",
        Some("already a non-virtual modifier"),
    ),
    (
        "symbols/de",
        "xkb_symbols { virtual_modifiers A = B; };",
        Some("Declaration of A ignored"),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { [ \"\\u{41}\\101\\n\", 0x41, 5 ] }; };",
        None,
    ),
    // Half of a surrogate pair becomes U+FFFD, and what is no number of a character nothing.
    (
        "symbols/de",
        "xkb_symbols { modifier_map Lock { \"\\u{d800}\" }; };",
        None,
    ),
    (
        "symbols/de",
        "xkb_symbols { modifier_map Lock { \"\\u{110000}\" }; };",
        Some("empty string"),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A> { [ \"a ] }; };",
        Some("unterminated string literal"),
    ),
    (
        "symbols/de",
        "xkb_symbols { key <A { [ a ] }; };",
        Some("unterminated key name literal"),
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { <A> = 4294967294; };",
        None,
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { <A> = 4294967295; };",
        Some("Illegal keycode 4294967295"),
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { <A> = 9223372036854775808; };",
        Some("malformed number literal"),
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { indicator 33 = \"x\"; };",
        Some("Illegal indicator index (33)"),
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { indicator 3 = x; };",
        Some("of type string not found"),
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { middle = 3; };",
        Some("unknown field \"middle\""),
    ),
    (
        "keycodes/evdev",
        "xkb_keycodes { virtual_modifiers A; };",
        Some("Ignoring virtual modifiers definition"),
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { modifiers = Shift; modifiers = Shift; }; };",
        Some("Failed to compile xkb_types"),
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { modifiers = LevelThree; }; };",
        Some("\"LevelThree\" of type int is unknown"),
    ),
    (
        "types/basic",
        "xkb_types { virtual_modifiers NumLock; type \"A\" { map[Shift] = 1 + 2 * 3 - 4 / 2; }; };",
        None,
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { map[Shift] = 1 / 0; }; };",
        Some("Cannot divide by zero"),
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { map[Shift] = Level2049; }; };",
        Some("Level index 2049 is out of range"),
    ),
    (
        "types/basic",
        "xkb_types { virtual_modifiers NumLock; type \"A\" { map[~Shift] = -(-2); }; };",
        None,
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { map[-Shift] = 2; }; };",
        Some("The '-' unary operator"),
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { map = 2; }; };",
        Some("Missing subscript for key type map entry"),
    ),
    (
        "types/basic",
        "xkb_types { virtual_modifiers NumLock; type \"A\" { type.foo = 2; }; };",
        None,
    ),
    (
        "types/basic",
        "xkb_types { type \"A\" { key.foo = 2; }; };",
        Some("Cannot set global defaults for \"key\""),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a+Foo(Shift) { }; };",
        Some("Illegal modifier predicate \"Foo\""),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a+any { action = Private(type=0x86, data=\"12345678\"); }; };",
        Some("Failed to compile xkb_compatibility"),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { action = PtrBtn(button=default, count=256); }; };",
        Some("Illegal count 256"),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { action = SetPtrDflt(button=-1); }; };",
        None,
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { action = SwitchScreen(screen=-129); }; };",
        Some("Illegal screen value -129"),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { action = LockGroup(group=+33); }; };",
        Some("Group index 33 is out of range"),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { action = RedirectKey(foo=1); }; };",
        Some("Unknown field name foo"),
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { action = RedirectKey(data[99]=1); }; };",
        None,
    ),
    (
        "compat/basic",
        "xkb_compat { interpret a { locking = 7; }; group 1 = Shift; indicator \"x\" { index = 1; }; };",
        None,
    ),
    (
        "compat/basic",
        "xkb_compat { indicator \"x\" { groups = Group1 + all - 0x2; controls = MouseKeys; }; };",
        None,
    ),
    (
        "compat/basic",
        "xkb_compat { indicator \"x\" { controls = Foo; }; };",
        Some("must be a controls mask"),
    ),
    (
        "rules/evdev",
        "! model = keycodes\n* = evdev\n",
        Some("No components returned from XKB rules"),
    ),
    (
        "rules/evdev",
        "! model = keycodes types\n* = evdev\n",
        Some("must have same number of values as mapping line"),
    ),
    (
        "rules/evdev",
        "! model = foo\n",
        Some("\"foo\" is not a valid value here"),
    ),
    (
        "rules/evdev",
        "! model model = types\n",
        Some("\"model\" appears twice"),
    ),
    (
        "rules/evdev",
        "! model[1] = types\n",
        Some("\"model\" cannot be followed by a group index"),
    ),
    ("rules/evdev", "! model\n", Some("unexpected token")),
    (
        "rules/evdev",
        "! include evdev\n",
        Some("maximum include depth (5) exceeded"),
    ),
    (
        "rules/evdev",
        "! include other\n",
        Some("Failed to open included XKB rules \"other\""),
    ),
    (
        "rules/evdev",
        "! model = keycodes types compat symbols\n* = evdev \\\nbasic basic pc+%i\n",
        Some("Invalid %i in %-expansion"),
    ),
    (
        "rules/evdev",
        "! model = keycodes types compat symbols\n<any> = evdev \\\nbasic basic pc+%x\n",
        Some("invalid %-expansion"),
    ),
    (
        "rules/evdev",
        "! $m = pc105\n! model = keycodes types compat symbols\n$m = evdev basic basic pc // all\n",
        None,
    ),
];

pub fn write(dir: &Path, changes: &[(&str, &str)]) {
    for (name, text) in FILES.iter().chain(changes) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}
