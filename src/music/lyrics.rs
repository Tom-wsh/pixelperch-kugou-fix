//! Synced lyrics from KuGou and LRCLIB (opt-in: `[music] lyrics = true`).

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LyricLine {
    pub at_ms: u32,
    pub text: String,
}

use crate::events::{AppEvent, EventSender};
use crate::log;
use crate::net::{Net, url_encode};

/// A search hit must be this close to the track length to count.
const DURATION_SLACK_MS: u64 = 3_000;

/// Parses "[mm:ss]" / "[mm:ss.xx]" / "[mm:ss.xxx]" stamps (several per line
/// allowed). Lines without a valid stamp, like "[ar:...]", are ignored.
pub fn parse_lrc(s: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    let mut offset = 0i32;
    for raw in s.strip_prefix('\u{feff}').unwrap_or(s).lines() {
        if let Some(value) = raw.trim().strip_prefix("[offset:").and_then(|s| s.strip_suffix(']')) {
            if let Ok(ms) = value.trim().parse() {
                offset = ms;
            }
            continue;
        }
        let mut rest = raw;
        let mut stamps = Vec::new();
        while let Some(after) = rest.trim_start().strip_prefix('[') {
            let Some(end) = after.find(']') else { break };
            match parse_stamp(&after[..end]) {
                Some(ms) => stamps.push(ms),
                None => break,
            }
            rest = &after[end + 1..];
        }
        let text = rest.trim();
        out.extend(stamps.into_iter().map(|at_ms| LyricLine { at_ms, text: text.to_string() }));
    }
    out.sort_by_key(|l| l.at_ms);
    // Positive LRC offsets bring the text forward. Sort before clamping at zero.
    if offset != 0 {
        for line in &mut out {
            line.at_ms = (i64::from(line.at_ms) - i64::from(offset)).clamp(0, i64::from(u32::MAX)) as u32;
        }
    }
    out
}

fn parse_stamp(t: &str) -> Option<u32> {
    let (mm, rest) = t.split_once(':')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(mm.trim()) || rest.ends_with('.') {
        return None;
    }
    let mm: u32 = mm.trim().parse().ok()?;
    let (ss, frac) = rest.split_once('.').unwrap_or((rest, ""));
    if !digits(ss) {
        return None;
    }
    let ss: u32 = ss.parse().ok()?;
    if ss >= 60 || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let frac_ms = match frac.len() {
        0 => 0,
        1 => frac.parse::<u32>().ok()? * 100,
        2 => frac.parse::<u32>().ok()? * 10,
        _ => frac[..3].parse::<u32>().ok()?,
    };
    let ms = u64::from(mm) * 60_000 + u64::from(ss) * 1000 + u64::from(frac_ms);
    u32::try_from(ms).ok()
}

/// The line being sung at `pos_ms`: the last one that has started.
pub fn current_line(lines: &[LyricLine], pos_ms: u64) -> Option<usize> {
    let n = lines.partition_point(|l| l.at_ms as u64 <= pos_ms);
    n.checked_sub(1)
}

/// What we know about a track when asking for its lyrics.
pub struct TrackQuery {
    pub key: (String, String),
    pub album: String,
    pub duration_ms: u64,
}

/// Synced lyrics and the track length reported by the source, when present.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LyricResult {
    pub lines: Vec<LyricLine>,
    pub duration_ms: Option<u64>,
}

/// Local lyrics cache: a track heard before shows its lines and length at once,
/// with no network round trip. Stored beside the config so each installed copy
/// keeps its own cache.
fn cache_path(key: &(String, String)) -> Option<std::path::PathBuf> {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{}\u{1f}{}", norm(&key.0), norm(&key.1)).bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    Some(crate::config::data_dir().join("lyrics").join(format!("{h:016x}.json")))
}

fn cache_load(key: &(String, String)) -> Option<LyricResult> {
    let path = cache_path(key)?;
    let meta = std::fs::metadata(&path).ok()?;
    // Refresh old entries once in a while in case a source adds lyrics.
    let fresh = std::time::SystemTime::now()
        .duration_since(meta.modified().ok()?)
        .is_ok_and(|age| age < std::time::Duration::from_secs(30 * 24 * 3600));
    if !fresh {
        return None;
    }
    let found: LyricResult = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    ((!found.lines.is_empty()) || found.duration_ms.is_some()).then_some(found)
}

fn cache_save(key: &(String, String), found: &LyricResult) {
    if found.lines.is_empty() && found.duration_ms.is_none() {
        return;
    }
    let Some(path) = cache_path(key) else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_vec(found) {
        let _ = std::fs::write(path, json);
    }
}

/// Fetches synced lyrics once and sends `AppEvent::Lyrics` (empty lines when
/// there are none or on any error). A cached track is sent immediately; a
/// track KuGou has already played is read from its own lyric folder at once.
pub fn fetch(tx: EventSender, q: TrackQuery) {
    if let Some(cached) = cache_load(&q.key) {
        tx.send(AppEvent::Lyrics { key: q.key, lines: cached.lines, duration_ms: cached.duration_ms });
        return;
    }
    crate::net::spawn("lyrics", move || {
        let found = krc_lookup(&q.key, q.duration_ms).unwrap_or_else(|| {
            lookup(&q).unwrap_or_else(|e| {
                log::debug(&format!("lyrics lookup failed: {e}"));
                LyricResult::default()
            })
        });
        cache_save(&q.key, &found);
        tx.send(AppEvent::Lyrics { key: q.key, lines: found.lines, duration_ms: found.duration_ms });
    });
}

fn duration_of(v: &serde_json::Value) -> Option<u64> {
    v.get("duration").and_then(|d| d.as_f64()).and_then(|s| {
        (s.is_finite() && s > 0.0).then(|| (s * 1000.0) as u64)
    })
}

/// A hit is useful for its synced lines and/or for the track length it
/// reports: instrumental tracks have no lyrics but still give us a duration
/// to fill in when a player doesn't publish one to Windows.
fn hit(v: &serde_json::Value) -> Option<LyricResult> {
    let lines = v.get("syncedLyrics").and_then(|s| s.as_str()).map(parse_lrc).unwrap_or_default();
    let duration_ms = duration_of(v);
    if lines.is_empty() && duration_ms.is_none() {
        return None;
    }
    Some(LyricResult { lines, duration_ms })
}

/// Words that mark a bracketed part of a video title as noise, as in
/// "(Official Video)" or "[Lyrics]".
const TITLE_NOISE: [&str; 7] = ["official", "video", "audio", "lyric", "visuali", "remaster", "explicit"];

fn strip_noise(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(['(', '[']) {
        let close = if rest.as_bytes()[i] == b'(' { ')' } else { ']' };
        let Some(j) = rest[i..].find(close) else { break };
        let inner = rest[i + 1..i + j].to_lowercase();
        out.push_str(&rest[..i]);
        let short = inner.split(|c: char| !c.is_alphanumeric()).any(|w| matches!(w, "hd" | "4k" | "mv"));
        if !short && !TITLE_NOISE.iter().any(|w| inner.contains(w)) {
            out.push_str(&rest[i..=i + j]);
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Song and artist from a video-style title: "Artist - Song (Official
/// Video)" by channel "ArtistVEVO" becomes ("Song", "Artist"). Used for a
/// second search when the plain title and artist find nothing.
pub fn clean_terms(title: &str, artist: &str) -> (String, String) {
    let mut t = strip_noise(title);
    if let Some((left, _)) = t.split_once(" | ") {
        t = left.trim().to_string();
    }
    let mut a = artist.trim().trim_end_matches(" - Topic").to_string();
    if a.len() > 4 && a.to_ascii_lowercase().ends_with("vevo") {
        a.truncate(a.len() - 4);
        a = a.trim().to_string();
    }
    if let Some((left, right)) = [" - ", " – ", " — "].iter()
        .filter_map(|sep| t.split_once(sep))
        .min_by_key(|(left, _)| left.len())
    {
        a = left.trim().to_string();
        t = right.trim().to_string();
    }
    (t, a)
}

/// Keeps letters from every script (Latin, kana, CJK, Hangul) so Japanese and
/// Chinese titles compare by their actual characters, not by an empty string.
fn is_word_char(c: char) -> bool {
    let u = c as u32;
    c.is_alphanumeric()
        || matches!(u,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF |
            0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF65..=0xFF9F)
}

fn norm(s: &str) -> String {
    s.chars()
        .map(|c| {
            let u = c as u32;
            // Fold half-width katakana onto full-width for KuGou's Japanese titles.
            if (0xFF71..=0xFF9D).contains(&u) {
                char::from_u32(u - 0xFF71 + 0x30A1).unwrap_or(c)
            } else if u == 0xFF9E {
                '\u{3099}'
            } else if u == 0xFF9F {
                '\u{309A}'
            } else {
                c
            }
        })
        .filter(|c| is_word_char(*c))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Character-level edit distance, bounded so pathological metadata stays cheap.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + usize::from(ca != cb));
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = norm(a).chars().take(64).collect();
    let b: Vec<char> = norm(b).chars().take(64).collect();
    let max = a.len().max(b.len());
    if max == 0 {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    1.0 - edit_distance(&a, &b) as f64 / max as f64
}

/// Players often truncate artist names or drop featured acts ("Lex Amari" vs
/// "Lex Amarni ve 2muchmotion"). Compare against each credited act and the
/// shared prefix so a typo or a missing collaborator still matches.
fn artist_similarity(query: &str, hit: &str) -> f64 {
    let q: Vec<char> = norm(query).chars().take(64).collect();
    let h: Vec<char> = norm(hit).chars().take(64).collect();
    if q.is_empty() || h.is_empty() {
        return 0.0;
    }
    let mut best = similarity(query, hit);
    let parts = hit.replace(['&', ',', '、', ';', '/'], "|");
    for part in parts.split('|') {
        best = best.max(similarity(query, part));
    }
    for sep in [" feat ", " ft ", " ve ", " vs ", " x ", " with ", " - "] {
        for part in hit.to_lowercase().split(sep) {
            best = best.max(similarity(query, part));
        }
    }
    let prefix = q.iter().zip(h.iter()).take_while(|(a, b)| a == b).count();
    best.max(prefix as f64 / q.len() as f64)
}

/// Scores a title-only search hit against the player's metadata. Returns the
/// hit only when both title and artist are close enough to be the same track.
fn score_hit(h: &serde_json::Value, title: &str, artist: &str, duration_ms: u64, min_artist: f64) -> Option<(f64, LyricResult)> {
    let result = hit(h)?;
    let ht = h.get("trackName").and_then(|v| v.as_str()).unwrap_or("");
    let ha = h.get("artistName").and_then(|v| v.as_str()).unwrap_or("");
    let ts = similarity(&strip_noise(title), &strip_noise(ht));
    let as_ = artist_similarity(artist, ha);
    if ts < 0.72 || as_ < min_artist {
        return None;
    }
    let mut score = ts * 2.0 + as_;
    if !result.lines.is_empty() {
        score += 1.5;
    }
    if result.duration_ms.is_some() {
        score += 0.6;
    }
    if duration_ms > 0 && result.duration_ms.is_some_and(|d| d.abs_diff(duration_ms) <= DURATION_SLACK_MS) {
        score += 1.0;
    }
    Some((score, result))
}

fn search_raw(net: &Net, url: &str, title: &str, artist: &str, duration_ms: u64, min_artist: f64) -> Option<LyricResult> {
    let Some(serde_json::Value::Array(hits)) = net.json(url).ok().flatten() else { return None };
    hits.iter()
        .filter_map(|h| score_hit(h, title, artist, duration_ms, min_artist))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, r)| r)
}

/// The exact-match URL. When the player reports no length, `duration` is
/// omitted instead of being sent as 0 (which would rule out every real track).
fn exact_url(artist: &str, title: &str, album: &str, duration_ms: u64) -> String {
    let duration_arg = if duration_ms > 0 { format!("&duration={}", duration_ms / 1000) } else { String::new() };
    format!(
        "https://lrclib.net/api/get?artist_name={}&track_name={}&album_name={}{}",
        url_encode(artist),
        url_encode(title),
        url_encode(album),
        duration_arg
    )
}

/// Minimal Base64 decoder for KuGou's lyric download payload (no new crate).
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !matches!(b, b'\r' | b'\n' | b' ' | b'=')).collect();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for &b in chunk {
            acc = (acc << 6) | u32::from(val(b)?);
        }
        acc <<= (4 - chunk.len()) * 6;
        out.push((acc >> 16) as u8);
        if chunk.len() >= 3 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() >= 4 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

/// Scores a KuGou song/lyric candidate against the player's metadata.
fn score_kugou(song: &str, singer: &str, dur_ms: Option<u64>, title: &str, artist: &str, duration_ms: u64) -> Option<f64> {
    let ts = similarity(&strip_noise(title), &strip_noise(song));
    let as_ = artist_similarity(artist, singer);
    if ts < 0.72 || as_ < 0.68 {
        return None;
    }
    let mut score = ts * 2.0 + as_;
    if duration_ms > 0 && dur_ms.is_some_and(|d| d.abs_diff(duration_ms) <= 5_000) {
        score += 1.0;
    }
    Some(score)
}

/// KuGou's own lyric catalogue: the same source as the player's taskbar
/// lyrics, so it also covers Japanese/CJK and niche tracks absent from LRCLIB.
fn kugou_lookup(net: &Net, title: &str, artist: &str, duration_ms: u64) -> Option<LyricResult> {
    let keyword = format!("{} {}", strip_noise(title), artist);
    let songs_url = format!(
        "https://mobileservice.kugou.com/api/v3/search/song?version=9108&plat=0&pagesize=8&showtype=0&keyword={}",
        url_encode(&keyword)
    );
    let songs = net.json(&songs_url).ok().flatten()?;
    let infos = songs.get("data")?.get("info")?.as_array()?;
    let (_, hash, song_dur_ms) = infos
        .iter()
        .filter_map(|s| {
            let name = s.get("songname")?.as_str()?;
            let singer = s.get("singername")?.as_str().unwrap_or("");
            let hash = s.get("hash")?.as_str()?;
            let secs = s.get("duration").and_then(|d| d.as_f64()).unwrap_or(0.0);
            let dur = (secs.is_finite() && secs > 0.0).then(|| (secs * 1000.0) as u64);
            let score = score_kugou(name, singer, dur, title, artist, duration_ms)?;
            Some((score, hash.to_string(), dur))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?;

    let search_url = format!("https://lyrics.kugou.com/search?ver=1&man=yes&client=pc&hash={}", hash);
    let found = net.json(&search_url).ok().flatten()?;
    let cands = found.get("candidates")?.as_array()?;
    let (_, id, key, cand_dur_ms) = cands
        .iter()
        .filter_map(|c| {
            let song = c.get("song")?.as_str()?;
            let singer = c.get("singer")?.as_str().unwrap_or("");
            let id = c.get("id")?.as_str()?;
            let key = c.get("accesskey")?.as_str()?;
            // KuGou reports candidate durations in milliseconds (LRCLIB uses seconds).
            let dur = c.get("duration").and_then(|d| d.as_f64()).and_then(|s| {
                (s.is_finite() && s > 0.0).then(|| s as u64)
            });
            let score = score_kugou(song, singer, dur, title, artist, duration_ms)?;
            Some((score, id.to_string(), key.to_string(), dur))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?;

    let dl = format!(
        "https://lyrics.kugou.com/download?ver=1&client=pc&charset=utf8&fmt=lrc&id={}&accesskey={}",
        url_encode(&id),
        url_encode(&key)
    );
    let resp = net.json(&dl).ok().flatten()?;
    let content = resp.get("content")?.as_str()?;
    let bytes = base64_decode(content)?;
    let lines = parse_lrc(&String::from_utf8_lossy(&bytes));
    let duration_ms = cand_dur_ms.or(song_dur_ms);
    if lines.is_empty() && duration_ms.is_none() {
        return None;
    }
    Some(LyricResult { lines, duration_ms })
}

/// How long to wait for a fallback source when the player's own catalogue
/// (KuGou) is slow or has no entry. Kept short so a track change shows lyrics
/// promptly instead of waiting for every remote service to finish.
const FALLBACK_WAIT_MS: u64 = 1_100;

/// The 16-byte key KuGou's local `.krc` files are XORed with, after the
/// `krc1` magic and before the zlib stream.
const KRC_KEY: [u8; 16] = [
    0x40, 0x47, 0x61, 0x77, 0x5e, 0x32, 0x74, 0x47, 0x51, 0x36, 0x31, 0x2d, 0xce, 0xd2, 0x6e, 0x69,
];

/// A lyric parsed from one of KuGou's local `.krc` files: the exact same text
/// and millisecond timestamps the player shows in its taskbar lyric.
#[derive(Clone, Debug, PartialEq)]
struct KrcLyric {
    lines: Vec<LyricLine>,
    duration_ms: Option<u64>,
    title: String,
    artist: String,
}

/// Undoes the `.krc` wrapper: `krc1` magic, repeating-key XOR, zlib stream.
fn krc_text(blob: &[u8]) -> Option<String> {
    if blob.len() <= 4 || &blob[..4] != b"krc1" {
        return None;
    }
    let plain: Vec<u8> = blob[4..].iter().enumerate().map(|(i, &b)| b ^ KRC_KEY[i % KRC_KEY.len()]).collect();
    let inflated = miniz_oxide::inflate::decompress_to_vec_zlib(&plain).ok()?;
    Some(String::from_utf8_lossy(&inflated).into_owned())
}

/// Drops the `<offset,duration,0>` tags that precede every word.
fn strip_krc_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('>') else {
            rest = &rest[i..];
            break;
        };
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out
}

/// Parses KuGou's `.krc` text: `[ar:..]`, `[ti:..]`, `[offset:..]` tags and
/// `[start_ms,duration_ms]<word tags>text` lines.
fn parse_krc(text: &str) -> Option<KrcLyric> {
    let mut lines = Vec::new();
    let mut title = String::new();
    let mut artist = String::new();
    let mut offset = 0i32;
    let mut end_ms = 0u64;
    for raw in text.strip_prefix('\u{feff}').unwrap_or(text).lines() {
        let raw = raw.trim_end_matches('\r');
        let Some(open) = raw.strip_prefix('[') else { continue };
        let Some(close) = open.find(']') else { continue };
        let tag = &open[..close];
        if let Some((start, dur)) = tag.split_once(',') {
            let (Ok(at), Ok(len)) = (start.trim().parse::<u32>(), dur.trim().parse::<u32>()) else { continue };
            end_ms = end_ms.max(u64::from(at) + u64::from(len));
            lines.push(LyricLine { at_ms: at, text: strip_krc_tags(&open[close + 1..]).trim().to_string() });
        } else if let Some(v) = tag.strip_prefix("ar:") {
            artist = v.trim().to_string();
        } else if let Some(v) = tag.strip_prefix("ti:") {
            title = v.trim().to_string();
        } else if let Some(v) = tag.strip_prefix("offset:") {
            if let Ok(ms) = v.trim().parse() {
                offset = ms;
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    lines.sort_by_key(|l| l.at_ms);
    if offset != 0 {
        for line in &mut lines {
            line.at_ms = (i64::from(line.at_ms) - i64::from(offset)).clamp(0, i64::from(u32::MAX)) as u32;
        }
    }
    Some(KrcLyric { lines, duration_ms: (end_ms > 0).then_some(end_ms), title, artist })
}

/// Artist and song from a `.krc` file name: `Artist - Title-hash-id-00000000`.
fn krc_name_terms(path: &std::path::Path) -> (String, String) {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let parts: Vec<&str> = stem.rsplitn(4, '-').collect();
    let head = if parts.len() == 4 { parts[3] } else { stem };
    match head.split_once(" - ") {
        Some((artist, title)) => (title.trim().to_string(), artist.trim().to_string()),
        None => (head.trim().to_string(), String::new()),
    }
}

/// KuGou's lyric folder, as configured in its settings, with the usual
/// install locations as a fallback.
fn kugou_lyric_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        if let Ok(bytes) = std::fs::read(std::path::Path::new(&appdata).join("KuGou8").join("KuGou.ini")) {
            let text = if bytes.starts_with(&[0xff, 0xfe]) {
                let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&units)
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            for line in text.lines() {
                if let Some(path) = line.trim().strip_prefix("LyricPath=") {
                    let dir = std::path::PathBuf::from(path.trim());
                    if dir.is_dir() && !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
            }
        }
    }
    for fallback in ["D:\\Kugou\\Lyric", "C:\\Kugou\\Lyric"] {
        let dir = std::path::PathBuf::from(fallback);
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Looks the track up in KuGou's local lyric folder. The `.krc` files there
/// are the very lyrics its taskbar shows, line for line, so a hit needs no
/// network, no search and no timing guesswork.
fn krc_lookup(key: &(String, String), duration_ms: u64) -> Option<LyricResult> {
    let (title, artist) = (&key.0, &key.1);
    let mut best: Option<(f64, LyricResult)> = None;
    for dir in kugou_lyric_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for path in entries.flatten().map(|e| e.path()) {
            if !path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("krc")) {
                continue;
            }
            let Ok(blob) = std::fs::read(&path) else { continue };
            let Some(parsed) = krc_text(&blob).and_then(|text| parse_krc(&text)) else { continue };
            let (name_title, name_artist) = krc_name_terms(&path);
            let kt = if parsed.title.is_empty() { name_title } else { parsed.title };
            let ka = if parsed.artist.is_empty() { name_artist } else { parsed.artist };
            let Some(score) = score_kugou(&kt, &ka, parsed.duration_ms, title, artist, duration_ms) else { continue };
            if best.as_ref().is_none_or(|(top, _)| score > *top) {
                best = Some((score, LyricResult { lines: parsed.lines, duration_ms: parsed.duration_ms }));
            }
        }
    }
    best.map(|(_, result)| result)
}

fn lookup(q: &TrackQuery) -> windows::core::Result<LyricResult> {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::{Duration, Instant};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    let (title, artist) = (&q.key.0, &q.key.1);
    let (t, a) = clean_terms(title, artist);
    let clean = (t.as_str(), a.as_str()) != (title.as_str(), artist.as_str()) && !t.is_empty();
    let dur = q.duration_ms;
    let exact = exact_url(artist, title, &q.album, dur);
    let strict = format!("https://lrclib.net/api/search?artist_name={}&track_name={}", url_encode(artist), url_encode(title));
    let fuzzy = format!("https://lrclib.net/api/search?track_name={}", url_encode(title));
    let clean_fuzzy = clean.then(|| format!("https://lrclib.net/api/search?track_name={}", url_encode(&t)));

    let (tx, rx) = mpsc::channel::<(u8, LyricResult)>();
    let mut jobs: Vec<(u8, Box<dyn FnOnce() -> Option<LyricResult> + Send>)> = Vec::new();
    jobs.push((5, Box::new({
        let (title, artist) = (title.clone(), artist.clone());
        move || Net::new().ok().and_then(|net| kugou_lookup(&net, &title, &artist, dur))
    })));
    if dur > 0 {
        jobs.push((4, Box::new({
            let exact = exact.clone();
            move || Net::new().ok().and_then(|net| net.json(&exact).ok().flatten()).and_then(|v| hit(&v))
        })));
    }
    jobs.push((3, Box::new({
        let (title, artist, strict) = (title.clone(), artist.clone(), strict.clone());
        move || Net::new().ok().and_then(|net| search_raw(&net, &strict, &title, &artist, dur, 0.0))
    })));
    jobs.push((2, Box::new({
        let (title, artist, fuzzy) = (title.clone(), artist.clone(), fuzzy.clone());
        move || Net::new().ok().and_then(|net| search_raw(&net, &fuzzy, &title, &artist, dur, 0.68))
    })));
    if let Some(url) = clean_fuzzy {
        jobs.push((1, Box::new({
            let (t, a) = (t.clone(), a.clone());
            move || Net::new().ok().and_then(|net| search_raw(&net, &url, &t, &a, dur, 0.68))
        })));
    }

    // Detached workers, not thread::scope: as soon as the player's own KuGou
    // catalogue answers we return, without being held back by a slower LRCLIB
    // request. Slower answers still fill the cache for the next play.
    for (prio, job) in jobs {
        let tx = tx.clone();
        let key = q.key.clone();
        let _ = std::thread::Builder::new().name("lyrics-src".into()).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Some(res) = job() {
                if (!res.lines.is_empty() || res.duration_ms.is_some())
                    && !cache_path(&key).is_some_and(|p| p.exists())
                {
                    cache_save(&key, &res);
                }
                let _ = tx.send((prio, res));
            }
        });
    }
    drop(tx);

    let deadline = Instant::now() + Duration::from_millis(FALLBACK_WAIT_MS);
    let mut best: Option<(u8, LyricResult)> = None;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok((prio, res)) => {
                let useful = !res.lines.is_empty() || res.duration_ms.is_some();
                if prio == 5 && useful {
                    cache_save(&q.key, &res);
                    return Ok(res);
                }
                let better = useful && best.as_ref().is_none_or(|(p, b)| {
                    (!b.lines.is_empty() && res.lines.is_empty())
                        || ((!b.lines.is_empty() == !res.lines.is_empty()) && prio > *p)
                });
                if better {
                    best = Some((prio, res));
                }
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
        }
    }
    let found = best.map(|(_, r)| r).unwrap_or_default();
    cache_save(&q.key, &found);
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_titles_are_cleaned_into_song_and_artist() {
        let c = |t: &str, a: &str| clean_terms(t, a);
        assert_eq!(c("Ariana Grande - 7 rings (Official Video)", "ArianaGrandeVevo"), ("7 rings".into(), "Ariana Grande".into()));
        assert_eq!(c("Blinding Lights [Official Audio]", "The Weeknd - Topic"), ("Blinding Lights".into(), "The Weeknd".into()));
        assert_eq!(c("Dark Romance | Playlist", "Beautii"), ("Dark Romance".into(), "Beautii".into()));
        assert_eq!(c("Yesterday", "The Beatles"), ("Yesterday".into(), "The Beatles".into()));
    }

    fn l(at_ms: u32, text: &str) -> LyricLine {
        LyricLine { at_ms, text: text.into() }
    }

    #[test]
    fn parses_multiple_stamps_per_line() {
        let v = parse_lrc("[00:12.50][01:02]Chorus\n[00:05.1] Verse one ");
        assert_eq!(v, [l(5_100, "Verse one"), l(12_500, "Chorus"), l(62_000, "Chorus")]);
    }

    #[test]
    fn ignores_metadata_tags() {
        let v = parse_lrc("[ar:Someone]\n[ti:Song]\n[length: 03:20]\n[00:01.00]Hi\nno stamp here");
        assert_eq!(v, [l(1_000, "Hi")]);
    }

    #[test]
    fn stamps_outside_the_timeline_do_not_wrap_to_the_start() {
        let v = parse_lrc("[71582:47.295]last\n[71582:47.296]overflow\n[00:01]first");
        assert_eq!(v, [l(1_000, "first"), l(u32::MAX, "last")]);
        assert_eq!(parse_stamp("4294967295:59"), None);
    }

    #[test]
    fn three_digit_fractions_are_milliseconds() {
        assert_eq!(parse_lrc("[00:01.250]x"), [l(1_250, "x")]);
    }

    #[test]
    fn current_line_before_first_is_none() {
        let v = [l(5_000, "a"), l(9_000, "b")];
        assert_eq!(current_line(&v, 4_999), None);
        assert_eq!(current_line(&[], 10), None);
    }

    #[test]
    fn current_line_picks_last_started() {
        let v = [l(5_000, "a"), l(9_000, "b"), l(12_000, "c")];
        assert_eq!(current_line(&v, 5_000), Some(0));
        assert_eq!(current_line(&v, 11_999), Some(1));
        assert_eq!(current_line(&v, 99_000), Some(2));
    }

    #[test]
    fn a_bom_does_not_hide_the_first_line() {
        let lines = parse_lrc("\u{feff}[00:01]one\r\n[00:02]two");
        assert_eq!(lines, [l(1000, "one"), l(2000, "two")]);
    }

    #[test]
    fn repeated_stamps_with_spaces_share_the_same_text() {
        let lines = parse_lrc("[00:07] \t[00:03] Chorus\n[00:09] [Outro]");
        assert_eq!(lines, [l(3000, "Chorus"), l(7000, "Chorus"), l(9000, "[Outro]")]);
    }

    #[test]
    fn only_digits_make_up_a_timestamp() {
        for bad in ["+1:02", "01:+2", "1:02.", "1:2.3x", "01:60", "01:12.３"] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
        assert_eq!(parse_stamp("1:02.3456"), Some(62_345));
    }

    #[test]
    fn a_lyrics_hit_carries_the_track_length() {
        let v = serde_json::json!({"duration": 213.5, "syncedLyrics": "[00:01]hi"});
        assert_eq!(hit(&v), Some(LyricResult { lines: vec![l(1000, "hi")], duration_ms: Some(213_500) }));
        let v = serde_json::json!({"syncedLyrics": "[00:01]hi"});
        assert_eq!(hit(&v).unwrap().duration_ms, None);
    }

    #[test]
    fn an_instrumental_hit_still_gives_us_the_duration() {
        let v = serde_json::json!({"duration": 262.0, "instrumental": true, "syncedLyrics": null});
        assert_eq!(hit(&v), Some(LyricResult { lines: Vec::new(), duration_ms: Some(262_000) }));
    }

    #[test]
    fn exact_query_omits_duration_when_the_player_does_not_report_one() {
        assert!(exact_url("Geoxor", "Stardust", "", 0).ends_with("&album_name="));
        assert!(exact_url("Geoxor", "Stardust", "", 200_000).ends_with("&album_name=&duration=200"));
    }

    #[test]
    fn an_offset_applies_to_the_whole_track_even_after_the_first_verse() {
        assert_eq!(parse_lrc("[00:01]one\n[offset:+250]\n[00:02]two"), [l(750, "one"), l(1750, "two")]);
        assert_eq!(parse_lrc("[offset:-500]\n[00:01]one"), [l(1500, "one")]);
        assert_eq!(parse_lrc("[offset:bad]\n[00:01]one"), [l(1000, "one")]);
        assert_eq!(parse_lrc("[offset:1500]\n[00:01]one"), [l(0, "one")]);
    }

    #[test]
    fn the_last_line_at_zero_wins_after_an_offset() {
        let lines = parse_lrc("[offset:2000]\n[00:02]b\n[00:01]a\n[00:03]c");
        assert_eq!(current_line(&lines, 0), Some(1));
        assert_eq!(lines[1].text, "b");
        assert_eq!(current_line(&lines, 1000), Some(2));
        assert_eq!(current_line(&lines, 999), Some(1));
        assert_eq!(parse_lrc("[offset:-1]\n[71582:47.295]x"), [l(u32::MAX, "x")]);
    }

    #[test]
    fn short_video_markers_only_match_whole_words() {
        assert_eq!(strip_noise("Song (Birthday Mix) [HD]"), "Song (Birthday Mix)");
        assert_eq!(strip_noise("Song (Nightdrive) [4K MV]"), "Song (Nightdrive)");
        assert_eq!(strip_noise("Song [Official Visualizer]"), "Song");
    }

    #[test]
    fn a_later_hyphen_in_a_track_name_does_not_replace_the_artist() {
        let (song, artist) = clean_terms("Ada — June - Live (Official Audio)", "channel");
        assert_eq!(artist, "Ada");
        assert_eq!(song, "June - Live");
    }

    #[test]
    fn a_suffix_without_an_artist_does_not_make_the_query_empty() {
        assert_eq!(clean_terms("Song [HD]", "VEVO"), ("Song".into(), "VEVO".into()));
        assert_eq!(clean_terms("Song", "AdaVeVo"), ("Song".into(), "Ada".into()));
        assert_eq!(clean_terms("Song", "Ada - Topic"), ("Song".into(), "Ada".into()));
    }

    #[test]
    fn a_typo_or_missing_collaborator_still_matches_the_artist() {
        assert!(artist_similarity("Lex Amari", "Lex Amarni ve 2muchmotion") >= 0.75);
        assert!(artist_similarity("Lex Amari", "Lex Amarni") >= 0.85);
        assert!(artist_similarity("Queen", "Queen & David Bowie") >= 0.99);
        assert!(artist_similarity("Queen", "Taylor Swift") < 0.68);
    }

    #[test]
    fn a_title_only_hit_is_scored_against_the_reported_metadata() {
        let v = serde_json::json!({
            "trackName": "the kill 2",
            "artistName": "Lex Amarni ve 2muchmotion",
            "duration": 121.0,
            "syncedLyrics": "[00:09.13] Don't trip and fall"
        });
        let (score, result) = score_hit(&v, "the kill 2 (Explicit)", "Lex Amari", 0, 0.68)
            .expect("should match despite the artist typo");
        assert!(score > 4.0);
        assert_eq!(result.duration_ms, Some(121_000));
        assert_eq!(result.lines, [l(9_130, "Don't trip and fall")]);

        let other = serde_json::json!({
            "trackName": "the kill 2",
            "artistName": "Someone Else",
            "duration": 121.0,
            "syncedLyrics": "[00:09.13] Don't trip and fall"
        });
        assert!(score_hit(&other, "the kill 2 (Explicit)", "Lex Amari", 0, 0.68).is_none());
    }

    fn krc_blob(text: &str) -> Vec<u8> {
        let z = miniz_oxide::deflate::compress_to_vec_zlib(text.as_bytes(), 6);
        let mut out = b"krc1".to_vec();
        out.extend(z.into_iter().enumerate().map(|(i, b)| b ^ KRC_KEY[i % KRC_KEY.len()]));
        out
    }

    #[test]
    fn krc_files_decode_to_exact_kugou_lines() {
        let text = "[ar:ロス]\r\n[ti:ショートケーキ]\r\n[offset:0]\r\n[0,6110]<0,611,0>シ<611,611,0>ョ - ロス\r\n[12182,1619]<0,300,0>もったり重めの\r\n[13801,2037]<0,300,0>甘ったるい\r\n";
        let blob = krc_blob(text);
        let decoded = krc_text(&blob).expect("krc decodes");
        let parsed = parse_krc(&decoded).expect("krc parses");
        assert_eq!(parsed.title, "ショートケーキ");
        assert_eq!(parsed.artist, "ロス");
        assert_eq!(parsed.lines, [l(0, "ショ - ロス"), l(12_182, "もったり重めの"), l(13_801, "甘ったるい")]);
        assert_eq!(parsed.duration_ms, Some(13_801 + 2_037));
        assert_eq!(krc_text(b"nope"), None);
        assert_eq!(parse_krc("[ar:x]\n"), None);
        assert_eq!(parse_krc("[ar:x]\n[offset:500]\n[1000,500]<0,1,0>hi"), Some(KrcLyric {
            lines: vec![l(500, "hi")],
            duration_ms: Some(1_500),
            title: String::new(),
            artist: "x".into(),
        }));
    }

    #[test]
    fn krc_file_names_give_up_artist_and_title() {
        let p = std::path::Path::new("D:\\Kugou\\Lyric\\ロス - ショートケーキ-894b67c128ff1390088f97ead5f41ddb-682922739-00000000.krc");
        assert_eq!(krc_name_terms(p), ("ショートケーキ".into(), "ロス".into()));
    }

    #[test]
    fn base64_decodes_kugou_lyric_payloads() {
        assert_eq!(base64_decode("SGVsbG8="), Some(b"Hello".to_vec()));
        assert_eq!(base64_decode("SGVsbG8gd29ybGQ="), Some(b"Hello world".to_vec()));
        assert_eq!(base64_decode("YQ=="), Some(b"a".to_vec()));
        assert_eq!(base64_decode("YWI="), Some(b"ab".to_vec()));
        assert_eq!(base64_decode("a"), None);
    }

    #[test]
    fn cached_lyrics_round_trip() {
        let key = ("ショートケーキ".into(), "ロス".into());
        let res = LyricResult { lines: vec![l(1_000, "hi")], duration_ms: Some(152_000) };
        cache_save(&key, &res);
        assert_eq!(cache_load(&key), Some(res));
        if let Some(p) = cache_path(&key) {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn kugou_candidate_scoring_handles_japanese_and_collaborators() {
        assert!(score_kugou("ショートケーキ", "ロス", Some(152_000), "ショートケーキ", "ロス", 0).unwrap() >= 3.0);
        assert!(score_kugou("the kill 2", "Lex Amarni、2muchmotion", Some(121_000), "the kill 2 (Explicit)", "Lex Amari", 0).unwrap() > 2.8);
        assert!(score_kugou("Bohemian Rhapsody", "Taylor Swift", Some(354_000), "Bohemian Rhapsody", "Queen", 354_000).is_none());
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Network check, run by hand: `cargo test live_lookup -- --ignored`.
    #[test]
    #[ignore]
    fn live_lookup_finds_a_well_known_song() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let q = TrackQuery {
            key: ("Bohemian Rhapsody".into(), "Queen".into()),
            album: "A Night at the Opera".into(),
            duration_ms: 354_000,
        };
        let found = lookup(&q).expect("request works");
        assert!(found.lines.len() > 20, "got {} lines", found.lines.len());
    }

    #[test]
    #[ignore]
    fn live_lookup_handles_a_truncated_artist_name() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let q = TrackQuery {
            key: ("the kill 2 (Explicit)".into(), "Lex Amari".into()),
            album: String::new(),
            duration_ms: 0,
        };
        let found = lookup(&q).expect("request works");
        assert!(found.lines.len() > 10, "got {} lines", found.lines.len());
        assert_eq!(found.duration_ms, Some(121_000));
    }

    #[test]
    #[ignore]
    fn live_lookup_finds_a_japanese_kugou_track() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let q = TrackQuery {
            key: ("ショートケーキ".into(), "ロス".into()),
            album: String::new(),
            duration_ms: 0,
        };
        let found = lookup(&q).expect("request works");
        assert!(found.lines.len() > 10, "got {} lines", found.lines.len());
        assert_eq!(found.duration_ms, Some(152_000));
    }

    /// Real KuGou folder check, run by hand: `cargo test live_krc -- --ignored`.
    #[test]
    #[ignore]
    fn live_krc_lookup_finds_every_local_lyric() {
        let (mut seen, mut dupes) = (0, 0);
        for dir in kugou_lyric_dirs() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if !path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("krc")) {
                    continue;
                }
                let Ok(blob) = std::fs::read(&path) else { continue };
                let Some(parsed) = krc_text(&blob).and_then(|t| parse_krc(&t)) else { continue };
                let (nt, na) = krc_name_terms(&path);
                let key = (
                    if parsed.title.is_empty() { nt } else { parsed.title.clone() },
                    if parsed.artist.is_empty() { na } else { parsed.artist.clone() },
                );
                let found = krc_lookup(&key, parsed.duration_ms.unwrap_or(0)).unwrap_or_else(|| panic!("no hit for {key:?} ({})", path.display()));
                // Two files may carry the same song; then either one's words
                // serve, as long as the sung lines fall at the same moments.
                assert_eq!(found.lines.len(), parsed.lines.len(), "{key:?} ({})", path.display());
                for (got, want) in found.lines.iter().zip(&parsed.lines) {
                    assert_eq!(got.text, want.text, "{key:?} ({})", path.display());
                    if want.at_ms >= 5_000 {
                        assert_eq!(got.at_ms, want.at_ms, "{key:?} ({})", path.display());
                    }
                }
                if found.lines != parsed.lines {
                    dupes += 1;
                }
                seen += 1;
            }
        }
        assert!(seen > 0, "no .krc files found in {:?}", kugou_lyric_dirs());
        eprintln!("checked {seen} krc files ({dupes} with a same-song sibling)");
    }
}
