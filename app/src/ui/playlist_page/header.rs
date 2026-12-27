//! The top of the playlist page: header block, description and toolbar
//! (Feishin `playlist-detail-song-list-header.tsx`).

use crate::app::album_page::{PagePlay, TrackSort};
use crate::app::playlists::PlaylistPageMsg as P;
use crate::app::{Listen, Message, PlaylistDetail};
use crate::icons::Icon;
use crate::style::{self, metrics};
use crate::ui::album_detail::format;
use crate::ui::list::anchor::anchored;
use crate::ui::page_header::{self, COVER};
use crate::ui::{button_label, cover, data_label, data_label_w, icon, label, label_w, song_cover};
use iced::font::Weight;
use iced::widget::{Column, Row, button, column, container, pick_list, row, stack, text_input};
use iced::{Alignment, Color, Element, Length, Padding};
use listen_core::model::Song;
use listen_core::settings::PlaylistTarget;
use listen_source::Capabilities;

/// Height of the header block with its background.
pub const HEADER_H: f32 = 362.0;
/// Height of the collapsed header (title bar with Play).
pub const COLLAPSED_H: f32 = 76.0;
/// Height of the search / sort row (see [`toolbar_height`]).
pub const TOOLBAR_H: f32 = 64.0;

fn msg(m: P) -> Message {
    Message::PlaylistPage(m)
}

fn text_width(state: &Listen) -> f32 {
    (state.page_width() - 2.0 * metrics::PAGE_PADDING_X).max(200.0)
}

/// The description shown under the header (none while collapsed).
fn description(detail: &PlaylistDetail) -> Option<String> {
    detail.playlist.description.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(String::from)
}

/// Exact height of [`lead`] (the list needs it to virtualize the rows).
pub fn lead_height(state: &Listen, detail: &PlaylistDetail) -> f32 {
    let page = &state.playlist_page;
    if page.collapsed {
        return COLLAPSED_H + toolbar_height(state, detail);
    }
    let comment = match description(detail) {
        Some(text) => {
            let w = text_width(state);
            let long = format::comment_is_long(&text, w);
            format::comment_height(&text, page.comment_open, w) + if long { 28.0 } else { 0.0 } + 12.0
        }
        None => 0.0,
    };
    HEADER_H + toolbar_height(state, detail) + comment
}

pub fn lead<'a>(state: &'a Listen, detail: &'a PlaylistDetail) -> Element<'a, Message> {
    let mut out = Column::new();
    if state.playlist_page.collapsed {
        out = out.push(collapsed(state, detail));
    } else {
        out = out.push(header(state, detail));
    }
    out = out.push(toolbar(state, detail));
    if !state.playlist_page.collapsed
        && let Some(c) = comment(state, detail)
    {
        out = out.push(c);
    }
    out.into()
}

/// The album-style cover: the playlist's own image, else a mosaic of its first songs' covers.
pub fn cover_art<'a>(state: &Listen, detail: &PlaylistDetail, size: f32) -> Element<'a, Message> {
    let radius = metrics::radius_md();
    if detail.playlist.image.is_some() || detail.songs.len() < 4 {
        return cover(state, detail.playlist.image.as_ref(), size, radius, Icon::LuListMusic);
    }
    mosaic(state, &detail.songs, size, radius)
}

/// 2 x 2 covers of distinct albums (else the first songs).
fn mosaic<'a>(state: &Listen, songs: &[Song], size: f32, radius: f32) -> Element<'a, Message> {
    let mut picks: Vec<&Song> = Vec::new();
    for s in songs {
        if picks.len() == 4 {
            break;
        }
        if !picks.iter().any(|p| p.album_id.is_some() && p.album_id == s.album_id) {
            picks.push(s);
        }
    }
    for s in songs {
        if picks.len() == 4 {
            break;
        }
        if !picks.iter().any(|p| std::ptr::eq(*p, s)) {
            picks.push(s);
        }
    }
    let half = size / 2.0;
    let tile = |i: usize| song_cover(state, picks[i], half, 0.0);
    container(column![row![tile(0), tile(1)], row![tile(2), tile(3)]])
        .width(size)
        .height(size)
        .clip(true)
        .style(move |_| container::Style { border: iced::border::rounded(radius), ..Default::default() })
        .into()
}

fn badge<'a>(state: &Listen, text: impl Into<String>) -> Element<'a, Message> {
    let t = state.tokens;
    container(label_w(text.into(), metrics::font_xs(), t.foreground, Weight::Semibold))
        .padding(Padding::from([2.0, 8.0]))
        .style(move |_| container::Style {
            background: Some(iced::Background::Color(style::alpha(t.foreground, 0.14))),
            border: iced::border::rounded(999),
            ..Default::default()
        })
        .into()
}

/// The buttons under the title, in `room` px, and their height.
fn play_row<'a>(state: &'a Listen, detail: &'a PlaylistDetail, room: f32) -> (Element<'a, Message>, f32) {
    let t = state.tokens;
    let has_songs = !detail.songs.is_empty();
    let behavior = state.play_behavior();
    let play = button(
        row![
            icon(Icon::LuPlay, metrics::font_lg(), Color::BLACK),
            label_w(behavior.button_label(), metrics::font_md(), Color::BLACK, Weight::Semibold)
        ]
        .spacing(metrics::space_sm())
        .align_y(Alignment::Center),
    )
    .padding(Padding::from([9.0, 24.0]))
    .style(style::wide_play_button(t))
    .on_press_maybe(has_songs.then(|| msg(P::Play(PagePlay::of_behavior(behavior)))));
    let play = crate::ui::long_press::long_press(play, msg(P::Play(PagePlay::long_press_of(behavior))));
    let named = if has_songs { &["Add next", "Add last"][..] } else { &[] };
    let widths = page_header::ButtonWidths {
        play: page_header::play_px(behavior),
        named: named.iter().map(|name| page_header::label_px(name, Weight::Medium)).collect(),
        icons: has_songs.then(|| page_header::icon_px(metrics::font_lg(), 8.0)).into_iter().collect(),
        right: vec![page_header::icon_px(metrics::font_xl(), 8.0)],
    };
    let (layout, mut rows) = widths.layout(room);
    let text_button = |glyph: Icon, name: &'static str, kind: PagePlay| {
        page_header::named_button(state, glyph, name, true, msg(P::Play(kind)))
    };
    let queue_button = |glyph: Icon, name: &'static str, kind: PagePlay| {
        let names = layout != page_header::Buttons::Icons;
        page_header::named_button(state, glyph, name, names, msg(P::Play(kind)))
    };
    let open = state.playlist_page.play_menu;
    let chevron = button(icon(
        if open { Icon::LuChevronUp } else { Icon::LuChevronDown },
        metrics::font_lg(),
        t.foreground,
    ))
    .padding(8)
    .style(style::icon_button(t, open))
    .on_press(msg(P::TogglePlayMenu));
    let chevron =
        crate::ui::tip::tip(state, chevron, "More play options", None, crate::ui::tip::Position::Bottom);

    let mut left = vec![play];
    if has_songs {
        left.push(queue_button(Icon::LuSkipForward, "Add next", PagePlay::Next));
        left.push(queue_button(Icon::RiPlayListAddLine, "Add last", PagePlay::Last));
        left.push(chevron);
    }
    let more = anchored(
        crate::ui::tip::tip(
            state,
            button(icon(Icon::LuEllipsis, metrics::font_xl(), t.foreground))
                .padding(8)
                .style(style::icon_button(t, false))
                .on_press(Message::Noop),
            "More options",
            None,
            crate::ui::tip::Position::Bottom,
        ),
        |b| msg(P::More(iced::Point::new(b.x, b.y + b.height + 4.0))),
    );
    let mut col = Column::new().spacing(metrics::space_sm());
    col = col.push(page_header::buttons(layout, left, vec![more]));
    if open && has_songs {
        let (shuffled, more) = page_header::shuffled(room, text_button);
        col = col.push(shuffled);
        rows += more;
    }
    (col.into(), page_header::buttons_height(rows))
}

/// Upload and delete buttons over the cover (servers that store covers, own playlists). One the server made
/// from the songs can't be deleted.
fn cover_with_controls<'a>(state: &'a Listen, detail: &'a PlaylistDetail, size: f32) -> Element<'a, Message> {
    let t = state.tokens;
    let art = cover_art(state, detail, size);
    let caps = state.playlist_caps(&detail.playlist);
    if !(state.playlist_is_mine(&detail.playlist) && caps.contains(Capabilities::PLAYLIST_IMAGE)) {
        return art;
    }
    let small = |glyph: Icon, m: Message| {
        button(icon(glyph, metrics::font_md(), Color::WHITE))
            .padding(6)
            .style(move |_, _| button::Style {
                background: Some(iced::Background::Color(Color { a: 0.7, ..Color::BLACK })),
                text_color: Color::WHITE,
                border: iced::border::rounded(999).color(t.border).width(1),
                ..Default::default()
            })
            .on_press(m)
    };
    let uploaded = state.library.uploaded_covers.contains(&detail.playlist.id);
    if state.playlist_page.cover_saving.as_ref() == Some(&detail.playlist.id) {
        let saving = container(label("Saving…", metrics::font_sm(), Color::WHITE))
            .padding(Padding::from([4.0, 8.0]))
            .style(|_| container::Style {
                background: Some(Color { a: 0.7, ..Color::BLACK }.into()),
                border: iced::border::rounded(999),
                ..Default::default()
            });
        let saving = container(saving).padding(8).align_right(size).align_bottom(size);
        return stack![art, saving].into();
    }
    let controls = container(
        row![small(Icon::LuPlus, msg(P::CoverPick))]
            .push(uploaded.then(|| small(Icon::LuTrash2, msg(P::CoverDelete))))
            .spacing(metrics::space_xs()),
    )
    .width(size)
    .height(size)
    .padding(8)
    .align_right(size)
    .align_bottom(size);
    stack![art, controls].into()
}

fn header<'a>(state: &'a Listen, detail: &'a PlaylistDetail) -> Element<'a, Message> {
    let t = state.tokens;
    let p = &detail.playlist;
    let mut kind = Row::new().spacing(metrics::space_sm()).align_y(Alignment::Center);
    kind = kind.push(label_w("PLAYLIST", metrics::font_md(), t.foreground, Weight::Semibold));
    kind = kind.push(badge(state, if p.public { "Public" } else { "Private" }));
    if state.is_smart(&p.id) {
        kind = kind.push(crate::ui::smart_playlist::badge(t));
    }

    let mut meta = Row::new().spacing(metrics::space_sm()).align_y(Alignment::Center);
    meta = meta.push(label("♫", metrics::font_md(), t.foreground));
    let mut items: Vec<String> = Vec::new();
    if let Some(owner) = p.owner.as_deref().filter(|o| !o.is_empty()) {
        items.push(owner.to_string());
    }
    let count = p.song_count.map_or(detail.songs.len(), |n| n as usize).max(detail.songs.len());
    items.push(crate::ui::plural(count, "song"));
    let duration = if p.duration.is_zero() {
        crate::app::playlists::rows::total_duration(&detail.songs)
    } else {
        p.duration
    };
    if !duration.is_zero() {
        items.push(format::duration_words(duration));
    }
    let room = page_header::Room::of(state);
    let (buttons, buttons_height) = play_row(state, detail, room.text);
    let md = metrics::font_md();
    let facts = items.iter().flat_map(|f| ["•", f.as_str()]);
    let facts = page_header::text_rows(facts, md, metrics::space_sm(), room.text);
    let facts_height = page_header::rows_height(facts, page_header::line(md));
    let title_height =
        COVER - page_header::line(md) - facts_height - buttons_height - 3.0 * metrics::space_sm();
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            meta = meta.push(label("•", metrics::font_md(), t.muted));
        }
        // The owner's name; the rest is translated above.
        meta = meta.push(data_label(item, metrics::font_md(), t.foreground));
    }

    let info = column![
        kind,
        page_header::title(&p.name, t.foreground, room.text, title_height),
        meta.wrap().vertical_spacing(metrics::space_sm()),
        buttons
    ]
    .spacing(metrics::space_sm())
    .width(Length::Fill);
    let body = row![
        cover_with_controls(state, detail, room.cover),
        container(info).align_bottom(COVER + page_header::SPARE).width(Length::Fill)
    ]
    .spacing(metrics::space_md())
    .align_y(Alignment::End);
    stack![
        crate::ui::header_background(
            state,
            p.image.as_ref().or_else(|| detail.songs.first().and_then(|s| s.image.as_ref())),
            HEADER_H,
            crate::app::appearance::BlurKind::Album
        ),
        container(body)
            .padding(Padding {
                top: 80.0 - page_header::SPARE,
                right: metrics::PAGE_PADDING_X,
                bottom: 32.0,
                left: metrics::PAGE_PADDING_X
            })
            .height(HEADER_H)
            .clip(true),
    ]
    .height(HEADER_H)
    .into()
}

/// The collapsed header: Play, name and badges.
fn collapsed<'a>(state: &'a Listen, detail: &'a PlaylistDetail) -> Element<'a, Message> {
    let t = state.tokens;
    let p = &detail.playlist;
    let play = button(icon(Icon::LuPlay, metrics::font_lg(), Color::BLACK))
        .padding(12)
        .style(style::wide_play_button(t))
        .on_press_maybe(
            (!detail.songs.is_empty()).then(|| msg(P::Play(PagePlay::of_behavior(state.play_behavior())))),
        );
    let count = p.song_count.map_or(detail.songs.len(), |n| n as usize).max(detail.songs.len());
    // The badges keep their place next to a long name.
    let badges =
        [crate::i18n::tr(if p.public { "Public" } else { "Private" }).to_string(), count.to_string()];
    let duration = (!p.duration.is_zero()).then(|| format::duration_words(p.duration));
    let badges = badges
        .iter()
        .chain(&duration)
        .map(|s| crate::ui::drawn_px(s, metrics::font_xs(), Weight::Semibold) + 16.0 + metrics::space_md());
    let play_px = page_header::icon_px(metrics::font_lg(), 12.0) + metrics::space_md();
    let room = (text_width(state) - play_px - badges.sum::<f32>()).max(60.0);
    let name = crate::ui::ellipsize_bold_px(&crate::ui::ellipsize(&p.name, 60), room, 28.0);
    let mut bar = Row::new()
        .spacing(metrics::space_md())
        .align_y(Alignment::Center)
        .push(play)
        .push(data_label_w(name, 28.0, t.foreground, Weight::Bold))
        .push(badge(state, if p.public { "Public" } else { "Private" }));
    if !p.duration.is_zero() {
        bar = bar.push(badge(state, format::duration_words(p.duration)));
    }
    bar = bar.push(badge(state, count.to_string()));
    container(bar)
        .padding(Padding::from([0.0, metrics::PAGE_PADDING_X]))
        .height(COLLAPSED_H)
        .center_y(COLLAPSED_H)
        .into()
}

/// Search, sort, order, filters, the Tracks / Albums switch, refresh, Edit and the collapse arrow.
/// When they do not fit next to a search box, the ones between the search and the collapse arrow go into rows
/// of their own ([`toolbar_rows`]).
fn toolbar<'a>(state: &'a Listen, detail: &'a PlaylistDetail) -> Element<'a, Message> {
    let t = state.tokens;
    let page = &state.playlist_page;
    let editing = page.edit.is_some();
    let target = state.playlist_target_shown();
    let on = |m: Message| (!editing).then_some(m);
    let tool = |glyph: Icon, active: bool, m: Option<Message>| {
        let b = button(icon(
            glyph,
            metrics::font_lg(),
            if m.is_none() {
                t.muted
            } else if active {
                t.primary
            } else {
                t.foreground
            },
        ))
        .padding(8)
        .style(style::icon_button(t, active))
        .on_press_maybe(m);
        crate::ui::tip::tip_icon(state, b, glyph, crate::ui::tip::Position::Bottom)
    };

    let search = text_input(crate::i18n::tr("Search"), &page.search)
        .font(crate::ui::font_for(&page.search, crate::appearance::current_font()))
        .padding(Padding::from([8.0, 14.0]))
        .style(style::input(t))
        .on_input_maybe((!editing).then_some(|s| msg(P::Search(s))))
        .width(Length::Fill);
    let mut r = Row::new().spacing(metrics::space_sm()).align_y(Alignment::Center).push(search);
    let mut tools = Vec::new();
    if !page.search.is_empty() && !editing {
        r = r.push(tool(Icon::LuX, false, Some(msg(P::Search(String::new())))));
    }
    // Tracks <-> Albums.
    let (to, name) = match target {
        PlaylistTarget::Tracks => (PlaylistTarget::Albums, "Tracks"),
        PlaylistTarget::Albums => (PlaylistTarget::Tracks, "Albums"),
    };
    tools.push(
        button(button_label(name, metrics::font_md(), Weight::Medium))
            .padding(Padding::from([8.0, 12.0]))
            .style(style::default_button(t))
            .on_press_maybe(on(msg(P::Target(to))))
            .into(),
    );
    let sort = pick_list(TrackSort::ALL, Some(page.sort), |s| msg(P::Sort(s))).width(150);
    if editing {
        let sort = label(page.sort.label(), metrics::font_md(), t.muted);
        tools.push(container(sort).width(150).padding(8).into());
    } else {
        tools.push(sort.into());
    }
    tools.push(tool(
        if page.desc { Icon::LuArrowDown } else { Icon::LuArrowUp },
        false,
        on(msg(P::ToggleOrder)),
    ));
    tools.push(tool(Icon::LuFilter, page.filters.active(), on(msg(P::OpenFilters))));
    tools.push(tool(Icon::LuRefreshCw, false, on(msg(P::Refresh))));

    if edits_rules(state, detail) {
        tools.push(
            button(button_label("Edit rules", metrics::font_md(), Weight::Medium))
                .padding(Padding::from([8.0, 12.0]))
                .style(style::default_button(t))
                .on_press_maybe(on(Message::Smart(crate::app::smart_playlist::SmartMsg::Edit(
                    detail.playlist.id.clone(),
                ))))
                .into(),
        );
    }
    // Edit / Save and replace / Cancel.
    if state.playlist_can_edit() && target == PlaylistTarget::Tracks {
        match &page.edit {
            Some(edit) => {
                tools.push(
                    button(button_label("Save and replace", metrics::font_md(), Weight::Semibold))
                        .padding(Padding::from([8.0, 12.0]))
                        .style(style::primary_button(t))
                        .on_press_maybe((!edit.saving).then(|| msg(P::EditSave)))
                        .into(),
                );
                tools.push(
                    button(button_label("Order for smooth mixing", metrics::font_md(), Weight::Medium))
                        .padding(Padding::from([8.0, 12.0]))
                        .style(style::default_button(t))
                        .on_press_maybe((!edit.saving).then(|| msg(P::EditSmooth)))
                        .into(),
                );
                tools.push(
                    button(label_w("Cancel", metrics::font_md(), t.foreground, Weight::Medium))
                        .padding(Padding::from([8.0, 12.0]))
                        .style(style::default_button(t))
                        .on_press(msg(P::EditCancel))
                        .into(),
                );
            }
            None => {
                tools.push(
                    button(label_w("Edit", metrics::font_md(), t.foreground, Weight::Medium))
                        .padding(Padding::from([8.0, 12.0]))
                        .style(style::default_button(t))
                        .on_press(msg(P::EditStart))
                        .into(),
                );
            }
        }
    }
    let rows = toolbar_rows(state, detail);
    let below = if rows == 0 {
        r = tools.into_iter().fold(r, Row::push);
        None
    } else {
        let tools = Row::with_children(tools).spacing(metrics::space_sm()).align_y(Alignment::Center);
        Some(tools.wrap().vertical_spacing(metrics::space_sm()))
    };
    r = r.push(tool(
        if page.collapsed { Icon::LuChevronDown } else { Icon::LuChevronUp },
        false,
        Some(msg(P::ToggleCollapsed)),
    ));
    let id = state.playlist_list_id(&detail.playlist.id);
    let config = state.config.settings.lists.config(id.kind());
    r = r.push(crate::ui::list::header::toolbar(state, &id, &config));
    let height = toolbar_height(state, detail);
    container(column![r].push(below).spacing(metrics::space_sm()))
        .padding(Padding::from([0.0, metrics::PAGE_PADDING_X]))
        .height(height)
        .center_y(height)
        .into()
}

/// Whether the toolbar offers "Edit rules".
fn edits_rules(state: &Listen, detail: &PlaylistDetail) -> bool {
    state.is_smart(&detail.playlist.id) && state.smart_supported() && state.playlist_is_mine(&detail.playlist)
}

/// The rows the tools fill below the search box; 0 when they fit next to it.
fn toolbar_rows(state: &Listen, detail: &PlaylistDetail) -> usize {
    /// What the search box needs to be of use.
    const SEARCH: f32 = 60.0;
    let page = &state.playlist_page;
    let target = state.playlist_target_shown();
    let named = |name: &'static str, weight| 24.0 + page_header::label_px(name, weight);
    let tool = page_header::icon_px(metrics::font_lg(), 8.0);
    let mut widths =
        vec![named(if target == PlaylistTarget::Tracks { "Tracks" } else { "Albums" }, Weight::Medium)];
    widths.extend([150.0, tool, tool, tool]);
    if edits_rules(state, detail) {
        widths.push(named("Edit rules", Weight::Medium));
    }
    if state.playlist_can_edit() && target == PlaylistTarget::Tracks {
        if page.edit.is_some() {
            widths.push(named("Save and replace", Weight::Semibold));
            widths.push(named("Order for smooth mixing", Weight::Medium));
            widths.push(named("Cancel", Weight::Medium));
        } else {
            widths.push(named("Edit", Weight::Medium));
        }
    }
    let gap = metrics::space_sm();
    let clear = if page.search.is_empty() || page.edit.is_some() { 0.0 } else { tool + gap };
    let beside = SEARCH + clear + 2.0 * (tool + gap) + widths.iter().map(|w| w + gap).sum::<f32>();
    let room = text_width(state);
    if beside <= room { 0 } else { page_header::rows(widths, gap, room) }
}

/// The height of [`toolbar`].
fn toolbar_height(state: &Listen, detail: &PlaylistDetail) -> f32 {
    let button = page_header::line(metrics::font_md()) + 16.0;
    TOOLBAR_H + toolbar_rows(state, detail) as f32 * (button + metrics::space_sm())
}

/// The description, collapsed to 75 px with a show more / less line.
fn comment<'a>(state: &'a Listen, detail: &'a PlaylistDetail) -> Option<Element<'a, Message>> {
    let text = description(detail)?;
    let t = state.tokens;
    let w = text_width(state);
    let long = format::comment_is_long(&text, w);
    let open = state.playlist_page.comment_open;
    let height = format::comment_height(&text, open, w);
    let body = container(
        crate::ui::verbatim(text, crate::ui::font(Weight::Normal))
            .size(metrics::font_md())
            .color(t.foreground)
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill),
    )
    .height(if long && !open { Length::Fixed(height) } else { Length::Shrink })
    .clip(true);
    let mut col = Column::new().push(body);
    if long {
        col = col.push(
            button(label(if open { "Show less" } else { "Show more" }, metrics::font_sm(), t.primary))
                .padding(Padding::from([4.0, 0.0]))
                .style(style::bare_button(t))
                .on_press(msg(P::ToggleComment)),
        );
    }
    Some(
        container(col.spacing(4))
            .padding(Padding {
                top: 0.0,
                right: metrics::PAGE_PADDING_X,
                bottom: 12.0,
                left: metrics::PAGE_PADDING_X,
            })
            .into(),
    )
}
