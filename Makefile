SHELL := /bin/bash
.DEFAULT_GOAL := build

TEST_ARGS =

.PHONY: build test clean lint

build:
	@cargo build --release --bin hanzo --locked

test:
	@sh scripts/test-installer-strict.sh
	@bash scripts/test-release-publish.sh
	@HANZO_HERMETIC_TEST=1 HANZO_TELEMETRY=0 XDG_CACHE_HOME="$(CURDIR)/target/test-cache" cargo test --workspace --locked --no-fail-fast $(TEST_ARGS)

clean:
	@cargo clean

lint:
	@cargo clippy --locked --all-targets -- -D warnings
