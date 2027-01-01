// The pure Rust decoder remains available on hosts without libjpeg development
// files. Cross compilation follows pkg-config's standard sysroot rules.
fn main() {
    println!("cargo:rustc-check-cfg=cfg(jwm_scaled_jpeg)");
    println!("cargo:rerun-if-changed=src/scaled_jpeg.c");
    println!("cargo:rerun-if-changed=src/jpeg_fd.c");
    if std::env::var_os("CARGO_FEATURE_NATIVE_JPEG").is_none()
        || std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
    {
        return;
    }
    let jpeg = match pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("libjpeg")
    {
        Ok(lib) => lib,
        Err(_) => return,
    };
    cc::Build::new()
        .file("src/scaled_jpeg.c")
        .file("src/jpeg_fd.c")
        .includes(jpeg.include_paths)
        .compile("jwm_scaled_jpeg");
    // The JPEG library follows the static bridge in linker order.
    pkg_config::probe_library("libjpeg").expect("libjpeg disappeared during build");
    println!("cargo:rustc-cfg=jwm_scaled_jpeg");
}
