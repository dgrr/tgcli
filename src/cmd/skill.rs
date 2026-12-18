//! `tgcli skill`: print or install the agent skill (SKILL.md) that ships in the binary.

use crate::out;
use crate::Cli;
use anyhow::{bail, Context, Result};
use clap::{Subcommand, ValueEnum};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// The skill file, embedded at build time so it always matches this binary.
pub const SKILL_MD: &str = include_str!("../../SKILL.md");
const SKILL_NAME: &str = "tgcli";

#[derive(Subcommand, Debug, Clone)]
pub enum SkillCommand {
    /// Print the skill (SKILL.md) to stdout
    Show,
    /// Install the skill for coding agents (default: every agent found in your home directory)
    Install(TargetArgs),
    /// Remove an installed skill
    Uninstall(TargetArgs),
}

#[derive(clap::Args, Debug, Clone)]
pub struct TargetArgs {
    /// Agents to target (repeatable). Default: every agent whose config directory exists
    #[arg(long, value_enum)]
    pub agent: Vec<Agent>,
    /// Skills directory to use instead (the skill goes in <DIR>/tgcli/SKILL.md)
    #[arg(long, conflicts_with = "agent")]
    pub dir: Option<PathBuf>,
    /// Replace or remove a tgcli/SKILL.md that was not written by tgcli
    #[arg(long)]
    pub force: bool,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    /// Claude Code (~/.claude/skills)
    Claude,
    /// Codex (~/.codex/skills)
    Codex,
    /// Shared agent skills directory (~/.agents/skills)
    Agents,
    /// OpenCode (~/.config/opencode/skills)
    Opencode,
    /// Pi (~/.pi/agent/skills)
    Pi,
}

impl Agent {
    const ALL: [Agent; 5] = [
        Agent::Claude,
        Agent::Codex,
        Agent::Agents,
        Agent::Opencode,
        Agent::Pi,
    ];

    /// The agent's config directory, relative to home. Its presence means the agent is installed.
    fn config_dir(self) -> &'static str {
        match self {
            Agent::Claude => ".claude",
            Agent::Codex => ".codex",
            Agent::Agents => ".agents",
            Agent::Opencode => ".config/opencode",
            Agent::Pi => ".pi/agent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Installed,
    Updated,
    Unchanged,
    Removed,
    Missing,
}

#[derive(Serialize)]
struct Outcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<Agent>,
    path: String,
    status: Status,
}

/// One place to put the skill.
struct Target {
    agent: Option<Agent>,
    skills_dir: PathBuf,
}

pub fn run(cli: &Cli, cmd: &SkillCommand) -> Result<()> {
    match cmd {
        SkillCommand::Show => {
            print!("{SKILL_MD}");
            Ok(())
        }
        SkillCommand::Install(args) => {
            let home = dirs::home_dir().context("Cannot find the home directory")?;
            let targets = targets(&home, args)?;
            let mut outcomes = Vec::new();
            for t in targets {
                let path = skill_path(&t.skills_dir);
                let status = install(&path, args.force)?;
                outcomes.push(Outcome {
                    agent: t.agent,
                    path: path.display().to_string(),
                    status,
                });
            }
            report(cli, &outcomes)
        }
        SkillCommand::Uninstall(args) => {
            let home = dirs::home_dir().context("Cannot find the home directory")?;
            let targets = targets(&home, args)?;
            let mut outcomes = Vec::new();
            for t in targets {
                let path = skill_path(&t.skills_dir);
                let status = uninstall(&path, args.force)?;
                outcomes.push(Outcome {
                    agent: t.agent,
                    path: path.display().to_string(),
                    status,
                });
            }
            report(cli, &outcomes)
        }
    }
}

fn report(cli: &Cli, outcomes: &[Outcome]) -> Result<()> {
    if cli.output.is_json() {
        return out::write_json(&serde_json::json!({ "skill": outcomes }));
    }
    if cli.output.is_none() {
        return Ok(());
    }
    for o in outcomes {
        let status = serde_json::to_value(o.status)?;
        println!("{:<9} {}", status.as_str().unwrap_or_default(), o.path);
    }
    Ok(())
}

fn skill_path(skills_dir: &Path) -> PathBuf {
    skills_dir.join(SKILL_NAME).join("SKILL.md")
}

fn targets(home: &Path, args: &TargetArgs) -> Result<Vec<Target>> {
    if let Some(dir) = &args.dir {
        return Ok(vec![Target {
            agent: None,
            skills_dir: PathBuf::from(crate::expand_home(&dir.to_string_lossy())),
        }]);
    }
    let agents: Vec<Agent> = if args.agent.is_empty() {
        Agent::ALL
            .into_iter()
            .filter(|a| home.join(a.config_dir()).is_dir())
            .collect()
    } else {
        args.agent.clone()
    };
    if agents.is_empty() {
        bail!(
            "No coding agent config found in {}. Pick one with --agent, or a directory with --dir.",
            home.display()
        );
    }
    Ok(agents
        .into_iter()
        .map(|a| Target {
            agent: Some(a),
            skills_dir: home.join(a.config_dir()).join("skills"),
        })
        .collect())
}

/// True when the file's frontmatter names this skill, so tgcli wrote it.
fn is_ours(content: &str) -> bool {
    let Some(rest) = content.strip_prefix("---\n") else {
        return false;
    };
    let front = rest.split("\n---").next().unwrap_or_default();
    front
        .lines()
        .any(|l| l.trim() == format!("name: {SKILL_NAME}"))
}

fn install(path: &Path, force: bool) -> Result<Status> {
    let status = match fs::read_to_string(path) {
        Ok(existing) if existing == SKILL_MD => return Ok(Status::Unchanged),
        Ok(existing) if is_ours(&existing) || force => Status::Updated,
        Ok(_) => bail!(
            "{} exists and was not written by tgcli. Pass --force to replace it.",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Status::Installed,
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", path.display())),
    };
    let dir = path.parent().context("skill path has no parent")?;
    fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    fs::write(path, SKILL_MD).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(status)
}

fn uninstall(path: &Path, force: bool) -> Result<Status> {
    match fs::read_to_string(path) {
        Ok(existing) if is_ours(&existing) || force => {
            fs::remove_file(path)
                .with_context(|| format!("Failed to remove {}", path.display()))?;
            // Remove the tgcli/ folder too if nothing else is in it.
            if let Some(dir) = path.parent() {
                let _ = fs::remove_dir(dir);
            }
            Ok(Status::Removed)
        }
        Ok(_) => bail!(
            "{} was not written by tgcli. Pass --force to remove it.",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Status::Missing),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn args(dir: Option<PathBuf>, agent: Vec<Agent>) -> TargetArgs {
        TargetArgs {
            agent,
            dir,
            force: false,
        }
    }

    #[test]
    fn embedded_skill_has_frontmatter() {
        assert!(is_ours(SKILL_MD));
    }

    #[test]
    fn skill_mentions_every_command() {
        for sub in crate::Cli::command().get_subcommands() {
            let name = sub.get_name();
            assert!(
                SKILL_MD.contains(&format!("tgcli {name}")),
                "SKILL.md does not mention `tgcli {name}`"
            );
        }
    }

    #[test]
    fn install_update_uninstall() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = skill_path(tmp.path());
        assert_eq!(install(&path, false)?, Status::Installed);
        assert_eq!(install(&path, false)?, Status::Unchanged);

        fs::write(&path, "---\nname: tgcli\n---\nold")?;
        assert_eq!(install(&path, false)?, Status::Updated);
        assert_eq!(fs::read_to_string(&path)?, SKILL_MD);

        assert_eq!(uninstall(&path, false)?, Status::Removed);
        assert!(!path.parent().unwrap_or(tmp.path()).exists());
        assert_eq!(uninstall(&path, false)?, Status::Missing);
        Ok(())
    }

    #[test]
    fn refuses_foreign_file_without_force() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = skill_path(tmp.path());
        fs::create_dir_all(path.parent().unwrap_or(tmp.path()))?;
        fs::write(&path, "my own notes")?;
        assert!(install(&path, false).is_err());
        assert!(uninstall(&path, false).is_err());
        assert_eq!(install(&path, true)?, Status::Updated);
        Ok(())
    }

    #[test]
    fn detects_agents_from_home() -> Result<()> {
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join(".claude"))?;
        fs::create_dir_all(home.path().join(".config/opencode"))?;
        let found: Vec<Option<Agent>> = targets(home.path(), &args(None, vec![]))?
            .into_iter()
            .map(|t| t.agent)
            .collect();
        assert_eq!(found, vec![Some(Agent::Claude), Some(Agent::Opencode)]);

        let empty = tempfile::tempdir()?;
        assert!(targets(empty.path(), &args(None, vec![])).is_err());

        let chosen = targets(empty.path(), &args(None, vec![Agent::Pi]))?;
        assert_eq!(chosen[0].skills_dir, empty.path().join(".pi/agent/skills"));
        Ok(())
    }
}
