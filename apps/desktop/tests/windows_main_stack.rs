//! The shipped Windows MSVC executable reserves the shared 8 MiB main-thread stack.

#[cfg(all(windows, target_env = "msvc"))]
#[test]
fn exe_reserves_the_shared_windows_main_stack() {
    tmate_build_support::assert_windows_main_stack(std::path::Path::new(env!(
        "CARGO_BIN_EXE_tmate-desktop"
    )));
}
