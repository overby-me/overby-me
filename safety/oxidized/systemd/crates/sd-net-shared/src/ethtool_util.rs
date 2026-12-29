//! `ethtool-util.c`: what the ioctls of ethtool can tell and change about a network interface.
//!
//! All functions take a socket for that, which is opened if there is none yet.

use std::os::fd::{AsRawFd, OwnedFd};

use sd_basic::conf_parser::{ParseContext, config_parse_enum};
use sd_basic::ether_addr_util::{HW_ADDR_MAX_SIZE, HwAddrData};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::LOG_WARNING;
use sd_basic::memory_util::Erased;
use sd_basic::parse_util::safe_atou;
use sd_basic::socket_util::socket_ioctl_fd;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, parse_sec};
use sd_basic::{
    Errno, Result, conf_log, conf_log_errno_field, log_debug, log_debug_errno,
    log_debug_errno_field, string_table,
};

use crate::ethtool_link_mode::ETHTOOL_LINK_MODE_BITS;

const ETHTOOL_GSET: u32 = 1;
const ETHTOOL_GDRVINFO: u32 = 3;
const ETHTOOL_GWOL: u32 = 5;
const ETHTOOL_SWOL: u32 = 6;
const ETHTOOL_GCOALESCE: u32 = 14;
const ETHTOOL_SCOALESCE: u32 = 15;
const ETHTOOL_GRINGPARAM: u32 = 16;
const ETHTOOL_SRINGPARAM: u32 = 17;
const ETHTOOL_GPAUSEPARAM: u32 = 18;
const ETHTOOL_SPAUSEPARAM: u32 = 19;
const ETHTOOL_GSTRINGS: u32 = 27;
const ETHTOOL_GPERMADDR: u32 = 32;
const ETHTOOL_GSSET_INFO: u32 = 55;
const ETHTOOL_GFEATURES: u32 = 58;
const ETHTOOL_SFEATURES: u32 = 59;
const ETHTOOL_GCHANNELS: u32 = 60;
const ETHTOOL_SCHANNELS: u32 = 61;
const ETHTOOL_GEEE: u32 = 68;
const ETHTOOL_SEEE: u32 = 69;
const ETHTOOL_GLINKSETTINGS: u32 = 76;
const ETHTOOL_SLINKSETTINGS: u32 = 77;

const ETH_SS_FEATURES: u32 = 4;
const ETH_GSTRING_LEN: usize = 32;

const SPEED_UNKNOWN: u32 = u32::MAX;

pub const N_ADVERTISE: usize = 4;
/// A bit for each of [`ethtool_link_mode_bit_to_string`].
pub type Advertise = [u32; N_ADVERTISE];
const _: () = assert!(
    (ETHTOOL_LINK_MODE_BITS.len() - 1) / 32 < N_ADVERTISE,
    "more link modes than bits"
);

pub const WAKE_MAGICSECURE: u32 = 1 << 6;
pub const SOPASS_MAX: usize = 6;

string_table! {
    /// With the kernel's numbers, `DUPLEX_*`.
    pub enum Duplex {
        Half = "half",
        Full = "full",
    }
}

string_table! {
    /// With the kernel's numbers, `PORT_*`.
    pub enum NetDevPort {
        Tp = "tp",
        Aui = "aui",
        Mii = "mii",
        Fibre = "fibre",
        Bnc = "bnc",
    }
}

string_table! {
    /// With the kernel's numbers, `ETH_TP_MDI_*`.
    #[derive(Default)]
    pub enum Mdi {
        #[default]
        Invalid = "unknown",
        Mdi = "mdi",
        MdiX = "mdi-x",
        Auto = "auto",
    }
}

string_table! {
    /// By the names that the kernel has for them.
    pub enum NetDevFeature {
        Sg = "tx-scatter-gather",
        IpCsum = "tx-checksum-ipv4",
        HwCsum = "tx-checksum-ip-generic",
        Ipv6Csum = "tx-checksum-ipv6",
        Highdma = "highdma",
        Fraglist = "tx-scatter-gather-fraglist",
        HwVlanCtagTx = "tx-vlan-hw-insert",
        HwVlanCtagRx = "rx-vlan-hw-parse",
        HwVlanCtagFilter = "rx-vlan-filter",
        HwVlanStagTx = "tx-vlan-stag-hw-insert",
        HwVlanStagRx = "rx-vlan-stag-hw-parse",
        HwVlanStagFilter = "rx-vlan-stag-filter",
        VlanChallenged = "vlan-challenged",
        Gso = "tx-generic-segmentation",
        Lltx = "tx-lockless",
        NetnsLocal = "netns-local",
        Gro = "rx-gro",
        GroHw = "rx-gro-hw",
        Lro = "rx-lro",
        Tso = "tx-tcp-segmentation",
        GsoRobust = "tx-gso-robust",
        TsoEcn = "tx-tcp-ecn-segmentation",
        TsoMangleid = "tx-tcp-mangleid-segmentation",
        Tso6 = "tx-tcp6-segmentation",
        Fso = "tx-fcoe-segmentation",
        GsoGre = "tx-gre-segmentation",
        GsoGreCsum = "tx-gre-csum-segmentation",
        GsoIpxip4 = "tx-ipxip4-segmentation",
        GsoIpxip6 = "tx-ipxip6-segmentation",
        GsoUdpTunnel = "tx-udp_tnl-segmentation",
        GsoUdpTunnelCsum = "tx-udp_tnl-csum-segmentation",
        GsoPartial = "tx-gso-partial",
        GsoTunnelRemcsum = "tx-tunnel-remcsum-segmentation",
        GsoSctp = "tx-sctp-segmentation",
        GsoEsp = "tx-esp-segmentation",
        GsoUdpL4 = "tx-udp-segmentation",
        GsoFraglist = "tx-gso-list",
        FcoeCrc = "tx-checksum-fcoe-crc",
        SctpCrc = "tx-checksum-sctp",
        FcoeMtu = "fcoe-mtu",
        Ntuple = "rx-ntuple-filter",
        Rxhash = "rx-hashing",
        Rxcsum = "rx-checksum",
        NocacheCopy = "tx-nocache-copy",
        Loopback = "loopback",
        Rxfcs = "rx-fcs",
        Rxall = "rx-all",
        HwL2fwDoffload = "l2-fwd-offload",
        HwTc = "hw-tc-offload",
        HwEsp = "esp-hw-offload",
        HwEspTxCsum = "esp-tx-csum-hw-offload",
        RxUdpTunnelPort = "rx-udp_tunnel-port-offload",
        HwTlsRecord = "tls-hw-record",
        HwTlsTx = "tls-hw-tx-offload",
        HwTlsRx = "tls-hw-rx-offload",
        GroFraglist = "rx-gro-list",
        HwMacsec = "macsec-hw-offload",
        GroUdpFwd = "rx-udp-gro-forwarding",
        HwHsrTagIns = "hsr-tag-ins-offload",
        HwHsrTagRm = "hsr-tag-rm-offload",
        HwHsrFwd = "hsr-fwd-offload",
        HwHsrDup = "hsr-dup-offload",
        /// All that begin like this, after the others.
        Txcsum = "tx-checksum-",
    }
}

/// By [`NetDevFeature`], what to do about it.
pub type NetDevFeatures = [Option<bool>; NetDevFeature::COUNT];

/// A number to set, where 0 stands for the maximum of the hardware.
pub type U32Opt = Option<u32>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetdevChannels {
    pub rx: U32Opt,
    pub tx: U32Opt,
    pub other: U32Opt,
    pub combined: U32Opt,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetdevRingParam {
    pub rx: U32Opt,
    pub rx_mini: U32Opt,
    pub rx_jumbo: U32Opt,
    pub tx: U32Opt,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetdevCoalesceParam {
    pub rx_coalesce_usecs: Option<u32>,
    pub rx_max_coalesced_frames: Option<u32>,
    pub rx_coalesce_usecs_irq: Option<u32>,
    pub rx_max_coalesced_frames_irq: Option<u32>,
    pub tx_coalesce_usecs: Option<u32>,
    pub tx_max_coalesced_frames: Option<u32>,
    pub tx_coalesce_usecs_irq: Option<u32>,
    pub tx_max_coalesced_frames_irq: Option<u32>,
    pub stats_block_coalesce_usecs: Option<u32>,
    pub use_adaptive_rx_coalesce: Option<bool>,
    pub use_adaptive_tx_coalesce: Option<bool>,
    pub pkt_rate_low: Option<u32>,
    pub rx_coalesce_usecs_low: Option<u32>,
    pub rx_max_coalesced_frames_low: Option<u32>,
    pub tx_coalesce_usecs_low: Option<u32>,
    pub tx_max_coalesced_frames_low: Option<u32>,
    pub pkt_rate_high: Option<u32>,
    pub rx_coalesce_usecs_high: Option<u32>,
    pub rx_max_coalesced_frames_high: Option<u32>,
    pub tx_coalesce_usecs_high: Option<u32>,
    pub tx_max_coalesced_frames_high: Option<u32>,
    pub rate_sample_interval: Option<u32>,
}

const WOL_OPTIONS: [(u32, &str); 7] = [
    (1 << 0, "phy"),
    (1 << 1, "unicast"),
    (1 << 2, "multicast"),
    (1 << 3, "broadcast"),
    (1 << 4, "arp"),
    (1 << 5, "magic"),
    (WAKE_MAGICSECURE, "secureon"),
];

/// `wol_options_to_string_alloc()`
pub fn wol_options_to_string(opts: u32) -> String {
    let names: Vec<_> = WOL_OPTIONS
        .iter()
        .filter(|o| opts & o.0 != 0)
        .map(|o| o.1)
        .collect();
    if names.is_empty() {
        "off".into()
    } else {
        names.join(",")
    }
}

pub fn ethtool_link_mode_bit_to_string(mode: usize) -> Option<&'static str> {
    ETHTOOL_LINK_MODE_BITS.get(mode).copied()
}

pub fn ethtool_link_mode_bit_from_string(s: &str) -> Option<usize> {
    ETHTOOL_LINK_MODE_BITS.iter().position(|m| *m == s)
}

fn ethtool_connect(ethtool_fd: &mut Option<OwnedFd>) -> Result<&OwnedFd> {
    if ethtool_fd.is_none() {
        let fd = socket_ioctl_fd()
            .map_err(|e| log_debug_errno!(e, "ethtool: could not create control socket"))?;
        *ethtool_fd = Some(fd);
    }
    ethtool_fd.as_ref().ok_or(Errno::EBADF)
}

/// All commands have the form of an array of 32 bit numbers that begins with the command. `data` must have the size
/// that the kernel expects for that.
fn ethtool_ioctl(fd: &OwnedFd, ifname: &str, data: &mut [u32]) -> Result {
    const SIOCETHTOOL: libc::c_ulong = 0x8946;
    // SAFETY: all zeroes is valid.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    // One less, so that it ends with a NUL.
    for (to, from) in ifr.ifr_name[..libc::IFNAMSIZ - 1]
        .iter_mut()
        .zip(ifname.bytes())
    {
        *to = from as libc::c_char;
    }
    ifr.ifr_ifru.ifru_data = data.as_mut_ptr().cast();
    // SAFETY: the request refers to a buffer of the right size, which nobody else uses.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), SIOCETHTOOL as _, &raw mut ifr) }).map(drop)
}

/// The bytes of a part of a command.
fn bytes(data: &[u32]) -> Vec<u8> {
    data.iter().flat_map(|w| w.to_ne_bytes()).collect()
}

pub fn ethtool_get_driver(ethtool_fd: &mut Option<OwnedFd>, ifname: &str) -> Result<String> {
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_drvinfo
    let mut ecmd = [0; 49];
    ecmd[0] = ETHTOOL_GDRVINFO;
    ethtool_ioctl(fd, ifname, &mut ecmd)?;

    let driver = bytes(&ecmd[1..9]);
    let driver = driver.split(|b| *b == 0).next().unwrap_or_default();
    if driver.is_empty() {
        return Err(Errno::ENODATA);
    }
    String::from_utf8(driver.to_vec())
        .ok()
        .ok_or(Errno::EBADMSG)
}

/// What [`ethtool_get_link_info`] returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EthtoolLinkInfo {
    pub autonegotiation: bool,
    /// In bits per second, none if it is not known.
    pub speed: Option<u64>,
    /// None for values that have no name.
    pub duplex: Option<Duplex>,
    pub port: Option<NetDevPort>,
}

pub fn ethtool_get_link_info(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
) -> Result<EthtoolLinkInfo> {
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_cmd
    let mut ecmd = [0; 11];
    ecmd[0] = ETHTOOL_GSET;
    ethtool_ioctl(fd, ifname, &mut ecmd)?;

    let b = bytes(&ecmd);
    let speed = u32::from(u16::from_ne_bytes([b[28], b[29]])) << 16
        | u32::from(u16::from_ne_bytes([b[12], b[13]]));
    Ok(EthtoolLinkInfo {
        autonegotiation: b[18] != 0,
        speed: Some(speed)
            .filter(|s| *s != SPEED_UNKNOWN)
            .map(|s| u64::from(s) * 1_000_000),
        duplex: Duplex::ALL.get(usize::from(b[14])).copied(),
        port: NetDevPort::ALL.get(usize::from(b[15])).copied(),
    })
}

pub fn ethtool_get_permanent_hw_addr(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
) -> Result<HwAddrData> {
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_perm_addr
    let mut epaddr = [0; 2 + HW_ADDR_MAX_SIZE / 4];
    epaddr[0] = ETHTOOL_GPERMADDR;
    epaddr[1] = HW_ADDR_MAX_SIZE as u32;
    ethtool_ioctl(fd, ifname, &mut epaddr)?;

    match epaddr[1] as usize {
        0 => Err(Errno::ENODATA),
        size => HwAddrData::new(bytes(&epaddr[2..]).get(..size).ok_or(Errno::EINVAL)?),
    }
}

/// Assigns, and remembers whether that changed anything.
fn update<T: PartialEq>(dest: &mut T, val: T, updated: &mut bool) {
    *updated |= *dest != val;
    *dest = val;
}

/// Reads settings, changes some, and writes them if that makes a difference. The indices refer to numbers in the
/// kernel's structure, which has `N` of them.
struct Settings<const N: usize> {
    ecmd: [u32; N],
    updated: bool,
}

impl<const N: usize> Settings<N> {
    fn get(fd: &OwnedFd, ifname: &str, command: u32) -> Result<Self> {
        let mut ecmd = [0; N];
        ecmd[0] = command;
        ethtool_ioctl(fd, ifname, &mut ecmd)?;
        Ok(Self {
            ecmd,
            updated: false,
        })
    }

    fn update(&mut self, index: usize, val: Option<u32>) {
        if let Some(val) = val {
            update(&mut self.ecmd[index], val, &mut self.updated);
        }
    }

    /// The structure has the maximum as well, which also stands in for 0.
    fn update_with_max(&mut self, index: usize, max_index: usize, val: U32Opt) {
        let max = self.ecmd[max_index];
        self.update(index, val.map(|v| if v == 0 || v > max { max } else { v }));
    }

    fn set(&mut self, fd: &OwnedFd, ifname: &str, command: u32) -> Result {
        if !self.updated {
            return Ok(());
        }
        self.ecmd[0] = command;
        ethtool_ioctl(fd, ifname, &mut self.ecmd)
    }
}

/// Without options these are left as they are, except that a password enables `WAKE_MAGICSECURE`.
pub fn ethtool_set_wol(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    wolopts: Option<u32>,
    password: Option<&[u8]>,
) -> Result {
    if wolopts.is_none() && password.is_none() {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;

    // struct ethtool_wolinfo: command, supported, wolopts, sopass
    let mut wol = Settings::<5>::get(fd, ifname, ETHTOOL_GWOL)?;
    let supported = wol.ecmd[1];
    let mut wolopts = wolopts.unwrap_or_else(|| {
        let secure = if password.is_some() {
            supported & WAKE_MAGICSECURE
        } else {
            0
        };
        wol.ecmd[2] | secure
    });
    if wolopts & !supported != 0 {
        log_debug!(
            "Network interface {ifname} does not support requested Wake on LAN options \"{}\", ignoring.",
            wol_options_to_string(wolopts & !supported)
        );
        wolopts &= supported;
    }
    wol.update(2, Some(wolopts));

    if let Some(password) =
        password.filter(|p| p.len() == SOPASS_MAX && wolopts & WAKE_MAGICSECURE != 0)
    {
        let mut sopass = Erased::from(bytes(&wol.ecmd[3..]));
        sopass[..SOPASS_MAX].copy_from_slice(password);
        for (i, word) in sopass.as_chunks::<4>().0.iter().enumerate() {
            wol.update(3 + i, Some(u32::from_ne_bytes(*word)));
        }
    }
    let r = wol.set(fd, ifname, ETHTOOL_SWOL);
    // Erase the password, which must not be optimized away.
    wol.ecmd.fill(0);
    std::hint::black_box(&wol.ecmd);
    r
}

pub fn ethtool_set_nic_buffer_size(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    ring: &NetdevRingParam,
) -> Result {
    if *ring == NetdevRingParam::default() {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_ringparam
    let mut ecmd = Settings::<9>::get(fd, ifname, ETHTOOL_GRINGPARAM)?;
    ecmd.update_with_max(5, 1, ring.rx);
    ecmd.update_with_max(6, 2, ring.rx_mini);
    ecmd.update_with_max(7, 3, ring.rx_jumbo);
    ecmd.update_with_max(8, 4, ring.tx);
    ecmd.set(fd, ifname, ETHTOOL_SRINGPARAM)
}

/// The names of the features that the interface has, by their number.
fn get_features_strings(fd: &OwnedFd, ifname: &str) -> Result<Vec<String>> {
    // struct ethtool_sset_info: command, reserved, 64 bit mask, number of strings
    let mask = (1u64 << ETH_SS_FEATURES).to_ne_bytes();
    let half = |i: usize| u32::from_ne_bytes([mask[i], mask[i + 1], mask[i + 2], mask[i + 3]]);
    let mut info = [ETHTOOL_GSSET_INFO, 0, half(0), half(4), 0];
    ethtool_ioctl(fd, ifname, &mut info)?;
    let len = info[4];
    if info[2..4] == [0, 0] || len == 0 {
        return Err(Errno::EOPNOTSUPP);
    }

    // struct ethtool_gstrings: command, string set, number of strings, strings
    let mut strings = vec![0; 3 + len as usize * ETH_GSTRING_LEN / 4];
    strings[..3].copy_from_slice(&[ETHTOOL_GSTRINGS, ETH_SS_FEATURES, len]);
    ethtool_ioctl(fd, ifname, &mut strings)?;
    let name = |s: &[u8; ETH_GSTRING_LEN]| {
        String::from_utf8_lossy(s.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
    };
    let n = strings[2] as usize;
    Ok(bytes(&strings[3..])
        .as_chunks()
        .0
        .iter()
        .take(n)
        .map(name)
        .collect())
}

/// Settles what is requested of a feature. `gfeatures` and `sfeatures` have the blocks of 4 and 2 numbers of the
/// kernel's structures for each 32 features. Returns the last of the errors if nothing could be set.
pub(crate) fn set_features_bits(
    strings: &[String],
    gfeatures: &[u32],
    sfeatures: &mut [u32],
    feature: NetDevFeature,
    flag: bool,
) -> Result {
    let prefix = feature == NetDevFeature::Txcsum;
    let mut r = Err(Errno::ENODATA);
    for (i, name) in strings.iter().enumerate() {
        if *name != feature.as_str() && !(prefix && name.starts_with(feature.as_str())) {
            continue;
        }
        let (block, mask) = (i / 32, 1 << (i % 32));
        let (available, never_changed) = (gfeatures[block * 4], gfeatures[block * 4 + 3]);
        if available & mask == 0 || never_changed & mask != 0 {
            r = r.or(Err(Errno::EOPNOTSUPP));
        } else if !prefix || sfeatures[block * 2] & mask == 0 {
            // Otherwise it was set by its own name.
            sfeatures[block * 2] |= mask;
            if flag {
                sfeatures[block * 2 + 1] |= mask;
            } else {
                sfeatures[block * 2 + 1] &= !mask;
            }
            r = Ok(());
        }
        if !prefix {
            break;
        }
    }
    r
}

pub fn ethtool_set_features(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    features: &NetDevFeatures,
) -> Result {
    if features.iter().all(Option::is_none) {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;
    let strings = get_features_strings(fd, ifname)
        .map_err(|e| log_debug_errno!(e, "ethtool: could not get ethtool feature strings"))?;

    // Command and number of blocks, and then the blocks.
    let n_blocks = strings.len().div_ceil(32);
    let mut gfeatures = vec![0; 2 + n_blocks * 4];
    gfeatures[..2].copy_from_slice(&[ETHTOOL_GFEATURES, n_blocks as u32]);
    ethtool_ioctl(fd, ifname, &mut gfeatures)
        .map_err(|e| log_debug_errno!(e, "ethtool: could not get ethtool features for {ifname}"))?;

    let mut sfeatures = vec![0; 2 + n_blocks * 2];
    sfeatures[..2].copy_from_slice(&[ETHTOOL_SFEATURES, n_blocks as u32]);
    for (feature, flag) in NetDevFeature::ALL.iter().zip(features) {
        if let Some(flag) = flag
            && let Err(e) = set_features_bits(
                &strings,
                &gfeatures[2..],
                &mut sfeatures[2..],
                *feature,
                *flag,
            )
        {
            log_debug_errno!(
                e,
                "ethtool: could not set feature {feature} for {ifname}, ignoring"
            );
        }
    }
    ethtool_ioctl(fd, ifname, &mut sfeatures).inspect_err(|e| {
        log_debug_errno_field!(e, "ethtool: could not set ethtool features for {ifname}");
    })
}

/// What [`ethtool_set_link_settings`] changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkSettings {
    pub autonegotiation: Option<bool>,
    /// All zeroes to not change it.
    pub advertise: Advertise,
    /// In bits per second, 0 to not change it.
    pub speed: u64,
    pub duplex: Option<Duplex>,
    pub port: Option<NetDevPort>,
    /// `Invalid` to not change it.
    pub mdi: Mdi,
}

/// `struct ethtool_link_settings`, where the numbers at 1 to 11 are followed by three bitmaps: supported, advertised,
/// and advertised by the other side.
struct EthtoolLinkSettings {
    data: Vec<u32>,
    /// The size of a bitmap.
    nwords: usize,
}

impl EthtoolLinkSettings {
    const HEADER: usize = 12;
    /// Offsets in bytes.
    const DUPLEX: usize = 8;
    const PORT: usize = 9;
    const AUTONEG: usize = 11;
    const ETH_TP_MDIX_CTRL: usize = 14;
    const LINK_MODE_MASKS_NWORDS: usize = 15;

    fn get(fd: &OwnedFd, ifname: &str) -> Result<Self> {
        // The kernel wants to be told the size of the bitmaps, and if that is wrong tells the right one as a
        // negative number.
        let mut ecmd = Self {
            data: vec![0; Self::HEADER],
            nwords: 0,
        };
        ecmd.data[0] = ETHTOOL_GLINKSETTINGS;
        ethtool_ioctl(fd, ifname, &mut ecmd.data)?;
        let nwords = (ecmd.byte(Self::LINK_MODE_MASKS_NWORDS) as i8)
            .checked_neg()
            .filter(|n| *n > 0);
        let Some(n) = nwords.filter(|_| ecmd.data[0] == ETHTOOL_GLINKSETTINGS) else {
            return Err(Errno::EOPNOTSUPP);
        };

        let nwords = n as usize;
        let mut settings = Self {
            data: vec![0; Self::HEADER + nwords * 3],
            nwords,
        };
        settings.data[0] = ETHTOOL_GLINKSETTINGS;
        settings.update_byte(Self::LINK_MODE_MASKS_NWORDS, n as u8, &mut false);
        ethtool_ioctl(fd, ifname, &mut settings.data)?;
        if settings.byte(Self::LINK_MODE_MASKS_NWORDS) != n as u8
            || settings.data[0] != ETHTOOL_GLINKSETTINGS
        {
            return Err(Errno::EOPNOTSUPP);
        }
        Ok(settings)
    }

    fn byte(&self, at: usize) -> u8 {
        self.data[at / 4].to_ne_bytes()[at % 4]
    }

    fn update_byte(&mut self, at: usize, val: u8, updated: &mut bool) {
        let mut word = self.data[at / 4].to_ne_bytes();
        update(&mut word[at % 4], val, updated);
        self.data[at / 4] = u32::from_ne_bytes(word);
    }
}

pub fn ethtool_set_link_settings(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    settings: &LinkSettings,
) -> Result {
    if *settings == LinkSettings::default() {
        return Ok(());
    }
    let LinkSettings {
        mut autonegotiation,
        advertise,
        mut speed,
        mut duplex,
        mut port,
        mdi,
    } = *settings;
    let has_advertise = advertise != [0; N_ADVERTISE];

    // With autonegotiation the speed and so on tell what was negotiated, and cannot be written.
    if speed > 0 || duplex.is_some() || port.is_some() {
        if autonegotiation == Some(true) || has_advertise {
            log_debug!(
                "ethtool: autonegotiation is enabled, ignoring speed, duplex, or port settings."
            );
            (speed, duplex, port) = (0, None, None);
        } else {
            log_debug!("ethtool: setting speed, duplex, or port, disabling autonegotiation.");
            autonegotiation = Some(false);
        }
    }

    let fd = ethtool_connect(ethtool_fd)?;
    let mut s = EthtoolLinkSettings::get(fd, ifname)
        .map_err(|e| log_debug_errno!(e, "ethtool: Cannot get link settings for {ifname}"))?;

    type S = EthtoolLinkSettings;
    let mut changed = false;
    if speed > 0 {
        update(
            &mut s.data[1],
            speed.div_ceil(1_000_000) as u32,
            &mut changed,
        );
    }
    if let Some(duplex) = duplex {
        s.update_byte(S::DUPLEX, duplex as u8, &mut changed);
    }
    if let Some(port) = port {
        s.update_byte(S::PORT, port as u8, &mut changed);
    }
    if let Some(autonegotiation) = autonegotiation {
        s.update_byte(S::AUTONEG, autonegotiation.into(), &mut changed);
    }
    if has_advertise {
        s.update_byte(S::AUTONEG, 1, &mut changed);
        let bitmap = S::HEADER + s.nwords..S::HEADER + s.nwords * 2;
        for (i, word) in s.data[bitmap].iter_mut().enumerate() {
            update(word, advertise.get(i).copied().unwrap_or(0), &mut changed);
        }
    }
    if mdi != Mdi::Invalid {
        if s.byte(S::ETH_TP_MDIX_CTRL) == Mdi::Invalid as u8 {
            log_debug!("ethtool: setting MDI not supported for {ifname}, ignoring.");
        } else {
            s.update_byte(S::ETH_TP_MDIX_CTRL, mdi as u8, &mut changed);
        }
    }
    if !changed {
        return Ok(());
    }

    s.data[0] = ETHTOOL_SLINKSETTINGS;
    ethtool_ioctl(fd, ifname, &mut s.data)
        .map_err(|e| log_debug_errno!(e, "ethtool: Cannot set link settings for {ifname}"))
}

pub fn ethtool_set_channels(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    channels: &NetdevChannels,
) -> Result {
    if *channels == NetdevChannels::default() {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_channels
    let mut ecmd = Settings::<9>::get(fd, ifname, ETHTOOL_GCHANNELS)?;
    ecmd.update_with_max(5, 1, channels.rx);
    ecmd.update_with_max(6, 2, channels.tx);
    ecmd.update_with_max(7, 3, channels.other);
    ecmd.update_with_max(8, 4, channels.combined);
    ecmd.set(fd, ifname, ETHTOOL_SCHANNELS)
}

pub fn ethtool_set_flow_control(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    rx: Option<bool>,
    tx: Option<bool>,
    autoneg: Option<bool>,
) -> Result {
    if rx.is_none() && tx.is_none() && autoneg.is_none() {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_pauseparam
    let mut ecmd = Settings::<4>::get(fd, ifname, ETHTOOL_GPAUSEPARAM)?;
    ecmd.update(2, rx.map(u32::from));
    ecmd.update(3, tx.map(u32::from));
    ecmd.update(1, autoneg.map(u32::from));
    ecmd.set(fd, ifname, ETHTOOL_SPAUSEPARAM)
}

pub fn ethtool_set_nic_coalesce_settings(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    coalesce: &NetdevCoalesceParam,
) -> Result {
    if *coalesce == NetdevCoalesceParam::default() {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_coalesce
    let mut ecmd = Settings::<23>::get(fd, ifname, ETHTOOL_GCOALESCE)?;
    let values = [
        coalesce.rx_coalesce_usecs,
        coalesce.rx_max_coalesced_frames,
        coalesce.rx_coalesce_usecs_irq,
        coalesce.rx_max_coalesced_frames_irq,
        coalesce.tx_coalesce_usecs,
        coalesce.tx_max_coalesced_frames,
        coalesce.tx_coalesce_usecs_irq,
        coalesce.tx_max_coalesced_frames_irq,
        coalesce.stats_block_coalesce_usecs,
        coalesce.use_adaptive_rx_coalesce.map(u32::from),
        coalesce.use_adaptive_tx_coalesce.map(u32::from),
        coalesce.pkt_rate_low,
        coalesce.rx_coalesce_usecs_low,
        coalesce.rx_max_coalesced_frames_low,
        coalesce.tx_coalesce_usecs_low,
        coalesce.tx_max_coalesced_frames_low,
        coalesce.pkt_rate_high,
        coalesce.rx_coalesce_usecs_high,
        coalesce.rx_max_coalesced_frames_high,
        coalesce.tx_coalesce_usecs_high,
        coalesce.tx_max_coalesced_frames_high,
        // This one is in seconds.
        coalesce
            .rate_sample_interval
            .map(|usec| Usec::from(usec).div_ceil(USEC_PER_SEC) as u32),
    ];
    for (i, value) in values.into_iter().enumerate() {
        ecmd.update(1 + i, value);
    }
    ecmd.set(fd, ifname, ETHTOOL_SCOALESCE)
}

/// Energy efficient ethernet. An `advertise` of 0 is not changed.
pub fn ethtool_set_eee_settings(
    ethtool_fd: &mut Option<OwnedFd>,
    ifname: &str,
    enabled: Option<bool>,
    tx_lpi_enabled: Option<bool>,
    tx_lpi_timer_usec: Option<Usec>,
    advertise: u32,
) -> Result {
    if enabled.is_none()
        && tx_lpi_enabled.is_none()
        && tx_lpi_timer_usec.is_none()
        && advertise == 0
    {
        return Ok(());
    }
    let fd = ethtool_connect(ethtool_fd)?;
    // struct ethtool_eee
    let mut ecmd = Settings::<10>::get(fd, ifname, ETHTOOL_GEEE)?;
    let supported = ecmd.ecmd[1];
    if supported == 0 {
        return Ok(());
    }
    ecmd.update(5, enabled.map(u32::from));
    ecmd.update(6, tx_lpi_enabled.map(u32::from));
    // In milliseconds.
    ecmd.update(
        7,
        tx_lpi_timer_usec.map(|t| t.div_ceil(USEC_PER_MSEC).try_into().unwrap_or(u32::MAX)),
    );
    ecmd.update(2, (advertise != 0).then_some(advertise & supported));
    ecmd.set(fd, ifname, ETHTOOL_SEEE)
}

pub fn config_parse_duplex(c: &ParseContext<'_>, data: &mut Option<Duplex>) -> Result<bool> {
    config_parse_enum(c, data, |s| Duplex::from_string(s).map(Some))
}

pub fn config_parse_port(c: &ParseContext<'_>, data: &mut Option<NetDevPort>) -> Result<bool> {
    config_parse_enum(c, data, |s| NetDevPort::from_string(s).map(Some))
}

/// Adds to what is there, or resets it if it is empty.
pub fn config_parse_advertise(c: &ParseContext<'_>, advertise: &mut Advertise) -> Result<bool> {
    if c.rvalue.is_empty() {
        *advertise = [0; N_ADVERTISE];
        return Ok(true);
    }
    let mut p = Some(c.rvalue);
    loop {
        let w = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(w)) => w,
            Ok(None) => return Ok(true),
            Err(e) => {
                sd_basic::conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to split advertise modes '{}', ignoring assignment",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        match ethtool_link_mode_bit_from_string(&w) {
            Some(mode) => advertise[mode / 32] |= 1 << (mode % 32),
            None => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse advertise mode, ignoring: {w}"
                );
            }
        }
    }
}

pub fn config_parse_mdi(c: &ParseContext<'_>, mdi: &mut Mdi) -> Result<bool> {
    *mdi = match c.rvalue {
        "" => Mdi::Invalid,
        "mdi" | "straight" => Mdi::Mdi,
        "mdi-x" | "mdix" | "crossover" => Mdi::MdiX,
        "auto" => Mdi::Auto,
        _ => {
            conf_log!(
                c,
                LOG_WARNING,
                "Failed to parse {}= setting, ignoring assignment: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    Ok(true)
}

pub fn config_parse_ring_buffer_or_channel(c: &ParseContext<'_>, dst: &mut U32Opt) -> Result<bool> {
    *dst = match c.rvalue {
        "" => None,
        "max" => Some(0),
        s => match safe_atou(s) {
            Ok(0) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid {}= value, ignoring: {}",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
            Ok(k) => Some(k),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {}=, ignoring: {}",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
        },
    };
    Ok(true)
}

/// Adds to what is there, or resets it if it is empty.
pub fn config_parse_wol(c: &ParseContext<'_>, opts: &mut Option<u32>) -> Result<bool> {
    match c.rvalue {
        "" => {
            *opts = None;
            return Ok(true);
        }
        "off" => {
            *opts = Some(0);
            return Ok(true);
        }
        _ => {}
    }

    let mut new_opts = 0;
    let mut p = Some(c.rvalue);
    loop {
        let w = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(w)) => w,
            Ok(None) => break,
            Err(e) => {
                sd_basic::conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to split wake-on-lan modes '{}', ignoring assignment",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        match WOL_OPTIONS.iter().find(|o| o.1 == w) {
            Some(option) => new_opts |= option.0,
            None => conf_log!(c, LOG_WARNING, "Unknown wake-on-lan mode '{w}', ignoring."),
        }
    }
    *opts = Some(opts.unwrap_or(0) | new_opts);
    Ok(true)
}

pub fn config_parse_coalesce_u32(c: &ParseContext<'_>, dst: &mut Option<u32>) -> Result<bool> {
    *dst = if c.rvalue.is_empty() {
        None
    } else {
        match safe_atou(c.rvalue) {
            Ok(k) => Some(k),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {}=, ignoring: {}",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
        }
    };
    Ok(true)
}

pub fn config_parse_coalesce_sec(c: &ParseContext<'_>, dst: &mut Option<u32>) -> Result<bool> {
    if c.rvalue.is_empty() {
        *dst = None;
        return Ok(true);
    }
    let usec = match parse_sec(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse coalesce setting value, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let Ok(usec) = u32::try_from(usec) else {
        conf_log!(
            c,
            LOG_WARNING,
            "Too large {}= value, ignoring: {}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    };
    if usec == 0
        && matches!(
            c.lvalue,
            "StatisticsBlockCoalesceSec" | "CoalescePacketRateSampleIntervalSec"
        )
    {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid {}= value, ignoring: {}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    *dst = Some(usec);
    Ok(true)
}
