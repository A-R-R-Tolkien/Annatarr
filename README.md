# Annatarr

A headless, plugin-driven media release monitor written in Rust.

The host (`annatarr-core` / `annatarr`) handles configuration, SQLite persistence, scheduling, SSRF-hardened HTTP fetching, download client orchestration, filesystem observation, and local API serving. Sandboxed **WebAssembly Component Model** plugins define schemas, parse release titles, evaluate upgrades, and perform metadata lookups. The host handles movie confirmation and local duration checks.

## Architecture & Guarantees

- Libraries and feeds bind to plugins by name. The UI uses plugin-exported schemas and provides a dedicated movie match picker.
- **Zero-IO WASM sandbox**: Plugins target `wasm32-wasip2` against `wit/world.wit` (`annatarr:plugin@0.2.0`). The host uses `wasmtime` with a fresh `Store` and instance per call, zero WASI filesystem/env/network capabilities, `StoreLimits` memory caps, fuel metering, epoch interruption, timeouts, and output validation.
- **Sans-IO enrichment**: Plugins request HTTP calls declaratively via `enrich-step`. Only the host executes outbound requests through `SafeHttpFetcher`, enforcing HTTPS-only, effective host allowlists, DNS-pinning SSRF protection, redirect re-checks, header hygiene, rate limits, caching, secret attachment, and `http_audit` logging.
- **Safe by default**: `app.dry_run = true` out of the box; no grabs are sent to qBittorrent or SABnzbd until explicitly disabled.
- **Optional components**: `annatarr-web` is a separate binary speaking to `annatarr` solely over the Unix domain socket. Cargo features on `annatarr-core` (`fs-watch`, `qbittorrent`, `sabnzbd`, `torznab`, `api-http`) let you compile out unneeded modules.

## Wasm concurrency

The daemon defaults to one concurrent Wasm call per available CPU, up to four.
To override this limit, set a positive value in the daemon configuration.

```toml
[wasm]
max_concurrent_calls = 4
```

Library scans and feed evaluation share this limit with interactive plugin calls.
Each call gets a fresh store and instance. A timed-out worker retains its slot
until it stops. Lower the limit on memory-constrained hosts.

The reference movie and show plugins use the SDK's optional `release-parser`
feature for Unicode-aware release markers. A feed pass snapshots monitored items
per plugin and catalog, evaluates releases concurrently, then records decisions
and dispatches grabs in feed order. Library changes appear in the next snapshot.

## Seerr requests

The native Seerr plugin runs in the daemon. Set both environment variables on
`annatarr` and restart it with the matching `annatarr-web` build.

- `ANNATARR_SEERR_URL` is the instance base URL, for example
  `http://127.0.0.1:5055` or `https://media.example.org/seerr`. Omit `/api/v1`.
  Use HTTPS outside a trusted local network.
- `ANNATARR_SEERR_API_KEY` is the Seerr API key. Supply it through your service
  manager’s private environment. Keep it out of the web process and source control.

Open **Requests** in the sidebar to review pending movies and TV shows. Choose
**Approve** or **Deny** and confirm the decision. Approval can trigger downloads
in Seerr even while Annatarr is in dry run. Decisions update Seerr directly.
Local tracking requires a separate confirmation. Refresh the list after an uncertain
response before attempting the decision again.

Leave both variables unset to disable the integration. The daemon uses the
[Seerr request API](https://github.com/seerr-team/seerr/blob/develop/server/routes/request.ts)
and performs title lookups through the same instance. A failed title lookup
shows the TMDB ID. The plugin does not follow redirects.

## Building & Testing

Prerequisites: Rust toolchain with `wasm32-wasip2` target (`rustup target add wasm32-wasip2`).

Video duration probing uses a built-in pure-Rust container header parser
(MP4/MOV/M4V/3GP, MKV/WebM, and AVI) with no external FFmpeg dependency.
Unparseable or unsupported files are ignored for matching.

```bash
# Build all WASM plugins and stage them next to their plugin.toml manifests
make build-plugins

# Build the entire workspace (core, CLI, SDK, plugins, optional web UI)
make build

# Run all unit, sandbox, plugin, enrichment replay, web UI, and integration tests
make test
```

## Linux builds and distroless container

Both GitHub Actions workflows run on pull requests, pushes to `main`, `v*` tags
and manual dispatch. **Build Annatarr** uploads a Linux amd64 tarball containing
`annatarr` and `annatarr-web`, plus a SHA-256 checksum. The binaries use Debian
13 glibc.

**Build Annatarr container** checks daemon startup and socket creation. Only
pushes publish to `ghcr.io/<owner>/<repository>` (lowercase) using the workflow
token with package write access. Each push gets a `sha-<full-commit>` tag.
Main also updates `latest` and version tags retain their names.

Push a version tag such as `v0.1.0` to create a GitHub Release. The binary
workflow calls the container workflow for that tag and waits for both the
archive and the tested GHCR image. It verifies the checksum, attaches the
archive and checksum to the release, and adds the image link and pull command
to GitHub's generated notes. Tags containing a hyphen, such as `v0.1.0-rc.1`,
produce prereleases. Manual runs and branch pushes do not create releases.

### Container with web UI

The distroless image starts the daemon and web UI. Open http://127.0.0.1:8088
and sign in as `admin` with the password you supplied. Publish only on loopback
unless you have configured a secure reverse proxy. Pass `watch` as the container
command to run just the daemon without a web password.

| Container path | Purpose |
| --- | --- |
| `/config` | TOML configuration at `/config/config.toml`. Seed empty bind mounts from [the example](container/config.toml). |
| `/data` | SQLite database, Unix socket and installed plugins |
| `/media` | Writable library root. Use container paths such as `/media/movies` in the UI. |

The default configuration enables dry-run mode and has no active plugins.
Mount only library directories you want Annatarr to manage. Completed imports
also require a download mount and explicit import configuration.

#### Rootless Podman Quadlet

Run these commands from the checkout in Bash. Edit the [Quadlet](container/annatarr.container)
if your library is outside `~/Media`. The user namespace maps UID/GID 65532
to your account, so your account needs write permission on the mounted paths.
For a private image, authenticate Podman to GHCR first.

```bash
mkdir -p ~/.config/containers/systemd ~/.config/annatarr ~/.local/share/annatarr ~/Media
cp -n container/config.toml ~/.config/annatarr/config.toml
cp container/annatarr.container ~/.config/containers/systemd/
read -rsp 'Web password: ' password && echo
(umask 077 && printf 'ANNATARR_WEB_PASSWORD=%s\n' "$password" > ~/.config/annatarr.env)
unset password
systemctl --user daemon-reload
systemctl --user start annatarr.service
journalctl --user -u annatarr.service -f
```

#### Local Docker build

Set `ANNATARR_WEB_PASSWORD` in your shell and ensure UID 65532 can write
to the host media directory. Docker populates a fresh named config volume
with the bundled TOML file.

```bash
docker build -t annatarr:local .
docker run -d --name annatarr -p 127.0.0.1:8088:8088 \
  -e ANNATARR_WEB_PASSWORD -v annatarr-config:/config -v annatarr-data:/data \
  -v "$HOME/Media:/media:rw" annatarr:local
docker exec annatarr /usr/local/bin/annatarr plugins update kino
```

## Running without plugins

Annatarr can start with no plugin entries. Set `enabled = false` or remove the
plugin entry and restart the daemon. Library folders and source bindings can stay
in the configuration. Feeds and indexers pause when none of their bound plugins
are active. Unbound sources run when at least one plugin is active. Check the
spelling of bindings if a source unexpectedly stays idle.

Disabling a plugin preserves its database records. Enable it again under the same
name and restart to resume. An explicitly enabled plugin still needs a valid
WASM file and manifest.

To permanently remove records, back up the database, open **Plugin settings →
Retained plugin data**, expand **Review deletion**, and type the exact plugin
name. Deletion removes the plugin's titles, monitoring choices, folder and file
records, candidates, grab history and saved preferences. It leaves media files,
configuration, shared releases and logs intact. It does not cancel downloads.
Configured folders will be registered again if you re-enable the plugin.

### Sidecar activity

The plugin panel shows which media types a sidecar such as Babel can currently
handle. Disabling Kino stops new subtitle requests for Kino’s files, even if
another movie plugin is active. Saga’s shows remain eligible. With no compatible
media plugin loaded, Babel stays **Idle** and keeps its settings. Re-enabling
the owner makes retained files eligible for future requests.

`GET /api/v1/sidecars/providers` returns each provider’s declared
`capability.media_types` and the subset currently available in
`effective_media_types`. Healthy sidecars also include this subset in
`GET /api/v1/plugins`. An empty list means idle. Activity reflects loaded
plugins, regardless of whether their libraries contain files.

### Intent dispatch and subtitle priority

The daemon and standalone CLI use typed requests in `annatarr_core::intent`.
The host resolves each request against the current runtime and uses the
selected plugin’s grants. Plugins cannot dispatch requests to one another.

| Intent | How the host selects a provider |
| --- | --- |
| `sidecar.fetch` | Match the file owner, media type and subtitle capability, then apply provider priority. |
| `metadata.enrich` | Use the active owner of the media record and its schema. An owner without enrichment grants leaves the record unchanged. |
| `discovery.browse` | Use the requested feed and provider while its media type is active. |

To prefer Babel, add this line **before the first section** in `config.toml`
and restart the daemon.

```toml
subtitle_priority = ["babel"]
```

List plugin names in the order you want them tried. Unavailable providers
are skipped. Other compatible providers follow in registration order.
This setting does not change the order of services inside Babel.

For example, `annatarr media subtitles --id 42 --lang en --lang fr` checks
existing and embedded subtitles first. If the first provider supplies English,
the next provider receives only the request for French. A missing result or
provider error allows fallback. Without explicit languages the first successful
external provider ends the search using its own defaults. A local file error
stops the operation.

Use `--plugin babel` to run only Babel or `--plugin embedded` for extraction
alone. The API accepts the same choices through `plugin` and `languages` on
`POST /api/v1/media/42/sidecars`. Reports list attempts in order, so a
`missing` or `failed` entry can precede a `downloaded` result. An empty list
means no attempt was needed or eligible. Debug logs include intent names and
elapsed time.

### Reloading plugins during active work

Each successful load creates a new generation of the plugin. If validation
fails, the existing generation stays active. Unloading, replacing or
automatically disabling a plugin retires its generation. Queued Wasm calls
stop waiting, and late results cannot affect the replacement’s health.
A blocking worker keeps its concurrency slot until it exits.

Sidecar requests depend on both the media owner and the provider. For example,
disabling Kino during a Babel request cancels the movie lookup without
interrupting Babel’s work for Saga. Annatarr checks both generations before
publishing a subtitle file. Re-enabling Kino does not revive cancelled requests.
Cancellation cannot undo files already published, database commits already
submitted or requests already accepted by a remote service.

## Try the web UI

Run `just demo` from the repository root with Python 3, Rust, and the WASI target
installed. Open http://127.0.0.1:8088 and sign in as `admin`. The
terminal prints a temporary password unless you supplied `ANNATARR_WEB_PASSWORD`.
This starts a disposable dry-run database with sample files and no configured
feeds, metadata grants or clients. Ctrl+C stops both processes and discards the demo.

- In Movies or TV Shows, choose **Add to Movies** or **Add to TV Shows**.
  **Add new** tracks a title without a file. In **Import and match**, enter a server folder and review unlinked movies. The demo starts with all files linked.
  Select a movie quality badge or an episode to view its path and size.
- Open **TV Shows → Glass Harbor** and expand the seasons. Pause a season and
  check the child monitoring labels. Choose **Edit** to change the quality
  cutoff, add tags or notes, or toggle monitoring for the whole series.
- Movies and TV Shows open in **Posters**. Use **View** to switch to **Covers**
  or **Table**. Filtering keeps the selected view.
  The demo includes original sample posters. For movies using Radarr or TMDB and shows using TMDB, **Refresh metadata**
  saves the poster path. Browsers load posters directly from image.tmdb.org
  without a referrer. Titles without artwork retain their title cards.
- In **Plugin settings**, change the default cutoff, upgrade policy or TMDB
  language. Save, revisit the page, then try **Restore defaults**.

To run against the normal configuration and persistent database, stop the demo
and use `ANNATARR_WEB_PASSWORD='your-local-password' just webui` with the default
socket. This runs pending migrations and starts configured polling. Back up the
database before upgrading. Restarting a demo always starts fresh.

## Named libraries

Use **Library → Add library** or **Settings → Libraries** to create a named
library. For example, select the Movies plugin and enter Kids Movies to create
`/library/kids-movies`. Renaming it keeps the URL and ID stable. Expand a
library in Settings to change its layout, monitoring and quality defaults or
toggle metadata refresh. Credentials and provider selection remain per plugin.

Each library owns its titles and watched folders. Choose the destination when
adding a folder or browsing Discover. The same title can appear in multiple
libraries, with independent monitoring and file matches. Feed processing still
chooses one winner per release. An approved Seerr request can open the selected
library’s add form for review. Seerr handles its own download destination.

The first daemon startup after upgrading assigns existing titles and roots to
each plugin’s default library. Movie and show URLs become `/library/movies` and
`/library/tv-shows`. Existing plugin URLs redirect. Configured roots continue
to use the default library. To remove a custom library, detach its folders,
remove its tracked entries and type its name to confirm. Files stay on disk.

## Metadata providers

In **Administration → Metadata**, select a provider for each library and click
**Save provider**. For a movie, use **Find match** to confirm the identity first. **Refresh metadata** reuses the saved provider ID. Settings are
saved per plugin. Refreshes send the title or provider ID to the selected service.
The offline demo has no network grants. Existing installations can merge the
host lists from [config.example.toml](config.example.toml) and restart the daemon.

| Provider | Library | Identifier under Edit | Authentication |
|---|---|---|---|
| TMDB Direct (default) | Movies, TV Shows | TMDB ID | TMDB key or token |
| Radarr Skyhook | Movies | TMDB ID | None |
| Sonarr Skyhook | TV Shows | TVDB ID | None |
| TVMaze | TV Shows | TVMaze ID | None |
| Custom proxy | Movies, TV Shows | TMDB ID for movies, TVDB ID for shows | Optional bearer token |

For TV shows without an ID, the keyless adapters look for a unique normalized title. For ambiguous titles, enter an ID in **Edit**. Skyhook uses the English series routes. These hosted services
are operated by Sonarr and Radarr. Third-party access terms and availability
are unconfirmed. [TVMaze](https://www.tvmaze.com/api) supplies numbered
episodes under [CC BY-SA](https://creativecommons.org/licenses/by-sa/4.0/).

### Custom proxy

Set the base URL under the appropriate plugin's grants in `config.toml`.
Keep any existing grants for other providers. The proxy needs a public HTTPS
address. Private and loopback hosts are blocked by the daemon's network policy.

```toml
[plugins.grants]
proxy_url = "https://metadata.example.org/api/"
credentials = { proxy = { secret_env = "METADATA_PROXY_TOKEN" } }
```

Omit the proxy credential for a keyless service. Restart the daemon, then
choose **Custom proxy** in Metadata. Movies use `v1/search?q=…` and
`v1/movie/{tmdbId}` with Radarr-compatible JSON. TV uses
`v1/tvdb/search/en/?term=…` and `v1/tvdb/shows/en/{tvdbId}` with
Sonarr-compatible JSON. Annatarr appends these paths to the base URL.
The proxy never receives the TMDB Direct credential.

### Discover movies

Build with `just build-plugins` or `make build-plugins`. Existing installations can
copy the `discovery` entry and grants from [config.example.toml](config.example.toml)
and restart the daemon. Enable a
media plugin that exposes `movie`. Configure TMDB Direct under **Administration →
Metadata** or supply the read access token through `TMDB_API_KEY`.

Open **Discover** to browse trending, popular, top-rated and upcoming movies.
These feeds use public rankings. Annatarr checks external IDs locally to mark
movies already in your library. **Preview & add** opens the existing movie
match flow, where you review and confirm the movie before it is added.

Each feed declares a single media type. The daemon lists a feed only while at
least one healthy, enabled media plugin exposes that exact type. This works
independently of plugin names and load order. If there are no compatible feeds,
the sidebar hides Discover and direct feed requests return HTTP 404.

To build another provider, implement `annatarr_plugin_sdk::discovery::Guest`
and invoke `export_discovery!` as in [discovery](plugins/discovery/src/lib.rs).
Declare `[capabilities.discover]` in the manifest and omit `plugin.media_type`.
The standalone [WIT world](wit/world.wit) uses the existing 0.2 package.
Return at most 32 feeds from `list-feeds` and up to 50 results per page from
`discover`. External ID keys match library properties such as `tmdb_id`.
HTTP requests run through the host's grant checks and cache. Providers never
receive the library or its credentials.

- `GET /api/v1/discovery/feeds` lists compatible feeds.
- `GET /api/v1/discovery?plugin=discovery&feed=trending&page=1` reads a page.

### TMDB Direct

Start the persistent app with `just webui`. Under **Administration → Metadata**,
paste your [TMDB API key or API Read Access Token](https://www.themoviedb.org/settings/api)
and choose **Test & save**. Annatarr validates it with TMDB before replacing any
saved credential. Movies and TV Shows share the credential immediately.

The daemon stores it in plaintext in an owner-only `tmdb.secret` file inside
the data directory. Exclude this file from source control and shared backups.
**Remove saved credential** deletes the file and restores any credentials
loaded from the environment or configured files at startup. The optional
`TMDB_API_KEY` environment variable still expects the API Read Access Token.

For existing configurations, copy the show plugin's `grants` block from
[config.example.toml](config.example.toml). The offline demo has no network grants.
Open **TV Shows**, choose a series and click **Refresh metadata**. To disambiguate
a title, use **Edit** to enter the numeric TMDB series ID from its TV page.
Choose the language under **Plugin settings**. Refresh again after changing it.

The plugin requests series details and up to 42 seasons including specials.
It adds episodes and updates titles and air dates without deleting old entries
or changing file links and monitoring choices. Counts include known episodes
without files. The provider does not supply artwork to this UI yet.

This product uses the TMDB API but is not endorsed or certified by TMDB.

## Embedded plugin schemas

The [show schema](plugins/saga/src/schema.rs) and
[movie schema](plugins/kino/src/schema.rs) are written in Rust.
Both use [shared settings](plugins/schema_common.rs) and derive cutoff choices
from their quality rankings.
Rebuild with `just build-plugins` and restart the daemon after editing them.
The runtime needs only the WASM and its sibling `plugin.toml` for each plugin.

`describe` supplies fields and ranked qualities. Optional `describe-ui` and
`describe-settings` exports return JSON strings limited to 64 KiB each.
The host checks component names, field references, available choices and defaults.
A plugin with no layout uses a table. Plugins with settings receive validated
string pairs through `configure` on each fresh instance. The Rust SDK exposes
these with `annatarr_plugin_sdk::setting("name")`. Keep credentials in host grants.

The web form uses select and toggle definitions. Values are installation-wide.
Precedence from lowest to highest is embedded defaults, the plugin's `settings`
table in `config.toml`, then saved web preferences. For example, inside the
movie plugin entry:

```toml
[plugins.settings]
language = "en-AU"
allow_upgrades = "false"
quality_cutoff = "1080p-bluray"
```

Plugin-dependent choices are validated when the component loads.
The API exposes definitions and effective values through `GET /api/v1/schemas`.
`PUT /api/v1/plugins/{name}/settings` replaces saved overrides with a JSON object
of string pairs. An empty object restores configured defaults. A media item's
own quality cutoff wins over the plugin default.

## REST API & API Keys

`annatarr-web` exposes the core REST API under `/api/v1/*` authenticated by
named API keys. Only SHA-256 hashes are stored in SQLite; plaintext keys are
shown once at creation.

Manage keys from **Settings → API Keys** in the Web UI or from the CLI:

```bash
annatarr api-keys create --name "Home Assistant" --scope read
annatarr api-keys list
annatarr api-keys revoke --id 1
annatarr api-keys delete --id 1
```

Scopes:
- `read` (default): permits `GET` and `HEAD` requests only.
- `full`: permits all endpoints except API key management (`/api/v1/api-keys*`).

Pass the key in either header (query parameters are ignored):

```bash
curl -H "Authorization: Bearer ann_..." http://127.0.0.1:8088/api/v1/health
curl -H "X-Api-Key: ann_..." http://127.0.0.1:8088/api/v1/media
```

API key management endpoints remain restricted to the local Unix socket and
authenticated Web UI sessions; browser session cookies are not accepted on
`/api/v1/*`. When `annatarr-core` is compiled with `--features api-http` and
`[api.http]` is configured, the loopback HTTP API listener accepts the same
database-backed API keys alongside an optional static `token_env`/`token_file`.

## Configuration

Annatarr looks for `config.toml` in the working directory. Use `--config PATH`
(or `ANNATARR_CONFIG`) to select a file explicitly.

```bash
annatarr config init       # Create config.toml
annatarr config validate   # Check types and runtime policy
annatarr config show       # Print effective JSON with URLs masked
```

Use lowercase filenames and snake_case keys. Edit [config.example.toml](config.example.toml)
as a reference. Paths inside settings are relative to the daemon's working
directory. Plugin manifests stay in TOML.

Use trusted configuration files. Reference credentials with `*_env` or `*_file`.
The daemon resolves them after validation. Neither validation nor display contacts
download clients or verifies the credentials.

## Quick Start

1. Initialize configuration and database:
   ```bash
   cargo run -p annatarr -- init
   ```
2. Test a plugin directly without running the daemon:
   ```bash
   cargo run -p annatarr -- plugins test \
     --name saga \
     --title "Show.Name.S01E02.1080p.WEB-DL.x264"
   ```
3. Add monitored items:
   ```bash
   cargo run -p annatarr -- media add --plugin saga --title "Show Name"
   cargo run -p annatarr -- media add --plugin kino --title "Dune" --prop year=2021
   ```
4. Start the headless daemon:
   ```bash
   make run-daemon
   ```
5. (Optional) Start the separate web UI (binds `127.0.0.1:8088` by default):
   ```bash
   ANNATARR_WEB_PASSWORD="choose-a-strong-password" cargo run -p annatarr-web
   ```

## Upgrading to Annatarr

See the [roadmap](ROADMAP.md) for the current priorities.

Stop the old daemon and back up the data directory before upgrading. Keep the same
`app.data_dir`. New installations use `annatarr.db`. If only `mediamon.db` exists,
Annatarr opens that file in place and runs pending migrations on startup. If both
exist, `annatarr.db` takes precedence. Previously stored incorrect torrent references
are not rewritten.

Run `make build` to rebuild the host and bundled plugins. External plugins must
be rebuilt for the renamed `annatarr:plugin@0.2.0` WIT package. Update service commands
to `annatarr` and `annatarr-web`, rename the web environment variables to
`ANNATARR_WEB_USER` and `ANNATARR_WEB_PASSWORD`, and align `api.unix_socket` with the
web client's `--socket` option. Both default to `./data/annatarr.sock`.

## Downloader components

The qBittorrent and SABnzbd downloader WASM components live in the
`annatar-plugins` repository (`plugins/qbittorrent` and
`plugins/sabnzbd`). Existing download client settings work
unchanged. Run `just build-plugins` (with `rustup target add wasm32-wasip2`)
to build and stage them into `plugins/`. At runtime the daemon searches
`app.plugins_dir`, `data/plugins/`, and `plugins/` for
`<client>/<client>.wasm`.

The [downloader interface](wit/downloader/world.wit) is separate from media
plugins. Each component describes requests, normalizes queue and history items,
and interprets submission responses. The host checks the operation and endpoint,
handles credentials, cookies, HTTP and payloads, and retains the grab policy
and dry-run gate. A component receives response bodies but has no direct
network or filesystem access.

To test a trusted replacement, build the components in `annatar-plugins` and
point the daemon to the desired file before starting it.

```sh
cargo build --manifest-path ../annatar-plugins/Cargo.toml --locked --release \
  --target wasm32-wasip2 -p qbittorrent -p sabnzbd
export ANNATARR_QBITTORRENT_WASM="$PWD/../annatar-plugins/target/wasm32-wasip2/release/qbittorrent.wasm"
export ANNATARR_SABNZBD_WASM="$PWD/../annatar-plugins/target/wasm32-wasip2/release/sabnzbd.wasm"
```

Each override applies to one client type. The daemon caches the loaded
component for a given path. Restart after changing a file or unset the variable
and restart to restore the staged version. Only use trusted components
because their reported job states and paths affect imports. A new client
protocol also needs a host request policy and connection settings.

## Connect SABnzbd and indexers

Open **Settings → Download Clients** and enter the SABnzbd base URL reachable
from the daemon. For example, use `http://localhost:8080` when both services
share a host and network namespace, or `http://sabnzbd:8080` on a shared
container network where that service name resolves. Use HTTPS for remote
connections. Copy the full **API Key** from SABnzbd's **Config → General**.
Optionally enter an existing SABnzbd category for NZB uploads.

Under **Settings → Indexers**, choose **NZBGeek** for a prefilled Newznab
endpoint, or choose generic **Newznab** or **Torznab** and supply the full
HTTPS API endpoint. Enter the key separately. Optional category IDs are
comma-separated. Lower priority numbers are polled first among web-managed
indexers due together. An explicit category in Search overrides the default.

**Save** tests enabled connections and activates them immediately. **Test
connection** checks the SABnzbd queue or indexer capabilities and a one-result
search without saving. After testing, re-enter a new key to save it. When
editing, leaving the key blank keeps it for the same endpoint and protocol.
Expand a saved connection to edit, disable or remove it. File-managed
connections stay read-only. One active SABnzbd connection is supported.

Web-managed credentials are stored in plaintext in `connections.secret`
inside the daemon data directory, with file permissions 0600. Keep this file
private and exclude it from shared backups. Dry run remains in effect until
you explicitly set `app.dry_run` to false and restart the daemon.

### Indexer definitions

The web UI and TOML use the same presets. To configure a read-only connection
in TOML, reference a definition and provide the API key through an environment
variable or file.

```toml
[[indexers]]
definition = "nzbgeek"
api_key_env = "NZBGEEK_API_KEY"

[[indexers]]
definition = "torznab"
name = "My tracker"
url = "https://example.org/api"
api_key_file = "/run/secrets/tracker"
```

`nzbgeek` includes its API endpoint. Generic `newznab` and `torznab` require
a URL. An explicit name, URL or polling interval overrides the preset default.
Existing manual entries with no definition still work.

The daemon embeds a Zstd-compressed CBOR catalog built from
[A-R-R-Tolkien/annatarr-indexers](https://github.com/A-R-R-Tolkien/annatarr-indexers).
To receive signed updates, pin the publisher's Ed25519 public key in
[config/indexer-source.toml](config/indexer-source.toml) or set
`ANNATARR_INDEXER_PUBLIC_KEY` (or configure `definitions.source` with
`definitions.pinned_key_file` / `definitions.pinned_key_env`). Run
`annatarr indexers update`, pass `--source config/indexer-source.local.toml`
for a runtime override, or use `annatarr indexers update --file PATH` for an
offline copy. The daemon verifies installed signatures again on reload. Saved
web connections retain their settings. Restart to resolve file-managed
connections again. See
[A-R-R-Tolkien/annatarr-indexers](https://github.com/A-R-R-Tolkien/annatarr-indexers)
for authoring, signing, and publishing details.

### Automatic imports

Imports are off by default. Give the daemon access to the same absolute download
paths as the clients. Use a dedicated download root separate from every library,
and an existing writable library root for each plugin. Give each multi-file job
its own directory. If using the systemd example below, move the library paths
to `ReadWritePaths` and allow writes to downloads for cleanup.

Set `app.dry_run = false` when ready to submit downloads and import them.
Add the following to `config.toml`, then restart the daemon.

```toml
[imports]
enabled = true
download_root = "/downloads"
method = "auto"
fallback_to_copy = true
```

The daemon imports tracked jobs as they complete. Manual grabs without a
media item and previously completed grabs are skipped. Original filenames are
preserved, including matching subtitles such as `Episode.en.srt`.

- A finished show uses `Show Title (2008-2013)/Season 01/`.
- A show with no known end year uses `Show Title (2024-Present)/Season 01/`.
- A movie uses `Movie Title (2024)/`.

The show range uses the premiere and the latest known episode date for ended
or cancelled shows. With no start year, the folder uses the title alone.
Imports create folders as needed and leave existing folders in place.

Automatic mode hardlinks qBittorrent files so seeding continues. It moves
SABnzbd files by creating a hardlink and removing the original after verification
and database updates. If linking is unavailable, the daemon can copy the file
and compare its contents before cleanup. Set `fallback_to_copy = false` to
defer imports when linking fails.

Override `method` with `auto`, `move`, `hardlink` or `copy` under
`[imports.qbittorrent]` or `[imports.sabnzbd]`. Only move removes originals
by default. Set `cleanup` explicitly to override this. Removing torrent files
interrupts seeding. For web-managed SABnzbd, use **Download clients → Advanced
import settings** to override the file settings.

A conflicting file, ambiguous library, or unidentified episode leaves the
download in place for retry while the client reports the completed job.
Check daemon logs for the reason. Cleanup removes verified originals and
empty job directories only. Other files and the download root remain in place.

### File-based SABnzbd setup

For a file-managed connection, edit the existing client section in `config.toml`. Use the base URL of your
SABnzbd installation, including any reverse proxy subpath.

```toml
[clients.sabnzbd]
enabled = true
url = "http://127.0.0.1:8081"
api_key_env = "SAB_API_KEY"
poll_interval_secs = 30
# category = "annatarr"
```

Supply the full SABnzbd API key to the daemon through `SAB_API_KEY`, or replace
`api_key_env` with `api_key_file` pointing to a private file. If using a category,
create it in SABnzbd first. Use HTTPS for remote servers. Restart the daemon and
check **Queue** with `app.dry_run = true`. When ready to submit real jobs, set
`app.dry_run = false` and restart. Annatarr routes NZB files to SABnzbd and
torrents and magnets to qBittorrent.

Check **Grabs** for job state. After a failure, check the download client's queue
and history before selecting **Candidates → Approve** again. A timeout or missing
job ID can mean that the client accepted the upload without acknowledging it.
Retries are manual. The first retry becomes available after one minute, then the
delay doubles after each failure up to one hour. Repeated feed polls skip existing jobs.

## Capability & Grant Model

Each `.wasm` plugin ships a sibling `plugin.toml` declaring its requested capabilities:

```toml
[plugin]
name = "kino"
version = "0.1.0"
api = "0.2"
media_type = "movie"

[capabilities.enrich]
allow_hosts = ["api.themoviedb.org"]
max_rounds = 4
max_requests_per_step = 5
max_response_bytes = 2000000

[credentials.tmdb]
attach = "bearer"
```

The operator grants access using secret references in `config.toml`.

```toml
[[plugins]]
name = "kino"
path = "./plugins/kino/kino.wasm"

[plugins.grants]
http_hosts = ["api.themoviedb.org"]
credentials = { tmdb = { secret_env = "TMDB_API_KEY" } }
```

The host computes the **intersection** of manifest requests and config grants. Plugins never see credential values; the host attaches them only to allowlisted HTTPS requests and redacts them from logs and `http_audit`.

## Matching movies

Open **Movies → Add to Movies → Import and match**. Scanning a movie folder
lists files for review. Use **Scan & Review** to revisit a folder. A scan
does not add movies or link suggested paths. For an accurate filename, confirm
the parsed title or suggested link directly. This only uses local information.

Use **Find match** to search by title. For example, search for Dune, select the
1984 or 2021 release, then choose **Preview match**. For unlinked files the
picker also offers existing library entries. The preview shows available
metadata and compares the local video length with the provider runtime.
Runtime is a clue because cuts, credits and rounding vary. If a duration is
unavailable you can still review the other details. Choose **Confirm match**
to save the selection. Searches send the query to the configured provider.
Video contents and duration stay local.

Copies from the same year share an entry under **File paths**. A different
year creates a separate title, such as **Dune (2021)**. The first confirmed
entry keeps its original name. Existing movies can be matched from their detail
page, and **Add new** supports searching without a file.

## Hierarchical monitoring

TV libraries can use **Scan & Add Items** to import shows and episodes.
A scan alone records files. An import also builds child rows. After upgrading, run
the import for existing libraries to populate the new relationships. This can add
previously untracked items. The migration itself creates only a root for each
existing item and keeps its ID in `media_items`.

Open **Edit → Monitoring** on a show to pause or resume an imported season or
episode. A paused season blocks automatic selection of new episodes under that
season. Resuming it restores each episode's own preference. File counts show direct
links. A single imported file currently produces one path. Pack expansion and
catalog entries for episodes absent from disk remain on the [roadmap](ROADMAP.md).
Manual candidate approval is still an explicit override.

Plugins can implement the SDK's optional `describe_hierarchy()` hook. Return an
ordered list of up to 16 distinct field names declared by `describe()`. The host
accepts text, date and integer keys. For example, the show plugin returns
`["season", "episode"]`. A parser result that lacks a key stops at the previous
level. A missing export or an empty list selects flat behavior.

The API returns parent IDs, local and effective monitoring flags, and direct file
counts at `GET /api/v1/media/{id}/entities`. Send `{"monitored":false}` to
`PUT /api/v1/media/{id}/entities/{child_id}` to pause a child. Root monitoring
uses the existing media edit endpoint. Imported files are compared to the matched
entity during quality evaluation. Observed files without links retain the legacy
plugin-wide comparison until imported.

## Writing a Plugin

1. Add a crate depending on `annatarr-plugin-sdk` with `crate-type = ["cdylib", "rlib"]`.
2. Implement `annatarr_plugin_sdk::MediaPlugin` (`describe`, `parse_release`, `match_release`, `evaluate`, and optionally `enrich_step`).
3. Export via `annatarr_plugin_sdk::export_plugin!(MyPlugin);`.
4. Add a sibling `plugin.toml` matching `name`, `api = "0.2"`, and `media_type`.
5. Write native unit tests and `EnrichReplayHarness` fixture tests, then compile for `wasm32-wasip2`.

## File Ownership & Shared-Group Setup

Hardlinks and library observation require consistent POSIX permissions across `annatarr` and your download clients:

```bash
# Create a shared media group and add service users
sudo groupadd --system media
sudo usermod -aG media annatarr
sudo usermod -aG media qbittorrent
sudo usermod -aG media sabnzbd

# Set shared group ownership and SGID bit on library directories
sudo chown -R annatarr:media /media/shows /media/movies
sudo chmod -R 2775 /media/shows /media/movies
```

## Recommended Systemd Hardening

Run `annatarr` as an unprivileged service user (`annatarr`) with restricted filesystem and privilege access:

```ini
[Unit]
Description=annatarr headless media monitor
After=network-online.target

[Service]
Type=simple
User=annatarr
Group=media
UMask=0002
WorkingDirectory=/var/lib/annatarr
ExecStart=/usr/local/bin/annatarr watch --config /etc/annatarr/config.toml
ExecReload=/bin/kill -HUP $MAINPID

# Hardening
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
LockPersonality=yes
RestrictRealtime=yes
SystemCallArchitectures=native
ReadOnlyPaths=/media/shows /media/movies /etc/annatarr
ReadWritePaths=/var/lib/annatarr

[Install]
WantedBy=multi-user.target
```

## Standalone search

Open **Search** in the web UI with a configured Torznab or Newznab endpoint.
No media plugin or intermediary is required. Search one indexer or all of them,
filter by protocol, numeric category or subcategory ID, size, age and peers,
and sort the results within each indexer. The server streams each group as it
arrives. Recent and saved searches last for the login session. Search terms
appear in the page URL. Each query requests up to 100 results per indexer.

Manual downloads use the daemon's grab dispatcher, including dry-run and
duplicate checks. The UI uses opaque result tokens valid for up to 15 minutes.
An unassociated grab has a null media ID. Search is a bundled web application
feature. Build `annatarr-web` with `--no-default-features` to omit the page.
The daemon needs its default `torznab` feature for remote searches.

## Signed plugin updates

Annatarr reads signed updates from the `plugin-updates` branch of
[A-R-R-Tolkien/annatarr-plugins](https://github.com/A-R-R-Tolkien/annatarr-plugins).
The main application workflow builds the WASM artifacts and tests the client.
Signing and publication run in the separate plugin repository.

The CLI embeds [config/plugin-source.toml](config/plugin-source.toml) at build
time. The default source stays fixed even when running from a fork or GitHub
Actions. Set `ANNATARR_PLUGIN_PUBLIC_KEY` to the trusted publisher's 32-byte
hex public key. For a private repository, also provide
`ANNATARR_PLUGIN_READ_TOKEN` with read-only Contents access to the plugin
repository. The access token cannot replace the signature verification key.

```sh
annatarr plugins check-updates
annatarr plugins update saga
```

Both commands accept `--source config/plugin-source.local.toml` for a runtime
override. To use a local catalog, copy the default source file and add
`directory = "/path/to/annatarr-plugins/dist"`. Signature checks still apply.
On first install, point the configured plugin path at the managed WASM path
printed by the command. Restart the daemon to load the updated component.
