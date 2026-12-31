fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    tmate_build_support::link_windows_main_stack("tmate-runner");
}
