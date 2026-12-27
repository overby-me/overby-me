//! test-dns-server.c

use DnsServerFeatureLevel::{Do, Edns0};

use super::*;

/// With DNSSEC and without DNS-over-TLS the best level is DO.
fn server_env() -> (Manager, Rc<DnsServer>) {
    let mut m = Manager::new_for_test();
    m.dnssec_mode = Some(DnssecMode::AllowDowngrade);
    let s = dns_server_new(
        &mut m,
        DnsServerType::System,
        None,
        None,
        [192, 0, 2, 1].into(),
        53,
        0,
        None,
        ResolveConfigSource::Dbus,
    )
    .unwrap();
    assert!(s.verified_usec.get() > 0);
    (m, s)
}

/// As many packets as it takes to degrade the server.
fn lose_packets(m: &mut Manager, s: &Rc<DnsServer>, level: DnsServerFeatureLevel) {
    for _ in 0..DNS_SERVER_FEATURE_RETRY_ATTEMPTS {
        dns_server_packet_lost(m, s, IPPROTO_UDP, level);
    }
}

#[test]
fn dns_server_grace_period_counts_from_feature_level_change() {
    let (mut m, s) = server_env();
    let m = &mut m;

    // Packet loss degrades the level before any reply arrived, restarting the grace period.
    assert_eq!(dns_server_possible_feature_level(m, &s), Do);
    let now = m.now(CLOCK_BOOTTIME);
    lose_packets(m, &s, Do);
    assert_eq!(dns_server_possible_feature_level(m, &s), Edns0);
    assert_eq!(s.verified_feature_level.get(), None);
    assert!(s.verified_usec.get() >= now);

    // Verifying a new level restarts it too.
    s.verified_usec.set(now - 1);
    dns_server_packet_received(m, &s, IPPROTO_UDP, Edns0, 512);
    assert_eq!(s.verified_feature_level.get(), Some(Edns0));
    assert!(s.verified_usec.get() >= now);

    // A further reply at the same level must not restart it. The clock is monotonic, so a restart could not yield this value.
    s.verified_usec.set(now - 1);
    dns_server_packet_received(m, &s, IPPROTO_UDP, Edns0, 512);
    assert_eq!(s.verified_usec.get(), now - 1);
    assert_eq!(dns_server_possible_feature_level(m, &s), Edns0);

    // Once it elapsed, the full feature set is retried and the grace period doubles. It is shrunk here, since the clock may be
    // below five minutes on a machine that has just started.
    s.features_grace_period_usec.set(1);
    s.verified_usec.set(now - 1);
    assert_eq!(dns_server_possible_feature_level(m, &s), Do);
    assert_eq!(s.features_grace_period_usec.get(), 2);

    // A failed retry restarts it again on the way down, even though the verified level doesn't change.
    s.verified_usec.set(now - 1);
    lose_packets(m, &s, Do);
    assert_eq!(dns_server_possible_feature_level(m, &s), Edns0);
    assert_eq!(s.verified_feature_level.get(), Some(Edns0));
    assert!(s.verified_usec.get() >= now);

    dns_server_unlink(m, &s);
}

#[test]
fn dns_server_grace_period_restarts_on_rcode_downgrade() {
    let (mut m, s) = server_env();
    let m = &mut m;

    // Verify DO, like a server that has been responding fine so far.
    assert_eq!(dns_server_possible_feature_level(m, &s), Do);
    dns_server_packet_received(m, &s, IPPROTO_UDP, Do, 512);
    assert_eq!(s.verified_feature_level.get(), Some(Do));
    let now = m.now(CLOCK_BOOTTIME);

    // A SERVFAIL that a retry at a lower level made go away sets the server to that level directly, which must restart the grace
    // period just like a downgrade by loss does.
    s.verified_usec.set(now - 1);
    dns_server_packet_rcode_downgrade(m, &s, Edns0);
    assert_eq!(s.possible_feature_level.get(), Edns0);
    assert_eq!(s.verified_feature_level.get(), Some(Edns0));
    assert!(s.verified_usec.get() >= now);

    dns_server_unlink(m, &s);
}

/// Without DNSSEC all the way down to TCP, and up again if that doesn't work either.
#[test]
fn degrade_and_retry() {
    use DnsServerFeatureLevel::{Tcp, Udp};

    let (mut m, s) = server_env();
    let m = &mut m;
    m.dnssec_mode = Some(DnssecMode::No);
    for level in [Edns0, Udp] {
        assert_eq!(dns_server_possible_feature_level(m, &s), level);
        lose_packets(m, &s, level);
    }
    assert_eq!(dns_server_possible_feature_level(m, &s), Tcp);
    for _ in 0..DNS_SERVER_FEATURE_RETRY_ATTEMPTS {
        dns_server_packet_lost(m, &s, IPPROTO_TCP, Tcp);
    }
    assert_eq!(dns_server_possible_feature_level(m, &s), Udp);

    // Strict DNSSEC stays with DO, whatever happens.
    dns_server_reset_features(m, &s);
    m.dnssec_mode = Some(DnssecMode::Yes);
    assert_eq!(dns_server_possible_feature_level(m, &s), Do);
    lose_packets(m, &s, Do);
    dns_server_packet_bad_opt(m, &s, Do);
    dns_server_packet_rrsig_missing(m, &s, Do);
    assert_eq!(dns_server_possible_feature_level(m, &s), Do);
    assert!(dns_server_dnssec_supported(m, &s));
    m.dnssec_mode = Some(DnssecMode::AllowDowngrade);
    assert!(!dns_server_dnssec_supported(m, &s));
    assert_eq!(dns_server_possible_feature_level(m, &s), Udp);

    dns_server_unlink(m, &s);
}

#[test]
fn dump() {
    let (mut m, s) = server_env();
    let m = &mut m;
    dns_server_packet_received(m, &s, IPPROTO_UDP, Edns0, 1400);
    let mut f = Vec::new();
    dns_server_dump(m, &s, &mut f);
    assert_eq!(
        String::from_utf8(f).unwrap(),
        "[Server 192.0.2.1:53 type=system]\n\
         \tVerified feature level: UDP+EDNS0\n\
         \tPossible feature level: TLS+EDNS0+DO\n\
         \tDNSSEC Mode: allow-downgrade\n\
         \tCan do DNSSEC: yes\n\
         \tMaximum UDP fragment size received: 1400\n\
         \tFailed UDP attempts: 0\n\
         \tFailed TCP attempts: 0\n\
         \tSeen truncated packet: no\n\
         \tSeen OPT RR getting lost: no\n\
         \tSeen RRSIG RR missing: no\n\
         \tSeen invalid packet: no\n\
         \tServer dropped DO flag: no\n"
    );
    dns_server_unlink(m, &s);
}
