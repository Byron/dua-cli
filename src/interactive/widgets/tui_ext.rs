use tui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Block, ListItem, ListState},
};
use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub struct List {
    pub offset: usize,
}

pub struct ListProps<'a> {
    pub block: Option<Block<'a>>,
    pub entry_in_view: Option<usize>,
}

impl List {
    /// Render single-line `entries`, building only those that fit into `area`.
    ///
    /// Scrolling matches ratatui's `List` without scroll padding: keep the offset unless the
    /// entry in view would be hidden, then scroll just far enough to show it.
    pub fn render<'a, I>(&mut self, props: ListProps<'_>, entries: I, area: Rect, buf: &mut Buffer)
    where
        I: IntoIterator,
        I::IntoIter: ExactSizeIterator,
        I::Item: Into<Line<'a>>,
    {
        let entries = entries.into_iter();
        let len = entries.len();
        let height = props
            .block
            .as_ref()
            .map_or(area, |block| block.inner(area))
            .height as usize;
        let mut first = self.offset;
        if len > 0 && height > 0 {
            first = first.min(len - 1);
            if let Some(selected) = props.entry_in_view.map(|selected| selected.min(len - 1)) {
                if selected < first {
                    first = selected;
                } else if selected >= first + height {
                    first = selected + 1 - height;
                }
            }
        }

        let mut state = ListState::default();
        if let Some(selected) = props.entry_in_view {
            state.select(selected.checked_sub(first));
        }
        // Formatting every row of a long list on each frame made redraws scale with its length.
        let mut list = tui::widgets::List::new(
            entries
                .skip(first)
                .take(height)
                .map(|entry| ListItem::new(tui::text::Text::from(entry.into()))),
        );
        if let Some(block) = props.block {
            list = list.block(block);
        }
        tui::widgets::StatefulWidget::render(list, area, buf, &mut state);
        self.offset = first;
    }
}

pub fn draw_text_nowrap_fn(
    area: Rect,
    buf: &mut Buffer,
    text: &str,
    mut style_fn: impl FnMut(usize, usize, char) -> Style,
) {
    let mut col = 0usize;
    for (x, ch) in text.chars().enumerate() {
        if col >= area.width as usize {
            break;
        }
        let cell = &mut buf[(area.x.saturating_add(col as u16), area.y)];
        cell.set_char(ch);
        let style = style_fn(x, 0, ch);
        cell.set_style(style);
        let width = UnicodeWidthChar::width(ch).unwrap_or(1);
        for continuation in 1..width {
            if col + continuation >= area.width as usize {
                break;
            }
            let cell = &mut buf[(area.x.saturating_add((col + continuation) as u16), area.y)];
            cell.set_char(' ');
            cell.set_style(style);
        }
        col += width;
    }
}

pub mod util {
    use super::Rect;
    use unicode_width::UnicodeWidthStr;

    pub fn block_width(text: &str) -> u16 {
        text.width() as u16
    }

    pub mod rect {
        use super::Rect;

        pub fn snap_to_right(area: Rect, width: u16) -> Rect {
            Rect {
                x: area.x + area.width.saturating_sub(width),
                width: width.min(area.width),
                ..area
            }
        }

        pub fn line_bound(area: Rect, line: usize) -> Rect {
            Rect {
                y: area.y + (line as u16).min(area.height.saturating_sub(1)),
                height: 1,
                ..area
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn render(list: &mut List, selected: usize, built: &Cell<usize>) -> Vec<String> {
        let area = Rect::new(0, 0, 10, 5);
        let mut buf = Buffer::empty(area);
        let entries = (0..100).map(|index| {
            built.set(built.get() + 1);
            Line::from(index.to_string())
        });
        list.render(
            ListProps {
                block: None,
                entry_in_view: Some(selected),
            },
            entries,
            area,
            &mut buf,
        );
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn only_visible_entries_are_built_and_the_selection_stays_in_view() {
        let mut list = List::default();
        let built = Cell::new(0);
        assert_eq!(render(&mut list, 2, &built), ["0", "1", "2", "3", "4"]);
        assert_eq!(built.get(), 5, "entries outside the area are skipped");

        assert_eq!(
            render(&mut list, 50, &built),
            ["46", "47", "48", "49", "50"]
        );
        assert_eq!(
            list.offset, 46,
            "scroll just far enough to show the selection"
        );
        assert_eq!(
            render(&mut list, 48, &built),
            ["46", "47", "48", "49", "50"]
        );
        assert_eq!(
            render(&mut list, 10, &built),
            ["10", "11", "12", "13", "14"]
        );
        assert_eq!(
            render(&mut list, 500, &built),
            ["95", "96", "97", "98", "99"]
        );
    }
}
