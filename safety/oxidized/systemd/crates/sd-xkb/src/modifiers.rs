//! `src/xkbcomp/vmod.c` of libxkbcommon

use crate::ast::{Expr, Name};
use crate::context::{Context, lossy};
use crate::expr;

/// `XKB_MAX_MODS`
const MAX: usize = 32;

const REAL: [&str; 8] = [
    "Shift", "Lock", "Control", "Mod1", "Mod2", "Mod3", "Mod4", "Mod5",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Real,
    Virtual,
    Both,
}

/// The modifiers that have been declared up to here. What the virtual ones are mapped to does not matter for whether a
/// keymap compiles.
#[derive(Clone, Debug, Default)]
pub struct Modifiers {
    declared: Vec<Name>,
}

impl Modifiers {
    /// `XkbModNameToIndex()`
    pub fn index(&self, name: &[u8], which: Which) -> Option<usize> {
        let real = REAL.iter().position(|real| real.as_bytes() == name);
        let declared = || self.declared.iter().position(|other| other == name);
        match which {
            Which::Real => real,
            Which::Virtual => declared().map(|i| REAL.len() + i),
            Which::Both => real.or_else(|| declared().map(|i| REAL.len() + i)),
        }
    }

    /// `HandleVModDef()`: false after a message.
    pub fn declare(&mut self, ctx: &Context<'_>, name: &Name, value: Option<&Expr>) -> bool {
        if value.is_some_and(|value| expr::modifier_mask(ctx, value, self, Which::Real).is_none()) {
            ctx.plain_error(format_args!("Declaration of {} ignored", lossy(name)));
            return false;
        }
        if self.index(name, Which::Real).is_some() {
            ctx.plain_error(format_args!(
                "Can't add a virtual modifier named \"{}\"; there is already a non-virtual modifier with \
                 this name! Ignored",
                lossy(name)
            ));
            return false;
        }
        if self.declared.contains(name) {
            return true;
        }
        if REAL.len() + self.declared.len() >= MAX {
            ctx.plain_error(format_args!(
                "Cannot define virtual modifier {}: too many modifiers defined (maximum {MAX})",
                lossy(name)
            ));
            return false;
        }
        self.declared.push(name.clone());
        true
    }
}
