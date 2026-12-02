BIN     := mdglass
PREFIX  ?= /usr/local
BINDIR  ?= $(PREFIX)/bin
MANDIR  ?= $(PREFIX)/share/man/man1
DESTDIR ?=
SUDO    ?=

TARGET_DIR := $(shell cargo metadata --no-deps --format-version 1 | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | head -1)

.PHONY: build release test check deb install uninstall clean

build:
	cargo build --locked

release:
	cargo build --release --locked

test:
	cargo test --locked

# unit tests, end-to-end pty & PDF checks of the clean production release binary,
# C ABI audit (GUI + native Cairo/Pango), and scripted GUI sessions built with
# `gui-test-hooks` so the production release binary never ships test hooks
check: test release
	cargo build --locked --features gui-test-hooks
	python3 tests/pty_smoke.py $(TARGET_DIR)/release/$(BIN)
	python3 tests/gui_abi_audit.py src/gui.rs src/output/native.rs
	python3 tests/gui_smoke.py $(TARGET_DIR)/debug/$(BIN)
	python3 tests/output_smoke.py $(TARGET_DIR)/release/$(BIN)
	python3 tests/output_gui_smoke.py $(TARGET_DIR)/debug/$(BIN)

# Ubuntu/Debian package in dist/
deb:
	packaging/build-deb.sh

install: release
	$(SUDO) install -Dm755 $(TARGET_DIR)/release/$(BIN) $(DESTDIR)$(BINDIR)/$(BIN)
	$(SUDO) install -Dm644 packaging/mdglass.1 $(DESTDIR)$(MANDIR)/mdglass.1

uninstall:
	$(SUDO) rm -f $(DESTDIR)$(BINDIR)/$(BIN) $(DESTDIR)$(MANDIR)/mdglass.1

clean:
	cargo clean
