//! Fixed placement of the hot loops in the binary.
//!
//! On this machine (Zen 5), the 1-thread stream throughput can depend on
//! where `bench::stream_thread` (the stream loop, with `run_lanes` inlined)
//! starts within a 64-byte line. Functions are 16-byte aligned, so it can
//! start at offset 0, 16, 32 or 48. On main 44b7d8a, the same code at these
//! offsets gave about 25.5, 25.0, 24.9 and 25.2 solves/s (3 layouts each).
//! On b3f0bfb the four pads were within the noise of each other (+-0.7%).
//!
//! The linker places functions one after another, so the offset changed
//! with any change anywhere in the binary, and it moved A/B results by up
//! to the size of most kernel changes. Now each hot function goes into a
//! section of its own. `hot_section!` aligns that section to 64 bytes and
//! starts it with a pad, so the function starts at the pad's offset in
//! every build.
//!
//! A change to the hot code can change the best pad: re-sweep it with the
//! build variables `EGG_SOLVER_STREAM_PAD` and `EGG_SOLVER_SHARE_PAD` (0, 16, 32
//! or 48), and use the same pads on both sides of an A/B.

/// Offset of `bench::stream_thread` in its 64-byte line: 16, where b3f0bfb
/// had it (its four pads were within the noise of each other at 1T), and
/// the best pad for m8's loop on f2cf828 (1T against main at 16, 2 pairs
/// per pad: 0 -0.3 +0.6%, 16 +4.0 +0.5%, 32 -0.1 +1.2%, 48 +2.4 +1.3%).
pub const STREAM_PAD: usize = {
    let pad = pad(
        crate::env::build_var(
            option_env!("EGG_SOLVER_STREAM_PAD"),
            option_env!("CUBEOPT_STREAM_PAD"),
        ),
        16,
    );
    // (A compile-time check: a build with another value fails.)
    assert!(is_pad(pad), "EGG_SOLVER_STREAM_PAD is 0, 16, 32 or 48");
    pad
};

/// Offset of the share mode's round loop (`share::Worker::rounds`) in its
/// 64-byte line: 16. (With the loop visiting the lanes by pointer, m8 on
/// f2cf828, 1T share against main at its pad 0, 2 pairs per pad: 0 +1.3
/// +1.8%, 16 +5.3 +3.2%, 32 +1.6 +1.0%, 48 +1.7 +1.9%. Before: at 48T the
/// four pads were within the noise, +-0.3%; at 1T share, 0 against 48:
/// +1.7 +0.1 +0.0%.)
pub const SHARE_PAD: usize = {
    let pad = pad(
        crate::env::build_var(
            option_env!("EGG_SOLVER_SHARE_PAD"),
            option_env!("CUBEOPT_SHARE_PAD"),
        ),
        16,
    );
    assert!(is_pad(pad), "EGG_SOLVER_SHARE_PAD is 0, 16, 32 or 48");
    pad
};

/// The value of a pad build variable (decimal; `usize::MAX` if it is not
/// a number), or `default`. (Evaluated at compile time only: the pads are
/// constants.)
const fn pad(var: Option<&str>, default: usize) -> usize {
    let Some(text) = var else {
        return default;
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
/// (never executed). The hot function marked
/// `#[unsafe(link_section = $name)]`, the section's only one, then starts
/// at offset `$pad` of a 64-byte line. (Module-level asm is emitted before
/// any function, and the function's own alignment, 16 on x86-64 and 4 on
/// AArch64, divides the pad.) Only on Linux on these two (ELF section
/// syntax; the pads are tuned on Zen 5): elsewhere the hot functions stay
/// where the linker puts them (their `link_section` is set under the same
/// condition).
#[macro_export]
macro_rules! hot_section {
    ($name:literal, $pad:expr) => {
        #[cfg(all(
            any(target_arch = "x86_64", target_arch = "aarch64"),
            target_os = "linux"
        ))]
        ::core::arch::global_asm!(
            concat!(".pushsection ", $name, ",\"ax\",@progbits"),
            ".p2align 6",
            ".skip {pad}, 0xcc",
            ".popsection",
            pad = const $pad,
        );
    };
}
