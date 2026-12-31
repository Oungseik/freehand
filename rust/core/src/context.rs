//! Discover instructions independently of the model. Only explicit project trust enables local files.
use crate::{Home, Session};
use anyhow::{Context, Result, ensure};
use chrono::Local;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub const COMMANDS: &[(&str, &str)] = &[
    ("help", "Commands and shortcuts"),
    ("model", "Choose a supported model"),
    ("effort", "Set reasoning effort"),
    ("fast", "Toggle Fast mode (uses more of your plan)"),
    ("theme", "Choose light, dark or auto"),
    ("status", "Model, context and credentials"),
    ("login", "Sign in with ChatGPT"),
    ("logout", "Sign out of ChatGPT"),
    ("add-dir", "Add a directory to @ file search"),
    ("remove-dir", "Remove a directory from @ file search"),
    ("skills", "List skills in this project"),
    ("mcp", "List configured MCP servers"),
    ("context", "Edit transcript in $EDITOR"),
    ("rewind", "Go back to an earlier prompt · Esc Esc"),
    ("retry", "Retry the last failed model request"),
    ("resume", "Pick a session or enter its ID"),
    ("bookmark", "Bookmark this session with an optional note"),
    ("unbookmark", "Remove this session’s bookmark and note"),
    (
        "bookmarks",
        "Find bookmarks here by title or note, or use --all",
    ),
    ("search", "Search messages in this directory’s sessions"),
    ("new", "Start a new session here"),
    ("rename", "Name the session"),
    ("fork", "Continue in a copy"),
    ("export", "Save Markdown or HTML"),
    ("copy", "Copy the last reply"),
    ("diff", "Review the latest changes, all or PATH"),
    ("undo", "Undo the last file changes"),
    ("quit", "Save and exit"),
];

pub struct UserCommand {
    pub description: String,
    pub skill: bool,
    body: String,
}

// The composer and the model-facing expansion must agree even while a code
// span is incomplete. A trailing bare slash is a valid completion prefix.
pub fn skill_mentions(text: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut fence = "";
    let mut ticks = 0;
    for line in text.lines() {
        let trimmed = line.trim();
        if !fence.is_empty() {
            if trimmed.starts_with(fence)
                && trimmed.trim_matches(fence.as_bytes()[0] as char).is_empty()
            {
                fence = "";
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = trimmed.as_bytes()[0];
            fence = &trimmed[..trimmed.bytes().take_while(|&b| b == marker).count()];
            ticks = 0;
            continue;
        }
        for token in line.split_whitespace() {
            if ticks == 0
                && let Some(rest) = token.strip_prefix('/')
            {
                let end = rest
                    .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
                    .unwrap_or(rest.len());
                let name = &rest[..end];
                if (name.is_empty() && rest.is_empty()
                    || name.starts_with(|c: char| c.is_ascii_alphanumeric()))
                    && rest[end..].chars().all(|c| ".,;:!?)]}。၊။".contains(c))
                {
                    names.push(name);
                }
            }
            let mut rest = token;
            while let Some((_, tail)) = rest.split_once('`') {
                rest = tail.trim_start_matches('`');
                let count = tail.len() - rest.len() + 1;
                if ticks == 0 {
                    ticks = count;
                } else if ticks == count {
                    ticks = 0;
                }
            }
        }
    }
    names
}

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
        Self::with_settings(home, cwd, &home.settings()?)
    }

    pub fn with_settings(home: &Home, cwd: &Path, settings: &Value) -> Result<Self> {
        let mut project = Self::discover(home, cwd)?;
        project.trust = match settings["projects"][project.root.to_string_lossy().as_ref()].as_str()
        {
            Some("trusted") => Some(true),
            Some("untrusted") => Some(false),
            _ => None,
        };
        Ok(project)
    }

    /// Prompt expansion uses the session's saved trust, not a fresh lookup.
    pub fn discover(home: &Home, cwd: &Path) -> Result<Self> {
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
        Ok(Self {
            home: home.clone(),
            personal_skills: env::home_dir().map(|home| home.join(".agents/skills")),
            root,
            cwd,
            git,
            trust: None,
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

    pub fn commands(&self, trusted: bool) -> BTreeMap<String, UserCommand> {
        let builtins: BTreeMap<String, (String, String)> =
            serde_json::from_str(include_str!("../data/commands.json")).expect("embedded commands");
        let mut cmds: BTreeMap<_, _> = builtins
            .into_iter()
            .map(|(name, (description, body))| {
                (
                    name,
                    UserCommand {
                        description,
                        body,
                        skill: false,
                    },
                )
            })
            .collect();
        for skill in self.skills(trusted) {
            let name = skill.name.to_lowercase();
            let body = format!(
                "Use the `{name}` skill: read {} first and follow it.",
                skill.path.display()
            );
            cmds.insert(
                name,
                UserCommand {
                    description: skill.description,
                    body,
                    skill: true,
                },
            );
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
                cmds.insert(
                    name,
                    UserCommand {
                        description,
                        body: body.into(),
                        skill: false,
                    },
                );
            }
        }
        for (reserved, _) in COMMANDS {
            cmds.remove(*reserved);
        }
        cmds
    }

    pub fn expand(&self, trusted: bool, text: &str) -> Option<String> {
        if !text.contains('/') {
            return None;
        }
        let names = skill_mentions(text);
        if names.is_empty() && !text.starts_with('/') {
            return None;
        }
        let mut commands = self.commands(trusted);
        let mut expanded = text.to_owned();
        if let Some(cmd) = text.strip_prefix('/') {
            let (name, args) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
            let command = commands.remove(&name.to_lowercase())?;
            let body = command.body;
            expanded = if !command.skill && body.contains("$ARGUMENTS") {
                body.replace("$ARGUMENTS", args.trim()).trim().to_owned()
            } else {
                format!("{}\n\n{}", body.trim_end(), args.trim())
                    .trim()
                    .to_owned()
            };
        }
        // Only expand mentions from the original prompt, never from a command template.
        for name in names {
            if let Some(command) = commands.remove(&name.to_lowercase()).filter(|c| c.skill) {
                expanded.push_str("\n\n");
                expanded.push_str(&command.body);
            }
        }
        Some(expanded)
    }

    // These roots are for completion only. Never extend instruction discovery,
    // project trust, the Bash working directory or the undo boundary with them.
    pub fn file_roots(&self, settings: &Value) -> Vec<PathBuf> {
        settings["file_roots"][self.root.to_string_lossy().as_ref()]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .collect()
    }

    pub fn change_file_root(&self, arg: &str, add: bool) -> Result<PathBuf> {
        ensure!(
            !arg.is_empty() && !arg.chars().any(char::is_control),
            "Provide a directory path"
        );
        let path = if arg == "~" || arg.starts_with("~/") {
            env::home_dir()
                .context("Set HOME")?
                .join(arg.strip_prefix("~/").unwrap_or(""))
        } else {
            self.cwd.join(arg)
        };
        let path = path
            .canonicalize()
            .or_else(|err| if add { Err(err) } else { Ok(path) })?;
        if add {
            ensure!(path.is_dir(), "Not a directory: {}", path.display());
            ensure!(
                !path.starts_with(&self.cwd),
                "Already searched under {}",
                self.cwd.display()
            );
        }
        self.home.update(|data| {
            ensure!(
                data["file_roots"].is_object() || data["file_roots"].is_null(),
                "Invalid file_roots setting"
            );
            let mut roots = self.file_roots(data);
            if add {
                ensure!(
                    !roots.contains(&path),
                    "Already searching {}",
                    path.display()
                );
                roots.push(path.clone());
            } else {
                let pos = roots
                    .iter()
                    .position(|p| p == &path)
                    .context("Not an added directory")?;
                roots.remove(pos);
            }
            data["file_roots"][self.root.to_string_lossy().as_ref()] = json!(roots);
            Ok(())
        })?;
        Ok(path)
    }

    pub fn context(&self, trusted: bool, settings: &Value) -> Result<String> {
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
        if let Some(servers) = settings["mcp_servers"]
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

pub fn tools(session: &Session) -> Vec<Value> {
    let mut tools: Vec<Value> =
        serde_json::from_str(include_str!("../data/tools.json")).expect("embedded tool schema");
    let user = env::var("USER").unwrap_or_else(|_| "the current user".into());
    tools[0]["description"] = json!(
        tools[0]["description"]
            .as_str()
            .expect("bash description")
            .replace("{user}", &user)
    );
    if session.questions_enabled() {
        tools.push(
            serde_json::from_str(include_str!("../data/questions.json"))
                .expect("embedded question schema"),
        );
    } else if !session.interactive {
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
        let msg = project.context(false, &json!({}))?;
        assert!(!msg.contains("private instructions"));
        assert!(!msg.contains("SKILL.md"));
        assert!(project.context(true, &json!({}))?.contains("two lines"));
        assert!(project.expand(true, "/build now").unwrap().ends_with("now"));
        assert!(project.expand(false, "/build now").is_none());
        Ok(())
    }
}
