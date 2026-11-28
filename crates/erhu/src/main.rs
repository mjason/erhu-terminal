mod codex;

use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};

fn cli() -> Command {
    Command::new("erhu")
        .version(env!("CARGO_PKG_VERSION"))
        .about("A Zellij distribution with QUIC remote access")
        .subcommand_required(true)
        .subcommand(
            Command::new("stats")
                .about("Show this machine's CPU, memory, and GPU usage")
                .arg(flag("once", "Print one sample and exit")),
        )
        .subcommand(Command::new("codex").about("Open Codex or manage its App Server"))
        .subcommand(Command::new("sessions").about("Open the interactive session manager"))
        .subcommand(
            Command::new("service")
                .about("Run the QUIC service in the foreground")
                .arg(
                    Arg::new("listen")
                        .long("listen")
                        .default_value("127.0.0.1:28473")
                        .value_parser(value_parser!(SocketAddr)),
                )
                .arg(file("cert", "Server certificate chain in PEM"))
                .arg(file("key", "Server private key in PEM"))
                .arg(file("token-file", "File containing the access token")),
        )
        .subcommand(remote_args(
            Command::new("remote-ls").about("List running sessions on an Erhu service"),
        ))
        .subcommand(
            remote_args(Command::new("connect").about("Attach to a remote Erhu session over QUIC"))
                .arg(
                    Arg::new("session")
                        .default_value(erhu_quic::MAIN_SESSION)
                        .help("Existing session on the service host"),
                )
                .arg(
                    Arg::new("name")
                        .long("name")
                        .help("Client name for remote --to routing"),
                )
                .arg(optional_path(
                    "receive-dir",
                    "Directory for incoming downloads",
                ))
                .arg(optional_path(
                    "upload",
                    "File or directory to send on the next upload request",
                ))
                .arg(flag(
                    "open-preview",
                    "Open authorized previews in the local browser",
                ))
                .arg(flag(
                    "takeover",
                    "Detach other Erhu remote clients in the same session",
                ))
                .arg(optional_path(
                    "input-method-hook",
                    "Run a local hook for SPC input method changes",
                )),
        )
}

fn remote_args(command: Command) -> Command {
    command
        .arg(
            Arg::new("host")
                .required(true)
                .help("DNS name or IP in the service certificate"),
        )
        .arg(
            Arg::new("port")
                .long("port")
                .default_value("28473")
                .value_parser(value_parser!(u16).range(1..)),
        )
        .arg(file("ca", "Trusted CA certificates in PEM"))
        .arg(file("token-file", "File containing the access token"))
}

fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .help(help)
        .action(ArgAction::SetTrue)
}

fn optional_path(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .help(help)
        .value_parser(value_parser!(PathBuf))
}

fn file(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .help(help)
        .required(true)
        .value_parser(value_parser!(PathBuf))
}

fn main() -> ExitCode {
    let mut args = std::env::args_os();
    let alias = args
        .next()
        .as_deref()
        .and_then(|value| std::path::Path::new(value).file_name())
        == Some(OsStr::new("erhu-codex"));
    let first = if alias {
        Some("codex".into())
    } else {
        args.next()
    };
    let result = match first.as_deref().and_then(OsStr::to_str) {
        Some("codex") => codex::run(args),
        Some("__codex-inspect") => codex::inspect(),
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
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(erhu_quic::input_method::signal(ascii, &scope))?;
    Ok(0)
}

#[cfg(feature = "embedded-zellij")]
fn open_sessions() -> Result<i32> {
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new(std::env::current_exe()?);
    if std::env::var_os("ZELLIJ_PANE_ID").is_some() {
        command.args([
            "action",
            "launch-or-focus-plugin",
            "--floating",
            "--move-to-focused-tab",
            "--configuration",
            "session_manager=true",
            "--",
            "zellij:erhu-spc-menu",
        ]);
    } else {
        command.args(["--new-session-with-layout", "erhu-sessions"]);
    }
    Err(command.exec().into())
}

#[cfg(not(feature = "embedded-zellij"))]
fn open_sessions() -> Result<i32> {
    anyhow::bail!("session management requires a build with the embedded-zellij feature")
}

fn run_remote(command: &str, mut args: ArgMatches) -> Result<i32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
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

fn shell_file(args: impl Iterator<Item = std::ffi::OsString>) -> Result<i32> {
    use std::os::unix::process::CommandExt;

    use anyhow::Context;
    use erhu_quic::files::{Action, ShellRequest, request, socket_path};

    let mut args = Command::new("erhu file")
        .arg(
            Arg::new("action")
                .required(true)
                .value_parser(["get", "put", "preview"]),
        )
        .arg(
            Arg::new("path")
                .required(true)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(Arg::new("to").long("to").help("Receiving client ID"))
        .arg(flag(
            "sudo",
            "Run this operation through the remote terminal's sudo",
        ))
        .arg(flag("overwrite", "Replace an existing file on upload"))
        .arg(optional_path("socket", "").hide(true))
        .arg(Arg::new("session").long("session").hide(true))
        .get_matches_from(std::iter::once("erhu file".into()).chain(args));
    let action: String = required(&mut args, "action");
    let path: PathBuf = required(&mut args, "path");
    let target: Option<String> = args.remove_one("to");
    let session = args
        .remove_one("session")
        .or_else(|| std::env::var("ZELLIJ_SESSION_NAME").ok())
        .context("run this command from an Erhu pane")?;
    let socket = match args
        .remove_one("socket")
        .or_else(|| std::env::var_os("ERHU_FILE_SOCKET").map(PathBuf::from))
    {
        Some(path) => path,
        None => socket_path()?,
    };
    let overwrite = args.get_flag("overwrite");
    anyhow::ensure!(!overwrite || action == "put", "--overwrite is for erhu-put");
    let path = std::path::absolute(path)?;
    if args.get_flag("sudo") {
        let mut child = std::process::Command::new("sudo");
        child
            .arg("--")
            .arg(std::env::current_exe()?)
            .args(["__file", &action, "--session", &session, "--socket"])
            .arg(&socket);
        if let Some(target) = &target {
            child.args(["--to", target]);
        }
        if overwrite {
            child.arg("--overwrite");
        }
        return Err(child.arg("--").arg(&path).exec().into());
    }
    let action = match action.as_str() {
        "get" => Action::Get,
        "put" => Action::Put,
        "preview" => Action::Preview,
        _ => unreachable!("validated by clap"),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let mut hangup = signal(SignalKind::hangup())?;
            let transfer = request(ShellRequest {
                action,
                path,
                session,
                target,
                socket,
                overwrite,
            });
            tokio::select! {
                result = transfer => result.map(|()| 0),
                _ = interrupt.recv() => Ok(130),
                _ = terminate.recv() => Ok(143),
                _ = hangup.recv() => Ok(129),
            }
        })
}

fn required<T: Send + Sync + Clone + 'static>(args: &mut ArgMatches, name: &str) -> T {
    args.remove_one(name)
        .expect("required by the CLI definition")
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

#[cfg(feature = "embedded-zellij")]
fn run_zellij() -> Result<i32> {
    protect_main_session()?;
    let executable = std::env::current_exe()?;
    // The Zellij server has not started any threads. Its WASI plugins inherit this path.
    unsafe { std::env::set_var("ERHU_EXECUTABLE", executable) };
    if let Some(path) = std::env::var_os(erhu_quic::session_status::SOCKET_ENV) {
        // The attach process has not started any threads yet. Keep the private
        // reporting socket out of servers and shells it may subsequently spawn.
        unsafe { std::env::remove_var(erhu_quic::session_status::SOCKET_ENV) };
        erhu_quic::session_status::report(std::path::Path::new(&path))?;
    }
    zellij::run(distribution()?);
    Ok(0)
}

#[cfg(feature = "embedded-zellij")]
fn running_sessions() -> Result<Vec<String>> {
    Ok(zellij_utils::sessions::get_sessions()
        .map_err(std::io::Error::from)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

#[cfg(feature = "embedded-zellij")]
fn protect_main_session() -> Result<()> {
    use clap::Parser;
    use zellij_utils::cli::{CliAction, CliArgs, Command, Sessions};

    let Ok(args) = CliArgs::try_parse() else {
        return Ok(());
    };
    match args.command {
        Some(Command::Sessions(
            Sessions::KillSession { target_session }
            | Sessions::DeleteSession { target_session, .. },
        )) if target_session.as_deref() == Some(erhu_quic::MAIN_SESSION) => {
            anyhow::bail!("main is managed by Erhu and cannot be stopped or deleted")
        }
        Some(Command::Sessions(
            Sessions::KillAllSessions { .. } | Sessions::DeleteAllSessions { .. },
        )) => {
            anyhow::bail!("main is protected; stop or delete individual sessions in erhu sessions")
        }
        Some(Command::Action(action)) => {
            if let CliAction::RenameSession { name } = *action {
                let current = args
                    .session
                    .or_else(|| std::env::var("ZELLIJ_SESSION_NAME").ok());
                anyhow::ensure!(
                    name != erhu_quic::MAIN_SESSION
                        && current.as_deref() != Some(erhu_quic::MAIN_SESSION),
                    "main is managed by Erhu and cannot be renamed"
                );
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(feature = "embedded-zellij")]
fn distribution() -> Result<zellij::Distribution> {
    let bin = erhu_quic::files::install_commands(&std::env::current_exe()?)?;
    let socket = erhu_quic::files::socket_path()?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let inherited = std::env::split_paths(&path).filter(|path| path != &bin);
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(inherited))?;
    let config = format!(
        "{}\nenv {{\n    PATH {:?}\n    ERHU_FILE_SOCKET {:?}\n}}\n",
        include_str!("../assets/config.kdl"),
        path,
        socket
    );
    Ok(zellij::Distribution::new("erhu", env!("CARGO_PKG_VERSION"))
        .with_display_name("Erhu")
        .with_config(Box::leak(config.into_boxed_str()))
        .with_layout(zellij::DistributionLayout::new(
            "erhu",
            include_str!("../assets/layout.kdl"),
        ))
        .with_layout(zellij::DistributionLayout::new(
            "erhu-sessions",
            include_str!("../assets/sessions.kdl"),
        ))
        .with_plugin("erhu-spc", include_bytes!(env!("ERHU_SPC_LAUNCHER_WASM")))
        .with_plugin("erhu-spc-menu", include_bytes!(env!("ERHU_SPC_WASM")))
        .with_plugin(
            "zjstatus",
            include_bytes!("../assets/vendor/zjstatus-v0.25.0-erhu.wasm"),
        ))
}

#[cfg(not(feature = "embedded-zellij"))]
fn run_zellij() -> Result<i32> {
    anyhow::bail!("local sessions require a build with the embedded-zellij feature")
}
