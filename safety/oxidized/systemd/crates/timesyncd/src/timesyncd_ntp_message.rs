//! `src/timesync/timesyncd-ntp-message.h`: the packets of NTP version 4, RFC 5905.

use sd_basic::time::{USEC_PER_SEC, Usec};

pub const NTP_LEAP_PLUSSEC: u8 = 1;
pub const NTP_LEAP_MINUSSEC: u8 = 2;
pub const NTP_LEAP_NOTINSYNC: u8 = 3;
pub const NTP_MODE_CLIENT: u8 = 3;
pub const NTP_MODE_SERVER: u8 = 4;

pub const OFFSET_1900_1970: u64 = 2_208_988_800;

/// Seconds since 1900, and fractions of one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NtpTs {
    pub sec: u32,
    pub frac: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NtpTsShort {
    pub sec: u16,
    pub frac: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NtpMsg {
    /// Leap second indicator, version and mode.
    pub field: u8,
    pub stratum: u8,
    pub poll: i8,
    pub precision: i8,
    pub root_delay: NtpTsShort,
    pub root_dispersion: NtpTsShort,
    pub refid: [u8; 4],
    pub reference_time: NtpTs,
    pub origin_time: NtpTs,
    pub recv_time: NtpTs,
    pub trans_time: NtpTs,
}

pub const NTP_MSG_SIZE: usize = 48;

pub const fn ntp_field(leap: u8, version: u8, mode: u8) -> u8 {
    leap << 6 | version << 3 | mode
}

impl NtpTs {
    fn from_bytes(b: [u8; 8]) -> Self {
        let [s0, s1, s2, s3, f0, f1, f2, f3] = b;
        Self {
            sec: u32::from_be_bytes([s0, s1, s2, s3]),
            frac: u32::from_be_bytes([f0, f1, f2, f3]),
        }
    }

    fn to_bytes(self) -> [u8; 8] {
        (u64::from(self.sec) << 32 | u64::from(self.frac)).to_be_bytes()
    }

    pub fn from_ne_bytes(b: [u8; 8]) -> Self {
        Self::from_bytes(b)
    }

    pub fn to_d(self) -> f64 {
        f64::from(self.sec) + f64::from(self.frac) / f64::from(u32::MAX)
    }

    pub fn to_usec(self) -> Usec {
        // The one of a message that never came is before 1970.
        let sec = u64::from(self.sec).wrapping_sub(OFFSET_1900_1970);
        sec.wrapping_mul(USEC_PER_SEC)
            .wrapping_add((u64::from(self.frac) * USEC_PER_SEC) >> 32)
    }
}

impl NtpTsShort {
    fn from_bytes(b: [u8; 4]) -> Self {
        let [s0, s1, f0, f1] = b;
        Self {
            sec: u16::from_be_bytes([s0, s1]),
            frac: u16::from_be_bytes([f0, f1]),
        }
    }

    fn to_bytes(self) -> [u8; 4] {
        (u32::from(self.sec) << 16 | u32::from(self.frac)).to_be_bytes()
    }

    pub fn to_d(self) -> f64 {
        f64::from(self.sec) + f64::from(self.frac) / 65536.0
    }

    pub fn to_usec(self) -> Usec {
        u64::from(self.sec) * USEC_PER_SEC + ((u64::from(self.frac) * USEC_PER_SEC) >> 16)
    }
}

impl NtpMsg {
    pub fn leap(&self) -> u8 {
        self.field >> 6
    }

    pub fn version(&self) -> u8 {
        self.field >> 3 & 7
    }

    pub fn mode(&self) -> u8 {
        self.field & 7
    }

    pub fn from_bytes(b: &[u8; NTP_MSG_SIZE]) -> Self {
        fn at<const N: usize>(b: &[u8; NTP_MSG_SIZE], offset: usize) -> [u8; N] {
            std::array::from_fn(|i| b[offset + i])
        }
        Self {
            field: b[0],
            stratum: b[1],
            poll: b[2] as i8,
            precision: b[3] as i8,
            root_delay: NtpTsShort::from_bytes(at(b, 4)),
            root_dispersion: NtpTsShort::from_bytes(at(b, 8)),
            refid: at(b, 12),
            reference_time: NtpTs::from_bytes(at(b, 16)),
            origin_time: NtpTs::from_bytes(at(b, 24)),
            recv_time: NtpTs::from_bytes(at(b, 32)),
            trans_time: NtpTs::from_bytes(at(b, 40)),
        }
    }

    pub fn to_bytes(self) -> [u8; NTP_MSG_SIZE] {
        let mut b = [0; NTP_MSG_SIZE];
        b[..4].copy_from_slice(&[
            self.field,
            self.stratum,
            self.poll as u8,
            self.precision as u8,
        ]);
        b[4..8].copy_from_slice(&self.root_delay.to_bytes());
        b[8..12].copy_from_slice(&self.root_dispersion.to_bytes());
        b[12..16].copy_from_slice(&self.refid);
        for (i, ts) in [
            self.reference_time,
            self.origin_time,
            self.recv_time,
            self.trans_time,
        ]
        .into_iter()
        .enumerate()
        {
            b[16 + 8 * i..24 + 8 * i].copy_from_slice(&ts.to_bytes());
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let b: [u8; NTP_MSG_SIZE] = std::array::from_fn(|i| i as u8 * 5 + 1);
        let m = NtpMsg::from_bytes(&b);
        assert_eq!(m.to_bytes(), b);
        assert_eq!(
            (m.refid, m.trans_time.sec),
            ([61, 66, 71, 76], u32::from_be_bytes([201, 206, 211, 216]))
        );
    }

    #[test]
    fn field() {
        let m = NtpMsg {
            field: ntp_field(3, 4, NTP_MODE_SERVER),
            ..Default::default()
        };
        assert_eq!((m.leap(), m.version(), m.mode()), (3, 4, 4));
    }

    #[test]
    fn timestamps() {
        let ts = NtpTs {
            sec: 2_208_988_800 + 5,
            frac: 1 << 31,
        };
        assert_eq!(ts.to_usec(), 5_500_000);
        assert_eq!(
            NtpTsShort {
                sec: 1,
                frac: 1 << 14
            }
            .to_usec(),
            1_250_000
        );
        assert_eq!(
            NtpTsShort {
                sec: 1,
                frac: 1 << 14
            }
            .to_d(),
            1.25
        );
    }
}
