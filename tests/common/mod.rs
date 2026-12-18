//! Shared helpers for the integration tests: a throwaway HOME + working
//! directory per test and a command builder for the real binary.
#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(1);

pub struct Workspace {
    pub root: PathBuf,
    pub home: PathBuf,
    pub cwd: PathBuf,
}

impl Workspace {
    pub fn new(tag: &str) -> Workspace {
        let root = std::env::temp_dir().join(format!(
            "ccrs-p2-{}-{}-{}",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let cwd = root.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Workspace { root, home, cwd }
    }

    pub fn write(&self, rel: &str, content: &str) {
        let path = self.cwd.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
    }

    pub fn write_home(&self, rel: &str, content: &str) {
        let path = self.home.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
    }

    pub fn command(&self, server_url: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_claude-code-rs"));
        cmd.args(args);
        cmd.env("HOME", &self.home);
        cmd.env("CLAUDE_CODE_RS_BASE_URL", server_url);
        cmd.env("ANTHROPIC_API_KEY", "***");
        for key in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_RS_HOME",
            "ANTHROPIC_MODEL",
            "CLAUDE_CODE_RS_OAUTH_URL",
            "TAVILY_API_KEY",
            "BRAVE_SEARCH_API_KEY",
            "CLAUDE_CODE_RS_WEBSEARCH_URL",
        ] {
            cmd.env_remove(key);
        }
        cmd.current_dir(&self.cwd);
        cmd
    }

    pub fn run(&self, server_url: &str, args: &[&str]) -> Output {
        self.command(server_url, args).output().expect("binary runs")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

pub fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// Path of a compiled example binary. `cargo test` compiles examples only when
/// they are requested (or already built), so build the example on demand.
pub fn example_binary(name: &str) -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Walk up from the test executable to the cargo target dir and look in its
    // `examples/` directory; the test binary's place varies with the cargo layout
    // (target/<profile>/deps or target/<profile>/build/<crate>/<hash>/out).
    let mut dir = std::env::current_exe().expect("test exe path");
    for _ in 0..8 {
        if !dir.pop() {
            break;
        }
        let mut candidate = dir.join("examples").join(name);
        if cfg!(windows) {
            candidate.set_extension("exe");
        }
        if candidate.is_file() {
            return candidate;
        }
    }
    let status = Command::new("cargo")
        .args(["build", "--locked", "--example", name])
        .current_dir(&manifest)
        .status()
        .expect("run cargo build --example");
    assert!(status.success(), "cargo build --example {name} failed");
    let mut built = manifest.join("target").join("debug").join("examples").join(name);
    if cfg!(windows) {
        built.set_extension("exe");
    }
    assert!(built.is_file(), "built example {name} missing at {}", built.display());
    built
}
