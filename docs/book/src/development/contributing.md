# Rules for contributors

Short rules for anyone (person or AI agent) changing this repository. Read them before your first
change; the rest of this guide (architecture, building, tests, translations, DJ transitions) has the
details.

## Before you commit

- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`. The iced simulator tests in `app/tests/` need a desktop (GPU) session, and
  CI can't run them (see [Tests](tests.md) for what CI runs), so run them yourself.
- App unit tests live in the lib target: `cargo test -p listen --lib <name>` (`--bin listen` has none
  and passes vacuously).
- A user-visible change updates `docs/book/src/` in the same commit; new UI strings get their translations
  in `app/i18n/listen/<code>.json` (German and the other UI languages) and the same entries in the generated
  `app/i18n/<code>.json` (see [Translations](translations.md); `merged_tables_carry_every_listen_entry` checks the
  pairs, `no_new_ui_string_is_translated_only_into_german` that no new string exists only in German).

## Rules that break things far away

- **Never remove or rename a settings field.** Old `config.toml` files must load and round-trip
  (`v0_23_config_round_trips_unchanged`); keep an unused field and document it as unused.
- **The crates under `crates/` are also built by another app pinned to a commit** — every one except
  `listen-rip` and `listen-visualizer` (the desktop-only CD ripper and visualizer): don't rename or
  remove their public items; add the new one and keep the old one working. A crate that becomes
  desktop-only, or a new shared one, updates this list.
- **Tracked files and commit messages carry no personal names, e-mail addresses or private host
  names**, and no attribution trailers. Notes about who reported what go in `docs/PROGRESS.md`
  (git-ignored).
- **A stream URL never goes into a command line.** Server URLs carry the login (Subsonic `u`/`t`/`s`,
  Jellyfin `apiKey`) and every local user can read a process's arguments. Hand URLs to mpv over IPC
  (`loadfile`, as `listen-player` does) or as a playlist on stdin (`--playlist=-`, as
  `listen_analysis::decode` does); local file paths may stay in argv.
- **Tests that need the network, a real device or a running service are `#[ignore = "live: …"]`**
  (run them with `-- --ignored`). An early `return` when an environment variable is missing makes
  them pass without testing anything, and nobody sees that they never ran.
- **Snapshot tests are render checks, not comparisons.** Each run deletes the old PNG and writes a
  new one, so a snapshot test fails only when the page panics. A test whose name promises how a page
  looks (`*_fits_*`) asserts on widget bounds or text. Don't snapshot content chosen at random (e.g.
  the Recommended strip): two runs can't be compared by eye. Look at it once by hand; test the
  behaviour instead.

## Where shared helpers live

Look here before writing a helper; the tests in `app/src/source_rules.rs` fail on some copies.

| Helper | Where | Use it for |
|---|---|---|
| `Song::new`, `Album::new` | `crates/listen-core/src/model.rs` | every song or album outside a source mapper (tests too); set the rest on top |
| `text::fold` | `crates/listen-core/src/text.rs` | comparing names: lower case, letters and digits only |
| `text::without_brackets` (crate-private) | `crates/listen-core/src/text.rs` | song and release keys: cut every bracketed extra |
| script checks (`is_hangul`, `is_kanji`, `has_cjk`, …) | `crates/listen-lyrics/src/gemini.rs` (`is_hangul` lists all six) | six on purpose with different ranges: pick by range, don't merge |
| `USER_AGENT`, `MUSICBRAINZ_USER_AGENT` | `crates/listen-core/src/lib.rs` | every reqwest client; the second one for MusicBrainz |
| `markup::notification_body` | `crates/listen-core/src/markup.rs` | every desktop notification body (escapes for servers that read markup) |
| `Listen::listen_server`, `ListenServer` | `app/src/app/history_sync.rs` | every listen-server feature: address, token, URLs; requests go through `self.http` with a per-request `.timeout` (`listen_server_features_use_the_shared_client` checks) |
| `bind`, `serve`, `read_head`, `respond` | `app/src/remote/mod.rs` | every local HTTP server (remote control, MCP) |
| `tray_menu::menu`, `TrayCmd` | `app/src/tray_menu.rs` | tray entries, on Linux and Windows |
| `MusicSource::remove_playlist_entries`, `move_playlist_entry`, `set_playlist_entries_order`, `locate_entries` | `crates/listen-source/src/lib.rs` | removing, moving and sorting songs of a playlist the user looks at: takes the whole view the user chose in, so an old one never changes another song or another copy of it |
| `error_text`, `SPEAKS_HTTP`, `redirect_policy` | `crates/listen-source/src/lib.rs` | the text of a failed request to a server (its reason, never its address) and the redirects its client follows |
| `Continuation`, `next_token`, `song_page` | `crates/listen-ytmusic/src/home.rs` | parsing YouTube Music pages and their next-page tokens |
| `YtDlp::stream_url` | `crates/listen-ytmusic/src/ytdlp.rs` | every yt-dlp stream lookup, audio or video |
| `listen_lastfm::Client` | `crates/listen-lastfm/src/lib.rs` | every Last.fm API call (add a method there) |
| `rank::synced_first` | `crates/listen-lyrics/src/rank.rs` | ordering lyric search results (synced lyrics first) |
| `providers::lrclib` | `crates/listen-lyrics/src/providers.rs` | parsing lrclib answers (`listen_lyrics::lrclib` uses it) |
| `files::load_json`, `load`, `write_atomic`, `write_atomic_private`, `remove` | `crates/listen-core/src/files.rs` | every read and save of a file of Listen's own: a damaged one is set aside instead of replaced, a save is never left half-written (`_private` for secrets: 0600) |
| `files::fit_name` | `crates/listen-core/src/files.rs` | the name of a file or folder made from a title: not too long, no Windows device name (each caller replaces the characters it does not want) |
| `images::fetch_in_turn`, `fetch` | `app/src/images.rs` | every cover over the network: a few at a time from each server, those on the screen first, a busy server left alone for a while |
| `ui::{first_field(), focus_first_field()}` | `app/src/ui/mod.rs` | a dialog with a name to type: the cursor is in the field when it opens |
| `ui::aligned::fitted` | `app/src/ui/aligned.rs` | a paragraph of UI text: in Arabic with Latin words its rows can come out wider than their room and are cut |
| `ui::aligned::aligned`, `aligned_rich` | `app/src/ui/aligned.rs` | centring or right-aligning a text that may be in Arabic, Hebrew, …: `.align_x(..)` with `.width(Fill)` on the text itself draws one right-to-left row outside its box |
| `ui::button_label`, `data_button_label` | `app/src/ui/mod.rs` | the label of a button that is disabled at times: takes the button's dimmed colour (glyphs: `style::dimmed`) |
| `overlay::fit_body` | `app/src/ui/overlay.rs` | the body of a dialog that is not built through `Modal`: keeps the buttons inside a low window |
| `field_width` | `app/src/ui/settings/mod.rs` | a settings text field with buttons beside it |
| `Listen::asked`, `asked_by` | `app/src/app/asks.rs` | every Play or Add on songs that are fetched first: a later Play, Pause, Stop or Clear calls it off, added songs wait for a Play that is still coming |
| `page_header::{Room, title(), buttons()}` | `app/src/ui/page_header.rs` | the header of an album, artist or playlist page: cover, title and buttons share a narrow page, and a long name is cut |
| `set_mark()`, `songs_mut()`, `albums_mut()`, `artists_mut()` | `app/src/app/likes.rs` | every heart, star and follow; a list with songs, albums or artists of its own must be added to the matching `*_mut`, or it keeps old hearts; an answer with songs belongs in `each_song_read()`, so that the history and the downloads learn from it |
| `connected()`, `run()`, `Server` | `app/src/app/test_server.rs` | app unit tests that need a music server: it can refuse changes and be changed by "another client"; `run` finishes a task and everything that follows from its answers |
| `gpu()`, `iced_settings()`, `save_png()`, `layout` | `app/tests/common/` | app tests: hold `gpu()` while a `Simulator` lives, the app's iced settings, render-check PNGs (they compare nothing), `settle()` to feed produced messages back, click points from the app's layout constants (`shared_test_helpers.rs` checks) |

## Traps that already cost a bug

- `mix::Phase`: with DJ transitions on, `Planned` holds for most of every song. `phase != Idle`
  means "a plan exists"; use `Phase::blending()` / `Phase::decks_busy()` for "two decks in use" and
  `Listen::fade_active` for "the 30 ms fade clock must run".
- `Playback::playing` is mpv's "not paused" and is true while mpv idles with nothing loaded; use
  `playing_here()` for "a song plays here".
- `Player::af_command` values are lost whenever mpv rebuilds the filter graph (seek, new file,
  `set_af`); re-send them on `PlayerEvent::Restarted`.
- Analysis store keys: build them with `listen_core::analysis::record_key` / `YTM_PREFIX`; YouTube
  Music records are `ytm:<videoId>`. `ShardStore::open` takes the folder that contains `v1/`.
- Two keys for a song: `listen_core::versions::song_key` folds every version of a song into one
  (DJ dedupe, exclusions); `Listen::server_song_key` is one exact song on one server (caches).
- Every song a DJ adds from outside its own pool (fills, bridges, tempo picks) must pass the scene
  gate (`listen_mix::pool::gate_pool`, `listen_analysis::bridge_scene_gate`).
- iced finds the state of a widget (scroll position, typing focus) by its place in the tree. Anything that
  appears over or beside a page must leave the page where it is: a function that takes `root` always returns
  `stack![root, …]`, also with nothing to add (`source_rules` checks), and `app/tests/overlay.rs` lists every
  layer; add a new one there.
- An iced `Task` is lazy: a method that returns one (`dlna_call`, `player_task`, `start_current`, …)
  has done nothing until the task is returned from `update` or batched into what is. `let _ =`
  silences `#[must_use]` and drops the work.
- "The music stopped with songs queued" is handled in one place, `keep_going` (`app/src/app/transport.rs`);
  extend it instead of adding another special case.
