//! Keep the original UTF-8 and logical wrapping for copying and editing. Only
//! adjust visible cells before Ratatui diffs them against the previous frame.
use std::num::NonZeroU16;

use icu_properties::{
    CodePointMapData,
    props::{GeneralCategory, GeneralCategoryGroup, Script},
};
use ratatui::{
    buffer::{Buffer, Cell, CellDiffOption, CellWidth},
    layout::Position,
};

use crate::input::Scroll;

fn is_myanmar_char(c: char) -> bool {
    !c.is_ascii() && CodePointMapData::<Script>::new().get(c) == Script::Myanmar
}

fn is_myanmar(cell: &Cell) -> bool {
    cell.symbol().chars().next().is_some_and(is_myanmar_char)
}

fn is_mark(cell: &Cell) -> bool {
    cell.symbol().chars().next().is_some_and(|c| {
        is_myanmar_char(c)
            && GeneralCategoryGroup::Mark
                .contains(CodePointMapData::<GeneralCategory>::new().get(c))
    })
}

fn append_mark(base: &mut Cell, mark: &Cell) {
    base.set_symbol(&format!("{}{}", base.symbol(), mark.symbol()));
}

// Kitty stores a Myanmar base, its conjuncts and spacing vowels in one cell.
// Match that representation *before* diffing: moving the terminal cursor between
// a base and its marks loses the marks, and leaves old text at the end of a redraw.
pub(super) fn kitty_cells(buf: &mut Buffer, scroll: &mut Scroll, cursor: &mut Option<Position>) {
    let area = buf.area;
    let mut wrapped: Option<&mut Cell> = None;
    for (y, mut row) in (area.y..).zip(buf.content.chunks_mut(usize::from(area.width.max(1)))) {
        let previous = wrapped.take();
        let Some(mut src) = row.iter().position(is_myanmar) else {
            continue;
        };
        let mut dst = src;
        let mut last = None;
        let mut blank = Cell::default();
        let mut bounds = scroll.body;
        if (scroll.input.y..scroll.input.bottom()).contains(&y) {
            bounds = scroll.input;
            bounds.x += 2; // The draft starts after the prompt.
            bounds.width = bounds.width.saturating_sub(2);
        } else if let Some(&prompt) = scroll
            .prompt_bodies
            .iter()
            .find(|r| (r.y..r.bottom()).contains(&y))
        {
            // Shift only the prompt text, keeping its background and right padding.
            bounds = prompt;
            blank.set_bg(row[src].bg);
            row = &mut row[..usize::from(bounds.right() - area.x)];
        }

        // A spacing vowel can wrap independently of its base. Kitty ignores
        // marks printed on their own at the start of a row.
        if let Some(base) = previous
            && area.x + src as u16 == bounds.x
        {
            while src < row.len() && is_mark(&row[src]) {
                append_mark(base, &row[src]);
                base.set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
                src += usize::from(row[src].cell_width().max(1));
            }
            let margin = Position::new(bounds.x.saturating_sub(1), y);
            join(scroll, cursor, margin, src - dst);
        }

        while src < row.len() {
            row.swap(src, dst);
            if !is_myanmar(&row[dst]) {
                src += 1;
                dst += 1;
                continue;
            }
            let start = src;
            src += usize::from(row[dst].cell_width().max(1));
            // Some spacing vowels are separate Unicode graphemes, even
            // though Kitty places them in the preceding terminal cell.
            while src < row.len() && is_mark(&row[src]) {
                let (before, after) = row.split_at_mut(src);
                append_mark(&mut before[dst], &after[0]);
                src += usize::from(after[0].cell_width().max(1));
            }
            if src > start + 1 {
                row[dst].set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
                let pos = Position::new(area.x + dst as u16, y);
                join(scroll, cursor, pos, src - start - 1);
            }
            if (bounds.y..bounds.bottom().saturating_sub(1)).contains(&y)
                && src + usize::from(area.x) == usize::from(bounds.right())
            {
                last = Some(dst);
            }
            dst += 1;
        }
        row[dst..].fill(blank);
        if let Some(last) = last {
            wrapped = Some(&mut row[last]);
        }
    }
}

// Translate the caret now; keep the reverse mapping for mouse hits until
// the next paint. Logical transcript offsets remain unchanged.
fn join(scroll: &mut Scroll, cursor: &mut Option<Position>, pos: Position, extra: usize) {
    scroll.joined.extend(std::iter::repeat_n(pos, extra));
    if let Some(c) = cursor
        && c.y == pos.y
        && c.x > pos.x
    {
        c.x -= (c.x - pos.x).min(extra as u16);
    }
}
