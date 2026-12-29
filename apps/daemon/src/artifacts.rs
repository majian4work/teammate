use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use tmate_protocol::l0::{ArtifactFileInfo, ArtifactManifest};

use crate::release::{find_local_server_binaries, sha256_file};

pub(crate) const MAX_ARTIFACT_CHUNK_LEN: u32 = 512 * 1024;
pub(crate) const DEFAULT_ARTIFACT_CHUNK_LEN: u32 = 256 * 1024;

const MAX_SHA256_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedFileHash {
    size: u64,
    mtime: SystemTime,
    sha256: String,
}

fn sha256_cache() -> &'static Mutex<HashMap<PathBuf, CachedFileHash>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedFileHash>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn sha256_compute_counts() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static COUNTS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn sha256_compute_count_for(path: &Path) -> usize {
    sha256_compute_counts()
        .lock()
        .ok()
        .and_then(|m| m.get(path).copied())
        .unwrap_or(0)
}

fn cached_sha256_if_present(path: &Path, size: u64, mtime: Option<SystemTime>) -> Option<String> {
    let mtime = mtime?;
    let guard = sha256_cache().lock().ok()?;
    guard
        .get(path)
        .filter(|entry| entry.size == size && entry.mtime == mtime)
        .map(|entry| entry.sha256.clone())
}

fn cached_sha256_file(path: &Path) -> std::io::Result<String> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    let mtime = meta.modified().ok();
    if let Some(hit) = cached_sha256_if_present(path, size, mtime) {
        return Ok(hit);
    }

    let digest = sha256_file(path)?;
    #[cfg(test)]
    if let Ok(mut counts) = sha256_compute_counts().lock() {
        *counts.entry(path.to_path_buf()).or_insert(0) += 1;
    }

    if let Some(mtime) = mtime
        && let Ok(mut guard) = sha256_cache().lock()
    {
        if guard.len() >= MAX_SHA256_CACHE_ENTRIES && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(
            path.to_path_buf(),
            CachedFileHash {
                size,
                mtime,
                sha256: digest.clone(),
            },
        );
    }
    Ok(digest)
}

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
    // Fallback: match cached SemVer+build directories (e.g. `0.4.0+80c07d0` when `version` is `v0.4.0`).
    if matched.is_none()
        && let Ok(entries) = std::fs::read_dir(&artifacts_root)
    {
        let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            if !is_safe_artifact_segment(&dir_name)
                || !versions_match_filter(&dir_name, Some(version))
            {
                continue;
            }
            let candidate = entry.path().join(&triple_dir);
            if !candidate.is_dir() {
                continue;
            }
            let mtime = std::fs::metadata(&candidate)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            let is_better = match &best {
                None => true,
                Some((best_mtime, best_ver, _)) => {
                    mtime > *best_mtime || (mtime == *best_mtime && dir_name > *best_ver)
                }
            };
            if is_better {
                best = Some((mtime, dir_name, candidate));
            }
        }
        if let Some((_, ver, dir)) = best {
            matched = Some((ver, dir));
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
        let actual_hash = cached_sha256_file(&bin_path).map_err(|e| {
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

pub(crate) fn normalize_version_tag(version: &str) -> String {
    let trimmed = version.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    // Strip display-only suffixes after whitespace (e.g. "0.4.0+e8ecbb5 (2026-12-29 15:33Z)"
    // -> "0.4.0+e8ecbb5") so manifest versions are canonical SemVer safe for cache paths.
    without_v
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string()
}

fn versions_match_filter(candidate: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "latest")
    else {
        return true;
    };
    let cand_norm = normalize_version_tag(candidate);
    let filt_norm = normalize_version_tag(f);
    if cand_norm.eq_ignore_ascii_case(&filt_norm) {
        return true;
    }
    if !filt_norm.contains('+') {
        let cand_core = cand_norm.split('+').next().unwrap_or(&cand_norm);
        return cand_core.eq_ignore_ascii_case(&filt_norm);
    }
    false
}

/// Strictly validate a peer-advertised [`ArtifactManifest`] BEFORE fetching any chunks so
/// invalid version/platform segments or malformed checksums fail fast instead of discarding
/// tens of MiB after download.
pub(crate) fn validate_artifact_manifest_for_cache(
    manifest: &ArtifactManifest,
    target_os: &str,
    target_arch: &str,
) -> Result<(), String> {
    let ver = manifest.version.trim();
    if ver.is_empty() || ver != manifest.version || !is_safe_artifact_segment(ver) {
        return Err(format!(
            "peer manifest `{}` has non-canonical version `{}`",
            manifest.manifest_id, manifest.version
        ));
    }
    if !is_safe_artifact_segment(target_os) || !is_safe_artifact_segment(target_arch) {
        return Err(format!(
            "invalid target platform `{target_os}/{target_arch}` for artifact cache"
        ));
    }
    if !manifest.os.eq_ignore_ascii_case(target_os)
        || !manifest.arch.eq_ignore_ascii_case(target_arch)
    {
        return Err(format!(
            "peer manifest `{}` platform `{}/{}` does not match `{target_os}/{target_arch}`",
            manifest.manifest_id, manifest.os, manifest.arch
        ));
    }
    let required = required_server_binary_names(target_os);
    for bin_name in required {
        let Some(file) = manifest.files.iter().find(|f| f.name == bin_name) else {
            return Err(format!(
                "peer manifest `{}` is missing required binary `{bin_name}`",
                manifest.manifest_id
            ));
        };
        if !is_allowed_artifact_file_name(&file.name) {
            return Err(format!("disallowed artifact file `{}`", file.name));
        }
        if !is_valid_sha256_hex(&file.sha256) {
            return Err(format!(
                "peer manifest `{}` has invalid SHA-256 for `{bin_name}`",
                manifest.manifest_id
            ));
        }
        if file.size == 0 {
            return Err(format!(
                "peer manifest `{}` reports zero size for `{bin_name}`",
                manifest.manifest_id
            ));
        }
    }
    Ok(())
}

fn is_allowed_artifact_file_name(name: &str) -> bool {
    matches!(
        name,
        "tmated" | "tmate-runner" | "tmate" | "tmated.exe" | "tmate-runner.exe" | "tmate.exe"
    )
}

fn build_manifest_files(binaries: &[(String, PathBuf)]) -> Result<Vec<ArtifactFileInfo>, String> {
    let mut files = Vec::with_capacity(binaries.len());
    for (name, path) in binaries {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("stat artifact `{name}` ({}): {e}", path.display()))?;
        let sha256 = cached_sha256_file(path)
            .map_err(|e| format!("sha256 artifact `{name}` ({}): {e}", path.display()))?;
        files.push(ArtifactFileInfo {
            name: name.clone(),
            sha256,
            size: meta.len(),
        });
    }
    Ok(files)
}

/// List all verified artifact manifests available on this daemon:
/// 1. Verified bundles under `<data_dir>/artifacts/<version>/<os>-<arch>/`
/// 2. Live running local server binaries (`tmated`, `tmate-runner`, `tmate`) when matching filters.
pub(crate) fn list_available_artifacts(
    data_dir: &Path,
    local_version: &str,
    version_filter: Option<&str>,
    os_filter: Option<&str>,
    arch_filter: Option<&str>,
) -> Vec<ArtifactManifest> {
    list_available_artifacts_with_running_bins(
        data_dir,
        local_version,
        version_filter,
        os_filter,
        arch_filter,
        find_local_server_binaries(),
    )
}

fn list_available_artifacts_with_running_bins(
    data_dir: &Path,
    local_version: &str,
    version_filter: Option<&str>,
    os_filter: Option<&str>,
    arch_filter: Option<&str>,
    running_bins: Vec<PathBuf>,
) -> Vec<ArtifactManifest> {
    let mut out = Vec::new();
    let artifacts_root = data_dir.join("artifacts");
    if let Ok(ver_entries) = std::fs::read_dir(&artifacts_root) {
        let mut ver_dirs: Vec<String> = ver_entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                if e.path().is_dir() && is_safe_artifact_segment(&name) {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        ver_dirs.sort();
        for ver in ver_dirs {
            if !versions_match_filter(&ver, version_filter) {
                continue;
            }
            let ver_path = artifacts_root.join(&ver);
            let Ok(plat_entries) = std::fs::read_dir(&ver_path) else {
                continue;
            };
            let mut plat_dirs: Vec<String> = plat_entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_str()?.to_string();
                    if e.path().is_dir() && is_safe_artifact_segment(&name) {
                        Some(name)
                    } else {
                        None
                    }
                })
                .collect();
            plat_dirs.sort();
            for plat in plat_dirs {
                let Some((os, arch)) = plat.split_once('-') else {
                    continue;
                };
                if let Some(of) = os_filter.map(str::trim).filter(|s| !s.is_empty())
                    && !os.eq_ignore_ascii_case(of)
                {
                    continue;
                }
                if let Some(af) = arch_filter.map(str::trim).filter(|s| !s.is_empty())
                    && !arch.eq_ignore_ascii_case(af)
                {
                    continue;
                }
                if let Ok(Some(bundle)) = lookup_local_artifact_dir(data_dir, &ver, os, arch)
                    && let Ok(files) = build_manifest_files(&bundle.binaries)
                {
                    out.push(ArtifactManifest {
                        manifest_id: format!("cache:{}:{}-{}", bundle.version, os, arch),
                        version: normalize_version_tag(&bundle.version),
                        os: os.to_string(),
                        arch: arch.to_string(),
                        source: "local_cache".to_string(),
                        files,
                    });
                }
            }
        }
    }

    let host_os = std::env::consts::OS;
    let host_arch = std::env::consts::ARCH;
    let os_ok = os_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none_or(|f| host_os.eq_ignore_ascii_case(f));
    let arch_ok = arch_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none_or(|f| host_arch.eq_ignore_ascii_case(f));
    if os_ok && arch_ok && versions_match_filter(local_version, version_filter) {
        let bins = running_bins;
        let required = required_server_binary_names(host_os);
        let named: Vec<(String, PathBuf)> = bins
            .into_iter()
            .filter_map(|p| {
                let name = p.file_name()?.to_str()?.to_string();
                if required.contains(&name.as_str()) {
                    Some((name, p))
                } else {
                    None
                }
            })
            .collect();
        if required
            .iter()
            .all(|req| named.iter().any(|(n, _)| n == req))
            && let Ok(files) = build_manifest_files(&named)
        {
            out.push(ArtifactManifest {
                manifest_id: format!("running:{host_os}-{host_arch}"),
                version: normalize_version_tag(local_version),
                os: host_os.to_string(),
                arch: host_arch.to_string(),
                source: "running_binaries".to_string(),
                files,
            });
        }
    }

    out
}

fn resolve_artifact_file_path_with_running_bins(
    data_dir: &Path,
    manifest_id: &str,
    file_name: &str,
    running_bins: &[PathBuf],
) -> Result<PathBuf, String> {
    if !is_allowed_artifact_file_name(file_name) {
        return Err(format!("disallowed artifact file name `{file_name}`"));
    }
    if let Some(plat) = manifest_id.strip_prefix("running:") {
        let expected_plat = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        if plat != expected_plat {
            return Err(format!(
                "running artifact manifest `{manifest_id}` does not match host `{expected_plat}`"
            ));
        }
        return running_bins
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(file_name))
            .cloned()
            .ok_or_else(|| format!("running binary `{file_name}` not found on peer"));
    }
    if let Some(rest) = manifest_id.strip_prefix("cache:") {
        let Some((ver, plat)) = rest.split_once(':') else {
            return Err(format!("malformed cache manifest_id `{manifest_id}`"));
        };
        let Some((os, arch)) = plat.split_once('-') else {
            return Err(format!("malformed cache platform in `{manifest_id}`"));
        };
        let Some(bundle) = lookup_local_artifact_dir(data_dir, ver, os, arch)? else {
            return Err(format!("artifact manifest `{manifest_id}` not found"));
        };
        return bundle
            .binaries
            .into_iter()
            .find(|(n, _)| n == file_name)
            .map(|(_, p)| p)
            .ok_or_else(|| format!("file `{file_name}` missing in manifest `{manifest_id}`"));
    }
    Err(format!("unknown artifact manifest_id `{manifest_id}`"))
}

/// Read a bounded byte chunk from a verified artifact binary.
/// Returns `(chunk_bytes, total_size, file_sha256, eof)`.
pub(crate) fn read_artifact_chunk(
    data_dir: &Path,
    manifest_id: &str,
    file_name: &str,
    offset: u64,
    max_len: u32,
) -> Result<(Vec<u8>, u64, String, bool), String> {
    let running_bins = if manifest_id.starts_with("running:") {
        find_local_server_binaries()
    } else {
        Vec::new()
    };
    read_artifact_chunk_with_running_bins(
        data_dir,
        manifest_id,
        file_name,
        offset,
        max_len,
        &running_bins,
    )
}

fn read_artifact_chunk_with_running_bins(
    data_dir: &Path,
    manifest_id: &str,
    file_name: &str,
    offset: u64,
    max_len: u32,
    running_bins: &[PathBuf],
) -> Result<(Vec<u8>, u64, String, bool), String> {
    let path = resolve_artifact_file_path_with_running_bins(
        data_dir,
        manifest_id,
        file_name,
        running_bins,
    )?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("stat artifact `{file_name}`: {e}"))?;
    let total_size = meta.len();
    if offset > total_size {
        return Err(format!(
            "offset {offset} exceeds total_size {total_size} for `{file_name}`"
        ));
    }
    // Reuse the path+size+mtime SHA-256 cache so chunked transfers are O(N) instead of O(N^2).
    // Only compute on cache miss at offset == 0; subsequent chunks return the cached hash if
    // present (or empty string without triggering a full-file re-hash).
    let sha256 = if offset == 0 {
        cached_sha256_file(&path).map_err(|e| format!("hash artifact `{file_name}`: {e}"))?
    } else {
        cached_sha256_if_present(&path, total_size, meta.modified().ok()).unwrap_or_default()
    };
    let want = if max_len == 0 {
        DEFAULT_ARTIFACT_CHUNK_LEN
    } else {
        max_len.min(MAX_ARTIFACT_CHUNK_LEN)
    } as usize;
    let remaining = (total_size - offset) as usize;
    let to_read = remaining.min(want);
    let mut buf = vec![0u8; to_read];
    if to_read > 0 {
        let mut f =
            std::fs::File::open(&path).map_err(|e| format!("open artifact `{file_name}`: {e}"))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("seek artifact `{file_name}`: {e}"))?;
        f.read_exact(&mut buf)
            .map_err(|e| format!("read artifact `{file_name}`: {e}"))?;
    }
    let eof = offset + (to_read as u64) >= total_size;
    Ok((buf, total_size, sha256, eof))
}

/// Persist verified binaries fetched from a peer into
/// `<data_dir>/artifacts/<version>/<os>-<arch>/` with a `SHA256SUMS` file and return the
/// verified [`LocalArtifactBundle`].
pub(crate) fn persist_verified_artifact_bundle(
    data_dir: &Path,
    version: &str,
    target_os: &str,
    target_arch: &str,
    files: &[(String, PathBuf, String)],
) -> Result<LocalArtifactBundle, String> {
    let clean_ver = normalize_version_tag(version);
    if !is_safe_artifact_segment(&clean_ver)
        || !is_safe_artifact_segment(target_os)
        || !is_safe_artifact_segment(target_arch)
    {
        return Err("invalid version/os/arch segment for artifact cache".to_string());
    }
    let dest_dir = data_dir
        .join("artifacts")
        .join(&clean_ver)
        .join(format!("{target_os}-{target_arch}"));
    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("create artifact cache dir {}: {e}", dest_dir.display()))?;

    let mut sums_lines = Vec::with_capacity(files.len());
    for (name, src_path, expected_sha256) in files {
        if !is_allowed_artifact_file_name(name) {
            return Err(format!("disallowed fetched artifact file `{name}`"));
        }
        let actual =
            cached_sha256_file(src_path).map_err(|e| format!("hash fetched `{name}`: {e}"))?;
        if !actual.eq_ignore_ascii_case(expected_sha256) {
            return Err(format!(
                "SHA-256 mismatch for fetched `{name}`: expected {expected_sha256}, got {actual}"
            ));
        }
        let dst = dest_dir.join(name);
        std::fs::copy(src_path, &dst)
            .map_err(|e| format!("cache artifact `{name}` to {}: {e}", dst.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755));
        }
        sums_lines.push(format!("{actual}  {name}"));
    }
    let sums_path = dest_dir.join("SHA256SUMS");
    std::fs::write(&sums_path, format!("{}\n", sums_lines.join("\n")))
        .map_err(|e| format!("write {}: {e}", sums_path.display()))?;

    lookup_local_artifact_dir(data_dir, &clean_ver, target_os, target_arch)?.ok_or_else(|| {
        format!(
            "cached artifact bundle {} failed re-verification",
            dest_dir.display()
        )
    })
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

    #[test]
    fn list_available_artifacts_chunked_read_and_persist_verified_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = write_fake_artifact_dir(tmp.path(), "v0.4.0", "linux", "aarch64", true);
        let manifests = list_available_artifacts(
            tmp.path(),
            "0.4.0",
            Some("v0.4.0"),
            Some("linux"),
            Some("aarch64"),
        );
        let cache_manifest = manifests
            .iter()
            .find(|m| m.source == "local_cache")
            .expect("cached linux/aarch64 manifest should be listed");
        assert_eq!(cache_manifest.version, "0.4.0");
        assert_eq!(cache_manifest.files.len(), 3);

        // Read `tmated` in tiny 5-byte chunks and verify full reassembly + SHA-256.
        let expected_bytes = std::fs::read(src_dir.join("tmated")).unwrap();
        let mut reassembled = Vec::new();
        let mut offset = 0u64;
        let last_sha = loop {
            let (chunk, total, sha, eof) =
                read_artifact_chunk(tmp.path(), &cache_manifest.manifest_id, "tmated", offset, 5)
                    .expect("chunk read should succeed");
            assert_eq!(total, expected_bytes.len() as u64);
            reassembled.extend_from_slice(&chunk);
            offset += chunk.len() as u64;
            if eof {
                break sha;
            }
        };
        assert_eq!(reassembled, expected_bytes);
        assert_eq!(last_sha, sha256_bytes(&expected_bytes));

        // Disallowed file name and malformed manifest IDs are rejected.
        assert!(
            read_artifact_chunk(
                tmp.path(),
                &cache_manifest.manifest_id,
                "../etc/passwd",
                0,
                16
            )
            .is_err()
        );
        assert!(
            read_artifact_chunk(tmp.path(), "cache:../0.4.0:linux-aarch64", "tmated", 0, 16)
                .is_err()
        );

        // Persist fetched files into a fresh cache dir with SHA-256 verification.
        let dst_tmp = tempfile::tempdir().unwrap();
        let fetched: Vec<(String, PathBuf, String)> = ["tmated", "tmate-runner", "tmate"]
            .into_iter()
            .map(|name| {
                let p = src_dir.join(name);
                let sha = sha256_bytes(&std::fs::read(&p).unwrap());
                (name.to_string(), p, sha)
            })
            .collect();
        let persisted = persist_verified_artifact_bundle(
            dst_tmp.path(),
            "v0.4.0",
            "linux",
            "aarch64",
            &fetched,
        )
        .expect("verified bundle should persist");
        assert_eq!(persisted.binaries.len(), 3);
        assert!(persisted.dir.join("SHA256SUMS").exists());

        // Tampered expected SHA-256 must fail before caching.
        let bad = vec![("tmated".to_string(), src_dir.join("tmated"), "0".repeat(64))];
        assert!(
            persist_verified_artifact_bundle(dst_tmp.path(), "v0.4.1", "linux", "aarch64", &bad)
                .is_err()
        );
    }

    #[test]
    fn chunked_artifact_reads_compute_sha256_once_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = write_fake_artifact_dir(tmp.path(), "v0.4.0", "linux", "aarch64", true);
        let tmated_path = src_dir.join("tmated");
        let runner_path = src_dir.join("tmate-runner");
        let cli_path = src_dir.join("tmate");

        // Listing manifests twice must still compute each file's SHA-256 only once.
        let manifests = list_available_artifacts(
            tmp.path(),
            "0.4.0",
            Some("v0.4.0"),
            Some("linux"),
            Some("aarch64"),
        );
        let _manifests_again = list_available_artifacts(
            tmp.path(),
            "0.4.0",
            Some("v0.4.0"),
            Some("linux"),
            Some("aarch64"),
        );
        let cache_manifest = manifests
            .iter()
            .find(|m| m.source == "local_cache")
            .expect("cached manifest should be listed");

        // Read `tmated` across many small chunks (3 bytes each) — must never re-hash any file.
        let mut offset = 0u64;
        let mut chunk_count = 0usize;
        loop {
            let (chunk, _total, _sha, eof) =
                read_artifact_chunk(tmp.path(), &cache_manifest.manifest_id, "tmated", offset, 3)
                    .expect("chunk read should succeed");
            chunk_count += 1;
            offset += chunk.len() as u64;
            if eof {
                break;
            }
        }
        assert!(
            chunk_count >= 5,
            "expected multiple chunks, got {chunk_count}"
        );
        assert_eq!(sha256_compute_count_for(&tmated_path), 1);
        assert_eq!(sha256_compute_count_for(&runner_path), 1);
        assert_eq!(sha256_compute_count_for(&cli_path), 1);

        // Changing a file invalidates its cache entry and triggers a fresh SHA-256 computation.
        std::fs::write(&tmated_path, b"modified-tmated-payload-longer").unwrap();
        let _ = cached_sha256_file(&tmated_path).unwrap();
        assert_eq!(sha256_compute_count_for(&tmated_path), 2);
    }

    #[test]
    fn running_artifact_list_fetch_persist_normalizes_display_version_and_validates_early() {
        let host_os = std::env::consts::OS;
        let host_arch = std::env::consts::ARCH;
        let src_tmp = tempfile::tempdir().unwrap();
        let bin_dir = src_tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let required = required_server_binary_names(host_os);
        let running_bins: Vec<PathBuf> = required
            .iter()
            .map(|name| {
                let p = bin_dir.join(name);
                std::fs::write(&p, format!("running-binary-{name}-payload")).unwrap();
                p
            })
            .collect();

        // Producer receives a DAEMON_VERSION containing a build timestamp suffix and must
        // normalize it to canonical SemVer ("0.4.0+e8ecbb5") while matching a "0.4.0" filter.
        let manifests = list_available_artifacts_with_running_bins(
            src_tmp.path(),
            "0.4.0+e8ecbb5 (2026-12-29 15:33Z)",
            Some("v0.4.0"),
            Some(host_os),
            Some(host_arch),
            running_bins.clone(),
        );
        let running = manifests
            .iter()
            .find(|m| m.source == "running_binaries")
            .expect("running manifest should be listed");
        assert_eq!(running.version, "0.4.0+e8ecbb5");
        assert_eq!(
            running.manifest_id,
            format!("running:{host_os}-{host_arch}")
        );
        validate_artifact_manifest_for_cache(running, host_os, host_arch)
            .expect("canonical running manifest must pass pre-fetch validation");

        // Receiver must reject non-canonical version strings BEFORE downloading any chunks.
        let mut dirty = running.clone();
        dirty.version = "0.4.0+e8ecbb5 (2026-12-29 15:33Z)".to_string();
        assert!(
            validate_artifact_manifest_for_cache(&dirty, host_os, host_arch).is_err(),
            "pre-fetch validation must reject display-suffixed versions"
        );

        // Full list -> chunked fetch -> persist pipeline for all 3 running binaries.
        let fetch_tmp = tempfile::tempdir().unwrap();
        let cache_tmp = tempfile::tempdir().unwrap();
        let mut fetched = Vec::with_capacity(required.len());
        for bin_name in required {
            let meta = running
                .files
                .iter()
                .find(|f| f.name == bin_name)
                .expect("manifest must contain binary");
            let mut assembled = Vec::new();
            let mut offset = 0u64;
            loop {
                let (chunk, total, _sha, eof) = read_artifact_chunk_with_running_bins(
                    src_tmp.path(),
                    &running.manifest_id,
                    bin_name,
                    offset,
                    7,
                    &running_bins,
                )
                .expect("chunk read from running binary should succeed");
                assert_eq!(total, meta.size);
                assembled.extend_from_slice(&chunk);
                offset += chunk.len() as u64;
                if eof {
                    break;
                }
            }
            let tmp_path = fetch_tmp.path().join(bin_name);
            std::fs::write(&tmp_path, &assembled).unwrap();
            fetched.push((bin_name.to_string(), tmp_path, meta.sha256.clone()));
        }

        let persisted = persist_verified_artifact_bundle(
            cache_tmp.path(),
            &running.version,
            host_os,
            host_arch,
            &fetched,
        )
        .expect("persisting fetched running binaries must succeed");
        assert_eq!(persisted.version, "0.4.0+e8ecbb5");
        assert_eq!(persisted.binaries.len(), 3);

        // Subsequent bootstrap requesting `v0.4.0` must reuse the cached `0.4.0+e8ecbb5` bundle
        // directly without re-fetching over L0.
        let reused = lookup_local_artifact_dir(cache_tmp.path(), "v0.4.0", host_os, host_arch)
            .expect("cache lookup should succeed")
            .expect("cached 0.4.0+e8ecbb5 bundle must match v0.4.0 request");
        assert_eq!(reused.version, "0.4.0+e8ecbb5");
        assert_eq!(reused.binaries.len(), 3);
    }
}
