//! Isolate each CLI process from the real home directory and project.
use std::{env, fs, path::PathBuf, process::Command};
use tempfile::TempDir;

pub(super) struct Sandbox {
    pub(super) dir: TempDir,
    pub(super) project: PathBuf,
    pub(super) home: PathBuf,
}

impl Sandbox {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let home = dir.path().join("home");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&home).unwrap();
        Self { dir, project, home }
    }

    pub(super) fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.env_clear()
            .env("HOME", self.dir.path())
            .env("FREEHAND_HOME", &self.home)
            .env("PATH", env::var_os("PATH").unwrap())
            .current_dir(&self.project);
        if let Ok(issuer) = fs::read_to_string(self.dir.path().join("issuer")) {
            cmd.env("FREEHAND_AUTH_BASE", issuer);
        }
        cmd
    }
}

// One complete 1x1 PNG, shared by clipboard and local-file tests.
pub(super) const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

pub(super) fn png() -> Vec<u8> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    STANDARD.decode(PNG).unwrap()
}
