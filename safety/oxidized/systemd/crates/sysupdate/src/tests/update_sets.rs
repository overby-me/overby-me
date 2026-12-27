use super::*;
use crate::sysupdate_instance::InstanceMetadata;
use crate::sysupdate_partition::PartitionInfo;
use crate::sysupdate_resource::ResourceSide;

/// Versions with `?` at the end are pending, those with `!` partial.
fn instances(rr: &mut Resource, versions: &[&str]) {
    rr.instances = versions
        .iter()
        .map(|v| {
            let version = v.trim_end_matches(['?', '!']);
            Rc::new(Instance {
                resource_type: rr.resource_type,
                side: rr.side,
                metadata: InstanceMetadata {
                    version: Some(version.to_string()),
                    ..InstanceMetadata::default()
                },
                path: format!("/{version}"),
                partition_info: PartitionInfo::default(),
                is_partial: v.ends_with('!'),
                is_pending: v.ends_with('?'),
            })
        })
        .collect();
}

/// For each transfer what is installed, and what is available.
fn context(transfers: &[(&[&str], &[&str])]) -> Context {
    let mut c = Context {
        offline: false,
        ..Context::default()
    };
    for (installed, available) in transfers {
        let mut t = Transfer::new();
        instances(&mut t.target, installed);
        instances(&mut t.source, available);
        c.transfers.push(t);
    }
    c
}

fn result(c: &mut Context) -> (Vec<(&str, F)>, Option<&str>, Option<&str>) {
    context_discover_update_sets(c).unwrap();
    let version = |n: Option<usize>| n.map(|n| c.update_sets[n].version.as_str());
    (
        c.update_sets
            .iter()
            .map(|u| (u.version.as_str(), u.flags))
            .collect(),
        version(c.newest_installed),
        version(c.candidate),
    )
}

#[test]
fn a_newer_version_is_the_candidate() {
    let mut c = context(&[(&["2", "1"], &["3", "2"]), (&["2", "1"], &["3", "2"])]);
    assert_eq!(
        result(&mut c),
        (
            vec![
                ("3", F::AVAILABLE | F::NEWEST),
                ("2", F::AVAILABLE | F::INSTALLED | F::NEWEST),
                ("1", F::INSTALLED),
            ],
            Some("2"),
            Some("3")
        )
    );
}

#[test]
fn incomplete_updates_are_not_offered() {
    let mut c = context(&[(&["1"], &["3", "2"]), (&["1"], &["2"])]);
    let (sets, _, candidate) = result(&mut c);
    assert_eq!(sets[0], ("2", F::AVAILABLE | F::NEWEST));
    assert_eq!(candidate, Some("2"));
}

#[test]
fn an_incomplete_installation_is_repaired() {
    let mut c = context(&[(&["2", "1"], &["2"]), (&["1"], &["2"])]);
    let (sets, newest, candidate) = result(&mut c);
    assert_eq!(
        sets[0],
        ("2", F::AVAILABLE | F::INSTALLED | F::NEWEST | F::INCOMPLETE)
    );
    assert_eq!((newest, candidate), (Some("2"), Some("2")));
    let sides: Vec<_> = c.update_sets[0]
        .instances
        .iter()
        .map(|i| i.as_ref().unwrap().side)
        .collect();
    assert_eq!(sides, [ResourceSide::Target, ResourceSide::Source]);
}

#[test]
fn unfinished_versions_are_continued() {
    let mut c = context(&[(&["2?", "1"], &["2", "1"]), (&["2!", "1"], &["2", "1"])]);
    let (sets, newest, candidate) = result(&mut c);
    assert_eq!(
        sets[0],
        (
            "2",
            F::AVAILABLE | F::INSTALLED | F::NEWEST | F::PENDING | F::PARTIAL
        )
    );
    assert_eq!((newest, candidate), (Some("2"), Some("2")));
}

#[test]
fn obsolete_and_protected_versions() {
    let mut c = context(&[(&["1"], &["3", "2"])]);
    c.transfers[0].min_version = Some("4".to_string());
    c.transfers[0].protected_versions = vec!["1".to_string()];
    assert_eq!(
        result(&mut c),
        (
            vec![
                ("3", F::AVAILABLE | F::NEWEST | F::OBSOLETE),
                ("2", F::AVAILABLE | F::OBSOLETE),
                ("1", F::INSTALLED | F::NEWEST | F::OBSOLETE | F::PROTECTED),
            ],
            Some("1"),
            None
        )
    );
}
