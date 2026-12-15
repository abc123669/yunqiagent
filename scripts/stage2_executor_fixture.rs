// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

// Isolated test fixture for the Codex JSONL adapter. No network or real credentials.
use std::{env, fs, io::Read, thread, time::Duration};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--version") {
        println!("codex-cli 0.150.0");
        return;
    }
    if args.first().is_some_and(|arg| arg == "login") {
        println!("Logged in using ChatGPT");
        return;
    }
    if args.iter().any(|arg| arg == "--help") {
        println!("exec --json --sandbox --model --resume");
        return;
    }
    let mut instruction = String::new();
    std::io::stdin().read_to_string(&mut instruction).unwrap();
    use std::io::Write;
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("execution-count.txt")
            .unwrap(),
        "executed"
    )
    .unwrap();
    println!(r#"{{"type":"thread.started","thread_id":"fixture-session"}}"#);
    let seconds = if instruction.contains("running-stop") {
        20
    } else {
        7
    };
    thread::sleep(Duration::from_secs(seconds));
    fs::write("proof.txt", "isolated adapter fixture").unwrap();
    println!(
        r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"fixture completed"}}}}"#
    );
    println!(r#"{{"type":"turn.completed"}}"#);
}
