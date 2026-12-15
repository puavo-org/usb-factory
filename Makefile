# SPDX-License-Identifier: GPL-2.0-or-later
# Copyright (c) Opinsys Oy 2025-2026

PREFIX ?= /usr
BINDIR ?= $(PREFIX)/bin
MANDIR ?= $(PREFIX)/share/man
UNITDIR ?= $(PREFIX)/lib/systemd/system
SYSUSERSDIR ?= $(PREFIX)/lib/sysusers.d
CARGO ?= cargo
GH ?= gh
CONTAINER ?= $(if $(filter Darwin,$(shell uname -s)),container,docker)
PLATFORMS ?=
INSTALL ?= install
RM ?= rm -f

UNITS := usb-factory.service usb-factory.socket

.PHONY: default help all release clippy test format ci package publish install uninstall clean

default: help

help: ## Show this help
	@awk -F ':[^#]*## ?' '/^[a-z_-]+:[^#]*##/{printf "  make %-20s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

all: ## Build the debug binary
	$(CARGO) build

release: ## Build the release binary
	$(CARGO) build --release

clippy: ## Lint with clippy
	$(CARGO) clippy --all-targets -- -D warnings
	$(CARGO) clippy --all-targets --features selftest -- -D warnings

test: ## Run the daemon selftest without USB hardware
	$(CARGO) run --features selftest -- selftest

format: ## Format the source tree
	$(CARGO) fmt --all

ci: ## Check the host build and, on macOS, the Linux build
	CARGO="$(CARGO)" CONTAINER="$(CONTAINER)" ./scripts/ci.sh

package: ## Build local release artifacts from HEAD (PLATFORMS selects targets)
	CARGO="$(CARGO)" CONTAINER="$(CONTAINER)" PLATFORMS="$(PLATFORMS)" ./scripts/package.sh

publish: ## Publish all verified packages to GitHub (GH_REPO=OWNER/REPO)
	CARGO="$(CARGO)" GH="$(GH)" ./scripts/publish.sh "$$VERSION"

install: ## Install the binary, man page and systemd units
	$(INSTALL) -D -m 755 target/release/usb-factory $(DESTDIR)$(BINDIR)/usb-factory
	$(INSTALL) -D -m 644 man/man8/usb-factory.8 $(DESTDIR)$(MANDIR)/man8/usb-factory.8
	$(INSTALL) -D -m 644 systemd/usb-factory.sysusers $(DESTDIR)$(SYSUSERSDIR)/usb-factory.conf
	$(foreach unit,$(UNITS),$(INSTALL) -D -m 644 systemd/$(unit) $(DESTDIR)$(UNITDIR)/$(unit);)

uninstall: ## Remove the installed binary, man page and systemd units
	$(RM) $(DESTDIR)$(BINDIR)/usb-factory
	$(RM) $(DESTDIR)$(MANDIR)/man8/usb-factory.8
	$(RM) $(DESTDIR)$(SYSUSERSDIR)/usb-factory.conf
	$(RM) $(addprefix $(DESTDIR)$(UNITDIR)/,$(UNITS))

clean: ## Remove build artifacts
	$(CARGO) clean
