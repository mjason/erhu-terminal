mod local_sessions;
#[cfg(feature = "embedded-zellij")]
use local_sessions::{distribution, running_sessions};
use local_sessions::{open_sessions, run_zellij};
mod cli;
mod file_command;
use cli::{cli, required};
use file_command::shell_file;
use std::ffi::OsStr;
use std::process::ExitCode;

use anyhow::Result;
use clap::ArgMatches;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    let result = match first.as_deref().and_then(OsStr::to_str) {
        Some("service" | "connect" | "remote-ls") => {
            let (command, args) = cli()
                .get_matches()
                .remove_subcommand()
                .expect("required subcommand");
            run_remote(&command, args)
        }
        Some("stats") => {
            let (_, args) = cli()
                .get_matches()
                .remove_subcommand()
                .expect("stats command");
            erhu_metrics::show(args.get_flag("once")).map(|()| 0)
        }
        Some("__stats-worker") => run_stats_worker(args),
        Some("__file") => shell_file(args),
        Some("__input-method") => input_method_signal(args),
        Some("sessions") => {
            let _ = cli().get_matches();
            open_sessions()
        }
        Some("--help" | "-h" | "--version" | "-V") if args.next().is_none() => {
            if first == Some("--help".into()) || first == Some("-h".into()) {
                let _ = cli().print_help();
                #[cfg(feature = "embedded-zellij")]
                println!("\nZellij commands include attach, ls (list-sessions), action and setup.");
            } else {
                println!("erhu {}", env!("CARGO_PKG_VERSION"));
            }
            Ok(0)
        }
        _ => run_zellij(),
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("erhu: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_stats_worker(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<i32> {
    let pid = args
        .next()
        .and_then(|pid| pid.to_str()?.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("missing metrics owner PID"))?;
    erhu_metrics::run_worker(pid)?;
    Ok(0)
}

fn input_method_signal(mut args: impl Iterator<Item = std::ffi::OsString>) -> Result<i32> {
    let state = args.next();
    let ascii = match state.as_deref().and_then(OsStr::to_str) {
        Some("ascii") => true,
        Some("restore") => false,
        _ => anyhow::bail!("invalid input method state"),
    };
    let scope = args
        .next()
        .and_then(|scope| scope.into_string().ok())
        .ok_or_else(|| anyhow::anyhow!("missing input method scope"))?;
    runtime()?.block_on(erhu_quic::input_method::signal(ascii, &scope))?;
    Ok(0)
}

fn run_remote(command: &str, mut args: ArgMatches) -> Result<i32> {
    let runtime = runtime()?;
    runtime.block_on(async {
        match command {
            "service" => run_service(args).await,
            "remote-ls" => {
                let list = erhu_quic::list_sessions(remote_connection(&mut args)).await?;
                for name in list.sessions {
                    println!("{name}");
                }
                Ok(0)
            }
            "connect" => {
                let open_preview = args.get_flag("open-preview");
                let config = erhu_quic::Connect {
                    remote: remote_connection(&mut args),
                    session: required(&mut args, "session"),
                    name: args.remove_one("name"),
                    input_method_hook: args.remove_one("input-method-hook"),
                    takeover: args.get_flag("takeover"),
                    files: erhu_quic::files::ClientOptions {
                        receive_dir: args.remove_one("receive-dir"),
                        upload: args.remove_one("upload"),
                        open_preview,
                    },
                };
                erhu_quic::connect(config).await
            }
            _ => unreachable!("only remote commands reach this dispatcher"),
        }
    })
}

fn remote_connection(args: &mut ArgMatches) -> erhu_quic::Remote {
    erhu_quic::Remote {
        host: required(args, "host"),
        port: required(args, "port"),
        ca: required(args, "ca"),
        token_file: required(args, "token-file"),
    }
}

#[cfg(feature = "embedded-zellij")]
async fn run_service(mut args: ArgMatches) -> Result<i32> {
    let config = erhu_quic::Service {
        listen: required(&mut args, "listen"),
        cert: required(&mut args, "cert"),
        key: required(&mut args, "key"),
        token_file: required(&mut args, "token-file"),
    };
    zellij_utils::distribution::set_distribution(distribution()?)?;
    erhu_quic::serve(config, std::env::current_exe()?, running_sessions).await?;
    Ok(0)
}

#[cfg(not(feature = "embedded-zellij"))]
async fn run_service(_args: ArgMatches) -> Result<i32> {
    anyhow::bail!("service requires a build with the embedded-zellij feature")
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}
