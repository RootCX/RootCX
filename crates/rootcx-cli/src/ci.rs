//! Pipelines that make Git the source of truth for every environment. Each one
//! installs the CLI version that printed it, so CI deploys with the tool the
//! developer tested.

use std::io::Write;

use anyhow::Result;

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Provider {
    Github,
    Gitlab,
}

pub fn run(provider: Provider) -> Result<()> {
    std::io::stdout().write_all(render(provider).as_bytes())?;
    Ok(())
}

fn render(provider: Provider) -> String {
    let template = match provider {
        Provider::Github => include_str!("../templates/ci/github.yml"),
        Provider::Gitlab => include_str!("../templates/ci/gitlab.yml"),
    };
    template.replace("{version}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;

    #[test]
    fn every_pipeline_installs_the_cli_that_printed_it() {
        let release = concat!("releases/download/cli-v", env!("CARGO_PKG_VERSION"));
        for provider in Provider::value_variants() {
            let pipeline = render(*provider);
            assert!(pipeline.contains(release), "{provider:?} does not pin {release}");
            assert!(!pipeline.contains("{version}"), "{provider:?} keeps a placeholder");
        }
    }
}
