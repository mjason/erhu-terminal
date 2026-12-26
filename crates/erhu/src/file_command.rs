use crate::cli::{flag, optional_path, required};
use anyhow::Result;
use clap::{Arg, Command, value_parser};
use std::path::PathBuf;

pub(super) fn shell_file(args: impl Iterator<Item = std::ffi::OsString>) -> Result<i32> {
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
        .arg(
            Arg::new("pane")
                .long("pane")
                .value_parser(value_parser!(u32))
                .hide(true),
        )
        .get_matches_from(std::iter::once("erhu file".into()).chain(args));
    let action: String = required(&mut args, "action");
    let path: PathBuf = required(&mut args, "path");
    let target: Option<String> = args.remove_one("to");
    let session = args
        .remove_one("session")
        .or_else(|| std::env::var("ZELLIJ_SESSION_NAME").ok())
        .context("run this command from an Erhu pane")?;
    let pane = args
        .remove_one::<u32>("pane")
        .or_else(|| std::env::var("ZELLIJ_PANE_ID").ok()?.parse().ok());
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
        if let Some(pane) = pane {
            child.args(["--pane", &pane.to_string()]);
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
    crate::runtime()?.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let transfer = request(ShellRequest {
            action,
            path,
            session,
            pane,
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

pub(super) fn shell_web(args: impl Iterator<Item = std::ffi::OsString>) -> Result<i32> {
    use anyhow::Context;
    use erhu_quic::files::{WebOutput, WebRequest, socket_path, web_request};
    use std::io::Write;

    let mut args = Command::new("erhu-web")
        .about("Inspect or drive the active ErhuX web preview from the remote terminal")
        .arg(Arg::new("cmd").required(true).value_parser([
            "screenshot",
            "console",
            "dom",
            "eval",
            "open",
            "annotations",
        ]))
        .arg(Arg::new("arg").help("Optional selector, JS script, or URL/port"))
        .arg(
            Arg::new("out")
                .long("out")
                .value_parser(value_parser!(PathBuf))
                .help("Output file path for screenshot"),
        )
        .arg(Arg::new("to").long("to").help("Target client ID"))
        .arg(optional_path("socket", "").hide(true))
        .arg(Arg::new("session").long("session").hide(true))
        .arg(
            Arg::new("pane")
                .long("pane")
                .value_parser(value_parser!(u32))
                .hide(true),
        )
        .get_matches_from(std::iter::once("erhu-web".into()).chain(args));

    let cmd: String = required(&mut args, "cmd");
    let arg: Option<String> = args.remove_one("arg");
    let out_path: Option<PathBuf> = args.remove_one("out");
    let target: Option<String> = args.remove_one("to");
    let session = args
        .remove_one("session")
        .or_else(|| std::env::var("ZELLIJ_SESSION_NAME").ok())
        .context("run this command from an Erhu pane")?;
    let pane = args
        .remove_one::<u32>("pane")
        .or_else(|| std::env::var("ZELLIJ_PANE_ID").ok()?.parse().ok());
    let socket = match args
        .remove_one("socket")
        .or_else(|| std::env::var_os("ERHU_FILE_SOCKET").map(PathBuf::from))
    {
        Some(path) => path,
        None => socket_path()?,
    };

    let output = crate::runtime()?.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let req = web_request(WebRequest {
            command: cmd,
            arg,
            out_path,
            session,
            pane,
            target,
            socket,
        });
        tokio::select! {
            result = req => result.map(Some),
            _ = interrupt.recv() => Ok(None),
            _ = terminate.recv() => Ok(None),
        }
    })?;
    let Some(output) = output else {
        return Ok(130);
    };
    match output {
        WebOutput::Screenshot(path) => println!("{}", path.display()),
        WebOutput::Bytes(bytes) => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&bytes)?;
            if !bytes.ends_with(b"\n") {
                stdout.write_all(b"\n")?;
            }
        }
    }
    Ok(0)
}
