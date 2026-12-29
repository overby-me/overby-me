//! Variants from the arguments that the macros `SD_JSON_BUILD_*()` write.

use std::ffi::{VaList, c_char, c_int, c_void};

use super::{
    BASE32HEX, BASE64, CResult, EINVAL, HEX, MAGIC_NULL, OCTESCAPE, Ptr, Variant, new_array,
    new_array_bytes, new_array_strv, new_boolean, new_encoded, new_integer, new_object, new_real,
    new_stringn, new_text, new_unsigned, not_reached, put_new, sd_json_parse,
};
use crate::ffi::assert_return;
use crate::sd_id128::sd_id128_t;
use sd_basic::id128::Id128;

/// What the next argument is. It determines the types of those after it.
mod command {
    use std::ffi::c_int;

    pub(super) const STRING: c_int = 0;
    pub(super) const INTEGER: c_int = 1;
    pub(super) const UNSIGNED: c_int = 2;
    pub(super) const REAL: c_int = 3;
    pub(super) const BOOLEAN: c_int = 4;
    pub(super) const ARRAY_BEGIN: c_int = 5;
    pub(super) const ARRAY_END: c_int = 6;
    pub(super) const OBJECT_BEGIN: c_int = 7;
    pub(super) const OBJECT_END: c_int = 8;
    pub(super) const PAIR: c_int = 9;
    pub(super) const PAIR_CONDITION: c_int = 10;
    pub(super) const NULL: c_int = 11;
    pub(super) const VARIANT: c_int = 12;
    pub(super) const VARIANT_ARRAY: c_int = 13;
    pub(super) const LITERAL: c_int = 14;
    pub(super) const STRV: c_int = 15;
    pub(super) const BASE64: c_int = 16;
    pub(super) const BASE32HEX: c_int = 17;
    pub(super) const HEX: c_int = 18;
    pub(super) const OCTESCAPE: c_int = 19;
    pub(super) const BYTE_ARRAY: c_int = 20;
    pub(super) const ID128: c_int = 21;
    pub(super) const UUID: c_int = 22;
    pub(super) const CALLBACK: c_int = 23;
}

type sd_json_build_callback_t =
    Option<unsafe extern "C" fn(*mut Ptr, *const c_char, *mut c_void) -> c_int>;

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    TopLevel,
    End,
    ArrayElement,
    ObjectKey,
    ObjectValue,
}

/// An array or object that is not closed yet.
struct Level {
    expect: Expect,
    elements: Vec<Variant>,
    /// How many of the next elements are left out, `usize::MAX` for all.
    n_suppress: usize,
}

impl Level {
    /// Takes note that there is a value here.
    fn value(&mut self) -> CResult {
        self.expect = match self.expect {
            Expect::TopLevel => Expect::End,
            Expect::ObjectValue => Expect::ObjectKey,
            Expect::ArrayElement => Expect::ArrayElement,
            Expect::End | Expect::ObjectKey => return Err(EINVAL),
        };
        Ok(())
    }

    /// Adds one, or counts it as left out.
    fn add(&mut self, v: Option<Variant>) {
        match self.n_suppress {
            0 => self.elements.extend(v),
            usize::MAX => {}
            _ => self.n_suppress -= 1,
        }
    }
}

struct Builder<'a, 'b> {
    /// Not a copy: a caller of `sd_json_buildv()` may go on with the arguments after those that were read.
    ap: &'a mut VaList<'b>,
    /// The last one is where we are.
    levels: Vec<Level>,
    /// The last key, for callbacks.
    name: *const c_char,
}

impl Builder<'_, '_> {
    fn current(&mut self) -> CResult<&mut Level> {
        self.levels.last_mut().ok_or(EINVAL)
    }

    fn open(&mut self, expect: Expect) -> CResult {
        let current = self.current()?;
        current.value()?;
        let n_suppress = if current.n_suppress == 0 {
            0
        } else {
            usize::MAX
        };
        self.levels.push(Level {
            expect,
            elements: Vec::new(),
            n_suppress,
        });
        Ok(())
    }

    unsafe fn close(
        &mut self,
        expect: Expect,
        constructor: unsafe fn(*const Ptr, usize) -> CResult<Variant>,
    ) -> CResult {
        let current = self.current()?;
        if current.expect != expect {
            return Err(EINVAL);
        }
        let l = &current.elements;
        let v = if current.n_suppress == 0 {
            Some(constructor(l.as_ptr().cast(), l.len())?)
        } else {
            None
        };
        self.levels.pop();
        self.current()?.add(v);
        Ok(())
    }

    unsafe fn key(&mut self, condition: bool) -> CResult {
        let name: *const c_char = self.ap.next_arg();
        self.name = name;
        let current = self.current()?;
        current.expect = Expect::ObjectValue;
        let v = if condition && current.n_suppress == 0 {
            Some(new_stringn(name, usize::MAX)?)
        } else {
            None
        };
        if !condition && current.n_suppress != usize::MAX {
            // The key and the value
            current.n_suppress += 2;
        }
        current.add(v);
        Ok(())
    }

    /// Of a command that has one. Also one that is left out has to be read, and some mistakes in it still count.
    unsafe fn value(&mut self, command: c_int) -> CResult {
        self.current()?.value()?;
        let wanted = self.current()?.n_suppress == 0;
        let when = |v: CResult<Variant>| v.map(Some);
        let ap = &mut *self.ap;
        let v = match command {
            command::STRING => {
                let s: *const c_char = ap.next_arg();
                if wanted {
                    when(new_stringn(s, usize::MAX))
                } else {
                    Ok(None)
                }
            }
            command::INTEGER => when(new_integer(ap.next_arg())),
            command::UNSIGNED => when(new_unsigned(ap.next_arg())),
            command::REAL => when(new_real(ap.next_arg())),
            command::BOOLEAN => Ok(Some(new_boolean(ap.next_arg::<c_int>() != 0))),
            command::NULL => Ok(Some(Variant(MAGIC_NULL))),
            command::VARIANT => {
                let v: Ptr = ap.next_arg();
                Ok(Some(if v.is_null() {
                    Variant(MAGIC_NULL)
                } else {
                    Variant::new_ref(v)
                }))
            }
            command::LITERAL => {
                let l: *const c_char = ap.next_arg();
                let mut v = Variant(MAGIC_NULL);
                let null = std::ptr::null_mut();
                if !l.is_null() {
                    let r = sd_json_parse(l, 0, v.as_mut_ptr(), null, null);
                    if r < 0 {
                        return Err(r);
                    }
                }
                Ok(Some(v))
            }
            command::STRV => {
                let l: *mut *mut c_char = ap.next_arg();
                if wanted {
                    when(new_array_strv(l))
                } else {
                    Ok(None)
                }
            }
            command::ID128 | command::UUID => {
                let id: *const sd_id128_t = ap.next_arg();
                if id.is_null() {
                    not_reached();
                }
                if !wanted {
                    Ok(None)
                } else if command == command::ID128 {
                    when(new_text(&Id128::from(id.read()).to_string()))
                } else {
                    when(new_text(&Id128::from(id.read()).to_uuid_string()))
                }
            }
            command::CALLBACK => {
                let callback: *const c_void = ap.next_arg();
                let userdata: *mut c_void = ap.next_arg();
                if wanted {
                    let name = std::mem::replace(&mut self.name, std::ptr::null());
                    let callback =
                        std::mem::transmute::<*const c_void, sd_json_build_callback_t>(callback);
                    when(call(callback, name, userdata))
                } else {
                    Ok(None)
                }
            }
            _ => {
                let p: *const c_void = ap.next_arg();
                let n: usize = ap.next_arg();
                if wanted {
                    when(new_from_memory(command, p, n))
                } else {
                    Ok(None)
                }
            }
        }?;
        self.current()?.add(v);
        Ok(())
    }

    unsafe fn run(&mut self) -> CResult<Variant> {
        loop {
            let expect = self.current()?.expect;
            if expect == Expect::End {
                return self.current()?.elements.pop().ok_or(EINVAL);
            }
            match self.ap.next_arg::<c_int>() {
                command::ARRAY_BEGIN => self.open(Expect::ArrayElement)?,
                command::ARRAY_END => self.close(Expect::ArrayElement, new_array)?,
                command::OBJECT_BEGIN => self.open(Expect::ObjectKey)?,
                command::OBJECT_END => self.close(Expect::ObjectKey, new_object)?,
                command::PAIR | command::PAIR_CONDITION if expect != Expect::ObjectKey => {
                    return Err(EINVAL);
                }
                command::PAIR => self.key(true)?,
                command::PAIR_CONDITION => {
                    let condition = self.ap.next_arg::<c_int>() != 0;
                    self.key(condition)?;
                }
                c @ command::STRING..=command::CALLBACK => self.value(c)?,
                // Those of upstream's own programs, whose types are not public, and mistakes. What follows is not known.
                _ => return Err(EINVAL),
            }
        }
    }
}

unsafe fn call(
    callback: sd_json_build_callback_t,
    name: *const c_char,
    userdata: *mut c_void,
) -> CResult<Variant> {
    let mut v = Variant::NULL;
    if let Some(callback) = callback {
        let r = callback(v.as_mut_ptr(), name, userdata);
        if r < 0 {
            return Err(r);
        }
    }
    if v.is_null() {
        v = Variant(MAGIC_NULL);
    }
    Ok(v)
}

/// Of the commands with a pointer and a size.
unsafe fn new_from_memory(command: c_int, p: *const c_void, n: usize) -> CResult<Variant> {
    match command {
        command::VARIANT_ARRAY => new_array(p.cast(), n),
        command::BYTE_ARRAY => new_array_bytes(p, n),
        command::BASE64 => new_encoded(p, n, BASE64),
        command::BASE32HEX => new_encoded(p, n, BASE32HEX),
        command::HEX => new_encoded(p, n, HEX),
        command::OCTESCAPE => new_encoded(p, n, OCTESCAPE),
        _ => Err(EINVAL),
    }
}

/// A variant from the arguments that follow.
pub(crate) unsafe fn build(ap: &mut VaList<'_>) -> CResult<Variant> {
    Builder {
        ap,
        levels: vec![Level {
            expect: Expect::TopLevel,
            elements: Vec::new(),
            n_suppress: 0,
        }],
        name: std::ptr::null(),
    }
    .run()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_buildv(ret: *mut Ptr, mut ap: VaList<'_>) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, build(&mut ap))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_json_build(ret: *mut Ptr, mut args: ...) -> c_int {
    assert_return!(!ret.is_null(), EINVAL);
    put_new(ret, build(&mut args))
}
