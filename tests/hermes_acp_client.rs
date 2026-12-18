//! Hermes ACPClient integration check: drive `claude-code-rs acp` through
//! Hermes' own `agent.acp_client.ACPClient` (the real provider plugin) when a
//! Hermes checkout is importable; otherwise the test skips cleanly.

use claude_code_rs::mock::{self, MockServer};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ccrs-hermes-acp-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    root.canonicalize().unwrap()
}

fn hermes_checkout() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let repo = Path::new(&home).join(".hermes").join("hermes-agent");
    if repo.join("agent").join("acp_client.py").is_file() {
        Some(repo)
    } else {
        None
    }
}

fn python_for(repo: &Path) -> Option<PathBuf> {
    let venv = repo.join(".venv").join("bin").join("python");
    if venv.is_file() {
        return Some(venv);
    }
    None
}

#[test]
fn hermes_acp_client_handshake_and_prompt_against_mock() {
    let Some(repo) = hermes_checkout() else {
        eprintln!("skipping: Hermes checkout not importable on this machine");
        return;
    };
    let Some(python) = python_for(&repo) else {
        eprintln!("skipping: Hermes .venv python not found");
        return;
    };
    let root = workspace("client");
    let home = root.join("home");
    let work = root.join("work");
    let server = MockServer::start(vec![
        mock::tool_use_response(&[(
            "toolu_1",
            "Bash",
            json!({"command": "printf 'hermes-acp-ok\\n' > hermes-ok.txt"}),
        )]),
        mock::text_response("Hermes ACPClient handshake OK"),
    ])
    .unwrap();

    let script = r#"
import json, os, sys
bin_path, url, cwd, home = sys.argv[1:5]
repo = os.path.join(os.environ["HERMES_HOME"], "hermes-agent")
sys.path.insert(0, repo)
from providers import get_provider_profile
profile = get_provider_profile("claude-code-rs")
if profile is None:
    print(json.dumps({"skipped": True}))
    sys.exit(0)
client = profile.create_client(acp_cwd=cwd)
base_env = client._subprocess_env
def isolated_env():
    env = base_env()
    env["CLAUDE_CODE_RS_BASE_URL"] = url
    env["ANTHROPIC_API_KEY"] = "test-key"
    env["CLAUDE_CODE_RS_HOME"] = os.path.join(home, ".claude-code-rs")
    env["HOME"] = home
    return env
client._subprocess_env = isolated_env
models = client.list_models(timeout_seconds=10.0)
completion = client.chat.completions.create(
    model="haiku",
    messages=[{"role": "user", "content": "do it"}],
)
print(json.dumps({
    "models": models,
    "content": completion.choices[0].message.content,
    "finish_reason": completion.choices[0].finish_reason,
}))
"#;

    let output = Command::new(&python)
        .arg("-c")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_claude-code-rs"))
        .arg(&server.url)
        .arg(&work)
        .arg(&home)
        .env("HERMES_HOME", repo.parent().unwrap())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("CLAUDE_CODE_RS_BASE_URL", &server.url)
        .env("ANTHROPIC_API_KEY", "test-key")
        .output()
        .expect("run Hermes python");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "Hermes ACPClient run failed\nstdout: {stdout}\nstderr: {stderr}"
    );
    let last = stdout.trim().lines().last().unwrap_or("");
    let result: Value = serde_json::from_str(last)
        .unwrap_or_else(|err| panic!("bad JSON from Hermes check ({err}): {stdout}\nstderr: {stderr}"));
    if result["skipped"] == true {
        eprintln!("skipping: claude-code-rs provider plugin not installed for Hermes");
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    assert_eq!(result["models"], json!(["sonnet", "opus", "haiku", "fable"]));
    assert_eq!(result["content"], "Hermes ACPClient handshake OK");
    assert_eq!(result["finish_reason"], "stop");
    let transcript_root = home.join(".claude-code-rs");
    assert!(
        transcript_root.exists(),
        "transcript dir: {}",
        transcript_root.display()
    );
    assert_eq!(
        std::fs::read_to_string(work.join("hermes-ok.txt")).unwrap(),
        "hermes-acp-ok\n"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "stderr: {stderr}");
    assert_eq!(requests[0].body["model"], "claude-haiku-5-5");
    let _ = std::fs::remove_dir_all(&root);
}
