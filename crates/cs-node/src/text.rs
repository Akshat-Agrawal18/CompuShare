//! Streaming text: UTF-8 reassembly and stop sequences.

/// Turns a byte stream (token pieces may split characters) into text.
#[derive(Debug, Default, Clone)]
pub struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    /// New, empty.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add bytes; returns the text that is complete so far. Invalid
    /// sequences become U+FFFD.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    out.push_str(s);
                    self.pending.clear();
                    return out;
                }
                Err(e) => {
                    let good = e.valid_up_to();
                    // `good` bytes are valid UTF-8 by definition.
                    out.push_str(&String::from_utf8_lossy(&self.pending[..good]));
                    match e.error_len() {
                        Some(bad) => {
                            out.push('\u{fffd}');
                            self.pending.drain(..good + bad);
                        }
                        None => {
                            // Incomplete sequence at the end: wait for more.
                            self.pending.drain(..good);
                            return out;
                        }
                    }
                }
            }
        }
    }

    /// Whatever is left (an incomplete sequence becomes U+FFFD).
    pub fn finish(&mut self) -> String {
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

/// Holds back text that might be the start of a stop sequence.
#[derive(Debug, Clone)]
pub struct StopMatcher {
    stops: Vec<String>,
    buf: String,
}

impl StopMatcher {
    /// Matcher for `stops` (empty strings are ignored).
    pub fn new(stops: Vec<String>) -> Self {
        Self {
            stops: stops.into_iter().filter(|s| !s.is_empty()).collect(),
            buf: String::new(),
        }
    }

    /// Add text. Returns text safe to emit and whether a stop sequence was
    /// hit (text from the stop sequence on is dropped).
    pub fn push(&mut self, text: &str) -> (String, bool) {
        self.buf.push_str(text);
        let hit = self
            .stops
            .iter()
            .filter_map(|s| self.buf.find(s.as_str()))
            .min();
        if let Some(at) = hit {
            let out = self.buf[..at].to_owned();
            self.buf.clear();
            return (out, true);
        }
        // Keep the longest suffix that is a proper prefix of some stop.
        let mut hold = 0;
        for s in &self.stops {
            // A longer prefix than the buffer cannot be its suffix.
            let fits = |(i, _): &(usize, char)| *i <= self.buf.len();
            for (i, _) in s.char_indices().skip(1).take_while(fits) {
                if self.buf.ends_with(&s[..i]) {
                    hold = hold.max(i);
                }
            }
        }
        let cut = self.buf.len() - hold;
        let out = self.buf[..cut].to_owned();
        self.buf.drain(..cut);
        (out, false)
    }

    /// Release held text at the end of generation.
    pub fn finish(&mut self) -> String {
        std::mem::take(&mut self.buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_split_across_pushes() {
        let mut u = Utf8Stream::new();
        let e = "é€".as_bytes();
        assert_eq!(u.push(&e[..1]), "");
        assert_eq!(u.push(&e[1..3]), "é");
        assert_eq!(u.push(&e[3..]), "€");
        assert_eq!(u.push(&[0xff, b'a']), "\u{fffd}a");
        assert_eq!(u.push(&[0xe2]), "");
        assert_eq!(u.finish(), "\u{fffd}");
    }

    #[test]
    fn stops_hold_back_and_cut() {
        let mut m = StopMatcher::new(vec!["</s>".into(), "\nUser:".into()]);
        assert_eq!(m.push("Hello <"), ("Hello ".into(), false));
        assert_eq!(m.push("/"), (String::new(), false));
        assert_eq!(m.push("x"), ("</x".into(), false));
        assert_eq!(m.push(" ok\nUs"), (" ok".into(), false));
        assert_eq!(m.push("er: hi"), (String::new(), true));
        let mut m = StopMatcher::new(vec![]);
        assert_eq!(m.push("abc"), ("abc".into(), false));
        let mut m = StopMatcher::new(vec!["ab".into()]);
        assert_eq!(m.push("xa"), ("x".into(), false));
        assert_eq!(m.finish(), "a");
    }
}
