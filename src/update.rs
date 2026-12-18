//! In-app updates from GitHub releases: check the latest release, download its
//! `iracing-coach.exe`, verify the SHA-256 GitHub publishes for it and swap it in.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REPO: &str = "lukasjarmara/iracing-coach";
pub const ASSET_NAME: &str = "iracing-coach.exe";
const MAX_EXE_BYTES: u64 = 200 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub version: (u64, u64, u64),
    pub url: String,
    pub size: u64,
    /// Lowercase hex SHA-256 of the asset.
    pub sha256: String,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// `v1.2.3` / `1.2.3` (pre-release or build suffix ignored).
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next().unwrap_or(Some(0))?);
    it.next().is_none().then_some(v)
}

pub fn current_version() -> (u64, u64, u64) {
    parse_version(env!("CARGO_PKG_VERSION")).expect("crate version is semver")
}

/// Parses a `/releases/latest` body. `None` when it is not newer than `current` or
/// has no usable Windows exe.
pub fn newer_release(json: &str, current: (u64, u64, u64)) -> Result<Option<Release>> {
    let r: ApiRelease = serde_json::from_str(json).context("parsing GitHub release")?;
    if r.draft || r.prerelease {
        return Ok(None);
    }
    let Some(version) = parse_version(&r.tag_name) else {
        return Ok(None);
    };
    if version <= current {
        return Ok(None);
    }
    let Some(asset) = r.assets.into_iter().find(|a| a.name == ASSET_NAME) else {
        return Ok(None);
    };
    // Without a published digest the download cannot be verified: do not offer it.
    let Some(sha256) = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
    else {
        return Ok(None);
    };
    if !asset
        .browser_download_url
        .starts_with(&format!("https://github.com/{REPO}/releases/download/"))
    {
        return Ok(None);
    }
    Ok(Some(Release {
        tag: r.tag_name,
        version,
        url: asset.browser_download_url,
        size: asset.size,
        sha256,
    }))
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .user_agent(concat!("iracing-coach/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Asks GitHub for the latest release; `Ok(None)` when this build is up to date.
pub fn check() -> Result<Option<Release>> {
    let body = agent()
        .get(&format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| anyhow!("checking for updates: {e}"))?
        .into_string()
        .context("reading GitHub response")?;
    newer_release(&body, current_version())
}

/// Hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Checks a download against the release's size and digest.
pub fn verify(bytes: &[u8], release: &Release) -> Result<()> {
    if bytes.len() as u64 != release.size {
        bail!(
            "download is {} bytes, release says {}",
            bytes.len(),
            release.size
        );
    }
    let got = sha256_hex(bytes);
    if got != release.sha256 {
        bail!(
            "download checksum {got} does not match release {}",
            release.sha256
        );
    }
    Ok(())
}

/// Downloads and verifies the release, then replaces the running exe. The caller
/// restarts (see [`restart`]); the old process keeps running until then.
pub fn install(release: &Release) -> Result<PathBuf> {
    if release.size > MAX_EXE_BYTES {
        bail!(
            "release asset is unexpectedly large ({} bytes)",
            release.size
        );
    }
    let resp = agent()
        .get(&release.url)
        .call()
        .map_err(|e| anyhow!("downloading {}: {e}", release.tag))?;
    let mut bytes = Vec::with_capacity(release.size as usize);
    resp.into_reader()
        .take(MAX_EXE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("downloading update")?;
    verify(&bytes, release)?;

    let exe = std::env::current_exe().context("locating the running exe")?;
    let staged = staged_path(&exe);
    std::fs::write(&staged, &bytes).with_context(|| format!("writing {}", staged.display()))?;
    let replaced =
        self_replace::self_replace(&staged).with_context(|| format!("replacing {}", exe.display()));
    let _ = std::fs::remove_file(&staged);
    replaced?;
    Ok(exe)
}

fn staged_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".update");
    exe.with_file_name(name)
}

/// Starts the (updated) exe with no arguments; the caller exits right after.
pub fn restart(exe: &Path) -> Result<()> {
    std::process::Command::new(exe)
        .current_dir(exe.parent().unwrap_or(Path::new(".")))
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_json(tag: &str, digest: Option<&str>) -> String {
        let digest = digest
            .map(|d| format!(r#","digest":"{d}""#))
            .unwrap_or_default();
        format!(
            r#"{{"tag_name":"{tag}","draft":false,"prerelease":false,"assets":[
              {{"name":"iracing-coach-windows-x64.zip","size":5,"browser_download_url":"https://github.com/{REPO}/releases/download/{tag}/iracing-coach-windows-x64.zip"}},
              {{"name":"iracing-coach.exe","size":3,"browser_download_url":"https://github.com/{REPO}/releases/download/{tag}/iracing-coach.exe"{digest}}}]}}"#
        )
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("v1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_version("nightly"), None);
        assert!(parse_version("v0.10.0") > parse_version("v0.9.9"));
    }

    #[test]
    fn offers_only_newer_verified_exe() {
        let d = format!("sha256:{}", sha256_hex(b"exe"));
        let r = newer_release(&release_json("v0.4.0", Some(&d)), (0, 3, 0))
            .unwrap()
            .expect("newer release");
        assert_eq!(r.version, (0, 4, 0));
        assert!(r.url.ends_with("/v0.4.0/iracing-coach.exe"));
        verify(b"exe", &r).unwrap();
        assert!(verify(b"exf", &r).is_err());
        assert!(verify(b"exe!", &r).is_err());

        // Same or older version, or no digest to verify against: nothing offered.
        assert!(newer_release(&release_json("v0.3.0", Some(&d)), (0, 3, 0))
            .unwrap()
            .is_none());
        assert!(newer_release(&release_json("v0.2.9", Some(&d)), (0, 3, 0))
            .unwrap()
            .is_none());
        assert!(newer_release(&release_json("v0.4.0", None), (0, 3, 0))
            .unwrap()
            .is_none());
    }
}
