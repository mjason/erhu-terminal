use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use std::{net::SocketAddr, path::PathBuf};

pub(super) fn cli() -> Command {
    Command::new("erhu")
        .version(env!("CARGO_PKG_VERSION"))
        .about("A Zellij distribution with QUIC remote access")
        .subcommand_required(true)
        .subcommand(
            Command::new("stats")
                .about("Show this machine's CPU, memory, and GPU usage")
                .arg(flag("once", "Print one sample and exit")),
        )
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

pub(super) fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .help(help)
        .action(ArgAction::SetTrue)
}

pub(super) fn optional_path(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .help(help)
        .value_parser(value_parser!(PathBuf))
}

fn file(name: &'static str, help: &'static str) -> Arg {
    optional_path(name, help).required(true)
}

pub(super) fn required<T: Send + Sync + Clone + 'static>(args: &mut ArgMatches, name: &str) -> T {
    args.remove_one(name)
        .expect("required by the CLI definition")
}
