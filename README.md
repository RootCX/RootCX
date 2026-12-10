<p align="center">
  <a href="https://rootcx.com">
    <img src="https://rootcx.com/logo.svg" alt="RootCX" width="60" />
  </a>
</p>

<h1 align="center">RootCX</h1>

<p align="center">
  <strong>Your code. Enterprise built in.</strong><br />
  Run your business applications and AI agents.
</p>

<p align="center">
  <a href="https://rootcx.com/docs"><img src="https://img.shields.io/badge/docs-rootcx.com-blue" alt="Documentation" /></a>
  <a href="https://discord.gg/W7sqMYtdws"><img src="https://img.shields.io/discord/1472936179383930950?color=5865F2&label=Discord&logo=discord&logoColor=white" alt="Discord" /></a>
  <a href="https://github.com/rootcx/rootcx/blob/main/LICENSE.md"><img src="https://img.shields.io/badge/license-FSL--1.1--ALv2-blue" alt="License" /></a>
</p>

RootCX is an application server designed for enterprise use. Build your business
applications and AI agents with the AI coding tools you choose, then deploy them
to RootCX.

The server hosts your business applications, runs your agents, and provides shared
infrastructure with enterprise governance built in. You decide what each person,
service account, and AI agent can do in every application, down to each record.
An agent acts on behalf of a person and never exceeds that person's permissions.
RootCX enforces these rules and records changes to app data in an audit log.

Keep your code in Git. Run RootCX on your own infrastructure or use RootCX Cloud.

## Quick start

Install the CLI on macOS or Linux:

```sh
curl -fsSL https://rootcx.com/install.sh | sh
```

<details>
<summary>Windows</summary>

```powershell
powershell -c "irm https://rootcx.com/install.ps1 | iex"
```

</details>

Open a new terminal. Run the wizard and name your app `purchase_requests`.
Choose RootCX Cloud or [Docker self-hosting](#run-on-your-infrastructure), which
requires an OIDC identity provider:

```sh
rootcx init
```

The wizard connects to Core, the RootCX server, scaffolds your app, and deploys it.

Edit the project, then deploy your changes:

```sh
cd purchase_requests
rootcx deploy
```

The CLI builds the frontend locally and uploads the app to Core.

## Your app is a directory

The scaffold contains a React frontend, a TypeScript backend, and a manifest:

```text
purchase_requests/
├── manifest.json       # Data contract and permission declarations
├── src/App.tsx         # React interface
├── backend/index.ts    # Bun worker
└── package.json        # Frontend dependencies and build command
```

Core creates PostgreSQL tables and collection APIs from `manifest.json`, serves
the frontend, and runs the backend. React apps access Core through `@rootcx/sdk`.

Agents use the same deployment path, with configuration in `backend/agent.json`.

See [packages and architecture](docs/PACKAGES.md) for the SDK and backend interfaces.

## Shared services. Explicit access.

Each app uses the same Core services. Permissions determine which data a person,
app, or agent can access.

| Foundation | What Core provides |
| --- | --- |
| Data | PostgreSQL tables and collection APIs generated from app manifests |
| Identity | OIDC single sign-on and roles for users and agents |
| Permissions | App permissions, row ownership, resource sharing, and sensitive-field access |
| Audit | Database triggers that record data changes, before/after values, and caller attribution; sensitive fields are excluded |
| Agent supervision | Tool approval policies and rate limits |
| Operations | Background jobs, schedules, webhooks, file storage, and encrypted secrets |
| Integrations | Connected accounts, credential bindings, and MCP tools |

Core enforces [row access](docs/row-access.md) through PostgreSQL row-level
security and sensitive-field access through column privileges.
[Cross-app collection grants](docs/cross-app-collections.md) give workers explicit
access to another app's data. [Approved actions](docs/approved-actions.md) let
administrators review the data access a backend action requests.

Agent tool calls must satisfy the agent's permissions and the authority delegated
to the run. Tool policies can require human approval.

## Keep your development workflow

Install the RootCX skills for your coding agent. This requires Node.js and npm:

```sh
npx skills add rootcx/skills
```

Core's [MCP server](docs/mcp.md) exposes workspace context, manifest validation,
and governed data operations. Builds and deployments use the CLI.

Build once with `rootcx build`; deploy the archive with
`rootcx deploy rootcx-release.tar`. [CI pipelines](docs/ci.md) use
[app-scoped deploy keys](docs/deploy-keys.md) for automated releases.

## Run on your infrastructure

Core runs with PostgreSQL. For local Docker setup, install Docker with Compose
and configure an OIDC identity provider before choosing **Self-host (Docker)**
in `rootcx init`.

Set these environment variables in the terminal where you run the CLI:

| Variable | Value |
| --- | --- |
| `ROOTCX_OIDC_ISSUER` | Your identity provider's issuer URL |
| `ROOTCX_OIDC_CLIENT_ID` | The client ID registered with that provider |
| `ROOTCX_OIDC_CLIENT_SECRET` | The corresponding client secret |

Register `http://localhost:9100/api/v1/auth/oidc/callback` as the redirect URI.
The CLI starts Core and PostgreSQL through Docker Compose, then opens SSO to
connect. See [authentication provisioning](docs/PACKAGES.md#authentication-provisioning)
for the setup requirements.

## Documentation

- [Documentation](https://rootcx.com/docs): guides and API reference
- [Governance guides](docs/README.md): access rules, approvals, and migration steps
- [Changelog](CHANGELOG.md): release history and breaking changes

## Community

- [Discord](https://discord.gg/W7sqMYtdws): questions and discussion
- [GitHub Issues](https://github.com/rootcx/rootcx/issues): bugs and feature requests

## License

RootCX is source-available under [FSL-1.1-ALv2](LICENSE.md). Each version becomes
available under Apache 2.0 on the second anniversary of its release. See the
license for permitted uses and conditions.
