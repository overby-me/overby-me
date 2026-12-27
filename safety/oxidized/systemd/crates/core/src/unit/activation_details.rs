//! Why a unit was activated. Paths and timers know the details.

use sd_basic::serialize::serialize_item;

use super::*;
use crate::path::{
    activation_details_path_append_env, activation_details_path_append_pair,
    activation_details_path_deserialize, activation_details_path_serialize,
};
use crate::timer::{
    activation_details_timer_append_env, activation_details_timer_append_pair,
    activation_details_timer_deserialize, activation_details_timer_serialize,
};

fn new_kind(t: UnitType) -> Option<ActivationDetailsKind> {
    match t {
        UnitType::Path => Some(ActivationDetailsKind::Path {
            trigger_path_filename: None,
        }),
        UnitType::Timer => Some(ActivationDetailsKind::Timer {
            last_trigger: DualTimestamp::NULL,
        }),
        _ => None,
    }
}

/// The specific part is up to the caller. `None` for a unit that is neither a
/// path nor a timer.
pub fn activation_details_new(m: &Manager, trigger_unit: UnitIdx) -> Option<ActivationDetails> {
    let kind = new_kind(m[trigger_unit].unit_type())?;
    Some(ActivationDetails {
        trigger_unit_name: m[trigger_unit].id.clone(),
        kind,
    })
}

pub fn activation_details_serialize(details: Option<&ActivationDetails>, f: &mut String) {
    let Some(details) = details else { return };
    let _ = serialize_item(
        f,
        "activation-details-unit-type",
        details.trigger_unit_type().as_str(),
    );
    if !details.trigger_unit_name.is_empty() {
        let _ = serialize_item(
            f,
            "activation-details-unit-name",
            details.trigger_unit_name.as_str(),
        );
    }
    match &details.kind {
        ActivationDetailsKind::Path {
            trigger_path_filename,
        } => {
            activation_details_path_serialize(trigger_path_filename, f);
        }
        ActivationDetailsKind::Timer { last_trigger } => {
            activation_details_timer_serialize(last_trigger, f)
        }
    }
}

/// The type has to come first.
pub fn activation_details_deserialize(
    key: &str,
    value: &str,
    details: &mut Option<ActivationDetails>,
) -> Result {
    let Some(details) = details else {
        if key != "activation-details-unit-type" {
            return Err(Errno::EINVAL);
        }
        let kind = UnitType::from_string(value)
            .and_then(new_kind)
            .ok_or(Errno::EINVAL)?;
        *details = Some(ActivationDetails {
            trigger_unit_name: String::new(),
            kind,
        });
        return Ok(());
    };
    if key == "activation-details-unit-name" {
        details.trigger_unit_name = value.to_owned();
        return Ok(());
    }
    match &mut details.kind {
        ActivationDetailsKind::Path {
            trigger_path_filename,
        } => activation_details_path_deserialize(key, value, trigger_path_filename),
        ActivationDetailsKind::Timer { last_trigger } => {
            activation_details_timer_deserialize(key, value, last_trigger)
        }
    }
}

/// As `NAME=value`.
pub fn activation_details_append_env(details: &ActivationDetails) -> Vec<String> {
    let mut env = Vec::new();
    if !details.trigger_unit_name.is_empty() {
        env.push(format!("TRIGGER_UNIT={}", details.trigger_unit_name));
    }
    env.extend(match &details.kind {
        ActivationDetailsKind::Path {
            trigger_path_filename,
        } => activation_details_path_append_env(trigger_path_filename),
        ActivationDetailsKind::Timer { last_trigger } => {
            activation_details_timer_append_env(last_trigger)
        }
    });
    env
}

pub fn activation_details_append_pair(details: &ActivationDetails) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if !details.trigger_unit_name.is_empty() {
        pairs.push(("trigger_unit".to_owned(), details.trigger_unit_name.clone()));
    }
    pairs.extend(match &details.kind {
        ActivationDetailsKind::Path {
            trigger_path_filename,
        } => activation_details_path_append_pair(trigger_path_filename),
        ActivationDetailsKind::Timer { last_trigger } => {
            activation_details_timer_append_pair(last_trigger)
        }
    });
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_survive_serialization() {
        for kind in [
            ActivationDetailsKind::Path {
                trigger_path_filename: Some("/run/trigger".to_owned()),
            },
            ActivationDetailsKind::Timer {
                last_trigger: DualTimestamp {
                    realtime: 23,
                    monotonic: 5,
                },
            },
        ] {
            let details = ActivationDetails {
                trigger_unit_name: "a.path".to_owned(),
                kind,
            };
            let mut f = String::new();
            activation_details_serialize(Some(&details), &mut f);

            let mut copy = None;
            for line in f.lines() {
                let (key, value) = line.split_once('=').expect("a line without =");
                activation_details_deserialize(key, value, &mut copy)
                    .expect("what was written cannot be read");
            }
            assert_eq!(copy, Some(details));
        }
    }

    #[test]
    fn the_type_has_to_come_first() {
        let mut details = None;
        assert_eq!(
            activation_details_deserialize("activation-details-unit-name", "a.path", &mut details),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            activation_details_deserialize("activation-details-unit-type", "service", &mut details),
            Err(Errno::EINVAL)
        );
    }
}
