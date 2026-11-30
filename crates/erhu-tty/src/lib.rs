use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::process::Stdio;

use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::libc;
use nix::pty::{Winsize, openpty};
use nix::sys::termios::{self, SetArg, Termios};
use nix::unistd;
use tokio::io::unix::AsyncFd;
use tokio::process::{Child, Command};

pub const PTY_HANGUP: i32 = libc::EIO;

pub struct TerminalIo(AsyncFd<OwnedFd>);

impl TerminalIo {
    fn new(fd: OwnedFd) -> io::Result<Self> {
        let flags = OFlag::from_bits_retain(fcntl(&fd, FcntlArg::F_GETFL)?);
        fcntl(&fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        // The descriptor remains open and unchanged while owned by AsyncFd.
        Ok(Self(unsafe { AsyncFd::register(fd) }?))
    }

    pub async fn read(&self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0
            .async_io(tokio::io::Interest::READABLE, |fd| {
                loop {
                    match unistd::read(fd, bytes) {
                        Err(nix::errno::Errno::EINTR) => continue,
                        result => return result.map_err(io::Error::from),
                    }
                }
            })
            .await
    }

    pub async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let written = self
                .0
                .async_io(tokio::io::Interest::WRITABLE, |fd| {
                    loop {
                        match unistd::write(fd, bytes) {
                            Err(nix::errno::Errno::EINTR) => continue,
                            result => return result.map_err(io::Error::from),
                        }
                    }
                })
                .await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[written..];
        }
        Ok(())
    }

    pub fn size(&self) -> io::Result<(u16, u16)> {
        let mut size = winsize(0, 0);
        // The kernel writes a winsize into the live buffer via a valid descriptor.
        ioctl_result(unsafe { libc::ioctl(self.fd().as_raw_fd(), libc::TIOCGWINSZ, &mut size) })?;
        Ok((size.ws_col, size.ws_row))
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let size = winsize(cols, rows);
        // TIOCSWINSZ reads the initialized winsize during this call.
        ioctl_result(unsafe { libc::ioctl(self.fd().as_raw_fd(), libc::TIOCSWINSZ, &size) })
    }

    pub fn refresh_size(&self, cols: u16, rows: u16) -> io::Result<()> {
        if self.size()? == (cols, rows) {
            // TIOCSWINSZ skips SIGWINCH when the bridge already has this size.
            let group = unistd::tcgetpgrp(self.fd())?;
            if group.as_raw() > 0 {
                nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGWINCH)?;
            }
            Ok(())
        } else {
            self.resize(cols, rows)
        }
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.0.get_ref().as_fd()
    }
}

pub struct LocalTerminal {
    pub io: TerminalIo,
    original_mode: Option<Termios>,
}

impl LocalTerminal {
    pub fn open() -> io::Result<Self> {
        let file = File::options().read(true).write(true).open("/dev/tty")?;
        Ok(Self {
            io: TerminalIo::new(file.into())?,
            original_mode: None,
        })
    }

    pub fn enter_raw_mode(&mut self) -> io::Result<()> {
        let original = termios::tcgetattr(self.io.fd())?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(self.io.fd(), SetArg::TCSANOW, &raw)?;
        self.original_mode = Some(original);
        Ok(())
    }
}

impl Drop for LocalTerminal {
    fn drop(&mut self) {
        if let Some(original) = &self.original_mode {
            let _ = termios::tcsetattr(self.io.fd(), SetArg::TCSANOW, original);
        }
    }
}

pub fn spawn_pty(mut command: Command, cols: u16, rows: u16) -> io::Result<(TerminalIo, Child)> {
    let pty = openpty(&winsize(cols, rows), None)?;
    for fd in [&pty.master, &pty.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }

    let master = TerminalIo::new(pty.master)?;
    let slave = File::from(pty.slave);
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .kill_on_drop(true);

    // The child creates a session and takes its already-duplicated stdin as
    // controlling terminal. Both operations use only syscalls before exec.
    unsafe {
        command.pre_exec(|| {
            unistd::setsid()?;
            ioctl_result(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0))
        });
    }
    Ok((master, command.spawn()?))
}

fn winsize(cols: u16, rows: u16) -> Winsize {
    Winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn ioctl_result(result: libc::c_int) -> io::Result<()> {
    nix::errno::Errno::result(result)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    #[tokio::test]
    async fn child_sees_its_controlling_terminal_and_updated_dimensions() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "stty size </dev/tty && read -r line && stty size </dev/tty",
        ]);
        let (pty, mut child) = spawn_pty(command, 80, 24).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            let mut buffer = [0; 128];
            let mut output = Vec::new();
            while !output.ends_with(b"24 80\r\n") {
                let len = pty.read(&mut buffer).await.unwrap();
                assert!(len > 0);
                output.extend_from_slice(&buffer[..len]);
            }
            pty.resize(120, 36).unwrap();
            pty.write_all(b"size\n").await.unwrap();
            while !output.ends_with(b"36 120\r\n") {
                let len = pty.read(&mut buffer).await.unwrap();
                assert!(len > 0);
                output.extend_from_slice(&buffer[..len]);
            }
            assert!(child.wait().await.unwrap().success());
        })
        .await
        .unwrap();
    }
}
