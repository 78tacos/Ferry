fn main() {
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent".into()),
    )
    .expect("the Slint UI compiles");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=Ferry.manifest");
        println!("cargo:rerun-if-changed=assets/ferry.ico");
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("assets/ferry.ico")
            .set_manifest_file("Ferry.manifest")
            .set("ProductName", "Ferry")
            .set("FileDescription", "Ferry")
            .set("CompanyName", "Ferry")
            .set("LegalCopyright", "Ferry contributors")
            .set("OriginalFilename", "Ferry.exe");
        resource.compile().expect("the Windows resources compile (needs rc.exe from the Windows SDK)");
    }
}
