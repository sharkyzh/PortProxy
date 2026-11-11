fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/tcp-forwarder.ico");
    println!("cargo:rerun-if-changed=assets/tray-icon.png");
    println!("cargo:rerun-if-changed=ui/components.slint");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/rule-dialog.slint");

    slint_build::compile("ui/main.slint").expect("failed to compile Slint UI");

    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/tcp-forwarder.ico");
        resource.set("FileDescription", env!("CARGO_PKG_DESCRIPTION"));
        resource.set("Authors", env!("CARGO_PKG_AUTHORS"));
        resource
            .compile()
            .expect("failed to embed Windows application resources");
    }
}
