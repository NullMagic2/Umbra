// Cargo resolves path dependencies even for inactive targets. Discover the
// installed rlib only on Linux so Windows builds do not require the Linux SDK.
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    // A distribution builder can stage the same system package in a sysroot.
    println!("cargo:rerun-if-env-changed=HEXTK_SDK_ROOT");
    let root = env::var_os("HEXTK_SDK_ROOT").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    let sdk = root.join("usr/lib/x86_64-linux-gnu/hextk");
    let library = sdk.join("libhex_toolkit.rlib");
    assert!(library.is_file(), "Install the prebuilt libhextk-dev SDK before building Umbra");
    let rustc = Command::new(env::var_os("RUSTC").unwrap())
        .arg("-vV")
        .output()
        .expect("Cannot query rustc");
    let required = fs::read_to_string(sdk.join("rustc.txt")).expect("Missing HexTk rustc.txt");
    if rustc.stdout != required.as_bytes() || env::var("HOST") != env::var("TARGET") {
        panic!("The installed HexTk SDK needs the following native Rust compiler:\n{required}");
    }
    for file in ["rustc.txt", "libhex_toolkit.rlib", "deps"] {
        println!("cargo:rerun-if-changed={}", sdk.join(file).display());
    }
    println!("cargo:rustc-link-search={}", sdk.display());
    println!("cargo:rustc-link-search=dependency={}", sdk.join("deps").display());
}
