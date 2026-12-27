//! `src/libsystemd/sd-hwdb/test-sd-hwdb.c`

use std::collections::BTreeMap;

use sd_basic::rm_rf::RemoveOnDrop;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;
use crate::hwdb_internal::{write_child_entry, write_node};
use crate::hwdb_util::{hwdb_should_reload, hwdb_update};

const DELL_MODALIAS: &str = "evdev:atkbd:dmi:bvnXXX:bvrYYY:bdZZZ:svnDellXXX:pnYYY:";

/// The database of this system, if it has one that we may read.
fn system_hwdb() -> Option<Hwdb> {
    match Hwdb::new() {
        Err(Errno::ENOENT | Errno::EACCES | Errno::EPERM) => None,
        r => Some(r.unwrap()),
    }
}

#[test]
fn failed_enumerate() {
    let Some(mut hwdb) = system_hwdb() else {
        return;
    };
    hwdb.seek("no-such-modalias-should-exist").unwrap();
    assert_eq!(hwdb.enumerate(), Ok(None));
}

#[test]
fn basic_enumerate() {
    let Some(mut hwdb) = system_hwdb() else {
        return;
    };
    hwdb.seek(DELL_MODALIAS).unwrap();
    let mut n = 0;
    while hwdb.enumerate().unwrap().is_some() {
        n += 1;
    }
    assert_eq!(hwdb.properties(DELL_MODALIAS).len(), n);
}

#[test]
fn sd_hwdb_new_from_path() {
    assert_eq!(Hwdb::new_from_path("").err(), Some(Errno::EINVAL));
    assert_eq!(
        Hwdb::new_from_path("/path/that/should/not/exist").err(),
        Some(Errno::ENOENT)
    );
}

enum Part {
    /// Offset of the prefix, number of children, number of values.
    Node(u64, u8, u64),
    Child(u8, u64),
    /// Key and value.
    Value(u64, u64),
}
use Part::*;

const NOWHERE: u64 = 0xDEAD0000;
/// Where the first part is.
const ROOT: u64 = TRIE_HEADER_SIZE as u64;
const NODE: u64 = TRIE_NODE_SIZE as u64;
const ENTRY: u64 = TRIE_CHILD_ENTRY_SIZE as u64;

fn write_hwdb(name: &str, data: &[u8]) -> (RemoveOnDrop, String) {
    let tmp = mkdtemp_malloc(None).unwrap();
    let path = format!("{tmp}/{name}");
    std::fs::write(&path, data).unwrap();
    (RemoveOnDrop(Some(tmp)), path)
}

fn hwdb_new_from_blob(parts: &[Part], strings: &[u8]) -> Hwdb {
    let mut nodes = Vec::new();
    for part in parts {
        match *part {
            Node(prefix_off, children_count, values_count) => {
                write_node(&mut nodes, prefix_off, children_count, values_count)
            }
            Child(c, off) => write_child_entry(&mut nodes, c, off),
            Value(key_off, value_off) => TrieValueEntry {
                key_off,
                value_off,
                ..Default::default()
            }
            .write(&mut nodes, true),
        }
    }
    let header = TrieHeader {
        tool_version: 262,
        file_size: (TRIE_HEADER_SIZE + nodes.len() + strings.len()) as u64,
        header_size: TRIE_HEADER_SIZE as u64,
        node_size: NODE,
        child_entry_size: ENTRY,
        value_entry_size: TRIE_VALUE_ENTRY_SIZE as u64,
        nodes_root_off: ROOT,
        nodes_len: nodes.len() as u64,
        strings_len: strings.len() as u64,
    };
    let (_tmp, path) = write_hwdb("hwdb.bin", &[&header.to_bytes(), &nodes, strings].concat());
    Hwdb::new_from_path(&path).unwrap()
}

#[test]
fn seek_rejects_invalid_fnmatch_child_node() {
    let mid = ROOT + NODE + ENTRY;
    let wildcard = mid + NODE + ENTRY;
    let strings = wildcard + NODE + ENTRY;
    let mut hwdb = hwdb_new_from_blob(
        &[
            Node(strings, 1, 0),
            Child(b'v', mid),
            Node(strings + 4, 1, 0),
            Child(b'*', wildcard),
            Node(strings + 4, 1, 0),
            Child(b'x', NOWHERE),
        ],
        b"usb:\0",
    );
    assert_eq!(hwdb.seek("usb:vx"), Err(Errno::EBADMSG));
}

#[test]
fn seek_rejects_invalid_fnmatch_prefix() {
    let mid = ROOT + NODE + ENTRY;
    let crash = mid + NODE + ENTRY;
    let strings = crash + NODE;
    let mut hwdb = hwdb_new_from_blob(
        &[
            Node(strings, 1, 0),
            Child(b'v', mid),
            Node(strings + 4, 1, 0),
            Child(b'*', crash),
            Node(NOWHERE, 0, 0),
        ],
        b"usb:\0",
    );
    assert_eq!(hwdb.seek("usb:v*"), Err(Errno::EBADMSG));
}

#[test]
fn seek_rejects_invalid_search_prefix() {
    let mut hwdb = hwdb_new_from_blob(&[Node(NOWHERE, 0, 0)], b"\0");
    assert_eq!(hwdb.seek("usb:v1234"), Err(Errno::EBADMSG));
}

#[test]
fn seek_rejects_truncated_children_array() {
    let mut hwdb = hwdb_new_from_blob(&[Node(0, 1, 0)], b"");
    assert_eq!(hwdb.seek("x"), Err(Errno::EBADMSG));
}

#[test]
fn seek_rejects_invalid_property_key() {
    let strings = ROOT + NODE + ENTRY;
    let mut hwdb = hwdb_new_from_blob(
        &[Node(strings, 0, 1), Value(NOWHERE, strings + 4)],
        b"usb\0value\0",
    );
    assert_eq!(hwdb.seek("usb"), Err(Errno::EBADMSG));
}

/// The only child of the wildcard node is the node itself.
#[test]
fn seek_rejects_cyclic_trie() {
    let mid = ROOT + NODE + ENTRY;
    let wildcard = mid + NODE + ENTRY;
    let strings = wildcard + NODE + ENTRY;
    let mut hwdb = hwdb_new_from_blob(
        &[
            Node(strings, 1, 0),
            Child(b'v', mid),
            Node(strings + 4, 1, 0),
            Child(b'*', wildcard),
            Node(strings + 4, 1, 0),
            Child(b'a', wildcard),
        ],
        b"usb:\0",
    );
    assert_eq!(hwdb.seek("usb:v*"), Err(Errno::EBADMSG));
}

#[test]
fn enumerate_needs_seek() {
    let strings = ROOT + NODE + ENTRY;
    let mut hwdb = hwdb_new_from_blob(
        &[Node(strings, 0, 1), Value(strings + 4, strings + 7)],
        b"usb\0 K\0V\0",
    );
    assert_eq!(hwdb.get("usb", "K"), Ok(&b"V"[..]));
    assert_eq!(hwdb.enumerate(), Err(Errno::EAGAIN));
    assert_eq!(hwdb.get("usb", " K"), Err(Errno::ENOENT));
    hwdb.seek("usb").unwrap();
    assert_eq!(hwdb.enumerate(), Ok(Some((&b"K"[..], &b"V"[..]))));
    assert_eq!(hwdb.enumerate(), Ok(None));
}

#[test]
fn update_and_query() {
    let tmp = mkdtemp_malloc(None).unwrap();
    let _cleanup = RemoveOnDrop(Some(tmp.clone()));
    let write = |dir: &str, name: &str, text: &str| {
        let dir = format!("{tmp}{dir}/hwdb.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(format!("{dir}/{name}"), text).unwrap();
    };
    write(
        "/usr/lib/udev",
        "20-a.hwdb",
        "# comment\nusb:v1234*\nusb:v1235*\n ID_VENDOR=lower\n  ID_MODEL=model # comment\n\nusb:v12[3-4]4p?\n ID_X=x\n",
    );
    write(
        "/etc/udev",
        "30-b.hwdb",
        "usb:v1234p1\n ID_VENDOR=higher\n =empty\n no value\n\nusb:v1234p1\n ID_Y=\n",
    );

    for compat in [false, true] {
        hwdb_update(Some(&tmp), None, true, compat).unwrap();
        let mut hwdb = Hwdb::new_from_path(&format!("{tmp}/etc/udev/hwdb.bin")).unwrap();
        let get = |hwdb: &mut Hwdb, m: &str| {
            hwdb.properties(m)
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            BTreeMap::from_iter(hwdb.properties("usb:v1234p1")),
            BTreeMap::from(
                [
                    ("ID_VENDOR", "higher"),
                    ("ID_MODEL", "model"),
                    ("ID_X", "x"),
                    ("ID_Y", "")
                ]
                .map(|(k, v)| (k.to_string(), v.to_string()))
            )
        );
        assert_eq!(
            get(&mut hwdb, "usb:v1235"),
            ["ID_MODEL=model", "ID_VENDOR=lower"]
        );
        assert_eq!(get(&mut hwdb, "usb:v1236"), [""; 0]);
        assert!(!hwdb_should_reload(None));
    }
}
