CARGO ?= cargo
BIN   := dbar
# Where `install` puts the binary: $(PREFIX)/bin/dbar, so /usr/bin/dbar.
# Override PREFIX for a home install (PREFIX=$$HOME/.local), and DESTDIR to
# stage into a package root.
PREFIX ?= /usr
DESTDIR ?=
BINDIR := $(DESTDIR)$(PREFIX)/bin

# cargo is usually a rustup shim, and root has no toolchain of its own, so the
# build always runs as the person who invoked make - also under `sudo make
# install` - which also keeps target/ free of root-owned files. Only the copy
# is privileged, and sudo is asked for only when the destination is not
# writable as things stand.
AS_USER := $(if $(and $(SUDO_USER),$(filter 0,$(shell id -u))),sudo -u $(SUDO_USER) -H,)
SUDO ?= $(shell d='$(BINDIR)'; while [ ! -e "$$d" ]; do d=$$(dirname "$$d"); done; [ -w "$$d" ] || echo sudo)

VERSION := $(shell sed -n 's/^version *= *"\([^"]*\)"/\1/p' Cargo.toml | head -n 1)

.PHONY: all prod run check test bench fmt clippy clean install uninstall release-bundle release aur aur-check

# Fast iteration build.
all:
	$(CARGO) build

# Optimized build.
prod:
	$(CARGO) build --release

run:
	$(CARGO) run

# Type-check only; fastest feedback loop.
check:
	$(CARGO) check

test:
	$(CARGO) test

# Release timing probes. Deliberately not part of `make test`: they measure the
# machine they run on, so they report numbers rather than pass or fail. Run
# before and after anything that touches layout or painting, and compare.
bench:
	$(CARGO) test --release -- --ignored --nocapture \
		--test-threads=1 \
		paint_costs_this_much_per_frame \
		benchmark_joined_ribbon \
		benchmark_group_collapse_layout \
		benchmark_module_collapse \
		benchmark_held_pseudo_files \
		benchmark_native_layout \
		benchmark_network_reads

fmt:
	$(CARGO) fmt

clippy:
	$(CARGO) clippy --all-targets -- -D warnings

install:
	$(AS_USER) $(MAKE) prod
	$(SUDO) install -Dm755 target/release/$(BIN) "$(BINDIR)/$(BIN)"

uninstall:
	$(SUDO) rm -f "$(BINDIR)/$(BIN)"

clean:
	$(CARGO) clean

# The same binary and checksum the Release workflow uploads, built locally and
# published nowhere - for checking what a release would ship.
release-bundle:
	$(CARGO) build --release --locked
	@mkdir -p target/release-assets
	install -m755 target/release/$(BIN) target/release-assets/$(BIN)-linux-x86_64
	@cd target/release-assets && \
		sha256sum $(BIN)-linux-x86_64 >$(BIN)-linux-x86_64.sha256
	@echo "Bundled target/release-assets/$(BIN)-linux-x86_64"

# Tag the version in Cargo.toml and push it. GitHub Actions builds and
# publishes the release from that tag, and then updates the AUR packages.
release:
	sh scripts/release.sh

# Bring packaging/aur up to the released version without publishing anything,
# which is how to see what the AUR would be given. Needs the release to exist:
# the checksums are taken from the files themselves.
aur-check:
	scripts/aur-publish.sh --no-push $(VERSION)

# The same, and push both packages to the AUR. Normally the Release workflow
# does this; run it by hand when a push has to be repeated.
aur:
	scripts/aur-publish.sh $(VERSION)
