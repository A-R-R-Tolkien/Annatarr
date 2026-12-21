.PHONY: build test build-plugins run-daemon

CARGO ?= cargo
ANNATARR_PLUGINS_DIR ?= ../annatar-plugins

build: build-plugins
	$(CARGO) build --workspace

build-plugins:
	$(CARGO) build -p sandbox-test-plugin --target wasm32-wasip2 --release
	cp target/wasm32-wasip2/release/sandbox_test_plugin.wasm plugins/sandbox-test-plugin/sandbox_test_plugin.wasm
	@test -f "$(ANNATARR_PLUGINS_DIR)/Cargo.toml" || { echo "Missing annatar-plugins checkout at '$(ANNATARR_PLUGINS_DIR)' (set ANNATARR_PLUGINS_DIR to override)." >&2; exit 1; }
	$(CARGO) build --manifest-path "$(ANNATARR_PLUGINS_DIR)/Cargo.toml" -p show-plugin -p movie-plugin -p tmdb-discover --target wasm32-wasip2 --release
	@for plugin in show-plugin movie-plugin tmdb-discover; do \
		wasm="$${plugin//-/_}.wasm"; \
		mkdir -p "plugins/$$plugin"; \
		cp "$(ANNATARR_PLUGINS_DIR)/plugins/$$plugin/plugin.toml" "plugins/$$plugin/plugin.toml"; \
		cp "$(ANNATARR_PLUGINS_DIR)/target/wasm32-wasip2/release/$$wasm" "plugins/$$plugin/$$wasm"; \
	done

test: build-plugins
	$(CARGO) test --workspace

run-daemon: build-plugins
	$(CARGO) run -p annatarr -- watch
