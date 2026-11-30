.PHONY: help build test test-unit test-e2e test-e2e-aws test-runtime test-runtime-release lint ci coverage coverage-unit coverage-e2e \
	test-setup-provision test-setup-await-active test-setup-seed test-teardown \
	test-setup-provision-gateway test-teardown-gateway \
	test-setup-provision-jwt-gateway test-teardown-jwt-gateway test-teardown-infra

SETUP = cargo run -q -p stash-tests --bin stash-tests-setup --

help:
	@echo 'build         lint, build the stash binary, and link it into ~/.cargo/bin'
	@echo 'test          run unit + e2e tests'
	@echo 'test-unit     run unit tests only'
	@echo 'test-e2e      run e2e tests only'
	@echo 'test-e2e-aws  run all e2e tests in the account of AWS_PROFILE, with resources it makes'
	@echo 'test-runtime          run the critical-path AgentCore Runtime integration test'
	@echo 'test-runtime-release  run all AgentCore Runtime release-gate integration tests'
	@echo 'lint          rustfmt --check + clippy + unused deps + advisories'
	@echo 'ci            lint + build + test'
	@echo 'coverage      unit and e2e coverage, one HTML report each (needs cargo-llvm-cov)'
	@echo 'coverage-unit unit coverage only'
	@echo 'coverage-e2e  e2e coverage only; `make -j2 coverage-unit coverage-e2e` runs both at once'
	@echo 'test-setup-provision     create the test memory resource (prints env vars)'
	@echo 'test-setup-await-active  wait for $$STASH_TEST_MEMORY_ID to become ACTIVE'
	@echo 'test-setup-seed          write the fixture records into it'
	@echo 'test-teardown            delete the test memory resource'
	@echo 'test-setup-provision-gateway  front it with a gateway (prints env vars)'
	@echo 'test-teardown-gateway         delete $$STASH_TEST_GATEWAY_ID'
	@echo 'test-setup-provision-jwt-gateway  make the gateway that checks a bearer token (prints env vars)'
	@echo 'test-teardown-jwt-gateway         delete $$STASH_TEST_JWT_GATEWAY_ID'
	@echo 'test-teardown-infra           delete the roles, bucket, and knowledge base that test-e2e-aws keeps'

build: lint
	cargo build -p stash-cli
	ln -sfnv "$(CURDIR)/target/debug/stash" "$${CARGO_HOME:-$$HOME/.cargo}/bin/stash"

test: test-unit test-e2e

test-unit:
	cargo test --workspace --exclude stash-tests --no-fail-fast
	PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover \
	  -s examples/agentcore-runtime/claude-code-harness/tests -v
	PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover \
	  -s examples/agentcore-runtime/strands-sdk/tests -v

# The e2e test binaries, one for each folder of crates/stash-tests/tests. Each
# runs in its own process with its own scratch directories, so E2E_RUN runs
# them at the same time: the suite takes as long as the slowest binary, not the
# sum of them. Each line of a binary's output starts with its name, and its exit
# status follows as `cargo-exit=<status>`. Every binary runs to its end, also
# after another fails. $(1) is more arguments of the test binaries.
E2E_BINARIES = core harness sources workflow
E2E_RUN = if cargo test -p stash-tests --no-run 2>&1; then \
	  for b in $(E2E_BINARIES); do \
	    { cargo test -p stash-tests --test $$b --no-fail-fast -- $(1) 2>&1; echo "cargo-exit=$$?"; } \
	      | awk -v b="$$b" '{ print "[" b "] " $$0; fflush() }' & \
	  done; wait; \
	else echo "[build] cargo-exit=101"; fi

# Prints the output of E2E_RUN, and exits 1 if a binary failed.
E2E_STATUS = { print } /cargo-exit=/ { sub(/.*cargo-exit=/, ""); if ($$0 != 0) rc = 1 } END { exit rc }

test-e2e: build
	@{ $(call E2E_RUN,); } | awk '$(E2E_STATUS)'

test-runtime:
	@./scripts/test-runtime.sh

test-runtime-release:
	@./scripts/test-runtime.sh release

# The whole e2e suite as CI runs it, in the AWS account of the shell. The first
# run in an account creates the gateway role and the test knowledge base, and
# later runs use them again (test-teardown-infra deletes them). Each run makes
# its own memory and gateway. The aws-context test needs a context graph that
# no step makes: export STASH_TEST_CONTEXT_GRAPH_ID with the id of a graph over
# the Harbor Mutual claims tables of lib/context-graph in the test-infra
# package. The bearer-token tests need the identity provider of the
# TestJwtAuthStack test-infra stack: export each STASH_TEST_JWT_<NAME> with its
# output of that name (DISCOVERY_URL, TOKEN_ENDPOINT, CLIENT_ID, SCOPE,
# CLIENT_SECRET_ARN). `step` exports the ids that a step prints, also when the step fails
# after it printed one, so the EXIT trap can delete it. The
# ids, the ARNs, and the test output go only to the shell and the terminal, and
# never to a file. A skipped test did not run, so a skip fails.
test-e2e-aws: build
	@command -v claude > /dev/null || { echo "claude is not on PATH; the agent tests need it"; exit 1; }; \
	[ -n "$${STASH_TEST_CONTEXT_GRAPH_ID:-}" ] || { echo "STASH_TEST_CONTEXT_GRAPH_ID is not set; the aws-context test needs it (see the comment of test-e2e-aws)"; exit 1; }; \
	[ -n "$${STASH_TEST_JWT_CLIENT_SECRET_ARN:-}" ] || { echo "STASH_TEST_JWT_CLIENT_SECRET_ARN is not set; the bearer-token tests need the STASH_TEST_JWT_* variables (see the comment of test-e2e-aws)"; exit 1; }; \
	set -u; \
	step() { out=$$($(SETUP) "$$1"); rc=$$?; [ -z "$$out" ] || export $$out; return $$rc; }; \
	trap '$(SETUP) teardown-jwt-gateway; $(SETUP) teardown-gateway; $(SETUP) teardown' EXIT; \
	trap 'exit 130' INT TERM; \
	step ensure-infra && step provision && \
	$(SETUP) await-active && $(SETUP) seed && \
	step provision-gateway && step provision-jwt-gateway || exit 1; \
	{ $(call E2E_RUN,--nocapture); } | awk '$(E2E_SUMMARY)'

# Prints the suite as it runs, then its result lines again. It exits 1 when a
# test binary failed or a test skipped.
E2E_SUMMARY = /cargo-exit=/ { sub(/.*cargo-exit=/, ""); if ($$0 != 0) rc = 1; next } { print } \
	/^test result|FAILED|panicked|skipping:/ { summary = summary $$0 "\n" } /skipping:/ { skipped++ } \
	END { printf "\n%s", summary; if (rc != 0) exit rc; if (skipped) { print "a test skipped, so the suite did not run in full"; exit 1 } }

# show-env instruments `cargo build` and the tests together, because the e2e
# tests run the stash binary, which `cargo llvm-cov test` does not build. Each
# suite builds in its own dir: a report reads every instrumented binary in its
# dir, so with one dir the e2e report shows the `#[cfg(test)]` code of the unit
# tests as never run. Both reports leave out code that only tests compile.
COVERAGE_REPORT = cargo llvm-cov report --html \
	--ignore-filename-regex '(stash-tests/|/tests/|/tests\.rs$$|/testing(\.rs$$|/)|/stub\.rs$$)' \
	--output-dir

# Starts a coverage run of suite $(1) in target/coverage/$(1)-build, in a
# subshell, so that its environment does not reach the other suite.
COVERAGE_RUN = export CARGO_TARGET_DIR=target/coverage/$(1)-build && \
	eval "$$(cargo llvm-cov show-env --sh)" && \
	cargo llvm-cov clean --workspace && \
	cargo build -p stash-cli

# The tests in crates/stash-cli/tests run the stash binary, as the e2e tests
# do, so the e2e report counts them as well.
coverage-unit:
	( $(call COVERAGE_RUN,unit) && \
	  { cargo test --workspace --exclude stash-tests --no-fail-fast; rc=$$?; \
	    $(COVERAGE_REPORT) target/coverage/unit; \
	    echo "unit: target/coverage/unit/html/index.html"; exit $$rc; } )

coverage-e2e:
	( $(call COVERAGE_RUN,e2e) && \
	  { { $(call E2E_RUN,); } | awk '$(E2E_STATUS)'; rc=$$?; \
	    cargo test -p stash-cli --test '*' --no-fail-fast || rc=1; \
	    $(COVERAGE_REPORT) target/coverage/e2e; \
	    echo "e2e:  target/coverage/e2e/html/index.html"; exit $$rc; } )

# Both reports, also when the first suite fails.
coverage:
	@unit=0; e2e=0; \
	$(MAKE) --no-print-directory coverage-unit || unit=1; \
	$(MAKE) --no-print-directory coverage-e2e || e2e=1; \
	[ $$unit -eq 0 ] && [ $$e2e -eq 0 ]

test-setup-provision:
	@$(SETUP) provision

test-setup-await-active:
	@$(SETUP) await-active

test-setup-seed:
	@$(SETUP) seed

test-teardown:
	@$(SETUP) teardown

test-setup-provision-gateway:
	@$(SETUP) provision-gateway

test-teardown-gateway:
	@$(SETUP) teardown-gateway

test-setup-provision-jwt-gateway:
	@$(SETUP) provision-jwt-gateway

test-teardown-jwt-gateway:
	@$(SETUP) teardown-jwt-gateway

test-teardown-infra:
	@$(SETUP) teardown-infra

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo clippy -p stash-tests --all-targets --features runtime-tests -- -D warnings
	cargo machete
	cargo fetch --locked
	-cargo deny fetch db
	cargo deny --offline check advisories bans licenses sources
	@allow=$$(sed -n '/^allow = \[/,/^\]/p' deny.toml | grep -o '"[^"]*"'); \
	accepted=$$(sed -n '/^accepted = \[/,/^\]/p' about.toml | grep -o '"[^"]*"'); \
	[ -n "$$allow" ] && [ "$$allow" = "$$accepted" ] || { echo "the licenses that deny.toml allows and about.toml accepts differ"; exit 1; }

ci: build test
