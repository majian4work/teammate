fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/teammate.ico");

    #[cfg(target_os = "windows")]
    {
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
