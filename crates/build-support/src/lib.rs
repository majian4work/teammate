//! Shared build-script and test helpers for Teammate executables.
//!
//! Every shipped Windows MSVC executable (`tmate`, `tmated`, `tmate-runner`, `tmate-desktop`)
//! reserves the same 8 MiB main-thread stack as Linux/macOS instead of the 1 MiB PE default.
//! The link argument is emitted from each binary's `build.rs` (not `.cargo/config`, which a CI
//! `RUSTFLAGS` override would silently drop) and scoped to that binary only.

use std::path::Path;

/// Main-thread stack reserve linked into every Windows MSVC executable.
pub const WINDOWS_MAIN_STACK_RESERVE: u64 = 8 * 1024 * 1024;

/// Stack commit the MSVC-compatible linkers use when `/STACK` names only the reserve.
pub const PE_DEFAULT_STACK_COMMIT: u64 = 4 * 1024;

/// Linker argument for `bin`, decided by the Cargo *target* (not the build host).
pub fn windows_main_stack_link_arg(target_os: &str, target_env: &str, bin: &str) -> Option<String> {
    (target_os == "windows" && target_env == "msvc")
        .then(|| format!("cargo:rustc-link-arg-bin={bin}=/STACK:{WINDOWS_MAIN_STACK_RESERVE}"))
}

/// Call from a `build.rs` to link `bin` with the shared Windows MSVC main-thread stack.
pub fn link_windows_main_stack(bin: &str) {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if let Some(arg) = windows_main_stack_link_arg(&os, &env, bin) {
        println!("{arg}");
    }
}

/// Main-thread stack sizes recorded in a PE optional header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeStack {
    pub reserve: u64,
    pub commit: u64,
}

/// Offset of `SizeOfStackReserve` and whether the header is PE32+ (64-bit fields).
fn stack_field(image: &[u8]) -> Option<(usize, bool)> {
    if image.get(..2)? != b"MZ" {
        return None;
    }
    let pe = u32::from_le_bytes(image.get(0x3C..0x40)?.try_into().ok()?) as usize;
    if image.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let opt = pe + 24;
    let wide = match u16::from_le_bytes(image.get(opt..opt + 2)?.try_into().ok()?) {
        0x10b => false,
        0x20b => true,
        _ => return None,
    };
    let end = opt + 72 + if wide { 16 } else { 8 };
    (image.len() >= end).then_some((opt + 72, wide))
}

pub fn pe_stack(image: &[u8]) -> Option<PeStack> {
    let (at, wide) = stack_field(image)?;
    let read = |off: usize| -> u64 {
        if wide {
            u64::from_le_bytes(image[off..off + 8].try_into().unwrap())
        } else {
            u32::from_le_bytes(image[off..off + 4].try_into().unwrap()).into()
        }
    };
    let width = if wide { 8 } else { 4 };
    Some(PeStack {
        reserve: read(at),
        commit: read(at + width),
    })
}

/// Rewrite the stack reserve of an in-memory PE image (e.g. a test copy run under 1 MiB).
pub fn set_pe_stack_reserve(image: &mut [u8], reserve: u64) -> Option<()> {
    let (at, wide) = stack_field(image)?;
    if wide {
        image[at..at + 8].copy_from_slice(&reserve.to_le_bytes());
    } else {
        image[at..at + 4].copy_from_slice(&u32::try_from(reserve).ok()?.to_le_bytes());
    }
    Some(())
}

pub fn read_pe_stack(path: &Path) -> std::io::Result<PeStack> {
    let image = std::fs::read(path)?;
    pe_stack(&image).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not a PE image", path.display()),
        )
    })
}

/// Test guard: `exe` was linked with the shared reserve and the default commit.
pub fn assert_windows_main_stack(exe: &Path) {
    let stack = read_pe_stack(exe).expect("read PE header");
    assert_eq!(
        stack,
        PeStack {
            reserve: WINDOWS_MAIN_STACK_RESERVE,
            commit: PE_DEFAULT_STACK_COMMIT,
        },
        "{} main-thread stack",
        exe.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(magic: u16) -> Vec<u8> {
        let pe = 0x80;
        let mut img = vec![0u8; pe + 24 + 96];
        img[..2].copy_from_slice(b"MZ");
        img[0x3C..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        img[pe..pe + 4].copy_from_slice(b"PE\0\0");
        img[pe + 24..pe + 26].copy_from_slice(&magic.to_le_bytes());
        img
    }

    #[test]
    fn link_arg_only_for_windows_msvc_target_and_named_bin() {
        assert_eq!(
            windows_main_stack_link_arg("windows", "msvc", "tmate").as_deref(),
            Some("cargo:rustc-link-arg-bin=tmate=/STACK:8388608")
        );
        assert_eq!(windows_main_stack_link_arg("windows", "gnu", "tmate"), None);
        assert_eq!(windows_main_stack_link_arg("linux", "gnu", "tmate"), None);
        assert_eq!(windows_main_stack_link_arg("macos", "", "tmate"), None);
    }

    #[test]
    fn reads_and_rewrites_pe32_and_pe32_plus_stack() {
        for magic in [0x10b, 0x20b] {
            let mut img = image(magic);
            set_pe_stack_reserve(&mut img, WINDOWS_MAIN_STACK_RESERVE).unwrap();
            let commit_at = 0x80 + 24 + 72 + if magic == 0x20b { 8 } else { 4 };
            img[commit_at..commit_at + 2].copy_from_slice(&0x1000u16.to_le_bytes());
            let mut want = PeStack {
                reserve: WINDOWS_MAIN_STACK_RESERVE,
                commit: PE_DEFAULT_STACK_COMMIT,
            };
            assert_eq!(pe_stack(&img), Some(want));
            set_pe_stack_reserve(&mut img, 1024 * 1024).unwrap();
            want.reserve = 1024 * 1024;
            assert_eq!(pe_stack(&img), Some(want), "commit untouched");
        }
        assert_eq!(pe_stack(b"MZ not a pe"), None);
        assert_eq!(pe_stack(&image(0x999)), None);
    }
}
