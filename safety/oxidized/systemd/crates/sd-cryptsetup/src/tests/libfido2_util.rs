use super::*;

#[test]
fn algorithms() {
    for alg in [COSE_ES256, COSE_RS256, COSE_EDDSA] {
        assert_eq!(
            parse_fido2_algorithm(fido2_algorithm_to_string(alg)),
            Ok(alg)
        );
    }
    assert_eq!(parse_fido2_algorithm("ES256"), Err(Errno::EINVAL));
    assert_eq!(parse_fido2_algorithm(""), Err(Errno::EINVAL));
}
