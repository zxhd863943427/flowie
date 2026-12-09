fn main() {
    println!("cargo::rerun-if-env-changed=FLOWIE_CLOUDKIT");
    // flowie-cloudkit's Swift bridge links @rpath/libswift_Concurrency.dylib on macOS,
    // which lives in /usr/lib/swift. Dependency link args don't reach downstream test targets.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") && std::env::var("FLOWIE_CLOUDKIT").as_deref() != Ok("0") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
}
