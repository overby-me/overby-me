//! `src/udev/net/test-link.c`, and upstream's files for the fuzzer. What follows these is not tested upstream.

use std::io::Write;

use sd_basic::tmpfile_util::tempfn_random;

use super::*;

/// A file that is removed again.
struct TempFile(String);

impl TempFile {
    fn new(contents: impl AsRef<[u8]>) -> Self {
        let path = tempfn_random("/tmp/test-link-config", None).unwrap();
        std::fs::File::create_new(&path)
            .unwrap()
            .write_all(contents.as_ref())
            .unwrap();
        Self(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn load(contents: impl AsRef<[u8]>) -> Option<Rc<LinkConfig>> {
    let mut ctx = LinkConfigContext::default();
    let _ = link_load_one(&mut ctx, &TempFile::new(contents).0);
    ctx.configs.pop()
}

#[test]
fn link_config_load_reload() {
    let mut ctx = LinkConfigContext::default();
    let file = TempFile::new("[Match]\nOriginalName=*\n\n[Link]\nMTUBytes=1500\n");
    link_load_one(&mut ctx, &file.0).unwrap();
    assert_eq!(ctx.configs.len(), 1);
    assert_eq!(
        (ctx.configs[0].filename.as_str(), ctx.configs[0].mtu),
        (file.0.as_str(), 1500)
    );

    link_config_load(&mut ctx).unwrap();
    assert!(ctx.configs.iter().all(|c| c.filename != file.0));
    assert!(!link_config_should_reload(&ctx));

    // A file that is not in the directories was not there when they were read.
    link_load_one(&mut ctx, &file.0).unwrap();
    assert!(link_config_should_reload(&ctx));
}

#[test]
fn tables() {
    for p in MacAddressPolicy::ALL {
        assert_eq!(MacAddressPolicy::from_string(p.as_str()), Some(*p));
    }
    for p in IrqAffinityPolicy::ALL {
        assert_eq!(IrqAffinityPolicy::from_string(p.as_str()), Some(*p));
    }
    assert_eq!(MacAddressPolicy::from_string("nonsense"), None);
}

#[test]
fn files_that_do_not_apply() {
    assert!(load("").is_none());
    assert!(load("[Link]\nName=foo\n").is_none());
    assert!(load("[Match]\nOriginalName=*\nArchitecture=!native\n").is_none());
    assert!(load("[Match]\nOriginalName=*\nArchitecture=native\n").is_some());
    assert!(load("[Match\nOriginalName=*\n").is_none());
    let mut ctx = LinkConfigContext::default();
    assert_eq!(
        link_load_one(&mut ctx, "/nonexistent/foo.link"),
        Err(Errno::ENOENT)
    );
}

/// Upstream's test/fuzz/fuzz-link-parser. Only the last one applies to this system.
#[test]
fn fuzzer_input() {
    let files: [&[u8]; 6] = [
        include_bytes!("fuzz-link-parser/99-default.link"),
        include_bytes!("fuzz-link-parser/advertise-segv.link"),
        include_bytes!("fuzz-link-parser/condition-memleak.link"),
        include_bytes!("fuzz-link-parser/oss-fuzz-13878"),
        include_bytes!("fuzz-link-parser/oss-fuzz-13882"),
        include_bytes!("fuzz-link-parser/oss-fuzz-438513119"),
    ];
    let applies: Vec<bool> = files.iter().map(|f| load(f).is_some()).collect();
    assert_eq!(applies, [false, false, false, false, false, true]);
}

#[test]
fn settings() {
    let c = load(
        "[Match]\nOriginalName=eth*\n\
         [Link]\nNamePolicy=keep path bogus path\nAlternativeNamesPolicy=kernel mac\nTransmitQueueLength=4294967295\n\
         TransmitQueues=16384\nReceiveQueues=16385\nIRQAffinityNUMA=local\nReceivePacketSteeringCPUMask=disable\n\
         MACAddressPolicy=random\nAlias=\u{e6}\nWakeOnLan=magic\nWakeOnLanPassword=01:02:03:04:05:06\n\
         GenericReceiveOffload=no\n[EnergyEfficientEthernet]\nEnable=yes\n",
    )
    .unwrap();
    assert_eq!(c.name_policy, [NamePolicy::Keep, NamePolicy::Path]);
    assert_eq!(c.alternative_names_policy, [NamePolicy::Mac]);
    assert_eq!((c.txqueuelen, c.txqueues, c.rxqueues), (None, 16384, 0));
    assert_eq!(c.irq_affinity_numa, IrqAffinityNuma::Local);
    assert!(c.rps_cpu_mask.is_set());
    assert_eq!(cpu_set_to_mask_string(&c.rps_cpu_mask), "0");
    assert_eq!(c.mac_address_policy, MacAddressPolicy::Random);
    assert_eq!(c.alias, None);
    assert_eq!(c.wol, Some(1 << 5 | WAKE_MAGICSECURE));
    assert_eq!(
        c.wol_password.as_deref(),
        Some([1, 2, 3, 4, 5, 6].as_slice())
    );
    assert_eq!(c.features[NetDevFeature::Gro as usize], Some(false));
    assert_eq!(c.features.iter().flatten().count(), 1);
    assert_eq!(c.eee_enabled, Some(true));
}

#[test]
fn properties() {
    let c = load(
        "[Match]\nOriginalName=*\n\
         [Link]\nProperty=A=1 \"B=2 3\" A=%% nonsense DEVNAME=x C=%Z\nProperty=D=\\x41\n\
         ImportProperty=A 1x\nUnsetProperty=B IFINDEX\nUnsetProperty=\nUnsetProperty=C\n",
    )
    .unwrap();
    assert_eq!(c.properties, ["A=%", "B=2 3", "D=A"]);
    assert_eq!(c.import_properties, ["A"]);
    assert_eq!(c.unset_properties, ["C"]);
}

/// The example in upstream's comment.
#[test]
fn equidist() {
    assert_eq!(
        equidist_permute(&[0, 1, 2, 3, 4, 5, 6, 7]),
        [0, 4, 2, 6, 1, 5, 3, 7]
    );
    assert_eq!(equidist_permute(&[0, 1, 2, 3]), [0, 2, 1, 3]);
    assert_eq!(equidist_permute(&[0, 1, 2, 3, 4]), [0, 3, 2, 4, 1]);
    assert_eq!(equidist_permute(&[7]), [7]);
    assert!(equidist_permute::<u32>(&[]).is_empty());
}

#[test]
fn spread() {
    // Two L3 caches with four cores of two threads each.
    let topology: Vec<CpuTopology> = (0..16)
        .map(|cpu| CpuTopology {
            cpu,
            package_id: 0,
            die_id: (cpu % 8 / 4) as usize,
            core_id: cpu % 8,
            is_first_thread: cpu < 8,
        })
        .collect();
    assert_eq!(select_spread_cpus(&topology, 3), Ok(vec![0, 4, 2]));
    let all = [0, 4, 2, 6, 1, 5, 3, 7];
    assert_eq!(select_spread_cpus(&topology, 8).as_deref(), Ok(&all[..]));
    // The second threads are not used, even if there are more interrupts than cores.
    assert_eq!(
        select_spread_cpus(&topology, 18),
        Ok([&all[..], &all, &all[..2]].concat())
    );
    assert_eq!(select_spread_cpus(&topology[8..], 1), Err(Errno::ENOENT));

    // Of different size.
    let uneven = [&topology[..4], &topology[4..5]].concat();
    assert_eq!(select_spread_cpus(&uneven, 6), Ok(vec![0, 4, 2, 1, 3, 0]));

    assert_eq!(cpu_mask(0), "1");
    assert_eq!(cpu_mask(33), "2,00000000");
}
