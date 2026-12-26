//! `MountOptions` of upstream's dissect-image.c: mount options per partition of an image.

use crate::gpt::PartitionDesignator;
use crate::string_util::string_contains_word;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountOptions {
    /// By [`PartitionDesignator`].
    pub options: [Option<String>; PartitionDesignator::COUNT],
}

impl MountOptions {
    pub fn get(&self, designator: PartitionDesignator) -> Option<&str> {
        self.options[designator as usize].as_deref()
    }

    /// `mount_options_set_and_consume()`
    pub fn set(&mut self, designator: PartitionDesignator, s: Option<String>) {
        self.options[designator as usize] = s;
    }

    /// The partitions that have options, in the order of the designators.
    pub fn iter(&self) -> impl Iterator<Item = (PartitionDesignator, &str)> {
        PartitionDesignator::ALL
            .iter()
            .filter_map(|d| Some((*d, self.get(*d)?)))
    }
}

/// `designator:options` for each partition, all joined by colons; `None` if there are no options.
pub fn mount_options_to_string(mount_options: &MountOptions) -> Option<String> {
    let items: Vec<String> = mount_options
        .iter()
        .filter(|(_, o)| !o.is_empty())
        .map(|(d, o)| format!("{d}:{o}"))
        .collect();
    (!items.is_empty()).then(|| items.join(":"))
}

pub fn mount_options_from_designator(
    options: Option<&MountOptions>,
    d: PartitionDesignator,
) -> Option<&str> {
    options.and_then(|o| o.get(d))
}

pub fn mount_options_relax_extension_release_checks(options: Option<&MountOptions>) -> bool {
    [PartitionDesignator::Root, PartitionDesignator::Usr]
        .iter()
        .any(|d| {
            mount_options_from_designator(options, *d).is_some_and(|o| {
                string_contains_word(o, Some(","), "x-systemd.relax-extension-release-check")
                    .unwrap_or(false)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_print_in_order_of_the_partitions() {
        let mut o = MountOptions::default();
        assert_eq!(mount_options_to_string(&o), None);
        o.set(
            PartitionDesignator::Usr,
            Some("ro,x-systemd.relax-extension-release-check".into()),
        );
        o.set(PartitionDesignator::Home, Some(String::new()));
        assert!(mount_options_relax_extension_release_checks(Some(&o)));
        o.set(PartitionDesignator::Usr, Some("ro".into()));
        o.set(PartitionDesignator::Root, Some("rw,dev".into()));
        assert!(!mount_options_relax_extension_release_checks(Some(&o)));
        assert_eq!(mount_options_to_string(&o).unwrap(), "root:rw,dev:usr:ro");
        assert_eq!(
            mount_options_from_designator(Some(&o), PartitionDesignator::Usr),
            Some("ro")
        );
        assert_eq!(
            mount_options_from_designator(None, PartitionDesignator::Usr),
            None
        );
    }
}
