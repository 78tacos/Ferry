//! Embeds the Windows manifest: runs as the invoker (scripts decide elevation), long paths, UTF-8.

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest::embed_manifest(embed_manifest::new_manifest("Ferry.Cli"))
            .expect("unable to embed the manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
