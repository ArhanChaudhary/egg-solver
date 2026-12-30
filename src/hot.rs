//! Fixed placement of the hot loops in the binary.
//!
//! On Zen 5 the speed of a hot loop can depend on where its function starts
//! within a 64-byte line, by as much as most kernel changes are worth.
//! Functions are 16-byte aligned, so it can start at offset 0, 16, 32 or 48,
//! and the linker places them one after another: a change anywhere in the
//! binary would move them. So each hot function has a section of its own,
//! which `hot_section!` aligns to 64 bytes and starts with a pad: the
//! function starts at the pad's offset in every build.
//!
//! A change to the hot code can change the best pad: measure all four again
//! with the build variables `EGG_SOLVER_STREAM_PAD` and
//! `EGG_SOLVER_SHARE_PAD` (0, 16, 32 or 48), and use the same pads on both
//! sides of an A/B.

/// Offset of `bench::stream_thread` (the stream loop, with `run_lanes`
/// inlined) in its 64-byte line.
pub const STREAM_PAD: usize = {
    let pad = pad(crate::env::build_var(
        option_env!("EGG_SOLVER_STREAM_PAD"),
        option_env!("CUBEOPT_STREAM_PAD"),
    ));
    // (A compile-time check: a build with another value fails.)
    assert!(is_pad(pad), "EGG_SOLVER_STREAM_PAD is 0, 16, 32 or 48");
    pad
};

/// Offset of the share mode's round loop (`share::Worker::rounds`) in its
/// 64-byte line.
pub const SHARE_PAD: usize = {
    let pad = pad(crate::env::build_var(
        option_env!("EGG_SOLVER_SHARE_PAD"),
        option_env!("CUBEOPT_SHARE_PAD"),
    ));
    assert!(is_pad(pad), "EGG_SOLVER_SHARE_PAD is 0, 16, 32 or 48");
    pad
};

/// The value of a pad build variable (decimal; `usize::MAX` if it is not
/// a number); 16 if it is not set. (Evaluated at compile time only: the
/// pads are constants.)
const fn pad(var: Option<&str>) -> usize {
    let Some(text) = var else {
        return 16;
    };
    let mut value = 0usize;
    let mut digits = text.as_bytes();
    while let [digit, rest @ ..] = digits {
        if !digit.is_ascii_digit() || value > 64 {
            return usize::MAX;
        }
        value = value * 10 + (*digit - b'0') as usize;
        digits = rest;
    }
    value
}

/// Whether `pad` is a valid pad: 0, 16, 32 or 48.
const fn is_pad(pad: usize) -> bool {
    pad < 64 && pad.is_multiple_of(16)
}

/// Starts section `$name` on a 64-byte boundary, followed by `$pad` bytes
/// (int3, never executed). The hot function marked
/// `#[unsafe(link_section = $name)]`, the section's only one, then starts
/// at offset `$pad` of a 64-byte line. (Module-level asm is emitted before
/// any function, and the function's own alignment, 16, divides the pad.)
/// Only on x86-64 Linux (ELF section syntax, tuned on Zen 5): elsewhere the
/// hot functions stay where the linker puts them (their `link_section` is
/// set under the same condition).
#[macro_export]
macro_rules! hot_section {
    ($name:literal, $pad:expr) => {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        ::core::arch::global_asm!(
            concat!(".pushsection ", $name, ",\"ax\",@progbits"),
            ".p2align 6",
            ".skip {pad}, 0xcc",
            ".popsection",
            pad = const $pad,
        );
    };
}
