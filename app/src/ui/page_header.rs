//! What the headers of the album, artist and playlist pages have in common: how the cover, the title and the
//! buttons share the room when the window is narrow or a name is long.

use super::{icon, label_w};
use crate::app::album_page::PagePlay;
use crate::app::{Listen, Message};
use crate::icons::Icon;
use crate::style::{self, metrics};
use iced::font::Weight;
use iced::widget::{Row, button, row, space};
use iced::{Alignment, Color, Element, Length, Padding};
use listen_core::settings::PlayBehavior;

/// The cover, and the height of what stands next to it.
pub const COVER: f32 = 250.0;
/// What the text may take above the cover when it needs more than that.
pub const SPARE: f32 = 60.0;
/// Below this the cover gives way to the text.
const TEXT_MIN: f32 = 290.0;
const COVER_MIN: f32 = 96.0;
/// Line height of the title, and of a text that sets none.
const TITLE_LINE: f32 = 1.2;
const LINE: f32 = 1.3;

/// How wide the cover and the text next to it are.
#[derive(Debug, Clone, Copy)]
pub struct Room {
    pub cover: f32,
    pub text: f32,
}

impl Room {
    pub fn of(state: &Listen) -> Self {
        Self::within(state.page_width() - 2.0 * metrics::PAGE_PADDING_X)
    }

    fn within(width: f32) -> Self {
        let both = width - metrics::space_md();
        let cover = (both - TEXT_MIN).clamp(COVER_MIN, COVER);
        Self { cover, text: (both - cover).max(100.0) }
    }
}

/// The rows that parts of these widths fill, one after the other like a wrapping [`Row`].
pub fn rows(widths: impl IntoIterator<Item = f32>, gap: f32, room: f32) -> usize {
    let (mut rows, mut x) = (0, f32::INFINITY);
    for w in widths {
        if x + gap + w > room {
            (rows, x) = (rows + 1, w);
        } else {
            x += gap + w;
        }
    }
    rows
}

/// The rows of texts of size `size`.
pub fn text_rows<'t>(texts: impl IntoIterator<Item = &'t str>, size: f32, gap: f32, room: f32) -> usize {
    rows(texts.into_iter().map(|s| super::drawn_px(s, size, Weight::Normal)), gap, room)
}

/// The height of `n` rows of `height` with the usual gap.
pub fn rows_height(n: usize, height: f32) -> f32 {
    n as f32 * (height + metrics::space_sm()) - if n > 0 { metrics::space_sm() } else { 0.0 }
}

/// A line of a text of size `size`.
pub fn line(size: f32) -> f32 {
    (size * LINE).ceil()
}

/// The width of UI text (English, shown translated) in a button without its padding.
pub fn label_px(text: &'static str, weight: Weight) -> f32 {
    super::drawn_px(crate::i18n::tr(text), metrics::font_md(), weight)
}

/// The width of the wide Play button.
pub fn play_px(behavior: PlayBehavior) -> f32 {
    48.0 + metrics::font_lg() + metrics::space_sm() + label_px(behavior.button_label(), Weight::Semibold)
}

/// The height of `n` rows of buttons.
pub fn buttons_height(n: usize) -> f32 {
    rows_height(n, line(metrics::font_md()) + 18.0)
}

/// A button with an icon and, unless `named` is off, its name; then the name is its tip.
pub fn named_button<'a>(
    state: &Listen,
    glyph: Icon,
    name: &'static str,
    named: bool,
    msg: Message,
) -> Element<'a, Message> {
    let t = state.tokens;
    let text = named.then(|| label_w(name, metrics::font_md(), t.foreground, Weight::Medium));
    let content = row![icon(glyph, metrics::font_lg(), t.foreground)]
        .push(text)
        .spacing(metrics::space_sm())
        .align_y(Alignment::Center);
    let b = button(content).padding(Padding::from([8.0, 14.0])).style(style::default_button(t)).on_press(msg);
    if named { b.into() } else { super::tip::tip(state, b, name, None, super::tip::Position::Bottom) }
}

/// The shuffled ways to play, under the other buttons, and the rows they fill.
pub fn shuffled<'a>(
    room: f32,
    button: impl Fn(Icon, &'static str, PagePlay) -> Element<'a, Message>,
) -> (Element<'a, Message>, usize) {
    let all = [
        ("Shuffle", PagePlay::Shuffle),
        ("Add next shuffled", PagePlay::NextShuffled),
        ("Add last shuffled", PagePlay::LastShuffled),
    ];
    let widths = all.iter().map(|(name, _)| named_px(label_px(name, Weight::Medium)));
    let n = rows(widths, metrics::space_sm(), room);
    let all = all.into_iter().map(|(name, kind)| button(Icon::LuShuffle, name, kind));
    let all = Row::with_children(all).spacing(metrics::space_sm());
    (all.wrap().vertical_spacing(metrics::space_sm()).into(), n)
}

/// The width of an icon button.
pub fn icon_px(size: f32, padding: f32) -> f32 {
    size + 2.0 * padding
}

/// How the buttons under the title are laid out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Buttons {
    /// In one row, the last ones at the right edge.
    Row,
    /// In two rows with their names.
    Wrapped,
    /// Only the first button and the shuffled ones keep their names.
    Icons,
}

/// The buttons under the title, as widths.
pub struct ButtonWidths {
    pub play: f32,
    /// The buttons with a name: their text (each with an icon in front).
    pub named: Vec<f32>,
    pub icons: Vec<f32>,
    /// What stands at the right edge.
    pub right: Vec<f32>,
}

/// Padding of a named button, its icon and the gap after that.
fn named_extra() -> f32 {
    28.0 + metrics::font_lg() + metrics::space_sm()
}

/// The width of a named button with an icon in front of `text` px.
pub fn named_px(text: f32) -> f32 {
    text + named_extra()
}

impl ButtonWidths {
    fn all(&self, names: bool) -> impl Iterator<Item = f32> {
        let named =
            self.named.iter().map(move |w| if names { named_px(*w) } else { named_px(-metrics::space_sm()) });
        std::iter::once(self.play)
            .chain(named)
            .chain(self.icons.iter().copied())
            .chain(self.right.iter().copied())
    }

    /// The layout for `room` px and the number of rows it fills.
    pub fn layout(&self, room: f32) -> (Buttons, usize) {
        let gaps = 2.0 * metrics::space_md() - metrics::space_sm();
        let one_row: f32 =
            self.all(true).map(|w| w + metrics::space_sm()).sum::<f32>() - metrics::space_sm() + gaps;
        if one_row <= room {
            return (Buttons::Row, 1);
        }
        match rows(self.all(true), metrics::space_sm(), room) {
            n @ ..=2 => (Buttons::Wrapped, n),
            _ => (Buttons::Icons, rows(self.all(false), metrics::space_sm(), room)),
        }
    }
}

/// The buttons in the chosen layout.
pub fn buttons<'a>(
    layout: Buttons,
    left: Vec<Element<'a, Message>>,
    right: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let line = |all: Vec<Element<'a, Message>>| {
        Row::with_children(all).spacing(metrics::space_sm()).align_y(Alignment::Center)
    };
    if layout == Buttons::Row {
        return row![line(left), space::horizontal(), line(right)]
            .align_y(Alignment::Center)
            .spacing(metrics::space_md())
            .into();
    }
    line(left.into_iter().chain(right).collect()).wrap().vertical_spacing(metrics::space_sm()).into()
}

/// The size of a title when there is room for it.
fn title_size(title: &str) -> f32 {
    match title.chars().count() {
        0..=20 => 44.0,
        21..=30 => 38.0,
        31..=45 => 32.0,
        _ => 28.0,
    }
}

/// `title` and its size in a box of `width` x `height`: smaller when it does not fit, and cut when that is not
/// enough. Lines break between words only.
fn fit(title: &str, width: f32, height: f32) -> (String, f32) {
    let fits = |s: &str, size: f32| {
        let area = super::wrapped_size(s, width, size, TITLE_LINE, Weight::ExtraBold);
        area.width <= width && area.height <= height.max(size * TITLE_LINE) + 1.0
    };
    let size = title_size(title);
    let sizes = [size, 38.0, 32.0, 28.0, 24.0];
    if let Some(size) = sizes.into_iter().filter(|s| *s <= size).find(|s| fits(title, *s)) {
        return (title.to_string(), size);
    }
    let size = size.min(28.0);
    let word = |w: &str| super::ellipsize_drawn(w, width, size, &[Weight::ExtraBold]);
    let title = title.split(' ').map(word).collect::<Vec<_>>().join(" ");
    let mut room = super::text_px(&title, size);
    loop {
        let cut = super::ellipsize_px(&title, room, size);
        if fits(&cut, size) || room <= size {
            return (cut, size);
        }
        room *= 0.96;
    }
}

/// The title of the page in `width` x `height` px ([`fit`]), and two lines where what may go above the cover
/// ([`SPARE`]) has room for them. `title` is user data and shown untranslated.
pub fn title<'a>(title: &str, color: Color, width: f32, height: f32) -> Element<'a, Message> {
    let two_lines = 2.0 * 28.0 * TITLE_LINE;
    let (title, size) = fit(title, width, height.max(two_lines.min(height + SPARE)));
    super::verbatim(title, super::font(Weight::ExtraBold))
        .size(size)
        .color(color)
        .line_height(TITLE_LINE)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long() -> String {
        "A rather long name of a playlist for the evening ".repeat(5)
    }

    #[test]
    fn ordinary_names_keep_their_size() {
        for (name, size) in [
            ("Night Drive", 44.0),
            ("봄날의 기억", 44.0),
            ("Songs for the long drive", 38.0),
            ("Everything I have listened to in 2024", 32.0),
            ("The Extraordinarily Long Named Orchestra of the Northern Lights", 28.0),
        ] {
            for width in [465.0, 965.0] {
                assert_eq!(fit(name, width, 140.0), (name.to_string(), size), "in {width} px");
            }
        }
    }

    #[test]
    fn a_title_never_leaves_its_box() {
        for (width, height) in [(965.0, 140.0), (465.0, 140.0), (290.0, 90.0), (207.0, 60.0), (120.0, 40.0)] {
            for name in ["Night Drive", &long(), &"Unbreakable".repeat(18), &"봄날의기억".repeat(20)] {
                let (shown, size) = fit(name, width, height);
                let area = super::super::wrapped_size(&shown, width, size, TITLE_LINE, Weight::ExtraBold);
                assert!(area.width <= width, "{shown:?} is {} wide in {width}", area.width);
                assert!(area.height <= height.max(size * TITLE_LINE) + 1.0, "{shown:?}: {}", area.height);
                assert!(size >= 24.0 && !shown.is_empty());
            }
        }
        assert_eq!(fit("Night Drive", 207.0, 60.0).0, "Night Drive");
        assert!(
            fit(&long(), 465.0, 140.0).0.starts_with("A rather long name of a playlist for the evening A")
        );
    }

    #[test]
    fn the_cover_gives_way_only_in_a_narrow_window() {
        // 1200 px with the widest standard sidebar.
        assert_eq!(Room::within(731.0).cover, COVER);
        let narrow = Room::within(311.0);
        assert!(narrow.cover >= COVER_MIN && narrow.text > 190.0, "{narrow:?}");
    }

    #[test]
    fn buttons_lose_their_names_only_when_two_rows_are_not_enough() {
        let widths =
            ButtonWidths { play: 100.0, named: vec![60.0, 60.0], icons: vec![33.0], right: vec![36.0] };
        assert_eq!(widths.layout(500.0), (Buttons::Row, 1));
        assert_eq!(widths.layout(290.0), (Buttons::Wrapped, 2));
        assert_eq!(widths.layout(200.0), (Buttons::Icons, 2));
    }
}
