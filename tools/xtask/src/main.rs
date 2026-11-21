//! Gate and packaging entry point (`cargo xtask <cmd>`).
//!
//! Gate ownership is `docs/design/gates.md`; the crate boundary table parsed by
//! [`arch`] is `docs/design/interfaces.md` §1. A gate that is not implemented
//! exits non-zero: an unimplemented check must never look like a passing one.
//!
//! REF: docs/design/interfaces.md §8, docs/design/gates.md

mod arch;
mod docs;
mod hil;
mod lint;
mod repo;
mod selftest;

use std::process::ExitCode;

use repo::Repo;

const GATES: &[&str] = &[
    "arch", "docs", "lint", "hil", "test", "ipc", "smoke", "size", "selftest",
];

fn main() -> ExitCode {
    let mut root = None;
    let mut command = None;
    let mut rest = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => match args.next() {
                Some(value) => root = Some(value.into()),
                None => {
                    eprintln!("xtask: --root needs a directory");
                    return ExitCode::FAILURE;
                }
            },
            "--help" | "-h" => {
                usage();
                return ExitCode::SUCCESS;
            }
            _ if command.is_none() => command = Some(arg),
            _ => rest.push(arg),
        }
    }

    let command = match command {
        Some(c) => c,
        None => {
            usage();
            return ExitCode::FAILURE;
        }
    };
    if !GATES.contains(&command.as_str()) {
        eprintln!(
            "xtask: unknown gate `{command}`; known gates: {}",
            GATES.join(", ")
        );
        return ExitCode::FAILURE;
    }

    let repo = match Repo::open(root) {
        Ok(repo) => repo,
        Err(error) => {
            eprintln!("xtask: {error}");
            return ExitCode::FAILURE;
        }
    };

    let result = match command.as_str() {
        "arch" => arch::run(&repo),
        "docs" => docs::run(&repo, &rest),
        "lint" => lint::run(&repo, &rest),
        "hil" => hil::run(&repo, &rest),
        "test" => run_cargo(&repo, &["test", "--workspace"]),
        "selftest" => selftest::run(&repo),
        // REF: docs/design/interfaces.md §8 defines these gates; an unimplemented one must fail.
        "ipc" | "smoke" | "size" => Err(format!(
            "gate `{command}` is not implemented (docs/design/gates.md).\n\
             This is a FAILURE, not a pass: no check ran."
        )),
        other => Err(format!("unknown gate `{other}`")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask {command}: FAILED\n{error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() {
    eprintln!(
        "usage: cargo xtask [--root DIR] <{}>\n\
         \n\
         arch                 dependency and internal-module directions\n\
         docs [--check|--write]  generated FEATURE_MAP and design links\n\
         lint [--base REF]    TODO format, history comments, new-code comments\n\
         hil [--base REF] [--status S] [--evidence TEXT] [--allow-not-run]\n\
         test                 host `cargo test --workspace`\n\
         selftest             mutate a temp copy and prove each gate goes red",
        GATES.join("|")
    );
}

fn run_cargo(repo: &Repo, args: &[&str]) -> Result<(), String> {
    let status = std::process::Command::new("cargo")
        .args(args)
        .current_dir(repo.root())
        .status()
        .map_err(|error| format!("cannot run `cargo {}`: {error}", args.join(" ")))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`cargo {}` exited with {status}", args.join(" ")))
    }
}
