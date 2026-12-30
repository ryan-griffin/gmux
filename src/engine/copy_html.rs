//! Adapt the pinned formatter's HTML, without converting terminal cells/styles.
//!
//! Its styled path keeps whitespace that plain formatting trims, wraps each
//! page in a block, and can cross style/hyperlink tag boundaries. Use inline
//! wrappers, resolve its palette CSS, and reconcile whitespace with
//! the authoritative plain copy. Reject any other text difference atomically.
use super::ffi::GmuxCopyColors;
use gmux_protocol::clipboard::MAX_HTML;

pub(super) fn normalize(raw: &str, plain: &str, colors: &GmuxCopyColors) -> Option<String> {
    let mut output = String::new();
    // Palette references shrink, while div/span tags grow slightly. Allow
    // room for those inline tags and the outer wrapper without another scan.
    output
        .try_reserve_exact(
            raw.len()
                .saturating_add(raw.len() / 16)
                .saturating_add(128)
                .min(MAX_HTML),
        )
        .ok()?;
    append(
        &mut output,
        "<div style=\"font-family:monospace;white-space:pre;color:",
    )?;
    append_color(&mut output, colors.foreground)?;
    append(&mut output, ";background-color:")?;
    append_color(&mut output, colors.background)?;
    append(&mut output, "\">")?;
    let mut rest = raw;
    let mut expected = plain;
    let mut page = false;
    let mut cell_style = None;
    let mut span_open = false;
    let mut link = None;
    let mut uri = String::new();
    // After a failed batch match, inspect that run only once. Repeated scans
    // would make a long run with trimmed trailing whitespace quadratic.
    let mut literal_remaining = 0usize;
    while !rest.is_empty() {
        if let Some(tag) = rest.strip_prefix('<') {
            let end = tag.find('>')?;
            let tag = &tag[..end];
            // Page > anchor > cell style. A link boundary splits the style
            // run, so even a long URI is emitted only once per link.
            if span_open {
                append(&mut output, "</span>")?;
                span_open = false;
            }
            if let Some(style) = tag
                .strip_prefix("div style=\"")
                .and_then(|s| s.strip_suffix('"'))
            {
                if !page {
                    open_span(&mut output, style, colors)?;
                    page = true;
                } else if cell_style.replace(style).is_some() {
                    return None;
                }
            } else if tag == "/div" {
                if cell_style.take().is_none() {
                    if !page || link.is_some() {
                        return None;
                    }
                    append(&mut output, "</span>")?;
                    page = false;
                }
            } else if tag == "/a" {
                if link.take()? {
                    append(&mut output, "</a>")?;
                }
            } else {
                if !page || link.is_some() {
                    return None;
                }
                let href = tag.strip_prefix("a href=\"")?.strip_suffix('"')?;
                link = Some(open_link(&mut output, href, &mut uri)?);
            }
            rest = &rest[end + 2..];
        } else {
            if !span_open && let Some(style) = cell_style {
                open_span(&mut output, style, colors)?;
                span_open = true;
            }
            // Ghostty emits non-ASCII text as entities. Copy matching ASCII
            // runs together; trimming differences still use the reconciliation
            // below. NUL and CR do not round-trip through an HTML parser.
            if literal_remaining == 0 && !rest.starts_with('&') {
                let end = if matches!(rest.as_bytes().get(1), Some(b'<' | b'&')) {
                    1
                } else {
                    rest.find(['<', '&']).unwrap_or(rest.len())
                };
                let text = &rest[..end];
                let matching = text.len().min(expected.len());
                literal_remaining = end;
                if matching > 0
                    && text.is_ascii()
                    && !text.contains(['\0', '\r'])
                    && let Some(suffix) = expected.strip_prefix(&text[..matching])
                {
                    append(&mut output, &text[..matching])?;
                    expected = suffix;
                    rest = &rest[matching..];
                    literal_remaining -= matching;
                    continue;
                }
            }
            let (character, token) = if rest.starts_with('&') {
                entity(rest)?
            } else {
                let character = rest.chars().next()?;
                (character, &rest[..character.len_utf8()])
            };
            // HTML remaps C1 numeric references and NUL, and normalizes CR.
            if matches!(character, '\0' | '\r') || ('\u{80}'..='\u{9f}').contains(&character) {
                return None;
            }
            if character == ' ' || character == '\n' {
                if expected.starts_with(character) {
                    append(&mut output, token)?;
                    expected = &expected[1..];
                }
            } else {
                let whitespace = expected.len() - expected.trim_start_matches([' ', '\n']).len();
                append(&mut output, &expected[..whitespace])?;
                expected = expected[whitespace..].strip_prefix(character)?;
                append(&mut output, token)?;
            }
            rest = &rest[token.len()..];
            literal_remaining = literal_remaining.saturating_sub(token.len());
        }
    }
    if page || link.is_some() || !expected.bytes().all(|b| b == b' ' || b == b'\n') {
        return None;
    }
    append(&mut output, expected)?;
    append(&mut output, "</div>")?;
    Some(output)
}

fn open_span(output: &mut String, style: &str, colors: &GmuxCopyColors) -> Option<()> {
    append(output, "<span style=\"")?;
    let mut style = style;
    while let Some((before, after)) = style.split_once("var(--vt-palette-") {
        append(output, before)?;
        let (index, after) = after.split_once(')')?;
        let color = colors.palette.get(index.parse::<usize>().ok()?)?;
        append_color(output, *color)?;
        style = after;
    }
    append(output, style)?;
    append(output, "\">")?;
    Some(())
}

fn entity(rest: &str) -> Option<(char, &str)> {
    let end = rest.find(';')?;
    let entity = &rest[1..end];
    let character = match entity {
        "lt" => '<',
        "gt" => '>',
        "amp" => '&',
        "quot" => '"',
        "#39" => '\'',
        _ => char::from_u32(entity.strip_prefix('#')?.parse().ok()?)?,
    };
    Some((character, &rest[..end + 1]))
}

// The formatter percent-encodes URI bytes other than printable ASCII, and writes
// "#" for schemes it refuses. Resolve its entities to validate the destination,
// then escape it again for a quoted attribute.
fn open_link(output: &mut String, mut href: &str, uri: &mut String) -> Option<bool> {
    use gmux_protocol::hyperlinks::MAX_URI_BYTES;
    uri.clear();
    uri.try_reserve(href.len().min(MAX_URI_BYTES)).ok()?;
    while let Some(first) = href.chars().next() {
        if uri.len() == MAX_URI_BYTES {
            return Some(false);
        }
        let (character, length) = if first == '&' {
            let (character, token) = entity(href)?;
            (character, token.len())
        } else {
            (first, first.len_utf8())
        };
        if !character.is_ascii_graphic() {
            return None;
        }
        uri.push(character);
        href = &href[length..];
    }
    if uri.contains('\\') {
        return Some(false);
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return Some(false);
    };
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        if !rest.starts_with("//") || rest.starts_with("///") || url::Url::parse(uri).is_err() {
            return Some(false);
        }
    } else if !scheme.eq_ignore_ascii_case("mailto") || !valid_mailto(rest) {
        return Some(false);
    }
    append(output, "<a href=\"")?;
    let mut start = 0;
    for (index, ch) in uri.match_indices(['&', '<', '>', '"', '\'']) {
        append(output, &uri[start..index])?;
        append(
            output,
            match ch {
                "&" => "&amp;",
                "<" => "&lt;",
                ">" => "&gt;",
                "\"" => "&quot;",
                _ => "&#39;",
            },
        )?;
        start = index + 1;
    }
    append(output, &uri[start..])?;
    append(
        output,
        "\" style=\"color:inherit;text-decoration:inherit\">",
    )?;
    Some(true)
}

fn valid_mailto(rest: &str) -> bool {
    let (recipients, query) = rest.split_once('?').unwrap_or((rest, ""));
    if rest.is_empty() || !valid_mail_component(recipients, false) {
        return false;
    }
    query.split('&').all(|field| {
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        valid_mail_component(name, false)
            && valid_mail_component(value, name.eq_ignore_ascii_case("body"))
    })
}

// Only the message body can contain percent-encoded CRLF pairs.
fn valid_mail_component(value: &str, body: bool) -> bool {
    let mut bytes = value.as_bytes();
    while let Some(index) = bytes.iter().position(|&b| b == b'%') {
        bytes = &bytes[index + 1..];
        if body
            && bytes
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"0D%0A"))
        {
            bytes = &bytes[5..];
            continue;
        }
        let Some((pair, rest)) = bytes.split_first_chunk::<2>() else {
            return false;
        };
        if !pair.iter().all(u8::is_ascii_hexdigit)
            || pair.eq_ignore_ascii_case(b"0D")
            || pair.eq_ignore_ascii_case(b"0A")
            || pair == b"00"
        {
            return false;
        }
        bytes = rest;
    }
    true
}

fn append(output: &mut String, text: &str) -> Option<()> {
    let required = output.len().checked_add(text.len())?;
    if required > MAX_HTML {
        return None;
    }
    if required > output.capacity() {
        let capacity = output
            .capacity()
            .saturating_mul(2)
            .max(required)
            .min(MAX_HTML);
        output.try_reserve_exact(capacity - output.len()).ok()?;
    }
    output.push_str(text);
    Some(())
}

fn append_color(output: &mut String, rgb: [u8; 3]) -> Option<()> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut color = *b"#000000";
    for (index, component) in rgb.into_iter().enumerate() {
        color[1 + index * 2] = HEX[usize::from(component >> 4)];
        color[2 + index * 2] = HEX[usize::from(component & 15)];
    }
    append(output, std::str::from_utf8(&color).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_targets_leave_labels_and_adjacent_links_intact() {
        let colors = GmuxCopyColors {
            foreground: [255; 3],
            background: [0; 3],
            palette: [[0; 3]; 256],
        };
        for href in [
            "",
            "#",
            "//host/path",
            "file:///etc/passwd",
            "data:text/html,x",
            "JaVaScRiPt:alert(1)",
            "https://",
            "https://[bad",
            r"https://host\path",
            "mailto:a%ZZ@example.test",
            "mailto:a@example.test?subject=bad%",
            "mailto:a@example.test?body=bad%a",
            "mailto:a%0d@example.test",
            "mailto:a@example.test?subject=bad%00",
            "mailto:a@example.test?sub%0Aject=hi",
            "mailto:a@example.test?subject=hi%0D%0aBcc:b@example.test",
            "mailto:?body=hi&amp;cc=b%0A@example.test",
            "mailto:a@example.test?body=hi%0D",
            &format!(
                "https://host/{}",
                "x".repeat(gmux_protocol::hyperlinks::MAX_URI_BYTES)
            ),
        ] {
            let raw = format!(
                r#"<div style=""><a href="{href}">x</a><a href="mailto:a@example.test">y</a></div>"#
            );
            let html = normalize(&raw, "xy", &colors).unwrap();
            assert!(
                html.contains(r#">x<a href="mailto:a@example.test""#),
                "{html}"
            );
            assert!(html.ends_with(">y</a></span></div>"));
        }
    }

    #[test]
    fn mailto_preserves_escaped_subject_and_multiline_body() {
        let href = "MailTo:a+tag@example.test?subject=Hello%20there%21&amp;BODY=one%0d%0Atwo%25";
        let mut html = String::new();
        assert_eq!(open_link(&mut html, href, &mut String::new()), Some(true));
        assert!(html.starts_with(&format!(r#"<a href="{href}""#)));
    }

    #[test]
    fn long_text_runs_preserve_whitespace_reconciliation() {
        let colors = GmuxCopyColors {
            foreground: [255; 3],
            background: [0; 3],
            palette: [[0; 3]; 256],
        };
        let text = "x".repeat(100_000);
        for (actual, expected) in [
            (format!("{text}   "), text.clone()),
            (format!("{text}   after"), format!("{text}\nafter")),
            (format!("before   {text}"), format!("before\n{text}")),
        ] {
            let raw = format!("<div style=\"\">{actual}</div>");
            let output = normalize(&raw, &expected, &colors).unwrap();
            assert!(output.ends_with(&format!("<span style=\"\">{expected}</span></div>")));
        }
    }

    #[test]
    fn incompatible_formatter_output_and_normalized_expansion_are_discarded() {
        let colors = GmuxCopyColors {
            foreground: [255; 3],
            background: [0; 3],
            palette: [[0; 3]; 256],
        };
        for (raw, plain) in [
            ("<div style=\"\">different</div>", "expected"),
            ("<script>x</script>", "x"),
            (r#"<div style=""><a href="https://host">x</div>"#, "x"),
            (r#"<div style="">x</a></div>"#, "x"),
            (
                r#"<div style=""><a href="https://host/a b">x</a></div>"#,
                "x",
            ),
            ("<div style=\"\">&#128;</div>", "\u{80}"),
            ("<div style=\"\">before\rafter</div>", "before\rafter"),
            ("<div style=\"\">x", "x"),
        ] {
            assert!(normalize(raw, plain, &colors).is_none());
        }
        // Inline wrappers are larger than Ghostty's shortest block wrappers.
        // Bound the final result independently of the raw formatter budget.
        let wrapper = "<div style=\"\">x</div>";
        let count = MAX_HTML / wrapper.len();
        assert!(normalize(&wrapper.repeat(count), &"x".repeat(count), &colors).is_none());
    }
}
