//! Making untrusted mail safe to show: HTML becomes plain text (nothing in it is run, loaded or followed), and file
//! names from the server become safe names on disk.

/// Plain text from an HTML mail: scripts, styles and comments dropped, tags removed, block tags become line
/// breaks, a few entities decoded. Images are never fetched, so a tracking pixel never fires.
pub fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() / 2);
    let b = html.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'<' {
            if html[i..].starts_with("<!--") {
                i = html[i..].find("-->").map(|p| i + p + 3).unwrap_or(b.len());
                continue;
            }
            // Drop the whole element for script, style and head.
            let mut skipped = false;
            for tag in ["script", "style", "head"] {
                if lower[i + 1..].starts_with(tag)
                    && lower[i + 1 + tag.len()..]
                        .chars()
                        .next()
                        .is_some_and(|c| !c.is_ascii_alphanumeric())
                {
                    let close = format!("</{tag}");
                    i = lower[i..]
                        .find(&close)
                        .and_then(|p| html[i + p..].find('>').map(|q| i + p + q + 1))
                        .unwrap_or(b.len());
                    skipped = true;
                    break;
                }
            }
            if skipped {
                continue;
            }
            let end = html[i..].find('>').map(|p| i + p + 1).unwrap_or(b.len());
            let name: String = lower[i + 1..end.min(lower.len())]
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if matches!(
                name.as_str(),
                "br" | "p"
                    | "div"
                    | "tr"
                    | "li"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "blockquote"
                    | "table"
            ) {
                out.push('\n');
            }
            i = end;
        } else {
            let next = html[i..].find('<').map(|p| i + p).unwrap_or(b.len());
            out.push_str(&html[i..next]);
            i = next;
        }
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    // Collapse runs of blank lines and trailing spaces.
    let mut lines: Vec<&str> = Vec::new();
    for l in decoded.lines().map(str::trim_end) {
        if l.trim().is_empty() && lines.last().is_none_or(|p| p.trim().is_empty()) {
            continue;
        }
        lines.push(l);
    }
    lines.join("\n").trim().to_string()
}

/// A file name that is safe to create: no path parts, no control or reserved characters, not empty, not a Windows
/// device name, not hidden, and not too long.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    s = s
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_string();
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "LPT1", "LPT2", "LPT3",
    ];
    if s.is_empty() || reserved.contains(&stem.as_str()) {
        return "attachment".into();
    }
    if s.chars().count() > 120 {
        let ext: String = s
            .rsplit_once('.')
            .map(|(_, e)| e.chars().take(10).collect())
            .unwrap_or_default();
        let head: String = s.chars().take(100).collect();
        s = if ext.is_empty() {
            head
        } else {
            format!("{head}.{ext}")
        };
    }
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn scripts_styles_comments_and_images_leave_nothing_behind() {
        let t = html_to_text(
            "<html><head><title>x</title><style>p{}</style></head><body><!-- hi --><script>alert(1)</script><p>Hello <b>there</b></p><img src=\"http://track.example/p.gif\"><div>Bye &amp; thanks</div></body></html>",
        );
        assert_eq!(t, "Hello there\n\nBye & thanks");
        assert!(!t.contains("alert") && !t.contains("track") && !t.contains("p{}"));
    }

    #[test]
    fn a_link_shows_its_text_not_its_target() {
        assert_eq!(
            html_to_text("<a href=\"https://evil.example/\">your bank</a>"),
            "your bank"
        );
    }

    #[test]
    fn broken_html_does_not_panic() {
        for s in [
            "<",
            "<script",
            "<scr",
            "<!--",
            "<a href=\"",
            "</",
            "<p>é<",
            "<style>x",
        ] {
            let _ = html_to_text(s);
        }
    }

    #[test]
    fn file_names_cannot_escape_or_hide() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("..\\..\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(safe_file_name(".bashrc"), "bashrc");
        assert_eq!(safe_file_name("con.txt"), "attachment");
        assert_eq!(safe_file_name(""), "attachment");
        assert_eq!(safe_file_name("a<b>.txt"), "a_b_.txt");
        assert!(safe_file_name(&"x".repeat(500)).len() <= 120);
    }
}
