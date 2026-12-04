//! `simul install-skill`: the agent skill that teaches Claude and Kiro to drive other
//! agents with `wait`, `send`, and `read`. Both read the same SKILL.md format.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::install_hooks::{exists, replace_file};
use crate::claude_sessions::claude_home;
use crate::kiro_sessions::kiro_home;
use crate::paths::env_var;
use crate::protocol::Agent;
use crate::tmux::shell_quote;

const TEMPLATE: &str = include_str!("../../skill/SKILL.md");

/// Marks a skill file simul wrote, so reinstalling may replace it and nothing else.
pub const MARKER: &str = "<!-- simul-managed:";

/// The skill text with every command running `exe`.
pub fn render(exe: &Path) -> String {
    TEMPLATE.replace("{{simul}}", &shell_quote(&exe.to_string_lossy()))
}

/// `<agent home>/skills/simul/SKILL.md`.
pub fn skill_path(agent: Agent, env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let home = match agent {
        Agent::Claude => claude_home(env),
        Agent::Kiro => kiro_home(env),
    }?;
    Some(home.join("skills/simul/SKILL.md"))
}

/// The binary the skill names: the canonical path, as hooks and the daemon resolve it.
pub fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to locate the simul binary")?;
    std::fs::canonicalize(&exe).with_context(|| format!("failed to resolve {}", exe.display()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    Updated,
    Unchanged,
}

/// Writes the skill to `path`, refusing a file simul did not write.
pub fn install(path: &Path, text: &str) -> Result<Outcome> {
    let outcome = if exists(path)? {
        let old = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if !old.contains(MARKER) {
            bail!(
                "{} exists and simul did not write it; move it aside, then rerun",
                path.display()
            );
        }
        if old == text {
            return Ok(Outcome::Unchanged);
        }
        Outcome::Updated
    } else {
        Outcome::Installed
    };
    replace_file(path, text, false)?;
    Ok(outcome)
}

/// Removes the skill at `path` and its directory, if empty. Returns false if there was none.
pub fn uninstall(path: &Path) -> Result<bool> {
    if !exists(path)? {
        return Ok(false);
    }
    let old = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if !old.contains(MARKER) {
        bail!(
            "{} exists and simul did not write it; leaving it in place",
            path.display()
        );
    }
    std::fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))?;
    if let Some(dir) = path.parent() {
        match std::fs::remove_dir(dir) {
            Ok(()) => {}
            // The user added files beside the skill; they stay.
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(e) => {
                return Err(e).with_context(|| format!("failed to remove {}", dir.display()));
            }
        }
    }
    Ok(true)
}

/// The agents to act on: the one named, else each whose config directory exists.
fn agents(named: Option<&str>) -> Result<Vec<Agent>> {
    if let Some(name) = named {
        let agent = Agent::from_name(name)
            .with_context(|| format!("unknown agent {name} (expected claude or kiro)"))?;
        return Ok(vec![agent]);
    }
    let found: Vec<Agent> = Agent::all()
        .iter()
        .copied()
        .filter(|a| {
            skill_path(*a, env_var)
                .and_then(|p| p.ancestors().nth(3).map(Path::to_path_buf))
                .is_some_and(|home| home.is_dir())
        })
        .collect();
    if found.is_empty() {
        bail!("found no Claude or Kiro config directory (~/.claude, ~/.kiro); name the agent");
    }
    Ok(found)
}

fn path_for(agent: Agent) -> Result<PathBuf> {
    skill_path(agent, env_var).with_context(|| {
        format!(
            "cannot locate the {} config directory: $HOME is unset",
            agent.label()
        )
    })
}

pub fn run(agent: Option<&str>) -> Result<()> {
    let text = render(&current_exe()?);
    for agent in agents(agent)? {
        let path = path_for(agent)?;
        let verb = match install(&path, &text)? {
            Outcome::Installed => "installed",
            Outcome::Updated => "updated",
            Outcome::Unchanged => "already current:",
        };
        println!("{verb} the {} skill at {}", agent.label(), path.display());
    }
    Ok(())
}

pub fn run_uninstall(agent: Option<&str>) -> Result<()> {
    for agent in agents(agent)? {
        let path = path_for(agent)?;
        if uninstall(&path)? {
            println!("removed the {} skill at {}", agent.label(), path.display());
        } else {
            println!("no {} skill at {}", agent.label(), path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_names_the_binary_everywhere() {
        let text = render(Path::new("/opt/my tools/simul"));
        assert!(!text.contains("{{simul}}"));
        assert!(text.contains("'/opt/my tools/simul' wait %12"));
        assert!(text.contains(MARKER));
        assert!(text.starts_with("---\nname: simul\ndescription: "));
    }

    #[test]
    fn paths_follow_each_agent_home() {
        let env = |k: &str| match k {
            "CLAUDE_CONFIG_DIR" => Some("/c".to_owned()),
            "HOME" => Some("/h".to_owned()),
            _ => None,
        };
        assert_eq!(
            skill_path(Agent::Claude, env).unwrap(),
            PathBuf::from("/c/skills/simul/SKILL.md")
        );
        assert_eq!(
            skill_path(Agent::Kiro, env).unwrap(),
            PathBuf::from("/h/.kiro/skills/simul/SKILL.md")
        );
        assert_eq!(skill_path(Agent::Kiro, |_| None), None);
    }

    #[test]
    fn install_updates_its_own_file_and_refuses_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/simul/SKILL.md");
        let v1 = render(Path::new("/a/simul"));
        let v2 = render(Path::new("/b/simul"));
        assert_eq!(install(&path, &v1).unwrap(), Outcome::Installed);
        assert_eq!(install(&path, &v1).unwrap(), Outcome::Unchanged);
        assert_eq!(install(&path, &v2).unwrap(), Outcome::Updated);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), v2);

        std::fs::write(&path, "my own skill\n").unwrap();
        let err = install(&path, &v1).unwrap_err().to_string();
        assert!(err.contains("simul did not write it"), "{err}");
        assert!(uninstall(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "my own skill\n");
    }

    #[test]
    fn uninstall_removes_the_file_and_its_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skills/simul/SKILL.md");
        install(&path, &render(Path::new("/a/simul"))).unwrap();
        assert!(uninstall(&path).unwrap());
        assert!(!path.parent().unwrap().exists());
        assert!(!uninstall(&path).unwrap());

        install(&path, &render(Path::new("/a/simul"))).unwrap();
        std::fs::write(path.with_file_name("notes.md"), "mine").unwrap();
        assert!(uninstall(&path).unwrap());
        assert!(path.with_file_name("notes.md").exists());
    }
}
