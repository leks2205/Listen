//! The Artists and Album Artists pages, on the item list component
//! (`ui::list`): table, grid or detail, selection, keyboard, hover controls.
//! The sort, search and filter widgets of the header come from `ui::list::header`.

use super::list::ListView;
use super::plural;
use crate::app::list::ListId;
use crate::app::{Listen, Message};
use iced::Element;

pub fn view(state: &Listen, id: ListId) -> Element<'_, Message> {
    let list = state.library.artist_rows(&id);
    let title = if id == ListId::AlbumArtists { "Album Artists" } else { "Artists" };
    let count = if list.done {
        plural(list.rows.len(), "artist")
    } else {
        crate::i18n::trf("{}+ artists", &[&list.rows.len()])
    };
    ListView::new(state, id, &list.rows)
        .title(title)
        .subtitle(count)
        .loading(list.loading)
        .done(list.done)
        .empty("No artists.")
        .view()
}
