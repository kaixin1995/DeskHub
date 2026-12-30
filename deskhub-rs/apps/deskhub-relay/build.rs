fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=icons/relay.ico");

    #[cfg(target_os = "windows")]
    {
        if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
            embed_resource::compile("app.rc", embed_resource::NONE)
                .manifest_optional()
                .expect("failed to compile Windows icon resource for deskhub-relay");
        }
    }
}
