//! The lyrics that come with a local file: a `.lrc` file beside it, and its tags. Read when a song needs them,
//! not by the scan.

use listen_core::model::Lyrics;
use listen_lyrics::parse_lrc;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::id3::v2::{Frame, Id3v2Tag};
use lofty::tag::{ItemKey, Tag, TagType};
use std::io::Read;
use std::path::Path;

/// No lyrics are longer; a file that is has something else in it.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The lyrics of the audio file at `path`: synchronized ones first, and the `.lrc` file before the tags.
pub fn of(path: &Path) -> Option<Lyrics> {
    let beside = ["lrc", "LRC"].iter().find_map(|e| lrc_file(&path.with_extension(e)));
    if beside.as_ref().is_some_and(|l| l.synced) {
        return beside;
    }
    best(beside.into_iter().chain(in_tags(path)))
}

/// The first synchronized lyrics, else the first.
fn best(all: impl Iterator<Item = Lyrics>) -> Option<Lyrics> {
    let mut all: Vec<Lyrics> = all.collect();
    let at = all.iter().position(|l| l.synced).unwrap_or(0);
    (!all.is_empty()).then(|| all.swap_remove(at))
}

fn parsed(text: &str) -> Option<Lyrics> {
    let lyrics = parse_lrc(text);
    let sung = lyrics.lines.iter().any(|l| !l.text.trim().is_empty());
    sung.then(|| Lyrics { provider: "file".into(), ..lyrics })
}

fn lrc_file(path: &Path) -> Option<Lyrics> {
    if !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(MAX_BYTES + 1).read_to_end(&mut bytes));
    if let Err(e) = read {
        tracing::warn!("{}: {e}", path.display());
        return None;
    }
    (bytes.len() as u64 <= MAX_BYTES).then(|| parsed(&text_of(&bytes)))?
}

/// The text of a file that does not say how it is written: UTF-8, UTF-16 with its mark, else Windows-1252.
fn text_of(bytes: &[u8]) -> String {
    match bytes {
        [0xFF, 0xFE, text @ ..] => utf16(text, u16::from_le_bytes),
        [0xFE, 0xFF, text @ ..] => utf16(text, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, text @ ..] => String::from_utf8_lossy(text).into_owned(),
        _ => String::from_utf8(bytes.to_vec())
            .unwrap_or_else(|_| bytes.iter().map(|b| windows_1252(*b)).collect()),
    }
}

/// Latin-1 but for the quotes, dashes and others at 0x80 to 0x9F.
fn windows_1252(byte: u8) -> char {
    const OTHERS: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    match byte {
        0x80..=0x9F => OTHERS.chars().nth(usize::from(byte - 0x80)).unwrap_or(char::REPLACEMENT_CHARACTER),
        _ => char::from(byte),
    }
}

fn utf16(bytes: &[u8], order: fn([u8; 2]) -> u16) -> String {
    let units = bytes.as_chunks::<2>().0.iter().map(|b| order(*b));
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

fn in_tags(path: &Path) -> Vec<Lyrics> {
    let file = match lofty::read_from_path(path) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!("{}: {e}", path.display());
            return Vec::new();
        }
    };
    let rate = file.properties().sample_rate().unwrap_or(44_100);
    file.tags().iter().flat_map(|tag| texts(tag, rate)).filter_map(|text| parsed(&text)).collect()
}

/// Every text of `tag` that is lyrics: plain or as LRC. `rate`: the sample rate of the file.
fn texts(tag: &Tag, rate: u32) -> Vec<String> {
    let named = |key: &ItemKey| match key {
        ItemKey::Lyrics => true,
        ItemKey::Unknown(name) => is_lyrics(name),
        _ => false,
    };
    let items = tag.items().filter(|i| named(i.key()));
    let mut out: Vec<String> = items.filter_map(|i| i.value().text().map(String::from)).collect();
    if tag.tag_type() == TagType::Id3v2 {
        // What only ID3v2 has is left out of `tag`, but is still with it.
        for frame in Id3v2Tag::from(tag.clone()) {
            match frame {
                Frame::UserText(text) if is_lyrics(&text.description) => out.push(text.content),
                Frame::Binary(b) if b.id().as_str() == "SYLT" => out.extend(sylt(&b.data, rate)),
                _ => {}
            }
        }
    }
    out
}

/// The names that taggers use besides the usual one of each format: `----:com.apple.iTunes:LYRICS`, and
/// `lyrics-eng` or `USLT` in the files ffmpeg writes.
fn is_lyrics(name: &str) -> bool {
    let name = name.rsplit(':').next().unwrap_or(name);
    let name = name.split_once('-').filter(|(_, language)| language.len() == 3).map_or(name, |(n, _)| n);
    ["LYRICS", "UNSYNCEDLYRICS", "SYNCEDLYRICS", "UNSYNCED LYRICS", "SYNCED LYRICS", "USLT"]
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// An ID3v2 `SYLT` frame (synchronized lyrics) as LRC. One that breaks off gives what is before that.
fn sylt(data: &[u8], rate: u32) -> Option<String> {
    let (&[encoding, _, _, _, unit, content], mut rest) = data.split_first_chunk::<6>()?;
    // Lyrics, a transcription, or not said; not chords, events and the like.
    if content > 2 {
        return None;
    }
    // The first text says how the bytes of UTF-16 are ordered, and the others need not say it again.
    let mut order: fn([u8; 2]) -> u16 = if encoding == 2 { u16::from_be_bytes } else { u16::from_le_bytes };
    let mut next_text = |rest: &mut &[u8]| {
        let wide = matches!(encoding, 1 | 2);
        let end = match wide {
            true => rest.as_chunks::<2>().0.iter().position(|c| *c == [0, 0])? * 2,
            false => rest.iter().position(|b| *b == 0)?,
        };
        let mut bytes = &rest[..end];
        *rest = &rest[end + if wide { 2 } else { 1 }..];
        if !wide {
            return Some(match encoding {
                0 => bytes.iter().map(|b| *b as char).collect(),
                _ => String::from_utf8_lossy(bytes).into_owned(),
            });
        }
        if let [a @ (0xFF | 0xFE), b @ (0xFF | 0xFE), text @ ..] = bytes
            && a != b
        {
            order = if *a == 0xFF { u16::from_le_bytes } else { u16::from_be_bytes };
            bytes = text;
        }
        Some(utf16(bytes, order))
    };
    next_text(&mut rest)?; // the description
    let mut pieces: Vec<(u64, String)> = Vec::new();
    while let Some(text) = next_text(&mut rest) {
        let Some((time, after)) = rest.split_first_chunk::<4>() else { break };
        rest = after;
        let time = u64::from(u32::from_be_bytes(*time));
        // Milliseconds, or MPEG frames.
        let samples = if rate >= 32_000 { 1152 } else { 576 };
        pieces.push((if unit == 1 { time * samples * 1000 / u64::from(rate.max(1)) } else { time }, text));
    }
    // Words and syllables: a new line is marked in front of its first one (or after the last). Without such
    // marks each piece is a line.
    let marked = pieces.iter().any(|(_, text)| text.contains(['\n', '\r']));
    let stamp = |ms: u64| format!("{:02}:{:02}.{:03}", ms / 60_000, ms / 1000 % 60, ms % 1000);
    let mut out = String::new();
    let mut new_line = true;
    for (at, text) in &pieces {
        if new_line || !marked || text.starts_with(['\n', '\r']) {
            out.push_str(&format!("\n[{}]", stamp(*at)));
        }
        new_line = text.trim_start_matches(['\n', '\r']).ends_with(['\n', '\r']);
        if marked {
            out.push_str(&format!("<{}>", stamp(*at)));
        }
        out.push_str(&text.trim_matches(['\n', '\r']).replace(['\n', '\r'], " "));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tags::fixtures::{cleanup, flac, mp3, temp_file};
    use lofty::config::WriteOptions;
    use lofty::id3::v2::{BinaryFrame, ExtendedTextFrame, FrameId};
    use lofty::tag::{ItemValue, TagExt, TagItem};
    use std::borrow::Cow;
    use std::time::Duration;

    /// (synced, "seconds text" or "text" of every line)
    fn shown(l: Option<Lyrics>) -> Option<(bool, Vec<String>)> {
        let l = l?;
        assert_eq!(l.provider, "file");
        let line = |l: &listen_core::model::LyricLine| match l.start {
            Some(at) => format!("{} {}", at.as_secs_f32(), l.text),
            None => l.text.clone(),
        };
        Some((l.synced, l.lines.iter().map(line).collect()))
    }

    fn synced(lines: &[&str]) -> Option<(bool, Vec<String>)> {
        Some((true, lines.iter().map(|l| l.to_string()).collect()))
    }

    fn plain(lines: &[&str]) -> Option<(bool, Vec<String>)> {
        Some((false, lines.iter().map(|l| l.to_string()).collect()))
    }

    /// A tag of this format with these texts, by their names in that format.
    fn tag(kind: TagType, texts: &[(&str, &str)]) -> Tag {
        let mut tag = Tag::new(kind);
        for (name, text) in texts {
            let (key, text) = (ItemKey::from_key(kind, name), ItemValue::Text(text.to_string()));
            tag.push_unchecked(TagItem::new(key, text));
        }
        tag
    }

    #[test]
    fn a_file_beside_the_song_and_the_tags_are_read() {
        let (dir, song) = temp_file("a song.flac", &flac());
        assert_eq!(shown(of(&song)), None);
        let save = |texts: &[(&str, &str)]| {
            tag(TagType::VorbisComments, texts).save_to_path(&song, WriteOptions::default()).unwrap();
        };
        save(&[("LYRICS", "one\ntwo")]);
        assert_eq!(shown(of(&song)), plain(&["one", "two"]));
        save(&[("LYRICS", "one\ntwo"), ("SYNCEDLYRICS", "[00:01.00]one\n[00:02.50]two")]);
        assert_eq!(shown(of(&song)), synced(&["1 one", "2.5 two"]));
        // Plain lyrics beside it: the synchronized ones of the tags are better.
        let lrc = song.with_extension("lrc");
        std::fs::write(&lrc, "beside").unwrap();
        assert_eq!(shown(of(&song)), synced(&["1 one", "2.5 two"]));
        save(&[("LYRICS", "one\ntwo")]);
        assert_eq!(shown(of(&song)), plain(&["beside"]));
        save(&[("LYRICS", "[00:01.00]one")]);
        std::fs::write(&lrc, "\u{feff}[ar:Someone]\r\n[00:03.00]beside\r\n").unwrap();
        assert_eq!(shown(of(&song)), synced(&["3 beside"]));
        // Even when the song itself can't be read.
        std::fs::write(&song, "broken").unwrap();
        assert_eq!(shown(of(&song)), synced(&["3 beside"]));
        std::fs::remove_file(&lrc).unwrap();
        std::fs::create_dir(&lrc).unwrap();
        assert_eq!(shown(of(&song)), None);
        cleanup(&dir);
    }

    #[test]
    fn a_text_file_may_be_written_in_any_way() {
        let wide = |mark: [u8; 2], bytes: fn(u16) -> [u8; 2]| {
            [mark.to_vec(), "é가".encode_utf16().flat_map(bytes).collect()].concat()
        };
        assert_eq!(text_of(&wide([0xFF, 0xFE], u16::to_le_bytes)), "é가");
        assert_eq!(text_of(&wide([0xFE, 0xFF], u16::to_be_bytes)), "é가");
        assert_eq!(text_of("é가".as_bytes()), "é가");
        assert_eq!(text_of(b"caf\xe9, don\x92t \x96 \x93so\x94\x85 \x80 \x9f"), "café, don’t – “so”… € Ÿ");
        assert_eq!(parsed("[ar:Someone]\n[00:01.00]\n"), None);
    }

    #[test]
    fn every_tag_format_has_its_names() {
        for (kind, name) in [
            (TagType::VorbisComments, "UNSYNCEDLYRICS"),
            (TagType::Ape, "Lyrics"),
            (TagType::Ape, "Unsynced Lyrics"),
            (TagType::Mp4Ilst, "\u{a9}lyr"),
            (TagType::Mp4Ilst, "----:com.apple.iTunes:LYRICS"),
            (TagType::Id3v2, "USLT"),
            (TagType::Id3v2, "lyrics-eng"),
        ] {
            let found = texts(&tag(kind, &[(name, "la"), ("LYRICIST", "no")]), 44_100);
            assert!(!found.is_empty() && found.iter().all(|text| text == "la"), "{name}: {found:?}");
        }
    }

    /// Head (encoding, language, unit, content), description, and the pieces with their times.
    fn frame(head: [u8; 6], text: impl Fn(&str) -> Vec<u8>, pieces: &[(&str, u32)]) -> Vec<u8> {
        let mut out = [head.to_vec(), text("about")].concat();
        for (piece, at) in pieces {
            out.extend([text(piece), at.to_be_bytes().to_vec()].concat());
        }
        out
    }

    #[test]
    fn synchronized_lyrics_of_an_mp3_are_read() {
        let (dir, song) = temp_file("sylt.mp3", &mp3());
        let utf8 = |s: &str| [s.as_bytes(), &[0]].concat();
        let data = frame([3, b'e', b'n', b'g', 2, 1], utf8, &[("one", 1000), ("two", 2500)]);
        let mut id3 = Id3v2Tag::new();
        id3.insert(Frame::UserText(ExtendedTextFrame::new(
            lofty::TextEncoding::UTF8,
            "LYRICS".into(),
            "plain".into(),
        )));
        id3.save_to_path(&song, WriteOptions::default()).unwrap();
        assert_eq!(shown(of(&song)), plain(&["plain"]));
        id3.insert(Frame::Binary(BinaryFrame::new(FrameId::Valid(Cow::Borrowed("SYLT")), data)));
        id3.save_to_path(&song, WriteOptions::default()).unwrap();
        assert_eq!(shown(of(&song)), synced(&["1 one", "2.5 two"]));
        cleanup(&dir);
    }

    #[test]
    fn synchronized_words_become_lines_and_broken_frames_harm_nothing() {
        let read = |data: &[u8]| sylt(data, 44_100).and_then(|text| parsed(&text));
        // Only the description says how UTF-16 is ordered.
        let first = std::cell::Cell::new(true);
        let wide = |s: &str| {
            let mark = if first.replace(false) { vec![0xFE, 0xFF] } else { vec![] };
            [mark, s.encode_utf16().chain([0]).flat_map(u16::to_be_bytes).collect()].concat()
        };
        let words = [("\nHal", 1000), ("lo ", 1200), ("du", 1500), ("\n가자", 4000)];
        let data = frame([1, b'd', b'e', b'u', 2, 1], wide, &words);
        let l = read(&data).unwrap();
        assert_eq!(shown(Some(l.clone())), synced(&["1 Hallo du", "4 가자"]));
        let timed: Vec<_> = l.lines[0].words.iter().map(|w| (w.start, w.text.as_str())).collect();
        let ms = Duration::from_millis;
        assert_eq!(timed, [(ms(1000), "Hal"), (ms(1200), "lo "), (ms(1500), "du")]);
        // MPEG frames instead of milliseconds.
        let latin = |s: &str| [s.chars().map(|c| c as u8).collect(), vec![0]].concat();
        let data = frame([0, b'e', b'n', b'g', 1, 1], latin, &[("é", 1000)]);
        assert_eq!(shown(read(&data)), synced(&["26.122 é"]));
        // Chords are no lyrics.
        assert_eq!(read(&frame([0, b'e', b'n', b'g', 2, 5], latin, &[("Am", 1000)])), None);
        // Cut off anywhere, or anything else: never a panic.
        let whole = frame([3, b'e', b'n', b'g', 2, 1], latin, &[("one", 1000), ("two", 2000)]);
        for cut in 0..whole.len() {
            let _ = read(&whole[..cut]);
        }
        assert_eq!(shown(read(&whole[..whole.len() - 2])), synced(&["1 one"]));
        for encoding in 0..=5 {
            for fill in [0, 1, 0xFF, 0xFE] {
                let _ = read(&[vec![encoding, 0, 0, 0, 1, 1], vec![fill; 33]].concat());
            }
        }
    }
}
