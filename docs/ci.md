# Deploy from CI

Git is the source of truth for every environment. A pipeline builds what a Git
ref holds into one release, then deploys that release unchanged, signed in with
the [deploy key](deploy-keys.md) of each environment's Core. Nobody deploys from
a laptop.

| Git event | Environment |
| --- | --- |
| Push to `main` | `dev` |
| Prerelease tag, such as `v1.2.0-rc.1` | `staging` |
| Release tag, such as `v1.2.0` | `production` |

To promote, tag the commit that staging validated: it builds the same release,
byte for byte, so production runs what staging tested. To redeploy a ref, run
the pipeline again on it. To go back to the previous release, see
[Roll back](#roll-back).

## 1. Create one deploy key per environment

```sh
rootcx auth login https://dev.example.com
rootcx apps deploy-key create my_app > dev.env
```

Repeat with the staging and production Cores. Each file holds `ROOTCX_URL`,
`ROOTCX_CLIENT_ID` and `ROOTCX_CLIENT_SECRET`.

## 2. Add the pipeline

`rootcx ci` prints a pipeline in two jobs:

- **build** runs `rootcx build`, with no secret, and keeps `rootcx-release.tar`.
- **deploy** runs `rootcx deploy rootcx-release.tar` with the environment's key.
  It has no checkout and runs no project code.

Both install the CLI version that printed the pipeline and check the download
against the release's `SHA256SUMS`. After `rootcx upgrade`, print the pipeline
again to move CI to the new version.

### GitHub Actions

```sh
rootcx ci github > .github/workflows/rootcx.yml
for env in dev staging production; do
  gh api --method PUT "repos/{owner}/{repo}/environments/$env" > /dev/null
  gh secret set --env "$env" --env-file "$env.env"
done
rm dev.env staging.env production.env
```

Then, in **Settings → Environments**, limit which refs can use each key. Any
workflow on any branch can ask for any environment, so without these limits a
pushed branch could read the production key.

| Environment | Deployment branches and tags | Recommended |
| --- | --- | --- |
| `dev` | Branch `main` | |
| `staging` | Tags `v*` | |
| `production` | Tags `v*` | Required reviewers |

Also add a tag ruleset on `v*`, so that only release managers can create
release tags.

### GitLab CI

```sh
rootcx ci gitlab > .gitlab-ci.yml
```

If the repository already has a `.gitlab-ci.yml`, save the pipeline as
`.gitlab/rootcx.yml` and add it with `include: local: .gitlab/rootcx.yml`.

In **Settings → CI/CD → Variables**, add `ROOTCX_URL`, `ROOTCX_CLIENT_ID` and
`ROOTCX_CLIENT_SECRET` once per environment:

- Set **Environment scope** to `dev`, `staging` or `production`.
- Mark every variable **Protected**, and mark the secret **Masked**.

Protect `main` and the `v*` tags, so the keys reach only these jobs. Protected
environments add approvals before production deploys.

Rolling back and accepting a data loss run a pipeline with a variable. New
GitLab projects refuse pipeline variables: in **Settings → CI/CD → Variables**,
set **Minimum role to use pipeline variables** to **Maintainer**.

### Any other CI

On a Linux x86_64 runner with `curl`, pin `ROOTCX_VERSION` to the version you
test with (`rootcx --version`):

```sh
release="https://github.com/RootCX/RootCX/releases/download/cli-v$ROOTCX_VERSION"
curl -fsSL --remote-name-all "$release/rootcx-x86_64-unknown-linux-gnu.tar.gz" "$release/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf rootcx-x86_64-unknown-linux-gnu.tar.gz -C /usr/local/bin
```

Then build once, in a job without secrets, and keep the release:

```sh
CI=true rootcx build --out rootcx-release.tar
```

Deploy it from a job that gets the three variables from the CI's secret store,
scoped to the environment that the job deploys. Serialize the jobs of each
environment.

```sh
rootcx deploy rootcx-release.tar
```

On pull requests, check the change against its base commit with a full clone:

```sh
rootcx diff "$BASE_COMMIT"
```

## Changes that lose data

Removing a field from the manifest drops its column, and changing a field's
type converts its values. Both can lose data, so neither happens silently.

- **In review.** On every pull request or merge request, `rootcx diff` lists
  what the change does to the data contract and fails when it drops or converts
  a column. It reads only Git, so it needs no key, and it cannot see the data, so
  it counts every such column. Make this job a required check to block merging.
  When the loss is intended, add the `accept-data-loss` label. On GitLab, run
  the pipeline again after labeling.
- **At deploy.** Core refuses to drop or convert a column that holds values, and
  changes nothing. The deploy job fails with the columns at stake. Each
  environment holds its own data, so each deploy is accepted on its own. On
  GitHub, run the workflow on the same ref from **Actions → Deploy → Run
  workflow** with **Accept data loss** checked. On GitLab, run a new pipeline
  on the same ref with the variable `ROOTCX_ACCEPT_DATA_LOSS=true`.

Removing a whole entity keeps its table and data. Locally, `rootcx diff`
compares the working tree with `HEAD`, or with any ref you pass, and both
commands take `--accept-data-loss`.

## Roll back

Each Core keeps the last 10 releases it ran for an app, with the commit and the
ref they came from. A rollback runs the release that was active before the
current one again, from that copy: nothing is rebuilt. A release is the whole
app, so a release without a backend or a frontend removes the one in place.

- **GitHub.** From **Actions → Deploy → Run workflow**, pick the ref of the
  environment, such as the release tag for production, and check **Roll back**.
- **GitLab.** Run a new pipeline on that ref with the variable
  `ROOTCX_ROLLBACK=true`.
- **Anywhere.** `rootcx releases <app>` lists what the Core keeps, newest first,
  and `rootcx rollback <app>` runs the previous one again.

A rollback goes through the same data guard as a deploy: if the previous
release would drop or convert a column that now holds values, it needs
`--accept-data-loss` too. A second rollback returns to the release you rolled
back from. The next push or tag deploys from Git again.

## What a CI deploy guarantees

- **One release for every environment.** The same commit builds the same
  release, and `rootcx build` prints its digest (`sha256:…`). The frontend calls
  the Core that serves it, so no environment's address is built in.
- **Dependencies come from Git.** When `CI` is set, as GitHub Actions, GitLab
  CI and most CI systems do, the build installs only what the committed
  `bun.lock` files pin, for the frontend and for `backend/`. The build fails if
  a lockfile is missing or out of date. Core installs the backend with the same
  lockfile and refuses one that does not match `backend/package.json`.
- **No secret where project code runs.** The build job, which runs the
  dependencies and the frontend build, holds no key. The deploy job holds the
  key but only uploads the release.
- **No silent data loss.** A deploy drops or converts columns that hold values
  only when the run accepts it explicitly.
- **A way back.** The previous release runs again in one step, as it was
  built.
- **One deploy at a time.** Each environment runs one deploy at a time, through
  GitHub concurrency or a GitLab resource group.

Without a CI, `rootcx deploy` still builds and deploys the current project in
one step.
