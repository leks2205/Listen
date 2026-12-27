//! A text placed left, centred or right in the full width. Use it instead of `.align_x(..)` with
//! `.width(Length::Fill)` on the text itself: iced 0.14 draws one row of right-to-left text with an alignment
//! at the right end of the width it was laid out for and then moves that whole width into place, so the row
//! lands beside its box, mostly out of sight. Laid out at exactly its own width there is nothing to move.

use crate::app::Message;
use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{Widget, mouse, renderer};
use iced::alignment::Horizontal;
use iced::widget::Text;
use iced::widget::text::Rich;
use iced::{Element, Length, Point, Rectangle, Renderer, Size, Theme};

struct Aligned<'a> {
    text: Element<'a, Message>,
    /// `None`: no wider than the text ([`fitted`]).
    align: Option<Horizontal>,
    rtl: bool,
}

/// `text`, which shows `content` in several rows. In right-to-left script with some Latin words, iced 0.14
/// (cosmic-text 0.15) lays rows out wider than the room they have, and the start of every row is cut.
pub fn fitted<'a>(content: &str, text: Text<'a>) -> Element<'a, Message> {
    if listen_lyrics::rtl::is_rtl(content) {
        Element::new(Aligned { text: text.into(), align: None, rtl: true })
    } else {
        text.into()
    }
}

/// `text`, which shows `content`, at `align` in the full width; its rows, when it wraps, line up the same way.
pub fn aligned<'a>(content: &str, text: Text<'a>, align: Horizontal) -> Element<'a, Message> {
    let rtl = listen_lyrics::rtl::is_rtl(content);
    Element::new(Aligned { text: text.align_x(align).into(), align: Some(align), rtl })
}

/// [`aligned`] for a text of several spans; `rtl` when it holds right-to-left script.
pub fn aligned_rich<'a>(rtl: bool, text: Rich<'a, (), Message>, align: Horizontal) -> Element<'a, Message> {
    Element::new(Aligned { text: text.align_x(align).into(), align: Some(align), rtl })
}

impl Widget<Message, Theme, Renderer> for Aligned<'_> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.text)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.text));
    }

    fn size(&self) -> Size<Length> {
        Size::new(if self.align.is_some() { Length::Fill } else { Length::Shrink }, Length::Shrink)
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let limits = limits.loose();
        let mut node = self.text.as_widget_mut().layout(&mut tree.children[0], renderer, &limits);
        // A text as wide as its room may be wider: the limits hide it. A little less room wraps it anew.
        if self.rtl && limits.max().width.is_finite() {
            let mut room = limits.max().width;
            while node.size().width >= room && room > limits.max().width * 0.7 {
                room *= 0.96;
                let less = limits.max_width(room);
                node = self.text.as_widget_mut().layout(&mut tree.children[0], renderer, &less);
            }
        }
        let Some(align) = self.align else { return layout::Node::with_children(node.size(), vec![node]) };
        if self.rtl {
            let own = limits.max_width(node.size().width);
            node = self.text.as_widget_mut().layout(&mut tree.children[0], renderer, &own);
        }
        let size = node.size();
        let width = if limits.max().width.is_finite() { limits.max().width } else { size.width };
        let free = (width - size.width).max(0.0);
        let x = match align {
            Horizontal::Left => 0.0,
            Horizontal::Center => free / 2.0,
            Horizontal::Right => free,
        };
        layout::Node::with_children(Size::new(width, size.height), vec![node.move_to(Point::new(x, 0.0))])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(text) = layout.children().next() {
            self.text.as_widget_mut().operate(&mut tree.children[0], text, renderer, operation);
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if let Some(text) = layout.children().next() {
            self.text.as_widget().draw(&tree.children[0], renderer, theme, style, text, cursor, viewport);
        }
    }
}
