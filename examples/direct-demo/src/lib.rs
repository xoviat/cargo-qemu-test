//! The direct pattern: one suite written against `embedded-test` itself (no
//! `qemu-test` facade), running under QEMU on every supported 32-bit target —
//! Cortex-M (`cortex-m-rt`), RISC-V (hand-rolled `_start`) and Xtensa
//! (`xtensa-lx-rt`). This example is never built for the std host.
#![no_std]
#![no_main]

// Force the firmware runtimes into the link: rlib members are only pulled in
// when referenced, and nothing else in a `no_main` test crate references them.
#[cfg(all(target_os = "none", target_arch = "arm"))]
use cortex_m_rt as _;
#[cfg(all(target_os = "none", target_arch = "xtensa"))]
use xtensa_lx_rt as _;

// RISC-V (32-bit): QEMU's `virt` machine starts the ELF at its entry point, so
// provide a tiny startup: set the stack pointer (the symbol comes from
// cargo-qtest's generated riscv link script) and hand over to embedded-test's
// `main`.
#[cfg(all(target_os = "none", target_arch = "riscv32"))]
core::arch::global_asm!(
    r#"
    .section .text._start, "ax", @progbits
    .globl _start
    .align 2
_start:
    .option push
    .option norelax
    la sp, _stack_top
    .option pop
    call main
1:  j 1b
"#
);

pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
#[embedded_test::tests]
mod tests {
    use super::*;

    #[init]
    fn init() {}

    #[test]
    fn adds_correctly() {
        assert_eq!(add(2, 2), 4);
    }

    #[test]
    fn fails_on_bug() {
        // Leave a diagnostic on the console first: this is the output tail a
        // failure shows, which `--show-output` must never show a second time.
        semihosting::println!("about to overflow on purpose");
        assert_eq!(add(i32::MAX, 1), i32::MAX); // overflow wraps -> fails
    }

    #[test]
    #[should_panic]
    fn panics_as_expected() {
        assert_eq!(add(i32::MAX, 1), i32::MAX);
    }

    #[test]
    #[ignore]
    fn ignored_example() {}
}
