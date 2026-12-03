CARGO ?= cargo
AS ?= as
READELF ?= readelf
SHELL ?= /bin/sh
NM ?= nm
SED ?= sed

RUST_TARGET_JSON := targets/x86_64-unknown-octagram.json
RUST_TARGET := x86_64-unknown-octagram
RUST_HELLO := build/rust_hello.elf
RUST_MAKE := build/make.elf
RUST_OCTAGRAM_HELLO := build/rust_hello_octagram.elf
RUST_NATIVE_OBJECT := build/rust_native_probe.o
RUST_STD_PROBE := build/rust_std_probe.elf
OCTAGRAM_RUST_TOOLCHAIN ?= nightly
RUST_BUILD_FLAGS := +$(OCTAGRAM_RUST_TOOLCHAIN) -Z unstable-options -Z build-std=core,alloc -Z json-target-spec

# The native-linker probe is emitted as a single relocatable object for the
# guest's own `ld`. The link step is skipped by pointing rustc at a no-op
# linker, so this object depends on no crt0, libc, or runtime archive.
RUST_OBJECT_FLAGS := -C linker=true -C relocation-model=static -C no-redzone=yes \
	-C target-feature=+sse,+sse2

.PHONY: all clean make build-octagram check stage0-inventory std-probe core-rlibs core-probe
all: $(RUST_HELLO) $(RUST_MAKE) $(RUST_NATIVE_OBJECT)

make: $(RUST_MAKE) $(RUST_NATIVE_OBJECT)

# All Rust userspace binaries are built for OCTAGRAM's own target. The host
# runs Cargo/rustc; the resulting ELF is loaded by OCTAGRAM's user ELF loader.
build-octagram: $(RUST_OCTAGRAM_HELLO)

build:
	mkdir -p $@

build/crt0.o: ../crt0.S | build
	$(AS) --64 -o $@ $<

# The image links programs with the linker script from the parent tree; keep a
# copy next to this Makefile so the relative `link-arg=-Tlinker.ld` applies.
linker.ld: ../linker.ld
	cp $< $@

$(RUST_HELLO): Cargo.toml rust-toolchain.toml .cargo/config.toml \
		$(RUST_TARGET_JSON) linker.ld build/crt0.o hello/Cargo.toml \
		hello/src/main.rs runtime/Cargo.toml runtime/src/lib.rs
	$(CARGO) $(RUST_BUILD_FLAGS) build --release --bin rust_hello \
		--target $(RUST_TARGET_JSON)
	cp target/$(RUST_TARGET)/release/rust_hello $@

$(RUST_MAKE): Cargo.toml rust-toolchain.toml .cargo/config.toml \
		$(RUST_TARGET_JSON) linker.ld build/crt0.o make/Cargo.toml \
		make/src/main.rs runtime/Cargo.toml runtime/src/lib.rs
	$(CARGO) $(RUST_BUILD_FLAGS) build --release --bin make \
		--target $(RUST_TARGET_JSON)
	cp target/$(RUST_TARGET)/release/make $@

$(RUST_OCTAGRAM_HELLO): $(RUST_HELLO)
	cp $< $@

$(RUST_NATIVE_OBJECT): Cargo.toml rust-toolchain.toml .cargo/config.toml \
		$(RUST_TARGET_JSON) native-probe/Cargo.toml native-probe/src/main.rs
	RUSTFLAGS="$(RUST_OBJECT_FLAGS)" $(CARGO) $(RUST_BUILD_FLAGS) rustc \
		-p octagram-native-probe --release --bin rust_native_probe \
		--target $(RUST_TARGET_JSON) -- --emit=obj
	cp "$$(ls -t target/$(RUST_TARGET)/release/build/octagram-native-probe/*/out/rust_native_probe.o | head -n 1)" $@

# Upstream std probe. Unlike the crates above it links against the guest libc
# archive, so it is built by the script that owns that recipe, then installed
# where kernel/src/fs/mod.rs embeds it from.
std-probe: $(RUST_STD_PROBE)

$(RUST_STD_PROBE): Cargo.toml rust-toolchain.toml .cargo/config.toml \
		$(RUST_TARGET_JSON) std-probe/Cargo.toml std-probe/src/main.rs \
		../../tools/build_octagram_std_probe.sh | build
	../../tools/build_octagram_std_probe.sh
	cp std-probe/target/$(RUST_TARGET)/debug/octagram-std-probe $@

# The guest links a no_std probe with its own `ld` against the core/alloc
# archives built for the target, so the target sysroot is exercised end to end
# and not merely built. `build/rust-core` holds the archives the kernel embeds.
RUST_CORE_RLIB_DIR := build/rust-core
RUST_CORE_RLIBS := $(RUST_CORE_RLIB_DIR)/libcore.rlib \
	$(RUST_CORE_RLIB_DIR)/liballoc.rlib \
	$(RUST_CORE_RLIB_DIR)/libcompiler_builtins.rlib
RUST_CORE_PROBE_OBJECT := build/rust_core_probe.o
RUST_CORE_PROBE_SHIM_OBJECT := build/rust_core_probe_shim.o
RUST_CORE_PROBE_TARGET_DIR := core-probe/target/$(RUST_TARGET)/release

core-rlibs: $(RUST_CORE_RLIBS)

# Building the probe object also builds the sysroot archives it needs (core,
# alloc, compiler_builtins) for the target, so the copies below reuse that one
# cargo invocation. `cargo build` is avoided on purpose: its link step would
# need a crt0 and linker script that only the guest has.
$(RUST_CORE_RLIB_DIR)/libcore.rlib: $(RUST_CORE_PROBE_OBJECT)
	mkdir -p $(RUST_CORE_RLIB_DIR)
	cp "$$(ls -t $(RUST_CORE_PROBE_TARGET_DIR)/build/core/*/out/libcore-*.rlib | head -n 1)" \
		$(RUST_CORE_RLIB_DIR)/libcore.rlib
	cp "$$(ls -t $(RUST_CORE_PROBE_TARGET_DIR)/build/alloc/*/out/liballoc-*.rlib | head -n 1)" \
		$(RUST_CORE_RLIB_DIR)/liballoc.rlib
	cp "$$(ls -t $(RUST_CORE_PROBE_TARGET_DIR)/build/compiler_builtins/*/out/libcompiler_builtins-*.rlib | head -n 1)" \
		$(RUST_CORE_RLIB_DIR)/libcompiler_builtins.rlib

# Written by the rule above; naming them lets `core-rlibs` depend on all three.
$(RUST_CORE_RLIB_DIR)/liballoc.rlib $(RUST_CORE_RLIB_DIR)/libcompiler_builtins.rlib: \
		$(RUST_CORE_RLIB_DIR)/libcore.rlib

core-probe: $(RUST_CORE_PROBE_OBJECT) $(RUST_CORE_PROBE_SHIM_OBJECT)

# `alloc` requires the crate that installs the global allocator to acknowledge
# the unstable allocator-shim ABI through this marker. rustc emits its
# definition during its own link step, which the guest never runs, so read the
# exact (compiler-mangled) name from the probe object and define it here rather
# than hard-coding a name that changes with rustc.
#
# The marker rustc emits is a one-byte no-op *function* (`ret`), not data:
# `RawVecInner::try_allocate_in` calls it before every allocation. Defining a
# zero byte instead makes that call execute `add %al, (%rax)`, which faults at
# address zero on the first Vec/String allocation.
$(RUST_CORE_PROBE_SHIM_OBJECT): $(RUST_CORE_PROBE_OBJECT)
	shim="$$($(NM) -u $(RUST_CORE_PROBE_OBJECT) | $(SED) -n 's/^ *U \(.*__rust_no_alloc_shim_is_unstable_v2\)$$/\1/p' | head -n 1)"; \
	test -n "$$shim" || { echo "core-probe: allocator shim symbol not found" >&2; exit 1; }; \
	printf '.globl %s\n.type %s, @function\n.size %s, 1\n%s:\n\tret\n' \
		"$$shim" "$$shim" "$$shim" "$$shim" > build/rust_core_probe_shim.S; \
	$(AS) --64 -o $@ build/rust_core_probe_shim.S; \
	$(NM) --defined-only $@ | $(SED) -n 's/.* T \(.*__rust_no_alloc_shim_is_unstable_v2\)$$/\1/p' | grep -q . \
		|| { echo "core-probe: allocator shim marker must be a function" >&2; exit 1; }

# A relocatable object, not an executable: the guest's native ld adds crt1.o
# and libc.a to it, so the probe keeps no dependency on a host link.
$(RUST_CORE_PROBE_OBJECT): core-probe/Cargo.toml core-probe/src/main.rs \
		$(RUST_TARGET_JSON) rust-toolchain.toml .cargo/config.toml | build
	RUSTFLAGS="$(RUST_OBJECT_FLAGS)" $(CARGO) $(RUST_BUILD_FLAGS) rustc \
		--manifest-path core-probe/Cargo.toml --release \
		--target $(RUST_TARGET_JSON) -- --emit=obj
	cp "$$(ls -t $(RUST_CORE_PROBE_TARGET_DIR)/build/octagram-core-probe/*/out/core_probe.o | head -n 1)" $@

# Verify that the produced program is a static x86-64 ELF executable.
check: all
	$(READELF) -h $(RUST_NATIVE_OBJECT)
	$(READELF) -h $(RUST_HELLO)
	$(READELF) -l $(RUST_HELLO)
	$(READELF) -h $(RUST_MAKE)
	$(READELF) -l $(RUST_MAKE)

stage0-inventory:
	mkdir -p build
	python3 ../../tools/rust_stage0_inventory.py --output build/stage0-inventory.json

clean:
	rm -rf build target core-probe/target core-probe/Cargo.lock
