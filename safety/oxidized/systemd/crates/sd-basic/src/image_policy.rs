//! Which partitions of a disk image may be used, and how they must be protected.
//!
//! The syntax is one that goes into a shell command line, the kernel command line and mount
//! options without quoting: `root=verity+signed:swap=absent:=unused`.

use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::gpt::{
    PartitionDesignator, partition_designator_is_verity, partition_verity_hash_of,
    partition_verity_hash_to_data, partition_verity_sig_to_data,
};
use crate::log::{LOG_ERR, SyntaxLocation};
use crate::string_util::{empty_or_dash, strstrip};
use crate::{Errno, Result};
use std::borrow::Cow;

bitflags::bitflags! {
    /// All that is acceptable for a partition. The first group is about whether and how it may be
    /// used, flags that make no sense for a partition are ignored for it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
    pub struct PartitionPolicyFlags: u32 {
        const VERITY = 1 << 0;
        const SIGNED = 1 << 1;
        const ENCRYPTED = 1 << 2;
        const ENCRYPTEDWITHINTEGRITY = 1 << 3;
        /// Used without any protection.
        const UNPROTECTED = 1 << 4;
        /// Exists, but is not used.
        const UNUSED = 1 << 5;
        const ABSENT = 1 << 6;

        const OPEN = 0x7f;
        const IGNORE = Self::UNUSED.bits() | Self::ABSENT.bits();
        const USE_MASK = Self::OPEN.bits();

        const READ_ONLY_OFF = 1 << 7;
        const READ_ONLY_ON = 1 << 8;
        const READ_ONLY_MASK = Self::READ_ONLY_OFF.bits() | Self::READ_ONLY_ON.bits();
        const GROWFS_OFF = 1 << 9;
        const GROWFS_ON = 1 << 10;
        const GROWFS_MASK = Self::GROWFS_OFF.bits() | Self::GROWFS_ON.bits();
        const PFLAGS_MASK = Self::READ_ONLY_MASK.bits() | Self::GROWFS_MASK.bits();
        const MASK = Self::USE_MASK.bits() | Self::PFLAGS_MASK.bits();

        const BTRFS = 1 << 11;
        const EROFS = 1 << 12;
        const EXT4 = 1 << 13;
        const F2FS = 1 << 14;
        const SQUASHFS = 1 << 15;
        const VFAT = 1 << 16;
        const XFS = 1 << 17;
        const FSTYPE_MASK = 0x7f << 11;
    }
}

use PartitionDesignator as P;
use PartitionPolicyFlags as F;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartitionPolicy {
    pub designator: PartitionDesignator,
    pub flags: PartitionPolicyFlags,
}

/// Equality is `image_policy_equal()`: the same rules, see also [`image_policy_equivalent`].
///
/// Wherever a policy is optional, none means that everything is allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePolicy {
    /// For all partitions that are not listed.
    pub default_flags: PartitionPolicyFlags,
    /// Sorted by designator.
    pub policies: Cow<'static, [PartitionPolicy]>,
}

impl ImagePolicy {
    pub fn new(default_flags: PartitionPolicyFlags, mut policies: Vec<PartitionPolicy>) -> Self {
        policies.sort_by_key(|p| p.designator);
        Self {
            default_flags,
            policies: Cow::Owned(policies),
        }
    }

    fn find(&self, designator: P) -> Option<&PartitionPolicy> {
        self.policies.iter().find(|p| p.designator == designator)
    }
}

const fn policy(default_flags: F, policies: &'static [PartitionPolicy]) -> ImagePolicy {
    ImagePolicy {
        default_flags,
        policies: Cow::Borrowed(policies),
    }
}

const fn rule(designator: P, flags: F) -> PartitionPolicy {
    PartitionPolicy { designator, flags }
}

const PLAIN: F = F::UNPROTECTED.union(F::ABSENT);
const DATA: F = PLAIN.union(F::ENCRYPTED).union(F::ENCRYPTEDWITHINTEGRITY);
const OS: F = DATA.union(F::VERITY).union(F::SIGNED);
const STRICT: F = F::SIGNED.union(F::ABSENT);

pub const IMAGE_POLICY_ALLOW: ImagePolicy = policy(F::OPEN, &[]);
pub const IMAGE_POLICY_DENY: ImagePolicy = policy(F::ABSENT, &[]);
pub const IMAGE_POLICY_IGNORE: ImagePolicy = policy(F::IGNORE, &[]);
/// Only /usr/ and /opt/ are of interest, which cannot be anywhere else.
pub const IMAGE_POLICY_SYSEXT: ImagePolicy =
    policy(F::IGNORE, &[rule(P::Root, OS), rule(P::Usr, OS)]);
pub const IMAGE_POLICY_SYSEXT_STRICT: ImagePolicy =
    policy(F::IGNORE, &[rule(P::Root, STRICT), rule(P::Usr, STRICT)]);
/// Only /etc/ is of interest.
pub const IMAGE_POLICY_CONFEXT: ImagePolicy = policy(F::IGNORE, &[rule(P::Root, OS)]);
pub const IMAGE_POLICY_CONFEXT_STRICT: ImagePolicy = policy(F::IGNORE, &[rule(P::Root, STRICT)]);
/// Everything but swap.
pub const IMAGE_POLICY_CONTAINER: ImagePolicy = policy(
    F::IGNORE,
    &[
        rule(P::Root, OS),
        rule(P::Usr, OS),
        rule(P::Home, DATA),
        rule(P::Srv, DATA),
        rule(P::Esp, PLAIN),
        rule(P::Xbootldr, PLAIN),
        rule(P::Tmp, DATA),
        rule(P::Var, DATA),
    ],
);
pub const IMAGE_POLICY_HOST: ImagePolicy = policy(
    F::IGNORE,
    &[
        rule(P::Root, OS),
        rule(P::Usr, OS),
        rule(P::Home, DATA),
        rule(P::Srv, DATA),
        rule(P::Esp, PLAIN),
        rule(P::Xbootldr, PLAIN),
        rule(P::Swap, DATA),
        rule(P::Tmp, DATA),
        rule(P::Var, DATA),
    ],
);
/// For `RootImage=`: neither boot partitions nor swap.
pub const IMAGE_POLICY_SERVICE: ImagePolicy = policy(
    F::IGNORE,
    &[
        rule(P::Root, OS),
        rule(P::Usr, OS),
        rule(P::Home, DATA),
        rule(P::Srv, DATA),
        rule(P::Tmp, DATA),
        rule(P::Var, DATA),
    ],
);

pub fn image_policy_default(policy: Option<&ImagePolicy>) -> PartitionPolicyFlags {
    policy.map_or(F::OPEN, |p| p.default_flags)
}

/// Where nothing is specified anything goes, so this sets all flags of that group.
pub fn partition_policy_flags_extend(mut flags: PartitionPolicyFlags) -> PartitionPolicyFlags {
    for group in [F::USE_MASK, F::READ_ONLY_MASK, F::GROWFS_MASK] {
        if !flags.intersects(group) {
            flags |= group;
        }
    }
    flags
}

/// The reverse of [`partition_policy_flags_extend`].
pub fn partition_policy_flags_reduce(mut flags: PartitionPolicyFlags) -> PartitionPolicyFlags {
    for group in [F::USE_MASK, F::READ_ONLY_MASK, F::GROWFS_MASK] {
        if flags.contains(group) {
            flags -= group;
        }
    }
    flags
}

/// Fills in what is not specified, and masks what makes no sense for the partition.
fn partition_policy_normalized_flags(designator: P, flags: F) -> F {
    let mut flags = partition_policy_flags_extend(flags);
    if partition_designator_is_verity(designator) {
        // It is the protection, and has none itself.
        flags -= F::VERITY | F::SIGNED | F::ENCRYPTED | F::ENCRYPTEDWITHINTEGRITY;
    }
    if partition_verity_hash_of(designator).is_none() {
        flags -= F::VERITY | F::SIGNED;
    }
    if flags & F::USE_MASK == F::ABSENT {
        flags -= F::PFLAGS_MASK;
    }
    flags
}

/// `None` if the policy has no rule for the partition. For verity partitions the rule is derived
/// from the one for the data.
pub fn image_policy_get(
    policy: Option<&ImagePolicy>,
    designator: P,
) -> Option<PartitionPolicyFlags> {
    let Some(p) = policy else {
        return Some(partition_policy_normalized_flags(designator, F::OPEN));
    };
    if let Some(pp) = p.find(designator) {
        return Some(partition_policy_normalized_flags(designator, pp.flags));
    }
    let (data, needed) = if let Some(data) = partition_verity_hash_to_data(designator) {
        (data, F::SIGNED | F::VERITY)
    } else {
        (partition_verity_sig_to_data(designator)?, F::SIGNED)
    };
    let data_flags = image_policy_get(policy, data)?;
    data_flags.intersects(needed).then(|| {
        let flags = F::UNPROTECTED | data_flags & (F::IGNORE | F::PFLAGS_MASK);
        partition_policy_normalized_flags(designator, flags)
    })
}

/// Like [`image_policy_get`], but falls back to the default.
pub fn image_policy_get_exhaustively(
    policy: Option<&ImagePolicy>,
    designator: P,
) -> PartitionPolicyFlags {
    image_policy_get(policy, designator).unwrap_or_else(|| {
        partition_policy_normalized_flags(designator, image_policy_default(policy))
    })
}

/// In the order in which they are printed.
const FLAG_NAMES: [(F, &str); 18] = [
    (F::VERITY, "verity"),
    (F::SIGNED, "signed"),
    (F::ENCRYPTED, "encrypted"),
    (F::ENCRYPTEDWITHINTEGRITY, "encryptedwithintegrity"),
    (F::UNPROTECTED, "unprotected"),
    (F::UNUSED, "unused"),
    (F::ABSENT, "absent"),
    (F::READ_ONLY_ON, "read-only-on"),
    (F::READ_ONLY_OFF, "read-only-off"),
    (F::GROWFS_OFF, "growfs-off"),
    (F::GROWFS_ON, "growfs-on"),
    (F::BTRFS, "btrfs"),
    (F::EROFS, "erofs"),
    (F::EXT4, "ext4"),
    (F::F2FS, "f2fs"),
    (F::SQUASHFS, "squashfs"),
    (F::VFAT, "vfat"),
    (F::XFS, "xfs"),
];

/// Unknown flags are `EBADRQC`, unless `graceful`.
pub fn partition_policy_flags_from_string(s: &str, graceful: bool) -> Result<PartitionPolicyFlags> {
    let mut flags = F::empty();
    if empty_or_dash(s) {
        return Ok(flags);
    }
    let mut p = Some(s);
    while let Some(f) =
        extract_first_word(&mut p, Some("+"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        flags |= match strstrip(&f) {
            "open" => F::OPEN,
            "ignore" => F::IGNORE,
            name => match FLAG_NAMES.iter().find(|n| n.1 == name) {
                Some(n) => n.0,
                None if graceful => {
                    log_debug!("Unknown partition policy flag, ignoring: {name}");
                    continue;
                }
                None => return Err(Errno::EBADRQC),
            },
        };
    }
    Ok(flags)
}

/// With `simplify` the result is shorter, but amounts to the same.
pub fn partition_policy_flags_to_string(flags: PartitionPolicyFlags, simplify: bool) -> String {
    let mut l = Vec::new();
    let mut skip = F::empty();
    if simplify {
        match flags & F::USE_MASK {
            F::OPEN => l.push("open"),
            F::IGNORE => l.push("ignore"),
            _ => {}
        }
        if !l.is_empty() {
            skip |= F::USE_MASK;
        }
        for group in [F::READ_ONLY_MASK, F::GROWFS_MASK] {
            if flags.contains(group) {
                skip |= group;
            }
        }
    }
    l.extend(
        FLAG_NAMES
            .iter()
            .filter(|n| (flags - skip).contains(n.0))
            .map(|n| n.1),
    );
    if l.is_empty() {
        "-".into()
    } else {
        l.join("+")
    }
}

/// The file system type if the policy permits exactly one, and whether the partition has to be
/// encrypted.
pub fn partition_policy_determine_fstype(
    policy: Option<&ImagePolicy>,
    designator: P,
) -> Option<(&'static str, bool)> {
    let flags = image_policy_get_exhaustively(policy, designator);
    let mut names = FLAG_NAMES
        .iter()
        .filter(|n| (flags & F::FSTYPE_MASK).contains(n.0));
    let (Some(name), None) = (names.next(), names.next()) else {
        return None;
    };
    let encrypted = flags.intersects(F::ENCRYPTED | F::ENCRYPTEDWITHINTEGRITY)
        && !flags.intersects(F::VERITY | F::SIGNED | F::UNPROTECTED);
    Some((name.1, encrypted))
}

/// `ENOTUNIQ` for more than one rule for a partition, `EBADSLT` for unknown partitions, and
/// `EBADRQC` for unknown flags; the latter two only if not `graceful`.
pub fn image_policy_from_string(s: &str, graceful: bool) -> Result<ImagePolicy> {
    match s {
        "" | "-" => return Ok(IMAGE_POLICY_IGNORE),
        "*" => return Ok(IMAGE_POLICY_ALLOW),
        "~" => return Ok(IMAGE_POLICY_DENY),
        _ => {}
    }
    let mut default_flags = None;
    let mut policies: Vec<PartitionPolicy> = Vec::new();
    let mut q = Some(s);
    while let Some(e) =
        extract_first_word(&mut q, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        let mut f = Some(e.as_str());
        let Some(d) =
            extract_first_word(&mut f, Some("="), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        else {
            log_debug!("Expected designator name followed by '='; got instead: {e}");
            return Err(Errno::EINVAL);
        };
        let Some(f) = f else {
            log_debug!("Missing '=' in policy expression: {e}");
            return Err(Errno::EINVAL);
        };
        let ds = strstrip(&d);
        let designator = if ds.is_empty() {
            if default_flags.is_some() {
                log_debug!("Default partition policy flags specified more than once.");
                return Err(Errno::ENOTUNIQ);
            }
            None
        } else {
            let Some(designator) = P::from_string(ds) else {
                if !graceful {
                    log_debug!("Unknown partition designator: {ds}");
                    return Err(Errno::EBADSLT);
                }
                log_debug!("Unknown partition designator, ignoring: {ds}");
                continue;
            };
            if policies.iter().any(|p| p.designator == designator) {
                log_debug!("Partition designator specified more than once: {ds}");
                return Err(Errno::ENOTUNIQ);
            }
            Some(designator)
        };
        let fs = strstrip(f);
        let flags = partition_policy_flags_from_string(fs, graceful).inspect_err(|e| match e {
            Errno::EBADRQC => {
                log_debug_errno_field!(e, "Unknown partition policy flag: {fs}");
            }
            e => {
                log_debug_errno!(e, "Failed to parse partition policy flags '{fs}'");
            }
        })?;
        match designator {
            Some(designator) => policies.push(PartitionPolicy { designator, flags }),
            None => default_flags = Some(flags),
        }
    }
    Ok(ImagePolicy::new(
        default_flags.unwrap_or(F::IGNORE),
        policies,
    ))
}

fn extended_equal(a: F, b: F) -> bool {
    partition_policy_flags_extend(a) == partition_policy_flags_extend(b)
}

/// Whether both have the same outcome for all partitions, even if the rules differ.
pub fn image_policy_equivalent(a: Option<&ImagePolicy>, b: Option<&ImagePolicy>) -> bool {
    extended_equal(image_policy_default(a), image_policy_default(b))
        && P::ALL
            .iter()
            .all(|d| image_policy_get_exhaustively(a, *d) == image_policy_get_exhaustively(b, *d))
}

fn image_policy_flags_all_match(policy: Option<&ImagePolicy>, expected: F) -> bool {
    extended_equal(image_policy_default(policy), expected)
        && P::ALL.iter().all(|d| {
            image_policy_get_exhaustively(policy, *d)
                == partition_policy_normalized_flags(*d, expected)
        })
}

pub fn image_policy_equiv_ignore(policy: Option<&ImagePolicy>) -> bool {
    image_policy_flags_all_match(policy, F::IGNORE)
}

pub fn image_policy_equiv_allow(policy: Option<&ImagePolicy>) -> bool {
    image_policy_flags_all_match(policy, F::OPEN)
}

pub fn image_policy_equiv_deny(policy: Option<&ImagePolicy>) -> bool {
    image_policy_flags_all_match(policy, F::ABSENT)
}

/// With `simplify` the result is shorter, but amounts to the same.
pub fn image_policy_to_string(policy: Option<&ImagePolicy>, simplify: bool) -> String {
    if simplify {
        if image_policy_equiv_allow(policy) {
            return "*".into();
        }
        if image_policy_equiv_ignore(policy) {
            return "-".into();
        }
        if image_policy_equiv_deny(policy) {
            return "~".into();
        }
    }
    let default = image_policy_default(policy);
    let mut items: Vec<String> = policy
        .iter()
        .flat_map(|p| p.policies.iter())
        .filter(|p| {
            !simplify || partition_policy_normalized_flags(p.designator, default) != p.flags
        })
        .map(|p| {
            format!(
                "{}={}",
                p.designator,
                partition_policy_flags_to_string(p.flags, simplify)
            )
        })
        .collect();
    if !simplify || !extended_equal(default, F::IGNORE) {
        items.push(format!(
            "={}",
            partition_policy_flags_to_string(default, simplify)
        ));
    }
    if items.is_empty() {
        "-".into()
    } else {
        items.join(":")
    }
}

fn policy_intersect_or_union(
    a: Option<&ImagePolicy>,
    b: Option<&ImagePolicy>,
    op: fn(F, F) -> F,
) -> Result<ImagePolicy> {
    let has_unspecified = |flags: F| {
        [F::USE_MASK, F::READ_ONLY_MASK, F::GROWFS_MASK]
            .iter()
            .any(|group| !flags.intersects(*group))
    };

    let extended = |p| partition_policy_flags_extend(image_policy_default(p));
    let default_flags = op(extended(a), extended(b));
    if has_unspecified(default_flags) {
        return Err(Errno::ENAVAIL);
    }
    let default_flags = partition_policy_flags_reduce(default_flags);

    let mut policies = Vec::new();
    for designator in P::ALL.iter().copied() {
        if ![a, b]
            .iter()
            .flatten()
            .any(|p| p.find(designator).is_some())
        {
            continue;
        }
        let z = op(
            image_policy_get_exhaustively(a, designator),
            image_policy_get_exhaustively(b, designator),
        );
        // A partition that has to be absent lacks the other flags on purpose.
        if z != F::ABSENT && has_unspecified(z) {
            return Err(Errno::ENAVAIL);
        }
        if partition_policy_normalized_flags(designator, default_flags) != z {
            policies.push(PartitionPolicy {
                designator,
                flags: partition_policy_flags_reduce(z),
            });
        }
    }
    Ok(ImagePolicy::new(default_flags, policies))
}

/// What both permit. `ENAVAIL` if nothing is left for some partition, not even its absence.
pub fn image_policy_intersect(
    a: Option<&ImagePolicy>,
    b: Option<&ImagePolicy>,
) -> Result<ImagePolicy> {
    policy_intersect_or_union(a, b, |a, b| a & b)
}

/// What either permits.
pub fn image_policy_union(a: Option<&ImagePolicy>, b: Option<&ImagePolicy>) -> Result<ImagePolicy> {
    policy_intersect_or_union(a, b, |a, b| a | b)
}

/// Replaces the rules for the listed partitions by "ignore", for when they are not of interest.
pub fn image_policy_ignore_designators(
    p: &ImagePolicy,
    table: &[PartitionDesignator],
) -> ImagePolicy {
    let ignored = P::ALL
        .iter()
        .filter(|d| table.contains(d))
        .map(|d| rule(*d, F::IGNORE));
    let kept = p
        .policies
        .iter()
        .filter(|r| !table.contains(&r.designator))
        .copied();
    ImagePolicy::new(p.default_flags, ignored.chain(kept).collect())
}

/// An empty value resets the policy.
pub fn config_parse_image_policy(
    at: SyntaxLocation<'_>,
    rvalue: &str,
    p: &mut Option<ImagePolicy>,
) -> Result {
    if rvalue.is_empty() {
        *p = None;
        return Ok(());
    }
    let what = match image_policy_from_string(rvalue, true) {
        Ok(np) => {
            *p = Some(np);
            return Ok(());
        }
        Err(e) => (e, parse_error(e)),
    };
    Err(crate::conf_log_errno_field!(
        at,
        LOG_ERR,
        what.0,
        "{}, refusing: {rvalue}",
        what.1
    ))
}

fn parse_error(e: Errno) -> &'static str {
    match e {
        Errno::ENOTUNIQ => "Duplicate rule in image policy",
        Errno::EBADSLT => "Unknown partition type in image policy",
        Errno::EBADRQC => "Unknown partition policy flag in image policy",
        _ => "Failed to parse image policy",
    }
}

/// For the command line: complains.
pub fn parse_image_policy_argument(s: &str) -> Result<ImagePolicy> {
    image_policy_from_string(s, false)
        .map_err(|e| crate::log_error_errno_field!(e, "{}: {s}", parse_error(e)))
}

#[cfg(test)]
#[path = "tests/image_policy.rs"]
mod tests;
