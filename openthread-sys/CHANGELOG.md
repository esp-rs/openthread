# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]
* New: `msg-bufs-*` features for the size of OpenThread's message pool (128 buffers without one, as before)

## [0.5.0] - 2026-11-27
* (Breaking) Update to mbedtls-rs-sys v0.4
* Update MSRV to 1.86, which mbedtls-rs-sys v0.4 needs
* New `csl-receiver` feature: compiles OpenThread with CSL Receiver support (and the microsecond platform alarm it needs). Off by default
* The FTD library is built with the CSL Transmitter (a Thread 1.2+ FTD has to parent CSL children); the MTD library without it
* Fix: on-the-fly clang build on macOS - archive with `llvm-ar` from the `llvm-tools` rustup component (Apple's `ar` drops ELF objects)

## [0.4.0] - 2026-09-14
* (Breaking) Update to mbedtls-rs-sys v0.3
* Pass the C++ driver (`<prefix>g++` / `clang++`) as `CMAKE_CXX_COMPILER` instead of the C one; OpenThread is C++, and the C driver compiles it but does not link the C++ runtime
* Build `riscv32imafc` with the hard-float ABI (`-mabi=ilp32f`) that rustc uses for that target, in both the clang and the GCC branch
* Honour `CLANG_PATH` when clang is the forced compiler
* Reconfigure CMake from scratch when the compiler changed since the last build, rather than letting CMake half-reset its own cache (which loses OpenThread's `OT_*` options)
* Update MSRV to 1.85

## [0.3.0] - 2026-08-20
* (Breaking) `heap-int-65536` renamed to `heap-int-65528` as this is the ceiling of an internal heap OpenThread can support (#109)
* Replace the internal `tinyrlibc`-derived `snprintf` implementation with the much more compliant `nanoprintf` one (#109)
* Added features for enabling even more OpenThread functionality: `cli`, `anycast-locator`, `neighbor-discovery-agent`, `ip6-fragmentation`, `diagnostic`, `netdiag-client`, `reference-device` - necessary for passing functionality and timing E2E tests (#109)
* Advertise **Thread 1.4** instead of Thread 1.1 (#103)
  * The stack now reports Thread version 1.4. Note that Thread 1.3+ is the floor Matter-over-Thread expects; for a plain node (no Border Router, no TREL) the on-air/radio contract is unchanged past 1.2, so this is effectively a version bump plus a few benign internal behaviors (e.g. a more thorough parent search at attach).
  * CSL is deliberately **not** compiled in: both `OPENTHREAD_CONFIG_MAC_CSL_TRANSMITTER_ENABLE` (which otherwise defaults on at >= 1.2) and `OT_CSL_RECEIVER` are forced off. This keeps the radio-platform contract identical to 1.1 — no `EnableCsl` / `ReceiveAt` / `GetCslAccuracy` callbacks are referenced — so every existing `Radio` driver keeps working unchanged. Low-power CSL (SSED) remains a future opt-in.
  * HW-validated over an RCP: attach, SRP registration, and a `ping-stress` datapath sweep against a live Border Router.
* NRF52: Fix a corruption issue where Clang compiled the C code with `short-enums = false`, while bindgen generated bindings with `short-enums = true` (#102)
* The default MbedTLS backend is now OpenThread's own **bundled** MbedTLS, not the external `mbedtls-rs-sys` crate. A default-features build reuses the committed prebuilt libraries and needs **no C toolchain** (clang/cmake/ninja). (#101)
  * To build OpenThread against the external `mbedtls-rs-sys` instead, enable the `mbedtls-rs-sys` feature. Do this when another crate in the graph already provides `mbedtls-rs-sys` (e.g. `rs-matter`), so a single MbedTLS serves both, or when you need the HW accel capabilities of `mbedtls-rs-sys`.
  * WARNING: do not combine a default (bundled-MbedTLS) OpenThread with a separate `mbedtls-rs-sys` in the same firmware — that links two MbedTLS copies. If your graph needs `mbedtls-rs-sys`, enable this feature so OpenThread reuses it.
* Remote Radio Support (Spinel-RCP) (#98)
* Streamline several features (#97):
  * Put dns-client as part of the default / matter feature

## [0.2.1] - 2026-06-25
* Initial release
