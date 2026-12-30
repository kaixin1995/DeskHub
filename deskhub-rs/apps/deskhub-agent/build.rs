fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=icons/agent.ico");

    #[cfg(target_os = "windows")]
    {
        if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
            embed_resource::compile("app.rc", embed_resource::NONE)
                .manifest_required()
                .expect("failed to compile Windows icon/manifest resource for deskhub-agent");
        }
    }
}
