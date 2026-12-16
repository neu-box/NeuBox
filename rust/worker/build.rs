fn main() {
    // The packaged worker lives in neu-box/neuboxd/ and the private
    // SQLite library in neu-box/lib/. Use the same layout for CLI smoke tests.
    if std::env::var_os("CARGO_FEATURE_BUNDLED_SQLITE").is_none() {
        println!("cargo:rustc-link-arg-bin=neuboxd=-Wl,--enable-new-dtags,-rpath,$ORIGIN/../lib");
    }
}
