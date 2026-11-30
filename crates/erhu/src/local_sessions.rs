use anyhow::Result;

#[cfg(feature = "embedded-zellij")]
pub(super) fn open_sessions() -> Result<i32> {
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
pub(super) fn open_sessions() -> Result<i32> {
    anyhow::bail!("session management requires a build with the embedded-zellij feature")
}

#[cfg(feature = "embedded-zellij")]
pub(super) fn run_zellij() -> Result<i32> {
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
pub(super) fn running_sessions() -> Result<Vec<String>> {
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
pub(super) fn distribution() -> Result<zellij::Distribution> {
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
pub(super) fn run_zellij() -> Result<i32> {
    anyhow::bail!("local sessions require a build with the embedded-zellij feature")
}
