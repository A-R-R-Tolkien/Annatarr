# Task runner for annatarr (build, plugins, tests, daemon, and optional web UI)

set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Build all WASM plugins targeting wasm32-wasip2 and stage next to their plugin.toml manifests
build-plugins:
    #!/usr/bin/env bash
    set -euo pipefail
    RUSTFLAGS="--remap-path-prefix=$HOME=/build/runner" cargo build -p sandbox-test-plugin --target wasm32-wasip2 --release
    mkdir -p plugins/sandbox-test-plugin
    cp crates/sandbox-test-plugin/plugin.toml plugins/sandbox-test-plugin/plugin.toml
    cp target/wasm32-wasip2/release/sandbox_test_plugin.wasm plugins/sandbox-test-plugin/sandbox_test_plugin.wasm

    plugins_dir="${ANNATARR_PLUGINS_DIR:-../annatar-plugins}"
    if [ ! -f "$plugins_dir/Cargo.toml" ]; then
        echo "Missing annatar-plugins checkout at '$plugins_dir' (set ANNATARR_PLUGINS_DIR to override)." >&2
        exit 1
    fi
    RUSTFLAGS="--remap-path-prefix=$HOME=/build/runner" cargo build --manifest-path "$plugins_dir/Cargo.toml" -p saga -p kino -p discovery -p babel -p qbittorrent -p sabnzbd --target wasm32-wasip2 --release
    for plugin in saga kino discovery babel qbittorrent sabnzbd; do
        wasm="${plugin//-/_}.wasm"
        mkdir -p "plugins/$plugin"
        cp "$plugins_dir/plugins/$plugin/plugin.toml" "plugins/$plugin/plugin.toml"
        cp "$plugins_dir/target/wasm32-wasip2/release/$wasm" "plugins/$plugin/$wasm"
    done

# Build the full Rust workspace and WASM plugins
build: build-plugins
    cargo build --workspace

# Run all workspace unit, sandbox, plugin, web UI, and integration tests
test: build-plugins
    cargo test --workspace

# Initialize config.toml, data directories, and SQLite database if not already present
init:
    cargo run -p annatarr -- init

# Run the headless annatarr daemon (opens ./data/annatarr.sock; no HTTP listener)
run-daemon:
    cargo run -p annatarr -- watch

# Run only annatarr-web (expects a running annatarr daemon at ./data/annatarr.sock)
web bind="0.0.0.0:8088" socket="./data/annatarr.sock":
    ANNATARR_WEB_USER="${ANNATARR_WEB_USER:-admin}" \
    ANNATARR_WEB_PASSWORD="${ANNATARR_WEB_PASSWORD:-dev}" \
    cargo run -p annatarr-web -- --bind "{{bind}}" --allow-non-loopback --socket "{{socket}}"

# Initialize config/DB if missing, launch annatarr watch + annatarr-web together
webui bind="0.0.0.0:8088":
    #!/usr/bin/env bash
    set -euo pipefail
    if [ ! -f config.toml ]; then
        cargo run -p annatarr -- init
    fi

    export ANNATARR_WEB_USER="${ANNATARR_WEB_USER:-admin}"
    export ANNATARR_WEB_PASSWORD="${ANNATARR_WEB_PASSWORD:-dev}"

    cargo build -p annatarr -p annatarr-web

    target/debug/annatarr watch &
    daemon_pid=$!
    cleanup() {
        if kill -0 "$daemon_pid" 2>/dev/null; then
            kill -TERM "$daemon_pid" 2>/dev/null || true
            wait "$daemon_pid" 2>/dev/null || true
        fi
    }
    trap cleanup EXIT INT TERM

    echo "Waiting for annatarr daemon Unix socket (./data/annatarr.sock)..."
    for _ in $(seq 1 120); do
        if [ -S ./data/annatarr.sock ]; then
            break
        fi
        if ! kill -0 "$daemon_pid" 2>/dev/null; then
            echo "annatarr daemon exited unexpectedly" >&2
            exit 1
        fi
        sleep 0.25
    done

    if [ ! -S ./data/annatarr.sock ]; then
        echo "Timed out waiting for ./data/annatarr.sock" >&2
        exit 1
    fi

    echo "Starting annatarr-web at http://{{bind}} (user=${ANNATARR_WEB_USER})"
    target/debug/annatarr-web --bind "{{bind}}" --allow-non-loopback --socket ./data/annatarr.sock

# Explore the UI offline with disposable sample media and a temporary password
demo: build
    python3 scripts/demo.py

# Build the container image locally and push it to GitHub Container Registry (GHCR)
push-container tag="latest" image="ghcr.io/a-r-r-tolkien/annatarr":
    #!/usr/bin/env bash
    set -euo pipefail

    cli="${CONTAINER_CLI:-}"
    if [ -z "$cli" ]; then
        if command -v docker >/dev/null 2>&1; then
            cli=docker
        elif command -v podman >/dev/null 2>&1; then
            cli=podman
        else
            echo "No container CLI found (expected docker or podman on PATH, or set CONTAINER_CLI)." >&2
            exit 1
        fi
    fi

    token="${GHCR_TOKEN:-${GITHUB_TOKEN:-}}"
    if [ -z "$token" ] && command -v gh >/dev/null 2>&1; then
        token="$(gh auth token 2>/dev/null || true)"
    fi

    user="${GHCR_USER:-}"
    if [ -z "$user" ] && command -v gh >/dev/null 2>&1; then
        user="$(gh api user -q .login 2>/dev/null || true)"
    fi

    if [ -z "$token" ] || [ -z "$user" ]; then
        echo "Missing GHCR credentials. Set GHCR_USER and GHCR_TOKEN (with write:packages scope), or run 'gh auth login -s write:packages'." >&2
        exit 1
    fi

    sha_tag="sha-$(git rev-parse HEAD)"
    if [ -n "$(git status --porcelain)" ]; then
        echo "Warning: working tree has uncommitted changes; tagging image as ${sha_tag}-dirty." >&2
        sha_tag="${sha_tag}-dirty"
    fi

    "$cli" build \
        --label "org.opencontainers.image.source=https://github.com/A-R-R-Tolkien/Annatarr" \
        -t "{{image}}:{{tag}}" \
        -t "{{image}}:${sha_tag}" \
        .

    printf '%s\n' "$token" | "$cli" login ghcr.io -u "$user" --password-stdin

    "$cli" push "{{image}}:{{tag}}"
    "$cli" push "{{image}}:${sha_tag}"

    echo "Pushed {{image}}:{{tag}} and {{image}}:${sha_tag}"

# Rebuild embedded browser assets after editing the Svelte islands
build-islands:
    cd crates/annatarr-web/frontend && bun install --frozen-lockfile && bun run build

# Regenerate the bundled indexer presets from annatarr-indexers. Only definition authors need Pkl.
build-indexers:
    #!/usr/bin/env bash
    set -euo pipefail
    indexers_dir="${ANNATARR_INDEXERS_DIR:-../annatarr-indexers}"
    if [ ! -f "$indexers_dir/catalog.pkl" ]; then
        echo "Missing annatarr-indexers checkout at '$indexers_dir' (set ANNATARR_INDEXERS_DIR to override)." >&2
        exit 1
    fi
    pkl eval -f json "$indexers_dir/catalog.pkl" | cargo run --quiet --locked -p annatarr-registry --bin indexer-catalog -- embed indexers/catalog.cbor.zst

# Verify the committed bundle matches the Pkl sources in annatarr-indexers.
check-indexers:
    #!/usr/bin/env bash
    set -euo pipefail
    indexers_dir="${ANNATARR_INDEXERS_DIR:-../annatarr-indexers}"
    if [ ! -f "$indexers_dir/catalog.pkl" ]; then
        echo "Missing annatarr-indexers checkout at '$indexers_dir' (set ANNATARR_INDEXERS_DIR to override)." >&2
        exit 1
    fi
    tmp=$(mktemp)
    trap 'rm -f "$tmp"' EXIT
    pkl eval -f json "$indexers_dir/catalog.pkl" | cargo run --quiet --locked -p annatarr-registry --bin indexer-catalog -- embed "$tmp"
    cmp indexers/catalog.cbor.zst "$tmp"

# Write the signed release from annatarr-indexers and print only its public verification key.
sign-indexers seed output="catalog.indexers.signed" catalog="":
    #!/usr/bin/env bash
    set -euo pipefail
    indexers_dir="${ANNATARR_INDEXERS_DIR:-../annatarr-indexers}"
    catalog_path={{quote(catalog)}}
    if [ -z "$catalog_path" ]; then
        catalog_path="$indexers_dir/catalog.pkl"
    fi
    if [ ! -f "$catalog_path" ]; then
        echo "Missing indexer catalog at '$catalog_path' (set ANNATARR_INDEXERS_DIR to override)." >&2
        exit 1
    fi
    pkl eval -f json "$catalog_path" | cargo run --quiet --locked -p annatarr-registry --bin indexer-catalog -- sign {{quote(output)}} {{quote(seed)}}
