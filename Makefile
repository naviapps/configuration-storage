CARGO ?= cargo
SWIFT ?= swift
SDK_TOOLING ?= mise run sdk-tooling --
SWIFT_FLAGS := -Xswiftc -warnings-as-errors

.DEFAULT_GOAL := check
.PHONY: help check check-source check-distribution check-fast check-rust check-swift \
	acceptance native prepare-native native-verify check-header generate-header lint lint-rust format \
	test test-rust test-managed test-distribution-tools test-consumer \
	test-installed-consumers test-c test-bindings test-native-bindings clean

# All binding modes write the same receipt. Run only the strongest requested mode.
override binding_targets := $(sort $(filter acceptance check-distribution test-bindings test-native-bindings test-c,$(MAKECMDGOALS)))
ifeq ($(binding_targets),test-c)
override binding_mode := --c-only
else ifeq ($(filter-out test-c,$(binding_targets)),test-native-bindings)
override binding_mode := --no-package
else
override binding_mode :=
endif

# Pass executable overrides as literal paths to the shell.
check-rust lint-rust test-rust: export CARGO_EXECUTABLE := $(value CARGO)
check-swift test: export SWIFT_EXECUTABLE := $(value SWIFT)
ifneq ($(origin DOTNET_BIN),undefined)
override DOTNET_BIN := $(value DOTNET_BIN)
export DOTNET_BIN
endif

help:
	@awk -F '|' -v default_target="$(.DEFAULT_GOAL)" '$$2 ~ /^ `make / { \
		command = $$2; sub(/^ `make /, "", command); sub(/` +$$/, "", command); \
		coverage = $$3; sub(/^ +/, "", coverage); sub(/ +$$/, "", coverage); gsub(/`/, "", coverage); \
		if (command == default_target) coverage = coverage " (default)"; \
		printf "%-25s %s\n", command, coverage; \
	}' docs/development.md

# Verification consumes the parent's artifact; it never builds one implicitly.
check: check-source test test-consumer

check-source: lint check-header lint-rust test-rust test-managed

check-distribution: test-distribution-tools test-bindings test-installed-consumers

# Iteration only: the complete runtime gate remains explicit below.
check-fast: lint check-rust check-swift

check-rust:
	"$$CARGO_EXECUTABLE" check --workspace --all-targets --locked --offline

check-swift:
	"$$SWIFT_EXECUTABLE" build --build-tests $(SWIFT_FLAGS)

# Uses the existing artifact; native rebuilds and Windows acceptance belong to the parent.
acceptance: check check-distribution

native:
	$(SDK_TOOLING) xcframework

prepare-native:
	@if ! [ -f Artifacts/native-build.json ] || ! $(SDK_TOOLING) xcframework --verify; then \
		$(SDK_TOOLING) xcframework; \
	fi

generate-header:
	$(SDK_TOOLING) c-headers generate

# Run cargo-machete's version probe in standalone mode.
lint:
	env -u CARGO $(SDK_TOOLING) quality check --dotnet

lint-rust:
	"$$CARGO_EXECUTABLE" clippy --workspace --all-targets --locked --offline -- -D warnings

test:
	"$$SWIFT_EXECUTABLE" test $(SWIFT_FLAGS)

test-consumer:
	$(SDK_TOOLING) swift-consumer

# Keep header preparation ordered when other checks share this invocation.
test-installed-consumers: | $(if $(filter-out test-installed-consumers,$(MAKECMDGOALS)),check-header)
	$(SDK_TOOLING) rust-c-consumers

test-rust:
	"$$CARGO_EXECUTABLE" test --workspace --locked --offline

test-c test-native-bindings: test-bindings

test-bindings:
	$(SDK_TOOLING) python -m distribution.verify_bindings $(binding_mode)

test-distribution-tools:
	$(SDK_TOOLING) python -m unittest discover -s distribution/tests -v

format:
	$(SDK_TOOLING) quality format --dotnet

ifneq ($(binding_targets),)
# Binding acceptance verifies the retained framework and declarations.
check-header native-verify: test-bindings
else
native-verify:
	$(SDK_TOOLING) xcframework --verify
ifneq ($(filter native-verify,$(MAKECMDGOALS)),)
# Native verification also checks the retained headers and module map.
check-header: native-verify
else
check-header:
	$(SDK_TOOLING) c-headers check
endif
endif

ifneq ($(filter-out test-c,$(binding_targets)),)
# The managed binding fixture runs both fake-native and native scenarios.
test-managed: test-bindings
else
test-managed:
	$(SDK_TOOLING) python -m distribution.verify_bindings --managed-only
endif

clean:
	$(SDK_TOOLING) clean target .build .native-build build \
		bindings/dotnet/src/NaviApps.ConfigurationStorage/bin \
		bindings/dotnet/src/NaviApps.ConfigurationStorage/obj \
		bindings/dotnet/tests/ConfigurationStorage.Tests/bin \
		bindings/dotnet/tests/ConfigurationStorage.Tests/obj
