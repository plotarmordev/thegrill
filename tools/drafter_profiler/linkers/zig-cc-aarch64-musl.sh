#!/bin/bash
# Linker driver for `make build-spark`: Zig's bundled musl makes a static Linux arm64 binary with no
# gcc, cross toolchain or cargo-zigbuild. The rustup `rust-lld` cannot start on some hosts (it looks
# for libLLVM.dylib beside itself), so this shim is the supported path. The GNU-ld-only Cortex-A53
# erratum flag is dropped because Zig's lld driver rejects unknown linker options.
out=()
for a in "$@"; do [[ $a == *--fix-cortex-a53-843419* ]] || out+=("$a"); done
exec "${ZIG:-zig}" cc -target aarch64-linux-musl "${out[@]}"
