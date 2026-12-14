#[cfg(target_os = "linux")]
fn freetype_include() -> String {
    if let Ok(path) = std::env::var("FREETYPE_INCLUDE") {
        return path;
    }
    "/usr/include/freetype2".to_string()
}

#[cfg(target_os = "linux")]
fn main() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let object = out.join("ft_glyph.o");
    let archive = out.join("libft_glyph.a");
    let include = freetype_include();
    if let Ok(dir) = std::env::var("FREETYPE_LIBDIR") {
        println!("cargo:rustc-link-search=native={dir}");
    }
    let cc = std::process::Command::new("cc")
        .args(["-O2", "-fPIC", &format!("-I{include}"), "-c", "src/ft_glyph.c", "-o"])
        .arg(&object)
        .status()
        .expect("cc");
    assert!(cc.success(), "compilando o raster FreeType");
    let ar = std::process::Command::new("ar")
        .arg("rcs")
        .arg(&archive)
        .arg(&object)
        .status()
        .expect("ar");
    assert!(ar.success(), "arquivando o raster FreeType");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=ft_glyph");
    println!("cargo:rustc-link-lib=dylib=freetype");
    println!("cargo:rerun-if-changed=src/ft_glyph.c");
    println!("cargo:rerun-if-env-changed=FREETYPE_INCLUDE");
    println!("cargo:rerun-if-env-changed=FREETYPE_LIBDIR");
}

#[cfg(target_os = "macos")]
#[path = "packaging/macos/build-freetype.rs"]
mod macos;

#[cfg(target_os = "macos")]
fn main() {
    macos::build();
}
