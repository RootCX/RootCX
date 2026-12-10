use anyhow::Result;
use clap::{Parser, Subcommand};

mod archive;
mod auth;
mod bun;
mod ci;
mod cmd_actions;
mod cmd_agents;
mod cmd_apps;
mod cmd_auth;
mod cmd_completions;
mod cmd_releases;
mod cmd_data;
mod cmd_status;
mod cmd_workflows;
mod config;
mod deploy;
mod diff;
mod docker;
mod init;
mod logo;
mod oidc;
mod scaffold;
mod session;
mod sse;
mod theme;
mod upgrade;
#[cfg(test)]
mod testutil;

#[derive(Parser)]
#[command(
    name = "rootcx",
    version,
    about = "Code, deploy and manage RootCX apps.",
    override_help = ROOT_HELP,
    disable_help_subcommand = true,
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

const ROOT_HELP: &str = "\
Code, deploy and manage RootCX apps.

USAGE
  rootcx <command> <subcommand> [flags]

CORE COMMANDS
  init         Create, scaffold, and deploy a new app
  new          Scaffold an app in a new directory
  deploy       Deploy the current project or a built release
  build        Build a release to deploy to any environment
  diff         Show what a change does to the app's stored data
  releases     List the releases Core keeps for the app
  rollback     Return the app to the release it ran before
  ci           Print a CI pipeline that deploys from Git
  status       Show connection and project status

APP MANAGEMENT
  apps         Manage installed apps
  data         Read and write app data
  agents       Manage agents
  workflows    Manage workflows

AUTHENTICATION
  auth         Manage authentication (login, logout, whoami)

ADDITIONAL
  upgrade      Update rootcx to the latest version
  completions  Generate shell completions

FLAGS
  -h, --help     Print help for a command
  -V, --version  Print version

ALIASES
  i  -> init
  n  -> new
  d  -> deploy
  s  -> status

EXAMPLES
  $ rootcx init
  $ rootcx new my-app && cd my-app
  $ rootcx deploy
  $ rootcx ci github > .github/workflows/rootcx.yml
  $ rootcx auth login https://core.example.com
  $ rootcx apps list
  $ rootcx agents invoke my_app \"hello\"

ENVIRONMENT
  ROOTCX_URL, ROOTCX_CLIENT_ID, ROOTCX_CLIENT_SECRET
               Deploy non-interactively from CI (see `rootcx auth --help`)
  CI           When set, deploy installs dependencies only from bun.lock

LEARN MORE
  Use `rootcx <command> --help` for details on a command.
  Docs: https://rootcx.com/docs
";

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Create, scaffold, and deploy a new app
    #[command(alias = "i")]
    Init,
    /// Scaffold an app in a new directory
    #[command(alias = "n")]
    New {
        /// Name of the app (used as directory and app_id)
        name: String,
    },
    /// Deploy the current project, or a release built by `rootcx build`
    #[command(alias = "d")]
    Deploy {
        /// Release file to deploy without building
        release: Option<std::path::PathBuf>,
        /// Apply even if columns that hold values are dropped or converted
        #[arg(long)]
        accept_data_loss: bool,
    },
    /// List the releases Core keeps for an app, the active one first
    Releases {
        /// App id; defaults to the app in this directory
        app_id: Option<String>,
    },
    /// Return an app to the release that was active before the current one
    Rollback {
        /// App id; defaults to the app in this directory
        app_id: Option<String>,
        /// Apply even if columns that hold values are dropped or converted
        #[arg(long)]
        accept_data_loss: bool,
    },
    /// Show what a change does to the app's stored data since a Git ref
    Diff {
        /// Git ref to compare the working tree with, such as a pull request's base
        #[arg(default_value = "HEAD")]
        base: String,
        /// Succeed even if the change drops or converts columns
        #[arg(long)]
        accept_data_loss: bool,
    },
    /// Build a release that deploys unchanged to any environment
    Build {
        /// Where to write the release
        #[arg(long, default_value = "rootcx-release.tar")]
        out: std::path::PathBuf,
    },
    /// Print a CI pipeline that deploys from Git
    #[command(override_help = CI_HELP)]
    Ci {
        #[arg(value_enum)]
        provider: ci::Provider,
    },
    /// Show connection and project status
    #[command(alias = "s")]
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage installed apps
    #[command(subcommand, override_help = APPS_HELP, disable_help_subcommand = true)]
    Apps(AppsCmd),
    /// Manage agents
    #[command(subcommand, override_help = AGENTS_HELP, disable_help_subcommand = true)]
    Agents(AgentsCmd),
    /// Read and write app data
    #[command(subcommand, override_help = DATA_HELP, disable_help_subcommand = true)]
    Data(DataCmd),
    /// Manage workflows
    #[command(subcommand, override_help = WORKFLOWS_HELP, disable_help_subcommand = true)]
    Workflows(WorkflowsCmd),
    /// Manage authentication
    #[command(subcommand, override_help = AUTH_HELP, disable_help_subcommand = true)]
    Auth(AuthCmd),
    /// Update rootcx to the latest version
    Upgrade {
        /// Install a specific version (e.g. 0.9.1)
        #[arg(long)]
        version: Option<String>,
    },
    /// Generate shell completions
    #[command(override_help = COMPLETIONS_HELP)]
    Completions {
        /// Target shell
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

const CI_HELP: &str = "\
Print a pipeline that deploys the app from Git with this rootcx version.

USAGE
  rootcx ci <provider>

ARGUMENTS
  <provider>  github (GitHub Actions) or gitlab (GitLab CI)

ENVIRONMENTS
  push to main      dev
  tag v1.2.0-rc.1   staging
  tag v1.2.0        production

  One job builds the release without secrets (`rootcx build`). Each
  environment deploys that release with the deploy key of its Core, held as
  CI secrets (see `rootcx apps deploy-key create`).

EXAMPLES
  $ rootcx ci github > .github/workflows/rootcx.yml
  $ rootcx ci gitlab > .gitlab-ci.yml
";

const AUTH_HELP: &str = "\
Manage authentication with a RootCX Core.

USAGE
  rootcx auth <command> [flags]

COMMANDS
  login   Sign in to a Core (prompts for credentials if needed)
  logout  Clear stored credentials locally
  whoami  Show the currently signed-in user

EXAMPLES
  $ rootcx auth login https://core.example.com
  $ rootcx auth login                # reuse saved URL
  $ rootcx auth whoami
  $ rootcx auth logout

CI AND AUTOMATION
  With these variables set, every command signs in with a deploy key
  instead of the saved session (see `rootcx apps deploy-key create`):
    ROOTCX_URL            Core the key belongs to
    ROOTCX_CLIENT_ID      Deploy key ID
    ROOTCX_CLIENT_SECRET  Deploy key secret
";

const APPS_HELP: &str = "\
Manage installed apps on the connected Core.

USAGE
  rootcx apps <command> [flags]

COMMANDS
  list        List installed apps (alias: ls)
  describe    Show app structure (entities, fields, types)
  actions     Review, approve, and revoke backend action access
  deploy-key  Create credentials that deploy one app from CI
  rm          Uninstall an app (requires confirmation)

EXAMPLES
  $ rootcx apps list
  $ rootcx apps list --json
  $ rootcx apps describe my_app
  $ rootcx apps actions list my_app
  $ rootcx apps actions approve my_app send_report
  $ rootcx apps actions revoke my_app send_report
  $ rootcx apps deploy-key create my_app > ci.env
  $ rootcx apps rm my_app
  $ rootcx apps rm my_app -y        # skip confirmation
";

const AGENTS_HELP: &str = "\
Invoke and inspect agents on the connected Core.

USAGE
  rootcx agents <command> [flags]

COMMANDS
  invoke    Invoke an agent and stream the response
  list      List all deployed agents (alias: ls)
  sessions  List sessions for an app's agent

EXAMPLES
  $ rootcx agents list
  $ rootcx agents invoke my_app \"summarize yesterday's leads\"
  $ rootcx agents invoke my_app \"continue\" --session 7f2c...
  $ rootcx agents sessions my_app
";

const COMPLETIONS_HELP: &str = "\
Generate shell completion scripts for rootcx commands.

The exact config file locations might vary based on your system. Make sure to
restart your shell before testing whether completions are working.

BASH

  First, ensure that you install `bash-completion` using your package manager.

  After, add this to your `~/.bash_profile`:

    eval \"$(rootcx completions bash)\"

ZSH

  Generate a `_rootcx` completion script and put it somewhere in your `$fpath`:

    mkdir -p ~/.zfunc
    rootcx completions zsh > ~/.zfunc/_rootcx

  Ensure that the following is present in your `~/.zshrc`:

    fpath=(~/.zfunc $fpath)
    autoload -U compinit
    compinit -i

  Zsh version 5.7 or later is recommended.

FISH

  Generate a `rootcx.fish` completion script:

    rootcx completions fish > ~/.config/fish/completions/rootcx.fish

POWERSHELL

  Open your profile script with:

    mkdir -Path (Split-Path -Parent $profile) -ErrorAction SilentlyContinue
    notepad $profile

  Add the line and save the file:

    Invoke-Expression -Command $(rootcx completions powershell | Out-String)

USAGE
  rootcx completions <shell>

ARGUMENTS
  <shell>  Target shell: {bash|zsh|fish|powershell}

FLAGS
  -h, --help  Print help
";

#[derive(Subcommand, Debug)]
enum AuthCmd {
    /// Sign in to a Core
    Login {
        /// Core URL (defaults to saved config)
        url: Option<String>,
        /// Provide an access token non-interactively
        #[arg(long)]
        token: Option<String>,
    },
    /// Clear stored credentials
    Logout,
    /// Show the currently signed-in user
    Whoami {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum AppsCmd {
    /// Review, approve, and revoke backend action access (approval requires admin)
    #[command(subcommand)]
    Actions(cmd_actions::ActionsCmd),
    /// List installed apps
    #[command(alias = "ls")]
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show app structure (entities, fields, types)
    Describe {
        /// App ID to describe
        app_id: String,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Create credentials that deploy one app from CI
    #[command(subcommand)]
    DeployKey(DeployKeyCmd),
    /// Uninstall an app
    Rm {
        /// App ID to uninstall
        app_id: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum DeployKeyCmd {
    /// Create a key that can only install and deploy this app; prints its CI variables
    Create {
        /// App ID the key deploys
        app_id: String,
        /// Days until the key expires (default 90)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=365))]
        expires_in_days: Option<u32>,
    },
}

#[derive(Subcommand, Debug)]
enum AgentsCmd {
    /// Invoke an agent and stream the response
    Invoke {
        /// App ID whose agent should be invoked
        app_id: String,
        /// Message to send to the agent
        message: String,
        /// Resume an existing session by ID (otherwise a new session is created)
        #[arg(long)]
        session: Option<String>,
    },
    /// List all agents
    #[command(alias = "ls")]
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List sessions for an app's agent
    Sessions {
        /// App ID to list sessions for
        app_id: String,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum DataCmd {
    /// List records in an entity
    #[command(alias = "ls")]
    List {
        /// App ID
        app_id: String,
        /// Entity name
        entity: String,
        /// Max records to return
        #[arg(long)]
        limit: Option<u32>,
        /// Skip N records
        #[arg(long)]
        offset: Option<u32>,
        /// Sort by field
        #[arg(long)]
        sort: Option<String>,
        /// Sort order (asc/desc)
        #[arg(long)]
        order: Option<String>,
    },
    /// Query records with filters (body: JSON with where, orderBy, limit, offset)
    Query {
        /// App ID
        app_id: String,
        /// Entity name
        entity: String,
        /// JSON query body (e.g. '{"where":{"status":"active"},"limit":10}')
        body: String,
    },
    /// Get a single record by ID
    Get {
        /// App ID
        app_id: String,
        /// Entity name
        entity: String,
        /// Record UUID
        id: String,
    },
    /// Create a new record
    Create {
        /// App ID
        app_id: String,
        /// Entity name
        entity: String,
        /// JSON body (e.g. '{"name":"Alice","email":"a@b.com"}')
        #[arg(long)]
        body: String,
    },
    /// Update an existing record
    Update {
        /// App ID
        app_id: String,
        /// Entity name
        entity: String,
        /// Record UUID
        id: String,
        /// JSON body with fields to update
        #[arg(long)]
        body: String,
    },
    /// Delete a record
    #[command(alias = "rm")]
    Delete {
        /// App ID
        app_id: String,
        /// Entity name
        entity: String,
        /// Record UUID
        id: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum WorkflowsCmd {
    /// List all workflows
    #[command(alias = "ls")]
    List {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Show workflow details
    Describe {
        /// Workflow ID
        id: String,
    },
    /// Trigger a manual run and stream progress
    Run {
        /// Workflow ID
        id: String,
    },
    /// Enable a workflow
    Enable {
        /// Workflow ID
        id: String,
    },
    /// Disable a workflow
    Disable {
        /// Workflow ID
        id: String,
    },
    /// Delete a workflow
    Rm {
        /// Workflow ID
        id: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Export workflow graph as JSON
    Export {
        /// Workflow ID
        id: String,
    },
    /// Import a workflow from a JSON file
    Import {
        /// Path to JSON graph file
        file: String,
    },
}

const WORKFLOWS_HELP: &str = "\
Manage workflows on the connected Core.

USAGE
  rootcx workflows <command> [flags]

COMMANDS
  list      List all workflows (alias: ls)
  describe  Show workflow details
  run       Trigger a manual run and stream progress
  enable    Enable a workflow
  disable   Disable a workflow
  rm        Delete a workflow (requires confirmation)
  export    Export workflow graph as JSON
  import    Import a workflow from a JSON file

EXAMPLES
  $ rootcx workflows list
  $ rootcx workflows list --json
  $ rootcx workflows describe 550e8400-...
  $ rootcx workflows run 550e8400-...
  $ rootcx workflows enable 550e8400-...
  $ rootcx workflows disable 550e8400-...
  $ rootcx workflows rm 550e8400-...
  $ rootcx workflows export 550e8400-... > my-flow.json
  $ rootcx workflows import my-flow.json
";

const DATA_HELP: &str = "\
Read and write app data.

USAGE
  rootcx data <command> [flags]

COMMANDS
  list    List records in an entity (alias: ls)
  query   Query records with filters (JSON body)
  get     Get a single record by ID
  create  Create a new record
  update  Update an existing record
  delete  Delete a record (alias: rm)

EXAMPLES
  $ rootcx data list my_app contacts
  $ rootcx data list my_app contacts --limit 10 --sort name --order asc --json
  $ rootcx data query my_app contacts '{\"where\":{\"status\":\"active\"},\"limit\":5}'
  $ rootcx data get my_app contacts 550e8400-...
  $ rootcx data create my_app contacts --body '{\"name\":\"Alice\"}'
  $ rootcx data update my_app contacts 550e8400-... --body '{\"name\":\"Bob\"}'
  $ rootcx data delete my_app contacts 550e8400-...
";

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if !matches!(cli.cmd, Cmd::Upgrade { .. } | Cmd::Completions { .. } | Cmd::Ci { .. }) {
        tokio::spawn(upgrade::check_passive());
    }
    match cli.cmd {
        Cmd::Init => init::run().await,
        Cmd::New { name } => scaffold::run(&name, &std::env::current_dir()?).await,
        Cmd::Deploy { release, accept_data_loss } => {
            deploy::run(release.as_deref(), diff::accepts_data_loss(accept_data_loss)).await
        }
        Cmd::Diff { base, accept_data_loss } => diff::run(&base, accept_data_loss),
        Cmd::Releases { app_id } => cmd_releases::list(app_id).await,
        Cmd::Rollback { app_id, accept_data_loss } => cmd_releases::rollback(app_id, accept_data_loss).await,
        Cmd::Build { out } => deploy::build_to(&out).await,
        Cmd::Ci { provider } => ci::run(provider),
        Cmd::Status { json } => cmd_status::run(json).await,
        Cmd::Auth(sub) => match sub {
            AuthCmd::Login { url, token } => cmd_auth::login(url.as_deref(), token).await,
            AuthCmd::Logout => cmd_auth::logout(),
            AuthCmd::Whoami { json } => cmd_auth::whoami(json).await,
        },
        Cmd::Apps(sub) => match sub {
            AppsCmd::Actions(sub) => cmd_actions::run(sub).await,
            AppsCmd::List { json } => cmd_apps::list(json).await,
            AppsCmd::Describe { app_id, json } => cmd_apps::describe(&app_id, json).await,
            AppsCmd::DeployKey(DeployKeyCmd::Create { app_id, expires_in_days }) => {
                cmd_apps::create_deploy_key(&app_id, expires_in_days).await
            }
            AppsCmd::Rm { app_id, yes } => cmd_apps::rm(&app_id, yes).await,
        },
        Cmd::Agents(sub) => match sub {
            AgentsCmd::Invoke { app_id, message, session } => {
                sse::invoke(&session::connect().await?, &app_id, &message, session.as_deref()).await
            }
            AgentsCmd::List { json } => cmd_agents::list(json).await,
            AgentsCmd::Sessions { app_id, json } => cmd_agents::sessions(&app_id, json).await,
        },
        Cmd::Workflows(sub) => match sub {
            WorkflowsCmd::List { json } => cmd_workflows::list(json).await,
            WorkflowsCmd::Describe { id } => cmd_workflows::describe(&id).await,
            WorkflowsCmd::Run { id } => cmd_workflows::run(&id).await,
            WorkflowsCmd::Enable { id } => cmd_workflows::enable(&id).await,
            WorkflowsCmd::Disable { id } => cmd_workflows::disable(&id).await,
            WorkflowsCmd::Rm { id, yes } => cmd_workflows::rm(&id, yes).await,
            WorkflowsCmd::Export { id } => cmd_workflows::export(&id).await,
            WorkflowsCmd::Import { file } => cmd_workflows::import(&file).await,
        },
        Cmd::Data(sub) => match sub {
            DataCmd::List { app_id, entity, limit, offset, sort, order } => {
                cmd_data::list(&app_id, &entity, limit, offset, sort.as_deref(), order.as_deref()).await
            }
            DataCmd::Query { app_id, entity, body } => cmd_data::query(&app_id, &entity, &body).await,
            DataCmd::Get { app_id, entity, id } => cmd_data::get(&app_id, &entity, &id).await,
            DataCmd::Create { app_id, entity, body } => cmd_data::create(&app_id, &entity, &body).await,
            DataCmd::Update { app_id, entity, id, body } => cmd_data::update(&app_id, &entity, &id, &body).await,
            DataCmd::Delete { app_id, entity, id, yes } => cmd_data::delete(&app_id, &entity, &id, yes).await,
        },
        Cmd::Completions { shell } => cmd_completions::run(shell),
        Cmd::Upgrade { version } => upgrade::run(version).await,
    }
}

#[cfg(test)]
mod cli_parse_tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cmd, clap::Error> {
        let full: Vec<&str> = std::iter::once("rootcx").chain(args.iter().copied()).collect();
        Cli::try_parse_from(full).map(|c| c.cmd)
    }

    #[test]
    fn top_level_aliases_route_to_expected_variants() {
        let cases: &[(&[&str], fn(&Cmd) -> bool)] = &[
            (&["i"], |c| matches!(c, Cmd::Init)),
            (&["init"], |c| matches!(c, Cmd::Init)),
            (&["n", "myapp"], |c| matches!(c, Cmd::New { name } if name == "myapp")),
            (&["new", "myapp"], |c| matches!(c, Cmd::New { name } if name == "myapp")),
            (&["d"], |c| matches!(c, Cmd::Deploy { release: None, accept_data_loss: false })),
            (&["deploy", "r.tar", "--accept-data-loss"], |c| matches!(c, Cmd::Deploy { release: Some(p), accept_data_loss: true } if p.as_os_str() == "r.tar")),
            (&["diff"], |c| matches!(c, Cmd::Diff { base, accept_data_loss: false } if base == "HEAD")),
            (&["releases"], |c| matches!(c, Cmd::Releases { app_id: None })),
            (&["rollback", "shop", "--accept-data-loss"], |c| matches!(c, Cmd::Rollback { app_id: Some(a), accept_data_loss: true } if a == "shop")),
            (&["diff", "origin/main", "--accept-data-loss"], |c| matches!(c, Cmd::Diff { base, accept_data_loss: true } if base == "origin/main")),
            (&["s"], |c| matches!(c, Cmd::Status { json: false })),
            (&["status", "--json"], |c| matches!(c, Cmd::Status { json: true })),
        ];
        for (args, check) in cases {
            let parsed = parse(args).unwrap_or_else(|e| panic!("parse {args:?} failed: {e}"));
            assert!(check(&parsed), "unexpected variant for {args:?}: {parsed:?}");
        }
    }

    #[test]
    fn subcommand_groups_route_correctly() {
        let cases: &[(&[&str], fn(&Cmd) -> bool)] = &[
            (&["auth", "login"], |c| matches!(c, Cmd::Auth(AuthCmd::Login { url: None, token: None }))),
            (&["auth", "login", "http://x"], |c| matches!(c, Cmd::Auth(AuthCmd::Login { url: Some(u), .. }) if u == "http://x")),
            (&["auth", "login", "--token", "abc"], |c| matches!(c, Cmd::Auth(AuthCmd::Login { token: Some(t), .. }) if t == "abc")),
            (&["auth", "logout"], |c| matches!(c, Cmd::Auth(AuthCmd::Logout))),
            (&["auth", "whoami"], |c| matches!(c, Cmd::Auth(AuthCmd::Whoami { json: false }))),
            (&["auth", "whoami", "--json"], |c| matches!(c, Cmd::Auth(AuthCmd::Whoami { json: true }))),
            (&["apps", "list"], |c| matches!(c, Cmd::Apps(AppsCmd::List { json: false }))),
            (&["apps", "ls"], |c| matches!(c, Cmd::Apps(AppsCmd::List { .. }))),
            (&["apps", "deploy-key", "create", "shop"], |c| matches!(c, Cmd::Apps(AppsCmd::DeployKey(DeployKeyCmd::Create { app_id, expires_in_days: None })) if app_id == "shop")),
            (&["apps", "deploy-key", "create", "shop", "--expires-in-days", "30"], |c| matches!(c, Cmd::Apps(AppsCmd::DeployKey(DeployKeyCmd::Create { expires_in_days: Some(30), .. })))),
            (&["apps", "rm", "foo"], |c| matches!(c, Cmd::Apps(AppsCmd::Rm { app_id, yes: false }) if app_id == "foo")),
            (&["apps", "rm", "foo", "-y"], |c| matches!(c, Cmd::Apps(AppsCmd::Rm { yes: true, .. }))),
            (&["agents", "list"], |c| matches!(c, Cmd::Agents(AgentsCmd::List { .. }))),
            (&["agents", "ls"], |c| matches!(c, Cmd::Agents(AgentsCmd::List { .. }))),
            (&["agents", "invoke", "a", "hi"], |c| matches!(c, Cmd::Agents(AgentsCmd::Invoke { app_id, message, session: None }) if app_id == "a" && message == "hi")),
            (&["agents", "invoke", "a", "hi", "--session", "s1"], |c| matches!(c, Cmd::Agents(AgentsCmd::Invoke { session: Some(s), .. }) if s == "s1")),
            (&["agents", "sessions", "a"], |c| matches!(c, Cmd::Agents(AgentsCmd::Sessions { app_id, .. }) if app_id == "a")),
            (&["apps", "describe", "myapp"], |c| matches!(c, Cmd::Apps(AppsCmd::Describe { app_id, json: false }) if app_id == "myapp")),
            (&["apps", "describe", "myapp", "--json"], |c| matches!(c, Cmd::Apps(AppsCmd::Describe { json: true, .. }))),
            (&["data", "list", "a", "contacts"], |c| matches!(c, Cmd::Data(DataCmd::List { app_id, entity, .. }) if app_id == "a" && entity == "contacts")),
            (&["data", "ls", "a", "contacts"], |c| matches!(c, Cmd::Data(DataCmd::List { .. }))),
            (&["data", "get", "a", "contacts", "id1"], |c| matches!(c, Cmd::Data(DataCmd::Get { app_id, entity, id }) if app_id == "a" && entity == "contacts" && id == "id1")),
            (&["data", "create", "a", "contacts", "--body", "{}"], |c| matches!(c, Cmd::Data(DataCmd::Create { app_id, entity, body }) if app_id == "a" && entity == "contacts" && body == "{}")),
            (&["data", "update", "a", "contacts", "id1", "--body", "{}"], |c| matches!(c, Cmd::Data(DataCmd::Update { id, .. }) if id == "id1")),
            (&["data", "delete", "a", "contacts", "id1"], |c| matches!(c, Cmd::Data(DataCmd::Delete { id, yes: false, .. }) if id == "id1")),
            (&["data", "rm", "a", "contacts", "id1", "-y"], |c| matches!(c, Cmd::Data(DataCmd::Delete { yes: true, .. }))),
            (&["data", "query", "a", "contacts", "{}"], |c| matches!(c, Cmd::Data(DataCmd::Query { app_id, entity, body }) if app_id == "a" && entity == "contacts" && body == "{}")),
            (&["workflows", "list"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::List { json: false }))),
            (&["workflows", "ls"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::List { .. }))),
            (&["workflows", "list", "--json"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::List { json: true }))),
            (&["workflows", "describe", "abc"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Describe { id }) if id == "abc")),
            (&["workflows", "run", "abc"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Run { id }) if id == "abc")),
            (&["workflows", "enable", "abc"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Enable { id }) if id == "abc")),
            (&["workflows", "disable", "abc"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Disable { id }) if id == "abc")),
            (&["workflows", "rm", "abc"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Rm { id, yes: false }) if id == "abc")),
            (&["workflows", "rm", "abc", "-y"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Rm { yes: true, .. }))),
            (&["workflows", "export", "abc"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Export { id }) if id == "abc")),
            (&["workflows", "import", "f.json"], |c| matches!(c, Cmd::Workflows(WorkflowsCmd::Import { file }) if file == "f.json")),
        ];
        for (args, check) in cases {
            let parsed = parse(args).unwrap_or_else(|e| panic!("parse {args:?} failed: {e}"));
            assert!(check(&parsed), "unexpected variant for {args:?}: {parsed:?}");
        }
    }

    #[test]
    fn completions_requires_valid_shell() {
        assert!(parse(&["completions", "bash"]).is_ok());
        assert!(parse(&["completions", "zsh"]).is_ok());
        assert!(parse(&["completions"]).is_err(), "shell argument should be required");
        assert!(parse(&["completions", "tcsh"]).is_err(), "unknown shell must be rejected");
    }

    #[test]
    fn required_positionals_are_enforced() {
        assert!(parse(&["new"]).is_err(), "`new` requires a name");
        assert!(parse(&["apps", "rm"]).is_err(), "`apps rm` requires an app_id");
        assert!(parse(&["apps", "deploy-key", "create"]).is_err(), "`apps deploy-key create` requires an app_id");
        for days in ["0", "366"] {
            assert!(parse(&["apps", "deploy-key", "create", "a", "--expires-in-days", days]).is_err(), "{days} days must be refused before reaching Core");
        }
        assert!(parse(&["agents", "invoke", "a"]).is_err(), "`agents invoke` requires message");
        assert!(parse(&["agents", "sessions"]).is_err(), "`agents sessions` requires app_id");
        assert!(parse(&["data", "list", "a"]).is_err(), "`data list` requires entity");
        assert!(parse(&["data", "get", "a", "e"]).is_err(), "`data get` requires id");
        assert!(parse(&["data", "create", "a", "e"]).is_err(), "`data create` requires --body");
        assert!(parse(&["data", "delete", "a", "e"]).is_err(), "`data delete` requires id");
        assert!(parse(&["workflows", "describe"]).is_err(), "`workflows describe` requires id");
        assert!(parse(&["workflows", "run"]).is_err(), "`workflows run` requires id");
        assert!(parse(&["workflows", "rm"]).is_err(), "`workflows rm` requires id");
        assert!(parse(&["workflows", "export"]).is_err(), "`workflows export` requires id");
        assert!(parse(&["workflows", "import"]).is_err(), "`workflows import` requires file");
    }

    #[test]
    fn unknown_commands_are_rejected() {
        assert!(parse(&["bogus"]).is_err());
        assert!(parse(&["apps", "nope"]).is_err());
    }
}
