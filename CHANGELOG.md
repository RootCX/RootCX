# Changelog

Core versions. The CLI and the SDK are versioned and released separately; see
[docs/PACKAGES.md](docs/PACKAGES.md) for the package graph and release order.

Releases marked **Breaking** need the matching guide in
[docs/](docs/README.md#migration-guides) before you upgrade.

## 0.36.0 - 2026-12-10

- An install that would drop or convert a column that holds values is refused
  with a 409 naming the columns, and changes nothing. `POST /api/v1/apps` with
  `?acceptDataLoss=true` applies it; the CLI sends it with
  `rootcx deploy --accept-data-loss`. Pipelines that dropped such columns
  silently must now accept the loss. Hosted builder publishes and catalog
  integrations install as before.
- `rootcx diff` (CLI) lists what a change does to the data contract, from Git
  alone, and fails when it can lose stored values. The pipelines from
  `rootcx ci` run it on every pull request (CLI 0.22.0). See
  [docs/ci.md](docs/ci.md).
- Core keeps the last 10 releases of each app, with their commit and ref.
  `POST /api/v1/apps/{app}/releases` applies a release built by `rootcx build`
  in one request, `GET` lists the kept releases and `POST .../releases/rollback`
  runs the previous one again without rebuilding. A release is the whole app:
  one without a backend or a frontend removes the one in place. Releases of an
  app apply one at a time. Rolling back needs the same permissions as deploying
  and goes through the same data guard.
- `rootcx releases` and `rootcx rollback` (CLI 0.22.0). `rootcx deploy`
  records each release with the commit and ref of the CI run, and deploys step
  by step to an older Core. The pipelines from `rootcx ci` gain a rollback
  switch.

## 0.35.0 - 2026-12-10

- A backend archive that ships `bun.lock` is installed with
  `--frozen-lockfile`, so every environment runs the dependency versions that
  Git holds. A lockfile that does not match `backend/package.json` is refused
  with a 400, and the running backend stays in place. Archives without a
  lockfile install as before.
- Backends with a registry or tarball dependency deploy again. Since 0.27.0,
  Bun linked its package cache by absolute path into the staged directory, and
  the links broke once the backend was activated. Each install now gets its own
  cache, removed when the install ends.
- `rootcx build` and `rootcx ci` (CLI 0.21.0) build one release per commit and
  deploy it unchanged to every environment. See [docs/ci.md](docs/ci.md).

## 0.34.0 - 2026-12-09

- `admin:apps.install:{app}` and `admin:apps.deploy:{app}` authorize installing
  and deploying one app; the unscoped keys still cover every app. Uninstalling
  still requires the unscoped `admin:apps.install`.
- `POST /api/v1/apps/{app}/deploy-keys` issues client credentials limited to
  releasing that app. The CLI creates them with `rootcx apps deploy-key create`
  and signs in with `ROOTCX_URL`, `ROOTCX_CLIENT_ID` and `ROOTCX_CLIENT_SECRET`,
  so pipelines deploy without an interactive sign-in. See
  [docs/deploy-keys.md](docs/deploy-keys.md).
- The CLI no longer asks Core to restart the worker after a backend deploy,
  which restarts it already; the extra call required platform admin.

## 0.33.2 - 2026-10-26

0.33.0 and 0.33.1 were withdrawn; this release builds on 0.32.1.

- An unparsable `uuid`, `entity_link`, `date` or `timestamp` value is rejected
  with a 400 naming the expected format, instead of being stored as NULL.
  Timestamps must carry a timezone (RFC 3339); naive values are refused rather
  than assumed UTC. Apps that sent such values to nullable fields silently lost
  them and now get an error.

## 0.32.1 - 2026-10-21

- `describe_app` returns the actions the caller may invoke (description and
  `inputSchema`) and the manifest `instructions`; `list_apps` lists their IDs.
  Actions follow the `call_action` permissions and are never shown through
  collection grants. Tool descriptions steer agents to actions over raw writes.

## 0.30.0 - 2026-09-23 - Breaking

See [ADR 0010](docs/adr/0010-governed-declarative-rules.md) and the updated
[docs/migration-v027.md](docs/migration-v027.md).

- Manifest `checks`, index `where` and index expressions are accepted again,
  written in a governed rule language that Core parses, type-checks and
  compiles itself; raw SQL is never executed.
- Field shorthands for single-field rules: `minimum`, `maximum`,
  `exclusive_minimum`, `exclusive_maximum`, `integer`, `max_scale`,
  `min_length`, `max_length`, `not_blank`, `format`, `pattern`, `json_type`,
  `max_items`.
- `using: "trigram"` declares trigram search indexes; `ops` and `with` remain
  refused.
- Existing rules and indexes are adopted in place when unchanged; changed rules
  are replaced without a window where they are not enforced.
- Rule and unique violations return 422 `rule_violation` and 409
  `unique_violation` instead of 500.
- **Breaking:** new submissions refuse unknown manifest keys (such as
  `onDelete` for `on_delete`, previously ignored), names longer than 63 bytes,
  and non-finite or unparsable numbers. Stored manifests still boot.

## 0.28.0 - 2026-09-18 - Breaking

See [docs/migration-v028.md](docs/migration-v028.md). No runtime behavior
changes and no tenant migration runs.

- Removed the Studio desktop application, the embedded coding engine, and the
  browser crate. Development happens in external editors and coding agents
  through the CLI.
- `@rootcx/ui` moved to its own repository and is consumed as a dependency.
- `rootcx-client` dropped its `tauri` feature.
- The row-access contract is planned as SQL statements before any of it is
  applied, so a contract that cannot compile leaves the database untouched.

## 0.27.1 - 2026-09-17

- Boot no longer fails on historical database objects and stored check or index
  declarations in tenants upgraded from earlier versions.

## 0.27.0 - 2026-09-17 - Breaking

See [docs/migration-v027.md](docs/migration-v027.md).

- Governed row access: shared reads flow through assignments, and sensitive
  fields are enforced with database column privileges
  ([ADR 0006](docs/adr/0006-governed-row-access.md)).
- Resource sharing through explicit relation paths
  ([ADR 0007](docs/adr/0007-resource-sharing.md)).
- Approved backend actions, whose data access and release an administrator
  reviews ([ADR 0008](docs/adr/0008-approved-actions.md)).

## 0.26.0 - 2026-09-16

- Governed public data: a publication exposes an approved set of rows and
  fields. See [docs/publications.md](docs/publications.md).

## 0.25.0 - 2026-09-16 - Breaking

- Cross-app collection CRUD now requires a Core-approved grant naming the
  collection, its operations, and its readable and writable fields
  ([ADR 0004](docs/adr/0004-cross-app-collection-grants.md)).
- Core renews integration OAuth tokens, so rotating providers stop losing them.
- Fixed installing an array field that declares `enum_values`.

## 0.24.x - 2026-09-04 to 2026-09-08

- Bounded worker pool, supervised scheduler, and drain on shutdown.
- Idle workers are reaped again.
- A table created by a migration is governed immediately instead of at reboot.
- Closed rate-limit and invocation-check gaps on collection operations and
  self-actions.
- 5xx responses are logged, and the health probe can fail.

## 0.23.x - 2026-08-31 to 2026-09-03

- A row can be owned through a relationship, not only a column
  ([ADR 0009](docs/adr/0009-delegated-row-ownership.md)).
- Governed action and job worker transactions
  ([ADR 0002](docs/adr/0002-governed-worker-transactions.md)).
- Governance fixes: entity hooks no longer receive unreadable rows, a leading
  comment can no longer slip a privileged statement past the proxy, and an
  ownership resolver no longer answers any calling app.
- Mail transport certificate checks are enforced.

## 0.22.0 - 2026-08-07 - Breaking

See [docs/migration-v022.md](docs/migration-v022.md).

- A field can declare that it owns the row, scoping a role to its own records.
- Five endpoints reachable by any authenticated user now require a permission.
- Resumable large-file uploads and storage streaming through PostgreSQL large
  objects.

## 0.21.x - 2026-07-27 to 2026-07-30

- Official RootCX MCP server ([docs/mcp.md](docs/mcp.md)).
- Support for OpenAI-compatible gateways.
- Images prepared for restricted OpenShift environments.
- Exact decimal manifest type.

## 0.20.x - 2026-06-19 to 2026-07-13

- Durable workflow engine with schedule, record-change, and webhook triggers
  ([ADR 0001](docs/adr/0001-cross-app-automation-engine.md)).
- Worker storage download and job enqueue.
- Stable pagination with an id tie-breaker.
- Reliable long-running application exports.

## 0.19.0 - 2026-06-09 - Breaking

See [docs/migration-v019.md](docs/migration-v019.md).

- Apps lose direct database access. All SQL flows through `ctx.sql()`, which
  Core executes under Row-Level Security.

## Earlier

Releases before 0.19.0 are recorded in the git tags.
