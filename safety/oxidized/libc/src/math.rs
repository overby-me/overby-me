//! From the crate `libm`, which is a translation of musl's.
use core::ffi::c_int;

macro_rules! math {
    ($($name:ident($($a:ident: $t:ty),*) -> $r:ty;)*) => {$(
        #[no_mangle]
        pub extern "C" fn $name($($a: $t),*) -> $r {
            libm::$name($($a),*)
        }
    )*};
}

math! {
    pow(x: f64, y: f64) -> f64;
    ldexp(x: f64, n: c_int) -> f64;
    exp(x: f64) -> f64;
    exp2(x: f64) -> f64;
    log(x: f64) -> f64;
    log2(x: f64) -> f64;
    log10(x: f64) -> f64;
    sqrt(x: f64) -> f64;
    fabs(x: f64) -> f64;
    floor(x: f64) -> f64;
    ceil(x: f64) -> f64;
    round(x: f64) -> f64;
    trunc(x: f64) -> f64;
    fmod(x: f64, y: f64) -> f64;
    sin(x: f64) -> f64;
    cos(x: f64) -> f64;
    tan(x: f64) -> f64;
    atan2(y: f64, x: f64) -> f64;
}
