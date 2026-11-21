//! Exports the target triple to the C example test.

fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=OXJS_CAPI_TARGET={target}");
    println!("cargo:rerun-if-changed=build.rs");
}
