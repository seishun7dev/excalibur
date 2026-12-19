// Puts the icon into the Windows exe. Without it the app still builds (with a warning).
fn main() {
    println!("cargo:rerun-if-changed=assets/icon");
    #[cfg(windows)]
    if let Err(error) = embed_resource::compile("assets/icon/icon.rc", embed_resource::NONE).manifest_optional() {
        println!("cargo:warning=no app icon: {error}");
    }
}
