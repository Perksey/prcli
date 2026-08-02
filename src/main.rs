mod backend;
mod diff;
mod highlight;
mod ui;

use anyhow::{Context, Result, bail};
use clap::Parser;

/// Interactive terminal client for reviewing GitHub pull requests.
#[derive(Parser)]
#[command(name = "prcli", version)]
struct Cli {
    /// Pull request number
    number: u64,
    /// Repository as owner/name (default: inferred from the git remote)
    #[arg(long)]
    repo: Option<String>,
    /// API token (default: obtained via `gh auth token`)
    #[arg(long)]
    token: Option<String>,
    /// Git remote to infer the repository from
    #[arg(long, default_value = "origin")]
    remote: String,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let (owner, repo) = match &cli.repo {
        Some(slug) => parse_slug(slug)?,
        None => infer_repo(&cli.remote)?,
    };
    let token = match cli.token {
        Some(t) => t,
        None => gh_token()?,
    };
    let rt = tokio::runtime::Runtime::new()?;
    // The HTTP client spawns background tasks at construction time and so
    // must be built from within the runtime's context.
    let backend = {
        let _guard = rt.enter();
        backend::github::GitHubBackend::new(&token, &owner, &repo, cli.number)?
    };
    ui::run(rt, Box::new(backend))
}

fn parse_slug(slug: &str) -> Result<(String, String)> {
    match slug.split_once('/') {
        Some((o, r)) if !o.is_empty() && !r.is_empty() && !r.contains('/') => {
            Ok((o.to_string(), r.to_string()))
        }
        _ => bail!("--repo must be of the form owner/name"),
    }
}

fn infer_repo(remote: &str) -> Result<(String, String)> {
    let out = std::process::Command::new("git")
        .args(["remote", "get-url", remote])
        .output()
        .context("failed to run git; pass --repo owner/name instead")?;
    if !out.status.success() {
        bail!(
            "could not read git remote '{remote}' in the current directory; \
             pass --repo owner/name instead"
        );
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_remote_url(&url)
        .with_context(|| format!("could not parse repository from remote url '{url}'"))
}

/// Extract owner/name from https, ssh or scp-style git remote URLs.
fn parse_remote_url(url: &str) -> Option<(String, String)> {
    let path = if let Some((_, rest)) = url.split_once("://") {
        // e.g. https://github.com/owner/repo.git, ssh://git@host/owner/repo
        rest.split_once('/')?.1
    } else if let Some((_, rest)) = url.split_once(':') {
        // e.g. git@github.com:owner/repo.git
        rest
    } else {
        return None;
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = path.rsplit('/');
    let repo = parts.next()?.to_string();
    let owner = parts.next()?.to_string();
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner, repo))
}

fn gh_token() -> Result<String> {
    let out = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .context("could not run `gh` to obtain a token; install/authenticate gh or pass --token")?;
    if !out.status.success() {
        bail!(
            "`gh auth token` failed ({}); authenticate with `gh auth login` or pass --token",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if token.is_empty() {
        bail!(
            "`gh auth token` returned nothing; authenticate with `gh auth login` or pass --token"
        );
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remote_urls() {
        let cases = [
            ("https://github.com/foo/bar.git", ("foo", "bar")),
            ("https://github.com/foo/bar", ("foo", "bar")),
            ("git@github.com:foo/bar.git", ("foo", "bar")),
            ("ssh://git@github.com/foo/bar.git", ("foo", "bar")),
            ("ssh://git@github.com:22/foo/bar", ("foo", "bar")),
            ("https://ghe.example.com/org/repo/", ("org", "repo")),
        ];
        for (url, (o, r)) in cases {
            assert_eq!(
                parse_remote_url(url),
                Some((o.to_string(), r.to_string())),
                "{url}"
            );
        }
        assert_eq!(parse_remote_url("not-a-url"), None);
    }

    #[test]
    fn parses_slug() {
        assert!(parse_slug("a/b").is_ok());
        assert!(parse_slug("a").is_err());
        assert!(parse_slug("a/b/c").is_err());
        assert!(parse_slug("/b").is_err());
    }
}
