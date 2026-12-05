# Installing QEMU for cargo-qtest

`cargo qtest` shells out to a `qemu-system-*` binary chosen from `--target`
(see the README's target table). Install the one matching your target:

| Target family | Package |
|---|---|
| `thumbv6m/7m/7em/8m.main-*` | `qemu-system-arm` |
| `aarch64-unknown-none*` | `qemu-system-aarch64` |
| `riscv32*-unknown-none-elf` | `qemu-system-riscv32` |
| `riscv64*-unknown-none-elf` | `qemu-system-riscv64` |

## With a package manager

```console
# Debian / Ubuntu
$ sudo apt-get install qemu-system-arm   # -aarch64/-riscv* ship in qemu-system-misc
# Fedora
$ sudo dnf install qemu-system-arm
# Arch
$ sudo pacman -S qemu-system-arm
# macOS
$ brew install qemu
```

Any QEMU >= 6.1 works (that is when `-semihosting-config ... ,arg=` was added);
>= 7.0 is recommended. Use `cargo qtest --qemu <path>` if the binary is not in
`PATH`.

## Without root: extracting .deb packages manually

On machines where you cannot use `sudo` (CI containers, shared dev boxes), you
can assemble a working QEMU from Debian packages without installing anything:

```console
$ mkdir qemu-root && cd qemu-root

# 1. Download the package and its dependency closure
$ apt-get download qemu-system-arm
$ apt-get download $(apt-cache depends --recurse --no-recommends --no-suggests       --no-conflicts --no-breaks --no-replaces --no-enhances qemu-system-arm       | grep -E '^[a-z0-9]' | sort -u)

# 2. Extract everything (dpkg-deb needs no root)
$ for d in *.deb; do dpkg-deb -x "$d" "$PWD/root"; done

# 3. Point the loader at the extracted libraries and run
$ export LD_LIBRARY_PATH="$PWD/root/usr/lib/x86_64-linux-gnu:$PWD/root/lib/x86_64-linux-gnu"
$ ./root/usr/bin/qemu-system-arm --version
```

Two gotchas worth knowing:

* **URL-encoded filenames**: `curl -O` on a pool URL keeps `%2B` etc. literally
  in the saved filename (`qemu-system-arm_7.2%2Bdfsg-...deb`), while
  `apt-get download` saves the decoded name. Quote whatever name is actually on
  disk when running `dpkg-deb -x`.
* **Stale mirrors**: if `apt-get download qemu-system-arm` 404s, your mirror's
  package index is behind its pool. List
  `http://<mirror>/debian/pool/main/q/qemu/` and fetch the current build
  (e.g. `..._7.2+dfsg-7+deb12u18+b3_amd64.deb`) directly. Download any libraries
  `ldd <binary> | grep "not found"` reports the same way (in our case
  `libfuse3-3`, which extracts under `root/lib/`, not `root/usr/lib/`).

## Verifying the installation

`cargo qtest` needs two things from the emulator; check both before debugging
firmware:

```console
$ qemu-system-arm --version                       # any QEMU >= 6.1
$ qemu-system-arm -machine help | grep mps2       # mps2-an385/an386 for Cortex-M3/M4
```

A quick smoke test that exercises the semihosting path `cargo qtest` relies on:

```console
$ qemu-system-arm -M mps2-an386 -cpu cortex-m4 -nographic     -semihosting-config enable=on,target=native,arg=hello     -kernel <any-thumbv7em-test.elf>
```

If `cargo qtest` reports `failed to spawn qemu-system-arm`, either install the
package above or pass `--qemu /path/to/qemu-system-arm`.

## Xtensa (ESP32 / ESP32-S2 / ESP32-S3): Espressif QEMU with semihosting

### Option A: Prebuilt Download Script (Recommended)

`cargo qtest --download` fetches the platform download script (`download-qemu.sh` on Unix, `download-qemu.ps1` on Windows) from the latest [kokroo/qemu](https://github.com/kokroo/qemu/releases/latest) GitHub release and runs it to fetch and cache a prebuilt, patched `qemu-system-xtensa` binary for Xtensa targets (`xtensa-esp32-none-elf`, `xtensa-esp32s2-none-elf`, `xtensa-esp32s3-none-elf`). The script also verifies the binary against the requested machine (`qemu -M help`) and, on Unix, installs missing system runtime libraries (Homebrew/apt/dnf/pacman/zypper; set `CARGO_QTEST_NO_AUTO_DEPS=1` to disable that). No download ever happens unless you pass `--download`; without it, `cargo qtest` only uses a binary found on PATH or already in the cache. Set `CARGO_QTEST_SCRIPT_URL` to fetch the script from somewhere else (a mirror or a pinned release).

Supported host platforms:
- Linux x86_64 (`x86_64-linux-gnu`)
- Linux ARM64 (`aarch64-linux-gnu`)
- macOS Apple Silicon (`aarch64-apple-darwin`)
- Windows x86_64 (`x86_64-w64-mingw32`)
- Windows ARM64 (`aarch64-w64-mingw32`)

The binary is cached in `~/.cache/cargo-qtest` (or `%LOCALAPPDATA%\cargo-qtest` on Windows). You don't need to manually install or compile QEMU! Just run:

```console
$ cargo qtest --target xtensa-esp32-none-elf --download
```

The scripts are also usable standalone, e.g.:

```console
$ curl -fsSL -o download-qemu.sh https://github.com/kokroo/qemu/releases/latest/download/download-qemu.sh
$ bash download-qemu.sh --verbose
```

A cached copy is reused on later runs; it is only re-downloaded when it fails the machine check (add `--force` to the standalone script to always re-download).

### Automatic semihosting detection

Before any esp QEMU is used — found on PATH, in the cache, or passed via `--qemu` — cargo-qtest verifies that it implements the OpenOCD-style semihosting trap (`break 1, 14`). It does this by generating a tiny `#![no_std]` Rust probe program in the cache directory (`xtensa-lx-rt` + `semihosting` from crates.io, built with the same Espressif toolchain your tests already require — no C compiler involved) and running it once under the candidate binary. The probe exits through the trap with `SYS_EXIT_EXTENDED`; only a patched QEMU reports the probe's exit code, so:

* a stock Espressif build (right machines, no patch) found on PATH is **skipped** with a note, and cargo-qtest falls back to the cache or `--download`;
* a `--qemu` binary or cached copy without the patch is **rejected with an error** instead of hanging every test until the per-test timeout.

The verdict is cached per binary (path + mtime + size) in the cache directory, so only the first run pays for the probe: a cargo build of two small crates plus a single QEMU start.

### Option B: Build from Source or Clone

Upstream QEMU has no ESP32 machines; use https://github.com/espressif/qemu
(branch `esp-develop`) or the pre-patched fork at https://github.com/kokroo/qemu
(branch `esp-develop-semihosting`). Stock embedded-test firmware additionally needs the
patch in `docs/patches/0001-xtensa-openocd-semihosting.patch`, which teaches
QEMU's Xtensa core the OpenOCD-style ARM-compatible semihosting trap
(`break 1, 14`) that the Rust `semihosting` crate emits — QEMU otherwise only
listens to SIMCALL, which no Rust crate speaks.

```console
# Clone the pre-patched fork directly
$ git clone --depth 1 -b esp-develop-semihosting https://github.com/kokroo/qemu
$ cd qemu

# Option B: clone upstream espressif/qemu and apply the patch
$ git clone --depth 1 -b esp-develop https://github.com/espressif/qemu
$ cd qemu && patch -p1 < /path/to/cargo-qemu-test/docs/patches/0001-xtensa-openocd-semihosting.patch

$ ./configure --target-list=xtensa-softmmu --disable-werror --disable-docs \
      --disable-sdl --disable-gtk --disable-vnc --disable-guest-agent --disable-user
$ make -j$(nproc)
$ ./qemu-system-xtensa -machine help | grep esp32   # expect esp32/esp32s2/esp32s3
```

cargo-qtest knows the Xtensa ESP32 family out of the box (see the target
table in `src/qemu.rs`). Building the firmware needs the Espressif Rust
toolchain -- standard rustup exposes the `xtensa-esp32-*` triples but, being
tier-3, ships no prebuilt `core` (`error[E0463]: can't find crate for
'core'`). Use espup:
```console
$ cargo install espup && espup install --targets esp32
$ . ~/export-esp.sh
```
Then run:

```console
$ cargo qtest --target xtensa-esp32-none-elf --qemu /path/to/qemu-system-xtensa
```

Build pitfalls (submodule-less tarballs vs `--disable-slirp`, the mandatory
libgcrypt, stale-mirror 404s, and the known-good configure invocation) are
collected in `docs/building-esp-qemu.md`.

Diagnostics: a silent hang at the first test means the trap encoding is
wrong (re-check `XTENSA_SEMIHOST_INSN` against
`xtensa-esp32-elf-objdump -d` output); a verdict that is always "failed"
means the register accessor offset in `arm-compat-semi.c` is wrong.
