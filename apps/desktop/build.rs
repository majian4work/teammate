fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/teammate.ico");

    #[cfg(target_os = "windows")]
    {
        // Match Linux/macOS 8 MB main-thread stack on Windows MSVC (default is 1 MB,
        // which overflows during deep GPUI element trees such as the right inspector).
        #[cfg(target_env = "msvc")]
        println!("cargo:rustc-link-arg=/STACK:8388608");

        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icons/teammate.ico");
        res.set("ProductName", "Teammate");
        res.set(
            "FileDescription",
            "Teammate — Native Multi-Machine Coding-Agent Workbench",
        );
        if let Err(e) = res.compile() {
            panic!("failed to embed Windows icon resource: {e}");
        }
    }
}
