//! `src/shared/ioprio-util.c`

use crate::parse_util::{safe_atoi, safe_atou_bounded};
use crate::{Errno, Result};

pub const IOPRIO_CLASS_NONE: i32 = 0;
pub const IOPRIO_CLASS_RT: i32 = 1;
pub const IOPRIO_CLASS_BE: i32 = 2;
pub const IOPRIO_CLASS_IDLE: i32 = 3;

const NR_CLASSES: u32 = 8;
const NR_LEVELS: i32 = 8;
const CLASS_SHIFT: i32 = 13;
const DATA_MASK: i32 = (1 << CLASS_SHIFT) - 1;

/// What `IOPRIO_CLASS_NONE` amounts to, whatever its data.
pub const IOPRIO_DEFAULT_CLASS_AND_PRIO: i32 = ioprio_prio_value(IOPRIO_CLASS_BE, 4);

const CLASS_NAMES: [&str; 4] = ["none", "realtime", "best-effort", "idle"];

pub const fn ioprio_prio_class(value: i32) -> i32 {
    value >> CLASS_SHIFT & (NR_CLASSES as i32 - 1)
}

/// The level and the hint.
pub const fn ioprio_prio_data(value: i32) -> i32 {
    value & DATA_MASK
}

pub const fn ioprio_prio_value(class: i32, data: i32) -> i32 {
    class << CLASS_SHIFT | data & DATA_MASK
}

pub fn ioprio_normalize(value: i32) -> i32 {
    if ioprio_prio_class(value) == IOPRIO_CLASS_NONE {
        IOPRIO_DEFAULT_CLASS_AND_PRIO
    } else {
        value
    }
}

pub fn ioprio_class_is_valid(class: i32) -> bool {
    (IOPRIO_CLASS_NONE..=IOPRIO_CLASS_IDLE).contains(&class)
}

pub fn ioprio_priority_is_valid(priority: i32) -> bool {
    (0..NR_LEVELS).contains(&priority)
}

pub fn ioprio_parse_priority(s: &str) -> Result<i32> {
    Some(safe_atoi(s)?)
        .filter(|i| ioprio_priority_is_valid(*i))
        .ok_or(Errno::EINVAL)
}

/// Classes without a name are given as numbers.
pub fn ioprio_class_to_string_alloc(class: i32) -> Result<String> {
    if class < 0 || class >= NR_CLASSES as i32 {
        return Err(Errno::ERANGE);
    }
    Ok(CLASS_NAMES
        .get(class as usize)
        .map_or_else(|| class.to_string(), |s| s.to_string()))
}

pub fn ioprio_class_from_string(s: &str) -> Result<i32> {
    match CLASS_NAMES.iter().position(|name| *name == s) {
        Some(class) => Ok(class as i32),
        // Whatever is wrong with the number, C says EINVAL.
        None => safe_atou_bounded(s, 0, NR_CLASSES - 1)
            .map(|class| class as i32)
            .or(Err(Errno::EINVAL)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_have_names_or_numbers() {
        assert_eq!(ioprio_class_from_string("realtime"), Ok(IOPRIO_CLASS_RT));
        assert_eq!(ioprio_class_from_string("3"), Ok(IOPRIO_CLASS_IDLE));
        assert_eq!(ioprio_class_from_string("8"), Err(Errno::EINVAL));
        assert_eq!(
            ioprio_class_to_string_alloc(2).as_deref(),
            Ok("best-effort")
        );
        assert_eq!(ioprio_class_to_string_alloc(5).as_deref(), Ok("5"));
        assert_eq!(ioprio_parse_priority("7"), Ok(7));
        assert_eq!(ioprio_parse_priority("8"), Err(Errno::EINVAL));
    }

    #[test]
    fn values_are_composed_of_class_and_data() {
        let v = ioprio_prio_value(IOPRIO_CLASS_RT, 5);
        assert_eq!(
            (ioprio_prio_class(v), ioprio_prio_data(v)),
            (IOPRIO_CLASS_RT, 5)
        );
        assert_eq!(
            ioprio_normalize(ioprio_prio_value(IOPRIO_CLASS_NONE, 7)),
            2 << 13 | 4
        );
    }
}
