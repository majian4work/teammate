use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::release::sha256_file;

/// Verified local artifact bundle stored under
/// `<data_dir>/artifacts/<version>/<os>-<arch>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalArtifactBundle {
    pub dir: PathBuf,
    pub version: String,
    pub target_os: String,
    pub target_arch: String,
    pub binaries: Vec<(String, PathBuf)>,
}

/// Ordered artifact selection result for SSH bootstrap:
/// 1. Local artifact directory (`<data_dir>/artifacts/<version>/<os>-<arch>/`, SHA-256 verified)
/// 2. Local running `tmated`/`tmate-runner`/`tmate` binaries when target OS/arch matches host
/// 3. GitHub Release fallback
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BootstrapArtifactSource {
    LocalArtifactDir(LocalArtifactBundle),
    LocalRunningBinaries(Vec<(String, PathBuf)>),
    GitHubRelease,
}

pub(crate) fn required_server_binary_names(target_os: &str) -> [&'static str; 3] {
    if target_os.eq_ignore_ascii_case("windows") {
        ["tmated.exe", "tmate-runner.exe", "tmate.exe"]
    } else {
        ["tmated", "tmate-runner", "tmate"]
    }
}

fn is_safe_artifact_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn artifact_version_candidates(version: &str) -> Vec<String> {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = vec![trimmed.to_string()];
    if let Some(stripped) = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
    {
        if !stripped.is_empty() {
            out.push(stripped.to_string());
        }
    } else {
        out.push(format!("v{trimmed}"));
    }
    out
}

fn parse_sha256sums_content(content: &str, out: &mut BTreeMap<String, String>) {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if !is_valid_sha256_hex(hash) {
            continue;
        }
        let cleaned = raw_name.trim_start_matches('*');
        let file_name = Path::new(cleaned)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(cleaned);
        if !file_name.is_empty() {
            out.entry(file_name.to_string())
                .or_insert_with(|| hash.to_ascii_lowercase());
        }
    }
}

fn parse_manifest_sha256(content: &str, out: &mut BTreeMap<String, String>) {
    #[derive(serde::Deserialize)]
    struct MinimalManifestFile {
        name: String,
        sha256: String,
    }
    #[derive(serde::Deserialize)]
    struct MinimalManifest {
        #[serde(default)]
        files: Vec<MinimalManifestFile>,
    }
    if let Ok(manifest) = serde_json::from_str::<MinimalManifest>(content) {
        for f in manifest.files {
            let hash = f.sha256.trim();
            if is_valid_sha256_hex(hash) {
                let file_name = Path::new(f.name.trim())
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(f.name.trim());
                if !file_name.is_empty() {
                    out.entry(file_name.to_string())
                        .or_insert_with(|| hash.to_ascii_lowercase());
                }
            }
        }
    }
}

fn load_expected_sha256_map(dir: &Path, binary_names: &[&str]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for sums_name in ["SHA256SUMS", "sha256sums.txt", "checksums.txt"] {
        let p = dir.join(sums_name);
        if let Ok(content) = std::fs::read_to_string(&p) {
            parse_sha256sums_content(&content, &mut map);
        }
    }
    let manifest_path = dir.join("manifest.json");
    if let Ok(content) = std::fs::read_to_string(&manifest_path) {
        parse_manifest_sha256(&content, &mut map);
    }
    for name in binary_names {
        if map.contains_key(*name) {
            continue;
        }
        let sidecar = dir.join(format!("{name}.sha256"));
        if let Ok(content) = std::fs::read_to_string(&sidecar)
            && let Some(hash) = content.split_whitespace().next()
            && is_valid_sha256_hex(hash)
        {
            map.insert((*name).to_string(), hash.to_ascii_lowercase());
        }
    }
    map
}

/// Look up and SHA-256 verify a local artifact bundle at
/// `<data_dir>/artifacts/<version>/<os>-<arch>/`.
///
/// - Returns `Ok(None)` if no matching artifact directory exists.
/// - Returns `Ok(Some(bundle))` if all required server binaries exist and match their
///   recorded SHA-256 checksums.
/// - Returns `Err(reason)` if the directory exists but is missing required binaries,
///   missing SHA-256 checksums, or fails SHA-256 verification.
pub(crate) fn lookup_local_artifact_dir(
    data_dir: &Path,
    version: &str,
    target_os: &str,
    target_arch: &str,
) -> Result<Option<LocalArtifactBundle>, String> {
    if target_os.is_empty()
        || target_os == "unknown"
        || target_arch.is_empty()
        || target_arch == "unknown"
        || !is_safe_artifact_segment(target_os)
        || !is_safe_artifact_segment(target_arch)
    {
        return Ok(None);
    }

    let triple_dir = format!("{target_os}-{target_arch}");
    let artifacts_root = data_dir.join("artifacts");
    let mut matched: Option<(String, PathBuf)> = None;
    for ver in artifact_version_candidates(version) {
        if !is_safe_artifact_segment(&ver) {
            continue;
        }
        let candidate = artifacts_root.join(&ver).join(&triple_dir);
        if candidate.is_dir() {
            matched = Some((ver, candidate));
            break;
        }
    }

    let Some((matched_version, dir)) = matched else {
        return Ok(None);
    };

    let required = required_server_binary_names(target_os);
    let expected = load_expected_sha256_map(&dir, &required);
    let mut verified = Vec::with_capacity(required.len());

    for name in required {
        let bin_path = dir.join(name);
        if !bin_path.is_file() {
            return Err(format!(
                "Local artifact directory {} is missing required binary `{name}`",
                dir.display()
            ));
        }
        let Some(expected_hash) = expected.get(name) else {
            return Err(format!(
                "Local artifact directory {} is missing SHA-256 checksum for `{name}` (add SHA256SUMS, manifest.json, or `{name}.sha256`)",
                dir.display()
            ));
        };
        let actual_hash = sha256_file(&bin_path).map_err(|e| {
            format!(
                "Failed to compute SHA-256 for local artifact {}: {e}",
                bin_path.display()
            )
        })?;
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            return Err(format!(
                "Local artifact `{name}` in {} failed SHA-256 verification (expected {expected_hash}, got {actual_hash})",
                dir.display()
            ));
        }
        verified.push((name.to_string(), bin_path));
    }

    Ok(Some(LocalArtifactBundle {
        dir,
        version: matched_version,
        target_os: target_os.to_string(),
        target_arch: target_arch.to_string(),
        binaries: verified,
    }))
}

/// Resolve the artifact source for SSH bootstrap in strict priority order:
/// 1. Local artifact directory (`<data_dir>/artifacts/<version>/<os>-<arch>/`, SHA-256 verified)
/// 2. Local running `tmated`/`tmate-runner`/`tmate` binaries when `target_os`/`target_arch` match host
/// 3. GitHub Release fallback
pub(crate) fn resolve_bootstrap_artifact_source(
    data_dir: &Path,
    version: &str,
    target_os: &str,
    target_arch: &str,
    local_os: &str,
    local_arch: &str,
    local_bins: &[PathBuf],
) -> Result<BootstrapArtifactSource, String> {
    if let Some(bundle) = lookup_local_artifact_dir(data_dir, version, target_os, target_arch)? {
        return Ok(BootstrapArtifactSource::LocalArtifactDir(bundle));
    }

    if target_os == local_os && target_arch == local_arch {
        let named: Vec<(String, PathBuf)> = local_bins
            .iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| (n.to_string(), p.clone()))
            })
            .collect();
        let required = required_server_binary_names(target_os);
        let has_all_required = required
            .iter()
            .all(|req| named.iter().any(|(n, _)| n == req));
        if has_all_required {
            return Ok(BootstrapArtifactSource::LocalRunningBinaries(named));
        }
    }

    Ok(BootstrapArtifactSource::GitHubRelease)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha256_bytes(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn write_fake_artifact_dir(
        root: &Path,
        ver: &str,
        os: &str,
        arch: &str,
        write_sums: bool,
    ) -> PathBuf {
        let dir = root
            .join("artifacts")
            .join(ver)
            .join(format!("{os}-{arch}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut sums = String::new();
        for name in required_server_binary_names(os) {
            let payload = format!("fake-{name}-{ver}");
            std::fs::write(dir.join(name), payload.as_bytes()).unwrap();
            sums.push_str(&format!("{}  {name}\n", sha256_bytes(payload.as_bytes())));
        }
        if write_sums {
            std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
        }
        dir
    }

    #[test]
    fn priority_order_prefers_verified_local_artifact_over_local_bins_and_github() {
        let tmp = tempfile::tempdir().unwrap();
        let art_dir = write_fake_artifact_dir(tmp.path(), "v0.4.0", "linux", "x86_64", true);

        let local_bin_dir = tmp.path().join("running-bin");
        std::fs::create_dir_all(&local_bin_dir).unwrap();
        let local_bins: Vec<PathBuf> = ["tmated", "tmate-runner", "tmate"]
            .into_iter()
            .map(|n| {
                let p = local_bin_dir.join(n);
                std::fs::write(&p, b"running").unwrap();
                p
            })
            .collect();

        // ① Local artifact dir wins even when host OS/arch matches target.
        let src = resolve_bootstrap_artifact_source(
            tmp.path(),
            "0.4.0", // matches v0.4.0 via version candidate fallback
            "linux",
            "x86_64",
            "linux",
            "x86_64",
            &local_bins,
        )
        .expect("verified local artifact dir should succeed");
        match src {
            BootstrapArtifactSource::LocalArtifactDir(bundle) => {
                assert_eq!(bundle.dir, art_dir);
                assert_eq!(bundle.binaries.len(), 3);
            }
            other => panic!("expected LocalArtifactDir, got {other:?}"),
        }

        // ② When artifact dir is absent for that version, same OS/arch uses local running binaries.
        let src2 = resolve_bootstrap_artifact_source(
            tmp.path(),
            "v0.9.9",
            "linux",
            "x86_64",
            "linux",
            "x86_64",
            &local_bins,
        )
        .expect("same-arch fallback should succeed");
        assert!(matches!(
            src2,
            BootstrapArtifactSource::LocalRunningBinaries(ref bins) if bins.len() == 3
        ));

        // ③ Cross-arch with no artifact dir falls back to GitHubRelease.
        let src3 = resolve_bootstrap_artifact_source(
            tmp.path(),
            "v0.9.9",
            "linux",
            "aarch64",
            "windows",
            "x86_64",
            &local_bins,
        )
        .expect("cross-arch fallback should succeed");
        assert_eq!(src3, BootstrapArtifactSource::GitHubRelease);
    }

    #[test]
    fn local_artifact_dir_rejects_missing_or_mismatched_sha256() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = write_fake_artifact_dir(tmp.path(), "v0.4.0", "linux", "x86_64", false);

        // Missing checksum file must be rejected.
        let err = lookup_local_artifact_dir(tmp.path(), "v0.4.0", "linux", "x86_64")
            .expect_err("missing sha256 must fail");
        assert!(err.contains("missing SHA-256"), "unexpected error: {err}");

        // Write valid sidecar `.sha256` files, then tamper with `tmated`.
        for name in ["tmated", "tmate-runner", "tmate"] {
            let bytes = std::fs::read(dir.join(name)).unwrap();
            std::fs::write(dir.join(format!("{name}.sha256")), sha256_bytes(&bytes)).unwrap();
        }
        assert!(
            lookup_local_artifact_dir(tmp.path(), "v0.4.0", "linux", "x86_64")
                .expect("sidecar sha256 should pass")
                .is_some()
        );

        std::fs::write(dir.join("tmated"), b"tampered-binary").unwrap();
        let err = lookup_local_artifact_dir(tmp.path(), "v0.4.0", "linux", "x86_64")
            .expect_err("tampered binary must fail sha256 check");
        assert!(
            err.contains("failed SHA-256 verification"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn local_artifact_dir_supports_manifest_json_and_blocks_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = write_fake_artifact_dir(tmp.path(), "0.4.0", "linux", "x86_64", false);
        let files: Vec<_> = ["tmated", "tmate-runner", "tmate"]
            .into_iter()
            .map(|name| {
                let bytes = std::fs::read(dir.join(name)).unwrap();
                serde_json::json!({
                    "name": name,
                    "sha256": sha256_bytes(&bytes),
                    "size": bytes.len(),
                })
            })
            .collect();
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&serde_json::json!({ "files": files })).unwrap(),
        )
        .unwrap();

        let bundle = lookup_local_artifact_dir(tmp.path(), "v0.4.0", "linux", "x86_64")
            .expect("manifest.json sha256 should verify")
            .expect("bundle should be found");
        assert_eq!(bundle.version, "0.4.0");

        // Path traversal segments must never match.
        assert!(
            lookup_local_artifact_dir(tmp.path(), "../0.4.0", "linux", "x86_64")
                .unwrap()
                .is_none()
        );
        assert!(
            lookup_local_artifact_dir(tmp.path(), "0.4.0", "linux/..", "x86_64")
                .unwrap()
                .is_none()
        );
    }
}
