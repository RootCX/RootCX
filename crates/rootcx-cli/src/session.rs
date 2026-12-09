//! The Core session every command runs under: a deploy key from the environment
//! (CI), otherwise the credentials `rootcx auth login` saved.

use anyhow::{Context, Result, bail};
use rootcx_client::{ClientError, RuntimeClient};

use crate::auth;
use crate::config::{self, Config};

enum Credentials {
    DeployKey { client_id: String, client_secret: String },
    Saved(Config),
}

pub struct Session {
    pub url: String,
    credentials: Credentials,
}

pub fn current() -> Result<Session> {
    resolve(|name| std::env::var(name).ok(), config::load().ok())
}

pub async fn connect() -> Result<RuntimeClient> {
    current()?.connect().await
}

impl Session {
    pub async fn connect(self) -> Result<RuntimeClient> {
        let client = RuntimeClient::new(&self.url);
        let token = match self.credentials {
            Credentials::DeployKey { client_id, client_secret } => Some(
                client.client_credentials_token(&client_id, &client_secret).await.map_err(|e| match e {
                    ClientError::Api { status: 401, .. } => anyhow::anyhow!(
                        "{} rejected ROOTCX_CLIENT_ID / ROOTCX_CLIENT_SECRET: the deploy key is unknown, expired, revoked or disabled",
                        self.url
                    ),
                    e => anyhow::Error::new(e).context("deploy key exchange failed"),
                })?,
            ),
            Credentials::Saved(mut cfg) => {
                auth::ensure_valid_token(&mut cfg).await?;
                cfg.token
            }
        };
        client.set_token(token);
        Ok(client)
    }
}

/// Environment credentials win, so a CI job never falls back to a session saved
/// on the machine; the URL must come with them because a key belongs to one Core.
/// Empty values count as unset: CI systems expand a missing secret to "".
fn resolve(env: impl Fn(&str) -> Option<String>, saved: Option<Config>) -> Result<Session> {
    let var = |name: &str| env(name).filter(|value| !value.is_empty());
    match (var("ROOTCX_CLIENT_ID"), var("ROOTCX_CLIENT_SECRET")) {
        (Some(client_id), Some(client_secret)) => Ok(Session {
            url: var("ROOTCX_URL")
                .context("ROOTCX_CLIENT_ID and ROOTCX_CLIENT_SECRET need ROOTCX_URL, the Core that issued them")?
                .trim_end_matches('/')
                .into(),
            credentials: Credentials::DeployKey { client_id, client_secret },
        }),
        (None, None) => {
            let cfg = saved.context(
                "not signed in. Run `rootcx auth login <url>`, or set ROOTCX_URL, ROOTCX_CLIENT_ID and ROOTCX_CLIENT_SECRET",
            )?;
            Ok(Session { url: cfg.url.clone(), credentials: Credentials::Saved(cfg) })
        }
        (Some(_), None) => bail!("ROOTCX_CLIENT_ID is set but ROOTCX_CLIENT_SECRET is missing"),
        (None, Some(_)) => bail!("ROOTCX_CLIENT_SECRET is set but ROOTCX_CLIENT_ID is missing"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> Option<Config> {
        Some(Config { url: "http://laptop".into(), token: Some("t".into()), refresh_token: None })
    }

    #[test]
    fn deploy_key_in_env_selects_its_core_and_ignores_saved_session() {
        let env = |name: &str| match name {
            "ROOTCX_URL" => Some("https://staging.example.com/".into()),
            "ROOTCX_CLIENT_ID" => Some("id".into()),
            "ROOTCX_CLIENT_SECRET" => Some("rcs_secret".into()),
            _ => None,
        };
        let session = resolve(env, saved()).unwrap();
        assert_eq!(session.url, "https://staging.example.com");
        assert!(matches!(session.credentials, Credentials::DeployKey { ref client_id, ref client_secret }
            if client_id == "id" && client_secret == "rcs_secret"));
    }

    #[test]
    fn without_deploy_key_the_saved_session_is_used() {
        for (label, url) in [("no ROOTCX_URL", None), ("stray ROOTCX_URL", Some("https://elsewhere"))] {
            let env = |name: &str| (name == "ROOTCX_URL").then(|| url.map(String::from)).flatten();
            let session = resolve(env, saved()).unwrap();
            assert_eq!(session.url, "http://laptop", "{label}: saved tokens must never be sent to another Core");
            assert!(matches!(session.credentials, Credentials::Saved(_)), "{label}");
        }
    }

    #[test]
    fn incomplete_credentials_are_rejected_with_the_missing_variable() {
        let cases: [(&str, &[(&str, &str)], &str); 5] = [
            ("id without secret", &[("ROOTCX_URL", "u"), ("ROOTCX_CLIENT_ID", "id")], "ROOTCX_CLIENT_SECRET is missing"),
            ("secret without id", &[("ROOTCX_URL", "u"), ("ROOTCX_CLIENT_SECRET", "s")], "ROOTCX_CLIENT_ID is missing"),
            ("key without url", &[("ROOTCX_CLIENT_ID", "id"), ("ROOTCX_CLIENT_SECRET", "s")], "need ROOTCX_URL"),
            ("empty url from a missing CI secret", &[("ROOTCX_URL", ""), ("ROOTCX_CLIENT_ID", "id"), ("ROOTCX_CLIENT_SECRET", "s")], "need ROOTCX_URL"),
            ("empty secret from a missing CI secret", &[("ROOTCX_URL", "u"), ("ROOTCX_CLIENT_ID", "id"), ("ROOTCX_CLIENT_SECRET", "")], "ROOTCX_CLIENT_SECRET is missing"),
        ];
        for (label, vars, expected) in cases {
            let env = |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
            // A saved session must never stand in for an incomplete deploy key.
            let err = resolve(env, saved()).err().map(|e| e.to_string()).unwrap_or_default();
            assert!(err.contains(expected), "{label}: expected '{expected}', got '{err}'");
        }
    }

    #[test]
    fn nothing_configured_explains_both_ways_to_sign_in() {
        let err = resolve(|_| None, None).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("rootcx auth login") && err.contains("ROOTCX_CLIENT_ID"), "got '{err}'");
    }
}
