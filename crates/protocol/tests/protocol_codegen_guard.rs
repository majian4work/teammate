//! Ordinary builds compile checked-in generated Rust and never run Protobuf code
//! generation (`docs/design/EPOCH2.md` §5 "Native builds").

use std::fs;
use std::path::{Path, PathBuf};

const CODEGEN_CRATES: &[&str] = &[
    "buffa-build",
    "buffa-codegen",
    "protoc-gen-buffa",
    "prost-build",
    "protobuf-codegen",
    "protoc-bin-vendored",
    "tonic-build",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn files_named(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                files_named(&path, name, out);
            }
        } else if path.file_name().is_some_and(|n| n == name) {
            out.push(path);
        }
    }
}

fn workspace_files(name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in ["crates", "apps"] {
        files_named(&repo_root().join(dir), name, &mut out);
    }
    assert!(!out.is_empty(), "no {name} found under crates/ or apps/");
    out
}

const DEPENDENCY_SECTIONS: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

/// Every dependency table Cargo reads from a manifest, labelled by section:
/// `[dependencies]`-style tables, their `[target.'cfg(..)'.*]` variants and
/// `[workspace.dependencies]`.
fn dependency_tables(manifest: &toml::Table) -> Vec<(String, &toml::Table)> {
    let mut candidates: Vec<(String, Option<&toml::Value>)> = DEPENDENCY_SECTIONS
        .iter()
        .map(|section| (section.to_string(), manifest.get(*section)))
        .collect();
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (cfg, target) in targets {
            for section in DEPENDENCY_SECTIONS {
                candidates.push((format!("target.{cfg}.{section}"), target.get(*section)));
            }
        }
    }
    candidates.push((
        "workspace.dependencies".into(),
        manifest
            .get("workspace")
            .and_then(|w| w.get("dependencies")),
    ));
    candidates
        .into_iter()
        .filter_map(|(label, value)| Some((label, value?.as_table()?)))
        .collect()
}

/// Violations in one manifest, judged by the crate Cargo resolves (`package = ".."` when
/// renamed), never by comments or key spelling:
/// - no Protobuf code generator in any dependency table;
/// - member crates take the Buffa runtime from the workspace, and the workspace pins it
///   exactly (`=x.y.z`) so it always matches the generator plugin.
fn manifest_violations(text: &str) -> Vec<String> {
    let manifest: toml::Table = match text.parse() {
        Ok(manifest) => manifest,
        Err(err) => return vec![format!("unparsable manifest: {err}")],
    };
    let mut violations = Vec::new();
    for (section, table) in dependency_tables(&manifest) {
        for (key, value) in table {
            let package = value
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(key);
            if CODEGEN_CRATES.contains(&package) {
                violations.push(format!("[{section}] {key} -> {package}"));
            }
            if package != "buffa" {
                continue;
            }
            let version = value
                .as_str()
                .or_else(|| value.get("version").and_then(toml::Value::as_str));
            let inherited = value.get("workspace").and_then(toml::Value::as_bool) == Some(true);
            let ok = if section == "workspace.dependencies" {
                version.is_some_and(|v| v.starts_with('=') && !v.contains(','))
            } else {
                inherited
            };
            if !ok {
                violations.push(format!(
                    "[{section}] {key} -> buffa must be {}",
                    if section == "workspace.dependencies" {
                        "an exact `=x.y.z` pin"
                    } else {
                        "`workspace = true`"
                    }
                ));
            }
        }
    }
    violations
}

#[test]
fn workspace_crates_never_depend_on_protobuf_codegen() {
    let mut manifests = workspace_files("Cargo.toml");
    manifests.push(repo_root().join("Cargo.toml"));
    for manifest in manifests {
        let violations = manifest_violations(&fs::read_to_string(&manifest).unwrap());
        assert!(
            violations.is_empty(),
            "{}: {violations:?}; generate with `cargo xtask protocol generate` instead",
            manifest.display()
        );
    }
}

#[test]
fn manifest_guard_judges_resolved_packages_not_text() {
    let caught = [
        "[build-dependencies]\nprost-build = \"0.13\"\n",
        "[dependencies]\npb = { package = \"prost-build\", version = \"0.13\" }\n",
        "[target.'cfg(windows)'.build-dependencies]\nbuffa-build = \"0.10\"\n",
        "[build-dependencies.protoc-bin-vendored]\nversion = \"3\"\n",
        "[workspace.dependencies]\ngen = { package = \"buffa-codegen\", version = \"=0.10.0\" }\n",
        "[dependencies]\nbuffa = \"0.10\"\n",
        "[dependencies]\nrt = { package = \"buffa\", version = \"=0.10.0\" }\n",
        "[workspace.dependencies]\nbuffa = \"0.10\"\n",
        "[workspace.dependencies]\nbuffa = { version = \">=0.10.0, <0.11\" }\n",
        "[workspace.dependencies]\nrt = { package = \"buffa\", git = \"https://example.com/buffa\" }\n",
        "[dependencies\n",
    ];
    for fixture in caught {
        for text in [fixture.to_string(), fixture.replace('\n', "\r\n")] {
            assert!(!manifest_violations(&text).is_empty(), "{text:?}");
        }
    }
    let clean = [
        "[dependencies]\n# prost-build = \"0.13\"\nserde = \"1\"\n",
        "[dependencies]\nbuffa.workspace = true\n",
        "[dependencies]\nrt = { package = \"buffa\", workspace = true }\n",
        "[workspace.dependencies]\nbuffa = { version = \"=0.10.0\", default-features = false }\n",
        "[package]\ndescription = \"not prost-build = 1\"\n",
    ];
    for fixture in clean {
        for text in [fixture.to_string(), fixture.replace('\n', "\r\n")] {
            assert_eq!(manifest_violations(&text), Vec::<String>::new(), "{text:?}");
        }
    }
}

#[test]
fn build_scripts_never_generate_protobuf_code() {
    for script in workspace_files("build.rs") {
        let text = fs::read_to_string(&script).unwrap();
        for needle in ["buffa_build", "protoc", "buf generate", "\"buf\""] {
            assert!(
                !text.contains(needle),
                "{} references {needle}; build scripts must not run Protobuf codegen",
                script.display()
            );
        }
    }
}

/// The driver is a standalone Cargo workspace excluded from, and never a member of, the
/// root one. Parsed as TOML so CRLF checkouts and comments cannot fool it.
fn driver_isolation_violations(root: &str, driver: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let (Ok(root), Ok(driver)) = (root.parse::<toml::Table>(), driver.parse::<toml::Table>())
    else {
        return vec!["unparsable manifest".into()];
    };
    let strings = |key: &str| -> Vec<String> {
        root.get("workspace")
            .and_then(|w| w.get(key))
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    if !strings("exclude")
        .iter()
        .any(|e| e == "tools/protocol-codegen")
    {
        violations.push("root workspace must exclude tools/protocol-codegen".into());
    }
    if strings("members").iter().any(|m| m.starts_with("tools/")) {
        violations.push("tools/ must not be a root workspace member".into());
    }
    if !driver.get("workspace").is_some_and(toml::Value::is_table) {
        violations.push("driver must declare its own [workspace]".into());
    }
    violations
}

#[test]
fn generator_driver_stays_outside_the_workspace_and_output_is_marked_generated() {
    let root = fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    let driver = fs::read_to_string(repo_root().join("tools/protocol-codegen/Cargo.toml")).unwrap();
    for (root, driver) in [
        (root.clone(), driver.clone()),
        (root.replace('\n', "\r\n"), driver.replace('\n', "\r\n")),
    ] {
        let violations = driver_isolation_violations(&root, &driver);
        assert!(violations.is_empty(), "{violations:?}");
    }

    let attrs = fs::read_to_string(repo_root().join(".gitattributes")).unwrap();
    assert!(
        attrs.lines().map(str::trim_end).any(|l| {
            l.starts_with("crates/protocol/src/generated/** ")
                && l.contains("linguist-generated=true")
                && l.contains("eol=lf")
        }),
        ".gitattributes must mark crates/protocol/src/generated as generated LF text"
    );
}

#[test]
fn driver_isolation_guard_rejects_comment_tricks_and_members() {
    let root = "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"tools/protocol-codegen\"]\n";
    let driver = "[package]\nname = \"x\"\n\n[workspace]\n";
    assert!(driver_isolation_violations(root, driver).is_empty());
    assert!(
        !driver_isolation_violations(root, "[package]\nname = \"x\"\n# [workspace]\n").is_empty()
    );
    assert!(
        !driver_isolation_violations(
            "[workspace]\nmembers = [\"tools/protocol-codegen\"]\n# exclude = [\"tools/protocol-codegen\"]\n",
            driver
        )
        .is_empty()
    );
}
