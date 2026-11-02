fn main() {
    println!("cargo:rerun-if-changed=assets/tcp-forwarder.ico");
    println!("cargo:rerun-if-changed=ui/main.slint");
    println!("cargo:rerun-if-changed=ui/rule-dialog.slint");

    slint_build::compile("ui/main.slint").expect("failed to compile Slint UI");

    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/tcp-forwarder.ico");
        resource.set("ProductName", "TCP Forwarder");
        resource.set("FileDescription", "Lightweight LAN TCP port forwarder");
        resource.set("OriginalFilename", "tcp-forwarder.exe");
        resource
            .compile()
            .expect("failed to embed Windows application resources");
    }
}
