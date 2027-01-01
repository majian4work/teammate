//! Tiered agent skills bundled into Teammate binaries and materialized per launch
//! (`docs/design/SKILLS_DISTRIBUTION.md`).
//!
//! - **Tier 1 (`Collaboration`)**: how any agent works with Teammate (MCP tools, Team Chat,
//!   addressing). Injected into every managed agent pane.
//! - **Tier 2 (`SelfImprove`)**: Teammate self-improvement workflow. Injected only into panes of a
//!   Self-Evolve workspace.
//! - **Tier 3 (repo-only)**: Teammate contributor workflows. Never embedded; they live only in the
//!   source repository's `.agents/skills/`.
//!
//! The single source of truth for skill content is `.agents/skills/<name>/SKILL.md`; Tier 1/2
//! files are embedded at compile time, so installs carry them without a separate skills folder.

use crate::safe_dir::SafeDir;
use serde_json::json;
use std::path::PathBuf;

/// Distribution tier of a bundled skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillTier {
    /// Tier 1: injected into every managed agent pane.
    Collaboration,
    /// Tier 2: injected only into Self-Evolve (self-improve) panes.
    SelfImprove,
}

/// Which bundled skills a pane launch receives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SkillScope {
    /// Ordinary work pane: Tier 1 only.
    #[default]
    Standard,
    /// Pane inside a Self-Evolve workspace: Tier 1 + Tier 2.
    SelfImprove,
}

impl SkillScope {
    fn includes(self, tier: SkillTier) -> bool {
        match tier {
            SkillTier::Collaboration => true,
            SkillTier::SelfImprove => self == SkillScope::SelfImprove,
        }
    }
}

/// A skill embedded in Teammate binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundledSkill {
    /// Directory name under `.agents/skills/` and the `name` in its frontmatter.
    pub name: &'static str,
    pub tier: SkillTier,
    /// Full `SKILL.md` content.
    pub content: &'static str,
}

/// Tier 1 + Tier 2 skills shipped with every install.
pub const BUNDLED_SKILLS: &[BundledSkill] = &[
    BundledSkill {
        name: "teammate",
        tier: SkillTier::Collaboration,
        content: include_str!("../../../.agents/skills/teammate/SKILL.md"),
    },
    BundledSkill {
        name: "self-evolve",
        tier: SkillTier::SelfImprove,
        content: include_str!("../../../.agents/skills/self-evolve/SKILL.md"),
    },
    BundledSkill {
        name: "ui-craft",
        tier: SkillTier::SelfImprove,
        content: include_str!("../../../.agents/skills/ui-craft/SKILL.md"),
    },
];

/// Tier 3 skills: Teammate contributor workflows that must never be embedded or distributed.
pub const REPO_ONLY_SKILLS: &[&str] = &["dev-team", "product-audit", "stability-audit"];

/// Directory name of the per-pane skills-only plugin under `<state_dir>`.
pub const SKILLS_PLUGIN_DIR: &str = "skills-plugin";

/// Bundled skills a launch with `scope` receives, in catalog order.
pub fn skills_for_scope(scope: SkillScope) -> impl Iterator<Item = &'static BundledSkill> {
    BUNDLED_SKILLS
        .iter()
        .filter(move |s| scope.includes(s.tier))
}

/// Write `<parent>/<name>/<skill>/SKILL.md` for every skill in `scope`. `<parent>/<name>` is
/// replaced wholesale so a pane relaunched with a narrower scope never keeps stale Tier 2
/// skills. All writes go through [`SafeDir`]: a planted symlink / junction is refused, never
/// followed, so nothing is ever written, replaced, or deleted outside the pane directory.
pub(crate) fn materialize_skills(
    parent: &SafeDir,
    name: &str,
    scope: SkillScope,
) -> std::io::Result<Vec<PathBuf>> {
    parent.remove_entry(name)?;
    // Everything below is created fresh, so a link raced in after the wipe fails the launch
    // instead of being followed.
    let root = parent.create_fresh_child(name)?;
    let mut written = Vec::new();
    for skill in skills_for_scope(scope) {
        let dir = root.create_fresh_child(skill.name)?;
        written.push(dir.write_new_file("SKILL.md", skill.content.as_bytes())?);
    }
    Ok(written)
}

/// Materialize the skills-only agent plugin `<pane>/skills-plugin/` (`.claude-plugin/plugin.json`
/// and `skills/`) for agents that load skills via `--plugin-dir` but must not pick up
/// Copilot's command hooks.
pub(crate) fn materialize_skills_plugin_dir(
    pane: &SafeDir,
    scope: SkillScope,
) -> std::io::Result<Vec<PathBuf>> {
    let plugin = pane.open_child(SKILLS_PLUGIN_DIR)?;
    let manifest = json!({
        "name": "teammate",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Teammate bundled agent skills"
    });
    let mut written = vec![
        plugin
            .open_child(".claude-plugin")?
            .replace_file("plugin.json", &serde_json::to_vec_pretty(&manifest)?)?,
    ];
    written.extend(materialize_skills(&plugin, "skills", scope)?);
    Ok(written)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe_dir::open_pane_dir;
    use std::collections::BTreeSet;
    use std::path::Path;
    use tempfile::tempdir;

    fn repo_skills_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.agents/skills")
    }

    fn frontmatter_name(content: &str) -> Option<&str> {
        let body = content.trim_start_matches('\u{feff}').strip_prefix("---")?;
        let (front, _) = body.split_once("\n---")?;
        front
            .lines()
            .find_map(|l| l.trim().strip_prefix("name:"))
            .map(|v| v.trim().trim_matches('"'))
    }

    #[test]
    fn every_repo_skill_is_classified_exactly_once() {
        let on_disk: BTreeSet<String> = std::fs::read_dir(repo_skills_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("SKILL.md").is_file())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        let bundled: Vec<&str> = BUNDLED_SKILLS.iter().map(|s| s.name).collect();
        let mut classified: Vec<&str> = bundled.clone();
        classified.extend(REPO_ONLY_SKILLS);
        let unique: BTreeSet<String> = classified.iter().map(|s| s.to_string()).collect();
        assert_eq!(unique.len(), classified.len(), "skill classified twice");
        assert_eq!(
            unique, on_disk,
            "every .agents/skills/<name> must be listed in BUNDLED_SKILLS or REPO_ONLY_SKILLS"
        );
    }

    #[test]
    fn bundled_content_matches_source_and_frontmatter() {
        for skill in BUNDLED_SKILLS {
            let source =
                std::fs::read_to_string(repo_skills_dir().join(skill.name).join("SKILL.md"))
                    .unwrap();
            assert_eq!(skill.content, source, "{} embeds stale content", skill.name);
            assert_eq!(frontmatter_name(skill.content), Some(skill.name));
        }
    }

    #[test]
    fn repo_only_skills_never_enter_the_bundle() {
        for name in REPO_ONLY_SKILLS {
            assert!(BUNDLED_SKILLS.iter().all(|s| s.name != *name));
            let source =
                std::fs::read_to_string(repo_skills_dir().join(name).join("SKILL.md")).unwrap();
            assert!(
                BUNDLED_SKILLS.iter().all(|s| s.content != source),
                "{name} content embedded under another name"
            );
        }
    }

    #[test]
    fn scope_selects_tiers() {
        let standard: Vec<&str> = skills_for_scope(SkillScope::Standard)
            .map(|s| s.name)
            .collect();
        assert_eq!(standard, ["teammate"]);
        let improve: Vec<&str> = skills_for_scope(SkillScope::SelfImprove)
            .map(|s| s.name)
            .collect();
        assert_eq!(improve, ["teammate", "self-evolve", "ui-craft"]);
    }

    #[test]
    fn rematerializing_with_narrower_scope_drops_tier2() {
        let tmp = tempdir().unwrap();
        let pane = SafeDir::anchor(tmp.path()).unwrap();
        let plugin = tmp.path().join(SKILLS_PLUGIN_DIR);
        materialize_skills_plugin_dir(&pane, SkillScope::SelfImprove).unwrap();
        assert!(plugin.join("skills/self-evolve/SKILL.md").is_file());

        let written = materialize_skills_plugin_dir(&pane, SkillScope::Standard).unwrap();
        assert!(written.iter().all(|p| p.starts_with(&plugin)));
        assert!(plugin.join(".claude-plugin/plugin.json").is_file());
        assert!(plugin.join("skills/teammate/SKILL.md").is_file());
        assert!(!plugin.join("skills/self-evolve").exists());
        assert!(!plugin.join("skills/ui-craft").exists());
    }
    /// Directory link: a Unix symlink, a Windows junction (no privilege needed).
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link.to_string_lossy().replace('/', "\\"))
                .arg(target.to_string_lossy().replace('/', "\\"))
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
    }

    /// Every entry below `dir` (without following links) with file contents.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    stack.push(path.clone());
                    out.push((path, None));
                } else {
                    out.push((path.clone(), Some(std::fs::read(&path).unwrap())));
                }
            }
        }
        out.sort();
        out
    }

    fn external_dir(root: &Path) -> PathBuf {
        let ext = root.join("external");
        std::fs::create_dir_all(ext.join("skills").join("teammate")).unwrap();
        std::fs::create_dir_all(ext.join(".claude-plugin")).unwrap();
        std::fs::write(ext.join("keep.txt"), "user data").unwrap();
        std::fs::write(ext.join("skills/teammate/SKILL.md"), "user skill").unwrap();
        std::fs::write(ext.join(".claude-plugin/plugin.json"), "user plugin").unwrap();
        ext
    }

    /// Plant a directory link at `<tmp>/<linked>` pointing at `ext`.
    fn plant_dir_link(tmp: &Path, linked: &str, ext: &Path) {
        let link = tmp.join(linked);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        link_dir(ext, &link);
    }

    /// Review P1: a symlink/junction planted anywhere on the pane's skills path (the
    /// `agent-hooks` root, the pane dir, the plugin root, `.claude-plugin`, or `skills`) is
    /// refused, and the directory it points at is left byte-for-byte unchanged.
    #[test]
    fn planted_links_are_refused_and_never_touch_the_target() {
        for linked in [
            "agent-hooks",
            "agent-hooks/pane-1",
            "agent-hooks/pane-1/skills-plugin",
            "agent-hooks/pane-1/skills-plugin/.claude-plugin",
            "agent-hooks/pane-1/skills-plugin/skills",
        ] {
            let tmp = tempdir().unwrap();
            let ext = external_dir(tmp.path());
            let before = snapshot(&ext);
            plant_dir_link(tmp.path(), linked, &ext);

            let state_dir = tmp.path().join("agent-hooks").join("pane-1");
            let err = open_pane_dir(&state_dir)
                .and_then(|pane| materialize_skills_plugin_dir(&pane, SkillScope::SelfImprove))
                .expect_err(&format!("link at {linked:?} must be refused"));
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{linked:?}: {err}"
            );
            assert_eq!(snapshot(&ext), before, "{linked:?} changed the link target");
        }
    }
    fn wiring_endpoints(pane: &Path) -> crate::AgentControlEndpoints {
        crate::AgentControlEndpoints {
            hook_url: "http://127.0.0.1:1/hook".into(),
            mcp_url: "http://127.0.0.1:1/mcp".into(),
            token: "t".into(),
            pane_id: "pane".into(),
            runner_bin: None,
            state_dir: pane.to_path_buf(),
            skill_scope: SkillScope::SelfImprove,
            use_devcontainer: false,
        }
    }

    const WIRED_RUNTIMES: [tmate_domain::RuntimeKind; 5] = [
        tmate_domain::RuntimeKind::LoginShell,
        tmate_domain::RuntimeKind::CopilotCli,
        tmate_domain::RuntimeKind::ClaudeCode,
        tmate_domain::RuntimeKind::CodexCli,
        tmate_domain::RuntimeKind::GeminiCli,
    ];

    /// Review P1: wiring a whole launch checks, before its first write, the `agent-hooks` root
    /// and the pane dir, and refuses a link planted at either or on any directory it writes
    /// into (including the Copilot plugin's `.claude-plugin` / `hooks`), leaving the target
    /// unchanged.
    #[test]
    fn wiring_refuses_linked_pane_and_plugin_dirs() {
        for linked in [
            "agent-hooks",
            "agent-hooks/pane",
            "agent-hooks/pane/copilot-plugin",
            "agent-hooks/pane/copilot-plugin/.claude-plugin",
            "agent-hooks/pane/copilot-plugin/hooks",
        ] {
            for runtime in WIRED_RUNTIMES {
                let writes_plugin = matches!(
                    runtime,
                    tmate_domain::RuntimeKind::LoginShell | tmate_domain::RuntimeKind::CopilotCli
                );
                if linked.contains("copilot-plugin") && !writes_plugin {
                    continue;
                }
                let tmp = tempdir().unwrap();
                let ext = external_dir(tmp.path());
                let before = snapshot(&ext);
                plant_dir_link(tmp.path(), linked, &ext);
                let pane = tmp.path().join("agent-hooks").join("pane");
                let err = crate::materialize_agent_wiring(runtime, &wiring_endpoints(&pane))
                    .expect_err(&format!("{runtime:?}: link at {linked:?} must be refused"));
                assert_eq!(
                    err.kind(),
                    std::io::ErrorKind::InvalidInput,
                    "{runtime:?} {linked:?}: {err}"
                );
                assert_eq!(snapshot(&ext), before, "{runtime:?} {linked:?}");
            }
        }
    }
    /// Every leaf file a launch writes refuses a planted file link instead of writing through
    /// it. Skipped where file symlinks cannot be created (Windows without the privilege).
    #[test]
    fn wiring_never_writes_through_a_planted_file_link() {
        let leaves = [
            "mcp-config.json",
            "claude-settings.json",
            "codex-args.txt",
            "gemini-settings.json",
            "copilot-plugin/.claude-plugin/plugin.json",
            "copilot-plugin/hooks/hooks.json",
        ];
        for leaf in leaves {
            for runtime in WIRED_RUNTIMES {
                let tmp = tempdir().unwrap();
                let ext = external_dir(tmp.path());
                let before = snapshot(&ext);
                let pane = tmp.path().join("agent-hooks").join("pane");
                let link = pane.join(leaf);
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                let target = ext.join("keep.txt");
                #[cfg(unix)]
                std::os::unix::fs::symlink(&target, &link).unwrap();
                #[cfg(windows)]
                if std::os::windows::fs::symlink_file(&target, &link).is_err() {
                    return;
                }
                let _ = crate::materialize_agent_wiring(runtime, &wiring_endpoints(&pane));
                assert_eq!(snapshot(&ext), before, "{runtime:?} wrote through {leaf}");
                assert!(
                    std::fs::symlink_metadata(&link)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "{runtime:?} replaced the planted link at {leaf}"
                );
            }
        }
    }

    /// Hard links need no privilege on any platform: every leaf a launch writes must replace a
    /// planted hard link with a fresh file instead of truncating the shared external inode.
    #[test]
    fn wiring_never_writes_through_a_planted_hard_link() {
        let leaves = [
            "mcp-config.json",
            "claude-settings.json",
            "codex-args.txt",
            "gemini-settings.json",
            "copilot-plugin/.claude-plugin/plugin.json",
            "copilot-plugin/hooks/hooks.json",
        ];
        for leaf in leaves {
            for runtime in WIRED_RUNTIMES {
                let tmp = tempdir().unwrap();
                let outside = tmp.path().join("outside.txt");
                std::fs::write(&outside, b"external").unwrap();
                let pane = tmp.path().join("agent-hooks").join("pane");
                let link = pane.join(leaf);
                std::fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::fs::hard_link(&outside, &link).unwrap();
                let _ = crate::materialize_agent_wiring(runtime, &wiring_endpoints(&pane));
                assert_eq!(
                    std::fs::read(&outside).unwrap(),
                    b"external",
                    "{runtime:?} wrote through a hard link at {leaf}"
                );
            }
        }
    }

    /// Review P1: a directory verified on the way down cannot be swapped for a link before the
    /// writes below it land. Windows: the held handles pin the `agent-hooks` root and the pane
    /// dir against rename. Unix: after a real swap to a link, writes still go through the
    /// verified dirfd into the moved directory, never into the link target.
    #[test]
    fn verified_dirs_cannot_be_swapped_for_a_link_mid_write() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("agent-hooks");
        let state_dir = root.join("pane");
        let pane = open_pane_dir(&state_dir).unwrap();
        let evil = tmp.path().join("evil");
        std::fs::create_dir_all(evil.join("pane")).unwrap();
        let before = snapshot(&evil);
        let moved = tmp.path().join("moved");

        #[cfg(windows)]
        {
            assert!(
                std::fs::rename(&root, &moved).is_err(),
                "agent-hooks root not pinned"
            );
            assert!(
                std::fs::rename(&state_dir, &moved).is_err(),
                "pane dir not pinned"
            );
        }
        #[cfg(unix)]
        {
            std::fs::rename(&root, &moved).unwrap();
            link_dir(&evil, &root);
        }

        pane.replace_file("mcp-config.json", b"{}").unwrap();
        materialize_skills_plugin_dir(&pane, SkillScope::SelfImprove).unwrap();
        assert_eq!(
            snapshot(&evil),
            before,
            "a write followed the swapped-in link"
        );
        #[cfg(unix)]
        let real = moved.join("pane");
        #[cfg(windows)]
        let real = state_dir.clone();
        assert!(real.join("mcp-config.json").is_file());
        assert!(
            real.join("skills-plugin/skills/teammate/SKILL.md")
                .is_file()
        );
    }

    /// Leaf writes never go through what already sits at the leaf name: a directory link is
    /// refused (not deleted or followed), and a fresh-file write over a planted hard link (the
    /// race window after `replace_file` unlinks) fails instead of truncating the shared inode.
    #[test]
    fn leaf_writes_never_follow_a_planted_entry() {
        let tmp = tempdir().unwrap();
        let ext = external_dir(tmp.path());
        let before = snapshot(&ext);
        let pane_path = tmp.path().join("pane");
        let pane = SafeDir::anchor(&pane_path).unwrap();

        link_dir(&ext, &pane_path.join("mcp-config.json"));
        let err = pane.replace_file("mcp-config.json", b"{}").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");

        std::fs::hard_link(
            ext.join(".claude-plugin/plugin.json"),
            pane_path.join("SKILL.md"),
        )
        .unwrap();
        assert!(pane.write_new_file("SKILL.md", b"pwned").is_err());
        assert_eq!(snapshot(&ext), before);
    }

    /// Turn the empty directory `dir` into a junction to `target` in place (no privilege
    /// needed), as an attacker with write access to a held directory could.
    #[cfg(windows)]
    fn make_junction_in_place(dir: &Path, target: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        let sub: Vec<u16> = std::ffi::OsString::from(format!(r"\??\{}", target.display()))
            .encode_wide()
            .collect();
        let print: Vec<u16> = target.as_os_str().encode_wide().collect();
        let mut names = sub.clone();
        names.push(0);
        names.extend(&print);
        names.push(0);
        let mut buf = Vec::new();
        buf.extend(0xA000_0003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
        buf.extend(((8 + names.len() * 2) as u16).to_le_bytes());
        buf.extend(0u16.to_le_bytes());
        for v in [0, sub.len() * 2, (sub.len() + 1) * 2, print.len() * 2] {
            buf.extend((v as u16).to_le_bytes());
        }
        for w in names {
            buf.extend(w.to_le_bytes());
        }
        let handle = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(dir)
            .expect("the held directory stays open for write by others");
        let mut returned = 0u32;
        // SAFETY: `buf` is a complete REPARSE_DATA_BUFFER and the handle is open.
        let ok = unsafe {
            windows_sys::Win32::System::IO::DeviceIoControl(
                handle.as_raw_handle() as _,
                0x0009_00A4, // FSCTL_SET_REPARSE_POINT
                buf.as_ptr().cast(),
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        assert!(
            std::fs::symlink_metadata(dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    /// Review P1: a held, verified directory rewritten into a junction *in place* (its
    /// reparse data changed through another handle, no rename) never redirects a write: every
    /// child and leaf is resolved relative to the verified handle, not by path.
    #[cfg(windows)]
    #[test]
    fn held_dir_turned_into_a_junction_in_place_never_redirects_writes() {
        let tmp = tempdir().unwrap();
        let state_dir = tmp.path().join("agent-hooks").join("pane");
        let pane = open_pane_dir(&state_dir).unwrap();
        let evil = tmp.path().join("evil");
        std::fs::create_dir_all(&evil).unwrap();
        std::fs::write(evil.join("victim"), b"keep").unwrap();
        let before = snapshot(&evil);
        make_junction_in_place(&state_dir, &evil);

        // NTFS fails a name resolved under a root handle that became a reparse point
        // (fail-closed); a by-path write would land in `evil` instead.
        assert!(pane.replace_file("mcp-config.json", b"{}").is_err());
        assert!(materialize_skills_plugin_dir(&pane, SkillScope::SelfImprove).is_err());
        assert!(pane.open_child("sub").is_err());
        assert!(pane.write_new_file("direct.json", b"{}").is_err());
        assert!(pane.replace_file("victim", b"pwned").is_err());
        assert!(pane.remove_entry("victim").is_err());
        assert_eq!(
            snapshot(&evil),
            before,
            "a write followed the in-place junction"
        );
    }

    /// Removing a stale tree deletes links nested inside it, never what they point at.
    #[test]
    fn stale_tree_removal_never_follows_nested_links() {
        let tmp = tempdir().unwrap();
        let ext = external_dir(tmp.path());
        let before = snapshot(&ext);
        let pane = SafeDir::anchor(&tmp.path().join("pane")).unwrap();
        materialize_skills_plugin_dir(&pane, SkillScope::SelfImprove).unwrap();
        let skills = tmp
            .path()
            .join("pane")
            .join(SKILLS_PLUGIN_DIR)
            .join("skills");
        link_dir(&ext, &skills.join("teammate").join("nested"));
        link_dir(&ext, &skills.join("top-level-link"));

        materialize_skills_plugin_dir(&pane, SkillScope::Standard).unwrap();
        assert_eq!(snapshot(&ext), before);
        assert!(skills.join("teammate/SKILL.md").is_file());
        assert!(!skills.join("top-level-link").exists());
        assert!(!skills.join("self-evolve").exists());
    }

    #[test]
    fn names_must_be_single_components() {
        let tmp = tempdir().unwrap();
        let pane = SafeDir::anchor(&tmp.path().join("pane")).unwrap();
        for bad in ["", ".", "..", "../x", "a/b", "/abs"] {
            assert!(pane.open_child(bad).is_err(), "{bad:?}");
            assert!(pane.replace_file(bad, b"x").is_err(), "{bad:?}");
            assert!(pane.remove_entry(bad).is_err(), "{bad:?}");
        }
        #[cfg(windows)]
        for bad in [r"a\b", "x:stream", "C:x"] {
            assert!(pane.open_child(bad).is_err(), "{bad:?}");
            assert!(pane.replace_file(bad, b"x").is_err(), "{bad:?}");
        }
        assert!(!tmp.path().join("x").exists());
        assert!(open_pane_dir(Path::new("pane")).is_err());
    }

    /// A planted file link (Unix; Windows file symlinks need a privilege) is never written
    /// through: the plugin manifest is refused rather than following it.
    #[cfg(unix)]
    #[test]
    fn planted_file_link_is_never_written_through() {
        let tmp = tempdir().unwrap();
        let ext = external_dir(tmp.path());
        let before = snapshot(&ext);
        let pane = tmp.path().join("pane");
        let manifest_dir = pane.join(SKILLS_PLUGIN_DIR).join(".claude-plugin");
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::os::unix::fs::symlink(
            ext.join(".claude-plugin/plugin.json"),
            manifest_dir.join("plugin.json"),
        )
        .unwrap();
        let pane = SafeDir::anchor(&pane).unwrap();
        assert!(materialize_skills_plugin_dir(&pane, SkillScope::Standard).is_err());
        assert_eq!(snapshot(&ext), before);
    }
}
