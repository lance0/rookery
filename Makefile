PREFIX ?= /usr/local
BINDIR = $(PREFIX)/bin
SYSTEMD_DIR = /etc/systemd/system
# `install` needs root to write /usr/local/bin and /etc/systemd/system, so it is
# normally run under sudo -- where `whoami` is root and $(HOME) is /root. Baking
# those into the unit makes the daemon run as root and look for config in
# /root/.config/rookery, which does not exist; it then crash-loops until systemd
# gives up with "start request repeated too quickly".
#
# SUDO_USER is the invoking user, so prefer it. Falling back to `whoami` keeps a
# non-sudo install (a custom PREFIX in $HOME) working.
SERVICE_USER ?= $(or $(SUDO_USER),$(shell whoami))
# Likewise the invoking user's home, not root's.
SERVICE_HOME ?= $(shell getent passwd $(SERVICE_USER) | cut -d: -f6)

# HF_HOME for the unit. Container backends bind-mount it, so a wrong value hides
# every model on the box. sudo resets the environment, so HF_HOME is normally
# unset here, and defaulting it blindly bakes ~/.cache/huggingface into the unit
# even when the models live elsewhere. Resolved at install time, first match wins:
#   1. HF_HOME on the make command line (or in make's environment)
#   2. the value in the already-installed unit, so a reinstall never changes it
#   3. SERVICE_USER's login environment, under sudo only: zsh reads ~/.zshenv,
#      bash ~/.bash_profile or ~/.profile (not ~/.bashrc, which a
#      non-interactive login shell skips)
#   4. SERVICE_USER's ~/.cache/huggingface
# A shell snippet rather than a make variable, so the sudo lookup runs only on
# install. It sets $$hf_home and $$hf_src for the rest of the recipe line.
UNIT_PATH = $(DESTDIR)$(SYSTEMD_DIR)/rookery.service
RESOLVE_HF_HOME = hf_home='$(HF_HOME)'; hf_src='$(origin HF_HOME)'; \
	if [ -z "$$hf_home" ] && [ -f '$(UNIT_PATH)' ]; then \
		hf_home=$$(sed -n 's/^Environment="\{0,1\}HF_HOME=\([^"]*\)"\{0,1\}[[:space:]]*$$/\1/p' '$(UNIT_PATH)' | tail -n 1); \
		hf_src='existing $(UNIT_PATH)'; \
	fi; \
	if [ -z "$$hf_home" ] && [ -n '$(SUDO_USER)' ]; then \
		hf_home=$$(sudo -u '$(SERVICE_USER)' -i printenv HF_HOME </dev/null 2>/dev/null | tail -n 1); \
		case "$$hf_home" in /*) hf_src="$(SERVICE_USER)'s login environment" ;; *) hf_home= ;; esac; \
	fi; \
	if [ -z "$$hf_home" ]; then \
		hf_home='$(if $(SERVICE_HOME),$(SERVICE_HOME),$(HOME))/.cache/huggingface'; hf_src='default'; \
	fi

# Only the install steps need root. Building under sudo breaks three ways at once:
# trunk lives in the invoking user's ~/.cargo/bin and is not on root's PATH, HOME
# becomes /root so cargo uses a different (empty) registry and re-downloads the
# world, and every artifact left in target/ ends up root-owned, so the next
# ordinary `cargo build` fails on permissions. Drop back to the invoking user for
# anything that compiles. Empty when not under sudo, where the commands run as-is.
# An explicit minimal PATH rather than $(PATH): inheriting the caller's would drag
# in whatever happens to be in their shell, which is neither reproducible nor
# portable. cargo and trunk both live in ~/.cargo/bin.
RUNAS = $(if $(SUDO_USER),sudo -u $(SERVICE_USER) env HOME=$(SERVICE_HOME) PATH=$(SERVICE_HOME)/.cargo/bin:/usr/local/bin:/usr/bin:/bin,)

.PHONY: build install uninstall enable disable restart dashboard clean test chaos-test

# NOTE: `build` does NOT rebuild the dashboard. rookeryd embeds
# crates/rookery-dashboard/dist via include_dir!, and that crate is excluded from
# the workspace, so a plain cargo build silently ships whatever dist/ is committed.
# Use `make dashboard` after changing dashboard source, or `make install` which
# does it for you.
build:
	$(RUNAS) cargo build --release

# --remap-path-prefix keeps absolute build paths out of the artifact. dist/ is
# committed (rookeryd embeds it via include_dir!) and rustc bakes source paths
# into dependency panic messages, so without this the checked-in bundle carries
# the build machine's directory layout.
dashboard:
	cd crates/rookery-dashboard && \
	$(RUNAS) RUSTFLAGS="--remap-path-prefix=$(SERVICE_HOME)/.cargo/registry=/cargo/registry --remap-path-prefix=$(SERVICE_HOME)/.rustup=/rustup --remap-path-prefix=$(CURDIR)=/build $$RUSTFLAGS" \
	trunk build --release
	@# Trigger re-embed into daemon binary
	touch crates/rookery-daemon/src/routes.rs
	$(RUNAS) cargo build --release -p rookery-daemon

install: dashboard build
	install -d $(DESTDIR)$(BINDIR)
	install -d $(DESTDIR)$(SYSTEMD_DIR)
	@# Install via temp + rename: mv(1) within a filesystem is an atomic rename(2),
	@# so the path is never absent or partial and a running daemon keeps its old
	@# inode. Writing over the live binary in place would fail with ETXTBSY.
	install -m 755 target/release/rookeryd $(DESTDIR)$(BINDIR)/rookeryd.new
	mv -f $(DESTDIR)$(BINDIR)/rookeryd.new $(DESTDIR)$(BINDIR)/rookeryd
	install -m 755 target/release/rookery $(DESTDIR)$(BINDIR)/rookery.new
	mv -f $(DESTDIR)$(BINDIR)/rookery.new $(DESTDIR)$(BINDIR)/rookery
	@echo "Installed rookeryd and rookery to $(BINDIR)"
	@# Generate systemd unit from template. One shell, so HF_HOME is read from
	@# the old unit before the new one replaces it.
	@set -e; $(RESOLVE_HF_HOME); \
	sed \
		-e 's|@BINDIR@|$(BINDIR)|g' \
		-e 's|@USER@|$(SERVICE_USER)|g' \
		-e "s|@HF_HOME@|$$hf_home|g" \
		rookery.service.in > rookery.service.generated; \
	install -m 644 rookery.service.generated $(UNIT_PATH); \
	rm -f rookery.service.generated; \
	echo "Installed rookery.service to $(SYSTEMD_DIR)"; \
	echo "  User=$(SERVICE_USER)"; \
	echo "  HF_HOME=$$hf_home  (from $$hf_src)"; \
	if [ ! -d "$$hf_home" ]; then \
		echo "  WARNING: $$hf_home does not exist. Container backends will"; \
		echo "    bind-mount an empty directory until models are downloaded there."; \
	fi
	@echo ""
	@echo "  ^ check both. The daemon reads config from ~USER/.config/rookery and"
	@echo "    bind-mounts HF_HOME for container backends; wrong values crash-loop"
	@echo "    or hide your models. A reinstall keeps the unit's HF_HOME. Override with:"
	@echo "      sudo make install SERVICE_USER=you HF_HOME=/path/to/models"
	@echo ""
	@echo "Next steps:"
	@echo "  sudo systemctl daemon-reload   # REQUIRED: the unit changed on disk"
	@echo "  sudo systemctl restart rookery"

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/rookeryd
	rm -f $(DESTDIR)$(BINDIR)/rookery
	rm -f $(DESTDIR)$(SYSTEMD_DIR)/rookery.service
	@echo "Uninstalled rookery"

enable:
	systemctl daemon-reload
	systemctl enable --now rookery

disable:
	systemctl disable --now rookery

restart:
	systemctl restart rookery

test:
	cargo test --workspace

chaos-test:
	./tests/chaos/run-all.sh

clean:
	cargo clean
