//! `src/xkbcomp/action.c` of libxkbcommon: which fields an action may have, and with which values.

use crate::ast::{Binary, Expr, Name, Unary};
use crate::context::{Context, id, lossy};
use crate::expr::{self, Entry, is_name};
use crate::modifiers::{Modifiers, Which};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    None,
    Void,
    SetMods,
    LatchMods,
    LockMods,
    SetGroup,
    LatchGroup,
    LockGroup,
    MovePtr,
    PtrBtn,
    LockPtrBtn,
    SetPtrDflt,
    Terminate,
    SwitchScreen,
    SetControls,
    LockControls,
    Private,
    /// Not supported, but no mistake.
    Legacy,
}

/// The first name of each is the one for messages.
const KINDS: &[(&str, Kind)] = &[
    ("NoAction", Kind::None),
    ("VoidAction", Kind::Void),
    ("SetMods", Kind::SetMods),
    ("LatchMods", Kind::LatchMods),
    ("LockMods", Kind::LockMods),
    ("SetGroup", Kind::SetGroup),
    ("LatchGroup", Kind::LatchGroup),
    ("LockGroup", Kind::LockGroup),
    ("MovePtr", Kind::MovePtr),
    ("MovePointer", Kind::MovePtr),
    ("PtrBtn", Kind::PtrBtn),
    ("PointerButton", Kind::PtrBtn),
    ("LockPtrBtn", Kind::LockPtrBtn),
    ("LockPtrButton", Kind::LockPtrBtn),
    ("LockPointerButton", Kind::LockPtrBtn),
    ("LockPointerBtn", Kind::LockPtrBtn),
    ("SetPtrDflt", Kind::SetPtrDflt),
    ("SetPointerDefault", Kind::SetPtrDflt),
    ("Terminate", Kind::Terminate),
    ("TerminateServer", Kind::Terminate),
    ("SwitchScreen", Kind::SwitchScreen),
    ("SetControls", Kind::SetControls),
    ("LockControls", Kind::LockControls),
    ("Private", Kind::Private),
    ("RedirectKey", Kind::Legacy),
    ("Redirect", Kind::Legacy),
    ("ISOLock", Kind::Legacy),
    ("ActionMessage", Kind::Legacy),
    ("MessageAction", Kind::Legacy),
    ("Message", Kind::Legacy),
    ("DeviceBtn", Kind::Legacy),
    ("DevBtn", Kind::Legacy),
    ("DevButton", Kind::Legacy),
    ("DeviceButton", Kind::Legacy),
    ("LockDeviceBtn", Kind::Legacy),
    ("LockDevBtn", Kind::Legacy),
    ("LockDevButton", Kind::Legacy),
    ("LockDeviceButton", Kind::Legacy),
    ("DeviceValuator", Kind::Legacy),
    ("DevVal", Kind::Legacy),
    ("DeviceVal", Kind::Legacy),
    ("DevValuator", Kind::Legacy),
];

/// Other names of a field, and the one for messages.
const FIELDS: &[(&str, &str)] = &[
    ("clearLocks", "clearLocks"),
    ("latchToLock", "latchToLock"),
    ("genKeyEvent", "genKeyEvent"),
    ("generateKeyEvent", "genKeyEvent"),
    ("report", "report"),
    ("default", "default"),
    ("affect", "affect"),
    ("increment", "increment"),
    ("modifiers", "modifiers"),
    ("mods", "modifiers"),
    ("group", "group"),
    ("x", "x"),
    ("y", "y"),
    ("accel", "accel"),
    ("accelerate", "accel"),
    ("repeat", "accel"),
    ("button", "button"),
    ("value", "value"),
    ("controls", "controls"),
    ("ctrls", "controls"),
    ("type", "type"),
    ("count", "count"),
    ("screen", "screen"),
    ("same", "same"),
    ("sameServer", "same"),
    ("data", "data"),
    ("device", "device"),
    ("dev", "device"),
    ("key", "key"),
    ("keycode", "key"),
    ("kc", "key"),
    ("clearmods", "clearmods"),
    ("clearmodifiers", "clearmods"),
    ("lockOnRelease", "lockOnRelease"),
    ("unlockOnPress", "unlockOnPress"),
    ("latchOnPress", "latchOnPress"),
];

const LOCK_WHICH: &[Entry] = &[("both", 0), ("lock", 1), ("neither", 2), ("unlock", 3)];
const POINTER_DEFAULTS: &[Entry] = &[("dfltbtn", 1), ("defaultbutton", 1), ("button", 1)];

/// The data of a private action.
const MAX_DATA: usize = 7;

fn kind(ctx: &Context<'_>, name: &[u8]) -> Option<Kind> {
    let kind = KINDS.iter().find(|(text, _)| is_name(name, text));
    if kind.is_none() {
        ctx.error(
            id::UNKNOWN_ACTION_TYPE,
            format_args!("Unknown action {}", lossy(name)),
        );
    }
    kind.map(|(_, kind)| *kind)
}

/// One field of an action, and its value.
struct Field<'a> {
    ctx: &'a Context<'a>,
    kind: Kind,
    name: &'static str,
    index: Option<&'a Expr>,
    value: &'a Expr,
}

impl Field<'_> {
    fn kind_name(&self) -> &'static str {
        KINDS
            .iter()
            .find(|(_, kind)| *kind == self.kind)
            .map_or("", |(name, _)| name)
    }

    fn mismatch(&self, wanted: &str) -> bool {
        let id = if self.name == "group" {
            id::UNSUPPORTED_GROUP_INDEX
        } else {
            id::WRONG_FIELD_TYPE
        };
        self.ctx.error(
            id,
            format_args!(
                "Value of {} field must be of type {wanted}; Action {} definition ignored",
                self.name,
                self.kind_name()
            ),
        );
        false
    }

    /// An array is only the data of a private action.
    fn is_plain(&self) -> bool {
        if self.index.is_some() {
            self.ctx.error(
                id::WRONG_FIELD_TYPE,
                format_args!(
                    "The {} field in the {} action is not an array; Action definition ignored",
                    self.name,
                    self.kind_name()
                ),
            );
        }
        self.index.is_none()
    }

    fn boolean(&self) -> bool {
        self.is_plain()
            && (expr::boolean(self.ctx, self.value).is_some() || self.mismatch("boolean"))
    }

    fn enumeration(&self, entries: &[Entry], wanted: &str) -> bool {
        self.is_plain()
            && (expr::enumeration(self.ctx, self.value, entries).is_some() || self.mismatch(wanted))
    }

    fn affect(&self) -> bool {
        self.enumeration(LOCK_WHICH, "lock, unlock, both, neither")
    }

    /// The value without a sign in front, which makes it relative, and whether it is negative.
    fn unsigned(&self) -> (&Expr, bool) {
        match self.value {
            Expr::Unary(Unary::Negate, child) => (child, true),
            Expr::Unary(Unary::Plus, child) => (child, false),
            value => (value, false),
        }
    }

    fn in_range(
        &self,
        value: i64,
        range: std::ops::RangeInclusive<i64>,
        message: std::fmt::Arguments<'_>,
    ) -> bool {
        let is_good = range.contains(&value);
        if !is_good {
            self.ctx.plain_error(message);
        }
        is_good
    }

    fn modifiers(&self, modifiers: &Modifiers) -> bool {
        if !self.is_plain() {
            return false;
        }
        if let Expr::Ident(name) = self.value
            && (is_name(name, "usemodmapmods") || is_name(name, "modmapmods"))
        {
            return true;
        }
        expr::modifier_mask(self.ctx, self.value, modifiers, Which::Both).is_some()
            || self.mismatch("modifier mask")
    }

    fn position(&self) -> bool {
        if !self.is_plain() {
            return false;
        }
        let Some(value) = expr::integer(self.ctx, self.value) else {
            return self.mismatch("integer");
        };
        self.in_range(
            value,
            i16::MIN.into()..=i16::MAX.into(),
            format_args!(
                "The {} field in the {} action must be in range -32768..32767, but got {value}. \
                 Action definition ignored",
                self.name,
                self.kind_name()
            ),
        )
    }

    fn button(&self, is_default: bool) -> bool {
        if !self.is_plain() {
            return false;
        }
        let value = if is_default {
            self.unsigned().0
        } else {
            self.value
        };
        let Some(button) = expr::button(self.ctx, value) else {
            return self.mismatch("integer (range 1..5)");
        };
        if !is_default {
            return self.in_range(
                button,
                0..=5,
                format_args!(
                    "Button must specify default or be in the range 1..5; Illegal button value {button} ignored"
                ),
            );
        }
        if button == 0 {
            self.ctx.plain_error(
                "Cannot set default pointer button to \"default\"; Illegal default button setting ignored",
            );
            return false;
        }
        self.in_range(
            button,
            1..=5,
            format_args!(
                "New default button value must be in the range 1..5; Illegal default button value {button} ignored"
            ),
        )
    }

    fn count(&self) -> bool {
        if !self.is_plain() {
            return false;
        }
        let Some(count) = expr::integer(self.ctx, self.value) else {
            return self.mismatch("integer");
        };
        self.in_range(
            count,
            0..=255,
            format_args!(
                "The count field must have a value in the range 0..255; Illegal count {count} ignored"
            ),
        )
    }

    fn screen(&self) -> bool {
        if !self.is_plain() {
            return false;
        }
        let (value, is_negative) = self.unsigned();
        let Some(screen) = expr::integer(self.ctx, value) else {
            return self.mismatch("integer (-128..127)");
        };
        let screen = if is_negative {
            screen.wrapping_neg()
        } else {
            screen
        };
        self.in_range(
            screen,
            -128..=127,
            format_args!(
                "Screen index must be in the range -128..127; Illegal screen value {screen} ignored"
            ),
        )
    }

    fn private_type(&self) -> bool {
        if !self.is_plain() {
            return false;
        }
        let Some(kind) = expr::integer(self.ctx, self.value) else {
            return self.mismatch("integer");
        };
        self.in_range(
            kind,
            0..=255,
            format_args!(
                "Private action type must be in the range 0..255; Illegal type {kind} ignored"
            ),
        )
    }

    fn private_data(&self) -> bool {
        let Some(index) = self.index else {
            let Some(text) = expr::string(self.ctx, self.value) else {
                return self.mismatch("string");
            };
            return (1..=MAX_DATA).contains(&text.len());
        };
        let Some(index) = expr::integer(self.ctx, index) else {
            self.ctx
                .plain_error("Array subscript must be integer; Illegal subscript ignored");
            return false;
        };
        if !self.in_range(
            index,
            0..=MAX_DATA as i64 - 1,
            format_args!(
                "The data for a private action is {MAX_DATA} bytes long; Attempt to use data[{index}] ignored"
            ),
        ) {
            return false;
        }
        let Some(datum) = expr::integer(self.ctx, self.value) else {
            return self.mismatch("integer");
        };
        self.in_range(
            datum,
            0..=255,
            format_args!(
                "All data for a private action must be 0..255; Illegal datum {datum} ignored"
            ),
        )
    }

    /// The handlers in `handleAction`: whether the action has this field, and whether the value is right.
    fn check(&self, modifiers: &Modifiers) -> bool {
        use Kind::*;
        match (self.kind, self.name) {
            (Legacy, _) => true,
            (None | Void | Terminate, name) => {
                self.ctx.error(
                    id::INVALID_ACTION_FIELD,
                    format_args!(
                        "The \"{}\" action takes no argument, but got \"{name}\" field; Action definition ignored",
                        self.kind_name()
                    ),
                );
                false
            }
            (SetMods | LatchMods | LockMods, "modifiers") => self.modifiers(modifiers),
            (SetMods | LatchMods | LockMods, "unlockOnPress")
            | (SetMods | LatchMods | SetGroup | LatchGroup, "clearLocks")
            | (LatchMods | LatchGroup, "latchToLock")
            | (LatchMods, "latchOnPress")
            | (LockGroup, "lockOnRelease")
            | (MovePtr, "accel")
            | (SwitchScreen, "same") => self.boolean(),
            (LockMods | LockPtrBtn | LockControls, "affect") => self.affect(),
            (SetGroup | LatchGroup | LockGroup, "group") => {
                self.is_plain()
                    && (expr::group(self.ctx, self.unsigned().0).is_some()
                        || self.mismatch("integer"))
            }
            (MovePtr, "x" | "y") => self.position(),
            (PtrBtn | LockPtrBtn, "button") => self.button(false),
            (PtrBtn | LockPtrBtn, "count") => self.count(),
            (SetPtrDflt, "affect") => self.enumeration(POINTER_DEFAULTS, "pointer component"),
            (SetPtrDflt, "button" | "value") => self.button(true),
            (SwitchScreen, "screen") => self.screen(),
            (SetControls | LockControls, "controls") => {
                self.is_plain()
                    && (expr::mask(self.ctx, self.value, expr::CONTROLS).is_some()
                        || self.mismatch("controls mask"))
            }
            (Private, "type") => self.private_type(),
            (Private, "data") => self.private_data(),
            (_, name) => {
                self.ctx.error(
                    id::INVALID_ACTION_FIELD,
                    format_args!(
                        "Field {name} is not defined for an action of type {}; Action definition ignored",
                        self.kind_name()
                    ),
                );
                false
            }
        }
    }
}

fn field_name(name: &[u8]) -> Option<&'static str> {
    FIELDS
        .iter()
        .find(|(text, _)| is_name(name, text))
        .map(|(_, field)| *field)
}

/// `HandleActionDef()`: false after a message.
pub fn check(ctx: &Context<'_>, expr: &Expr, modifiers: &Modifiers) -> bool {
    let Expr::Action(name, args) = expr else {
        ctx.error(
            id::WRONG_FIELD_TYPE,
            format_args!("Expected an action definition, found {}", expr.kind()),
        );
        return false;
    };
    let Some(kind) = kind(ctx, name) else {
        return false;
    };
    args.iter().all(|arg| {
        // `field`, `!field` and `field = value`
        let (field, value) = match arg {
            Expr::Binary(Binary::Assign, field, value) => (&**field, &**value),
            Expr::Unary(Unary::Not | Unary::Invert, field) => (&**field, &Expr::Boolean(false)),
            field => (field, &Expr::Boolean(true)),
        };
        let Some((element, field, index)) = expr::lhs(ctx, field) else {
            return false;
        };
        if let Some(element) = element {
            ctx.error(
                id::GLOBAL_DEFAULTS_WRONG_SCOPE,
                format_args!(
                    "Cannot change defaults in an action definition; Ignoring attempt to change \"{}.{}\".",
                    lossy(element),
                    lossy(field)
                ),
            );
            return false;
        }
        let Some(name) = field_name(field) else {
            ctx.error(
                id::INVALID_ACTION_FIELD,
                format_args!("Unknown field name {}", lossy(field)),
            );
            return false;
        };
        Field {
            ctx,
            kind,
            name,
            index,
            value,
        }
        .check(modifiers)
    })
}

/// `SetDefaultActionField()`: `SetMods.clearLocks = true;`
pub fn check_default(
    ctx: &Context<'_>,
    (element, field, index): (&Name, &Name, Option<&Expr>),
    value: &Expr,
    modifiers: &Modifiers,
) -> bool {
    let Some(kind) = kind(ctx, element) else {
        return false;
    };
    let Some(name) = field_name(field) else {
        ctx.error(
            id::INVALID_ACTION_FIELD,
            format_args!("\"{}\" is not a legal field name", lossy(field)),
        );
        return false;
    };
    Field {
        ctx,
        kind,
        name,
        index,
        value,
    }
    .check(modifiers)
}
