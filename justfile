# Task runner for annatarr (build, plugins, tests, daemon, and optional web UI)

set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Build all WASM plugins targeting wasm32-wasip2 and stage next to their plugin.toml manifests
build-plugins:
    cargo build -p show-plugin -p movie-plugin -p tmdb-discover -p sandbox-test-plugin --target wasm32-wasip2 --release
    cp target/wasm32-wasip2/release/show_plugin.wasm plugins/show-plugin/show_plugin.wasm
    cp target/wasm32-wasip2/release/movie_plugin.wasm plugins/movie-plugin/movie_plugin.wasm
    cp target/wasm32-wasip2/release/tmdb_discover.wasm plugins/tmdb-discover/tmdb_discover.wasm
    cp target/wasm32-wasip2/release/sandbox_test_plugin.wasm plugins/sandbox-test-plugin/sandbox_test_plugin.wasm

# Build the full Rust workspace and WASM plugins
build: build-plugins
    cargo build --workspace

# Run all workspace unit, sandbox, plugin, web UI, and integration tests
test: build-plugins
    cargo test --workspace

# Initialize config.pkl, data directories, and SQLite database if not already present
init:
    cargo run -p annatarr -- init

# Run the headless annatarr daemon (opens ./data/annatarr.sock; no HTTP listener)
run-daemon: build-plugins
    cargo run -p annatarr -- watch

# Run only annatarr-web (expects a running annatarr daemon at ./data/annatarr.sock)
web bind="127.0.0.1:8088" socket="./data/annatarr.sock":
    ANNATARR_WEB_USER="${ANNATARR_WEB_USER:-admin}" \
    ANNATARR_WEB_PASSWORD="${ANNATARR_WEB_PASSWORD:-dev}" \
    cargo run -p annatarr-web -- --bind "{{bind}}" --socket "{{socket}}"

# Build plugins, initialize config/DB if missing, launch annatarr watch + annatarr-web together
webui bind="127.0.0.1:8088": build-plugins
    #!/usr/bin/env bash
    set -euo pipefail
    if [ ! -f config.pkl ] && [ ! -f config.toml ]; then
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
    target/debug/annatarr-web --bind "{{bind}}" --socket ./data/annatarr.sock

# Explore the UI offline with disposable sample media and a temporary password
demo: build
    python3 scripts/demo.py
