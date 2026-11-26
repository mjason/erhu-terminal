use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Arg, ArgMatches, Command, value_parser};

fn cli() -> Command {
    Command::new("erhu")
        .version(env!("CARGO_PKG_VERSION"))
        .about("A Zellij distribution with QUIC remote access")
        .subcommand_required(true)
        .subcommand(
            Command::new("service")
                .about("Run the QUIC service in the foreground")
                .arg(
                    Arg::new("listen")
                        .long("listen")
                        .default_value("127.0.0.1:4433")
                        .value_parser(value_parser!(SocketAddr)),
                )
                .arg(file("cert", "Server certificate chain in PEM"))
                .arg(file("key", "Server private key in PEM"))
                .arg(file("token-file", "File containing the access token")),
        )
        .subcommand(
            Command::new("connect")
                .about("Attach to a remote Zellij session over QUIC")
                .arg(
                    Arg::new("host")
                        .required(true)
                        .help("DNS name or IP in the service certificate"),
                )
                .arg(
                    Arg::new("session")
                        .required(true)
                        .help("Existing session on the service host"),
                )
                .arg(
                    Arg::new("port")
                        .long("port")
                        .default_value("4433")
                        .value_parser(value_parser!(u16).range(1..)),
                )
                .arg(file("ca", "Trusted CA certificates in PEM"))
                .arg(file("token-file", "File containing the access token")),
        )
}

fn file(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .help(help)
        .required(true)
        .value_parser(value_parser!(PathBuf))
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    let result = match first.as_deref().and_then(OsStr::to_str) {
        Some("service" | "connect") => {
            let (command, args) = cli()
                .get_matches()
                .remove_subcommand()
                .expect("required subcommand");
            run_remote(&command, args)
        }
        Some("--help" | "-h" | "--version" | "-V") if args.next().is_none() => {
            if first == Some("--help".into()) || first == Some("-h".into()) {
                let _ = cli().print_help();
                #[cfg(feature = "embedded-zellij")]
                println!("\nZellij commands include attach, list-sessions, action and setup.");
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

fn run_remote(command: &str, mut args: ArgMatches) -> Result<i32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match command {
            "service" => run_service(args).await,
            "connect" => {
                let config = erhu_quic::Connect {
                    host: required(&mut args, "host"),
                    port: required(&mut args, "port"),
                    session: required(&mut args, "session"),
                    ca: required(&mut args, "ca"),
                    token_file: required(&mut args, "token-file"),
                };
                erhu_quic::connect(config).await
            }
            _ => unreachable!("only remote commands reach this dispatcher"),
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
    erhu_quic::serve(config, std::env::current_exe()?).await?;
    Ok(0)
}

#[cfg(not(feature = "embedded-zellij"))]
async fn run_service(_args: ArgMatches) -> Result<i32> {
    anyhow::bail!("service requires a build with the embedded-zellij feature")
}

#[cfg(feature = "embedded-zellij")]
fn run_zellij() -> Result<i32> {
    zellij::run(
        zellij::Distribution::new("erhu", env!("CARGO_PKG_VERSION"))
            .with_display_name("Erhu")
            .with_config(include_str!("../assets/config.kdl"))
            .with_layout(zellij::DistributionLayout::new(
                "erhu",
                include_str!("../assets/layout.kdl"),
            ))
            .with_plugin("erhu-spc", include_bytes!(env!("ERHU_SPC_LAUNCHER_WASM")))
            .with_plugin("erhu-spc-menu", include_bytes!(env!("ERHU_SPC_WASM")))
            .with_plugin(
                "zjstatus",
                include_bytes!("../assets/vendor/zjstatus-v0.25.0-erhu.wasm"),
            ),
    );
    Ok(0)
}

#[cfg(not(feature = "embedded-zellij"))]
fn run_zellij() -> Result<i32> {
    anyhow::bail!("local sessions require a build with the embedded-zellij feature")
}
