//! Local sidecar lyrics. File reads and revalidation stay on one bounded worker.
//! Lyrics remain ephemeral and never enter the catalog or MPRIS metadata.
use crate::identity;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

const MAX_BYTES: usize = 256 * 1024;
const MAX_CUES: usize = 8192;
const MAX_LINES: usize = 4096;
const MAX_LINE_BYTES: usize = 8192;
const MAX_PLAIN_BYTES: usize = 64 * 1024;
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug)]
pub struct Cue {
    pub start_us: i64,
    pub text: Arc<str>,
}
#[derive(Clone, Debug)]
pub enum Document {
    Timed(Vec<Cue>),
    Plain(String),
}
impl Document {
    pub fn active(&self, position_us: i64) -> Option<usize> {
        let Self::Timed(cues) = self else {
            return None;
        };
        cues.partition_point(|cue| cue.start_us <= position_us.max(0))
            .checked_sub(1)
    }
}
pub fn parse(bytes: &[u8]) -> Result<Document> {
    if bytes.len() > MAX_BYTES {
        return Err("Local lyrics exceed 256 KiB".into());
    }
    let text = decode(bytes)?;
    let mut cues = Vec::new();
    let mut plain = Vec::new();
    let mut offset_ms = 0i64;
    let mut expanded_bytes = 0usize;
    for (line_number, line) in text.lines().enumerate() {
        if line_number >= MAX_LINES || line.len() > MAX_LINE_BYTES {
            return Err("Local lyrics line budget exceeded".into());
        }
        let mut rest = line.trim();
        // A line admits at most 64 tags; avoid a heap allocation for each cue list.
        let mut times = [0i64; 64];
        let mut time_count = 0;
        let mut metadata_only = false;
        for _ in 0..64 {
            if !rest.starts_with('[') {
                break;
            }
            let Some(end) = rest.find(']') else {
                break;
            };
            let tag = &rest[1..end];
            if let Some((_, value)) = tag
                .split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("offset"))
            {
                offset_ms = value
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| "Invalid LRC offset")?;
                if offset_ms.unsigned_abs() > 86_400_000 {
                    return Err("LRC offset exceeds one day".into());
                }
                metadata_only = true;
                rest = rest[end + 1..].trim_start();
                continue;
            }
            if tag.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                times[time_count] = timestamp(tag).ok_or("Invalid LRC timestamp")?;
                time_count += 1;
                rest = rest[end + 1..].trim_start();
                continue;
            }
            if tag.split_once(':').is_some_and(|(name, _)| {
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "ar" | "ti" | "al" | "au" | "by" | "re" | "tool" | "ve" | "length" | "id"
                )
            }) {
                metadata_only = true;
                rest = rest[end + 1..].trim_start();
                continue;
            }
            break;
        }
        if rest
            .strip_prefix('[')
            .and_then(|tag| tag.as_bytes().first())
            .is_some_and(u8::is_ascii_digit)
        {
            return Err("LRC line exceeds 64 time/metadata tags".into());
        }
        let discard = |ch: char| ch.is_control() && ch != '\t';
        let clean = if rest.chars().any(discard) {
            std::borrow::Cow::Owned(rest.chars().filter(|&ch| !discard(ch)).collect::<String>())
        } else {
            std::borrow::Cow::Borrowed(rest)
        };
        if time_count == 0 {
            if !metadata_only || !clean.is_empty() {
                plain.push(clean.into_owned());
            }
            continue;
        }
        expanded_bytes = expanded_bytes.saturating_add(time_count.saturating_mul(clean.len()));
        if expanded_bytes > 1024 * 1024 {
            return Err("Expanded LRC text exceeds 1 MiB".into());
        }
        if cues.len() + time_count > MAX_CUES {
            return Err("Local lyrics exceed 8192 cues".into());
        }
        let lyric: Arc<str> = Arc::from(clean.as_ref());
        for &time in &times[..time_count] {
            cues.push(Cue {
                start_us: time,
                text: Arc::clone(&lyric),
            });
        }
    }
    if cues.is_empty() {
        let text = plain.join("\n");
        if text.len() > MAX_PLAIN_BYTES {
            return Err("Plain lyrics exceed 64 KiB".into());
        }
        return Ok(Document::Plain(text));
    }
    // Positive LRC offset advances the display, negative offset delays it.
    for cue in &mut cues {
        cue.start_us = cue
            .start_us
            .checked_sub(offset_ms * 1000)
            .ok_or("LRC timestamp overflow")?;
    }
    cues.sort_by_key(|cue| cue.start_us);
    // Preserve simultaneous original/translated lines as one displayed cue.
    // The first nonempty line can keep its existing Arc. Only a genuinely
    // merged group needs a string, and it is converted to an Arc once.
    if !cues
        .windows(2)
        .any(|pair| pair[0].start_us == pair[1].start_us)
    {
        return Ok(Document::Timed(cues));
    }
    let mut cues = cues.into_iter().peekable();
    let mut merged: Vec<Cue> = Vec::new();
    while let Some(mut cue) = cues.next() {
        let mut joined: Option<String> = None;
        let mut lines = usize::from(!cue.text.is_empty());
        while cues
            .peek()
            .is_some_and(|next| next.start_us == cue.start_us)
        {
            let next = cues.next().expect("peeked cue");
            if next.text.is_empty() {
                continue;
            }
            if lines == 0 {
                cue.text = next.text;
                lines = 1;
                continue;
            }
            // Input lines were split before control filtering, so all
            // nonempty cue texts contain no newline. Only our separators
            // contribute to the original lines().count() budget.
            let len = joined.as_ref().map_or(cue.text.len(), String::len);
            if len + next.text.len() + 1 > MAX_LINE_BYTES || lines >= 16 {
                return Err("Simultaneous LRC text exceeds its display budget".into());
            }
            let text = joined.get_or_insert_with(|| {
                let mut text = String::with_capacity(cue.text.len() + next.text.len() + 1);
                text.push_str(&cue.text);
                text
            });
            text.push('\n');
            text.push_str(&next.text);
            lines += 1;
        }
        if let Some(text) = joined {
            cue.text = Arc::from(text);
        }
        merged.push(cue);
    }
    Ok(Document::Timed(merged))
}
fn decode(bytes: &[u8]) -> Result<String> {
    if bytes.len() > MAX_BYTES {
        return Err("Local lyrics exceed 256 KiB".into());
    }
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        if !(bytes.len() - 2).is_multiple_of(2) {
            return Err("Incomplete UTF-16 lyrics".into());
        }
        let little = bytes[0] == 0xff;
        let units: Vec<_> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if little {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .collect();
        String::from_utf16(&units).map_err(|_| "Invalid UTF-16 lyrics")?
    } else {
        std::str::from_utf8(bytes)
            .map_err(|_| "Local lyrics must be UTF-8 or BOM-tagged UTF-16")?
            .trim_start_matches('\u{feff}')
            .to_owned()
    };
    Ok(text)
}
fn parse_plain(bytes: &[u8]) -> Result<Document> {
    let text = decode(bytes)?;
    if text.len() > MAX_PLAIN_BYTES
        || text.lines().count() > MAX_LINES
        || text.lines().any(|line| line.len() > MAX_LINE_BYTES)
    {
        return Err("Plain lyrics exceed their text budget".into());
    }
    Ok(Document::Plain(
        text.chars()
            .filter(|ch| !ch.is_control() || matches!(*ch, '\n' | '\r' | '\t'))
            .collect(),
    ))
}
fn timestamp(tag: &str) -> Option<i64> {
    // Most LRC timestamps use two digits for minutes and seconds. Decode
    // that fixed ASCII shape directly; retain the general signed/variable
    // length and hour parser below for all other forms.
    if let [m0, m1, b':', s0, s1, rest @ ..] = tag.as_bytes()
        && [m0, m1, s0, s1].iter().all(|digit| digit.is_ascii_digit())
    {
        let minutes = i64::from((m0 - b'0') * 10 + (m1 - b'0'));
        let seconds = i64::from((s0 - b'0') * 10 + (s1 - b'0'));
        let fraction = match rest {
            [] => Some(0),
            [b'.', digits @ ..] if digits.len() <= 3 && digits.iter().all(u8::is_ascii_digit) => {
                let value = digits
                    .iter()
                    .fold(0i64, |value, &digit| value * 10 + i64::from(digit - b'0'));
                Some(value * 10i64.pow(3 - digits.len() as u32))
            }
            _ => None,
        };
        if let Some(millis) = fraction {
            return (seconds < 60).then_some((minutes * 60 + seconds) * 1_000_000 + millis * 1000);
        }
    }
    let mut parts = tag.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let (hours, minutes, seconds, has_hours) = match parts.next() {
        None => (0i64, first.parse::<i64>().ok()?, second, false),
        Some(third) => {
            if parts.next().is_some() {
                return None;
            }
            (
                first.parse::<i64>().ok()?,
                second.parse::<i64>().ok()?,
                third,
                true,
            )
        }
    };
    if hours < 0 || minutes < 0 || (has_hours && minutes >= 60) {
        return None;
    }
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let seconds = seconds.parse::<i64>().ok()?;
    if !(0..60).contains(&seconds)
        || fraction.len() > 3
        || !fraction.bytes().all(|ch| ch.is_ascii_digit())
    {
        return None;
    }
    let millis = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i64>().ok()? * 10i64.pow(3 - fraction.len() as u32)
    };
    hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?
        .checked_mul(1_000_000)?
        .checked_add(millis * 1000)
}
struct Authority {
    parent: File,
    parent_path: PathBuf,
    parent_id: (u64, u64),
    media: File,
    media_name: OsString,
    media_id: String,
    stem: OsString,
}
impl Authority {
    fn capture(path: &Path, media: File) -> Result<Self> {
        let parent_path = path.parent().ok_or("Media path has no parent")?.to_owned();
        let media_name = path
            .file_name()
            .ok_or("Media path has no filename")?
            .to_os_string();
        let stem = path
            .file_stem()
            .ok_or("Media path has no stem")?
            .to_os_string();
        let parent = open_directory(&parent_path)?;
        let metadata = parent.metadata().map_err(io_error)?;
        let media_meta = media.metadata().map_err(io_error)?;
        if !media_meta.is_file() {
            return Err("Lyrics require a regular media source".into());
        }
        let authority = Self {
            parent,
            parent_path,
            parent_id: (metadata.dev(), metadata.ino()),
            media,
            media_name,
            media_id: identity(&media_meta),
            stem,
        };
        authority.validate()?;
        Ok(authority)
    }
    fn validate(&self) -> Result<()> {
        let parent = open_directory(&self.parent_path)?;
        let metadata = parent.metadata().map_err(io_error)?;
        if (metadata.dev(), metadata.ino()) != self.parent_id {
            return Err("Media parent directory changed".into());
        }
        let named = open_at(&self.parent, &self.media_name).map_err(io_error)?;
        if identity(&named.metadata().map_err(io_error)?) != self.media_id
            || identity(&self.media.metadata().map_err(io_error)?) != self.media_id
        {
            return Err("Media source changed; local lyrics were discarded".into());
        }
        Ok(())
    }
    fn candidate_names(&self) -> [OsString; 3] {
        [".lrc", ".LRC", ".txt"].map(|extension| {
            let mut name = self.stem.clone();
            name.push(extension);
            name
        })
    }
    fn load(&self) -> Result<Option<Loaded>> {
        self.validate()?;
        for name in self.candidate_names() {
            let file = match open_at(&self.parent, &name) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(error)),
            };
            let metadata = file.metadata().map_err(io_error)?;
            if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
                return Err("Local lyrics must be a regular file no larger than 256 KiB".into());
            }
            let expected = identity(&metadata);
            let mut bytes = Vec::new();
            (&file)
                .take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(io_error)?;
            let document = Arc::new(
                if Path::new(&name)
                    .extension()
                    .is_some_and(|extension| extension == "txt")
                {
                    parse_plain(&bytes)?
                } else {
                    parse(&bytes)?
                },
            );
            let loaded = Loaded {
                name,
                file,
                identity: expected,
                document,
            };
            loaded.validate(self)?;
            return Ok(Some(loaded));
        }
        Ok(None)
    }
}
struct Loaded {
    name: OsString,
    file: File,
    identity: String,
    document: Arc<Document>,
}
impl Loaded {
    fn validate(&self, authority: &Authority) -> Result<()> {
        authority.validate()?;
        for name in authority.candidate_names() {
            if name == self.name {
                break;
            }
            match open_at(&authority.parent, &name) {
                Ok(_) => return Err("Preferred local lyrics changed".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(io_error(error)),
            }
        }
        let named = open_at(&authority.parent, &self.name).map_err(io_error)?;
        if identity(&named.metadata().map_err(io_error)?) != self.identity
            || identity(&self.file.metadata().map_err(io_error)?) != self.identity
        {
            return Err("Local lyrics changed while reading".into());
        }
        Ok(())
    }
}
fn open_directory(path: &Path) -> Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(io_error)
}
fn open_at(parent: &File, name: &std::ffi::OsStr) -> std::io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn io_error(error: std::io::Error) -> String {
    format!("Local lyrics unavailable: {error}")
}

pub enum Request {
    Load { id: u64, path: PathBuf, media: File },
    Refresh(u64),
}
pub enum Reply {
    Ready(u64, Arc<Document>),
    Missing(u64),
    Unavailable(u64, String),
}
pub fn spawn() -> std::io::Result<(mpsc::SyncSender<Request>, mpsc::Receiver<Reply>)> {
    let (requests, receiver) = mpsc::sync_channel(2);
    let (sender, replies) = mpsc::sync_channel(2);
    std::thread::Builder::new()
        .name("jwm-music-lyrics".into())
        .spawn(move || {
            let mut session: Option<(u64, Authority, Option<Loaded>)> = None;
            while let Ok(first) = receiver.recv() {
                let mut load = None;
                let mut refresh = None;
                for request in std::iter::once(first).chain(receiver.try_iter().take(2)) {
                    match request {
                        Request::Load { .. } => {
                            load = Some(request);
                            refresh = None;
                        }
                        Request::Refresh(id) => refresh = Some(id),
                    }
                }
                if let Some(Request::Load { id, path, media }) = load {
                    match Authority::capture(&path, media) {
                        Ok(authority) => session = Some((id, authority, None)),
                        Err(error) => {
                            session = None;
                            if sender.send(Reply::Unavailable(id, error)).is_err() {
                                return;
                            }
                            continue;
                        }
                    }
                } else if session
                    .as_ref()
                    .is_none_or(|(id, _, _)| Some(*id) != refresh)
                {
                    continue;
                }
                let Some((id, authority, loaded)) = session.as_mut() else {
                    continue;
                };
                if loaded
                    .as_ref()
                    .is_some_and(|loaded| loaded.validate(authority).is_ok())
                {
                    continue;
                }
                match authority.load() {
                    Ok(Some(new)) => {
                        let document = Arc::clone(&new.document);
                        *loaded = Some(new);
                        if sender.send(Reply::Ready(*id, document)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        *loaded = None;
                        if sender.send(Reply::Missing(*id)).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        *loaded = None;
                        if sender.send(Reply::Unavailable(*id, error)).is_err() {
                            return;
                        }
                    }
                }
            }
        })?;
    Ok((requests, replies))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("jwm-lyrics-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }
    #[test]
    fn timestamps_offset_duplicates_plain_and_bom_are_real_data() {
        let document=parse(b"\xef\xbb\xbf[ar:Artist]\r\n[OFFSET:+500]\n[00:01.50][00:03.000]First\n[00:01.50]Translation\n[00:04.5]\n").unwrap();
        let Document::Timed(cues) = &document else {
            panic!("timed");
        };
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].start_us, 1_000_000);
        assert_eq!(cues[0].text.as_ref(), "First\nTranslation");
        assert_eq!(document.active(999_999), None);
        assert_eq!(document.active(1_000_000), Some(0));
        assert_eq!(document.active(2_500_000), Some(1));
        assert_eq!(document.active(4_000_000), Some(2));
        assert!(cues[2].text.is_empty());
        let Document::Plain(plain) = parse("Plain verse\n\nSecond verse".as_bytes()).unwrap()
        else {
            panic!("plain");
        };
        assert_eq!(plain, "Plain verse\n\nSecond verse");
        let utf16: Vec<_> = [0xff, 0xfe]
            .into_iter()
            .chain(
                "[01:02:03.456]中文"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        let Document::Timed(cues) = parse(&utf16).unwrap() else {
            panic!("utf16");
        };
        assert_eq!(cues[0].start_us, 3_723_456_000);
        assert_eq!(cues[0].text.as_ref(), "中文");
        let early = parse(b"[offset:3000]\n[00:01]old\n[00:02]current\n[00:04]future").unwrap();
        assert_eq!(early.active(0), Some(1));
    }
    #[test]
    fn malformed_and_expanding_inputs_have_explicit_budgets() {
        assert!(parse(b"[00:60]bad").is_err());
        assert!(parse(b"[offset:999999999999999]x").is_err());
        assert!(parse(&vec![b'a'; MAX_BYTES + 1]).is_err());
        assert!(parse(&[0xff, 0xfe, 1]).is_err());
        let line = format!("{}{}\n", "[00:01]".repeat(64), "x".repeat(6000));
        assert!(parse(line.repeat(3).as_bytes()).is_err());
        assert!(
            parse(format!("[00:01]{}\n[00:01]{}", "x".repeat(5000), "y".repeat(5000)).as_bytes())
                .is_err()
        );
    }
    #[test]
    fn fast_timestamp_matches_general_parser_and_bounds() {
        fn reference(tag: &str) -> Option<i64> {
            let parts: Vec<_> = tag.split(':').collect();
            let (hours, minutes, seconds) = match parts.as_slice() {
                [minutes, seconds] => (0i64, minutes.parse::<i64>().ok()?, *seconds),
                [hours, minutes, seconds] => (
                    hours.parse::<i64>().ok()?,
                    minutes.parse::<i64>().ok()?,
                    *seconds,
                ),
                _ => return None,
            };
            if hours < 0 || minutes < 0 || (parts.len() == 3 && minutes >= 60) {
                return None;
            }
            let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
            let seconds = seconds.parse::<i64>().ok()?;
            if !(0..60).contains(&seconds)
                || fraction.len() > 3
                || !fraction.bytes().all(|ch| ch.is_ascii_digit())
            {
                return None;
            }
            let millis = if fraction.is_empty() {
                0
            } else {
                fraction.parse::<i64>().ok()? * 10i64.pow(3 - fraction.len() as u32)
            };
            hours
                .checked_mul(3600)?
                .checked_add(minutes.checked_mul(60)?)?
                .checked_add(seconds)?
                .checked_mul(1_000_000)?
                .checked_add(millis * 1000)
        }
        for minutes in 0..100 {
            for seconds in 0..100 {
                for suffix in ["", ".", ".1", ".09", ".999", ".1234", ".x", ":1", "x", ".."] {
                    let tag = format!("{minutes:02}:{seconds:02}{suffix}");
                    assert_eq!(timestamp(&tag), reference(&tag), "{tag}");
                }
            }
        }
        for tag in [
            "1:2",
            "123:05.001",
            "1:02:03.456",
            "00:01:+0",
            "00:01:-0",
            "00:+1",
            "00:-0",
            "00:60",
            "1:60:00",
            "999999999999999999:0",
            "0:0:0:0",
            "00:01.１２",
            "00:01.0x",
            "00:01.0000",
            "",
            ":",
            "00:00:00.",
        ] {
            assert_eq!(timestamp(tag), reference(tag), "{tag}");
        }
    }

    #[test]
    fn timed_text_and_fixed_tag_buffer_keep_exact_parser_contract() {
        let mut input = String::from("[ar:synthetic]\n[offset:1]\n");
        for line in 0..128 {
            for i in 0..64 {
                let ms = line * 64 + i;
                input.push_str(&format!("[00:{:02}.{:03}]", ms / 1000, ms % 1000));
            }
            input.push_str("A\u{0001}合成\u{0085}B\tC\n");
        }
        let Document::Timed(cues) = parse(input.as_bytes()).unwrap() else {
            panic!("timed")
        };
        assert_eq!(cues.len(), MAX_CUES);
        for (index, cue) in cues.iter().enumerate() {
            assert_eq!(cue.start_us, (index as i64 - 1) * 1000);
            assert_eq!(cue.text.as_ref(), "A合成B\tC");
        }
        assert_eq!(
            parse(format!("{input}[00:09]extra").as_bytes()).unwrap_err(),
            "Local lyrics exceed 8192 cues"
        );
        assert_eq!(
            parse(format!("{}text", "[00:01]".repeat(65)).as_bytes()).unwrap_err(),
            "LRC line exceeds 64 time/metadata tags"
        );
        let Document::Plain(plain) =
            parse("[ar:test]\nA\u{0001}合成\u{0085}B\tC\nnext".as_bytes()).unwrap()
        else {
            panic!("plain")
        };
        assert_eq!(plain, "A合成B\tC\nnext");
    }

    #[test]
    fn simultaneous_lyrics_keep_stable_nonempty_order_and_exact_limits() {
        let mut input = String::from("[00:02]later\n[00:01]\n");
        let mut expected = Vec::new();
        for index in 0..16 {
            input.push_str(&format!("[00:01]\n[00:01]\u{0001}译文{index}\ttext\n"));
            expected.push(format!("译文{index}\ttext"));
        }
        input.push_str("[00:00]\n[00:00]\n[00:01]\n");
        let Document::Timed(cues) = parse(input.as_bytes()).unwrap() else {
            panic!("timed");
        };
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].start_us, 0);
        assert!(cues[0].text.is_empty());
        assert_eq!(cues[1].start_us, 1_000_000);
        assert_eq!(cues[1].text.as_ref(), expected.join("\n"));
        assert_eq!(cues[2].text.as_ref(), "later");
        assert_eq!(
            parse(format!("{input}[00:01]extra").as_bytes()).unwrap_err(),
            "Simultaneous LRC text exceeds its display budget"
        );
        let at_limit = format!("[00:01]{}\n[00:01]{}", "a".repeat(4095), "b".repeat(4096));
        let Document::Timed(cues) = parse(at_limit.as_bytes()).unwrap() else {
            panic!("timed");
        };
        assert_eq!(cues[0].text.len(), MAX_LINE_BYTES);
        assert_eq!(
            parse(format!("{at_limit}b").as_bytes()).unwrap_err(),
            "Simultaneous LRC text exceeds its display budget"
        );
    }

    #[test]
    fn dense_sidecar_worker_rejects_over_budget_refresh_and_recovers() {
        let root = root("dense-refresh");
        let media = root.join("song.wav");
        let lyric = root.join("song.lrc");
        let temporary = root.join("replacement.lrc");
        std::fs::write(&media, b"owned media fixture").unwrap();
        let mut dense = String::new();
        for line in 0..128 {
            for i in 0..64 {
                let ms = line * 64 + i;
                dense.push_str(&format!("[00:{:02}.{:03}]", ms / 1000, ms % 1000));
            }
            dense.push_str(&format!("marker {line}\n"));
        }
        std::fs::write(&lyric, &dense).unwrap();
        let (requests, replies) = spawn().unwrap();
        requests
            .send(Request::Load {
                id: 17,
                path: media.clone(),
                media: File::open(&media).unwrap(),
            })
            .unwrap();
        let verify = |reply| {
            let Reply::Ready(17, document) = reply else {
                panic!("dense ready")
            };
            let Document::Timed(cues) = document.as_ref() else {
                panic!("timed")
            };
            assert_eq!(cues.len(), MAX_CUES);
            for (index, cue) in cues.iter().enumerate() {
                assert_eq!(cue.start_us, index as i64 * 1000);
                assert_eq!(cue.text.as_ref(), format!("marker {}", index / 64));
            }
            assert_eq!(document.active(7_000_000), Some(7000));
        };
        verify(replies.recv_timeout(Duration::from_secs(3)).unwrap());
        std::fs::write(&temporary, format!("{dense}[00:09]overflow")).unwrap();
        std::fs::rename(&temporary, &lyric).unwrap();
        requests.send(Request::Refresh(17)).unwrap();
        assert!(
            matches!(replies.recv_timeout(Duration::from_secs(3)).unwrap(), Reply::Unavailable(17, error) if error == "Local lyrics exceed 8192 cues")
        );
        std::fs::write(&temporary, &dense).unwrap();
        std::fs::rename(&temporary, &lyric).unwrap();
        requests.send(Request::Refresh(17)).unwrap();
        verify(replies.recv_timeout(Duration::from_secs(3)).unwrap());
        assert_eq!(std::fs::read(&media).unwrap(), b"owned media fixture");
        drop(requests);
        drop(replies);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pinned_media_and_sidecar_refuse_replacements_and_symlinks() {
        let root = root("authority");
        let song = root.join("song.wav");
        let lrc = root.join("song.lrc");
        std::fs::write(&song, b"pinned media").unwrap();
        std::fs::write(&lrc, b"[00:01]original").unwrap();
        let authority = Authority::capture(&song, File::open(&song).unwrap()).unwrap();
        let loaded = authority.load().unwrap().unwrap();
        loaded.validate(&authority).unwrap();
        let replacement = root.join("new.lrc");
        std::fs::write(&replacement, b"[00:01]replacement").unwrap();
        std::fs::rename(replacement, &lrc).unwrap();
        assert!(loaded.validate(&authority).is_err());
        let new = authority.load().unwrap().unwrap();
        let Document::Timed(cues) = new.document.as_ref() else {
            panic!("timed");
        };
        assert_eq!(cues[0].text.as_ref(), "replacement");
        std::fs::remove_file(&lrc).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &lrc).unwrap();
        assert!(authority.load().is_err());
        let replacement = root.join("new.wav");
        std::fs::write(&replacement, b"replacement media").unwrap();
        std::fs::rename(replacement, &song).unwrap();
        assert!(authority.validate().is_err());
        drop(loaded);
        drop(new);
        drop(authority);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn execute_only_parent_uses_name_authority_without_listing() {
        use std::os::unix::fs::PermissionsExt;
        let root = root("execute-only");
        let parent = root.join("album");
        std::fs::create_dir(&parent).unwrap();
        let song = parent.join("song.wav");
        std::fs::write(&song, b"media").unwrap();
        std::fs::write(parent.join("song.lrc"), b"[00:00]Allowed").unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111)).unwrap();
        let authority = Authority::capture(&song, File::open(&song).unwrap()).unwrap();
        assert!(authority.load().unwrap().is_some());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        drop(authority);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn directory_replacement_and_nonregular_lyrics_are_refused() {
        let root = root("parent");
        let parent = root.join("album");
        std::fs::create_dir(&parent).unwrap();
        let song = parent.join("song.wav");
        std::fs::write(&song, b"media").unwrap();
        let authority = Authority::capture(&song, File::open(&song).unwrap()).unwrap();
        std::fs::create_dir(parent.join("song.lrc")).unwrap();
        assert!(authority.load().is_err());
        std::fs::remove_dir(parent.join("song.lrc")).unwrap();
        let fifo = CString::new(parent.join("song.lrc").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(authority.load().is_err());
        std::fs::rename(&parent, root.join("old-album")).unwrap();
        std::fs::create_dir(&parent).unwrap();
        assert!(authority.validate().is_err());
        drop(authority);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn worker_tracks_latest_source_and_refreshes_without_indexing() {
        let root = root("worker");
        let first = root.join("first.wav");
        let second = root.join("second.wav");
        for (path, text) in [(&first, "plain one"), (&second, "plain two")] {
            std::fs::write(path, b"audio").unwrap();
            std::fs::write(path.with_extension("txt"), text).unwrap();
        }
        let (requests, replies) = spawn().unwrap();
        requests
            .send(Request::Load {
                id: 1,
                path: first.clone(),
                media: File::open(&first).unwrap(),
            })
            .unwrap();
        requests
            .send(Request::Load {
                id: 2,
                path: second.clone(),
                media: File::open(&second).unwrap(),
            })
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match replies.recv_timeout(Duration::from_secs(1)).unwrap() {
                Reply::Ready(2, doc) => {
                    assert!(matches!(doc.as_ref(),Document::Plain(text) if text=="plain two"));
                    break;
                }
                _ => assert!(std::time::Instant::now() < deadline),
            }
        }
        std::fs::write(second.with_extension("txt"), "changed plain two").unwrap();
        requests.send(Request::Refresh(2)).unwrap();
        assert!(
            matches!(replies.recv_timeout(Duration::from_secs(1)).unwrap(),Reply::Ready(2,doc) if matches!(doc.as_ref(),Document::Plain(text) if text=="changed plain two"))
        );
        std::fs::write(second.with_extension("lrc"), "[00:00]NEW_TIMED").unwrap();
        requests.send(Request::Refresh(2)).unwrap();
        assert!(
            matches!(replies.recv_timeout(Duration::from_secs(1)).unwrap(),Reply::Ready(2,doc) if matches!(doc.as_ref(),Document::Timed(cues) if cues[0].text.as_ref()=="NEW_TIMED"))
        );
        drop(requests);
        drop(replies);
        std::fs::remove_dir_all(root).unwrap();
    }
}
