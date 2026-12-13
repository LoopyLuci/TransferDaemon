//! How many SMS parts a text needs, for the counter under the compose box. The server counts too and is the
//! authority; this lets the window show the number while typing without a round trip.

use serde::Serialize;

const GSM7_BASIC: &str = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞ\u{1b}ÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà";
const GSM7_EXTENDED: &str = "^{}\\[~]|€";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Segments {
    /// `gsm7` or `ucs2`.
    pub encoding: &'static str,
    /// Characters as the network counts them (septets or UTF-16 units).
    pub units: usize,
    pub parts: usize,
    /// How many more units fit in the last part.
    pub left: usize,
}

pub fn segments(text: &str) -> Segments {
    let mut septets = 0usize;
    let mut gsm = true;
    for c in text.chars() {
        if c != '\u{1b}' && GSM7_BASIC.contains(c) {
            septets += 1;
        } else if GSM7_EXTENDED.contains(c) {
            septets += 2;
        } else {
            gsm = false;
            break;
        }
    }
    let (encoding, units, single, multi) = if gsm {
        ("gsm7", septets, 160, 153)
    } else {
        ("ucs2", text.encode_utf16().count(), 70, 67)
    };
    if units == 0 {
        return Segments {
            encoding,
            units,
            parts: 0,
            left: single,
        };
    }
    if units <= single {
        return Segments {
            encoding,
            units,
            parts: 1,
            left: single - units,
        };
    }
    let parts = units.div_ceil(multi);
    Segments {
        encoding,
        units,
        parts,
        left: parts * multi - units,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_counts_160_then_153() {
        assert_eq!(segments("").parts, 0);
        assert_eq!((segments("hello").parts, segments("hello").left), (1, 155));
        assert_eq!(segments(&"a".repeat(160)).parts, 1);
        assert_eq!(segments(&"a".repeat(161)).parts, 2);
        assert_eq!(segments(&"a".repeat(306)).parts, 2);
        assert_eq!(segments(&"a".repeat(307)).parts, 3);
    }

    #[test]
    fn extended_characters_count_twice() {
        assert_eq!(segments("€").units, 2);
        assert_eq!(segments(&"{".repeat(81)).parts, 2);
    }

    #[test]
    fn one_emoji_switches_the_whole_text_to_ucs2() {
        let s = segments("hi 😀");
        assert_eq!(s.encoding, "ucs2");
        assert_eq!(s.units, 5);
        assert_eq!(
            segments(&"é".repeat(71)).parts,
            1,
            "é is in the GSM-7 alphabet"
        );
        assert_eq!(
            segments(&"ç".repeat(71)).parts,
            2,
            "ç is not, so 71 of them need UCS-2 parts of 67"
        );
    }
}
