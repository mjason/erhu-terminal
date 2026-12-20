use std::io::{self, IsTerminal, Write};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::style::{Color, Print, ResetColor, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};

use crate::{Snapshot, cache, gib};

pub fn start_sampler() -> Result<()> {
    let pid = i32::try_from(std::process::id())?;
    thread::Builder::new()
        .name("erhu-metrics".into())
        .spawn(move || {
            loop {
                if cache::read().is_none() {
                    let _ = cache::run_worker(pid);
                }
                thread::sleep(Duration::from_secs(1));
            }
        })?;

    Ok(())
}

pub fn show(once: bool) -> Result<()> {
    start_sampler()?;
    if once || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return print_once();
    }

    let mut screen = Screen::open()?;
    let mut scroll = 0;
    let mut previous = None;
    loop {
        let (width, height) = terminal::size()?;
        let snapshot = cache::read();
        let lines = render(snapshot.as_ref(), width);
        let page = usize::from(height.saturating_sub(1)).max(1);
        scroll = scroll.min(lines.len().saturating_sub(page));
        let frame = (lines, width, height, scroll);
        if previous.as_ref() != Some(&frame) {
            screen.draw(&frame.0, width, height, scroll)?;
            previous = Some(frame);
        }
        if event::poll(Duration::from_millis(300))?
            && let Event::Key(key) = event::read()?
        {
            match (key.code, key.modifiers) {
                (KeyCode::Esc | KeyCode::Char('q'), _)
                | (KeyCode::Char('c' | 'd'), KeyModifiers::CONTROL) => return Ok(()),
                (KeyCode::Down | KeyCode::Char('j'), _) => scroll = scroll.saturating_add(1),
                (KeyCode::Up | KeyCode::Char('k'), _) => scroll = scroll.saturating_sub(1),
                (KeyCode::PageDown, _) => scroll = scroll.saturating_add(page),
                (KeyCode::PageUp, _) => scroll = scroll.saturating_sub(page),
                (KeyCode::Home, _) => scroll = 0,
                (KeyCode::End, _) => scroll = usize::MAX,
                _ => {}
            }
        }
    }
}

fn print_once() -> Result<()> {
    let started = Instant::now();
    loop {
        let snapshot = cache::read();
        let timed_out = started.elapsed() >= Duration::from_secs(3);
        if let Some(snapshot) = snapshot
            && (snapshot.cpu.is_some() || timed_out)
        {
            let mut out = io::stdout().lock();
            for (line, _) in render(Some(&snapshot), 80) {
                writeln!(out, "{line}")?;
            }
            return Ok(());
        }
        if timed_out {
            bail!("resource stats are unavailable");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

type Line = (String, Color);

fn render(snapshot: Option<&Snapshot>, width: u16) -> Vec<Line> {
    let mut out = vec![
        (" ERHU  /  Resources".into(), Color::Cyan),
        (String::new(), Color::Reset),
    ];
    let Some(snapshot) = snapshot else {
        out.push((" Waiting for resource samples…".into(), Color::DarkGrey));
        return out;
    };

    let cpu = snapshot
        .cpu
        .map_or_else(|| "—".into(), |cpu| format!("{cpu}%"));
    let memory = snapshot.memory.as_ref().map_or_else(
        || "—".into(),
        |ram| format!("{:.1}/{:.1} GiB", gib(ram.used), gib(ram.total)),
    );
    let shared = if snapshot.unified_memory {
        "  (unified)"
    } else {
        ""
    };
    out.push((format!(" CPU  {cpu}"), Color::White));
    out.push((format!(" RAM  {memory}{shared}"), Color::White));
    for (i, gpu) in snapshot.gpus.iter().enumerate() {
        let name: String = gpu
            .name
            .chars()
            .filter(|c| c.is_ascii_graphic() || *c == ' ')
            .collect();
        let utilization = gpu
            .utilization
            .map_or_else(|| "—".into(), |util| format!("{util}%"));
        let memory = match &gpu.memory {
            Some(mem) => format!("VRAM {:.1}/{:.1} GiB", gib(mem.used), gib(mem.total)),
            None if gpu.unified_memory => "shared system RAM".into(),
            None => "VRAM unavailable".into(),
        };
        out.push((format!(" GPU {i}  {utilization}  {name}"), Color::Magenta));
        out.push((format!("        {memory}"), Color::Grey));
    }
    out.push((String::new(), Color::Reset));
    out.push((
        format!(" LOGICAL CPUS  /  {}", snapshot.cores.len()),
        Color::Cyan,
    ));
    let bar_width = usize::from(width.saturating_sub(14)).clamp(1, 10);
    let columns = usize::from(width)
        .saturating_sub(1)
        .checked_div(bar_width + 15)
        .unwrap_or(1)
        .max(1);
    for cores in snapshot.cores.chunks(columns) {
        let mut row = String::new();
        for &(id, usage) in cores {
            let (bar, label) = match usage {
                Some(usage) => {
                    let filled = (usize::from(usage) * bar_width + 50) / 100;
                    (
                        format!("{}{}", "━".repeat(filled), "─".repeat(bar_width - filled)),
                        format!("{usage}%"),
                    )
                }
                None => ("─".repeat(bar_width), "—".into()),
            };
            row.push_str(&format!(" {id:>4}  {bar} {label:>4}   "));
        }
        out.push((row.trim_end().to_owned(), Color::White));
    }
    out
}

struct Screen(io::Stdout);

impl Screen {
    fn open() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let mut screen = Self(io::stdout());
        execute!(screen.0, EnterAlternateScreen, Hide)?;
        Ok(screen)
    }

    fn draw(&mut self, lines: &[Line], width: u16, height: u16, scroll: usize) -> io::Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let limit = usize::from(width.saturating_sub(1));
        let page = usize::from(height.saturating_sub(1));
        queue!(self.0, Clear(ClearType::All))?;
        for (row, (line, color)) in lines.iter().skip(scroll).take(page).enumerate() {
            let text: String = line.chars().take(limit).collect();
            queue!(
                self.0,
                MoveTo(0, row as u16),
                SetForegroundColor(*color),
                Print(text)
            )?;
        }
        let footer: String = (if lines.len() > page {
            " ↑↓ Scroll   Esc Close"
        } else {
            " Esc Close"
        })
        .chars()
        .take(limit)
        .collect();
        queue!(
            self.0,
            MoveTo(0, height - 1),
            SetForegroundColor(Color::DarkGrey),
            Print(footer),
            ResetColor
        )?;
        self.0.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(self.0, ResetColor, Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}
