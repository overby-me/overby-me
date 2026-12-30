//! By default libcrypto judges certificates, and our own code for that is not even in the programs.

#[test]
fn our_judgement_is_only_there_with_the_option() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_systemd-journal-upload")).unwrap();
    let has = |text: &str| program.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(has("SSL certificate OpenSSL verify result: "));
    // What X509_verify_cert_error_string() says about 53, and ours
    let ours = has("unsupported or invalid name syntax");
    assert_eq!(ours, cfg!(crypto_in_rust));
}
