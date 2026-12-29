.PHONY: check
check:
	nix fmt -- --ci
	cargo clippy --locked --all-targets -- -D warnings
	lake -d lean build --wfail
	leankeel --output text source check-source --config leankeel.toml --paths lean/LeanRustGen/Embed
	git diff --exit-code -- .leanfran lean
	@test -z "$$(git ls-files --others --exclude-standard -- .leanfran lean)"
	cargo test --locked

.PHONY: audit
audit:
	lake -d audit build --wfail

.PHONY: check-stateful check-fuzz
check-stateful check-fuzz:
	env -u NIX_BUILD_TOP cargo test --locked --test stateful_recovery -- --ignored --nocapture --test-threads=2
