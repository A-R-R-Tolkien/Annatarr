.PHONY: build test build-plugins run-daemon

CARGO ?= cargo

build: build-plugins
	$(CARGO) build --workspace

build-plugins:
	$(CARGO) build -p show-plugin -p movie-plugin -p tmdb-discover -p sandbox-test-plugin --target wasm32-wasip2 --release
	cp target/wasm32-wasip2/release/show_plugin.wasm plugins/show-plugin/show_plugin.wasm
	cp target/wasm32-wasip2/release/movie_plugin.wasm plugins/movie-plugin/movie_plugin.wasm
	cp target/wasm32-wasip2/release/tmdb_discover.wasm plugins/tmdb-discover/tmdb_discover.wasm
	cp target/wasm32-wasip2/release/sandbox_test_plugin.wasm plugins/sandbox-test-plugin/sandbox_test_plugin.wasm

test: build-plugins
	$(CARGO) test --workspace

run-daemon: build-plugins
	$(CARGO) run -p annatarr -- watch
