use std::ptr::{null, null_mut};

use super::*;

#[test]
fn text_of_a_token() {
    let cd = PluginContext::new([(3, "{}".to_owned()), (4, "a\0b".to_owned())].into_iter());
    let mut json = null();
    // SAFETY: the context and the place for the result are valid, here and below.
    assert_eq!(
        unsafe { crypt_token_json_get(&raw const cd, 3, &raw mut json) },
        3
    );
    // SAFETY: the function succeeded.
    assert_eq!(unsafe { CStr::from_ptr(json) }, c"{}");
    for token in [0, 4, -1] {
        // SAFETY: as above.
        let r = unsafe { crypt_token_json_get(&raw const cd, token, &raw mut json) };
        assert_eq!(r, -libc::EINVAL);
    }
    // SAFETY: as above, and NULL is allowed.
    assert_eq!(
        unsafe { crypt_token_json_get(&raw const cd, 3, null_mut()) },
        -libc::EINVAL
    );
    // SAFETY: as above.
    assert_eq!(
        unsafe { crypt_token_json_get(null(), 3, &raw mut json) },
        -libc::EINVAL
    );
}

#[test]
fn messages() {
    // SAFETY: the format takes one string and one number, and the context is not looked at.
    unsafe {
        crypt_logf(
            null(),
            2,
            c"a message of %s, %d\n".as_ptr(),
            c"a plugin".as_ptr(),
            7 as c_int,
        )
    };
    // SAFETY: NULL is allowed.
    unsafe { crypt_log(null(), 2, null()) };
}
