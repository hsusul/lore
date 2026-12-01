use std::ops::Range;

/// Return a byte range in one uninterrupted stretch of unquoted prose.
pub(super) fn exact_range(text: &str, quote: &str) -> Option<Range<usize>> {
    exact_range_in(text, quote, 0..text.len())
}

pub(super) fn exact_range_in(
    text: &str,
    quote: &str,
    window: Range<usize>,
) -> Option<Range<usize>> {
    if quote.trim().is_empty() || !text.get(window.clone())?.contains(quote) {
        return None;
    }
    let mut masked = wrappers(text)?;
    let lines = markdown_lines(text, &masked);
    masked.extend(lines);
    masked.sort_unstable_by_key(|r| r.start);
    let mut delimiter = None;
    let mut start = 0;
    for blocked in masked
        .into_iter()
        .chain(std::iter::once(text.len()..text.len()))
    {
        if start < blocked.start {
            let prose = &text[start..blocked.start];
            let allowed = window.start.saturating_sub(start)..window.end.saturating_sub(start);
            if let Some(offset) = unquoted_match(prose, quote, allowed, &mut delimiter) {
                return Some(start + offset..start + offset + quote.len());
            }
        }
        start = start.max(blocked.end);
    }
    None
}

pub(super) fn has_unwrapped_text(text: &str) -> bool {
    let Some(masked) = wrappers(text) else {
        return false;
    };
    let mut start = 0;
    for tag in masked {
        if !text[start..tag.start].trim().is_empty() {
            return true;
        }
        start = tag.end;
    }
    !text[start..].trim().is_empty()
}

// The outer range includes nested tags. For a tagged Claude paste the host
// repeats its ID on the closing line. A mismatched close is ambiguous.
fn wrappers(text: &str) -> Option<Vec<Range<usize>>> {
    let mut masked = Vec::new();
    let mut stack: Vec<(&str, &str)> = Vec::new();
    let mut start = 0;
    let mut pos = 0;
    while let Some(found) = text[pos..].find('<') {
        let at = pos + found;
        let tail = &text[at + 1..];
        let closing = tail.starts_with('/');
        let body = tail.strip_prefix('/').unwrap_or(tail);
        let len = body
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(c))
            .count();
        if !body.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || !body[len..].starts_with(|c: char| c.is_whitespace() || matches!(c, '>' | '/'))
                && len != body.len()
        {
            pos = at + 1;
            continue;
        }
        if stack.is_empty() {
            start = at;
        }
        let name = &body[..len];
        // The ID delimits an opaque paste. Source code inside it may contain
        // unmatched tags or generic type parameters.
        if name != "pasted_content"
            && stack
                .last()
                .is_some_and(|(open, attrs)| *open == "pasted_content" && !attrs.is_empty())
        {
            pos = at + 1;
            continue;
        }
        let Some(end) = tag_end(&body[len..]) else {
            masked.push(start..text.len());
            return Some(masked);
        };
        let attrs = body[len..len + end].trim();
        pos = at + 1 + usize::from(closing) + len + end + 1;
        if closing {
            let (open, prev_attrs) = stack.pop()?;
            if name != open
                || (!attrs.is_empty() || name == "pasted_content") && attrs != prev_attrs
            {
                return None;
            }
        } else if !attrs.ends_with('/') {
            stack.push((name, attrs));
        }
        if stack.is_empty() {
            masked.push(start..pos);
        }
    }
    if !stack.is_empty() {
        masked.push(start..text.len());
    }
    Some(masked)
}

fn tag_end(body: &str) -> Option<usize> {
    let mut quoted = None;
    for (pos, ch) in body.bytes().enumerate() {
        match quoted {
            Some(delimiter) if delimiter == ch => quoted = None,
            None if matches!(ch, b'\'' | b'"') => quoted = Some(ch),
            None if ch == b'>' => return Some(pos),
            _ => {}
        }
    }
    None
}

fn list_body(mut line: &str) -> &str {
    while let Some((marker, rest)) = line.split_once([' ', '\t']) {
        let ordered = marker.strip_suffix(['.', ')']).is_some_and(|n| {
            !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit())
        });
        if !matches!(marker, "-" | "+" | "*") && !ordered {
            break;
        }
        line = rest.trim_start_matches([' ', '\t']);
    }
    line
}

fn markdown_lines(text: &str, tags: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut masked = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut in_blockquote = false;
    let mut start = 0;
    while start < text.len() {
        let rest = &text[start..];
        let content_len = rest.find(['\r', '\n']).unwrap_or(rest.len());
        let ending = if rest[content_len..].starts_with("\r\n") {
            2
        } else {
            usize::from(content_len < rest.len())
        };
        let end = start + content_len + ending;
        let line = &text[start..end];
        let trimmed = line.trim_start_matches([' ', '\t']);
        let marker_pos = end - trimmed.len();
        let next = tags.partition_point(|tag| tag.end <= marker_pos);
        if tags.get(next).is_none_or(|tag| !tag.contains(&marker_pos)) {
            let body = list_body(trimmed);
            let marker = body.as_bytes().first().copied();
            let width = body.bytes().take_while(|b| Some(*b) == marker).count();
            let fence_marker = matches!(marker, Some(b'`' | b'~')) && width >= 3;
            let indented = line.starts_with("    ") || line.starts_with('\t');
            let blockquote = trimmed.starts_with('>') || body.starts_with('>');
            let suppressed = if let Some((kind, min)) = fence {
                if !indented
                    && trimmed == body
                    && marker == Some(kind)
                    && width >= min
                    && body[width..].trim().is_empty()
                {
                    fence = None;
                }
                true
            } else if blockquote || in_blockquote && !trimmed.trim().is_empty() {
                in_blockquote = true; // Markdown allows unmarked paragraph continuation.
                true
            } else {
                in_blockquote = false;
                if fence_marker && !indented {
                    fence = marker.map(|kind| (kind, width));
                }
                fence_marker || indented
            };
            if suppressed {
                masked.push(start..end);
            }
        } else if fence.is_some() || in_blockquote {
            masked.push(start..end);
        }
        start = end;
    }
    masked
}

#[derive(Clone, Copy)]
enum Delimiter {
    Quotation(char, usize),
    Backticks(usize),
}

fn unquoted_match(
    text: &str,
    needle: &str,
    allowed: Range<usize>,
    state: &mut Option<Delimiter>,
) -> Option<usize> {
    let find = |start: usize, end: usize| {
        let start = start.max(allowed.start);
        text.get(start..end.min(allowed.end))?
            .find(needle)
            .map(|at| start + at)
    };
    let mut chars = text.char_indices().peekable();
    let mut plain = 0;
    while let Some((i, c)) = chars.next() {
        let mut end = i + c.len_utf8();
        let before = text[..i].chars().next_back();
        let after = chars.peek().map(|(_, next)| *next);
        let in_word =
            before.is_some_and(char::is_alphanumeric) && after.is_some_and(char::is_alphanumeric);
        let mut ticks = 0;
        if c == '`' {
            ticks = 1;
            while chars.next_if(|(_, next)| *next == '`').is_some() {
                ticks += 1;
            }
            end = i + ticks;
        }
        let close = match c {
            '"' | '“' => Some(if c == '“' { '”' } else { '"' }),
            '\'' if !before.is_some_and(char::is_alphanumeric) => Some('\''),
            '‘' => Some('’'),
            '«' => Some('»'),
            '「' => Some('」'),
            '『' => Some('』'),
            _ => None,
        };
        match *state {
            None if close.is_some() || ticks > 0 => {
                if let Some(found) = find(plain, i) {
                    return Some(found);
                }
                *state = close
                    .map(|end| Delimiter::Quotation(end, 1))
                    .or(Some(Delimiter::Backticks(ticks)));
            }
            Some(Delimiter::Backticks(n)) if n == ticks => {
                *state = None;
                plain = end;
            }
            Some(Delimiter::Quotation(end_char, depth))
                if c == end_char && !(matches!(c, '\'' | '’') && in_word) =>
            {
                if text[..i]
                    .bytes()
                    .rev()
                    .take_while(|b| *b == b'\\')
                    .count()
                    .is_multiple_of(2)
                {
                    *state = (depth > 1).then(|| Delimiter::Quotation(end_char, depth - 1));
                    plain = end;
                }
            }
            Some(Delimiter::Quotation(end_char, depth))
                if close == Some(end_char) && c != end_char =>
            {
                *state = Some(Delimiter::Quotation(end_char, depth + 1));
            }
            _ => {}
        }
    }
    state.is_none().then(|| find(plain, text.len())).flatten()
}

#[cfg(test)]
mod tests {
    use super::{exact_range, exact_range_in};

    #[test]
    fn search_windows_preserve_native_offsets_and_original_quote_boundaries() {
        let text = "Use café. They said “Use café.” Use café.";
        let quote = "Use café.";
        let quoted = text.find('“').unwrap() + '“'.len_utf8();
        let last = text.rfind(quote).unwrap();
        assert_eq!(
            exact_range_in(text, quote, quoted..quoted + quote.len()),
            None
        );
        assert_eq!(
            exact_range_in(text, quote, quoted..text.len()),
            Some(last..text.len())
        );
        assert_eq!(exact_range_in(text, quote, last..text.len() - 1), None);
    }

    #[test]
    fn selects_the_later_unquoted_utf8_occurrence() {
        let text = "Résumé “Use café.” Then use this: Use café.";
        let quote = "Use café.";
        let start = "Résumé “Use café.” Then use this: ".len();
        assert_eq!(exact_range(text, quote), Some(start..start + quote.len()));
        assert!(exact_range(text, "Résumé Use café.").is_none());
        assert!(exact_range(text, " ").is_none());
    }

    #[test]
    fn preserves_multiline_prose_and_exact_bytes() {
        let text = "Don't squash\tthese\r\nwords: 会議.";
        assert_eq!(exact_range(text, text), Some(0..text.len()));
        assert!(exact_range(text, "these words").is_none());
    }

    #[test]
    fn excludes_fenced_code_and_lazy_blockquote_continuations() {
        for text in [
            "> line one\nlazy quote\n\nProceed.",
            "~~~rust\nlazy quote\n~~~~\nProceed.",
            "````\n```\nlazy quote\n````\nProceed.",
            "    lazy quote\nProceed.",
        ] {
            assert!(exact_range(text, "lazy quote").is_none());
            assert_eq!(
                exact_range(text, "Proceed."),
                Some(text.len() - 8..text.len())
            );
        }
        assert!(exact_range("```\nstill inside", "still inside").is_none());
    }

    #[test]
    fn pasted_and_harness_tags_preserve_only_prose_outside_them() {
        let text = "Before <pasted_content id=\"1\">copied\n<system-reminder>more</system-reminder>\n</pasted_content id=\"1\"> After";
        assert_eq!(exact_range(text, "Before"), Some(0..6));
        assert_eq!(exact_range(text, "After"), Some(text.len() - 5..text.len()));
        for blocked in ["copied", "more", "Before  After", "copied\n"] {
            assert!(exact_range(text, blocked).is_none());
        }
        for malformed in [
            "<paste><quote>mixed</paste> unreliable",
            "<pasted_content id=\"x\">data</pasted_content id=\"y\"> unreliable",
            "Owner line. <system-reminder>unreliable",
            "<pasted_content id=\"a\" unreliable",
        ] {
            assert!(exact_range(malformed, "unreliable").is_none());
        }
    }

    #[test]
    fn honors_quoted_tag_attributes_and_nested_markdown_containers() {
        for text in [
            "<note prompt=\"x/>y\">decoy</note> Keep this.",
            "1. > start\rhidden decoy\r\rKeep this.",
            "+ ~~~rust\n  decoy\n  ~~~\nKeep this.",
        ] {
            assert!(exact_range(text, "decoy").is_none(), "{text}");
            assert_eq!(
                exact_range(text, "Keep this."),
                Some(text.len() - 10..text.len()),
                "{text}"
            );
        }
        assert!(exact_range("<note prompt=\"x/>y\">decoy", "decoy").is_none());
        let source = "<pasted_content id=\"2\">type List<T>; <tag attr=\"unfinished</pasted_content id=\"2\"> Keep this.";
        assert_eq!(
            exact_range(source, "Keep this."),
            Some(source.len() - 10..source.len())
        );
        assert!(exact_range(source, "List<T>").is_none());
    }

    #[test]
    fn quote_boundaries_hold_across_lines_and_other_masks() {
        for text in [
            "He said \"one\ntwo words\". End.",
            "He said “one “two” words”. End.",
            "He said 'one two words'. End.",
            "He said ‘don't use two words’. End.",
            "An inline `two words` snippet. End.",
            "He said “one <paste>”</paste> two words”. End.",
            "He said \"Still \\\"two words\\\" here\". End.",
        ] {
            assert!(exact_range(text, "words").is_none(), "{text}");
            assert_eq!(exact_range(text, "End."), Some(text.len() - 4..text.len()));
        }
        assert!(exact_range("An unclosed “two words", "two words").is_none());
    }
}
