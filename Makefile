# Install RDSpan. Usage: make && sudo make install [PREFIX=/usr/local] [DESTDIR=] [FEATURES=usb]
PREFIX   ?= /usr/local
DESTDIR  ?=
FEATURES ?=
APPID    := io.github.agsq11.rdspan
# Cargo's real target directory: `cargo metadata` (needs jq), else CARGO_TARGET_DIR, else ./target.
TARGET_DIR := $(shell if command -v jq >/dev/null 2>&1; then cargo metadata --format-version 1 --no-deps 2>/dev/null | jq -r .target_directory; fi)
ifeq ($(strip $(TARGET_DIR)),)
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target)
endif
BIN      := $(TARGET_DIR)/release/rdspan
CARGOFLAGS := $(if $(FEATURES),--features $(FEATURES),)

.PHONY: all build install uninstall check
all: build

build:
	cargo build --release -p rdspan $(CARGOFLAGS)

install: build
	install -Dm755 $(BIN) $(DESTDIR)$(PREFIX)/bin/rdspan
	install -Dm644 data/$(APPID).desktop $(DESTDIR)$(PREFIX)/share/applications/$(APPID).desktop
	install -Dm644 data/$(APPID).xml $(DESTDIR)$(PREFIX)/share/mime/packages/$(APPID).xml
	install -Dm644 data/$(APPID).metainfo.xml $(DESTDIR)$(PREFIX)/share/metainfo/$(APPID).metainfo.xml
	install -Dm644 data/icons/$(APPID).svg $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/$(APPID).svg
	for s in 48 128 256; do \
	  install -Dm644 data/icons/$(APPID)-$$s.png $(DESTDIR)$(PREFIX)/share/icons/hicolor/$${s}x$${s}/apps/$(APPID).png; \
	done
	install -Dm644 LICENSE $(DESTDIR)$(PREFIX)/share/licenses/rdspan/LICENSE
	@if [ -z "$(DESTDIR)" ]; then \
	  update-desktop-database $(PREFIX)/share/applications 2>/dev/null || true; \
	  update-mime-database $(PREFIX)/share/mime 2>/dev/null || true; \
	  gtk-update-icon-cache -q -t $(PREFIX)/share/icons/hicolor 2>/dev/null || true; \
	fi

uninstall:
	rm -f $(DESTDIR)$(PREFIX)/bin/rdspan
	rm -f $(DESTDIR)$(PREFIX)/share/applications/$(APPID).desktop
	rm -f $(DESTDIR)$(PREFIX)/share/mime/packages/$(APPID).xml
	rm -f $(DESTDIR)$(PREFIX)/share/metainfo/$(APPID).metainfo.xml
	rm -f $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps/$(APPID).svg
	rm -f $(DESTDIR)$(PREFIX)/share/icons/hicolor/48x48/apps/$(APPID).png
	rm -f $(DESTDIR)$(PREFIX)/share/icons/hicolor/128x128/apps/$(APPID).png
	rm -f $(DESTDIR)$(PREFIX)/share/icons/hicolor/256x256/apps/$(APPID).png
	rm -f $(DESTDIR)$(PREFIX)/share/licenses/rdspan/LICENSE
	-rmdir $(DESTDIR)$(PREFIX)/share/licenses/rdspan
	@if [ -z "$(DESTDIR)" ]; then \
	  update-desktop-database $(PREFIX)/share/applications 2>/dev/null || true; \
	  update-mime-database $(PREFIX)/share/mime 2>/dev/null || true; \
	fi

check:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets --all-features -- -D warnings
	cargo test --workspace
