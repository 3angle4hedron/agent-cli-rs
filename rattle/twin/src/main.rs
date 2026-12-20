//! CLI twin of the Rattle `claude-code-policy` binary: identical commands, output and exit codes.

mod policy;

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

const USAGE: &str = "usage: claude-code-policy <mode TEXT|rule TEXT|kind TOOL|shell SPEC COMMAND|host SPEC HOST|path SPEC TARGET CWD HOME|evaluate MODE TOOL TARGET CWD HOME ALLOW DENY|selftest>\n";

fn print_usage(out: &mut io::Stdout) -> io::Result<()> {
    out.write_all(USAGE.as_bytes())?;
    out.flush()
}

fn write_line(out: &mut io::Stdout, text: &str) -> io::Result<()> {
    out.write_all(text.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

fn match_line(out: &mut io::Stdout, hit: bool) -> io::Result<()> {
    if hit {
        write_line(out, "match")
    } else {
        write_line(out, "nomatch")
    }
}

fn main() -> io::Result<ExitCode> {
    let args: Vec<String> = env::args().collect();
    let mut out = io::stdout();
    if args.len() < 2 {
        print_usage(&mut out)?;
        return Ok(ExitCode::from(2));
    }
    let cmd = args[1].as_str();
    if cmd == "mode" {
        if args.len() != 3 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        write_line(&mut out, &policy::mode_parse(&args[2]))?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "rule" {
        if args.len() != 3 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        write_line(&mut out, &policy::parse_rule(&args[2]))?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "kind" {
        if args.len() != 3 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        write_line(&mut out, policy::tool_kind(&args[2]))?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "shell" {
        if args.len() != 4 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        match_line(&mut out, policy::matches_shell(&args[2], &args[3]))?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "host" {
        if args.len() != 4 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        match_line(&mut out, policy::matches_host(&args[2], &args[3]))?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "path" {
        if args.len() != 6 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        match_line(&mut out, policy::matches_path(&args[2], &args[3], &args[4], &args[5]))?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "evaluate" {
        if args.len() != 9 {
            print_usage(&mut out)?;
            return Ok(ExitCode::from(2));
        }
        let res = policy::evaluate(&args[2], &args[3], &args[4], &args[5], &args[6], &args[7], &args[8]);
        write_line(&mut out, &res)?;
        Ok(ExitCode::SUCCESS)
    } else if cmd == "selftest" {
        let checks = policy::selftest();
        let mut passed = 0;
        let mut failed = 0;
        for (name, ok) in checks.iter() {
            if *ok {
                let line = format!("PASS {name}");
                write_line(&mut out, &line)?;
                passed += 1;
            } else {
                let line = format!("FAIL {name}");
                write_line(&mut out, &line)?;
                failed += 1;
            }
        }
        let summary = format!("vectors: {passed} passed, {failed} failed, {} total", passed + failed);
        write_line(&mut out, &summary)?;
        if failed == 0 {
            Ok(ExitCode::SUCCESS)
        } else {
            Ok(ExitCode::from(1))
        }
    } else {
        print_usage(&mut out)?;
        Ok(ExitCode::from(2))
    }
}
