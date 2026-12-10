use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

const BUN_VERSION: &str = include_str!("../../../BUN_VERSION").trim_ascii();

fn bun_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("cannot determine home directory")?;
    Ok(home.join(".rootcx").join("bin"))
}

fn bun_exe() -> Result<PathBuf> {
    let name = if cfg!(windows) { "bun.exe" } else { "bun" };
    Ok(bun_dir()?.join(name))
}

fn bun_target() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("bun-darwin-aarch64"),
        ("macos", "x86_64") => Ok("bun-darwin-x64"),
        ("linux", "x86_64") => Ok("bun-linux-x64"),
        ("linux", "aarch64") => Ok("bun-linux-aarch64"),
        ("windows", "x86_64") => Ok("bun-windows-x64"),
        (os, arch) => bail!("no Bun binary for {os}/{arch}"),
    }
}

/// Returns the path to a working Bun binary, downloading it if needed.
pub async fn ensure() -> Result<PathBuf> {
    let exe = bun_exe()?;
    if exe.exists() {
        return Ok(exe);
    }

    let target = bun_target()?;
    let url = format!(
        "https://github.com/oven-sh/bun/releases/download/bun-v{BUN_VERSION}/{target}.zip"
    );

    eprintln!("→ downloading bun v{BUN_VERSION} …");

    let bytes = reqwest::get(&url)
        .await.context("download bun")?
        .error_for_status().context("download bun: bad status")?
        .bytes()
        .await.context("download bun: read body")?;

    let dir = bun_dir()?;
    std::fs::create_dir_all(&dir)?;

    let bin_name = if cfg!(windows) { "bun.exe" } else { "bun" };
    let entry_prefix = format!("{target}/{bin_name}");

    let cursor = std::io::Cursor::new(&bytes);
    let mut archive = zip::ZipArchive::new(cursor).context("invalid zip")?;
    let mut entry = archive.by_name(&entry_prefix).context("bun binary not found in zip")?;
    let mut out = std::fs::File::create(&exe).context("create bun binary")?;
    std::io::copy(&mut entry, &mut out).context("extract bun")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
    }

    eprintln!("  bun v{BUN_VERSION} installed at {}", exe.display());
    Ok(exe)
}

/// Run a command with the managed Bun binary.
pub async fn exec(bun: &Path, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<()> {
    let display = format!("bun {}", args.join(" "));
    let out = command(bun, cwd, args, env).output().await.with_context(|| format!("{display}: spawn failed"))?;
    if !out.status.success() {
        bail!("{display}: exited with {}\n{}", out.status, String::from_utf8_lossy(&out.stderr).trim_end());
    }
    Ok(())
}

fn command(bun: &Path, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(bun);
    cmd.args(args)
        .current_dir(cwd)
        .envs(env.iter().copied())
        // Dependency and build code runs here: keep the deploy key out of its environment.
        .env_remove("ROOTCX_CLIENT_SECRET");
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bun_never_inherits_the_deploy_key_secret() {
        let cmd = command(Path::new("bun"), Path::new("."), &["run", "build"], &[("VITE_ROOTCX_URL", "u")]);
        let removed = cmd.as_std().get_envs().any(|(k, v)| k == "ROOTCX_CLIENT_SECRET" && v.is_none());
        assert!(removed, "ROOTCX_CLIENT_SECRET must be removed from Bun's environment");
    }
}
