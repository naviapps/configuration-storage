CARGO ?= cargo
SWIFT ?= swift
SDK_TOOLING ?= mise run sdk-tooling --
SWIFT_FLAGS := -Xswiftc -warnings-as-errors

.DEFAULT_GOAL := check
.PHONY: help check check-source check-distribution check-fast check-rust check-swift \
	acceptance native prepare-native native-verify check-header generate-header lint lint-rust format \
	test test-rust test-distribution-tools test-consumer test-installed-consumers test-c clean

check-rust lint-rust test-rust: export CARGO_EXECUTABLE := $(value CARGO)
check-swift test: export SWIFT_EXECUTABLE := $(value SWIFT)

help:
	@awk -F '|' -v default_target="$(.DEFAULT_GOAL)" '$$2 ~ /^ `make / { \
		command = $$2; sub(/^ `make /, "", command); sub(/` +$$/, "", command); \
		coverage = $$3; sub(/^ +/, "", coverage); sub(/ +$$/, "", coverage); gsub(/`/, "", coverage); \
		if (command == default_target) coverage = coverage " (default)"; \
		printf "%-25s %s\n", command, coverage; \
	}' docs/development.md

check: check-source test test-consumer
check-source: lint lint-rust test-rust test-c
check-distribution: test-distribution-tools test-c test-installed-consumers
check-fast: lint check-rust check-swift
acceptance: check check-distribution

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
lint-rust:
	"$$CARGO_EXECUTABLE" clippy --workspace --all-targets --locked --offline -- -D warnings
check-rust:
	"$$CARGO_EXECUTABLE" check --workspace --all-targets --locked --offline
test-rust:
	"$$CARGO_EXECUTABLE" test --workspace --locked --offline

check-swift: prepare-native
	"$$SWIFT_EXECUTABLE" build --build-tests $(SWIFT_FLAGS)
test: prepare-native
	"$$SWIFT_EXECUTABLE" test $(SWIFT_FLAGS)
test-consumer: prepare-native
	$(SDK_TOOLING) swift-consumer
test-c: prepare-native
	$(SDK_TOOLING) check-binding c
test-installed-consumers: prepare-native
	$(SDK_TOOLING) rust-c-consumers
test-distribution-tools:
	$(SDK_TOOLING) python -m unittest discover -s distribution/tests -v

clean:
	$(SDK_TOOLING) clean target .build .native-build build Artifacts
