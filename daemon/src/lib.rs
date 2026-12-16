//! Shared by the daemon and the `studio-effects` client that controls it.

/// Define a function whose body is compiled twice, for AVX2 and for baseline
/// x86-64, with the copy chosen at run time.
///
/// The package is built for baseline x86-64, as Arch packages are, so the
/// compiler may assume nothing past SSE2. Compiling the hot loops twice keeps
/// compatibility with pre-2013 CPUs while using 256-bit lanes everywhere else.
///
/// The body must only call `#[inline(always)]` code. Anything the compiler
/// declines to inline is compiled once, for the baseline, and the AVX2 copy
/// just calls it.
macro_rules! dispatch {
    ($(#[$meta:meta])* $vis:vis fn $name:ident($($arg:ident: $ty:ty),* $(,)?) => $body:expr;) => {
        $(#[$meta])*
        $vis fn $name($($arg: $ty),*) {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn avx2($($arg: $ty),*) {
                    $body
                }
                if crate::avx2_allowed() {
                    // SAFETY: the CPU has just said it has AVX2.
                    return unsafe { avx2($($arg),*) };
                }
            }
            $body
        }
    };
}

#[cfg(test)]
thread_local! {
    /// Set by a test to run the baseline copies on a machine that has AVX2,
    /// which would otherwise never execute them. Per thread, so it cannot leak
    /// into the tests running beside it.
    pub(crate) static BASELINE_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn avx2_allowed() -> bool {
    #[cfg(test)]
    if BASELINE_ONLY.with(|b| b.get()) {
        return false;
    }
    std::arch::is_x86_feature_detected!("avx2")
}

pub mod background;
pub mod camera;
pub mod control;
pub mod device;
pub mod fill;
pub mod framing;
pub mod mask;
pub mod nv12;
pub mod preview;
pub mod segmenter;
pub mod state;
