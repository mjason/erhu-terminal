use std::fmt::Write;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const DETAIL_ROWS: usize = 2;

pub struct Item<'a> {
    pub key: Option<char>,
    pub label: &'a str,
    pub description: &'a str,
    pub group: bool,
    pub current: bool,
}

#[derive(Clone, Copy)]
pub struct Layout {
    cols: usize,
    framed: bool,
    start_row: usize,
    slots: usize,
    detail_rows: usize,
    help: bool,
    first_item: usize,
    item_count: usize,
}

impl Layout {
    pub fn new(rows: usize, cols: usize, items: usize, selected: usize) -> Self {
        let framed = cols >= 16 && rows >= 6;
        let help = rows >= 3;
        let detail_rows = if rows >= if framed { 9 } else { 5 } {
            DETAIL_ROWS
        } else {
            0
        };
        let start_row = if framed { 3 } else { 1 };
        let reserved = usize::from(framed)
            + usize::from(help)
            + detail_rows
            + usize::from(framed && detail_rows > 0);
        let slots = rows.saturating_sub(start_row + reserved);
        let first_item = selected.saturating_add(1).saturating_sub(slots);
        let item_count = items.saturating_sub(first_item).min(slots);
        Self {
            cols,
            framed,
            start_row,
            slots,
            detail_rows,
            help,
            first_item,
            item_count,
        }
    }

    pub fn item_at(self, row: usize, col: usize) -> Option<usize> {
        let border = usize::from(self.framed);
        let offset = row.checked_sub(self.start_row)?;
        (offset < self.item_count && (border..self.cols - border).contains(&col))
            .then_some(self.first_item + offset)
    }
}

type Rgb = (u8, u8, u8);

const SURFACE: Rgb = (22, 28, 37);
const HEADER: Rgb = (30, 40, 53);
const ACTIVE: Rgb = (35, 66, 66);
const TEXT: Rgb = (234, 241, 247);
const SECONDARY: Rgb = (167, 182, 199);
const BORDER: Rgb = (100, 120, 146);
const ACCENT: Rgb = (110, 226, 199);

pub fn render(
    layout: Layout,
    title: &str,
    subpage: bool,
    items: &[Item<'_>],
    selected: usize,
) -> String {
    let help = if subpage {
        ("↑↓ Move   Enter   ← Back   Esc Close", "↑↓  Enter  ←  Esc")
    } else {
        ("↑↓ Move   Enter Select   Esc Close", "↑↓  Enter  Esc")
    };
    render_with_help(layout, title, items, selected, help, None)
}

pub fn render_with_help(
    layout: Layout,
    title: &str,
    items: &[Item<'_>],
    selected: usize,
    help: (&str, &str),
    detail: Option<&str>,
) -> String {
    let mut frame = Frame {
        output: String::new(),
        layout,
        row: 0,
    };
    if layout.framed {
        frame.rule('╭', '╮');
    }
    frame.line(HEADER, |line| {
        line.text(" SPC ", SURFACE, ACCENT, true);
        line.space(2, HEADER);
        line.text(title, TEXT, HEADER, true);
    });
    if layout.framed {
        frame.rule('├', '┤');
    }
    for slot in 0..layout.slots {
        let index = layout.first_item + slot;
        if let Some(item) = items.get(index) {
            let is_selected = index == selected;
            let background = if is_selected { ACTIVE } else { SURFACE };
            frame.line(background, |line| {
                line.text(
                    if is_selected { " › " } else { "   " },
                    ACCENT,
                    background,
                    true,
                );
                if let Some(key) = item.key {
                    line.text(&format!(" {key} "), SURFACE, ACCENT, true);
                } else {
                    line.space(3, background);
                }
                line.space(2, background);
                let suffix = if item.group {
                    "›"
                } else if item.current {
                    "Current"
                } else {
                    ""
                };
                let suffix_width = suffix.width();
                let has_suffix = suffix_width > 0 && line.remaining() >= suffix_width + 8;
                let label_width =
                    line.remaining()
                        .saturating_sub(if has_suffix { suffix_width + 3 } else { 1 });
                line.text(
                    &clip(item.label, label_width),
                    TEXT,
                    background,
                    is_selected,
                );
                if has_suffix {
                    line.space(
                        line.remaining().saturating_sub(suffix_width + 1),
                        background,
                    );
                    line.text(suffix, ACCENT, background, false);
                }
            });
        } else {
            frame.line(SURFACE, |line| {
                if slot == 0 && items.is_empty() {
                    line.text(" No items available", SECONDARY, SURFACE, false);
                }
            });
        }
    }

    if layout.detail_rows != 0 {
        if layout.framed {
            frame.rule('├', '┤');
        }
        let text =
            detail.unwrap_or_else(|| items.get(selected).map_or("", |item| item.description));
        let details = wrap(
            text,
            layout
                .cols
                .saturating_sub(if layout.framed { 4 } else { 2 }),
        );
        for row in 0..layout.detail_rows {
            frame.line(SURFACE, |line| {
                line.space(1, SURFACE);
                if let Some(text) = details.get(row) {
                    line.text(text, SECONDARY, SURFACE, false);
                }
            });
        }
    }
    if layout.help {
        frame.line(HEADER, |line| {
            let help = if line.remaining() > help.0.width() {
                help.0
            } else {
                help.1
            };
            line.space(1, HEADER);
            line.text(help, SECONDARY, HEADER, false);
            if items.len() > layout.slots && layout.slots != 0 {
                let count = format!("{}/{}", selected + 1, items.len());
                if line.remaining() > count.width() + 2 {
                    line.space(line.remaining() - count.width() - 1, HEADER);
                    line.text(&count, ACCENT, HEADER, false);
                }
            }
        });
    }
    if layout.framed {
        frame.rule('╰', '╯');
    }
    frame.output
}

struct Frame {
    output: String,
    layout: Layout,
    row: usize,
}

impl Frame {
    fn rule(&mut self, left: char, right: char) {
        let content = format!("{left}{}{right}", "─".repeat(self.layout.cols - 2));
        self.begin_row();
        let mut line = Line {
            output: &mut self.output,
            width: self.layout.cols,
        };
        line.text(&content, BORDER, SURFACE, false);
        self.output.push_str("\x1b[0m");
    }

    fn line(&mut self, background: Rgb, content: impl FnOnce(&mut Line<'_>)) {
        self.begin_row();
        let mut line = Line {
            output: &mut self.output,
            width: self.layout.cols,
        };
        let border = usize::from(self.layout.framed);
        if self.layout.framed {
            line.text("│", BORDER, SURFACE, false);
            line.width -= 1;
        }
        content(&mut line);
        line.space(line.remaining(), background);
        if self.layout.framed {
            line.width = border;
            line.text("│", BORDER, SURFACE, false);
        }
        self.output.push_str("\x1b[0m");
    }

    fn begin_row(&mut self) {
        self.row += 1;
        if self.row > 1 {
            self.output.push('\n');
        }
    }
}

struct Line<'a> {
    output: &'a mut String,
    width: usize,
}

impl Line<'_> {
    fn remaining(&self) -> usize {
        self.width
    }

    fn text(&mut self, text: &str, fg: Rgb, bg: Rgb, bold: bool) {
        if self.width == 0 || text.is_empty() {
            return;
        }
        let clean = text.replace(char::is_control, " ");
        let text = prefix(&clean, self.width);
        self.width -= text.width();
        let weight = if bold { 1 } else { 22 };
        let _ = write!(
            self.output,
            "\x1b[{weight};38;2;{};{};{};48;2;{};{};{}m{text}",
            fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
        );
    }

    fn space(&mut self, count: usize, bg: Rgb) {
        self.text(&" ".repeat(count.min(self.width)), TEXT, bg, false);
    }
}

fn prefix(text: &str, width: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for grapheme in text.graphemes(true) {
        used += grapheme.width();
        if used > width {
            break;
        }
        end += grapheme.len();
    }
    &text[..end]
}

pub(crate) fn clip(text: &str, width: usize) -> String {
    if text.width() <= width {
        text.to_owned()
    } else if width == 0 {
        String::new()
    } else {
        format!("{}…", prefix(text, width - 1).trim_end())
    }
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean: String = clean.chars().filter(|c| !c.is_control()).collect();
    let mut rest = clean.as_str();
    let mut lines = Vec::new();
    while !rest.is_empty() && lines.len() < DETAIL_ROWS {
        if lines.len() == DETAIL_ROWS - 1 {
            lines.push(clip(rest, width));
            break;
        }
        let fit = prefix(rest, width);
        if fit.is_empty() {
            break;
        }
        let end = if fit.len() < rest.len() && !rest[fit.len()..].starts_with(' ') {
            fit.rfind(' ').filter(|&i| i > 0).unwrap_or(fit.len())
        } else {
            fit.trim_end().len()
        };
        lines.push(rest[..end].to_owned());
        rest = rest[end..].trim_start();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sizes::{WIDTH, height};

    #[test]
    fn descriptions_wrap_wide_characters_and_clip_without_splitting_clusters() {
        assert_eq!(wrap("切换终端窗格", 6), ["切换终", "端窗格"]);
        assert_eq!(clip("e\u{301}中文字", 4), "e\u{301}中…");
        assert_eq!(wrap("one two three four", 7), ["one two", "three…"]);
    }

    #[test]
    fn mouse_hits_the_same_rows_as_scrolled_rendering() {
        let layout = Layout::new(10, 54, 12, 5);
        assert_eq!(layout.item_at(3, 3), Some(4));
        assert_eq!(layout.item_at(4, 52), Some(5));
        assert_eq!(layout.item_at(4, 53), None);
        assert_eq!(layout.item_at(5, 3), None);
        assert_eq!(Layout::new(4, 12, 3, 2).item_at(2, 1), Some(2));
    }

    #[test]
    fn lays_out_a_selected_item_and_its_description() {
        let items = [
            Item {
                key: Some('w'),
                label: "Panes",
                description: "Split a pane",
                group: true,
                current: false,
            },
            Item {
                key: Some('t'),
                label: "Tabs",
                description: "切换当前会话的标签",
                group: true,
                current: false,
            },
        ];
        let layout = Layout::new(height(items.len()), WIDTH, items.len(), 1);
        let output = render(layout, "Commands", false, &items, 1);
        assert!(output.contains("Commands") && output.contains("切换当前会话的标签"));
        assert!(!output.contains("Split a pane"));
        assert!(output.lines().count() >= 5 && output.contains("╰"));
        assert_eq!(layout.item_at(4, 4), Some(1));
    }
}
