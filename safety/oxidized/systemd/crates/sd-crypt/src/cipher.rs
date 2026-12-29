//! Names of ciphers, and the ciphers of the kernel for user space, through sockets of the family `AF_ALG`. They are for headers and never
//! for the data of a volume, which is dm-crypt's work.
//!
//! Linux 7.2 has declared this interface deprecated, and since 7.3 only root gets more than AES-XTS there.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use sd_basic::{Errno, Result, log_debug_errno};

const SOL_ALG: libc::c_int = 279;
const ALG_SET_KEY: libc::c_int = 1;
const ALG_SET_IV: libc::c_int = 2;
const ALG_SET_OP: libc::c_int = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Decrypt = 0,
    Encrypt = 1,
}

/// A cipher in dm-crypt's notation: `aes-xts-plain64`, `aes-cbc-essiv:sha256`, `capi:xts(aes)-plain64`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CipherSpec {
    /// The cipher itself, or all of it with `capi:` in front
    pub name: String,
    /// The mode and the kind of initialization vector, or only the latter
    pub mode: String,
}

impl CipherSpec {
    pub fn new(name: &str, mode: &str) -> Self {
        Self {
            name: name.to_owned(),
            mode: mode.to_owned(),
        }
    }

    /// `None` without a mode. A plain name such as `aes` stands for `cbc-plain`, as it always has.
    pub fn parse(s: &str) -> Option<Self> {
        if s.is_empty() || s.contains(|c: char| c.is_whitespace() || c.is_control()) {
            return None;
        }
        if s.starts_with("capi:") {
            // The name may have hyphens itself, the initialization vector has none.
            let (name, mode) = s.rsplit_once(")-")?;
            return Some(Self::new(&format!("{name})"), mode));
        }
        match s.split_once('-') {
            Some((name, mode)) if !name.is_empty() && !mode.is_empty() => {
                Some(Self::new(name, mode))
            }
            Some(_) => None,
            None if s == "cipher_null" => Some(Self::new(s, "ecb")),
            None => Some(Self::new(s, "cbc-plain")),
        }
    }

    /// Nothing is encrypted, and there is no key.
    pub fn is_null(&self) -> bool {
        self.name.eq_ignore_ascii_case("cipher_null") || self.name.contains("(cipher_null)")
    }

    /// The name of the kernel's crypto API, the mode without the vector, and the vector.
    pub fn kernel(&self) -> Option<(String, String, Option<&str>)> {
        if let Some(algorithm) = self.name.strip_prefix("capi:") {
            let (mode, _) = algorithm.split_once('(')?;
            return Some((algorithm.to_owned(), mode.to_owned(), Some(&self.mode)));
        }
        let (mode, iv) = match self.mode.split_once('-') {
            Some((mode, iv)) => (mode, Some(iv)),
            None => (self.mode.as_str(), None),
        };
        Some((format!("{mode}({})", self.name), mode.to_owned(), iv))
    }

    /// Whether it has a name outside of the kernel.
    pub fn has_name(&self) -> bool {
        self.block_cipher()
            .is_some_and(|b| !b.contains('(') || b.contains(','))
    }

    /// The block cipher alone, which makes the vectors of ESSIV and EBOIV.
    pub fn block_cipher(&self) -> Option<&str> {
        match self.name.strip_prefix("capi:") {
            Some(algorithm) => algorithm.split_once('(')?.1.strip_suffix(')'),
            None => Some(&self.name),
        }
    }
}

impl std::fmt::Display for CipherSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.name, self.mode)
    }
}

/// `struct sockaddr_alg`
#[repr(C)]
struct SockaddrAlg {
    family: u16,
    kind: [u8; 14],
    feat: u32,
    mask: u32,
    name: [u8; 64],
}

fn owned(r: libc::c_int) -> Result<OwnedFd> {
    let fd = Errno::result(r)?;
    // SAFETY: the system call has just made it, so nobody else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A cipher of the kernel with its key.
pub struct KernelCipher {
    operation: OwnedFd,
}

impl KernelCipher {
    /// `ENOTSUP` if the kernel does not have this interface, `ENOENT` if it does not have the cipher.
    pub fn new(algorithm: &str, key: &[u8]) -> Result<Self> {
        const KIND: &[u8] = b"skcipher";
        let mut address = SockaddrAlg {
            family: libc::AF_ALG as u16,
            kind: [0; 14],
            feat: 0,
            mask: 0,
            name: [0; 64],
        };
        if algorithm.len() >= address.name.len() {
            return Err(Errno::ENOENT);
        }
        address.kind[..KIND.len()].copy_from_slice(KIND);
        address.name[..algorithm.len()].copy_from_slice(algorithm.as_bytes());

        let flags = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
        // SAFETY: only integers are passed.
        let socket = owned(unsafe { libc::socket(libc::AF_ALG, flags, 0) }).map_err(|e| {
            log_debug_errno!(e, "The kernel has no sockets for encryption");
            Errno::ENOTSUP
        })?;
        let size = size_of::<SockaddrAlg>() as libc::socklen_t;
        // SAFETY: the address is of the type for this family, and outlives the call.
        let r = unsafe { libc::bind(socket.as_raw_fd(), (&raw const address).cast(), size) };
        Errno::result(r).map_err(|e| {
            log_debug_errno!(e, "The kernel does not have the cipher {algorithm}");
            Errno::ENOENT
        })?;
        // SAFETY: the size is that of the key.
        let r = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                SOL_ALG,
                ALG_SET_KEY,
                key.as_ptr().cast(),
                key.len() as libc::socklen_t,
            )
        };
        Errno::result(r).map_err(|e| {
            log_debug_errno!(
                e,
                "The cipher {algorithm} takes no key of {} bytes",
                key.len()
            );
            Errno::EINVAL
        })?;
        // SAFETY: a socket of this family has no address to return.
        let operation = owned(unsafe {
            libc::accept4(
                socket.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        })?;
        Ok(Self { operation })
    }

    pub fn crypt(
        &self,
        direction: Direction,
        iv: &[u8],
        input: &[u8],
        output: &mut [u8],
    ) -> Result {
        // struct af_alg_iv: the size, then the bytes
        let mut iv_message = Vec::with_capacity(4 + iv.len());
        iv_message.extend((iv.len() as u32).to_ne_bytes());
        iv_message.extend_from_slice(iv);
        let operation = (direction as u32).to_ne_bytes();
        let mut messages: Vec<(libc::c_int, &[u8])> = vec![(ALG_SET_OP, &operation)];
        if !iv.is_empty() {
            messages.push((ALG_SET_IV, &iv_message));
        }
        let control = control_messages(&messages);

        let mut iov = libc::iovec {
            iov_base: input.as_ptr().cast_mut().cast(),
            iov_len: input.len(),
        };
        // SAFETY: a structure of integers and pointers, for all of which 0 is valid.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &raw mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_ptr().cast_mut().cast();
        message.msg_controllen = size_of_val(control.as_slice());
        // SAFETY: the message points to buffers of the given sizes, which outlive the call and are only read.
        let n = unsafe { libc::sendmsg(self.operation.as_raw_fd(), &raw const message, 0) };
        if Errno::result(n)?.cast_unsigned() != input.len() {
            return Err(Errno::EIO);
        }
        let n = nix::unistd::read(&self.operation, output)?;
        if n != output.len() {
            return Err(Errno::EIO);
        }
        Ok(())
    }
}

/// Lays them out as `CMSG_DATA()` and `CMSG_NXTHDR()` expect them, in units that are aligned for the header.
fn control_messages(messages: &[(libc::c_int, &[u8])]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for (kind, data) in messages {
        let size = size_of::<libc::cmsghdr>() + data.len();
        let mut bytes = Vec::with_capacity(size.next_multiple_of(8));
        bytes.extend(size.to_ne_bytes());
        bytes.extend(SOL_ALG.to_ne_bytes());
        bytes.extend(kind.to_ne_bytes());
        bytes.extend_from_slice(data);
        bytes.resize(size.next_multiple_of(8), 0);
        let (words, _) = bytes.as_chunks::<8>();
        out.extend(words.iter().map(|w| u64::from_ne_bytes(*w)));
    }
    out
}

#[cfg(test)]
#[path = "tests/cipher.rs"]
mod tests;
