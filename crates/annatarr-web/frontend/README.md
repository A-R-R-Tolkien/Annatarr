# Annatarr web islands

Axum renders the page using Askama templates in `../templates`. The credits
template renders the full cast and crew rows, including native scrolling.
When a row becomes visible, the loader imports the Svelte controls. The
app only includes the loader on movie pages with credits. Each such response
authorizes its module with a fresh CSP nonce.

## Build

From the repository root, run `just build-islands` after changing frontend
sources. This uses Bun for the frozen install and build script, and Vite
with the Svelte plugin for compilation. Use a Node version supported by
the installed Vite when running the script with Node.

Keep both generated files in `dist/` alongside the source changes. Cargo
embeds them with `include_str!` so a normal Rust build needs no JavaScript
toolchain. Rebuild the Rust binary after updating templates or assets.

## Rendering

Pass raw text fields to Askama for HTML escaping. Reserve `|safe` for
markup produced by trusted server renderers that already escape dynamic
values. Validate image filenames before passing them to the template.
For additional islands, register each emitted module as a static route in
`../src/html/mod.rs` and retain the server-rendered fallback.
