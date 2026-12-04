#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

use std::{
    ffi::OsStr,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use bitefoundry_runtime::{
    cli::{
        needs_multi_thread_runtime, run_with_adaptive_runtime, try_fast_help_or_version,
        JsonErrorEnvelope, DEFAULT_MULTI_THREAD_CMDS,
    },
    sanitize_terminal_inline,
};
use clap::Parser;
use workstack_cli::cli::{self, Cli};

const BIN_NAME: &str = "bitefoundry-workstack";

/// Global flags that consume the following argument (skipped when locating the subcommand).
const FLAGS_WITH_VALUE: &[&str] = &["--workspace", "-w", "--theme"];

/// WorkStack commands that run servers, the TUI, concurrent plugin pulls (`JoinSet` +
/// `tokio::process`), plugin handoffs, or network updates. Bare invocations (TUI) are always
/// multi-threaded by `needs_multi_thread_runtime`.
const WORKSTACK_MULTI_THREAD_CMDS: &[&str] = &["tui", "inbox", "plugins", "serve", "mcp", "update"];

fn wants_multi_thread_runtime<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let commands: Vec<&str> = DEFAULT_MULTI_THREAD_CMDS
        .iter()
        .chain(WORKSTACK_MULTI_THREAD_CMDS)
        .copied()
        .collect();
    needs_multi_thread_runtime(args, FLAGS_WITH_VALUE, &commands)
}

fn report_error(json: bool, err: &anyhow::Error) {
    if json {
        println!(
            "{}",
            JsonErrorEnvelope::from_anyhow("command_error", err).to_json_string()
        );
    } else {
        let message = format!("{err:#}");
        eprintln!("error: {}", sanitize_terminal_inline(&message));
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if let Some(version) = try_fast_help_or_version(&args, BIN_NAME, env!("CARGO_PKG_VERSION")) {
        println!("{version}");
        return ExitCode::SUCCESS;
    }

    let multi_thread = wants_multi_thread_runtime(&args);
    let json_requested = args.iter().any(|arg| arg == "--json");
    let failed = Arc::new(AtomicBool::new(false));
    let failed_flag = Arc::clone(&failed);

    // Parse inside the runtime closure so Windows debug builds get the 8 MiB stack guard for
    // clap's derived parser as well as the async command tree.
    let outcome = run_with_adaptive_runtime(multi_thread, move || async move {
        let parsed = Cli::parse();
        let json = parsed.json;
        if let Err(err) = cli::run(parsed).await {
            // The command already printed its own result (e.g. a JSON pull report).
            if !err.is::<cli::AlreadyReported>() {
                report_error(json, &err);
            }
            failed_flag.store(true, Ordering::Relaxed);
        }
        Ok(())
    });

    match outcome {
        Err(err) => {
            report_error(json_requested, &err);
            ExitCode::FAILURE
        }
        Ok(()) if failed.load(Ordering::Relaxed) => ExitCode::FAILURE,
        Ok(()) => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
mod tests {
    use super::{wants_multi_thread_runtime, BIN_NAME};

    #[test]
    fn tui_servers_and_process_spawning_commands_use_multi_thread_runtime() {
        for args in [
            vec![BIN_NAME],
            vec![BIN_NAME, "--demo"],
            vec![BIN_NAME, "-w", "work", "--no-nerd-fonts"],
            vec![BIN_NAME, "--theme=nord"],
            vec![BIN_NAME, "tui"],
            vec![BIN_NAME, "--workspace", "work", "inbox", "pull"],
            vec![BIN_NAME, "plugins", "open", "outlook"],
            vec![BIN_NAME, "serve", "--port", "9000"],
            vec![BIN_NAME, "mcp", "--read-only"],
            vec![BIN_NAME, "update", "--check"],
        ] {
            assert!(
                wants_multi_thread_runtime(&args),
                "expected multi-thread runtime for {args:?}"
            );
        }
    }

    #[test]
    fn short_cli_commands_use_current_thread_runtime() {
        for args in [
            vec![BIN_NAME, "focus"],
            vec![BIN_NAME, "--json", "tasks", "list"],
            vec![BIN_NAME, "-w", "inbox", "review"],
            vec![BIN_NAME, "--theme", "serve", "okr", "list"],
            vec![BIN_NAME, "report", "weekly"],
            vec![BIN_NAME, "doctor"],
            vec![BIN_NAME, "alias", "status"],
            vec![BIN_NAME, "--help"],
            vec![BIN_NAME, "-V"],
        ] {
            assert!(
                !wants_multi_thread_runtime(&args),
                "expected current-thread runtime for {args:?}"
            );
        }
    }
}
