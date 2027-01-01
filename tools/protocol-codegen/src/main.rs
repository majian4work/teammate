//! Pinned Protobuf generator driver for `crates/protocol` (`docs/design/EPOCH2.md` §5).
//!
//! `cargo xtask protocol generate` rewrites `crates/protocol/src/generated/` from
//! `crates/protocol/proto/` with a pinned Buf CLI and a pinned local `protoc-gen-buffa`.
//! `cargo xtask protocol check` regenerates into a clean directory and fails on any
//! missing, extra or changed file, plus Buf format/lint and pin coherence.
//!
//! Only schema authors and the dedicated CI job run this. Ordinary builds compile the
//! checked-in generated Rust and never need Buf, `protoc` or the plugin.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Buf CLI release used for generate, format, lint and breaking checks.
const BUF_VERSION: &str = "1.76.0";
/// Buffa plugin version. Once generated code is checked in, the workspace `buffa`
/// runtime in the root `Cargo.toml` must be pinned to exactly this version.
const BUFFA_VERSION: &str = "0.10.0";

/// `sha256.txt` of the Buf `v1.76.0` GitHub release, per host platform.
const BUF_ASSETS: &[(&str, &str, &str, &str)] = &[
    (
        "linux",
        "x86_64",
        "buf-Linux-x86_64",
        "a5207dc47826c273d84ce310b803e802c44d5de7d00e999ab3f240905696a0b8",
    ),
    (
        "linux",
        "aarch64",
        "buf-Linux-aarch64",
        "fdb1d5ab6aedbc5b87974e6266ac45c34335fc68675682809871185d0df8ed49",
    ),
    (
        "macos",
        "x86_64",
        "buf-Darwin-x86_64",
        "53ebb24b13a1d9073c1b0880d4becf506409188d5a7292c1b093c5fc51e2c4a6",
    ),
    (
        "macos",
        "aarch64",
        "buf-Darwin-arm64",
        "e911a56bc976944429e4435e754a7bcd2431354e797be622eeed891611f2664c",
    ),
    (
        "windows",
        "x86_64",
        "buf-Windows-x86_64.exe",
        "afa9d3ec29d0cfe48b6e93470b77391fe2416c24ed6428a39840fe55f1361a74",
    ),
    (
        "windows",
        "aarch64",
        "buf-Windows-arm64.exe",
        "69fdda804a9d1cd350a40aaa7e5a946ccc8f0745057e10b22c2fcdb72909982b",
    ),
];

/// Relative to the repository root.
const PROTOCOL_CRATE: &str = "crates/protocol";
const PROTO_DIR: &str = "proto";
const GENERATED_DIR: &str = "src/generated";
/// Buf image (JSON, no source info) of the accepted Epoch 2 schemas that `buf breaking`
/// compares against, relative to the protocol crate. Before the first Epoch 2 tag it holds
/// the accepted initial schemas; afterwards, the oldest supported released schemas.
const BREAKING_BASELINE: &str = "buf-baseline.json";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["protocol", "generate"] => generate(),
        ["protocol", "check"] => check(),
        ["protocol", "accept-baseline"] => accept_baseline(),
        ["protocol", "breaking", "--against-ref", reference] => breaking_against_ref(reference),
        ["protocol", "tools"] => Tools::ensure().map(|t| {
            println!("buf: {}", t.buf.display());
            println!("protoc-gen-buffa: {}", t.plugin_dir.display());
        }),
        _ => {
            eprintln!(
                "usage: cargo xtask protocol <generate|check|accept-baseline|breaking --against-ref REF|tools>\n\
                 \n  generate  rewrite {PROTOCOL_CRATE}/{GENERATED_DIR} from {PROTOCOL_CRATE}/{PROTO_DIR}\
                 \n  check     pins, buf format/lint/breaking, clean regeneration matches the checked-in tree\
                 \n  accept-baseline  rewrite {PROTOCOL_CRATE}/{BREAKING_BASELINE} from the current schemas\
                 \n  breaking --against-ref REF  buf breaking against the baseline committed at git REF (CI)\
                 \n  tools     install the pinned buf {BUF_VERSION} and protoc-gen-buffa {BUFFA_VERSION}"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn protocol_crate() -> PathBuf {
    repo_root().join(PROTOCOL_CRATE)
}

fn generate() -> Result<()> {
    let tools = Tools::ensure()?;
    let scratch = ScratchDir::new("generate")?;
    let fresh = render(&tools, scratch.path())?;
    let target = protocol_crate().join(GENERATED_DIR);
    if target.exists() {
        fs::remove_dir_all(&target).map_err(|e| format!("remove {}: {e}", target.display()))?;
    }
    if fresh.exists() {
        copy_tree(&fresh, &target)?;
    }
    println!("generated {PROTOCOL_CRATE}/{GENERATED_DIR}");
    Ok(())
}

fn check() -> Result<()> {
    let generated = protocol_crate().join(GENERATED_DIR);
    check_runtime_pin(
        &fs::read_to_string(repo_root().join("Cargo.toml")).map_err(io_err)?,
        !read_tree(&generated)?.is_empty(),
    )?;
    let tools = Tools::ensure()?;
    if has_proto_sources(&protocol_crate().join(PROTO_DIR))? {
        tools.buf(&["format", "--diff", "--exit-code"])?;
        tools.buf(&["lint"])?;
        if !protocol_crate().join(BREAKING_BASELINE).is_file() {
            return Err(format!(
                "missing {PROTOCOL_CRATE}/{BREAKING_BASELINE}; run `cargo xtask protocol accept-baseline` once the schemas are accepted"
            ));
        }
        tools.buf(&["breaking", "--against", BREAKING_BASELINE])?;
    }
    let scratch = ScratchDir::new("check")?;
    if has_proto_sources(&protocol_crate().join(PROTO_DIR))? {
        let image = fresh_image(&tools, scratch.path())?;
        ensure_baseline_is_fresh(&image)?;
        let violations = layer_violations(&image)?;
        if !violations.is_empty() {
            return Err(format!(
                "schema layers must not import each other (EPOCH2.md §5):\n  {}",
                violations.join("\n  ")
            ));
        }
    }
    let fresh = render(&tools, scratch.path())?;
    let diffs = diff_trees(&fresh, &generated)?;
    if !diffs.is_empty() {
        let list: Vec<String> = diffs.iter().map(|d| format!("  {d}")).collect();
        return Err(format!(
            "{PROTOCOL_CRATE}/{GENERATED_DIR} is stale; run `cargo xtask protocol generate`:\n{}",
            list.join("\n")
        ));
    }
    println!("protocol check passed (buf {BUF_VERSION}, buffa {BUFFA_VERSION})");
    Ok(())
}

/// Records the current schemas as the `buf breaking` baseline. Changing it is a reviewed
/// decision: only for accepted, still-unreleased schemas or after a release drops support
/// for an older Epoch 2 baseline.
fn accept_baseline() -> Result<()> {
    if !has_proto_sources(&protocol_crate().join(PROTO_DIR))? {
        return Err("no .proto sources to accept".into());
    }
    let tools = Tools::ensure()?;
    tools.buf(&["format", "--diff", "--exit-code"])?;
    tools.buf(&["lint"])?;
    tools.buf(&["build", "--exclude-source-info", "-o", BREAKING_BASELINE])?;
    println!("accepted {PROTOCOL_CRATE}/{BREAKING_BASELINE}");
    Ok(())
}

/// The current schemas as a Buf JSON image, exactly as `accept-baseline` writes it.
fn fresh_image(tools: &Tools, scratch: &Path) -> Result<String> {
    let image = scratch.join("image.json");
    tools.buf(&[
        "build",
        "--exclude-source-info",
        "-o",
        &image.to_string_lossy(),
    ])?;
    fs::read_to_string(&image).map_err(io_err)
}

/// The checked-in baseline must be exactly the current schemas: a stale, hand-edited or
/// shrunken baseline would let later breaks pass `buf breaking` unnoticed.
fn ensure_baseline_is_fresh(fresh_image: &str) -> Result<()> {
    let path = protocol_crate().join(BREAKING_BASELINE);
    let baseline = fs::read_to_string(&path)
        .map_err(|e| format!("read {PROTOCOL_CRATE}/{BREAKING_BASELINE}: {e}"))?;
    baseline_matches(&baseline, fresh_image)?
        .then_some(())
        .ok_or_else(|| {
            format!(
                "{PROTOCOL_CRATE}/{BREAKING_BASELINE} does not match the current schemas; \
                 run `cargo xtask protocol accept-baseline` and commit it with a \
                 `{BASELINE_ACCEPTED_TRAILER}: <approver>` trailer"
            )
        })
}

/// Semantic equality of two Buf JSON images (formatting differences are ignored).
fn baseline_matches(baseline: &str, fresh_image: &str) -> Result<bool> {
    let parse = |json: &str, what: &str| {
        serde_json::from_str::<serde_json::Value>(json).map_err(|e| format!("parse {what}: {e}"))
    };
    Ok(parse(baseline, BREAKING_BASELINE)? == parse(fresh_image, "buf image")?)
}

/// Trailer that every commit rewriting the baseline must carry itself (value: approver).
/// Binding it to the rewriting commit means a trailer elsewhere in the range never
/// approves a baseline change it did not make.
const BASELINE_ACCEPTED_TRAILER: &str = "Protocol-Baseline-Accepted";

/// Commits in `range` that rewrite the baseline, with the approvers each one carries.
fn baseline_commits(range: &str) -> Result<Vec<(String, Vec<String>)>> {
    let log = git_stdout(&[
        "log",
        "--full-history",
        &format!("--format=%H%x1f%(trailers:key={BASELINE_ACCEPTED_TRAILER},valueonly)%x1e"),
        range,
        "--",
        &format!("{PROTOCOL_CRATE}/{BREAKING_BASELINE}"),
    ])?
    .ok_or_else(|| format!("git log {range} failed"))?;
    Ok(parse_baseline_commits(&log))
}

fn parse_baseline_commits(log: &str) -> Vec<(String, Vec<String>)> {
    log.split('\x1e')
        .filter_map(|record| {
            let (sha, trailers) = record.trim_start().split_once('\x1f')?;
            let approvers = trailers
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect();
            Some((sha.to_owned(), approvers))
        })
        .collect()
}

/// Every baseline-rewriting commit must name an approver; returns all approvers, or the
/// commits that lack one.
fn approve_baseline_commits(commits: &[(String, Vec<String>)]) -> Result<Vec<String>> {
    let unapproved: Vec<&str> = commits
        .iter()
        .filter(|(_, approvers)| approvers.is_empty())
        .map(|(sha, _)| sha.as_str())
        .collect();
    if !unapproved.is_empty() {
        return Err(format!(
            "{PROTOCOL_CRATE}/{BREAKING_BASELINE} is rewritten without a \
             `{BASELINE_ACCEPTED_TRAILER}: <approver>` trailer on the rewriting commit: {}",
            unapproved.join(", ")
        ));
    }
    let mut approvers: Vec<String> = commits.iter().flat_map(|(_, a)| a.clone()).collect();
    approvers.sort();
    approvers.dedup();
    Ok(approvers)
}

/// CI gate: compare the candidate schemas with the baseline committed at a trusted git ref
/// (the PR base or the previous `main`), so a candidate that re-ran `accept-baseline`
/// cannot pass by comparing against itself.
fn breaking_against_ref(reference: &str) -> Result<()> {
    let commit = git_stdout(&["rev-parse", "--verify", &format!("{reference}^{{commit}}")])?
        .ok_or_else(|| format!("unknown git ref {reference}"))?;
    let commit = commit.trim();
    let baseline_path = format!("{PROTOCOL_CRATE}/{BREAKING_BASELINE}");
    let trusted = git_stdout(&["show", &format!("{commit}:{baseline_path}")])?;
    let trusted_protos = git_stdout(&[
        "ls-tree",
        "-r",
        "--name-only",
        commit,
        "--",
        &format!("{PROTOCOL_CRATE}/{PROTO_DIR}"),
    ])?
    .unwrap_or_default();
    let has_trusted_protos = trusted_protos.lines().any(|l| l.ends_with(".proto"));
    let approvers = approve_baseline_commits(&baseline_commits(&format!("{commit}..HEAD"))?)?;
    let candidate_has_protos = has_proto_sources(&protocol_crate().join(PROTO_DIR))?;
    let tools = Tools::ensure()?;
    let scratch = ScratchDir::new("breaking")?;
    if candidate_has_protos {
        ensure_baseline_is_fresh(&fresh_image(&tools, scratch.path())?)?;
    }
    let Some(trusted) = trusted else {
        if has_trusted_protos {
            return Err(format!(
                "{reference} has schemas but no {baseline_path}; refusing to skip buf breaking"
            ));
        }
        println!(
            "no trusted baseline at {reference}: schemas are introduced by this change; \
             buf breaking starts once {baseline_path} is on the base branch"
        );
        return Ok(());
    };
    if !candidate_has_protos {
        return Err(format!(
            "{reference} has accepted schemas but the candidate has none"
        ));
    }
    let against = scratch.path().join("trusted-baseline.json");
    fs::write(&against, trusted).map_err(io_err)?;
    let against = against.to_string_lossy();
    let output =
        tools.buf_output(&["breaking", "--error-format", "json", "--against", &against])?;
    let violations = match classify_breaking(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )? {
        BreakingOutcome::Passed => {
            println!("buf breaking passed against {reference} ({commit})");
            return Ok(());
        }
        BreakingOutcome::Violations(violations) => violations,
    };
    let err = violations.join("\n");
    // The baseline is fresh, so a break against the trusted ref means it was rewritten,
    // and every rewriting commit was approved above. Only rule violations get here: a
    // Buf failure, a bad image or unreadable input was already a hard error.
    match accepted_break(&approvers) {
        Some(approvers) => {
            println!(
                "buf breaking differs from {reference}; accepted by {BASELINE_ACCEPTED_TRAILER}: {approvers}"
            );
            Ok(())
        }
        None => Err(format!(
            "{err}\nbreaking change against {reference}; an approved break must rewrite \
             {baseline_path} in a commit carrying a `{BASELINE_ACCEPTED_TRAILER}: <approver>` trailer"
        )),
    }
}

/// Exit status `buf breaking` uses for rule violations ("file annotations"); any other
/// non-zero status is a Buf, image or input failure.
const BUF_VIOLATIONS_EXIT: i32 = 100;

#[derive(Debug, PartialEq, Eq)]
enum BreakingOutcome {
    Passed,
    /// One `TYPE path:line: message` per structured Buf diagnostic.
    Violations(Vec<String>),
}

/// Classifies `buf breaking --error-format json`. Only exit 100 whose stdout is entirely
/// well-formed rule diagnostics counts as a compatibility break a trailer may accept;
/// everything else fails hard.
fn classify_breaking(code: Option<i32>, stdout: &str, stderr: &str) -> Result<BreakingOutcome> {
    let failure = |why: &str| {
        Err(format!(
            "buf breaking failed ({why}, exit {code:?}); not a rule violation, so no \
             {BASELINE_ACCEPTED_TRAILER} trailer can accept it\nstdout: {}\nstderr: {}",
            stdout.trim(),
            stderr.trim()
        ))
    };
    match code {
        Some(0) if stdout.trim().is_empty() => return Ok(BreakingOutcome::Passed),
        Some(0) => return failure("unexpected output on success"),
        Some(BUF_VIOLATIONS_EXIT) => {}
        _ => return failure("Buf did not run to completion"),
    }
    let mut violations = Vec::new();
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(serde_json::Value::Object(diag)) = serde_json::from_str(line) else {
            return failure("non-JSON diagnostic");
        };
        let text = |key: &str| diag.get(key).and_then(serde_json::Value::as_str);
        let (Some(rule), Some(path), Some(message)) = (text("type"), text("path"), text("message"))
        else {
            return failure("diagnostic without type, path or message");
        };
        let is_rule = !rule.is_empty()
            && rule
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        if !is_rule || path.is_empty() || message.is_empty() {
            return failure("diagnostic is not a Buf rule violation");
        }
        let line_no = diag
            .get("start_line")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        violations.push(format!("{rule} {path}:{line_no}: {message}"));
    }
    if violations.is_empty() {
        return failure("violation exit without diagnostics");
    }
    Ok(BreakingOutcome::Violations(violations))
}

/// A break is accepted only when approved baseline-rewriting commits exist in the range.
fn accepted_break(approvers: &[String]) -> Option<String> {
    (!approvers.is_empty()).then(|| approvers.join(", "))
}

/// `git` stdout in the repository root; `None` when git reports failure.
fn git_stdout(args: &[&str]) -> Result<Option<String>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("failed to start git: {e}"))?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
}

/// Layer of a schema file (`teammate/l2/v1/x.proto` -> `l2`).
fn schema_layer(file: &str) -> Option<&str> {
    let rest = file.strip_prefix("teammate/")?;
    let layer = &rest[..rest.find('/')?];
    (layer.len() == 2 && layer.starts_with('l')).then_some(layer)
}

/// Cross-layer imports (direct or transitive) in a Buf JSON image, judged from the
/// descriptors Buf actually parsed rather than from source text.
fn layer_violations(image_json: &str) -> Result<Vec<String>> {
    let image: serde_json::Value =
        serde_json::from_str(image_json).map_err(|e| format!("parse buf image: {e}"))?;
    let files = image
        .get("file")
        .and_then(serde_json::Value::as_array)
        .ok_or("buf image has no `file` list")?;
    let mut graph: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for file in files {
        let name = file
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or("buf image file without a name")?;
        let deps = file
            .get("dependency")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        graph.insert(name, deps);
    }
    let mut violations = Vec::new();
    for &file in graph.keys() {
        let Some(layer) = schema_layer(file) else {
            continue;
        };
        let mut seen = BTreeSet::new();
        let mut stack = graph[file].clone();
        while let Some(dep) = stack.pop() {
            if !seen.insert(dep) {
                continue;
            }
            if schema_layer(dep).is_some_and(|other| other != layer) {
                violations.push(format!("{file} reaches {dep}"));
            }
            stack.extend(graph.get(dep).into_iter().flatten().copied());
        }
    }
    Ok(violations)
}

/// Runs `buf generate` into `out` and returns the generated tree (may not exist when
/// there are no schemas). Rejects output that is not reproducible across machines.
fn render(tools: &Tools, out: &Path) -> Result<PathBuf> {
    let generated = out.join(GENERATED_DIR);
    if !has_proto_sources(&protocol_crate().join(PROTO_DIR))? {
        return Ok(generated);
    }
    let out_arg = out.to_string_lossy().into_owned();
    tools.buf(&[
        "generate",
        "--template",
        "buf.gen.yaml",
        "--output",
        &out_arg,
    ])?;
    for (path, bytes) in read_tree(&generated)? {
        check_reproducible(&path, &bytes, &machine_paths(out))?;
    }
    Ok(generated)
}

/// The Buffa runtime must match the plugin that produced the checked-in code. Before any
/// generated code exists the runtime may be absent (an unused dependency only warns).
/// Parses `[workspace.dependencies]` as TOML so comments and renamed entries
/// (`alias = { package = "buffa", ... }`) are judged by what Cargo actually resolves.
fn check_runtime_pin(workspace_manifest: &str, has_generated: bool) -> Result<()> {
    let expected = format!("={BUFFA_VERSION}");
    let manifest: toml::Table = workspace_manifest
        .parse()
        .map_err(|e| format!("parse root Cargo.toml: {e}"))?;
    let deps = manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table);
    let entries: Vec<(&String, &toml::Value)> = deps
        .into_iter()
        .flatten()
        .filter(|(key, value)| dependency_package(key, value) == "buffa")
        .collect();
    let [(key, value)] = entries.as_slice() else {
        if entries.is_empty() && !has_generated {
            return Ok(());
        }
        return Err(format!(
            "[workspace.dependencies] must declare `buffa` exactly once with version `{expected}` \
             (found {})",
            entries.len()
        ));
    };
    let version = match value {
        toml::Value::String(v) => Some(v.as_str()),
        toml::Value::Table(t) => t.get("version").and_then(toml::Value::as_str),
        _ => None,
    };
    if version != Some(expected.as_str()) {
        return Err(format!(
            "workspace dependency `{key}` (buffa) must pin version `{expected}` to match \
             protoc-gen-buffa {BUFFA_VERSION}, found {version:?}"
        ));
    }
    Ok(())
}

/// The crate a dependency entry resolves to: `package = "..."` if renamed, else its key.
fn dependency_package<'a>(key: &'a str, value: &'a toml::Value) -> &'a str {
    value
        .get("package")
        .and_then(toml::Value::as_str)
        .unwrap_or(key)
}

/// Paths specific to this machine that must never leak into generated code.
fn machine_paths(out: &Path) -> Vec<PathBuf> {
    let mut paths = vec![out.to_path_buf(), repo_root(), std::env::temp_dir()];
    for var in ["HOME", "USERPROFILE", "CARGO_HOME"] {
        if let Some(value) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            paths.push(PathBuf::from(value));
        }
    }
    paths
}

fn check_reproducible(path: &str, bytes: &[u8], machine_paths: &[PathBuf]) -> Result<()> {
    if bytes.contains(&b'\r') {
        return Err(format!("generated {path} contains CR line endings"));
    }
    let text = String::from_utf8_lossy(bytes);
    let haystack = text.to_ascii_lowercase();
    for machine in machine_paths {
        for variant in machine_path_variants(machine) {
            if haystack.contains(&variant) {
                return Err(format!(
                    "generated {path} embeds the machine path {}",
                    machine.display()
                ));
            }
        }
    }
    if let Some(found) = absolute_path_hint(&text) {
        return Err(format!(
            "generated {path} embeds an absolute path near `{found}`"
        ));
    }
    Ok(())
}

/// Lowercased spellings a machine path may take in generated text: verbatim-prefix
/// stripped, either separator, and backslashes escaped as in a Rust/JSON string literal.
fn machine_path_variants(machine: &Path) -> Vec<String> {
    let raw = machine.to_string_lossy().to_ascii_lowercase();
    let raw = raw
        .strip_prefix(r"\\?\unc\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
        .unwrap_or(raw);
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.len() < 2 {
        return Vec::new();
    }
    let forward = trimmed.replace('\\', "/");
    let back = trimmed.replace('/', "\\");
    let mut variants = vec![forward, back.replace('\\', r"\\"), back];
    variants.sort();
    variants.dedup();
    variants
}

/// Finds absolute-path shapes that no checked-in generated code should carry, independent
/// of the paths of this machine: any rooted Unix path (`/opt/build/x`), Unix home/temp
/// roots, Windows drive paths and UNC shares (`\\host\share`, `//host/share`, escaped or
/// not, verbatim `\\?\UNC\..` or `file://host/..`). Non-`file` URLs, relative paths and
/// `//` / `///` comments are not paths.
fn absolute_path_hint(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let unescaped = lower.replace(r"\\", r"\");
    [lower, unescaped]
        .iter()
        .map(|candidate| normalize_uris(&strip_verbatim(candidate)))
        .find_map(|candidate| path_shape(&candidate))
}

/// Rewrites Windows verbatim prefixes to the path they denote: `\\?\UNC\h\s` is the
/// share `\\h\s` and `\\?\C:\x` is `C:\x`. Expects lowercased text.
fn strip_verbatim(text: &str) -> String {
    text.replace(r"\\?\unc\", r"\\")
        .replace("//?/unc/", "//")
        .replace(r"\\?\", "")
        .replace("//?/", "")
}

/// Handles every `scheme://` token (scheme matched case-insensitively; expects lowercased
/// text): a `file` URI becomes the path it names (`file:///p` -> `/p`, `file://h/p` ->
/// `//h/p`) and any other URI is dropped whole, so its host and path are never mistaken
/// for a local path (`https://[::1]/opt/x`).
fn normalize_uris(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(colon) = rest.find("://") {
        let bytes = rest.as_bytes();
        let mut start = colon;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'+' | b'.' | b'-'))
        {
            start -= 1;
        }
        while start < colon && !bytes[start].is_ascii_alphabetic() {
            start += 1;
        }
        let scheme = &rest[start..colon];
        let after = &rest[colon + 3..];
        if scheme.len() < 2 {
            // Not a URI (or a `C://` drive spelling): keep it for the path checks.
            out.push_str(&rest[..colon + 3]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..start]);
        if scheme == "file" {
            if !after.starts_with('/') {
                out.push_str("//");
            }
            rest = after;
        } else {
            let end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | ')')
                })
                .unwrap_or(after.len());
            out.push(' ');
            rest = &after[end..];
        }
    }
    out.push_str(rest);
    out
}

/// Absolute-path shapes in normalized, lowercased text.
fn path_shape(lower: &str) -> Option<String> {
    const UNIX_ROOTS: &[&str] = &["/home/", "/users/", "/tmp/", "/var/folders/", "/private/"];
    for root in UNIX_ROOTS {
        for (at, _) in lower.match_indices(root) {
            let preceded_by_word = lower[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '.' || c == '/');
            if !preceded_by_word {
                return Some(lower[at..].chars().take(32).collect());
            }
        }
    }
    let bytes = lower.as_bytes();
    for at in 0..bytes.len().saturating_sub(2) {
        let drive = bytes[at];
        let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let sep = bytes[at + 2];
        let after = bytes.get(at + 3).copied().unwrap_or(b' ');
        if boundary
            && drive.is_ascii_lowercase()
            && bytes[at + 1] == b':'
            && (sep == b'\\' || sep == b'/')
            && after.is_ascii_graphic()
        {
            return Some(lower[at..].chars().take(32).collect());
        }
    }
    rooted_unix_path(lower).or_else(|| unc_path(lower))
}

fn is_path_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'~' | b'$' | b'+' | b'@')
}

/// Length of the path segment starting at `at` (0 when none).
fn segment_len(bytes: &[u8], at: usize) -> usize {
    bytes[at.min(bytes.len())..]
        .iter()
        .take_while(|c| is_path_char(**c))
        .count()
}

/// `/seg/seg` starting at a token boundary: not inside a word or relative path, and not
/// the `//` of a URL or comment.
fn rooted_unix_path(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for at in 0..bytes.len() {
        if bytes[at] != b'/' {
            continue;
        }
        let prev = at.checked_sub(1).map(|i| bytes[i]);
        if prev.is_some_and(|c| is_path_char(c) || matches!(c, b'/' | b'\\')) {
            continue;
        }
        let first = segment_len(bytes, at + 1);
        let sep = at + 1 + first;
        if first > 0 && bytes.get(sep) == Some(&b'/') && segment_len(bytes, sep + 1) > 0 {
            return Some(text[at..].chars().take(32).collect());
        }
    }
    None
}

/// `\\host\share` or `//host/share` (URIs already normalized away).
fn unc_path(text: &str) -> Option<String> {
    let slashed = text.replace('\\', "/");
    let bytes = slashed.as_bytes();
    for (at, _) in slashed.match_indices("//") {
        let prev = at.checked_sub(1).map(|i| bytes[i]);
        if prev.is_some_and(|c| is_path_char(c) || matches!(c, b'/' | b':')) {
            continue;
        }
        let host = segment_len(bytes, at + 2);
        let sep = at + 2 + host;
        if host > 0 && bytes.get(sep) == Some(&b'/') && segment_len(bytes, sep + 1) > 0 {
            return Some(slashed[at..].chars().take(32).collect());
        }
    }
    None
}

fn has_proto_sources(dir: &Path) -> Result<bool> {
    Ok(read_tree(dir)?.keys().any(|p| p.ends_with(".proto")))
}

/// One difference between a freshly generated tree and the checked-in tree.
#[derive(Debug, PartialEq, Eq)]
enum TreeDiff {
    Missing(String),
    Extra(String),
    Changed(String),
}

impl std::fmt::Display for TreeDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeDiff::Missing(p) => write!(f, "missing {p}"),
            TreeDiff::Extra(p) => write!(f, "extra   {p}"),
            TreeDiff::Changed(p) => write!(f, "changed {p}"),
        }
    }
}

fn diff_trees(fresh: &Path, checked_in: &Path) -> Result<Vec<TreeDiff>> {
    let fresh = read_tree(fresh)?;
    let checked_in = read_tree(checked_in)?;
    let mut diffs = Vec::new();
    for (path, bytes) in &fresh {
        match checked_in.get(path) {
            None => diffs.push(TreeDiff::Missing(path.clone())),
            Some(current) if current != bytes => diffs.push(TreeDiff::Changed(path.clone())),
            Some(_) => {}
        }
    }
    for path in checked_in.keys().filter(|p| !fresh.contains_key(*p)) {
        diffs.push(TreeDiff::Extra(path.clone()));
    }
    Ok(diffs)
}

/// Every file under `root` keyed by its `/`-separated relative path; empty if absent.
fn read_tree(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
        for entry in fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))? {
            let path = entry.map_err(io_err)?.path();
            // Never follow links: a symlink or special file would make the tree depend on
            // the machine it was checked out on.
            let kind = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?
                .file_type();
            if kind.is_dir() {
                walk(root, &path, out)?;
            } else if !kind.is_file() {
                return Err(format!(
                    "{} is not a regular file or directory (symlinks are not allowed)",
                    path.display()
                ));
            } else {
                let rel = path.strip_prefix(root).expect("walked under root");
                let key = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
                out.insert(key, bytes);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    let root_kind = match fs::symlink_metadata(root) {
        Ok(meta) => Some(meta.file_type()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("stat {}: {e}", root.display())),
    };
    if root_kind.is_some_and(|k| !k.is_dir()) {
        return Err(format!("{} must be a real directory", root.display()));
    }
    if root_kind.is_some() {
        walk(root, root, &mut out)?;
    }
    Ok(out)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    for (rel, bytes) in read_tree(from)? {
        let dest = to.join(&rel);
        fs::create_dir_all(dest.parent().expect("file has a parent")).map_err(io_err)?;
        fs::write(&dest, bytes).map_err(|e| format!("write {}: {e}", dest.display()))?;
    }
    Ok(())
}

fn io_err(e: std::io::Error) -> String {
    e.to_string()
}

/// Pinned tools cached under `<repo>/target/protocol-tools/`.
struct Tools {
    buf: PathBuf,
    plugin_dir: PathBuf,
}

impl Tools {
    fn ensure() -> Result<Self> {
        let cache = repo_root().join("target/protocol-tools");
        Ok(Self {
            buf: ensure_buf(&cache)?,
            plugin_dir: ensure_plugin(&cache)?,
        })
    }

    /// The pinned `buf` in `crates/protocol` with the pinned plugin first on `PATH`.
    fn buf_command(&self, args: &[&str]) -> Result<Command> {
        let mut paths = vec![self.plugin_dir.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path: OsString = std::env::join_paths(paths).map_err(|e| e.to_string())?;
        let mut cmd = Command::new(&self.buf);
        cmd.args(args)
            .current_dir(protocol_crate())
            .env("PATH", path)
            .env(
                "BUF_CACHE_DIR",
                repo_root().join("target/protocol-tools/buf-cache"),
            );
        Ok(cmd)
    }

    fn buf(&self, args: &[&str]) -> Result<()> {
        run(&mut self.buf_command(args)?)
    }

    /// Runs `buf` capturing its output; failing to start it is an error.
    fn buf_output(&self, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = self.buf_command(args)?;
        cmd.output()
            .map_err(|e| format!("failed to start {:?}: {e}", cmd.get_program()))
    }
}

fn buf_asset(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    BUF_ASSETS
        .iter()
        .find(|(o, a, _, _)| *o == os && *a == arch)
        .map(|(_, _, name, sha)| (*name, *sha))
}

fn ensure_buf(cache: &Path) -> Result<PathBuf> {
    let (asset, sha) =
        buf_asset(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
            format!(
                "no pinned buf {BUF_VERSION} build for {}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })?;
    let dir = cache.join(format!("buf-{BUF_VERSION}"));
    let exe = dir.join(if cfg!(windows) { "buf.exe" } else { "buf" });
    if exe.exists() && sha256_hex(&fs::read(&exe).map_err(io_err)?) == sha {
        return Ok(exe);
    }
    fs::create_dir_all(&dir).map_err(io_err)?;
    let partial = dir.join(format!("{asset}.partial"));
    let url = format!("https://github.com/bufbuild/buf/releases/download/v{BUF_VERSION}/{asset}");
    eprintln!("downloading {url}");
    run(Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&partial)
        .arg(&url))?;
    let actual = sha256_hex(&fs::read(&partial).map_err(io_err)?);
    if actual != sha {
        let _ = fs::remove_file(&partial);
        return Err(format!(
            "{asset}: sha256 {actual} does not match pinned {sha}"
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o755)).map_err(io_err)?;
    }
    fs::rename(&partial, &exe).map_err(io_err)?;
    Ok(exe)
}

/// Installs `protoc-gen-buffa` with its published lockfile and returns its `bin` dir.
fn ensure_plugin(cache: &Path) -> Result<PathBuf> {
    let root = cache.join(format!("protoc-gen-buffa-{BUFFA_VERSION}"));
    let bin = root.join("bin");
    let exe = bin.join(if cfg!(windows) {
        "protoc-gen-buffa.exe"
    } else {
        "protoc-gen-buffa"
    });
    let installed = Command::new(&exe)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if installed.as_deref() == Some(&format!("protoc-gen-buffa {BUFFA_VERSION}")) {
        return Ok(bin);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    run(Command::new(cargo)
        .args([
            "install",
            "protoc-gen-buffa",
            "--locked",
            "--force",
            "--version",
        ])
        .arg(format!("={BUFFA_VERSION}"))
        .arg("--root")
        .arg(&root))?;
    Ok(bin)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .map_err(|e| format!("failed to start {:?}: {e}", cmd.get_program()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{:?} exited with {status}", cmd.get_program()))
    }
}

/// A temporary directory removed on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "tmate-protocol-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).map_err(io_err)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn tree_diff_reports_missing_extra_and_changed_files() {
        let fresh = ScratchDir::new("test-fresh").unwrap();
        let checked_in = ScratchDir::new("test-checked-in").unwrap();
        write(fresh.path(), "l1/a.rs", "a");
        write(fresh.path(), "l1/b.rs", "b");
        write(fresh.path(), "l2/c.rs", "c");
        write(checked_in.path(), "l1/a.rs", "a");
        write(checked_in.path(), "l1/b.rs", "B");
        write(checked_in.path(), "l3/stale.rs", "s");

        let diffs = diff_trees(fresh.path(), checked_in.path()).unwrap();
        assert_eq!(
            diffs,
            vec![
                TreeDiff::Changed("l1/b.rs".into()),
                TreeDiff::Missing("l2/c.rs".into()),
                TreeDiff::Extra("l3/stale.rs".into()),
            ]
        );
        assert!(diff_trees(fresh.path(), fresh.path()).unwrap().is_empty());
    }

    #[test]
    fn absent_trees_are_empty_and_equal() {
        let scratch = ScratchDir::new("test-absent").unwrap();
        let none = scratch.path().join("none");
        assert!(diff_trees(&none, &none).unwrap().is_empty());
        write(scratch.path(), "some/x.rs", "x");
        assert_eq!(
            diff_trees(&none, &scratch.path().join("some")).unwrap(),
            vec![TreeDiff::Extra("x.rs".into())]
        );
    }

    #[test]
    fn runtime_pin_must_match_the_plugin_version() {
        let pinned = format!("={BUFFA_VERSION}");
        let ok = [
            format!(
                "[workspace.dependencies]\nbuffa = {{ version = \"{pinned}\", default-features = false }}\n"
            ),
            format!("[workspace.dependencies]\nbuffa = \"{pinned}\"\n"),
            format!(
                "[workspace.dependencies]\npb = {{ package = \"buffa\", version = \"{pinned}\" }}\n"
            ),
            format!("[workspace.dependencies.buffa]\nversion = \"{pinned}\"\n"),
        ];
        for manifest in &ok {
            assert!(check_runtime_pin(manifest, true).is_ok(), "{manifest}");
        }
        let bad = [
            // Only a comment carries the pin; Cargo resolves `0.10`.
            format!(
                "[workspace.dependencies]\n# buffa = {{ version = \"{pinned}\" }}\nbuffa = \"0.10\"\n"
            ),
            format!(
                "[workspace.dependencies]\nbuffa = {{ version = \"0.10\", features = [\"{pinned}\"] }}\n"
            ),
            "[workspace.dependencies]\nbuffa = { version = \"=0.9.2\" }\n".to_string(),
            "[workspace.dependencies]\npb = { package = \"buffa\", version = \"0.10\" }\n"
                .to_string(),
            format!(
                "[workspace.dependencies]\nbuffa = \"{pinned}\"\npb = {{ package = \"buffa\", version = \"0.9\" }}\n"
            ),
            "[workspace.dependencies]\nbuffa = { git = \"https://example.com/buffa\" }\n"
                .to_string(),
        ];
        for manifest in &bad {
            for has_generated in [false, true] {
                assert!(
                    check_runtime_pin(manifest, has_generated).is_err(),
                    "{manifest}"
                );
            }
        }
        // Outside [workspace.dependencies] the pin does not count.
        let elsewhere = format!("[dependencies]\nbuffa = \"{pinned}\"\n");
        assert!(check_runtime_pin(&elsewhere, false).is_ok());
        assert!(check_runtime_pin(&elsewhere, true).is_err());
        assert!(check_runtime_pin("[workspace.dependencies]\n", false).is_ok());
        assert!(check_runtime_pin("[workspace.dependencies]\n", true).is_err());
        assert!(check_runtime_pin("not = [toml", false).is_err());
    }

    #[test]
    fn generated_output_must_not_carry_cr_or_machine_paths() {
        let unix = [PathBuf::from("/srv/build/tmate-protocol-check-1")];
        assert!(check_reproducible("a.rs", b"pub struct A;\n", &unix).is_ok());
        assert!(check_reproducible("a.rs", b"pub struct A;\r\n", &unix).is_err());
        assert!(
            check_reproducible(
                "a.rs",
                b"// from /srv/build/tmate-protocol-check-1/x\n",
                &unix
            )
            .is_err()
        );

        let windows = [PathBuf::from(r"\\?\C:\Users\dev\teammate")];
        for leaked in [
            r"// C:\Users\dev\teammate\proto",
            r#"const P: &str = "C:\\Users\\dev\\teammate\\proto";"#,
            "// c:/users/dev/teammate/proto",
            r"// \\?\C:\Users\dev\teammate",
        ] {
            assert!(
                check_reproducible("a.rs", leaked.as_bytes(), &windows).is_err(),
                "{leaked}"
            );
        }
        // Windows paths compare case-insensitively; a UNC share has no drive letter for
        // the shape scan to catch.
        let unc = [PathBuf::from(r"\\?\UNC\Build01\Share\Repo")];
        assert!(check_reproducible("a.rs", br"// \\build01\share\repo\x", &unc).is_err());
        assert!(check_reproducible("a.rs", b"// //BUILD01/share/repo/x", &unc).is_err());
        assert_eq!(
            machine_path_variants(Path::new(r"\\?\UNC\srv\share\repo\")),
            [
                r"//srv/share/repo",
                r"\\\\srv\\share\\repo",
                r"\\srv\share\repo"
            ]
        );
        assert!(machine_path_variants(Path::new("/")).is_empty());
    }

    #[test]
    fn generated_output_must_not_carry_any_absolute_path_shape() {
        let none: [PathBuf; 0] = [];
        for leaked in [
            "// /home/ci/work/envelope.proto",
            "// see /Users/dev/x",
            "// /tmp/tmate-protocol-generate-1/x",
            r"// D:\a\teammate\x",
            r#""d:\\a\\x""#,
            "// E:/build/x",
            "// source: /opt/build/envelope.proto",
            r#"const P: &str = "/srv/ci/x";"#,
            "(/var/lib/x)",
            "// file:///opt/build/envelope.proto",
            "// file:/opt/build/envelope.proto",
            r"// \\Build02\OtherShare\envelope.proto",
            r#""\\\\Build02\\OtherShare\\envelope.proto""#,
            "// //Build02/OtherShare/envelope.proto",
            "//Build02/OtherShare/envelope.proto",
            r"// \\?\UNC\Build02\Share\x",
            r#""\\\\?\\UNC\\Build02\\Share\\x""#,
            r"// \\?\C:\build\x",
            "// //?/UNC/Build02/Share/x",
            "// file://Build02/Share/x",
            "// FILE:///opt/build/x",
            "// C://build/x",
            "// File://localhost/opt/x",
            "// see https://buf.build/docs then /opt/build/x",
        ] {
            assert!(
                check_reproducible("a.rs", leaked.as_bytes(), &none).is_err(),
                "{leaked}"
            );
        }
        for clean in [
            "::buffa::alloc::string::String",
            "// https://buf.build/docs and file:///x",
            "// api/users/list and teammate/l1/v1/envelope.proto",
            "match x { a::B => {} }",
            "/// Field 1: `message_id`",
            "// https://example.com/opt/build/envelope.proto",
            "// see ./opt/build/x and ../a/b and teammate/l1/v1/envelope.proto",
            "//! Generated by buffa",
            "//// banner",
            "let q = a / b / c;",
            "// usage: cmd /help, `/x` or file:///x",
            "// L1/L2/L3 and server/wN/tN/pN",
            r#"const NL: &str = "\\n\\t";"#,
            "// https://[::1]/opt/build/x",
            "// HTTPS://Example.com/opt/build/x",
            "// git+ssh://host/opt/build/x and s3://bucket/opt/build/x",
            "<http://a/b/c>",
            "// Https://[::1]:8080/tmp/x/y",
        ] {
            assert!(
                check_reproducible("a.rs", clean.as_bytes(), &none).is_ok(),
                "{clean}"
            );
        }
    }

    #[test]
    fn path_hints_name_the_normalized_path() {
        for (text, hint) in [
            (r"// \\?\UNC\Build02\Share\x", "//build02/share/x"),
            (r#""\\\\?\\UNC\\Build02\\Share\\x""#, "//build02/share/x"),
            (r"// \\?\C:\build\x", r"c:\build\x"),
            ("// file://Build02/Share/x", "//build02/share/x"),
            ("// FILE:///opt/build/x", "/opt/build/x"),
            ("// https://[::1]/a then /opt/build/x", "/opt/build/x"),
        ] {
            let found = absolute_path_hint(text).unwrap_or_default();
            assert!(found.starts_with(hint), "{text}: {found}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn trees_reject_symlinks_instead_of_following_them() {
        let scratch = ScratchDir::new("test-symlink").unwrap();
        write(scratch.path(), "real/a.rs", "a");
        let tree = scratch.path().join("tree");
        fs::create_dir_all(&tree).unwrap();
        std::os::unix::fs::symlink(scratch.path().join("real/a.rs"), tree.join("a.rs")).unwrap();
        assert!(
            read_tree(&tree)
                .unwrap_err()
                .contains("symlinks are not allowed")
        );

        fs::remove_file(tree.join("a.rs")).unwrap();
        std::os::unix::fs::symlink(scratch.path().join("real"), tree.join("dir")).unwrap();
        assert!(
            read_tree(&tree).is_err(),
            "directory symlinks are not followed"
        );

        let linked_root = scratch.path().join("linked-root");
        std::os::unix::fs::symlink(scratch.path().join("real"), &linked_root).unwrap();
        assert!(
            read_tree(&linked_root)
                .unwrap_err()
                .contains("real directory")
        );
        assert!(
            read_tree(&scratch.path().join("real"))
                .unwrap()
                .contains_key("a.rs")
        );
    }

    #[test]
    fn image_layer_check_follows_transitive_descriptor_imports() {
        let image = r#"{"file":[
            {"name":"teammate/l1/v1/e.proto","package":"teammate.l1.v1"},
            {"name":"common/x.proto","dependency":["teammate/l1/v1/e.proto"]},
            {"name":"teammate/l2/v1/e.proto","dependency":["common/x.proto"]},
            {"name":"teammate/l3/v1/e.proto","dependency":["common/x.proto", "teammate/l3/v1/f.proto"]},
            {"name":"teammate/l3/v1/f.proto"}
        ]}"#;
        assert_eq!(
            layer_violations(image).unwrap(),
            [
                "teammate/l2/v1/e.proto reaches teammate/l1/v1/e.proto",
                "teammate/l3/v1/e.proto reaches teammate/l1/v1/e.proto",
            ]
        );
        assert!(
            layer_violations(r#"{"file":[{"name":"teammate/l2/v1/e.proto"}]}"#)
                .unwrap()
                .is_empty()
        );
        assert!(layer_violations("{}").is_err());
        assert_eq!(schema_layer("teammate/l2/v1/e.proto"), Some("l2"));
        assert_eq!(schema_layer("google/protobuf/any.proto"), None);
    }

    #[test]
    fn every_baseline_rewrite_needs_its_own_approver() {
        let log = "aaa\x1flead\n\x1e\nbbb\x1f\x1e\nccc\x1flead\nuser\n\x1e\n";
        let commits = parse_baseline_commits(log);
        assert_eq!(
            commits,
            vec![
                ("aaa".to_owned(), vec!["lead".to_owned()]),
                ("bbb".to_owned(), vec![]),
                ("ccc".to_owned(), vec!["lead".to_owned(), "user".to_owned()]),
            ]
        );
        // A trailer on another commit never approves the unapproved rewrite `bbb`.
        let err = approve_baseline_commits(&commits).unwrap_err();
        assert!(err.contains("bbb") && !err.contains("aaa"), "{err}");
        let approved = [commits[0].clone(), commits[2].clone()];
        assert_eq!(
            approve_baseline_commits(&approved).unwrap(),
            vec!["lead".to_owned(), "user".to_owned()]
        );
        assert!(approve_baseline_commits(&[]).unwrap().is_empty());
        assert_eq!(accepted_break(&[]), None);
        assert_eq!(
            accepted_break(&["lead".to_owned()]),
            Some("lead".to_owned())
        );
    }

    #[test]
    fn only_structured_rule_violations_can_be_accepted() {
        let diag = r#"{"path":"proto/teammate/l1/v1/envelope.proto","start_line":13,"start_column":1,"end_line":23,"end_column":2,"type":"FIELD_NO_DELETE_UNLESS_NUMBER_RESERVED","message":"Previously present field \"9\" was deleted."}"#;
        assert_eq!(
            classify_breaking(Some(0), "", "").unwrap(),
            BreakingOutcome::Passed
        );
        assert_eq!(
            classify_breaking(Some(100), &format!("{diag}\n{diag}\n"), "").unwrap(),
            BreakingOutcome::Violations(vec![
                "FIELD_NO_DELETE_UNLESS_NUMBER_RESERVED proto/teammate/l1/v1/envelope.proto:13: \
                 Previously present field \"9\" was deleted."
                    .to_owned();
                2
            ])
        );
        // Real Buf failures (bad trusted image, missing input, crash) fail hard.
        for (code, stdout, stderr) in [
            (Some(1), "", "Failure: image contains no files"),
            (
                Some(1),
                "",
                "Failure: open /tmp/x.json: no such file or directory",
            ),
            (
                Some(1),
                diag,
                "Failure: json unmarshal: proto: syntax error",
            ),
            (None, "", "killed by signal"),
            (Some(2), diag, ""),
            (Some(0), diag, ""),
            (Some(100), "", "Failure: something else"),
            (Some(100), "Failure: not json", ""),
            (Some(100), &format!("{diag}\nFailure: mixed"), ""),
            (Some(100), r#"{"path":"a.proto","message":"m"}"#, ""),
            (
                Some(100),
                r#"{"path":"a.proto","type":"","message":"m"}"#,
                "",
            ),
            (
                Some(100),
                r#"{"path":"a.proto","type":"failure: io","message":"m"}"#,
                "",
            ),
            (
                Some(100),
                r#"{"path":"","type":"FIELD_NO_DELETE","message":"m"}"#,
                "",
            ),
            (Some(100), r#"["FIELD_NO_DELETE"]"#, ""),
        ] {
            let err = classify_breaking(code, stdout, stderr).unwrap_err();
            assert!(err.contains(BASELINE_ACCEPTED_TRAILER), "{err}");
        }
    }

    #[test]
    fn baseline_must_equal_the_fresh_image() {
        let fresh =
            r#"{"file":[{"name":"teammate/l1/v1/a.proto"},{"name":"teammate/l1/v1/b.proto"}]}"#;
        let reformatted = "{\n  \"file\": [\n {\"name\": \"teammate/l1/v1/a.proto\"},\n {\"name\": \"teammate/l1/v1/b.proto\"}\n ]\n}\n";
        assert!(baseline_matches(reformatted, fresh).unwrap());
        let shrunk = r#"{"file":[{"name":"teammate/l1/v1/a.proto"}]}"#;
        assert!(!baseline_matches(shrunk, fresh).unwrap());
        assert!(!baseline_matches("{}", fresh).unwrap());
        assert!(baseline_matches("not json", fresh).is_err());
    }

    #[test]
    fn every_supported_host_has_a_pinned_buf_checksum() {
        for (os, arch) in [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
            ("windows", "x86_64"),
            ("windows", "aarch64"),
        ] {
            let (asset, sha) = buf_asset(os, arch).unwrap();
            assert!(asset.starts_with("buf-"), "{asset}");
            assert_eq!(sha.len(), 64, "{asset}");
            assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()), "{asset}");
        }
        assert!(buf_asset("freebsd", "x86_64").is_none());
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
