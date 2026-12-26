//! Scrolls a list just far enough that one of its rows is visible.

use crate::app::Message;
use iced::advanced::widget::operation::scrollable::{self, AbsoluteOffset};
use iced::advanced::widget::operation::{Outcome, Scrollable};
use iced::advanced::widget::{Id, Operation, operate};
use iced::{Rectangle, Task, Vector};

struct Reveal {
    list: Id,
    row: Id,
    /// The list's window and its content.
    seen: Option<(Rectangle, Rectangle, Vector)>,
    found: Option<Rectangle>,
}

/// Brings the container `row` inside the scrollable `list` into view; nothing moves when it is.
pub fn reveal(list: Id, row: Id) -> Task<Message> {
    operate(Reveal { list, row, seen: None, found: None })
}

impl Operation<Message> for Reveal {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        operate(self);
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if id == Some(&self.row) {
            self.found = Some(bounds);
        }
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        if id == Some(&self.list) {
            self.seen = Some((bounds, content, translation));
        }
    }

    fn finish(&self) -> Outcome<Message> {
        let (Some((window, content, at)), Some(row)) = (self.seen, self.found) else { return Outcome::None };
        let (top, bottom) = (row.y - content.y, row.y + row.height - content.y);
        // Down: the row ends at the lower edge. Up: it begins at the upper one.
        let y = at.y.max(bottom - window.height).min(top);
        if (y - at.y).abs() < 0.5 {
            return Outcome::None;
        }
        let to = AbsoluteOffset { x: None, y: Some(y) };
        Outcome::Chain(Box::new(scrollable::scroll_to(self.list.clone(), to)))
    }
}
