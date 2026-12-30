use super::*;

#[test]
fn module_that_is_not_installed() {
    assert!(matches!(
        open("nobody-has-it", ""),
        Err(OpenError::NoModule)
    ));
}
