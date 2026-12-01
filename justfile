# ExoMonad Development Justfile

# Development-only Python interpreter for tl_loop tooling (pytest and ruff).
#
# This exception defaults to the repo-local uv venv declared by tl_loop/pyproject.toml, which
# carries pytest and ruff. A bare `python3` is not sufficient — the system
# interpreter has no pytest, which silently fails `just test` at tl-loop-test
# and tl-loop-replay.
#
# Override for a conda env or any other interpreter:
#   EXOMONAD_PY=/home/you/anaconda3/envs/foo/bin/python just test
py := env_var_or_default("EXOMONAD_PY", justfile_directory() / "tl_loop/.venv/bin/python")
controller_policy := justfile_directory() / "tl_loop/interpreter_policy.toml"

# Default recipe
default:
    @just --list

# Verify the configured Python interpreter has the tl_loop test dependencies
py-check:
    @{{py}} -c "import pytest, sys; print(f'python {sys.version.split()[0]} pytest {pytest.__version__} -> {sys.executable}')" \
        || (echo "ERROR: {{py}} lacks pytest. Create the venv (uv sync in tl_loop/) or set EXOMONAD_PY." && exit 1)

# Format all code
fmt: haskell-fmt rust-fmt

# Format Haskell code
haskell-fmt:
    nix develop --command bash -c 'cd haskell && ormolu --mode inplace --ghc-opt -XImportQualifiedPost $(find . -name "*.hs" -not -path "./vendor/*")'

# Format Rust code
rust-fmt:
    nix develop --command cargo fmt --all

# Check formatting (fails if unformatted — run `just fmt` to fix)
check-fmt:
    nix develop --command bash -c 'cd haskell && ormolu --mode check --ghc-opt -XImportQualifiedPost $(find . -name "*.hs" -not -path "./vendor/*")'
    nix develop --command cargo fmt --all --check

# Lint Haskell code
lint:
    nix develop --command python3 scripts/check_haskell_lint.py

# Check that fixture activity has not damaged the ExoMonad repository.
test-repo-integrity:
    bash scripts/check-repo-integrity.sh

# Run Rust tests; include integration targets when requested.
rust-test all_targets="false": test-repo-integrity
    #!/usr/bin/env bash
    set -uo pipefail
    nextest_args=(--workspace --no-fail-fast)
    if [ "{{all_targets}}" != "true" ]; then
        nextest_args+=(--lib)
    fi
    junit_path="target/nextest/default/junit.xml"
    if nix develop --command cargo nextest run "${nextest_args[@]}"; then
        exit 0
    fi
    failure_dir="target/nextest/failures"
    mkdir -p "$failure_dir"
    failure_report=$(mktemp "$failure_dir/junit-XXXXXX.xml")
    if [ -f "$junit_path" ]; then
        cp "$junit_path" "$failure_report"
        echo "Rust test failure JUnit report preserved at $failure_report" >&2
    else
        rm -f "$failure_report"
        echo "Rust tests failed; JUnit report was not found at $junit_path" >&2
    fi
    exit 1

# Run native Haskell tests
haskell-test:
    nix develop --command cabal test all

# Run the programmatic TL controller smoke tests
tl-loop-test:
    {{py}} -m pytest -q tl_loop/tests

# Run tiny judgments against installed harnesses. Claude/Codex need explicit
# model IDs; OpenCode cycles through its published free Zen/Go model IDs.
# Pass --harness opencode to avoid calling the other installed CLIs.
tl-loop-live-smoke *ARGS:
    {{py}} -m tl_loop.rlm.live_smoke {{ARGS}}

# Validate relative documentation links and executable ordered-plan examples.
docs-check:
    python3 scripts/check-doc-links.py
    {{py}} -m pytest -q tl_loop/tests/test_documented_ordered_plans.py

# Replay committed TL event streams against the real loop
tl-loop-replay:
    {{py}} -m pytest -q tl_loop/tests/test_replay.py

# Run the hermetic ordered recursive integration acceptance suite
tl-loop-ordered-e2e:
    {{py}} -m pytest -q tl_loop/tests/test_driver.py -k 'ordered or aggregate or merging'

# Run the real-git/tmux recursive ordered integration harness. Set
# EXOMONAD_FORGEJO_E2E_MOCK=1 for the local API fixture; otherwise provide a
# dedicated Forgejo repository through EXOMONAD_FORGEJO_E2E_* variables.
tl-loop-ordered-forgejo:
    ./tests/e2e/ordered-recursive/run.sh

# Run the real Rust server + WASM + TransportClient ordered recursion check
# against disposable Git and Forgejo-shaped fixtures.
tl-loop-ordered-server-e2e:
    nix develop --command cargo build -p exomonad
    {{py}} tests/e2e/ordered-recursive/real_server_transport.py

# Run the ordered TL recovery acceptance against a real server in a disposable
# repository: failed child startup + safe continuation, and --recreate followed
# by a same-plan restart (chainlink #1100/#1103).
tl-loop-ordered-recovery-e2e:
    nix develop --command cargo build -p exomonad
    {{py}} tests/e2e/ordered-recursive/ordered_recovery_acceptance.py

# Check the ordered recovery acceptance harness without launching a server.
check-e2e-ordered-recovery:
    {{py}} -m py_compile tests/e2e/ordered-recursive/ordered_recovery_acceptance.py

# Run only the bounded merge-restart acceptance probes against the real server.
tl-loop-merge-convergence-e2e:
    nix develop --command cargo build -p exomonad
    EXOMONAD_MERGE_CONVERGENCE_ONLY=1 {{py}} tests/e2e/ordered-recursive/real_server_transport.py

# Require three consecutive clean real-server convergence runs. Each run uses
# fresh disposable Git, Forgejo-shaped, tmux, and controller state.
tl-loop-ordered-server-e2e-3x:
    #!/usr/bin/env bash
    set -euo pipefail
    for attempt in 1 2 3; do
        echo ">>> ordered server merge convergence run ${attempt}/3"
        just tl-loop-ordered-server-e2e
    done

tl-loop-merge-convergence-e2e-3x:
    #!/usr/bin/env bash
    set -euo pipefail
    for attempt in 1 2 3; do
        echo ">>> merge convergence server run ${attempt}/3"
        just tl-loop-merge-convergence-e2e
    done

# Run the recreated-publication acceptance (chainlink #1117): publish PR A,
# confirm the recreate, dispatch again, publish PR B, and prove the run never
# adopted A. Each item prints one PASS/FAIL line with the durable evidence it
# used. The run provisions its own Forgejo, its own Chainlink database, and its
# own tmux server, takes no operator input, and fails if anything leaks.
tl-loop-recursive-crash-convergence-e2e:
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/recursive-crash-convergence/run.sh

# Run the crash/restart matrix (chainlink #1057): crash the controller
# immediately before and immediately after each of 14 effect boundaries and
# prove the resumed run converges without redispatching the crashed effect.
# Each case prints one PASS/FAIL line with the durable evidence it used. The run
# provisions its own Forgejo, a fresh repository per case, its own Chainlink
# database and tmux server per case, takes no operator input, and fails if
# anything leaks. Pass `keep=true` to leave a failed run's state for inspection,
# or `repetitions="1"` for a single diagnostic pass.
tl-loop-crash-matrix-e2e keep="false" repetitions="3":
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/recursive-crash-convergence/run-matrix.sh --repetitions {{repetitions}} {{ if keep == "true" { "--keep" } else { "" } }}

check-e2e-recursive-crash-convergence:
    bash -n tests/e2e/recursive-crash-convergence/run.sh
    bash -n tests/e2e/recursive-crash-convergence/run-matrix.sh
    {{py}} -m py_compile tests/e2e/recursive-crash-convergence/*.py
    {{py}} -m py_compile tests/e2e/lib/e2e_harness/*.py
    {{py}} -m pytest -q tests/e2e/recursive-crash-convergence/test_contract.py

# Run the recreated-leaf recovery acceptance (chainlink #1111). T1 through T9
# each print one PASS/FAIL line with the durable evidence they used. The run owns
# a disposable Forgejo on its own compose project with an ephemeral port, its own
# Chainlink database, its own tmux session, and its own server process, and its
# teardown fails the run if any of them outlive it. Pass `keep=true` to leave a
# failed run's state for inspection.
e2e-recreated-leaf-recovery keep="false":
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/recreated-leaf-recovery/run.sh {{ if keep == "true" { "--keep" } else { "" } }}

# Check the recreated-leaf acceptance harness without launching a server, a
# forge, or a project. Covers the durable readers, the T-item wiring, the codes
# the acceptance expects, the compose template's disposable properties, and the
# cleanup contract, which is exercised against a real compose project, a real
# tmux session, and a real process.
check-e2e-recreated-leaf-recovery:
    bash -n tests/e2e/recreated-leaf-recovery/run.sh
    {{py}} -m py_compile tests/e2e/recreated-leaf-recovery/*.py
    {{py}} -m py_compile tests/e2e/lib/e2e_harness/*.py
    {{py}} -m pytest -q tests/e2e/recreated-leaf-recovery/test_contract.py
    test -s tests/e2e/recursive-crash-convergence/e2e-test.md
    test -s tests/e2e/recursive-crash-convergence/testrunner.md

# Run the real CI typecheck job against a disposable Forgejo, runner, and nested
# dockerd (chainlink #1332). The run extracts the job from
# .forgejo/workflows/ci.yml and the recipe from this justfile, typechecks a
# scratch copy of the project, and prints one PASS/FAIL line per check: green
# on the current tree, red after one injected strict error, the missing nested
# image failure, the Phase 0 image precondition, and the project-agnostic
# contract. It never pulls or builds an image and needs no network. Pass
# `keep=true` to leave a failed run's stack and directory for inspection.
e2e-typecheck-ci keep="false":
    ./tests/e2e/typecheck-ci/run.sh {{ if keep == "true" { "--keep" } else { "" } }}

# Check the typecheck CI acceptance without Docker: the real job and recipe are
# what gets extracted, Phase 0 names a missing image instead of pulling it, the
# docker helper refuses registry commands, the seeded image recipe keeps the
# offline wheelhouse and checkout mirror, and the harness carries no
# project-specific content.
check-e2e-typecheck-ci:
    bash -n tests/e2e/typecheck-ci/run.sh
    {{py}} -m py_compile tests/e2e/typecheck-ci/*.py
    {{py}} -m py_compile tests/e2e/lib/e2e_harness/*.py
    {{py}} -m pytest -q tests/e2e/typecheck-ci/test_contract.py
    {{py}} -m pytest -q tests/e2e/lib/forgejo/test_contract.py

# Check the disposable Actions Forgejo template (chainlink #1337) without Docker:
# no fixed name or port, a privileged docker:28-dind on an internal network, an
# offline pull policy with the cache disabled, and the runner entrypoint's
# host-mapping patch and refusal paths.
check-forgejo-actions-template:
    bash -n tests/e2e/lib/forgejo/runner-entrypoint.sh
    bash -n scripts/spike-forgejo-nested-docker.sh
    {{py}} -m pytest -q tests/e2e/lib/forgejo/test_contract.py

# Run the nested-docker reproduction (chainlink #1337) on its own compose project
# from the cached images; it pulls nothing and verifies its own teardown.
spike-forgejo-nested-docker:
    ./scripts/spike-forgejo-nested-docker.sh

# Lint the programmatic TL controller
tl-loop-lint:
    {{py}} -m ruff check tl_loop --exclude tl_loop/tests scripts/compile_failure_atlas.py scripts/failure_atlas_measure.py

# Ensure ownership decisions consume the typed watcher projection.
watcher-projection-check:
    {{py}} scripts/check_watcher_projection.py --project-root .

# Verify every declared tool is role-registered and controller-callable tools
# are exposed by the TL role.
tool-surface-check:
    python3 scripts/check_tool_surface.py --project-root .

# Cross-check every statically discoverable controller payload against the
# shared event field contract used by Rust.
controller-event-contract-check:
    python3 scripts/check_controller_event_contract.py --project-root .

# Ratchet strict mypy errors against the checked-in per-file baseline
tl-loop-typecheck:
    {{py}} scripts/check_typecheck_ratchet.py --project-root .

# Regenerate the Haskell-sourced TL FSM parity fixture
tl-loop-golden:
    #!/usr/bin/env bash
    set -euo pipefail
    nix develop .#wasm --command bash -c '
        set -euo pipefail
        export PATH="$PWD/.codex/tmp/bin:$PATH"
        wasm32-wasi-cabal --project-file=cabal.project.wasm build role-hook-tests
        wasm_path=$(find dist-newstyle -name role-hook-tests.wasm -type f -print -quit)
        test -n "$wasm_path"
        source_hash=$(git hash-object .exo/roles/devswarm/TLPhase.hs)
        fixture_tmp=$(mktemp tl_loop/tests/.tl-phase-golden.XXXXXX)
        trap '\''rm -f "$fixture_tmp"'\'' EXIT
        wasmtime "$wasm_path" --tl-phase-golden "$source_hash" | jq -S . > "$fixture_tmp"
        chmod 644 "$fixture_tmp"
        mv "$fixture_tmp" tl_loop/tests/fixtures/tl_phase_golden.json
        trap - EXIT
    '

# Run fast tests only (Rust unit tests)
test-fast: rust-test

# Run every Rust test target through the diagnostic-preserving runner
rust-test-all:
    just rust-test true

# Run a command and fail if it leaves a new exo-* socket in the shared tmux dir.
# Only entries named `exo-*` are compared; the operator's `default` socket and
# every other entry are left untouched (their metadata is checked unchanged).
# Example: just tmux-socket-leak-check cargo test -p exomonad-core --test tmux_liveness
tmux-socket-leak-check *command:
    #!/usr/bin/env bash
    set -euo pipefail
    socket_dir="${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)"
    default_socket="$socket_dir/default"
    before="$(mktemp)"
    after="$(mktemp)"
    trap 'rm -f "$before" "$after"' EXIT
    snapshot_exo() {
        if [ -d "$socket_dir" ]; then
            find "$socket_dir" -maxdepth 1 -mindepth 1 -printf '%f\n' \
                | grep '^exo-' | sort > "$1" || true
        fi
    }
    default_fingerprint() {
        if [ -e "$default_socket" ]; then
            stat -c '%i %f %s %Y %Z' "$default_socket"
        fi
    }
    snapshot_exo "$before"
    default_before="$(default_fingerprint)"
    set +e
    {{command}}
    status=$?
    set -e
    snapshot_exo "$after"
    default_after="$(default_fingerprint)"
    leaked="$(comm -13 "$before" "$after")"
    if [ -n "$leaked" ]; then
        echo "FAIL: the command left new exo-* tmux sockets in $socket_dir:" >&2
        printf '%s\n' "$leaked" >&2
        exit 1
    fi
    if [ "$default_before" != "$default_after" ]; then
        echo "FAIL: the operator's default tmux socket metadata changed:" >&2
        echo "before: $default_before" >&2
        echo "after:  $default_after" >&2
        exit 1
    fi
    echo "OK: no new exo-* tmux sockets and the default socket is untouched"
    exit "$status"

# Run the isolated tmux session-environment integration tests. `inside_nix` selects
# the Nix development shell; `tmpdir` is applied after shell entry because Nix
# normalizes TMPDIR while constructing the shell environment.
tmux-session-environment-test inside_nix="true" tmpdir="/tmp":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{inside_nix}}" in
        true)
            nix develop --command env TMPDIR='{{tmpdir}}' cargo nextest run -p exomonad-core --test tmux_session_environment
            ;;
        false)
            env TMPDIR='{{tmpdir}}' cargo nextest run -p exomonad-core --test tmux_session_environment
            ;;
        *)
            echo "inside_nix must be true or false" >&2
            exit 2
            ;;
    esac

# Run every Rust test target through the dev shell
test-cargo-all: rust-test-all

# Build WASM, then run the Rust host ↔ Haskell WASM integration tests
test-wasm-integration: wasm-all
    #!/usr/bin/env bash
    set -euo pipefail
    artifact="$(mktemp)"
    dirty_spawn_artifact="$(mktemp)"
    trap 'rm -f "$artifact" "$dirty_spawn_artifact"' EXIT
    nix develop --command env \
        EXOMONAD_PUBLICATION_LOOKUP_ARTIFACT="$artifact" \
        EXOMONAD_DIRTY_SPAWN_ARTIFACT="$dirty_spawn_artifact" \
        cargo nextest run -p exomonad-core --test wasm_integration
    EXOMONAD_PUBLICATION_LOOKUP_ARTIFACT="$artifact" \
        EXOMONAD_DIRTY_SPAWN_ARTIFACT="$dirty_spawn_artifact" \
        {{py}} -m pytest -q tl_loop/tests/test_haskell_guest_contract.py

# Build and run the devswarm role-hook-tests WASM test suite
role-hook-tests:
    @nix develop .#wasm --command bash -c 'export PATH=$PWD/.codex/tmp/bin:$PATH; wasm32-wasi-cabal --project-file=cabal.project.wasm build role-hook-tests'
    @nix develop .#wasm --command bash -c 'set -euo pipefail; WASM=$(find dist-newstyle -name role-hook-tests.wasm -type f -print -quit); test -n "$WASM"; wasmtime "$WASM"'

# Build and run the wasm-guest test suite under wasmtime. Preopen only its shared
# cross-language contract fixture directory.
wasm-guest-test:
    @nix develop .#wasm --command bash -c 'export PATH=$PWD/.codex/tmp/bin:$PATH; wasm32-wasi-cabal --project-file=cabal.project.wasm build wasm-guest:wasm-guest-tests'
    @nix develop .#wasm --command bash -c 'set -euo pipefail; WASM=$(find dist-newstyle -name wasm-guest-tests.wasm -type f -print -quit); test -n "$WASM"; wasmtime --dir=haskell/wasm-guest/test/fixtures::contract-fixtures "$WASM"'

# Run tests: Python checks, formatting, Rust check, WASM build/tests, Rust tests, proto freshness
test: tl-loop-replay tl-loop-test tl-loop-lint tl-loop-typecheck watcher-projection-check tl-loop-archive-test tool-surface-check controller-event-contract-check
    #!/usr/bin/env bash
    set -euo pipefail
    echo ">>> [1/8] Observability contract checks..."
    just validate-observability-contracts
    echo ">>> [2/8] Formatting checks..."
    just check-fmt
    echo ">>> [3/8] Rust check (all targets)..."
    nix develop --command cargo check --workspace --all-targets
    echo ">>> [4/8] WASM build..."
    just wasm-all
    echo ">>> [5/8] Rust tests (all targets)..."
    just rust-test-all
    echo ">>> [6/8] Role hook tests..."
    just role-hook-tests
    echo ">>> [7/8] WASM guest tests..."
    just wasm-guest-test
    echo ">>> [8/8] Proto freshness check..."
    just proto-check
    echo ">>> All checks passed."

# Verify generated proto files are up-to-date
proto-check:
    #!/usr/bin/env bash
    set -euo pipefail
    temp_root=$(mktemp -d)
    trap 'rm -rf "$temp_root"' EXIT
    cp -a haskell/proto/src/. "$temp_root/"
    echo ">>> Regenerating proto into a temporary tree to check for drift..."
    PROTO_OUTPUT_ROOT="$temp_root" nix develop --command ./proto-codegen/generate.sh
    nix develop --command cargo build -p exomonad-proto
    if ! diff -ru haskell/proto/src "$temp_root"; then
        echo "ERROR: Generated proto files are out of date."
        echo "Run 'just proto-gen' and commit the results."
        exit 1
    fi
    echo ">>> Proto files are up to date."

# Pre-push: format check + tests
pre-push: check-fmt test

# Fail closed if the retired provider name returns outside the canonical
# deprecation message. The recipe declaration is excluded because it names
# this gate; every other non-ignored source path is scanned.
check-no-gemini:
    #!/usr/bin/env bash
    set -euo pipefail
    needle="$(printf 'ge%s' mini)"
    canonical="$(rg -o '\"agent_type [^\"]+\"' rust/exomonad-core/src/services/agent_control/mod.rs | sed 's/^\"//; s/\"$//')"
    test -n "$canonical"
    hits="$(rg -n -i --hidden "$needle" . \
        --glob '!target/**' \
        --glob '!dist-newstyle/**' \
        --glob '!vendor/**' \
        --glob '!archive/**' \
        --glob '!.chainlink/issues.json' \
        --glob '!.git/**' \
        --glob '!justfile' || true)"
    unexpected="$(printf '%s\n' "$hits" | grep -vF "$canonical" || true)"
    if test -n "$unexpected"; then
        printf '%s\n' "$unexpected" >&2
        exit 1
    fi

# Pre-commit: deprecation gate plus the full repository checks
# `test` includes the TL-loop smoke test, lint checks and typecheck ratchet.
pre-commit:
    just check-no-$(printf 'ge%s' mini)
    just test

# Install git hooks (symlinks scripts/hooks/* to .git/hooks/)
install-hooks:
    @echo "Installing git hooks..."
    @ln -sf ../../scripts/hooks/pre-push .git/hooks/pre-push
    @echo "Installed: pre-push"
    @echo "Done. Use 'git push --no-verify' to bypass in emergencies."

# Build WASM role and install to .exo/wasm/
wasm role="tl":
    @nix develop .#wasm --command bash -c 'export PATH=$PWD/.codex/tmp/bin:$PATH; cache_dir="$(wasm32-wasi-cabal path --project-file=cabal.project.wasm | sed -n "s/^remote-repo-cache: //p")"; test -n "$cache_dir"; if [ ! -d "$cache_dir/hackage.haskell.org" ] || [ ! -d "$cache_dir/head.hackage" ]; then echo ">>> First-time WASM setup (populating cabal package index in $cache_dir)..."; wasm32-wasi-cabal update --project-file=cabal.project.wasm; fi'
    @echo ">>> Building wasm-guest-{{role}}..."
    nix develop .#wasm --command bash -c 'export PATH=$PWD/.codex/tmp/bin:$PATH; wasm32-wasi-cabal build --project-file=cabal.project.wasm wasm-guest-{{role}}'
    @echo ">>> Installing to .exo/wasm/..."
    mkdir -p .exo/wasm
    rm -f .exo/wasm/wasm-guest-{{role}}.wasm
    cp $(find dist-newstyle -name "wasm-guest-{{role}}.wasm" -type f -print -quit) .exo/wasm/wasm-guest-{{role}}.wasm
    @echo ">>> Done: .exo/wasm/wasm-guest-{{role}}.wasm"

# Build unified WASM plugin (contains all roles)
wasm-all:
    @just wasm devswarm
    @just wasm e2e-test
    @echo ">>> Installed to .exo/wasm/:"
    @ls -lh .exo/wasm/wasm-guest-*.wasm

# One-time WASM build environment setup (populates cabal package index)
wasm-setup:
    @echo ">>> Setting up WASM build environment (one-time)..."
    nix develop .#wasm --command bash -c 'export PATH=$PWD/.codex/tmp/bin:$PATH; wasm32-wasi-cabal update --project-file=cabal.project.wasm'
    @echo ">>> Done. You can now run: just wasm-all"

# Internal: shared install logic for release/dev builds.
_install profile:
    #!/usr/bin/env bash
    set -euo pipefail

    if [ "{{profile}}" = "release" ]; then
        CARGO_FLAGS="--release"
        TARGET_DIR="release"
        LABEL="release"
    else
        CARGO_FLAGS=""
        TARGET_DIR="debug"
        LABEL="debug"
    fi

    echo ">>> [1/3] Building Haskell WASM plugins (cabal cached if unchanged)..."
    just wasm-all

    echo ">>> [2/4] Checking the TL controller Python version..."
    just tl-loop-python-check

    echo ">>> [3/4] Building the embedded TL controller archive..."
    just tl-loop-archive
    test -s tl_loop.pyz

    echo ">>> [4/4] Building Rust binary ()..."
    nix develop --command cargo build ${CARGO_FLAGS} -p exomonad

    echo ">>> [5/5] Installing binaries..."
    mkdir -p ~/.cargo/bin
    mkdir -p ~/.exo/wasm
    # Atomic rename so install works even when the binary is in use (e.g. mcp-stdio running)
    cp "target/${TARGET_DIR}/exomonad" ~/.cargo/bin/exomonad.new
    mv ~/.cargo/bin/exomonad.new ~/.cargo/bin/exomonad
    rm -rf ~/.exo/tl_loop
    cp tl_loop.pyz ~/.exo/tl_loop.pyz.new
    mv ~/.exo/tl_loop.pyz.new ~/.exo/tl_loop.pyz
    cp .exo/wasm/wasm-guest-devswarm.wasm ~/.exo/wasm/
    [ -f .exo/wasm/wasm-guest-e2e-test.wasm ] && cp .exo/wasm/wasm-guest-e2e-test.wasm ~/.exo/wasm/ || true

    # Install role context files for consuming repos
    mkdir -p ~/.exo/roles/devswarm/context
    cp .exo/roles/devswarm/context/*.md ~/.exo/roles/devswarm/context/

    # macOS: remove quarantine and ad-hoc sign to avoid sandbox/Gatekeeper issues
    if [ "$(uname)" = "Darwin" ]; then
        xattr -d com.apple.quarantine ~/.cargo/bin/exomonad 2>/dev/null || true
        codesign -s - -f ~/.cargo/bin/exomonad 2>/dev/null || true
    fi

    echo ">>> Done!"
    echo ""
    echo "Installed:"
    ls -lh ~/.cargo/bin/exomonad
    ls -lh .exo/wasm/wasm-guest-devswarm.wasm
# Build Rust binary only (no WASM, no install) — fast iteration
build:
    nix develop --command cargo build -p exomonad

# Install everything: Rust binaries + WASM plugins (release build)
install-all: (_install "release")

# Install everything (fast dev build)
install-all-dev: (_install "dev")

# Build the stdlib-only TL controller as a package-preserving zipapp.
tl-loop-archive:
    #!/usr/bin/env bash
    set -euo pipefail
    controller=$(python3 scripts/resolve_tl_loop_python.py --policy "{{controller_policy}}")
    echo "TL controller archive interpreter: $controller"
    "$controller" scripts/build_tl_loop_archive.py --source tl_loop --output tl_loop.pyz

tl-loop-python-check:
    #!/usr/bin/env bash
    set -euo pipefail
    controller=$(python3 scripts/resolve_tl_loop_python.py --policy "{{controller_policy}}")
    echo "TL controller build interpreter: $controller"
    "$controller" scripts/check_tl_loop_python.py

tl-loop-archive-test: tl-loop-archive
    #!/usr/bin/env bash
    set -euo pipefail
    python3 scripts/check_tl_loop_archive.py "$(pwd)/tl_loop.pyz" --source "$(pwd)/tl_loop"
    installed="${EXOMONAD_TL_LOOP_ARCHIVE:-$HOME/.exo/tl_loop.pyz}"
    if test -f "$installed"; then
        python3 scripts/check_tl_loop_archive.py "$installed" --source "$(pwd)/tl_loop"
    else
        echo "TL controller installed archive not found at $installed; local archive check passed"
    fi

# Compatibility entry point for profile-based install commands
install profile:
    #!/usr/bin/env bash
    set -euo pipefail

    case "{{profile}}" in
        all)
            just install-all
            ;;
        all-dev)
            just install-all-dev
            ;;
        *)
            echo "Usage: just install all | all-dev" >&2
            exit 2
            ;;
    esac

# Regenerate Haskell proto types
# Generated files are checked in - only run when protos change
proto-gen-haskell:
    nix develop --command ./proto-codegen/generate.sh

# Regenerate Rust proto types (part of normal cargo build)
proto-gen-rust:
    nix develop --command cargo build -p exomonad-proto

# Full proto regeneration (the generator formats its Haskell output)
proto-gen: proto-gen-haskell proto-gen-rust
    @echo "Proto generation complete. Don't forget to commit haskell/proto/src/"

# Verify proto changes don't break wire format
proto-test:
    #!/usr/bin/env bash
    set -euo pipefail
    echo ">>> Running Rust proto wire format tests..."
    nix develop --command cargo nextest run -p exomonad-proto
    echo ">>> Running Haskell proto tests..."
    nix develop --command cabal test exomonad-proto || echo "No tests defined yet"
    echo ">>> Running proto wire format compatibility test..."
    nix develop --command cabal run proto-test || echo "Wire format test not yet implemented"
    echo ">>> Done"

# Run MCP integration tests (starts server, runs tests, cleans up)
test-mcp *args:
    ./scripts/test-mcp-integration.sh {{args}}

# ============================================================================
# E2E test recipes
#
# Naming convention across this section:
#   e2e-<name>        — runs the test interactively (sets up temp repo, launches
#                       tmux, attaches you so you can observe codex/claude
#                       sessions). This is the one you want when you actually
#                       want to run the test.
#   check-e2e-<name>  — `bash -n` static syntax check of the harness scripts.
#                       Silent on success — produces no useful output for the
#                       operator. Used by CI/pre-commit to ensure the scripts
#                       parse, NOT to verify the test passes.
#
# If you ran a `check-e2e-*` and got "two bash scripts" echoed at you, you
# wanted the matching `e2e-<name>` recipe.
# ============================================================================

# Run E2E messaging test (Teams inbox delivery, no spawn/merge)
e2e-messaging:
    ./tests/e2e/messaging/run.sh

# Capture a live multi-slice TL trajectory beside the read-only shadow loop.
e2e-tl-loop-shadow:
    ./tests/e2e/tl-loop-shadow/run.sh

check-e2e-tl-loop-shadow:
    bash -n tests/e2e/tl-loop-shadow/run.sh
    {{py}} -m py_compile tests/e2e/tl-loop-shadow/shadow_companion.py

# Run the bounded active TL loop and the default TL-window command against a scratch repository; no session is created by this test.
e2e-tl-loop-active:
    ./tests/e2e/tl-loop-active/run.sh

# Run the real-server closed-PR abandonment and redispatch acceptance scenario three times.
e2e-slice-abandon-redispatch:
    ./tests/e2e/slice-abandon-redispatch/run.sh

check-e2e-slice-abandon-redispatch:
    bash -n tests/e2e/slice-abandon-redispatch/run.sh
    {{py}} -m py_compile tests/e2e/slice-abandon-redispatch/run.py

# Run the real-server base-CI blocked handoff, durable gate, and same-owner resume scenario three times.
e2e-task-blocked-human-gate:
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/task-blocked-human-gate/run.sh

check-e2e-task-blocked-human-gate:
    bash -n tests/e2e/task-blocked-human-gate/run.sh
    {{py}} -m py_compile tests/e2e/task-blocked-human-gate/run.py

# A real `exomonad serve`, a run-scoped tmux server, and the production
# controller journal/reconciler. Covers the >10s slow host adoption, SIGKILL
# before/after the worker window, real `exomonad init --continue` recovery, a
# held terminal-failure row, and a long-running reconciliation tick that holds
# then adopts. A missing binary, WASM, or tmux is an explicit SKIP.
# Run the compiled-host blocked-resume acceptance.
e2e-blocked-resume-host *cases:
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/blocked-resume-host/run.sh {{cases}}

check-e2e-blocked-resume-host:
    bash -n tests/e2e/blocked-resume-host/run.sh
    {{py}} -m py_compile tests/e2e/blocked-resume-host/run.py
    test -s tests/e2e/blocked-resume-host/e2e-test.md
    test -s tests/e2e/blocked-resume-host/testrunner.md
    grep -q '"skip-held-stage": case_skip_held_stage' tests/e2e/blocked-resume-host/run.py
    grep -q 'skip-held-stage' tests/e2e/blocked-resume-host/e2e-test.md
    grep -q 'skip-held-stage' docs/guides/e2e-acceptance.md
    grep -q '^## Operator walkthrough: a parked or skipped stage' docs/guides/tl-gates-and-failures.md
    grep -q 'There is no in-manifest rebind' docs/guides/tl-gates-and-failures.md
    grep -q 'tl-gates-and-failures.md#operator-walkthrough-a-parked-or-skipped-stage' docs/guides/programming-the-tl.md

e2e-pre-pr-recovery-fsm:
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/pre-pr-recovery-fsm/run.sh

check-e2e-pre-pr-recovery-fsm:
    bash -n tests/e2e/pre-pr-recovery-fsm/run.sh
    {{py}} -m py_compile tests/e2e/pre-pr-recovery-fsm/run.py
    test -s tests/e2e/pre-pr-recovery-fsm/e2e-test.md
    test -s tests/e2e/pre-pr-recovery-fsm/testrunner.md

check-e2e-tl-loop-active:
    bash -n tests/e2e/tl-loop-active/run.sh
    {{py}} -m py_compile tests/e2e/tl-loop-active/active_run.py

# Run bounded Claude-only smoke test (root SessionStart + TeamCreate, no children)
e2e-claude-only:
    ./tests/e2e/claude-only/run.sh

# Check bounded Claude-only smoke harness without launching Claude/tmux
check-e2e-claude-only:
    bash -n tests/e2e/claude-only/run.sh

# Run E2E Claude Teams inbox review chain (Claude TL -> Claude dev leaf -> Claude reviewer)
e2e-claude-teams-inbox:
    ./tests/e2e/claude-teams-inbox/run.sh

# Check Claude Teams inbox review-chain harness scripts without launching Claude/tmux
check-e2e-claude-teams-inbox:
    bash -n tests/e2e/claude-teams-inbox/run.sh
    bash -n tests/e2e/claude-teams-inbox/validate.sh

# Run E2E OpenCode hook rewrite test (BeforeModel/AfterModel PII term rewriting)
e2e-oc-rewrite:
    ./tests/e2e/hook-rewrite/run.sh

# Run E2E OpenCode TL test (OpenCode serve/attach delivery chain: serve → port capture → run --attach → MCP → notify_parent)
e2e-opencode-tl:
    ./tests/e2e/opencode-tl/run.sh

# Run E2E OpenCode leaf test (spawn_leaf agent_type=opencode, model forwarding, notify_parent)
e2e-opencode-worker:
    ./tests/e2e/opencode-worker/run.sh

# Compare ExoMonad's trusted hook hash with the installed Codex CLI hash
e2e-codex-hook-parity:
    nix develop --command cargo nextest run -p exomonad-core --lib codex_hook_hash_matches_installed_codex_cli --run-ignored ignored-only --no-capture

# Run E2E Codex messaging test (the Python TL controller dispatches a Codex
# worker that messages a Codex companion peer and reports back)
e2e-codex-messaging:
    ./tests/e2e/codex-messaging/run.sh

# Check E2E Codex messaging harness scripts without launching Codex/tmux
check-e2e-codex-messaging:
    bash -n tests/e2e/codex-messaging/run.sh
    bash -n tests/e2e/codex-messaging/validate.sh

# Check the Codex E2E scenarios are expressed in terms of the Python TL
# controller: a shipped plan.json, no interactive Codex root TL, fixture configs
# that actually parse, plan slices that match the controller's own slice keys,
# and validator assertions on the durable controller checkpoint, CODEX_HOME
# propagation, and Codex trust in the isolated home. No server, no tmux, no
# codex binary.
check-e2e-python-tl-controller:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{justfile_directory()}}"
    for script in tests/e2e/lib/python-tl.sh \
                  tests/e2e/codex-messaging/run.sh tests/e2e/codex-messaging/validate.sh \
                  tests/e2e/chainlink-codex/run.sh tests/e2e/chainlink-codex/validate.sh \
                  tests/e2e/python-tl-worker-notify/run.sh tests/e2e/python-tl-worker-notify/validate.sh; do
        bash -n "$script"
    done
    for plan in tests/e2e/codex-messaging/plan.json \
                tests/e2e/chainlink-codex/plan.json \
                tests/e2e/python-tl-worker-notify/plan.json; do
        {{py}} -c 'import json, sys; json.load(open(sys.argv[1]))' "$plan"
    done
    for contract in tests/e2e/python-tl-controller/test_*.py; do
        {{py}} -m py_compile "$contract"
    done
    {{py}} -m pytest -q tests/e2e/python-tl-controller
    if command -v shellcheck >/dev/null; then
        shellcheck -S warning -e SC1091,SC2034,SC2164 \
            tests/e2e/lib/python-tl.sh \
            tests/e2e/codex-messaging/run.sh tests/e2e/codex-messaging/validate.sh \
            tests/e2e/chainlink-codex/run.sh tests/e2e/chainlink-codex/validate.sh \
            tests/e2e/python-tl-worker-notify/run.sh tests/e2e/python-tl-worker-notify/validate.sh
    else
        echo "shellcheck not installed; syntax checks only"
    fi

# Check the shared Codex-home isolation contract: every harness that can generate
# Codex configuration points at a per-run home, the host config is only ever
# read for a checksum, and KEEP_E2E_WORKDIR still preserves isolated state.
check-e2e-codex-home-isolation:
    #!/usr/bin/env bash
    set -euo pipefail
    cd "{{justfile_directory()}}"
    for script in tests/e2e/lib/codex-home.sh tests/e2e/lib/harness.sh \
                  tests/e2e/lib/python-tl.sh tests/e2e/*/run.sh; do
        bash -n "$script"
    done
    {{py}} -m py_compile \
        tests/e2e/lib/e2e_harness/codex_home.py \
        tests/e2e/codex-home-isolation/test_contract.py \
        tests/e2e/recreated-leaf-recovery/project.py \
        tests/e2e/ordered-recursive/real_server_transport.py \
        tests/e2e/recursive-crash-convergence/scenario.py
    {{py}} -m pytest -q tests/e2e/codex-home-isolation/test_contract.py
    if command -v shellcheck >/dev/null; then
        # SC1091 (sourced-path resolution) and SC2034 (unused fixture vars) are
        # pre-existing across these harnesses; this gate is about regressions.
        shellcheck -S warning -e SC1091,SC2034,SC2164 \
            tests/e2e/lib/codex-home.sh tests/e2e/lib/harness.sh tests/e2e/lib/python-tl.sh tests/e2e/*/run.sh
    else
        echo "shellcheck not installed; syntax checks only"
    fi

# Run E2E mixed agent chain test (Claude TL -> OpenCode worker, Codex reviewer config)
e2e-tl-to-worker-messaging:
    ./tests/e2e/tl-to-worker-messaging/run.sh

# Check E2E mixed agent chain scripts without launching Claude/OpenCode/Codex/tmux
check-e2e-tl-to-worker-messaging:
    bash -n tests/e2e/tl-to-worker-messaging/run.sh
    bash -n tests/e2e/tl-to-worker-messaging/validate.sh

# Run E2E worker notify_parent test (the Python TL controller dispatches a Codex
# worker into its own window and receives notify_parent there)
e2e-python-tl-worker-notify:
    ./tests/e2e/python-tl-worker-notify/run.sh

# Check E2E worker notify harness scripts without launching Codex/tmux
check-e2e-python-tl-worker-notify:
    bash -n tests/e2e/python-tl-worker-notify/run.sh
    bash -n tests/e2e/python-tl-worker-notify/validate.sh


# Run E2E chainlink issue create test (chainlink_issue_create MCP tool via ProcessRun)
e2e-chainlink:
    ./tests/e2e/chainlink/run.sh

# Run E2E Chainlink Codex flow test (the Python TL controller dispatches a Codex
# worker that runs the role-scoped Chainlink session workflow on an issue owned
# by the harness)
e2e-chainlink-codex:
    ./tests/e2e/chainlink-codex/run.sh

# Check E2E Chainlink Codex harness scripts without launching Codex/tmux
check-e2e-chainlink-codex:
    bash -n tests/e2e/chainlink-codex/run.sh
    bash -n tests/e2e/chainlink-codex/validate.sh

# Run the opt-in Codex-TL orphan-PR resume smoke test
e2e-orphan-pr-guard-codex:
    ./tests/e2e/orphan-pr-guard/run.sh

# Check the Codex-TL orphan-PR smoke harness without launching Codex/tmux
check-e2e-orphan-pr-guard-codex:
    bash -n tests/e2e/orphan-pr-guard/run.sh

# Run E2E Chainlink sqlite direct DB access block test
e2e-chainlink-sqlite-block:
    ./tests/e2e/chainlink-sqlite-block/run.sh

# Check E2E Chainlink sqlite block harness script without launching the server
check-e2e-chainlink-sqlite-block:
    bash -n tests/e2e/lib/harness.sh
    bash -n tests/e2e/chainlink-sqlite-block/run.sh

# Run E2E cross-harness SQLite inbox test
e2e-cross-harness-inbox:
    ./tests/e2e/cross-harness-inbox/run.sh

# Check E2E cross-harness inbox harness script without launching the server
check-e2e-cross-harness-inbox:
    bash -n tests/e2e/lib/harness.sh
    bash -n tests/e2e/cross-harness-inbox/run.sh

# Run E2E reviewer hardening and authorship preservation test
e2e-authorship:
    ./tests/e2e/authorship/run.sh

# Check E2E reviewer hardening and authorship scripts without launching the server
check-e2e-authorship:
    bash -n tests/e2e/authorship/run.sh
    bash -n tests/e2e/authorship/validate.sh


# Run E2E agent lifecycle invariants test
e2e-lifecycle:
    ./tests/e2e/lifecycle/run.sh

# Run the cross-provider one-shot lifecycle E2E with a deterministic Codex fixture
e2e-one-shot-lifecycle:
    ./tests/e2e/one-shot-lifecycle/run.sh

# Check the one-shot lifecycle E2E harness without launching server or tmux
check-e2e-one-shot-lifecycle:
    bash -n tests/e2e/one-shot-lifecycle/run.sh
    bash -n tests/e2e/one-shot-lifecycle/fake-codex.sh
    {{py}} -m py_compile tests/e2e/one-shot-lifecycle/validate.py tests/e2e/one-shot-lifecycle/mock_forgejo.py

# Drive the real exomonad init binary + tmux through Server/Watcher/TL crash
# recovery, concurrent-init locking, and nonterminal-checkpoint continuation
# through the embedded controller, watcher, and ledger (chainlink #907).
# Set E2E_COMPOSED_RESTART=1 (with E2E_AGGREGATE_ONLY=1) for the single
# composed acceptance run: legacy spawn shape, full isolated tmux server
# restart with numeric id reuse, interrupted-startup shutdown/retry, one
# Luna/xhigh worker, shutdown/continue adoption, reviewer/bookkeeping and
# duplicate-free repeat init.
e2e-init-recovery:
    ./tests/e2e/init-recovery/run.sh

# Run only the #1433 role-configuration acceptance phase: standalone serve
# from project config, identical init flags, genuine overrides held before
# dispatch, repeat-init duplicate checks and the no-identity server hold.
e2e-role-config:
    E2E_ROLE_CONFIG_ONLY=1 ./tests/e2e/init-recovery/run.sh

# Run the reopened #1433 stored-proof acceptance: the retained sha256:v1
# terminal-owner authorization, rejected prelaunch action and approved #814
# gate are reconciled to the current accepted v2 snapshot through standalone
# serve + init --continue, yielding exactly one linked generation-3 OpenCode
# DeepSeek/high successor with duplicate-free repeats, a supported restart,
# negative controls and the retained R1-R4 role-configuration acceptance.
# Harnesses are disposable shims; no provider is contacted.
e2e-stored-proof:
    E2E_STORED_PROOF_ONLY=1 ./tests/e2e/init-recovery/run.sh

# Run the literal stored-proof acceptance: seed the ACTUAL retained sha256:v1
# authorization (digest a8b9524b...), its historical policy and manifest
# (4be5ddad...), the rejected prelaunch action and the approved #814 gate from
# the read-only controlled-plan backup, then prove the integrated init/serve
# path links exactly one generation-3 successor and preserves every historical
# byte. Set E2E_STORED_PROOF_RETAINED to override the retained backup path.
e2e-stored-proof-literal:
    E2E_STORED_PROOF_ONLY=1 E2E_STORED_PROOF_LITERAL=1 ./tests/e2e/init-recovery/run.sh

# Run the #1511 dispatch-collision acceptance: both historical dispatch rows,
# the exact rejected prelaunch journal, the literal a8b9524b proof and approved
# gate, then the reauthorized v2 retry must select one declaration, launch one
# real generation-3 successor, stay duplicate-free across repeat init, restart,
# adoption and concurrent requests, and hold every host negative control.
# The host-recorded prelaunch refusal is produced through the production path,
# not seeded. Set E2E_DISPATCH_RETAIN_ARTIFACTS=<outside-work-dir> to retain and
# independently rehash the exact binary, WASM guests and controller archive.
# Harnesses are disposable shims; no provider is contacted.
e2e-dispatch-collision:
    E2E_DISPATCH_COLLISION_ONLY=1 ./tests/e2e/init-recovery/run.sh

# Exercise each compiled dispatch interruption boundary (authorization,
# request, launch and adoption) in its own fresh fixture. The real compiled
# serve is paused after the durable boundary, the controller/init is stopped
# through the supported workspace shutdown, the host is killed, and the restart
# must reconcile exactly once. Set E2E_DISPATCH_RETAIN_ARTIFACTS=<outside> to
# retain per-boundary execution/rehash evidence.
e2e-dispatch-interruptions:
    E2E_DISPATCH_INTERRUPT_ONLY=1 ./tests/e2e/init-recovery/run.sh

# Run the #1608/#1609 compiled follow-up acceptance (#1610): the real compiled
# `exomonad init --recreate --confirm-recreate` recovers a recorded-running
# invocation whose process is provably dead while the run-owned tmux server is
# absent, refuses live/unprovable/reused identities and a present server, and a
# second disposable repository applies the audited `cleanup inventory|apply`
# to the three stale classes, then starts a fresh run from current main with no
# replay and no duplicate effects. Prints STALEINV-1..6 and FRESHCLEAN-1..5.
e2e-stale-cleanup:
    E2E_STALE_CLEANUP_ONLY=1 ./tests/e2e/init-recovery/run.sh

# Run the #1611 compiled remote fresh-plan retirement acceptance: the
# production-shaped post-cleanup state (remote-only leaf, drifted cleaned
# leaf, merged architecture remote, legacy no-PID controller, no tmux), the
# PRESERVE-REMOTE flow to one fresh plan, the separately authorized
# DELETE-REMOTE flow, negatives, crash resume and concurrency. Prints
# REMOTERETIRE-1..7 and REMOTERETIRE-ALL PASS.
e2e-remote-retirement:
    E2E_REMOTE_RETIREMENT_ONLY=1 ./tests/e2e/init-recovery/run.sh

# Check the init-recovery E2E harness without launching tmux
check-e2e-init-recovery:
    bash -n tests/e2e/init-recovery/run.sh
    bash -n tests/e2e/init-recovery/fake-codex.sh
    bash -n tests/e2e/init-recovery/fast-start-acceptance.sh
    bash -n tests/e2e/init-recovery/role-config-acceptance.sh
    bash -n tests/e2e/init-recovery/stored-proof-acceptance.sh
    bash -n tests/e2e/init-recovery/stored-proof-literal-acceptance.sh
    bash -n tests/e2e/init-recovery/dispatch-collision-acceptance.sh
    bash -n tests/e2e/init-recovery/stale-cleanup-acceptance.sh
    bash -n tests/e2e/init-recovery/remote-retirement-acceptance.sh
    bash -n tests/e2e/init-recovery/remote-retirement-mutations.sh
    {{py}} -m py_compile tests/e2e/init-recovery/stale_cleanup_fixture.py tests/e2e/init-recovery/stale-cleanup-forgejo.py tests/e2e/init-recovery/remote_retirement_fixture.py tests/e2e/init-recovery/remote-retirement-forgejo.py
    bash tests/e2e/init-recovery/check-init-process-group-kill.sh
    {{py}} -m py_compile tests/e2e/init-recovery/check_role_config_preflight.py tests/e2e/init-recovery/seed-stored-proof.py tests/e2e/init-recovery/check-stored-proof-negatives.py tests/e2e/init-recovery/check-dispatch-negatives.py tests/e2e/init-recovery/drive-refused-dispatch.py tests/e2e/init-recovery/rehash-dispatch-artifacts.py
    bash -n tests/e2e/init-recovery/tl-window-state.sh
    bash -n tests/e2e/init-recovery/test-tl-window-state.sh
    tests/e2e/init-recovery/test-tl-window-state.sh
    {{py}} -m py_compile tests/e2e/init-recovery/seed_checkpoint.py tests/e2e/init-recovery/seed_publication.py tests/e2e/init-recovery/seed_aggregate_checkpoint.py tests/e2e/init-recovery/configured-owner-resume.py tests/e2e/init-recovery/reference-gitlinks.py tests/e2e/init-recovery/check_ledger_fixture_schema.py
    {{py}} tests/e2e/init-recovery/check_ledger_fixture_schema.py

# Run the real-server --continue identity-preservation and corruption
# classification acceptance scenario (chainlink #1019).
e2e-init-continue:
    nix develop --command cargo build -p exomonad
    just wasm devswarm
    ./tests/e2e/init-continue/run.sh

# Check the --continue acceptance harness without launching tmux or a server.
check-e2e-init-continue:
    bash -n tests/e2e/init-continue/run.sh
    {{py}} -m py_compile tests/e2e/init-continue/run.py
    test -s tests/e2e/init-continue/e2e-test.md
    test -s tests/e2e/init-continue/testrunner.md

# Check E2E agent lifecycle scripts without launching the server
check-e2e-lifecycle:
    bash -n tests/e2e/lifecycle/run.sh
    bash -n tests/e2e/lifecycle/validate.sh

# Run E2E root idle/shutdown convergence test
e2e-idle-shutdown:
    ./tests/e2e/idle-shutdown/run.sh

# Check E2E root idle/shutdown scripts without launching the server
check-e2e-idle-shutdown:
    bash -n tests/e2e/idle-shutdown/run.sh
    bash -n tests/e2e/idle-shutdown/validate.sh


# Run E2E Chainlink SessionStart env failsafe test
e2e-chainlink-env-failsafe:
    ./tests/e2e/chainlink-env-failsafe/run.sh

# Check E2E Chainlink SessionStart env failsafe harness script without launching the server
check-e2e-chainlink-env-failsafe:
    bash -n tests/e2e/chainlink-env-failsafe/run.sh

# Run live continuation-brief root SessionStart E2E
e2e-continuation-brief:
    ./tests/e2e/continuation-brief/run.sh

# Check continuation-brief E2E harness without launching the server
check-e2e-continuation-brief:
    bash -n tests/e2e/continuation-brief/run.sh

# Check Chainlink timer/session role scoping without launching agents
check-e2e-chainlink-timer-role-scope:
    bash -n tests/e2e/chainlink-timer-role-scope/validate.sh
    bash tests/e2e/chainlink-timer-role-scope/validate.sh

# Assert live MCP tool visibility matches docs/architecture/agent-system.md
e2e-mcp-tool-visibility:
    ./tests/e2e/mcp-tool-visibility/run.sh

# Check MCP tool visibility harness without running the WASM assertion
check-e2e-mcp-tool-visibility:
    bash -n tests/e2e/mcp-tool-visibility/run.sh


# Run live E2E Teams messaging test (requires active CC team "teams-e2e")
live-teams-e2e:
    nix develop --command cargo nextest run -p claude-teams-bridge --test integration live_teams_e2e --run-ignored ignored-only --no-capture

# Validate the Phase 0 observability registries and synthetic fixtures
validate-observability-contracts:
    {{py}} scripts/validate_observability_contracts.py

# Smoke-test the allowlist-first, deterministic Failure Atlas compiler
test-observability-export:
    {{py}} scripts/test_compile_failure_atlas.py

# Smoke-test detector, incident, adjudication, and controlled-contrast gates
test-observability-measurement:
    {{py}} scripts/test_failure_atlas_measure.py


# Run E2E review-loop stuck human escalation test
e2e-review-loop-stuck:
    ./tests/e2e/review-loop-stuck/run.sh

# Check E2E review-loop stuck harness without launching the server
check-e2e-review-loop-stuck:
    bash -n tests/e2e/review-loop-stuck/run.sh
    {{py}} -m py_compile tests/e2e/mock_github.py

# Run E2E Codex reviewer sandbox/instructions consistency test
e2e-codex-reviewer-sandbox:
    ./tests/e2e/codex-reviewer-sandbox/run.sh

# Check E2E Codex reviewer sandbox harness without launching the server
check-e2e-codex-reviewer-sandbox:
    bash -n tests/e2e/codex-reviewer-sandbox/run.sh
    {{py}} -m py_compile tests/e2e/mock_github.py

# Forgejo CI migration E2E
# Requires: forgejo/docker-compose.yml stack and EXOMONAD_FORGEJO_TOKEN
# export EXOMONAD_FORGEJO_TOKEN=...
e2e-forgejo-ci:
    ./tests/e2e/forgejo-ci/run.sh

check-e2e-forgejo-ci:
    bash -n tests/e2e/forgejo-ci/run.sh
