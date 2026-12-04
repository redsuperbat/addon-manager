//! Renders Markdown as styled terminal lines.

use std::mem::take;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

pub fn render(md: &str) -> Vec<Line<'static>> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut r = Renderer::default();
    for ev in Parser::new_ext(md, opts) {
        r.event(ev);
    }
    r.flush();
    while r.lines.last().is_some_and(|l| l.width() == 0) {
        r.lines.pop();
    }
    r.lines
}

#[derive(Default)]
struct Renderer {
    lines: Vec<Line<'static>>,
    /// The line being built.
    line: Vec<Span<'static>>,
    /// Inline styles (bold, link, ...), innermost last.
    styles: Vec<Style>,
    quote: usize,
    /// One entry per open list: the next number, or None for bullets.
    lists: Vec<Option<u64>>,
    /// "• " or "3. " waiting for the item's first line.
    marker: Option<String>,
    in_code: bool,
    /// Inside an image: its alt text isn't shown.
    in_image: usize,
    table: Option<Table>,
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    cell: String,
}

impl Renderer {
    fn style(&self) -> Style {
        self.styles.iter().fold(Style::new(), |a, s| a.patch(*s))
    }

    /// Quote bars and list indent for a new line.
    fn prefix(&mut self) -> Span<'static> {
        let mut p = "│ ".repeat(self.quote);
        match self.marker.take() {
            Some(m) => p += &m,
            None => p += &"  ".repeat(self.lists.len()),
        }
        Span::styled(p, Style::new().fg(Color::DarkGray))
    }

    fn push(&mut self, text: &str, style: Style) {
        if self.in_image > 0 || text.is_empty() {
            return;
        }
        if let Some(t) = &mut self.table {
            t.cell.push_str(text);
            return;
        }
        if self.line.is_empty() {
            let p = self.prefix();
            self.line.push(p);
        }
        self.line.push(Span::styled(text.to_string(), style));
    }

    /// Ends the line. Lines with nothing visible (badges joined by spaces) are dropped.
    fn flush(&mut self) {
        let line = take(&mut self.line);
        if line.iter().any(|s| !s.content.trim().is_empty()) {
            self.lines.push(Line::from(line));
        }
    }

    /// Ends the block with one empty line (never two in a row).
    fn blank(&mut self) {
        self.flush();
        if self.lines.last().is_some_and(|l| l.width() > 0) {
            self.lines.push(Line::default());
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) if self.in_code => {
                for l in t.lines() {
                    let p = self.prefix();
                    let code = Span::styled(format!("  {l}"), Style::new().fg(Color::Yellow));
                    self.lines.push(Line::from(vec![p, code]));
                }
            }
            Event::Text(t) => self.push(&t, self.style()),
            Event::Code(t) => self.push(&t, self.style().fg(Color::Yellow)),
            Event::SoftBreak => self.push(" ", Style::new()),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.blank();
                self.lines.push(Line::styled("─".repeat(24), Style::new().fg(Color::DarkGray)));
                self.blank();
            }
            Event::TaskListMarker(done) => {
                // The checkbox replaces the bullet.
                if let Some(m) = self.marker.as_mut().filter(|m| m.ends_with("• ")) {
                    m.truncate(m.len() - "• ".len());
                }
                self.push(if done { "[x] " } else { "[ ] " }, Style::new());
            }
            // READMEs use HTML mostly for centered logos and badges: keep only its text.
            Event::Html(h) | Event::InlineHtml(h) => {
                let text = crate::registry::strip_tags(&h, '<', '>');
                if !text.trim().is_empty() {
                    self.push(text.trim_end_matches('\n'), self.style());
                }
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        let s = Style::new();
        match tag {
            Tag::Paragraph => self.flush(),
            Tag::Heading { level, .. } => {
                self.blank();
                let h = s.fg(Color::Cyan).add_modifier(Modifier::BOLD);
                self.styles.push(if level == HeadingLevel::H1 { h.add_modifier(Modifier::UNDERLINED) } else { h });
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote += 1;
                self.styles.push(s.add_modifier(Modifier::ITALIC));
            }
            Tag::CodeBlock(_) => {
                self.flush();
                self.in_code = true;
            }
            Tag::List(start) => {
                self.flush();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let indent = "  ".repeat(self.lists.len().saturating_sub(1));
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "• ".to_string(),
                };
                self.marker = Some(indent + &marker);
            }
            Tag::Emphasis => self.styles.push(s.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.styles.push(s.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.styles.push(s.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { .. } => self.styles.push(s.fg(Color::Blue).add_modifier(Modifier::UNDERLINED)),
            Tag::Image { .. } => self.in_image += 1,
            Tag::Table(_) => {
                self.blank();
                self.table = Some(Table::default());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::CodeBlock => {
                self.in_code = false;
                self.blank();
            }
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.blank();
            }
            TagEnd::BlockQuote(_) => {
                self.styles.pop();
                self.flush();
                self.quote -= 1;
                self.blank();
            }
            TagEnd::List(_) => {
                self.lists.pop();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => _ = self.styles.pop(),
            TagEnd::Image => self.in_image -= 1,
            TagEnd::TableCell => {
                if let Some(t) = &mut self.table {
                    let cell = take(&mut t.cell);
                    t.row.push(cell.trim().to_string());
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    let row = take(&mut t.row);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.table_lines(t.rows);
                }
                self.blank();
            }
            _ => {}
        }
    }

    /// Columns padded to their widest cell; the first row is the header.
    fn table_lines(&mut self, rows: Vec<Vec<String>>) {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let width = |c: usize| rows.iter().filter_map(|r| r.get(c)).map(|s| Span::raw(s.as_str()).width()).max().unwrap_or(0);
        let widths: Vec<usize> = (0..cols).map(width).collect();
        let gray = Style::new().fg(Color::DarkGray);
        for (i, row) in rows.iter().enumerate() {
            let mut spans = vec![];
            for (c, w) in widths.iter().enumerate() {
                let cell = row.get(c).map_or("", String::as_str);
                let pad = w.saturating_sub(Span::raw(cell).width());
                if c > 0 {
                    spans.push(Span::styled(" │ ", gray));
                }
                let style = if i == 0 { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
                spans.push(Span::styled(format!("{cell}{}", " ".repeat(pad)), style));
            }
            self.lines.push(Line::from(spans));
            if i == 0 {
                let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                self.lines.push(Line::styled(rule.join("─┼─"), gray));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    #[test]
    fn renders_markdown() {
        let md = "\
<p align=\"center\"><img src=\"logo.png\"></p>

[![badge](b.svg)](https://x)
[![badge](c.svg)](https://x)

# Title

Some **bold**, `code` and a [link](https://x).
Same paragraph.

- one
- two
  1. nested
  2. again

> quoted

```lua
local x = 1
```

| Key | Does |
|-----|------|
| /   | filter list |

- [x] done
";
        let lines = render(md);
        assert_eq!(
            text(&lines),
            [
                "Title",
                "",
                "Some bold, code and a link. Same paragraph.",
                "",
                "• one",
                "• two",
                "  1. nested",
                "  2. again",
                "",
                "│ quoted",
                "",
                "  local x = 1",
                "",
                "Key │ Does       ",
                "────┼────────────",
                "/   │ filter list",
                "",
                "[x] done",
            ]
        );
        let bold = &lines[2].spans[2];
        assert_eq!((bold.content.as_ref(), bold.style.add_modifier), ("bold", Modifier::BOLD));
        assert_eq!(lines[2].spans[4].style.fg, Some(Color::Yellow));

        let h = &render("# Questie")[0].spans[1];
        assert!(h.style.add_modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));
    }
}
