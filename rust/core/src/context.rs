//! Discover instructions independently of the model. Only explicit project trust enables local files.
use crate::Home;
use anyhow::{Result, ensure};
use chrono::Local;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone)]
pub struct Project {
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub trust: Option<bool>,
    git: bool,
    home: Home,
    personal_skills: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub visible: bool,
}

fn files(path: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

fn metadata(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut meta = BTreeMap::<String, String>::new();
    let mut key = String::new();
    let mut lines = text.split_inclusive('\n');
    let header = lines.next().unwrap_or_default();
    if header.trim() != "---" {
        return (meta, text);
    }
    let mut offset = header.len();
    for line in lines {
        offset += line.len();
        if line.trim() == "---" {
            return (meta, &text[offset..]);
        }
        if line.starts_with([' ', '\t'])
            && let Some(v) = meta.get_mut(&key)
        {
            v.push(' ');
            v.push_str(line.trim());
        } else if let Some((k, v)) = line.split_once(':') {
            key = k.trim().to_owned();
            let value = match v.trim() {
                ">" | "|" | ">-" | "|-" => "",
                s => s.trim_matches(['\'', '"']),
            };
            meta.insert(key.clone(), value.into());
        }
    }
    (meta, text)
}

impl Project {
    pub fn load(home: &Home, cwd: &Path) -> Result<Self> {
        let cwd = cwd.canonicalize()?;
        let repo = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(&cwd)
            .output()
            .ok()
            .filter(|r| r.status.success())
            .and_then(|r| String::from_utf8(r.stdout).ok())
            .map(|s| PathBuf::from(s.trim_end()))
            .filter(|p| p.is_absolute() && cwd.starts_with(p));
        let git = repo.is_some();
        let root = repo.unwrap_or_else(|| cwd.clone());
        let trust = match home.settings()?["projects"][root.to_string_lossy().as_ref()].as_str() {
            Some("trusted") => Some(true),
            Some("untrusted") => Some(false),
            _ => None,
        };
        Ok(Self {
            home: home.clone(),
            personal_skills: env::home_dir().map(|home| home.join(".agents/skills")),
            root,
            cwd,
            git,
            trust,
        })
    }
    pub fn set_trust(&mut self, value: bool) -> Result<()> {
        self.home.update(|data| {
            ensure!(
                data["projects"].is_object() || data["projects"].is_null(),
                "Invalid projects setting"
            );
            data["projects"][self.root.to_string_lossy().as_ref()] =
                json!(if value { "trusted" } else { "untrusted" });
            Ok(())
        })?;
        self.trust = Some(value);
        Ok(())
    }
    fn bases(&self) -> Vec<&Path> {
        if self.root == self.cwd {
            vec![&self.root]
        } else {
            vec![&self.root, &self.cwd]
        }
    }

    pub fn instructions(&self) -> Vec<PathBuf> {
        let mut paths: Vec<_> = self
            .cwd
            .ancestors()
            .take_while(|p| p.starts_with(&self.root))
            .filter_map(|d| {
                ["AGENTS.md", "CLAUDE.md"]
                    .into_iter()
                    .map(|n| d.join(n))
                    .find(|f| f.is_file())
            })
            .collect();
        paths.reverse();
        paths
    }
    pub fn skill_dirs(&self, trusted: bool) -> Vec<PathBuf> {
        let mut dirs: Vec<_> = self.personal_skills.iter().cloned().collect();
        if trusted {
            let project = self.root.join(".agents/skills");
            if !dirs.contains(&project) {
                dirs.push(project);
            }
        }
        dirs
    }
    pub fn has_local_context(&self) -> bool {
        !self.instructions().is_empty()
            || self
                .bases()
                .iter()
                .any(|d| d.join(".freehand/commands").is_dir())
            || self.root.join(".agents/skills").is_dir()
    }
    pub fn skills(&self, trusted: bool) -> Vec<Skill> {
        let mut found = BTreeMap::new();
        for dir in self.skill_dirs(trusted) {
            for folder in files(&dir) {
                let path = folder.join("SKILL.md");
                if !path.is_file() {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let (meta, _) = metadata(&text);
                let name = meta.get("name").cloned().unwrap_or_else(|| {
                    folder
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });
                let description = meta
                    .get("description")
                    .map(|s| {
                        s.split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(500)
                            .collect()
                    })
                    .unwrap_or_default();
                let visible = !meta
                    .get("disable-model-invocation")
                    .is_some_and(|s| matches!(s.to_lowercase().as_str(), "true" | "1" | "yes"));
                // Slash commands are case-insensitive. Project skills take precedence.
                found.insert(
                    name.to_lowercase(),
                    Skill {
                        name,
                        description,
                        path,
                        visible,
                    },
                );
            }
        }
        found.into_values().collect()
    }

    pub fn commands(&self, trusted: bool) -> BTreeMap<String, (String, String)> {
        let mut cmds: BTreeMap<String, (String, String)> =
            serde_json::from_str(include_str!("../data/commands.json")).expect("embedded commands");
        for skill in self.skills(trusted) {
            let name = skill.name.to_lowercase();
            let body = format!(
                "Use the `{name}` skill: read {} first and follow it.\n\n$ARGUMENTS",
                skill.path.display()
            );
            cmds.insert(name, (skill.description, body));
        }
        let mut dirs = vec![self.home.0.join("commands")];
        if trusted {
            dirs.extend(self.bases().iter().map(|d| d.join(".freehand/commands")));
        }
        for dir in dirs {
            for f in files(&dir) {
                if f.extension().is_none_or(|e| e != "md") || !f.is_file() {
                    continue;
                }
                let Ok(text) = fs::read_to_string(&f) else {
                    continue;
                };
                let (meta, body) = metadata(&text);
                let name = f
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase();
                let description = meta
                    .get("description")
                    .map(String::as_str)
                    .unwrap_or_else(|| body.trim().lines().next().unwrap_or(""))
                    .chars()
                    .take(200)
                    .collect();
                cmds.insert(name, (description, body.into()));
            }
        }
        cmds
    }

    pub fn expand(&self, trusted: bool, text: &str) -> Option<String> {
        let cmd = text.strip_prefix('/')?;
        let (name, args) = cmd.split_once(' ').unwrap_or((cmd, ""));
        let (_, body) = self.commands(trusted).remove(&name.to_lowercase())?;
        Some(
            if body.contains("$ARGUMENTS") {
                body.replace("$ARGUMENTS", args.trim())
            } else {
                format!("{}\n\n{}", body.trim_end(), args)
            }
            .trim()
            .to_owned(),
        )
    }

    pub fn context(&self, trusted: bool) -> Result<String> {
        let shell = env::var("SHELL").unwrap_or_else(|_| "sh".into());
        let os = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        let mut info = format!(
            "cwd: {}\nos: Linux {} ({})\nshell: {} (commands run in bash -lc)\ndate: {}",
            self.cwd.display(),
            os.trim(),
            env::consts::ARCH,
            shell.rsplit('/').next().unwrap_or("sh"),
            Local::now().format("%Y-%m-%d")
        );
        if self.git {
            info.push_str(&format!("\ngit repository: {}", self.root.display()));
        }
        let mut parts = vec![format!("<environment>\n{info}\n</environment>")];
        let mut sources = vec![(self.home.0.join("AGENTS.md"), "user_instructions")];
        if trusted {
            sources.extend(
                self.instructions()
                    .into_iter()
                    .map(|f| (f, "project_instructions")),
            );
        }
        for (path, tag) in sources {
            if !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path)?;
            let text = String::from_utf8_lossy(&bytes);
            let mut s: String = text.chars().take(40000).collect();
            if s.len() < text.len() {
                s.push_str(&format!("\n…[truncated; full file: {}]", path.display()));
            }
            parts.push(format!(
                "<{tag} path=\"{}\">\n{}\n</{tag}>",
                path.display(),
                s.trim()
            ));
        }
        let rows: Vec<_> = self
            .skills(trusted)
            .into_iter()
            .filter(|s| s.visible)
            .map(|s| format!("- {}: {} ({})", s.name, s.description, s.path.display()))
            .collect();
        if !rows.is_empty() {
            parts.push(format!("<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when your task matches its description.\n{}\n</skills>",rows.join("\n")));
        }
        if let Some(servers) = self.home.settings()?["mcp_servers"]
            .as_object()
            .filter(|v| !v.is_empty())
        {
            let exe = env::current_exe()?;
            let cmd = format!("'{}' mcp", exe.to_string_lossy().replace('\'', "'\"'\"'"));
            let names = servers
                .keys()
                .map(|n| format!("- {n}"))
                .collect::<Vec<_>>()
                .join("\n");
            parts.push(format!("<mcp_servers>\nMCP servers the person has set up, reached from bash: `{cmd} tools <server>` lists a server's tools, `{cmd} tools <server> <tool>` shows one with its input schema, and `{cmd} call <server> <tool> '<JSON arguments>'` calls it.\n{names}\n</mcp_servers>"));
        }
        Ok(format!("<context>\n{}\n</context>\n\n", parts.join("\n")))
    }
}

pub fn tools(interactive: bool) -> Vec<Value> {
    let mut tools: Vec<Value> =
        serde_json::from_str(include_str!("../data/tools.json")).expect("embedded tool schema");
    let user = env::var("USER").unwrap_or_else(|_| "the current user".into());
    tools[0]["description"] = json!(
        tools[0]["description"]
            .as_str()
            .expect("bash description")
            .replace("{user}", &user)
    );
    if !interactive {
        let parameters = &mut tools[0]["parameters"];
        parameters["properties"]
            .as_object_mut()
            .expect("bash parameters")
            .remove("description");
        parameters["required"]
            .as_array_mut()
            .expect("required bash parameters")
            .retain(|field| field != "description");
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_content_requires_trust() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cwd = tmp.path().join("work");
        let skill = cwd.join(".agents/skills/build");
        fs::create_dir_all(&skill)?;
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: build\ndescription: >\n  two\n  lines\n---\n",
        )?;
        fs::write(cwd.join("AGENTS.md"), "private instructions")?;
        let mut project = Project::load(&Home(tmp.path().into()), &cwd)?;
        project.personal_skills = None;
        let msg = project.context(false)?;
        assert!(!msg.contains("private instructions"));
        assert!(!msg.contains("SKILL.md"));
        assert!(project.context(true)?.contains("two lines"));
        assert!(project.expand(true, "/build now").unwrap().ends_with("now"));
        assert!(project.expand(false, "/build now").is_none());
        Ok(())
    }
}
