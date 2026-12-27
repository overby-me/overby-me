//! Messages as JSON (bus-dump-json.c).

use crate::bus_dump::DumpFlags;
use crate::bus_message::{Basic, Message};
use crate::bus_type::*;
use sd_basic::errno::errno_of;
use sd_basic::hexdecoct::base64mem;
use sd_basic::time::now;
use sd_basic::{Errno, Result, log_debug};
use serde_json::{Map, Value, json};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};

fn build(pairs: Vec<(&str, Value)>) -> Value {
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect::<Map<_, _>>()
        .into()
}

/// `json_variant_new_fd_info()`
fn fd_info(fd: BorrowedFd<'_>) -> Result<Value> {
    let link = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let path = std::fs::read_link(&link).map_err(|e| errno_of(&e))?;
    let f = std::fs::File::from(fd.try_clone_to_owned().map_err(|e| errno_of(&e))?);
    let st = f.metadata().map_err(|e| errno_of(&e))?;

    let devnum = |d: u64| match d {
        0 => Value::Null,
        d => json!({"major": libc::major(d), "minor": libc::minor(d)}),
    };
    let t = st.file_type();
    let type_ = if t.is_file() {
        "reg"
    } else if t.is_dir() {
        "dir"
    } else if t.is_symlink() {
        "lnk"
    } else if t.is_char_device() {
        "chr"
    } else if t.is_block_device() {
        "blk"
    } else if t.is_fifo() {
        "fifo"
    } else if t.is_socket() {
        "sock"
    } else {
        ""
    };

    let mut stat = vec![("dev", devnum(st.dev())), ("inode", st.ino().into())];
    // Anonymous inodes have no type.
    if !type_.is_empty() {
        stat.push(("type", type_.into()));
    }
    stat.extend([
        ("mode", format!("{:04o}", st.mode() & !libc::S_IFMT).into()),
        ("linkCount", st.nlink().into()),
        ("uid", st.uid().into()),
        ("gid", st.gid().into()),
    ]);
    if t.is_char_device() || t.is_block_device() {
        stat.push(("rdev", devnum(st.rdev())));
    }
    stat.extend([
        ("size", st.size().into()),
        ("blockSize", st.blksize().into()),
        ("blocks", st.blocks().into()),
    ]);

    let mut pairs = vec![
        ("fd", fd.as_raw_fd().into()),
        ("path", path.to_string_lossy().into_owned().into()),
        ("stat", build(stat)),
    ];
    let handle = name_to_handle(fd)?;
    match handle {
        Some((mount_id, type_, handle)) => pairs.extend([
            ("mountId", mount_id.into()),
            (
                "fileHandle",
                json!({ "type": type_, "handle": base64mem(handle) }),
            ),
        ]),
        None => pairs.push(("fileHandle", Value::Null)),
    }
    Ok(build(pairs))
}

/// Mount ID, type and handle. `None` where the file system has no handles.
fn name_to_handle(fd: BorrowedFd<'_>) -> Result<Option<(i32, i32, Vec<u8>)>> {
    const MAX_HANDLE_SZ: usize = 128;
    const AT_HANDLE_FID: i32 = 0x200;

    #[repr(C)]
    struct FileHandle {
        bytes: u32,
        type_: i32,
        data: [u8; MAX_HANDLE_SZ],
    }
    let mut mount_id = -1;
    let mut last = Errno::EOPNOTSUPP;
    for flags in [AT_HANDLE_FID | libc::AT_EMPTY_PATH, libc::AT_EMPTY_PATH] {
        let mut h = FileHandle {
            bytes: MAX_HANDLE_SZ as u32,
            type_: 0,
            data: [0; MAX_HANDLE_SZ],
        };
        // SAFETY: the structure has the layout of file_handle and room for the largest handle.
        let r = unsafe {
            libc::syscall(
                libc::SYS_name_to_handle_at,
                fd.as_raw_fd(),
                c"".as_ptr(),
                &raw mut h,
                &raw mut mount_id,
                flags,
            )
        };
        if r >= 0 {
            return Ok(Some((
                mount_id,
                h.type_,
                h.data[..h.bytes as usize].to_vec(),
            )));
        }
        last = Errno::last();
        // Before 6.5 the kernel does not know the flag.
        if last != Errno::EINVAL {
            break;
        }
    }
    match last {
        Errno::EOPNOTSUPP
        | Errno::ENOSYS
        | Errno::EACCES
        | Errno::EPERM
        | Errno::EOVERFLOW
        | Errno::EINVAL => Ok(None),
        e => Err(e),
    }
}

fn json_transform_array_or_struct(m: &Message) -> Result<Value> {
    let mut array = Vec::new();
    while !m.at_end(false)? {
        array.push(json_transform_one(m)?);
    }
    Ok(array.into())
}

fn json_transform_variant(m: &Message, contents: &str) -> Result<Value> {
    let value = json_transform_one(m)?;
    Ok(build(vec![("type", contents.into()), ("data", value)]))
}

fn json_transform_dict_array(m: &Message) -> Result<Value> {
    let mut object = Map::new();
    while !m.at_end(false)? {
        m.enter_container(SD_BUS_TYPE_DICT_ENTRY, None)?;
        // Keys can be of any basic type, but JSON only has strings.
        let key = match json_transform_one(m)? {
            Value::String(s) => s,
            v @ (Value::Bool(_) | Value::Number(_)) => match v.as_f64().filter(|_| v.is_f64()) {
                Some(d) => format!("{d:e}"),
                None => v.to_string(),
            },
            _ => return Err(Errno::EINVAL),
        };
        object.insert(key, json_transform_one(m)?);
        m.exit_container()?;
    }
    Ok(object.into())
}

fn json_transform_one(m: &Message) -> Result<Value> {
    let Some((type_, contents)) = m.peek_type()? else {
        log_debug!("sd-bus: an invalid message, there is no more data.");
        return Err(Errno::EINVAL);
    };

    if let Some(contents) = contents {
        m.enter_container(type_, Some(&contents))?;
        let v = if type_ == SD_BUS_TYPE_VARIANT {
            json_transform_variant(m, &contents)?
        } else if type_ == SD_BUS_TYPE_ARRAY && contents.starts_with('{') {
            json_transform_dict_array(m)?
        } else {
            json_transform_array_or_struct(m)?
        };
        m.exit_container()?;
        return Ok(v);
    }

    Ok(match m.read_basic(type_)?.ok_or(Errno::ENXIO)? {
        Basic::Byte(x) => x.into(),
        Basic::Boolean(x) => x.into(),
        Basic::Int16(x) => x.into(),
        Basic::Uint16(x) => x.into(),
        Basic::Int32(x) => x.into(),
        Basic::Uint32(x) => x.into(),
        Basic::Int64(x) => x.into(),
        Basic::Uint64(x) => x.into(),
        // Null if JSON cannot express it.
        // Adding zero makes the negative one positive, sd-json has only that.
        Basic::Double(x) => (x + 0.0).into(),
        Basic::String(s) | Basic::ObjectPath(s) | Basic::Signature(s) => s.into(),
        Basic::UnixFd(fd) => fd_info(fd)?,
    })
}

impl Message {
    /// `sd_bus_message_dump_json()`
    pub fn dump_json(&self, flags: DumpFlags) -> Result<Value> {
        let complete = !flags.contains(DumpFlags::SUBTREE_ONLY);
        self.rewind(complete)?;

        let type_ = self.signature(complete);
        let v = if complete {
            let data = json_transform_array_or_struct(self)?;
            build(vec![("type", type_.into()), ("data", data)])
        } else {
            json_transform_variant(self, &type_)?
        };
        if !flags.contains(DumpFlags::WITH_HEADER) {
            return Ok(v);
        }

        let ts = self
            .realtime_usec()
            .unwrap_or_else(|| now(libc::CLOCK_REALTIME));
        let number = |x: u64| Some(x).filter(|x| *x != 0).map(Value::from);
        let string = |s: Option<&str>| s.map(Value::from);
        let pairs = [
            (
                "type",
                Some(self.type_().as_str().map_or(Value::Null, Into::into)),
            ),
            ("endian", Some((self.endian() as char).to_string().into())),
            ("flags", Some(self.flags().into())),
            ("version", Some(self.version().into())),
            ("cookie", Some(self.cookie().into())),
            ("reply_cookie", number(self.reply_cookie())),
            ("timestamp-realtime", Some(ts.into())),
            ("sender", string(self.sender())),
            ("destination", string(self.destination())),
            ("path", string(self.path())),
            ("interface", string(self.interface())),
            ("member", string(self.member())),
            ("monotonic", self.monotonic_usec().map(Value::from)),
            ("realtime", self.realtime_usec().map(Value::from)),
            ("seqnum", self.seqnum().map(Value::from)),
            ("error_name", string(self.error().map(|e| e.name.as_str()))),
            ("payload", Some(v)),
        ];
        Ok(build(
            pairs
                .into_iter()
                .filter_map(|(k, v)| Some((k, v?)))
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message() {
        let blob = include_bytes!("../testdata/marshal.bin").to_vec();
        let m = Message::from_buffer(blob, vec![], false, None).unwrap();
        let v = m.dump_json(DumpFlags::empty()).unwrap();
        assert_eq!(
            v,
            json!({
                "type": "ssasgsassa{yv}y(ty)y(yt)yba(ss)assaiaua(stdo)",
                "data": [
                    "a string", "", ["string #1", "string #2"], "sba(tt)ss",
                    "foobar", ["foo", "bar", "waldo", "piep", "pap"], "after",
                    {"3": {"type": "s", "data": "foo"}, "5": {"type": "s", "data": "waldo"}},
                    8, [777, 7], 9, [77, 7777], 10,
                    true, [["aaa", "1"], ["bbb", "2"], ["ccc", "3"]],
                    ["foobar", "waldo"], "hallo", [-1, -2, 0, 1, 2], [],
                    [["foo", 815, 47.0, "/"]],
                ],
            })
        );

        let h = m.dump_json(DumpFlags::WITH_HEADER).unwrap();
        assert_eq!(h["payload"], v);
        assert_eq!(h["cookie"], 4711);
        assert_eq!(h["type"], "method_call");
        assert_eq!(h.get("sender"), None);
    }

    #[test]
    fn descriptors() {
        let null = std::fs::File::open("/dev/null").unwrap();
        let mut m = Message::new_method_call(None, "/", None, "Foo").unwrap();
        m.append(&std::os::fd::AsFd::as_fd(&null)).unwrap();
        m.seal(1, 0).unwrap();
        let v = m.dump_json(DumpFlags::empty()).unwrap();
        assert_eq!(v["data"][0]["path"], "/dev/null");
        assert_eq!(v["data"][0]["stat"]["type"], "chr");
        assert_eq!(
            v["data"][0]["stat"]["rdev"],
            json!({"major": 1, "minor": 3})
        );
    }
}
