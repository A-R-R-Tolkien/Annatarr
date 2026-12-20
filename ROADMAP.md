# Annatarr roadmap

## 1. Download reliability

- [x] Track qBittorrent uploads using torrent info hashes and normalize magnet identifiers.
- [x] Submit NZBs to SABnzbd with optional categories and track the returned job ID through processing.
- [x] Allow manual retries of failed grabs with persistent attempt counts, exponential cooldowns and atomic claims.
- [x] Reconcile every active grab, including jobs older than the newest 200 records.
- [x] Poll clients independently and preserve the last successful snapshot during outages.
- [x] Delete media and library records with their dependent rows in SQLite transactions.
- [x] Test retry races, rollback, older jobs, malformed responses and torrent identifiers.

## 2. Universal media engine

**Acceptance test:** install a music plugin exposing artists, albums, tracks, audio
qualities and cover art on an unchanged Annatarr core and web build. Repeat with
an audiobook, anime, comic or podcast plugin. Existing movie libraries must keep
working without a hierarchy.

### Capability status

| Capability | Current status | Next deliverable |
| --- | --- | --- |
| WASM sandbox | Implemented including bounded schema exports | Audit future extension capabilities |
| Plugin SDK | Implemented | Version extensions and retain compatibility with flat plugins |
| Plugin grants | Implemented | Show requested and effective access before enabling |
| Dynamic media schemas | Implemented | Entity types, relationships, identifiers and artwork |
| Dynamic forms | Select and toggle settings implemented | Conditional fields and numeric ranges |
| Dynamic library tables | Plugin-defined columns | Saved filters and sorting |
| Plugin-defined qualities | Implemented | Reusable host quality profiles and upgrade policies |
| Hierarchical entities | Ordered paths implemented | Typed child metadata and independent identifiers |
| Nested monitoring | Parent gating and child switches implemented | Catalog completeness and missing items |
| Declarative UI layouts | Tables, grids, badges, metadata and accordions | Artwork and more components |
| Embedded Pkl schemas | Both reference plugins | Additional plugin examples |
| Dynamic plugin settings | Validated and persisted per installation | Per-user preferences |
| Discovery and installation | Needed | Discover manifests, review grants and opt in |
| Multi-entity file mapping | Many-to-many storage implemented | Parse all members of packs and multi-episode files |

### Ownership

The core owns persistence, relationships, monitoring, search orchestration, indexer
and download clients, scheduling, credentials, HTTP, metadata storage, quality
profiles, file operations, notifications, calendar, permissions and rendering.
Plugins own media vocabulary, field semantics, identity and matching, release
parsing, metadata provider requests, quality labels and rankings, naming conventions,
release dates and presentation hints. Keep media names out of host control flow.

### Delivery order

1. **Entities, files and monitoring**
   - [x] Preserve existing root IDs, build ordered child paths from plugin fields and link imported files.
   - [x] Support inherited monitoring, child switches, API access and the web monitoring panel.
   - [x] Scope quality comparisons for imported files to the matched entity.
   - [ ] Populate missing items and collection totals from metadata.
   - [ ] Map packs, multi-episode files, multi-disc albums and split books to all covered entities.
   - [ ] Support independent identifiers, artwork, cross-links, typed child properties and metadata refresh.
   - [ ] Reconcile scans, renames, removed files and quality upgrades against the affected entities.
2. **SDK and distribution**
   - [x] Support an optional describe-hierarchy export and ordered show paths with a flat fallback.
   - [ ] Extend the versioned WIT contract for entity definitions, UI and settings. Validate limits,
     field references and relationships before registration. Support flat schemas by default.
   - [x] Allow plugin authors to use lowercase schema/media.pkl, ui.pkl, settings.pkl and quality.pkl.
     Evaluate and validate these in build.rs, embed the results in WASM and expose them through
     describe, describe-ui and describe-settings. Support equivalent exports from other languages.
   - [x] Distribute only plugin.toml and the WASM component. Keep identity, compatibility and
     permission requests in TOML. Never evaluate a downloaded plugin's Pkl source on the host.
3. **Generic rendering and settings**
   - [ ] Generate navigation, search, filters, forms, detail pages, calendar events and library views.
   - [x] Offer poster and cover grids, tables, accordions, metadata panels and badges.
   - [ ] Add artwork, progress bars, galleries, tabs, calendars and statistics. Validate icons, artwork ratios, fields and nesting.
     Keep HTML, CSS, scripts, accessibility and responsive behavior under host control.
   - [x] Render show seasons as accordions with episode tables.
   - [ ] Render albums as covers with track lists.
   - [x] Generate controls for language, upgrade policy and quality cutoff with installation-wide persistence.
   - [ ] Add region, provider and per-user preferences.
     Apply core defaults, plugin defaults, config.pkl overrides and per-user preferences in order.
     Reject invalid overrides and prevent presentation preferences from granting privileges.
4. **Plugin lifecycle and proof**
   - [ ] Discover installed manifests, check compatibility and preview capabilities before enabling.
   - **Plugin update implementation order**
     1. [ ] Build the plugin manager and CLI with versioned local installation, removal and manual rollback. Activate changes on daemon restart.
     2. [ ] Add a signed repository, package verification, installation and update checks.
     3. [ ] Add web controls for installation, updates, removal and rollback. Show release notes and require approval for expanded permissions.
     4. [ ] Add opt-in automatic updates with version pinning and automatic rollback on activation failure. Pause for permission changes.
     5. [ ] Add safe hot reload and support for trusted third-party repositories.

     Preserve plugin data, preferences and disabled status across updates. Keep the core usable offline with zero plugins installed.
   - [ ] Migrate show and movie plugins incrementally. Test old components and existing data.
   - [ ] Deliver a music plugin as the acceptance test, including library discovery, monitoring,
     metadata, acquisition, album artwork and track completion without host changes.

## 3. Observability

- [x] Report failed web actions and queue outages.
- [ ] Show per-client connection health, last successful poll and snapshot age.
- [ ] Surface feed errors, plugin health and background task failures through the API and web UI.
- [ ] Record submission errors and provide a recovery flow for ambiguous submissions after timeouts or crashes.

## 4. Performance and storage

- [x] Index active grabs and match each client reference using a hash map.
- [ ] Fetch qBittorrent queue and history in one request per poll.
- [ ] Bound client snapshot retention and prune old records.
- [ ] Profile candidate queries, add indexes where needed and paginate large active sets.

## 5. Web experience

- [ ] Add a dedicated retry button, countdown and attempt history on the Grabs page.
- [ ] Add success notifications, inline error messages and clearer download progress.
- [ ] Improve navigation and library browsing with search, filtering, sorting and pagination.

## 6. Maintainability

- [ ] Split web routing, authentication, templates, static assets and tests into separate modules.
- [ ] Add CI checks for formatting, Clippy, plugin builds and workspace tests.
- [ ] Add regression coverage for manual rejection across repeat polls and live-client compatibility tests.
- [ ] Keep local configuration, generated artifacts and runtime data out of version control.
