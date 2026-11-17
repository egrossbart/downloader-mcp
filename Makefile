BIN := target/release/downloader-mcp

.PHONY: fmt lint test release smoke check

fmt:
	cargo fmt --check

lint:
	cargo clippy --all-targets -- -D warnings

# Unit tests plus the audio and video round-trips. Video tests skip themselves
# when ffmpeg or libx264 is unavailable.
test:
	cargo test

release:
	cargo build --release
	@ls -lh $(BIN)

# End-to-end through the real binary: handshake, tool list, health.
smoke:
	cargo build --release
	@python3 scripts/smoke.py

check: fmt lint test
