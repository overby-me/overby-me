//! The transport over a stream socket (bus-socket.c): connecting, authentication and framing.

use crate::bus_message::{HEADER_SIZE, Message};
use crate::bus_protocol::*;
use crate::sd_bus::{BusAuth, BusState, Inner, PeerCreds};
use crate::sys::{self, SockAddr};
use nix::unistd::{Gid, Uid, getgid, getpid, getuid, setgroups, setresgid, setresuid};
use sd_basic::errno::errno_is_transient;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::fd_util::fd_nonblock;
use sd_basic::hexdecoct::unhexmem;
use sd_basic::id128::Id128;
use sd_basic::inotify_util::inotify_add_watch;
use sd_basic::time::{USEC_PER_SEC, Usec, now, usec_add};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::rc::Rc;

const SNDBUF_SIZE: libc::c_int = 8 * 1024 * 1024;

/// Generous, as at boot the entropy may be missing that the peer needs.
const BUS_AUTH_TIMEOUT: Usec = 90 * USEC_PER_SEC;

/// The initial response is a static string, "anonymous" in hexadecimal digits.
const SASL_AUTH_ANONYMOUS: &str = "\0AUTH ANONYMOUS 616e6f6e796d6f7573\r\n";
const SASL_AUTH_EXTERNAL: &str = "\0AUTH EXTERNAL\r\nDATA\r\n";

fn raw(fd: &Option<Rc<OwnedFd>>) -> Result<RawFd> {
    fd.as_ref().map(|f| f.as_raw_fd()).ok_or(Errno::ENOTCONN)
}

fn find_crlf(b: &[u8]) -> Option<usize> {
    b.windows(2).position(|w| w == b"\r\n")
}

/// The rest of a line that starts with these words.
fn line_begins<'a>(line: &'a [u8], word: &str) -> Option<&'a [u8]> {
    line.strip_prefix(word.as_bytes())
        .filter(|r| r.is_empty() || r[0] == b' ')
}

/// Decodes the hexadecimal argument after a space.
fn unhex_token(p: &[u8]) -> Option<String> {
    let p = p.strip_prefix(b" ")?;
    if !p.len().is_multiple_of(2) {
        return None;
    }
    String::from_utf8(unhexmem(p).ok()?)
        .ok()
        .filter(|s| utf8_is_valid(s))
}

impl Inner {
    fn auth_verify_client(&mut self) -> Result<bool> {
        // We expect up to three lines: DATA, OK <server-id>, AGREE_UNIX_FD. With ANONYMOUS we sent
        // an initial response, hence are not asked for data. The last one only comes if we asked for
        // file descriptors.
        let expected = if self.anonymous_auth { 1 } else { 2 } + usize::from(self.accept_fd);
        let mut lines = Vec::new();
        let mut end = 0;
        while lines.len() < expected {
            let Some(l) = find_crlf(&self.rbuffer[end..]) else {
                return Ok(false);
            };
            lines.push(&self.rbuffer[end..end + l]);
            end += l + 2;
        }

        let mut lines = lines.into_iter();
        let mut next = || lines.next().ok_or(Errno::EPERM);

        if !self.anonymous_auth {
            // Old versions of sd-bus reply with OK to an AUTH without a response.
            let l = next()?;
            if !(l == b"DATA" || (l.len() == 3 + 32 && l.starts_with(b"OK "))) {
                return Err(Errno::EPERM);
            }
        }

        let l = next()?;
        let id = l
            .strip_prefix(b"OK ")
            .filter(|id| id.len() == 32)
            .ok_or(Errno::EPERM)?;
        let Ok(id) = std::str::from_utf8(id) else {
            return Err(Errno::EINVAL);
        };
        let peer = id.parse::<Id128>()?;
        if self.server_id != Id128::NULL && self.server_id != peer {
            return Err(Errno::EPERM);
        }
        if self.accept_fd {
            self.can_fds = next()?.starts_with(b"AGREE_UNIX_FD");
        }

        self.server_id = peer;
        self.auth = Some(if self.anonymous_auth {
            BusAuth::Anonymous
        } else {
            BusAuth::External
        });
        self.rbuffer.drain(..end);
        self.start_running()?;
        Ok(true)
    }

    fn verify_anonymous_token(&self, p: &[u8]) -> bool {
        self.anonymous_auth && (p.is_empty() || unhex_token(p).is_some())
    }

    /// This is no real authentication. Whoever wants that has to look at the credentials of the peer
    /// before creating the connection.
    fn verify_external_token(&self, p: &[u8]) -> bool {
        let ucred = self.peer.as_ref().and_then(|p| p.ucred);
        if !self.anonymous_auth && ucred.is_none() {
            return false;
        }
        if p.is_empty() {
            return true;
        }
        let uid = unhex_token(p).and_then(|t| t.parse::<libc::uid_t>().ok());
        uid.is_some() && (self.anonymous_auth || uid == ucred.map(|u| u.uid))
    }

    fn auth_verify_server(&mut self) -> Result<bool> {
        match self.rbuffer.first() {
            None => return Ok(false),
            Some(0) => (),
            Some(_) => return Err(Errno::EIO),
        }
        self.auth_rbegin = self.auth_rbegin.max(1);

        let mut processed = false;
        loop {
            let rest = self.rbuffer.get(self.auth_rbegin..).unwrap_or_default();
            let Some(l) = find_crlf(rest) else {
                return Ok(processed);
            };
            let line = rest[..l].to_vec();
            let end = self.auth_rbegin + l + 2;

            if line == b"BEGIN" && self.auth.is_some() {
                // The connection cannot be used before the other end got all replies.
                if !self.auth_buffer.is_empty() {
                    return Ok(true);
                }
                self.rbuffer.drain(..end);
                self.start_running()?;
                return Ok(true);
            }

            let reply = self.auth_reply(&line);
            self.auth_buffer.extend_from_slice(reply.as_bytes());
            self.auth_rbegin = end;
            processed = true;
        }
    }

    fn auth_reply(&mut self, line: &[u8]) -> String {
        let ok = |b: &Self| format!("OK {}\r\n", b.server_id);

        if let Some(token) = line_begins(line, "AUTH ANONYMOUS") {
            if !self.verify_anonymous_token(token) {
                return "REJECTED\r\n".into();
            }
            self.auth = Some(BusAuth::Anonymous);
            if token.is_empty() {
                return "DATA\r\n".into();
            }
            return ok(self);
        }

        if let Some(token) = line_begins(line, "AUTH EXTERNAL") {
            if !self.verify_external_token(token) {
                return "REJECTED\r\n".into();
            }
            self.auth = Some(BusAuth::External);
            if token.is_empty() {
                return "DATA\r\n".into();
            }
            return ok(self);
        }

        if line_begins(line, "AUTH").is_some() {
            return "REJECTED EXTERNAL ANONYMOUS\r\n".into();
        }

        if line == b"CANCEL" || line_begins(line, "ERROR").is_some() {
            self.auth = None;
            return "REJECTED\r\n".into();
        }

        if let Some(token) = line_begins(line, "DATA") {
            let valid = match self.auth {
                None => return "ERROR\r\n".into(),
                Some(BusAuth::Anonymous) => self.verify_anonymous_token(token),
                Some(BusAuth::External) => self.verify_external_token(token),
            };
            if !valid {
                self.auth = None;
                return "REJECTED\r\n".into();
            }
            return ok(self);
        }

        if line == b"NEGOTIATE_UNIX_FD" && self.auth.is_some() && self.accept_fd {
            self.can_fds = true;
            return "AGREE_UNIX_FD\r\n".into();
        }

        "ERROR\r\n".into()
    }

    fn auth_verify(&mut self) -> Result<bool> {
        if self.is_server {
            self.auth_verify_server()
        } else {
            self.auth_verify_client()
        }
    }

    fn write_auth(&mut self) -> Result<bool> {
        if self.auth_buffer.is_empty() {
            return Ok(false);
        }

        // SO_PEERCRED needs a process with these credentials, but in SCM_CREDENTIALS they can just be
        // claimed.
        let ucred =
            (self.connect_as_uid.is_some() || self.connect_as_gid.is_some()).then(|| libc::ucred {
                pid: getpid().as_raw(),
                uid: self.connect_as_uid.unwrap_or_else(|| getuid().as_raw()),
                gid: self.connect_as_gid.unwrap_or_else(|| getgid().as_raw()),
            });

        let fd = raw(&self.output_fd)?;
        let mut r = if self.prefer_writev {
            Err(Errno::ENOTSOCK)
        } else {
            sys::sendmsg(fd, &[&self.auth_buffer], &[], ucred)
        };
        if r == Err(Errno::ENOTSOCK) {
            self.prefer_writev = true;
            r = sys::writev(fd, &[&self.auth_buffer]);
        }
        match r {
            Ok(k) => self.auth_buffer.drain(..k),
            Err(e) if errno_is_transient(e) => return Ok(false),
            Err(e) => return Err(e),
        };

        // A server only looks at BEGIN once everything is written, hence look again now.
        self.auth_verify()
    }

    /// Accepts the descriptors that came along with some data.
    fn process_cmsg(&mut self, r: sys::Received, allow_fds: bool) -> Result {
        if !allow_fds {
            // Nothing asked for any. Somebody plays games.
            return if r.fds.is_empty() {
                Ok(())
            } else {
                Err(Errno::EIO)
            };
        }

        // When the kernel drops some of the descriptors there is no way to know how many, so later ones
        // would end up with a wrong index. Better have none of them.
        if !self.got_ctrunc {
            self.fds
                .extend(r.fds.into_iter().map(sys::fd_move_above_stdio));
        }
        if r.flags & libc::MSG_CTRUNC != 0 {
            self.got_ctrunc = true;
        }
        Ok(())
    }

    /// Reads up to `room` bytes behind what is in the buffer. `None` if there is nothing to read,
    /// ECONNRESET at the end of the stream.
    fn read_some(&mut self, room: usize) -> Result<Option<sys::Received>> {
        let fd = raw(&self.input_fd)?;
        self.rbuffer.reserve_exact(room);
        let old = self.rbuffer.len();
        let buf = &mut self.rbuffer.spare_capacity_mut()[..room];

        let mut r = if self.prefer_readv {
            Err(Errno::ENOTSOCK)
        } else {
            sys::recvmsg(fd, buf)
        };
        if r.as_ref().is_err_and(|e| *e == Errno::ENOTSOCK) {
            self.prefer_readv = true;
            r = sys::read_uninit(fd, buf).map(|size| sys::Received {
                size,
                fds: Vec::new(),
                flags: 0,
            });
        }

        let size = r.as_ref().map_or(0, |r| r.size.min(room));
        // SAFETY: the capacity was reserved above, and the kernel filled in this many bytes.
        unsafe { self.rbuffer.set_len(old + size) };
        match r {
            Ok(r) if r.size == 0 => Err(Errno::ECONNRESET),
            Ok(r) if r.flags & libc::MSG_TRUNC != 0 => Err(Errno::EXFULL),
            Ok(r) => Ok(Some(r)),
            Err(e) if errno_is_transient(e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read_auth(&mut self) -> Result<bool> {
        if self.auth_verify()? {
            return Ok(true);
        }

        let n = (self.rbuffer.len() * 2).clamp(256, BUS_AUTH_SIZE_MAX);
        if self.rbuffer.len() >= n {
            return Err(Errno::ENOBUFS);
        }
        let Some(r) = self.read_some(n - self.rbuffer.len())? else {
            return Ok(false);
        };
        if r.flags & libc::MSG_CTRUNC != 0 {
            return Err(Errno::ECHRNG);
        }
        self.process_cmsg(r, false)?;

        self.auth_verify()?;
        Ok(true)
    }

    fn socket_setup(&mut self) -> Result {
        let (i, o) = (raw(&self.input_fd)?, raw(&self.output_fd)?);
        sys::fd_increase_buf(i, SNDBUF_SIZE, libc::SO_RCVBUF, libc::SO_RCVBUFFORCE);
        sys::fd_increase_buf(o, SNDBUF_SIZE, libc::SO_SNDBUF, libc::SO_SNDBUFFORCE);
        Ok(())
    }

    fn get_peercred(&mut self) -> Result {
        let fd = raw(&self.input_fd)?;
        let text = |mut b: Vec<u8>| {
            b.truncate(b.iter().position(|c| *c == 0).unwrap_or(b.len()));
            String::from_utf8(b).ok()
        };
        self.peer = Some(Rc::new(PeerCreds {
            // For a socket that was never connected the kernel makes up a PID of 0.
            ucred: sys::getsockopt::<libc::ucred>(fd, libc::SO_PEERCRED)
                .ok()
                .filter(|u| u.pid > 0),
            label: sys::getsockopt_bytes(fd, libc::SO_PEERSEC)
                .ok()
                .and_then(text),
            groups: sys::getsockopt_bytes(fd, libc::SO_PEERGROUPS)
                .ok()
                .map(|b| {
                    let (gids, _) = b.as_chunks::<4>();
                    gids.iter()
                        .map(|g| libc::gid_t::from_ne_bytes(*g))
                        .collect()
                }),
            pidfd: sys::getsockopt::<libc::c_int>(fd, libc::SO_PEERPIDFD)
                // SAFETY: it is new.
                .and_then(|fd| unsafe { sys::owned(fd) })
                .ok(),
            sockaddr: SockAddr::getpeername(fd)
                .ok()
                .and_then(|a| a.sun_path())
                .unwrap_or_default(),
        }));
        Ok(())
    }

    pub fn socket_start_auth(&mut self) -> Result {
        self.get_peercred()?;

        self.set_state(BusState::Authenticating);
        self.auth_timeout = usec_add(now(libc::CLOCK_MONOTONIC), BUS_AUTH_TIMEOUT);

        let is_unix =
            |fd: &Option<Rc<OwnedFd>>| fd.as_ref().is_some_and(|f| sys::is_af_unix(f.as_fd()));
        if !is_unix(&self.input_fd) || !is_unix(&self.output_fd) {
            self.accept_fd = false;
        }

        if self.is_server {
            return self.read_auth().map(drop);
        }

        self.auth_buffer.clear();
        let mut say = |s: &str| self.auth_buffer.extend_from_slice(s.as_bytes());
        say(if self.anonymous_auth {
            SASL_AUTH_ANONYMOUS
        } else {
            SASL_AUTH_EXTERNAL
        });
        if self.accept_fd {
            say("NEGOTIATE_UNIX_FD\r\n");
        }
        say("BEGIN\r\n");
        self.write_auth().map(drop)
    }

    /// Watches everything on the way to a socket that does not exist yet, so that we learn when it
    /// is worth trying again. What exactly happened does not matter then.
    fn inotify_setup(&mut self) -> Result {
        let path = self.sockaddr.file_system_path().ok_or(Errno::EINVAL)?;
        let Ok(path) = String::from_utf8(path) else {
            return Err(Errno::EINVAL);
        };
        let r = self.inotify_setup_path(&path);
        if r.is_err() {
            self.close_inotify_fd();
        }
        r
    }

    fn inotify_setup_path(&mut self, path: &str) -> Result {
        let fd = match &self.inotify_fd {
            Some(fd) => fd.as_fd(),
            None => {
                // SAFETY: no pointers involved.
                let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
                // SAFETY: it is new.
                let fd = sys::fd_move_above_stdio(unsafe { sys::owned(fd)? });
                let fd: &OwnedFd = self.inotify_fd.insert(fd);
                fd.as_fd()
            }
        };
        let watch = |p: &str, mask: u32| inotify_add_watch(fd, p, mask);

        let mut absolute = if path.starts_with('/') {
            path.to_owned()
        } else {
            let cwd = std::env::current_dir().map_err(|e| sd_basic::errno::errno_of(&e))?;
            format!("{}/{path}", cwd.display())
        };

        let mut new_watches = vec![watch("/", libc::IN_CREATE | libc::IN_MOVED_TO)?];
        let mut done = 0;
        let mut max_follow = 32;
        loop {
            let rest = &absolute[done..];
            let slashes = rest.bytes().take_while(|b| *b == b'/').count();
            let l = rest[slashes..].find('/').unwrap_or(rest.len() - slashes);
            let name = &rest[slashes..slashes + l];
            if slashes + l == 0 {
                break;
            }
            // A trailing slash makes it a directory, not a socket.
            if name.is_empty() {
                return Err(Errno::EISDIR);
            }
            let next = done + slashes + l;
            if name == "." {
                done = next;
                continue;
            }

            let prefix = &absolute[..next];
            let mask = libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF
                | libc::IN_ATTRIB
                | libc::IN_CREATE
                | libc::IN_MOVED_TO
                | libc::IN_DONT_FOLLOW;
            match watch(prefix, mask) {
                Ok(wd) => new_watches.push(wd),
                // It does not exist yet, or there is a cycle right now.
                Err(Errno::ENOENT | Errno::ELOOP) => break,
                Err(e) => return Err(e),
            }

            let destination = match std::fs::read_link(prefix) {
                Ok(d) => d.into_os_string().into_string().ok().ok_or(Errno::EINVAL)?,
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                    done = next;
                    continue;
                }
                Err(e) => return Err(sd_basic::errno::errno_of(&e)),
            };
            if destination.is_empty() {
                return Err(Errno::EINVAL);
            }
            if max_follow == 0 {
                return Err(Errno::ELOOP);
            }
            max_follow -= 1;

            if destination.starts_with('/') {
                absolute = destination + &absolute[next..];
                done = 0;
            } else {
                absolute = format!("{}/{destination}{}", &absolute[..done], &absolute[next..]);
            }
        }

        for wd in &self.inotify_watches {
            if !new_watches.contains(wd) {
                // SAFETY: no pointers involved, a watch that is gone already is fine.
                unsafe { libc::inotify_rm_watch(fd.as_raw_fd(), *wd) };
            }
        }
        self.inotify_watches = new_watches;
        Ok(())
    }

    /// Gives our end of the socket a name that tells who we are, tools and the server can show it.
    fn bind_description(&self, fd: RawFd) -> Result {
        if self.sockaddr.family() != libc::AF_UNIX {
            return Ok(());
        }
        let d = self.description();
        let comm = std::fs::read_to_string("/proc/self/comm")
            .ok()
            .map(|c| c.trim_end_matches('\n').to_owned())
            .filter(|c| !c.contains('/'));
        if d.is_none() && comm.is_none() {
            return Ok(());
        }

        let mut name = format!(
            "\0{:x}/bus/{}/{}",
            random_u64(),
            comm.unwrap_or_default(),
            d.unwrap_or_default()
        )
        .into_bytes();
        name.truncate(107);
        SockAddr::unix(&name)?.bind(fd)
    }

    /// Connects as somebody else, so that SO_PEERCRED tells what the address asks for.
    fn connect_as(&self, fd: RawFd) -> Result {
        let (uid, gid) = (self.connect_as_uid, self.connect_as_gid);
        if uid.is_none() && gid.is_none() {
            return self.sockaddr.connect(fd);
        }
        let change_and_connect = || {
            setgroups(&[])?;
            if let Some(gid) = gid.map(Gid::from_raw) {
                setresgid(gid, gid, gid)?;
            }
            if let Some(uid) = uid.map(Uid::from_raw) {
                setresuid(uid, uid, uid)?;
            }
            self.sockaddr.connect(fd)
        };
        // SAFETY: nothing but system calls.
        unsafe { sys::run_in_child(c"(sd-setresuid)", change_and_connect) }
    }

    pub fn socket_connect(&mut self) -> Result {
        let mut inotify_done = false;
        loop {
            log_debug!(
                "sd-bus: starting bus{} by connecting to {}...",
                self.spaced_description(),
                self.sockaddr.pretty()
            );
            let fd = self.sockaddr.socket()?;
            self.bind_description(fd.as_raw_fd())?;
            let fd = Rc::new(sys::fd_move_above_stdio(fd));
            self.input_fd = Some(fd.clone());
            self.output_fd = Some(fd.clone());
            self.socket_setup()?;

            match self.connect_as(fd.as_raw_fd()) {
                Ok(()) => break,
                Err(Errno::EINPROGRESS) => {
                    self.close_inotify_fd();
                    self.set_state(BusState::Opening);
                    return Ok(());
                }
                // The socket does not exist, or nobody listens on it anymore.
                Err(Errno::ENOENT | Errno::ECONNREFUSED)
                    if self.watch_bind && self.sockaddr.file_system_path().is_some() =>
                {
                    drop(fd);
                    self.close_io_fds();
                    if inotify_done {
                        self.set_state(BusState::WatchBind);
                        return Ok(());
                    }
                    // Try once more, the socket may have appeared before the watch was there.
                    self.inotify_setup()?;
                    inotify_done = true;
                }
                Err(e) => return Err(e),
            }
        }

        self.close_inotify_fd();
        self.socket_start_auth()
    }

    /// Starts a program that forwards its standard input and output to a bus.
    pub fn socket_exec(&mut self) -> Result {
        let path = self.exec_path.clone().ok_or(Errno::EINVAL)?;
        log_debug!(
            "sd-bus: starting bus{} with {}",
            self.spaced_description(),
            match self.exec_argv.as_slice() {
                [] => path.clone(),
                argv => quote_command_line(argv, ShellEscapeFlags::EMPTY),
            }
        );

        let mut s = [0; 2];
        // SAFETY: the array has room for two descriptors.
        sys::check(unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
                s.as_mut_ptr(),
            )
        })?;
        // SAFETY: both are new.
        let [ours, theirs] = s.map(|fd| unsafe { sys::owned(fd) });
        let (ours, theirs) = (ours?, theirs?);
        // A program does not expect that of its standard input and output.
        let _ = fd_nonblock(theirs.as_fd(), false);
        let theirs2 = theirs
            .try_clone()
            .map_err(|e| sd_basic::errno::errno_of(&e))?;

        let mut c = std::process::Command::new(&path);
        if let Some((argv0, args)) = self.exec_argv.split_first() {
            c.arg0(argv0).args(args);
        }
        c.stdin(theirs).stdout(theirs2);
        let prepare = || {
            sys::reset_signals();
            // SAFETY: closes nothing yet, and exec() replaces whoever uses the descriptors.
            unsafe { libc::close_range(3, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC as _) };
            Ok(())
        };
        // SAFETY: only async signal safe calls between fork() and exec().
        unsafe { c.pre_exec(prepare) };
        // If it cannot be started our end just reads EOF, as if it had quit right away.
        self.busexec = c
            .spawn()
            .map_err(|e| log_debug_errno!(sd_basic::errno::errno_of(&e), "Failed to start {path}"))
            .ok();

        let fd = Rc::new(sys::fd_move_above_stdio(ours));
        self.input_fd = Some(fd.clone());
        self.output_fd = Some(fd);
        self.socket_take_fd()
    }

    pub fn socket_take_fd(&mut self) -> Result {
        self.socket_setup()?;
        self.socket_start_auth()
    }

    /// Writes from `idx` on and advances it. Returns false if the socket is full.
    pub fn socket_write_message(&mut self, m: &Message, idx: &mut usize) -> Result<bool> {
        if *idx >= m.size() {
            return Ok(false);
        }

        let fd = raw(&self.output_fd)?;
        let header = m.header_blob();
        let body = m.body();
        let iov = if *idx < header.len() {
            [&header[*idx..], body]
        } else {
            [&[], &body[*idx - header.len()..]]
        };

        let mut r = if self.prefer_writev {
            Err(Errno::ENOTSOCK)
        } else {
            let fds: Vec<RawFd> = if *idx == 0 {
                m.fds().iter().map(|f| f.as_raw_fd()).collect()
            } else {
                Vec::new()
            };
            sys::sendmsg(fd, &iov, &fds, None)
        };
        if r == Err(Errno::ENOTSOCK) {
            self.prefer_writev = true;
            r = sys::writev(fd, &iov);
        }
        match r {
            Ok(k) => {
                *idx += k;
                Ok(true)
            }
            Err(e) if errno_is_transient(e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// How long the next message is, or as much of it as needed to find out.
    fn read_message_need(&self) -> Result<usize> {
        let b = &self.rbuffer;
        if b.len() < HEADER_SIZE {
            // Even the smallest message, a reply, has one header field of 8 bytes.
            return Ok(HEADER_SIZE + 8);
        }

        let at = |i: usize| {
            let x = [b[i], b[i + 1], b[i + 2], b[i + 3]];
            match b[0] {
                BUS_LITTLE_ENDIAN => Ok(u32::from_le_bytes(x) as usize),
                BUS_BIG_ENDIAN => Ok(u32::from_be_bytes(x) as usize),
                _ => Err(Errno::EBADMSG),
            }
        };
        let sum = HEADER_SIZE + at(12)?.next_multiple_of(8) + at(4)?;
        if sum >= BUS_MESSAGE_SIZE_MAX {
            return Err(Errno::ENOBUFS);
        }
        Ok(sum)
    }

    fn make_message(&mut self, size: usize) -> Result<bool> {
        self.rqueue_make_room()?;

        let rest = self.rbuffer.split_off(size);
        let buffer = std::mem::replace(&mut self.rbuffer, rest);
        let fds = std::mem::take(&mut self.fds);
        let got_ctrunc = std::mem::take(&mut self.got_ctrunc);

        match Message::from_buffer(buffer, fds, got_ctrunc, None) {
            Ok(mut m) => {
                self.read_counter += 1;
                m.received(&self.message_context(), self.read_counter);
                self.rqueue.push_back(m);
            }
            Err(Errno::EBADMSG) => {
                log_debug_errno_field!(
                    Errno::EBADMSG,
                    "Received invalid message from connection {}, dropping.",
                    self.description().as_deref().unwrap_or("n/a")
                );
            }
            Err(e) => return Err(e),
        }
        Ok(true)
    }

    /// Reads at most one message into the queue. Never reads beyond it, so that it is clear to which
    /// message descriptors belong.
    pub fn socket_read_message(&mut self) -> Result<bool> {
        let need = self.read_message_need()?;
        if self.rbuffer.len() >= need {
            return self.make_message(need);
        }

        let Some(r) = self.read_some(need - self.rbuffer.len())? else {
            return Ok(false);
        };
        self.process_cmsg(r, self.can_fds)?;

        let need = self.read_message_need()?;
        if self.rbuffer.len() >= need {
            return self.make_message(need);
        }
        Ok(true)
    }

    pub fn socket_process_opening(&mut self) -> Result<bool> {
        let fd = raw(&self.output_fd)?;
        let mut p = [libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        }];
        match sys::ppoll_usec(&mut p, 0) {
            Ok(true) => (),
            Ok(false) => return Ok(false),
            Err(e) if errno_is_transient(e) => return Ok(false),
            Err(e) => return Err(e),
        }

        self.last_connect_error = match sys::getsockopt::<libc::c_int>(fd, libc::SO_ERROR) {
            Err(e) => Some(e),
            Ok(e) if e != 0 => Some(Errno::from_raw(e)),
            Ok(_) if p[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 => {
                Some(Errno::ECONNREFUSED)
            }
            Ok(_) => return self.socket_start_auth().map(|()| true),
        };
        self.next_address().map(|()| true)
    }

    pub fn socket_process_authenticating(&mut self) -> Result<bool> {
        if now(libc::CLOCK_MONOTONIC) >= self.auth_timeout {
            return Err(Errno::ETIMEDOUT);
        }
        if self.write_auth()? {
            return Ok(true);
        }
        self.read_auth()
    }

    pub fn socket_process_watch_bind(&mut self) -> Result<bool> {
        let fd = self.inotify_fd.as_ref().ok_or(Errno::ENOTCONN)?.as_raw_fd();
        let mut buf = [0; 4096];
        let mut flushed = false;
        loop {
            match sys::read(fd, &mut buf) {
                Ok(0) => break,
                Ok(_) => flushed = true,
                Err(Errno::EINTR) => (),
                Err(Errno::EAGAIN) => break,
                Err(e) => return Err(e),
            }
        }
        if !flushed {
            return Ok(false);
        }

        log_debug!(
            "Got inotify event on bus {}.",
            self.description.as_deref().unwrap_or("n/a")
        );
        self.socket_connect()?;
        Ok(true)
    }
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    // SAFETY: the buffer is valid for its length. Without entropy a name based on it is less unique.
    unsafe { libc::getrandom(b.as_mut_ptr().cast(), b.len(), libc::GRND_INSECURE) };
    u64::from_ne_bytes(b)
}
