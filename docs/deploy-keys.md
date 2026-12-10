# Deploy keys

A deploy key lets an automated pipeline release one app to one Core without an
interactive sign-in. It is an OAuth 2.0 client-credentials pair
([RFC 6749 section 4.4](https://www.rfc-editor.org/rfc/rfc6749#section-4.4))
of the app's deploy account, an ordinary service account.

## Create a key

Sign in to the Core you deploy to, then create the key from the app's ID:

```sh
rootcx auth login https://staging.example.com
rootcx apps deploy-key create my_app > ci.env
```

Standard output is the environment file to store as pipeline secrets; the
secret is not shown again. Standard error names the credential ID and its expiry
(90 days by default, `--expires-in-days` from 1 to 365).

Creating a key requires `admin:service_accounts.manage` and authority to install
and deploy the app. As for every service account, any holder of
`admin:service_accounts.manage` can also add credentials to an existing deploy
account.

Create one key per environment. A key exists only on the Core that issued it,
so a staging key cannot deploy to production.

## Use a key

```sh
export ROOTCX_URL=https://staging.example.com
export ROOTCX_CLIENT_ID=...
export ROOTCX_CLIENT_SECRET=...
rootcx deploy
```

When `ROOTCX_CLIENT_ID` and `ROOTCX_CLIENT_SECRET` are set, every CLI command
exchanges them for a short-lived access token. The saved session is ignored and
nothing is written to disk. `ROOTCX_URL` is required with them, and empty values
count as unset, so a missing pipeline secret fails instead of falling back to
another Core.

[ci.md](ci.md) provides ready-made GitHub Actions and GitLab CI pipelines that
deploy each environment from Git with its key.

## What a key can do

The deploy account of `my_app` is `sa+deploy.my_app@localhost`. Its role
`app:my_app:deployer` grants:

| Permission | Allows |
| --- | --- |
| `admin:apps.install:my_app` | Installing and updating the app's manifest |
| `admin:apps.deploy:my_app` | Uploading the app's backend and frontend, listing its releases |

Rolling back needs both, like a deploy.

Like every installer, the deploy account then becomes the app's administrator
(`app:my_app:*`): it can read and write the app's data and approve access to it,
and the crons and webhooks the manifest declares run with its authority. It
cannot release, read or administer another app, and it cannot uninstall apps.

The scoped forms apply to these release routes only; builder publication,
action approval and uninstalling still require the unscoped keys.

Deploying code means trusting that code on the Core host, as described in
[ADR 0008](adr/0008-approved-actions.md): a deploy key confines which app a
pipeline releases, not what the released code does once it runs.

## Rotate and revoke

Creating another key adds a credential to the same deploy account; earlier keys
remain valid until they expire or are revoked. Revoke a single key with:

```http
DELETE /api/v1/service-accounts/{clientId}/credentials/{credentialId}
```

Prefer revoking keys to disabling the deploy account: disabling it also stops
the crons and webhooks it owns.
