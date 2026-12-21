//! Embeds the application icon and version information in WhisprGo.exe.

fn main() {
    println!("cargo:rerun-if-changed=assets/WhisprGo.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("assets/WhisprGo.ico")
            .set("FileDescription", "WhisprGo")
            .set("ProductName", "WhisprGo")
            .set("OriginalFilename", "WhisprGo.exe");
        if let Err(error) = resource.compile() {
            println!("cargo:warning=Could not embed the WhisprGo icon: {error}");
        }
    }
}
