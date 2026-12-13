CARGO ?= cargo
SDK_TOOLING ?= mise run sdk-tooling --

.DEFAULT_GOAL := check
.PHONY: help check check-source check-bindings check-distribution check-fast check-format check-rust \
	acceptance native prepare-native native-verify check-header generate-header lint lint-rust format \
	test-rust test-installed-consumers test-c clean

check-format check-rust lint-rust test-rust: export CARGO_EXECUTABLE := $(value CARGO)

help:
	@awk -F '|' -v default_target="$(.DEFAULT_GOAL)" '$$2 ~ /^ `make / { \
		command = $$2; sub(/^ `make /, "", command); sub(/` +$$/, "", command); \
		coverage = $$3; sub(/^ +/, "", coverage); sub(/ +$$/, "", coverage); gsub(/`/, "", coverage); \
		if (command == default_target) coverage = coverage " (default)"; \
		printf "%-25s %s\n", command, coverage; \
	}' docs/development.md

check: check-source
check-source: check-format lint-rust test-rust
check-bindings: lint test-c
check-distribution: check-source check-bindings test-installed-consumers
check-fast: check-format check-rust
acceptance: check-distribution

native: prepare-native
prepare-native:
	$(SDK_TOOLING) xcframework --ensure
native-verify:
	$(SDK_TOOLING) xcframework --verify
check-header:
	$(SDK_TOOLING) c-headers check
generate-header:
	$(SDK_TOOLING) c-headers generate

lint:
	env -u CARGO $(SDK_TOOLING) quality check
format:
	$(SDK_TOOLING) quality format
check-format:
	"$$CARGO_EXECUTABLE" fmt --all -- --check
lint-rust:
	"$$CARGO_EXECUTABLE" clippy --workspace --all-targets --locked --offline -- -D warnings
check-rust:
	"$$CARGO_EXECUTABLE" check --workspace --all-targets --locked --offline
test-rust:
	"$$CARGO_EXECUTABLE" test --workspace --locked --offline

test-c: prepare-native
	$(SDK_TOOLING) check-binding c
test-installed-consumers: prepare-native
	$(SDK_TOOLING) rust-c-consumers
clean:
	$(SDK_TOOLING) clean target .native-build build Artifacts
