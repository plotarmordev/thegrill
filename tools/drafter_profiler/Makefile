# drafter-deep-profiler: build, test, install. `make` alone builds the Mac binary and runs every check.
CARGO      ?= cargo
BIN        := drafter-deep-profiler
MAC        := target/release/$(BIN)
SPARK      := target/aarch64-unknown-linux-musl/release/$(BIN)
DIST       := dist
PREFIX     ?= $(HOME)/.local
INSTALL    ?= $(PREFIX)/bin/$(BIN)
# `make install` writes this checkout's absolute path into the wrapper it installs.
PKG        := $(subst &,\&,$(subst |,\|,$(CURDIR)))
# Put the pinned toolchain first without touching the login shell.
export PATH := $(HOME)/.rustup/toolchains/1.98.0-aarch64-apple-darwin/bin:$(PATH)
# The rustup rust-lld cannot load its libLLVM on some hosts, so Zig 0.17's bundled musl links the
# static Spark binary (no gcc, cross toolchain or cargo-zigbuild).
SPARK_ENV  := CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=$(CURDIR)/linkers/zig-cc-aarch64-musl.sh
SPARK_FLAGS := -C target-feature=+crt-static -C link-self-contained=no -C link-arg=-s

.PHONY: all build-mac build-spark install test test-all bench dist clean
all: build-mac test

build-mac:
	$(CARGO) build --release
	strip -x $(MAC)

build-spark:
	$(SPARK_ENV) RUSTFLAGS="$(SPARK_FLAGS)" $(CARGO) build --release --target aarch64-unknown-linux-musl

install: build-mac
	mkdir -p "$(dir $(INSTALL))"
	sed 's|@PKG@|$(PKG)|' bin/drafter-deep-profiler-wrapper > "$(INSTALL)"
	chmod 755 "$(INSTALL)"

# parity always runs against the binary built from the current sources
test: build-mac
	$(CARGO) test
	python3 tests/cross_lang_parity.py $(MAC)

test-all: test
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) fmt --check

bench: build-mac
	python3 tests/bench_100k.py $(MAC)

dist: build-mac build-spark
	mkdir -p $(DIST)
	cp $(SPARK) $(DIST)/$(BIN)-aarch64-unknown-linux-musl
	cp $(MAC) $(DIST)/$(BIN)-macos-arm64

clean:
	$(CARGO) clean
	rm -rf $(DIST)
