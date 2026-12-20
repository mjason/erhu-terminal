mod descriptions;
mod menu;
pub mod sizes;
mod tui;

use crossterm::{
    cursor,
    event::{self, Event, KeyCode},
    execute, terminal,
};
pub use menu::SpaceMenu;
use std::io::{self, Write};
use std::process::Command;
use zellij_utils::{data::BareKey, sessions};

pub enum Effect {
    Close,
    Run(&'static str),
    Tab(usize),
    Pane(u32),
    Switch(String),
    Remove(Session),
}

#[derive(Clone)]
pub struct Session {
    pub name: String,
    pub running: bool,
    pub current: bool,
}

impl Session {
    pub fn remove(&self) -> io::Result<()> {
        if self.name == erhu_protocol::MAIN_SESSION {
            return Err(io::Error::other("main is managed by Erhu"));
        }
        let operation = if self.running {
            "kill-session"
        } else {
            "delete-session"
        };
        let result = Command::new(std::env::current_exe()?)
            .args([operation, "--", &self.name])
            .output()?;
        if result.status.success() {
            Ok(())
        } else {
            Err(io::Error::other("Session changed or operation failed"))
        }
    }
}

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

pub fn sessions() -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let current = std::env::var("ZELLIJ_SESSION_NAME").ok();
    terminal::enable_raw_mode()?;
    let restore = Restore;
    let mut out = io::stdout();
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide)?;
    let mut menu = SpaceMenu::new("em");
    loop {
        let mut live = sessions::get_sessions().map_err(io::Error::from)?;
        live.sort();
        let mut entries: Vec<_> = live
            .into_iter()
            .map(|(name, _)| Session {
                current: Some(&name) == current.as_ref(),
                name,
                running: true,
            })
            .collect();
        let mut saved = sessions::get_resurrectable_sessions();
        saved.sort();
        for (name, _) in saved {
            if !entries.iter().any(|s| s.name == name) {
                entries.push(Session {
                    name,
                    current: false,
                    running: false,
                });
            }
        }
        menu.sessions(entries);
        let (cols, rows) = terminal::size()?;
        let frame = menu.render(rows as usize, cols as usize);
        execute!(
            out,
            cursor::MoveTo(0, 0),
            terminal::Clear(terminal::ClearType::All)
        )?;
        for (i, line) in frame.lines().enumerate() {
            execute!(out, cursor::MoveTo(0, i as u16))?;
            write!(out, "{line}")?;
        }
        out.flush()?;
        if !event::poll(std::time::Duration::from_secs(1))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        menu.key(match key.code {
            KeyCode::Esc => BareKey::Esc,
            KeyCode::Up => BareKey::Up,
            KeyCode::Down => BareKey::Down,
            KeyCode::Delete => BareKey::Delete,
            KeyCode::Enter => BareKey::Enter,
            KeyCode::Char('c' | 'q') if key.modifiers.contains(event::KeyModifiers::CONTROL) => {
                break;
            }
            KeyCode::Char(c) => BareKey::Char(c),
            _ => continue,
        });
        match menu.effect.take() {
            Some(Effect::Close) => break,
            Some(Effect::Remove(target)) => {
                if let Err(e) = target.remove() {
                    menu.feedback(e.to_string());
                }
            }
            Some(Effect::Switch(name)) => {
                drop(restore);
                let mut cmd = Command::new(std::env::current_exe()?);
                if current.is_some() {
                    cmd.args(["action", "switch-session", "--", &name]);
                } else {
                    cmd.args(["attach", "--", &name]);
                }
                return Err(cmd.exec());
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn tab_strip(
    cols: usize,
    tabs: &[(usize, &str)],
    active: usize,
    session: &str,
) -> (String, Vec<(usize, usize, usize)>) {
    use std::fmt::Write;
    use unicode_width::UnicodeWidthStr;
    let session = session.replace(char::is_control, " ");
    let hint = if cols >= 32 {
        format!(" Ctrl-D SPC  {session} ")
    } else {
        String::new()
    };
    let hint = tui::clip(&hint, cols / 2);
    let limit = cols - hint.width();
    let mut bar = String::new();
    let mut hits = vec![];
    let mut x = 0;
    let width = (limit / tabs.len().max(1)).clamp(10, 32);
    let start = (active + 1).saturating_sub((limit / width).max(1));
    for &(pos, name) in tabs.iter().skip(start) {
        if x >= limit {
            break;
        }
        let name = name.replace(char::is_control, " ");
        let label = tui::clip(&format!(" {} {name} ", pos + 1), width.min(limit - x));
        let style = if pos == active {
            "1;30;106"
        } else {
            "22;97;100"
        };
        let _ = write!(bar, "\x1b[{style}m{label}");
        hits.push((x, x + label.width(), pos));
        x += label.width();
    }
    let _ = write!(bar, "\x1b[0m{}{hint}", " ".repeat(limit - x));
    (bar, hits)
}
