//! `src/shared/bond-util.c`. All of these are numbered as by the kernel.

use sd_basic::string_table;

/// How many targets the kernel supports for a bond.
pub const NETDEV_BOND_ARP_TARGETS_MAX: usize = 16;

string_table! {
    pub enum BondMode {
        BalanceRr = "balance-rr",
        ActiveBackup = "active-backup",
        BalanceXor = "balance-xor",
        Broadcast = "broadcast",
        Ieee8023Ad = "802.3ad",
        BalanceTlb = "balance-tlb",
        BalanceAlb = "balance-alb",
    }
}

string_table! {
    pub enum BondXmitHashPolicy {
        Layer2 = "layer2",
        Layer34 = "layer3+4",
        Layer23 = "layer2+3",
        Encap23 = "encap2+3",
        Encap34 = "encap3+4",
    }
}

string_table! {
    pub enum BondLacpRate {
        Slow = "slow",
        Fast = "fast",
    }
}

string_table! {
    pub enum BondAdSelect {
        Stable = "stable",
        Bandwidth = "bandwidth",
        Count = "count",
    }
}

string_table! {
    pub enum BondFailOverMac {
        None = "none",
        Active = "active",
        Follow = "follow",
    }
}

string_table! {
    pub enum BondArpValidate {
        None = "none",
        Active = "active",
        Backup = "backup",
        All = "all",
    }
}

string_table! {
    pub enum BondArpAllTargets {
        Any = "any",
        All = "all",
    }
}

string_table! {
    pub enum BondPrimaryReselect {
        Always = "always",
        Better = "better",
        Failure = "failure",
    }
}
