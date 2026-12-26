//! A page header line: the title at the left, its controls at the right. Where both don't fit, the controls go
//! below the title and break into as many rows as they need, so no button is squeezed or pushed out of the page.

use crate::app::Message;
use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{Clipboard, Shell, Widget, mouse, overlay, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector};

struct Spread<'a> {
    /// The title and the controls.
    parts: [Element<'a, Message>; 2],
    gap: f32,
}

/// `title` and `controls` (a row that may break: `Row::wrap`) in the full width, at least `gap` apart.
pub fn spread<'a>(
    title: impl Into<Element<'a, Message>>,
    controls: impl Into<Element<'a, Message>>,
    gap: f32,
) -> Element<'a, Message> {
    Element::new(Spread { parts: [title.into(), controls.into()], gap })
}

impl Widget<Message, Theme, Renderer> for Spread<'_> {
    fn children(&self) -> Vec<Tree> {
        self.parts.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.parts);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let max = limits.max();
        let mut place = |i: usize, width: f32| {
            let limits = layout::Limits::new(Size::ZERO, Size::new(width, max.height));
            self.parts[i].as_widget_mut().layout(&mut tree.children[i], renderer, &limits)
        };
        // As wide as they like: do they fit side by side?
        let (title, controls) = (place(0, f32::INFINITY), place(1, f32::INFINITY));
        let (a, b) = (title.size(), controls.size());
        if a.width + self.gap + b.width <= max.width {
            let height = a.height.max(b.height);
            let title = title.move_to(Point::new(0.0, (height - a.height) / 2.0));
            let controls = controls.move_to(Point::new(max.width - b.width, (height - b.height) / 2.0));
            return layout::Node::with_children(Size::new(max.width, height), vec![title, controls]);
        }
        let (title, controls) = (place(0, max.width), place(1, max.width));
        let top = title.size().height + self.gap;
        let size = Size::new(max.width, top + controls.size().height);
        layout::Node::with_children(size, vec![title, controls.move_to(Point::new(0.0, top))])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for ((part, tree), layout) in self.parts.iter_mut().zip(&mut tree.children).zip(layout.children())
            {
                part.as_widget_mut().operate(tree, layout, renderer, operation);
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        for ((part, tree), layout) in self.parts.iter_mut().zip(&mut tree.children).zip(layout.children()) {
            part.as_widget_mut().update(tree, event, layout, cursor, renderer, clipboard, shell, viewport);
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.parts
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .map(|((part, tree), layout)| {
                part.as_widget().mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
            .max()
            .unwrap_or_default()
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
        for ((part, tree), layout) in self.parts.iter().zip(&tree.children).zip(layout.children()) {
            part.as_widget().draw(tree, renderer, theme, style, layout, cursor, viewport);
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        overlay::from_children(&mut self.parts, tree, layout, renderer, viewport, translation)
    }
}
