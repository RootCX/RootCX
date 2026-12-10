//! Pipelines that make Git the source of truth for every environment. Each one
//! installs the CLI version that printed it, so CI deploys with the tool the
//! developer tested.

use std::io::Write;

use anyhow::{Context, Result};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Provider {
    Github,
    Gitlab,
}

/// Prints the pipeline for the app in this directory: a rollback names it.
pub fn run(provider: Provider) -> Result<()> {
    let app_id = crate::cmd_releases::resolve(None).context("run `rootcx ci` in the app's directory")?;
    std::io::stdout().write_all(render(provider, &app_id).as_bytes())?;
    Ok(())
}

fn render(provider: Provider, app_id: &str) -> String {
    let template = match provider {
        Provider::Github => include_str!("../templates/ci/github.yml"),
        Provider::Gitlab => include_str!("../templates/ci/gitlab.yml"),
    };
    template.replace("{version}", env!("CARGO_PKG_VERSION")).replace("{app_id}", app_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    #[test]
    fn every_pipeline_installs_the_cli_that_printed_it() {
        let release = concat!("releases/download/cli-v", env!("CARGO_PKG_VERSION"));
        for provider in Provider::value_variants() {
            let pipeline = render(*provider, "shop");
            assert!(pipeline.contains(release), "{provider:?} does not pin {release}");
            assert!(pipeline.contains("rootcx rollback shop"), "{provider:?} cannot roll shop back");
            for placeholder in ["{version}", "{app_id}"] {
                assert!(!pipeline.contains(placeholder), "{provider:?} keeps {placeholder}");
            }
        }
    }
}
