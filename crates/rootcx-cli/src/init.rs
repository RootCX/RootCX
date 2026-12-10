use anyhow::{Result, Context, bail};
use std::path::Path;

use crate::{config, deploy, docker, logo};

fn cloud_url() -> String {
    std::env::var("ROOTCX_CLOUD_URL").unwrap_or_else(|_| "https://rootcx.com".into())
}

pub async fn run() -> Result<()> {
    cliclack::set_theme(crate::theme::RootcxTheme);
    logo::print();

    let app_name: String = cliclack::input("App name")
        .placeholder("my_app")
        .validate(|v: &String| validate_app_name(v))
        .interact()?;

    let (core_url, access_token, refresh_token) = if let Some(session) = try_existing_session().await {
        cliclack::log::success(format!("Connected to {}", session.0))?;
        session
    } else {
        let target: &str = cliclack::select("Where do you want to run?")
            .item("cloud", "RootCX Cloud (free)", "")
            .item("local", "Self-host (Docker)", "")
            .interact()?;
        match target {
            "cloud" => setup_cloud().await?,
            _ => setup_selfhost().await?,
        }
    };

    let cwd = std::env::current_dir()?;
    let app_dir = cwd.join(&app_name);
    if app_dir.exists() { bail!("{app_name}/ already exists"); }
    scaffold(&app_dir, &app_name).await?;
    config::save(&config::Config { url: core_url.clone(), token: Some(access_token.clone()), refresh_token })?;
    cliclack::log::success(format!("Scaffolded {app_name}/"))?;

    deploy_app(&app_dir, &core_url, &access_token).await?;

    cliclack::outro(format!("Your app is live!  {core_url}/apps/{app_name}"))?;
    eprintln!("\n  Next steps\n");
    eprintln!("    cd {app_name}/");
    eprintln!("    Open your AI code editor (e.g. claude) and start prompting!");
    eprintln!("    rootcx deploy to push changes\n");
    Ok(())
}

async fn setup_cloud() -> Result<(String, String, Option<String>)> {
    let url = format!("{}/app/projects", cloud_url().trim_end_matches('/'));
    cliclack::log::step("Create or select your workspace in the browser")?;
    if webbrowser::open(&url).is_err() {
        cliclack::log::info(format!("Open {url}"))?;
    }
    let workspace: String = cliclack::input("Workspace URL")
        .placeholder("https://your-workspace.rootcx.com")
        .validate(|value: &String| validate_workspace_url(value))
        .interact()?;
    connect_workspace(&workspace).await
}

async fn connect_workspace(base: &str) -> Result<(String, String, Option<String>)> {
    crate::auth::connect(base, None).await?;
    let cfg = config::load()?;
    let token = cfg.token.context("workspace authentication did not complete")?;
    Ok((cfg.url, token, cfg.refresh_token))
}

async fn setup_selfhost() -> Result<(String, String, Option<String>)> {
    let sp = cliclack::spinner();
    sp.start("Checking Docker...");
    if !docker::check().await {
        sp.stop("Docker not found");
        bail!("Docker is required. Install from docker.com and try again.");
    }
    sp.stop("Docker OK");

    let sp = cliclack::spinner();
    sp.start("Starting Core...");
    docker::start_core().await?;
    sp.stop(format!("Core running at {}", docker::LOCAL_URL));

    connect_workspace(docker::LOCAL_URL).await
}

async fn try_existing_session() -> Option<(String, String, Option<String>)> {
    let mut cfg = config::load().ok()?;
    crate::auth::ensure_valid_token(&mut cfg).await.ok()?;
    let token = cfg.token.clone()?;
    Some((cfg.url, token, cfg.refresh_token))
}

fn validate_app_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() { return Err("required"); }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err("letters, numbers, _ or -");
    }
    Ok(())
}

fn validate_workspace_url(value: &str) -> Result<(), &'static str> {
    match reqwest::Url::parse(value) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            && url.username().is_empty() && url.password().is_none() => Ok(()),
        _ => Err("Enter a workspace HTTP(S) URL"),
    }
}

async fn scaffold(dir: &Path, name: &str) -> Result<()> {
    let reg = rootcx_scaffold::Registry::new();
    let preset = reg.get("blank").map_err(|e| anyhow::anyhow!(e))?;
    let answers = preset.questions().into_iter()
        .filter_map(|q| q.default.map(|d| (q.key, d))).collect();
    rootcx_scaffold::create(dir, name, "blank", answers, vec![])
        .await.map_err(|e| anyhow::anyhow!(e))
}

async fn deploy_app(app_dir: &Path, url: &str, token: &str) -> Result<()> {
    let release = deploy::build(app_dir).await?;
    let client = rootcx_client::RuntimeClient::new(url);
    client.set_token(Some(token.into()));
    deploy::upload(&client, release, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_name_validation() {
        let cases = [
            ("my_app", true),
            ("my-app", true),
            ("app123", true),
            ("A-z_0", true),
            ("", false),
            ("has space", false),
            ("has/slash", false),
            ("has.dot", false),
            ("emoji🎉", false),
        ];
        for (input, expect_ok) in cases {
            let result = validate_app_name(input);
            assert_eq!(result.is_ok(), expect_ok, "validate_app_name({input:?}) = {result:?}");
        }
    }

    #[test]
    fn workspace_url_requires_http_without_embedded_credentials() {
        for (input, valid) in [
            ("https://kova.rootcx.com", true),
            ("http://localhost:9100", true),
            ("", false),
            ("/app/projects", false),
            ("not a URL", false),
            ("javascript:alert(1)", false),
            ("file:///tmp/core", false),
            ("https://user:secret@kova.rootcx.com", false),
        ] {
            assert_eq!(validate_workspace_url(input).is_ok(), valid, "{input:?}");
        }
    }
}
