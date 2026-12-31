fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/teammate.ico");
    // Deep GPUI element trees (e.g. the right inspector) overflow the 1 MiB PE default.
    tmate_build_support::link_windows_main_stack("tmate-desktop");

    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icons/teammate.ico");
        res.set("ProductName", "Teammate");
        res.set("FileDescription", "Teammate");
        if let Err(e) = res.compile() {
            panic!("failed to embed Windows icon resource: {e}");
        }
    }
}
