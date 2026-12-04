use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_simul");

fn simul(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
        .env("KIRO_HOME", dir.join("kiro"))
        .env("HOME", dir)
        .output()
        .unwrap()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn installs_for_each_agent_whose_config_exists() {
    let dir = tempfile::tempdir().unwrap();
    let claude = dir.path().join("claude/skills/simul/SKILL.md");
    let kiro = dir.path().join("kiro/skills/simul/SKILL.md");

    let out = simul(dir.path(), &["install-skill"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("name the agent"));

    std::fs::create_dir_all(dir.path().join("claude")).unwrap();
    let stdout = ok(&simul(dir.path(), &["install-skill"]));
    assert!(stdout.contains("installed the Claude skill"), "{stdout}");
    assert!(claude.exists() && !kiro.exists());
    let text = std::fs::read_to_string(&claude).unwrap();
    let exe = std::fs::canonicalize(BIN).unwrap();
    assert!(
        text.contains(&format!("'{}' wait", exe.display())),
        "{text}"
    );

    let stdout = ok(&simul(dir.path(), &["install-skill", "kiro"]));
    assert!(stdout.contains("installed the Kiro skill"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&kiro).unwrap(), text);

    let stdout = ok(&simul(dir.path(), &["install-skill", "claude"]));
    assert!(stdout.contains("already current"), "{stdout}");

    ok(&simul(dir.path(), &["uninstall-skill", "claude"]));
    assert!(!claude.exists());
    let stdout = ok(&simul(dir.path(), &["uninstall-skill", "claude"]));
    assert!(stdout.contains("no Claude skill"), "{stdout}");
}
