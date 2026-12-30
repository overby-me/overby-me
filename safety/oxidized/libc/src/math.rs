//! From the crate `libm`, which is a translation of musl's. Rust calls most of these for the methods of `f64` and `f32`.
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
    acos(x: f64) -> f64;
    acosh(x: f64) -> f64;
    asin(x: f64) -> f64;
    asinh(x: f64) -> f64;
    atan(x: f64) -> f64;
    atanh(x: f64) -> f64;
    cbrt(x: f64) -> f64;
    ceil(x: f64) -> f64;
    cos(x: f64) -> f64;
    cosh(x: f64) -> f64;
    erf(x: f64) -> f64;
    erfc(x: f64) -> f64;
    exp(x: f64) -> f64;
    exp2(x: f64) -> f64;
    exp10(x: f64) -> f64;
    expm1(x: f64) -> f64;
    fabs(x: f64) -> f64;
    floor(x: f64) -> f64;
    log(x: f64) -> f64;
    log10(x: f64) -> f64;
    log1p(x: f64) -> f64;
    log2(x: f64) -> f64;
    rint(x: f64) -> f64;
    round(x: f64) -> f64;
    roundeven(x: f64) -> f64;
    sin(x: f64) -> f64;
    sinh(x: f64) -> f64;
    sqrt(x: f64) -> f64;
    tan(x: f64) -> f64;
    tanh(x: f64) -> f64;
    tgamma(x: f64) -> f64;
    trunc(x: f64) -> f64;
    atan2(x: f64, y: f64) -> f64;
    copysign(x: f64, y: f64) -> f64;
    fdim(x: f64, y: f64) -> f64;
    fmod(x: f64, y: f64) -> f64;
    hypot(x: f64, y: f64) -> f64;
    pow(x: f64, y: f64) -> f64;
    remainder(x: f64, y: f64) -> f64;
    fma(x: f64, y: f64, z: f64) -> f64;
    ldexp(x: f64, n: c_int) -> f64;
    scalbn(x: f64, n: c_int) -> f64;
    acosf(x: f32) -> f32;
    acoshf(x: f32) -> f32;
    asinf(x: f32) -> f32;
    asinhf(x: f32) -> f32;
    atanf(x: f32) -> f32;
    atanhf(x: f32) -> f32;
    cbrtf(x: f32) -> f32;
    ceilf(x: f32) -> f32;
    cosf(x: f32) -> f32;
    coshf(x: f32) -> f32;
    erff(x: f32) -> f32;
    erfcf(x: f32) -> f32;
    expf(x: f32) -> f32;
    exp2f(x: f32) -> f32;
    exp10f(x: f32) -> f32;
    expm1f(x: f32) -> f32;
    fabsf(x: f32) -> f32;
    floorf(x: f32) -> f32;
    logf(x: f32) -> f32;
    log10f(x: f32) -> f32;
    log1pf(x: f32) -> f32;
    log2f(x: f32) -> f32;
    rintf(x: f32) -> f32;
    roundf(x: f32) -> f32;
    roundevenf(x: f32) -> f32;
    sinf(x: f32) -> f32;
    sinhf(x: f32) -> f32;
    sqrtf(x: f32) -> f32;
    tanf(x: f32) -> f32;
    tanhf(x: f32) -> f32;
    tgammaf(x: f32) -> f32;
    truncf(x: f32) -> f32;
    atan2f(x: f32, y: f32) -> f32;
    copysignf(x: f32, y: f32) -> f32;
    fdimf(x: f32, y: f32) -> f32;
    fmodf(x: f32, y: f32) -> f32;
    hypotf(x: f32, y: f32) -> f32;
    powf(x: f32, y: f32) -> f32;
    remainderf(x: f32, y: f32) -> f32;
    fmaf(x: f32, y: f32, z: f32) -> f32;
    ldexpf(x: f32, n: c_int) -> f32;
    scalbnf(x: f32, n: c_int) -> f32;
}

/// As in glibc 0 is more than -0, and only a quiet NaN gives way to a number.
macro_rules! extreme {
    ($($name:ident $real:ident $t:ty;)*) => {$(
        #[no_mangle]
        pub extern "C" fn $name(x: $t, y: $t) -> $t {
            let quiet = 1 << (<$t>::MANTISSA_DIGITS - 2);
            if [x, y].iter().any(|v| v.is_nan() && v.to_bits() & quiet == 0) {
                return x + y;
            }
            libm::$real(x, y)
        }
    )*};
}

extreme! {
    fmax fmaximum_num f64;
    fmin fminimum_num f64;
    fmaxf fmaximum_numf f32;
    fminf fminimum_numf f32;
}

#[no_mangle]
pub unsafe extern "C" fn lgamma_r(x: f64, sign: *mut c_int) -> f64 {
    let (v, s) = libm::lgamma_r(x);
    *sign = s;
    v
}

#[no_mangle]
pub unsafe extern "C" fn lgammaf_r(x: f32, sign: *mut c_int) -> f32 {
    let (v, s) = libm::lgammaf_r(x);
    *sign = s;
    v
}
