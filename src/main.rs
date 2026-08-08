// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

#![deny(
    clippy::all,
    clippy::cargo,
    clippy::nursery,
    clippy::pedantic,
    // Individually enabled lints from clippy::restriction
    clippy::assertions_on_result_states,
    clippy::clone_on_ref_ptr,
    clippy::empty_structs_with_brackets,
    clippy::exit,
    clippy::if_then_some_else_none,
    clippy::impl_trait_in_params,
    clippy::lossy_float_literal,
    clippy::map_err_ignore,
    // TODO clippy::missing_docs_in_private_items,
    clippy::rest_pat_in_fully_bound_structs,
    clippy::str_to_string,
    clippy::try_err,
    clippy::undocumented_unsafe_blocks,
    clippy::unnecessary_safety_comment,
    clippy::unneeded_field_pattern,
    clippy::unwrap_used
)]
// The dependency trees of octocrab, ratatui, and syntect contain more than
// one version of some transitive crates. This crate cannot correct that.
#![allow(clippy::multiple_crate_versions)]

mod backend;
mod diff;
mod highlight;
mod ui;

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;

/// Interactive terminal client for the review of GitHub pull requests.
#[derive(Parser)]
#[command(name = "prcli", version)]
struct Cli {
    /// The pull request number.
    number: u64,
    /// The repository as owner/name. If not set, the program reads the git
    /// remote.
    #[arg(long)]
    repo: Option<String>,
    /// The API token. If not set, the program runs `gh auth token`.
    #[arg(long)]
    token: Option<String>,
    /// The git remote that identifies the repository.
    #[arg(long, default_value = "origin")]
    remote: String,
}

fn main() -> ExitCode {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Read the configuration, create the backend, and start the interface.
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
    // The HTTP client starts background tasks when the program constructs
    // it. Thus the construction must occur in the runtime context.
    let backend = {
        let _guard = rt.enter();
        backend::github::GitHubBackend::new(&token, &owner, &repo, cli.number)?
    };
    ui::run(rt, backend)
}

/// Split an "owner/name" value into its two parts.
fn parse_slug(slug: &str) -> Result<(String, String)> {
    match slug.split_once('/') {
        Some((o, r)) if !o.is_empty() && !r.is_empty() && !r.contains('/') => {
            Ok((o.to_owned(), r.to_owned()))
        }
        _ => bail!("--repo must be of the form owner/name"),
    }
}

/// Read the repository identity from the git remote of the current
/// directory.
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
    let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    parse_remote_url(&url)
        .with_context(|| format!("could not parse repository from remote url '{url}'"))
}

/// Get the owner and the name from a git remote URL. The function accepts
/// the https, ssh, and scp-style URL formats.
fn parse_remote_url(url: &str) -> Option<(String, String)> {
    let path = if let Some((_, rest)) = url.split_once("://") {
        // Examples: https://github.com/owner/repo.git and
        // ssh://git@host/owner/repo.
        rest.split_once('/')?.1
    } else if let Some((_, rest)) = url.split_once(':') {
        // Example: git@github.com:owner/repo.git.
        rest
    } else {
        return None;
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = path.rsplit('/');
    let repo = parts.next()?.to_owned();
    let owner = parts.next()?.to_owned();
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner, repo))
}

/// Get an API token from the `gh` command.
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
    let token = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if token.is_empty() {
        bail!(
            "`gh auth token` returned nothing; authenticate with `gh auth login` or pass --token"
        );
    }
    Ok(token)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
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
                Some((o.to_owned(), r.to_owned())),
                "{url}"
            );
        }
        assert_eq!(parse_remote_url("not-a-url"), None);
    }

    #[test]
    fn parses_slug() {
        parse_slug("a/b").unwrap();
        parse_slug("a").unwrap_err();
        parse_slug("a/b/c").unwrap_err();
        parse_slug("/b").unwrap_err();
    }
}
