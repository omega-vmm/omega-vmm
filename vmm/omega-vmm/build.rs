//! On macOS, links Hypervisor.framework weakly: a macOS too old for some of
//! its functions can then still run omega-vmm, and be told so.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "macos") {
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,Hypervisor");
    }
}
