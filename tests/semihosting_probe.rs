//! Manual end-to-end check for the Xtensa semihosting probe.
//!
//! Ignored by default: it needs the Espressif Rust toolchain (to build the
//! probe), crates.io access, and a patched `qemu-system-xtensa` in the cache
//! (`cargo qtest --target xtensa-esp32-none-elf --download`). Run with:
//!
//! ```console
//! $ cargo test --test semihosting_probe -- --ignored --nocapture
//! ```

#[test]
#[ignore = "requires the Espressif toolchain, crates.io, and a patched QEMU in the cache"]
fn cached_patched_qemu_passes_the_semihosting_probe() {
    let qemu = cargo_qemu_test::download::find_cached_qemu("qemu-system-xtensa").expect(
        "no cached qemu-system-xtensa; run `cargo qtest --target xtensa-esp32-none-elf --download` first",
    );
    let supported =
        cargo_qemu_test::probe::supports_semihosting(&qemu, "esp32", "xtensa-esp32-none-elf", true)
            .expect("the probe should build and run");
    assert!(
        supported,
        "{} should implement the OpenOCD-style semihosting trap",
        qemu.display()
    );
}
