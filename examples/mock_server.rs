//! Scripted mock Anthropic Messages API server, for the demo and manual tests.
//!
//! Usage:
//!   cargo run --example mock_server -- --script script.json [--port 0]
//!       [--max-requests N] [--requests requests.jsonl] [--ready-file path]
//!
//! `script.json` holds a JSON array of response objects; the server answers
//! with the next one for each `POST /v1/messages` and repeats the last after
//! the script runs out. With `--max-requests N` it exits after answering N
//! requests; `--ready-file` receives the base URL once the socket is bound.
//! Nothing here talks to the real API.

use claude_code_rs::mock::MockServer;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

struct Options {
    script: PathBuf,
    port: u16,
    max_requests: usize,
    requests_log: Option<PathBuf>,
    ready_file: Option<PathBuf>,
}

fn parse_args() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let mut script: Option<PathBuf> = None;
    let mut port: u16 = 0;
    let mut max_requests: usize = 0;
    let mut requests_log: Option<PathBuf> = None;
    let mut ready_file: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--script" => script = Some(PathBuf::from(args.next().ok_or("--script needs a path")?)),
            "--port" => {
                port = args
                    .next()
                    .ok_or("--port needs a number")?
                    .parse()
                    .map_err(|_| "--port must be a number".to_string())?
            }
            "--max-requests" => {
                max_requests = args
                    .next()
                    .ok_or("--max-requests needs a number")?
                    .parse()
                    .map_err(|_| "--max-requests must be a number".to_string())?
            }
            "--requests" => requests_log = Some(PathBuf::from(args.next().ok_or("--requests needs a path")?)),
            "--ready-file" => ready_file = Some(PathBuf::from(args.next().ok_or("--ready-file needs a path")?)),
            "-h" | "--help" => {
                println!("usage: mock_server --script FILE [--port N] [--max-requests N] [--requests FILE] [--ready-file FILE]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Options {
        script: script.ok_or("missing --script FILE")?,
        port,
        max_requests,
        requests_log,
        ready_file,
    })
}

fn main() {
    let options = match parse_args() {
        Ok(options) => options,
        Err(err) => {
            eprintln!("mock_server: {err}");
            std::process::exit(2);
        }
    };
    let text = match std::fs::read_to_string(&options.script) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("mock_server: cannot read {}: {err}", options.script.display());
            std::process::exit(1);
        }
    };
    let responses: Vec<Value> = match serde_json::from_str(&text) {
        Ok(Value::Array(list)) => list,
        Ok(_) => {
            eprintln!(
                "mock_server: {} must contain a JSON array of responses",
                options.script.display()
            );
            std::process::exit(1);
        }
        Err(err) => {
            eprintln!("mock_server: {} is not valid JSON: {err}", options.script.display());
            std::process::exit(1);
        }
    };
    let mut server = match MockServer::start_with(
        responses,
        options.max_requests,
        options.requests_log.clone(),
        options.port,
    ) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("mock_server: cannot bind 127.0.0.1:{}: {err}", options.port);
            std::process::exit(1);
        }
    };
    if let Some(path) = &options.ready_file {
        if let Err(err) = std::fs::write(path, format!("{}\n", server.url)) {
            eprintln!("mock_server: cannot write {}: {err}", path.display());
            std::process::exit(1);
        }
    }
    println!(
        "mock Anthropic Messages API on {} (script {} responses)",
        server.url,
        match std::fs::read_to_string(&options.script) {
            Ok(t) => serde_json::from_str::<Vec<Value>>(&t).map(|v| v.len()).unwrap_or(0),
            Err(_) => 0,
        }
    );
    use std::io::Write;
    let _ = std::io::stdout().flush();

    if options.max_requests > 0 {
        let ok = server.wait_for(options.max_requests, Duration::from_secs(120));
        if !ok {
            eprintln!(
                "mock_server: timed out waiting for {} request(s) (saw {})",
                options.max_requests,
                server.request_count()
            );
        }
        println!("mock server handled {} request(s)", server.request_count());
        server.shutdown();
    } else {
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
}
