//! The agent skill for gh-dags. It's built into the binary, so
//! `gh dags skill install` always writes the copy that matches this version.
//! Claude, Codex and Antigravity all read the same SKILL.md format; they only
//! look for it in different places.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::git::Git;

const FILES: [(&str, &str); 2] = [
    (
        "SKILL.md",
        include_str!("../plugin/skills/gh-dags/SKILL.md"),
    ),
    (
        "reference.md",
        include_str!("../plugin/skills/gh-dags/reference.md"),
    ),
];

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
}

impl Agent {
    /// Where the agent looks for your own skills.
    fn user_skills(self, home: &Path) -> PathBuf {
        match self {
            Agent::Claude => std::env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"))
                .join("skills"),
            Agent::Codex => home.join(".agents/skills"),
            Agent::Antigravity => home.join(".gemini/config/skills"),
        }
    }

    /// Where it looks in a repository.
    fn project_skills(self) -> &'static str {
        match self {
            Agent::Claude => ".claude/skills",
            Agent::Codex | Agent::Antigravity => ".agents/skills",
        }
    }
}

/// Write the skill where each agent looks for your skills, or with `project`,
/// for this repository.
pub fn install(project: bool, agents: &[Agent]) -> Result<()> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for &agent in agents {
        let root = if project {
            Git::new(std::env::current_dir()?)
                .toplevel()
                .context("--project installs into a git repository; run it inside one")?
                .join(agent.project_skills())
        } else {
            agent.user_skills(&PathBuf::from(
                std::env::var_os("HOME").context("HOME isn't set")?,
            ))
        };
        let dir = root.join("gh-dags");
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    for dir in dirs {
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        for (name, text) in FILES {
            fs::write(dir.join(name), text)?;
        }
        println!("installed the gh-dags skill in {}", dir.display());
    }
    Ok(())
}
