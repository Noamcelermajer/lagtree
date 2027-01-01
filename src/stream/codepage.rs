//! Output that is not UTF-8. On Windows many programs write text in the code page of the
//! console, and a console only accepts text whose encoding is known.

use super::ansi::complete_utf8_len;

const UTF_8: u32 = 65001;

/// Tells the current code page, 0 if there is none. The command can change it.
pub(super) type CodePage = fn() -> u32;

/// Decodes a stream that arrives in pieces. Lines are looked at one by one, because the
/// tools in a build do not all use the same encoding.
#[derive(Debug, Default)]
pub(super) struct Decoder {
    /// Start of a character whose rest has not arrived yet.
    tail: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8], code_page: CodePage) -> String {
        self.tail.extend_from_slice(bytes);
        let bytes = match String::from_utf8(std::mem::take(&mut self.tail)) {
            Ok(text) => return text,
            Err(e) => e.into_bytes(),
        };
        let code_page = code_page();
        let mut out = String::with_capacity(bytes.len());
        let mut rest = bytes.as_slice();
        while let Some(end) = rest.iter().position(|&b| b == b'\n') {
            out.push_str(&decode_part(&rest[..end], code_page));
            out.push('\n');
            rest = &rest[end + 1..];
        }
        let (ready, tail) = rest.split_at(complete_len(rest, code_page));
        out.push_str(&decode_part(ready, code_page));
        self.tail = tail.to_vec();
        out
    }

    /// Nothing follows, so what was held back is all there is.
    pub fn finish(&mut self, code_page: CodePage) -> String {
        match std::mem::take(&mut self.tail) {
            tail if tail.is_empty() => String::new(),
            tail => decode_part(&tail, code_page()),
        }
    }
}

/// Decode a complete line.
pub(super) fn decode(line: &[u8], code_page: CodePage) -> String {
    let mut decoder = Decoder::default();
    let mut text = decoder.push(line, code_page);
    text.push_str(&decoder.finish(code_page));
    text
}

fn decode_part(bytes: &[u8], code_page: u32) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => is_legacy(code_page)
            .then(|| system::to_unicode(bytes, code_page))
            .flatten()
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// Length of the longest prefix that does not end inside of a character.
fn complete_len(bytes: &[u8], code_page: u32) -> usize {
    let only_incomplete =
        std::str::from_utf8(bytes).map_or_else(|e| e.error_len().is_none(), |_| true);
    if only_incomplete || !is_legacy(code_page) {
        return complete_utf8_len(bytes);
    }
    let mut len = 0;
    while len < bytes.len() {
        let width = if system::is_lead_byte(bytes[len], code_page) { 2 } else { 1 };
        if len + width > bytes.len() {
            break;
        }
        len += width;
    }
    len
}

fn is_legacy(code_page: u32) -> bool {
    !matches!(code_page, 0 | UTF_8)
}

pub(super) use system::console_code_page;

#[cfg(windows)]
mod system {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Globalization::{IsDBCSLeadByteEx, MultiByteToWideChar};
    use windows_sys::Win32::System::Console::GetConsoleOutputCP;

    /// An answer and when it was given.
    pub type Answer = Cell<Option<(Instant, u32)>>;

    /// Another process has to answer this question, which takes too long to ask it for every line.
    const MAX_AGE: Duration = Duration::from_millis(50);

    pub fn console_code_page() -> u32 {
        thread_local!(static LAST: Answer = const { Cell::new(None) });
        // SAFETY: takes no arguments and returns 0 without a console.
        LAST.with(|last| recent(last, Instant::now(), || unsafe { GetConsoleOutputCP() }))
    }

    /// The last answer, or a new one if that is too old.
    pub fn recent(last: &Answer, now: Instant, ask: impl FnOnce() -> u32) -> u32 {
        match last.get() {
            Some((at, code_page)) if now.duration_since(at) < MAX_AGE => code_page,
            _ => {
                let code_page = ask();
                last.set(Some((now, code_page)));
                code_page
            }
        }
    }

    pub fn is_lead_byte(byte: u8, code_page: u32) -> bool {
        // SAFETY: only takes values, and knows no lead bytes in an unknown code page.
        unsafe { IsDBCSLeadByteEx(code_page, byte) != 0 }
    }

    pub fn to_unicode(bytes: &[u8], code_page: u32) -> Option<String> {
        // No code page has characters that need more UTF-16 units than bytes.
        let mut wide = vec![0u16; bytes.len()];
        let len = i32::try_from(bytes.len()).ok()?;
        // SAFETY: both buffers are valid for the given lengths.
        let written = unsafe {
            MultiByteToWideChar(code_page, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), len)
        };
        let wide = &wide[..usize::try_from(written).ok().filter(|&n| n > 0)?];
        Some(String::from_utf16_lossy(wide))
    }
}

/// Elsewhere everything is UTF-8.
#[cfg(not(windows))]
mod system {
    pub fn console_code_page() -> u32 {
        0
    }

    pub fn is_lead_byte(_byte: u8, _code_page: u32) -> bool {
        false
    }

    pub fn to_unicode(_bytes: &[u8], _code_page: u32) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The result must not depend on how the bytes are cut.
    fn check(bytes: &[u8], code_page: CodePage, want: &str) {
        assert_eq!(decode(bytes, code_page), want);
        for split in 0..bytes.len() {
            let mut decoder = Decoder::default();
            let mut text = decoder.push(&bytes[..split], code_page);
            text.push_str(&decoder.push(&bytes[split..], code_page));
            text.push_str(&decoder.finish(code_page));
            assert_eq!(text, want, "split at {split}");
        }
    }

    #[test]
    fn utf8_stays_what_it_is() {
        for code_page in [(|| 936) as CodePage, || 437, || 65001, || 0] {
            check("caf\u{e9} 日本 🦀\r\nשלום".as_bytes(), code_page, "caf\u{e9} 日本 🦀\r\nשלום");
        }
    }

    #[test]
    fn invalid_bytes_are_marked_without_a_code_page() {
        for code_page in [(|| 65001) as CodePage, || 0] {
            check(b"caf\xe9 ok\n\xff", code_page, "caf\u{fffd} ok\n\u{fffd}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_console_is_not_asked_for_every_line() {
        use std::cell::Cell;
        use std::time::{Duration, Instant};

        let (last, asked) = (Cell::new(None), Cell::new(0));
        let start = Instant::now();
        let at = |ms: u64| {
            system::recent(&last, start + Duration::from_millis(ms), || {
                asked.set(asked.get() + 1);
                asked.get()
            })
        };
        assert_eq!([0, 1, 49, 50, 99, 100].map(at), [1, 1, 1, 2, 2, 3]);
    }

    #[cfg(windows)]
    #[test]
    fn other_lines_are_in_the_code_page_of_the_console() {
        check(b"\xc4\xe3\xba\xc3 ok", || 936, "你好 ok");
        check(b"caf\xe9\nna\xefve \xe9", || 1252, "café\nnaïve é");
        // One line in each encoding.
        check(
            "日本\n".as_bytes().iter().chain(b"\xc4\xe3\n").copied().collect::<Vec<_>>().as_slice(),
            || 936,
            "日本\n你\n",
        );
        // Half a character must not swallow the newline.
        assert!(decode(b"\xc4\xe3\xc4\nnext", || 936).ends_with("\nnext"));
    }
}
