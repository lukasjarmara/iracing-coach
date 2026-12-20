//! In-app updates from GitHub releases: check the latest release via the release-asset
//! `latest.json` manifest (CDN, no GitHub API rate limit, with API fallback), download
//! `iracing-coach.exe`, verify its size and SHA-256 digest, and swap it in.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub const REPO: &str = "lukasjarmara/iracing-coach";
pub const ASSET_NAME: &str = "iracing-coach.exe";
pub const MANIFEST_NAME: &str = "latest.json";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_EXE_BYTES: u64 = 200 * 1024 * 1024;
const REPLACE_RETRY_DELAYS_MS: &[u64] = &[150, 250, 400, 500, 600, 600, 600];
const STALE_UPDATE_AGE: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub version: (u64, u64, u64),
    pub url: String,
    pub size: u64,
    /// Lowercase hex SHA-256 of the asset.
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct StagedUpdate {
    pub exe: PathBuf,
    pub staged: PathBuf,
}

#[derive(Deserialize)]
struct ManifestRelease {
    tag: String,
    asset: String,
    size: u64,
    sha256: String,
    url: String,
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

/// True when `s` carries a semver pre-release suffix (`-rc1`, `-beta.1`, etc.).
pub fn is_prerelease_tag(s: &str) -> bool {
    let no_build = s.trim().split('+').next().unwrap_or("");
    no_build.contains('-')
}

pub fn current_version() -> (u64, u64, u64) {
    parse_version(env!("CARGO_PKG_VERSION")).expect("crate version is semver")
}

pub fn current_version_tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

pub fn release_page_url(tag: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/{tag}")
}

fn is_newer_stable(
    candidate_tag: &str,
    current: (u64, u64, u64),
    current_prerelease: bool,
) -> Option<(u64, u64, u64)> {
    if is_prerelease_tag(candidate_tag) {
        return None;
    }
    let version = parse_version(candidate_tag)?;
    let newer = version > current || (version == current && current_prerelease);
    newer.then_some(version)
}

fn normalize_sha256(raw: &str) -> Option<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

fn expected_asset_url(tag: &str) -> String {
    format!("https://github.com/{REPO}/releases/download/{tag}/{ASSET_NAME}")
}

/// Parses a `latest.json` release manifest. `Ok(None)` when the manifest is valid but not
/// eligible by version (same/older or pre-release); `Err` when manifest metadata is invalid.
pub fn manifest_release(
    json: &str,
    current: (u64, u64, u64),
    current_prerelease: bool,
) -> Result<Option<Release>> {
    let m: ManifestRelease = serde_json::from_str(json.trim_start_matches('\u{feff}'))
        .context("parsing update manifest")?;
    if parse_version(&m.tag).is_none() {
        bail!("invalid version tag in update manifest: {}", m.tag);
    }
    let Some(version) = is_newer_stable(&m.tag, current, current_prerelease) else {
        return Ok(None);
    };
    if m.asset != ASSET_NAME {
        bail!("unexpected asset in update manifest: {}", m.asset);
    }
    if m.size == 0 || m.size > MAX_EXE_BYTES {
        bail!("invalid asset size in update manifest: {}", m.size);
    }
    let Some(sha256) = normalize_sha256(&m.sha256) else {
        bail!("invalid sha256 in update manifest");
    };
    if m.url != expected_asset_url(&m.tag) {
        bail!("unexpected download url in update manifest");
    }
    Ok(Some(Release {
        tag: m.tag,
        version,
        url: m.url,
        size: m.size,
        sha256,
    }))
}

/// Parses a GitHub `/releases/latest` API body. `None` when it is not newer than `current`
/// or has no usable Windows exe with a published SHA-256 digest.
pub fn newer_release(json: &str, current: (u64, u64, u64)) -> Result<Option<Release>> {
    newer_release_from(json, current, false)
}

fn newer_release_from(
    json: &str,
    current: (u64, u64, u64),
    current_prerelease: bool,
) -> Result<Option<Release>> {
    let r: ApiRelease = serde_json::from_str(json).context("parsing GitHub release")?;
    if r.draft || r.prerelease {
        return Ok(None);
    }
    let Some(version) = is_newer_stable(&r.tag_name, current, current_prerelease) else {
        return Ok(None);
    };
    let Some(asset) = r.assets.into_iter().find(|a| a.name == ASSET_NAME) else {
        return Ok(None);
    };
    if asset.size == 0 || asset.size > MAX_EXE_BYTES {
        return Ok(None);
    }
    // Without a published digest the download cannot be verified: do not offer it.
    let Some(sha256) = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .and_then(normalize_sha256)
    else {
        return Ok(None);
    };
    if asset.browser_download_url != expected_asset_url(&r.tag_name) {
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

fn check_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .redirects(5)
        .user_agent(concat!("iracing-coach/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .redirects(5)
        .user_agent(concat!("iracing-coach/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn read_text_capped(resp: ureq::Response, max_bytes: u64) -> Result<String> {
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .context("reading update response")?;
    if bytes.len() as u64 > max_bytes {
        bail!("update response exceeded {max_bytes} bytes");
    }
    String::from_utf8(bytes).context("decoding update response as UTF-8")
}

fn check_manifest(
    current: (u64, u64, u64),
    current_prerelease: bool,
) -> std::result::Result<Option<Release>, (bool, anyhow::Error)> {
    let url = format!("https://github.com/{REPO}/releases/latest/download/{MANIFEST_NAME}");
    let resp = check_agent()
        .get(&url)
        .set("Cache-Control", "no-cache")
        .call()
        .map_err(|e| {
            let is_404 = matches!(&e, ureq::Error::Status(404, _));
            (is_404, anyhow!("fetching update manifest: {e}"))
        })?;
    let body = read_text_capped(resp, MAX_MANIFEST_BYTES).map_err(|e| (false, e))?;
    manifest_release(&body, current, current_prerelease).map_err(|e| (false, e))
}

fn check_github_api(current: (u64, u64, u64), current_prerelease: bool) -> Result<Option<Release>> {
    let resp = check_agent()
        .get(&format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ))
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(403, _) => {
                anyhow!("GitHub API rate limit exceeded; try again shortly")
            }
            other => anyhow!("checking GitHub API for updates: {other}"),
        })?;
    let body = read_text_capped(resp, MAX_MANIFEST_BYTES * 8)?;
    newer_release_from(&body, current, current_prerelease)
}

/// Checks GitHub for a newer release; `Ok(None)` when this build is up to date.
///
/// Prefers the static `latest.json` release asset served from GitHub's download CDN (which
/// has no API rate limit) and falls back to the GitHub Releases API if the manifest is missing.
pub fn check() -> Result<Option<Release>> {
    let current = current_version();
    let current_prerelease = is_prerelease_tag(env!("CARGO_PKG_VERSION"));
    match check_manifest(current, current_prerelease) {
        Ok(rel) => Ok(rel),
        Err((manifest_404, manifest_err)) => match check_github_api(current, current_prerelease) {
            Ok(rel) => Ok(rel),
            Err(api_err) => {
                if manifest_404 {
                    Err(api_err)
                } else {
                    Err(manifest_err)
                }
            }
        },
    }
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

/// Downloads and verifies the release into a staged file next to the running exe.
/// Safe to run on a background thread while the live coach is still running.
pub fn download(release: &Release) -> Result<StagedUpdate> {
    if release.size == 0 || release.size > MAX_EXE_BYTES {
        bail!("release asset size is invalid ({} bytes)", release.size);
    }
    let resp = download_agent()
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
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&staged)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("writing {}", staged.display()));
    }
    Ok(StagedUpdate { exe, staged })
}

fn is_transient_replace_error(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(5 | 32 | 33)) {
        return true;
    }
    false
}

fn retry_locked<F>(mut op: F) -> std::io::Result<()>
where
    F: FnMut() -> std::io::Result<()>,
{
    for attempt in 0..=REPLACE_RETRY_DELAYS_MS.len() {
        match op() {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_replace_error(&e) && attempt < REPLACE_RETRY_DELAYS_MS.len() => {
                std::thread::sleep(Duration::from_millis(REPLACE_RETRY_DELAYS_MS[attempt]));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Moves `target` aside to `backup`, moves `staged` into `target`, and restores `target`
/// from `backup` if the second move fails.
fn swap_with_rollback(target: &Path, staged: &Path, backup: &Path) -> std::io::Result<()> {
    retry_locked(|| std::fs::rename(target, backup))?;
    match retry_locked(|| std::fs::rename(staged, target)) {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Err(restore_err) = retry_locked(|| std::fs::rename(backup, target)) {
                let msg = format!(
                    "{e}; restoring {} from {} also failed ({restore_err}); rename {} back to recover",
                    target.display(),
                    backup.display(),
                    backup.display()
                );
                eprintln!("[update] {msg}");
                return Err(std::io::Error::new(e.kind(), msg));
            }
            Err(e)
        }
    }
}

/// Replaces the running exe with a previously downloaded and verified update.
/// Call after pausing child processes (like `--live`). Moves the running exe aside, moves
/// the staged file into place with retries for transient antivirus locks, and restores the
/// original exe on failure. Windows cannot delete a running exe, so the next start deletes
/// the old one.
pub fn apply(update: &StagedUpdate) -> Result<PathBuf> {
    let backup = unique_sibling(&update.exe, "old");
    if let Err(e) = swap_with_rollback(&update.exe, &update.staged, &backup) {
        let _ = std::fs::remove_file(&update.staged);
        return Err(e).with_context(|| format!("replacing {}", update.exe.display()));
    }
    Ok(update.exe.clone())
}

/// Deletes the versions that updates replaced and downloads that were interrupted. Runs in
/// the background: after an update, the old version can take a moment to close.
pub fn clean_up_after_updates(exe: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("update-cleanup".into())
        .spawn(move || {
            for _ in 0..30 {
                if delete_leftovers(&exe, STALE_UPDATE_AGE) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
}

/// False if an old version could not be deleted yet.
fn delete_leftovers(exe: &Path, min_download_age: Duration) -> bool {
    let (Some(dir), Some(base)) = (exe.parent(), exe.file_name().and_then(|n| n.to_str())) else {
        return true;
    };
    let mut done = true;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        if is_old_version(base, name) {
            done &= std::fs::remove_file(entry.path()).is_ok();
        } else if is_download(base, name) {
            // A recent one can be in progress in another window.
            let modified = entry.metadata().and_then(|m| m.modified()).ok();
            let age = modified.and_then(|t| t.elapsed().ok());
            if age.is_some_and(|age| age >= min_download_age) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    done
}

/// `<base>.<pid>.<seq>.old`, or what updates before 0.19.3 left:
/// `.<base without .exe>.<32 letters>.__relocated__.exe` and the like.
fn is_old_version(base: &str, name: &str) -> bool {
    let numbered = name
        .strip_prefix(base)
        .and_then(|n| n.strip_prefix('.')?.strip_suffix(".old"))
        .and_then(|n| n.split_once('.'))
        .is_some_and(|(pid, seq)| is_digits(pid) && is_digits(seq));
    let random = name
        .strip_prefix('.')
        .and_then(|n| {
            n.strip_prefix(base.strip_suffix(".exe")?)?
                .strip_prefix('.')
        })
        .and_then(|n| n.split_once('.'))
        .is_some_and(|(letters, kind)| {
            letters.len() == 32
                && letters.bytes().all(|b| b.is_ascii_lowercase())
                && ["__relocated__.exe", "__selfdelete__.exe", "__temp__.exe"].contains(&kind)
        });
    numbered || random
}

/// `<base>.update`, `<base>.<pid>.update` or `<base>.<pid>.<seq>.update`.
fn is_download(base: &str, name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(base)
        .and_then(|n| n.strip_suffix(".update"))
    else {
        return false;
    };
    let numbers = rest.strip_prefix('.').map(|n| n.split('.'));
    rest.is_empty() || numbers.is_some_and(|mut n| n.clone().count() <= 2 && n.all(is_digits))
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_sibling(exe: &Path, ext: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.{ext}", std::process::id()));
    exe.with_file_name(name)
}

fn staged_path(exe: &Path) -> PathBuf {
    unique_sibling(exe, "update")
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
    use std::collections::BTreeSet;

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

    fn manifest_json(tag: &str, sha256: &str, url: &str) -> String {
        format!(
            r#"{{"tag":"{tag}","asset":"{ASSET_NAME}","size":3,"sha256":"{sha256}","url":"{url}"}}"#
        )
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("v1.2.3-rc1"), Some((1, 2, 3)));
        assert_eq!(parse_version("nightly"), None);
        assert!(parse_version("v0.10.0") > parse_version("v0.9.9"));
        assert!(is_prerelease_tag("v0.18.1-rc1"));
        assert!(!is_prerelease_tag("v0.18.1"));
        assert!(!is_prerelease_tag("v0.18.1+build1"));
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

        // Same or older version, prerelease tag, or no digest to verify against: nothing offered.
        assert!(newer_release(&release_json("v0.3.0", Some(&d)), (0, 3, 0))
            .unwrap()
            .is_none());
        assert!(newer_release(&release_json("v0.2.9", Some(&d)), (0, 3, 0))
            .unwrap()
            .is_none());
        assert!(
            newer_release(&release_json("v0.4.0-rc1", Some(&d)), (0, 3, 0))
                .unwrap()
                .is_none()
        );
        assert!(newer_release(&release_json("v0.4.0", None), (0, 3, 0))
            .unwrap()
            .is_none());
    }

    #[test]
    fn parses_manifest_and_validates_fields() {
        let hash = sha256_hex(b"exe");
        let url = expected_asset_url("v0.18.1");
        let bom_json = format!("\u{feff}{}", manifest_json("v0.18.1", &hash, &url));
        let r = manifest_release(&bom_json, (0, 18, 0), false)
            .unwrap()
            .expect("newer manifest release");
        assert_eq!(r.tag, "v0.18.1");
        assert_eq!(r.version, (0, 18, 1));
        assert_eq!(r.sha256, hash);
        verify(b"exe", &r).unwrap();

        // Pre-release build updates to its own final stable tag.
        assert!(
            manifest_release(&manifest_json("v0.18.1", &hash, &url), (0, 18, 1), true)
                .unwrap()
                .is_some()
        );
        // Stable build never updates to same version or prerelease.
        assert!(
            manifest_release(&manifest_json("v0.18.1", &hash, &url), (0, 18, 1), false)
                .unwrap()
                .is_none()
        );
        let rc_url = expected_asset_url("v0.19.0-rc1");
        assert!(manifest_release(
            &manifest_json("v0.19.0-rc1", &hash, &rc_url),
            (0, 18, 1),
            false
        )
        .unwrap()
        .is_none());
        // Invalid metadata on a newer manifest returns Err so check() falls back to the API.
        let bad_url = "https://evil.example/iracing-coach.exe";
        assert!(
            manifest_release(&manifest_json("v0.18.1", &hash, bad_url), (0, 18, 0), false).is_err()
        );
        let wrong_tag_url = expected_asset_url("v0.18.0");
        assert!(manifest_release(
            &manifest_json("v0.18.1", &hash, &wrong_tag_url),
            (0, 18, 0),
            false
        )
        .is_err());
        assert!(manifest_release(
            &manifest_json("v0.18.1", "not-a-hash", &url),
            (0, 18, 0),
            false
        )
        .is_err());
        assert!(
            manifest_release(&manifest_json("nightly", &hash, &url), (0, 18, 0), false).is_err()
        );
    }

    #[test]
    fn swap_with_rollback_restores_original_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("iracing-coach.exe");
        let missing = dir.path().join("iracing-coach.exe.missing.update");
        let backup = dir.path().join("iracing-coach.exe.1.old");
        std::fs::write(&target, b"old-exe").unwrap();

        assert!(swap_with_rollback(&target, &missing, &backup).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old-exe");
        assert!(!backup.exists());

        let staged = dir.path().join("iracing-coach.exe.1.update");
        std::fs::write(&staged, b"new-exe").unwrap();
        swap_with_rollback(&target, &staged, &backup).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new-exe");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-exe");
        assert!(!staged.exists());
    }

    #[test]
    fn deletes_old_versions_and_interrupted_downloads_only() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("iracing-coach.exe");
        let random = "abcdefghijklmnopqrstuvwxyzabcdef";
        let old = [
            "iracing-coach.exe.1234.0.old".to_string(),
            format!(".iracing-coach.{random}.__relocated__.exe"),
            format!(".iracing-coach.{random}.__selfdelete__.exe"),
        ];
        let downloads = [
            "iracing-coach.exe.update",
            "iracing-coach.exe.1234.0.update",
        ];
        let others = [
            "iracing-coach.exe",
            "iracing-coach.exe.manual.old",
            "iracing-coach.exe.0.19.2.update",
            ".iracing-coach.backup.exe",
            "config.json",
        ];
        let names = || {
            let files = std::fs::read_dir(dir.path()).unwrap().flatten();
            BTreeSet::from_iter(files.map(|f| f.file_name().into_string().unwrap()))
        };
        let expect =
            |lists: &[&[&str]]| BTreeSet::from_iter(lists.concat().iter().map(|n| n.to_string()));
        for name in old
            .iter()
            .map(String::as_str)
            .chain(downloads)
            .chain(others)
        {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }

        assert!(delete_leftovers(&exe, STALE_UPDATE_AGE));
        assert_eq!(names(), expect(&[&downloads, &others]));
        delete_leftovers(&exe, Duration::ZERO);
        assert_eq!(names(), expect(&[&others]));
    }
}
