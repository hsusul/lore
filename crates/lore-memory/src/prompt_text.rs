//! Extract the text a person typed from a prompt that may include host output.

/// How a continued Claude Code session opens: a summary the harness wrote.
const CONTINUED: &str = "This session is being continued";

/// How user turns open that the harness wrote, not the person: an interrupt
/// notice, the text of a skill being loaded, a message relayed from another
/// agent session, and the notes the host app writes around a usage limit:
/// one asking to carry on once it has reset, written in the first person,
/// a bracketed grace-period notice, and a bracketed notice that the earlier
/// ones no longer apply.
const NOT_THE_PERSON: &[&str] = &[
    "[Request interrupted",
    "Base directory for this skill",
    "Another Claude session sent a message",
    "I hit my usage limit while you were working",
    "[Usage limit reached",
    "[Earlier usage-limit notes",
];

/// Whether a user turn is text the harness wrote, not the person: a
/// continued session's summary, a loaded or re-invoked skill, an interrupt
/// notice, a relayed message, an image with no words, or a `<...>` block
/// such as pasted content or a system reminder.
#[must_use]
pub fn is_harness_text(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with('<')
        || text.starts_with(REINVOKED)
        || text.starts_with(CONTINUED)
        || NOT_THE_PERSON.iter().any(|p| text.starts_with(p))
        || is_bare_image(text)
}

/// The words the person wrote in `raw`, a user turn as the agent recorded
/// or sent it: the words after a slash
/// command, or the text without harness blocks such as `<system-reminder>`
/// or `<task-notification>`. `None` when nothing is left or what is left is
/// harness text ([`is_harness_text`]).
#[must_use]
pub fn persons_words(raw: &str) -> Option<String> {
    let text = command_args(raw).unwrap_or_else(|| strip_harness(raw));
    let text = text.trim();
    (!text.is_empty() && !is_harness_text(text)).then(|| text.to_owned())
}

/// A turn that is only image placeholders, such as `[Image #1] [Image #2]`.
fn is_bare_image(text: &str) -> bool {
    let mut rest = text.trim();
    if rest.is_empty() {
        return false;
    }
    while let Some(after) = rest.strip_prefix("[Image") {
        let Some(end) = after.find(']') else {
            return false;
        };
        rest = after[end + 1..].trim_start();
    }
    rest.is_empty()
}

/// How Claude Code wraps text the person pasted into a turn:
/// `<pasted_content id="...">`, closed by `</pasted_content id="...">`.
const PASTED: &str = "pasted_content";

/// `text` without the blocks an agent harness injects into a turn, such as
/// `<command-name>`, `<command-args>`, `<system-reminder>`, and
/// `<local-command-stdout>`: any `<name>...</name>` whose name is lowercase
/// words joined by hyphens. Other markup, like `<div>`, stays. A pasted
/// block ([`PASTED`]) goes too, so the words the person typed before or
/// after it are read on their own; a turn that is only pasted text is kept
/// whole, as harness text, since nothing in it was typed.
pub(crate) fn strip_harness(text: &str) -> String {
    let stripped = strip_blocks(text, true);
    if stripped.trim().is_empty() && text.contains(PASTED) {
        strip_blocks(text, false)
    } else {
        stripped
    }
}

/// [`strip_harness`], with pasted blocks stripped only when `pastes`.
fn strip_blocks(text: &str, pastes: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || *b == b'-' || *b == b'_')
            .count();
        let name = &after[..name_len];
        let end = if name.contains('-') && after[name_len..].starts_with('>') {
            find_close_tag(&after[name_len + 1..], name)
                .map(|pos| (name_len + 1 + pos, name.len() + 3))
        } else if pastes && name == PASTED {
            pasted_end(&after[name_len..]).map(|end| (name_len + end, 0))
        } else {
            None
        };
        match end {
            Some((end_pos, close_len)) => {
                out.push_str(&rest[..open]);
                out.push(' ');
                rest = &after[end_pos + close_len..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The words the person typed after a slash command or skill in Claude Code,
/// which stores `/name some words` as a `<command-message>` echo, a
/// `<command-name>`, and the words in `<command-args>`. Only those words are
/// the person's: the echo, the name, and anything the harness put in the
/// same turn after them, such as a loaded skill's text, are not. `None` when
/// the turn is not a command or the command had no words after it.
pub(crate) fn command_args(raw: &str) -> Option<String> {
    if !raw.contains("<command-name>") {
        return None;
    }
    let (_, after) = raw.split_once("<command-args>")?;
    let (args, _) = after.split_once("</command-args>")?;
    let args = args.trim();
    (!args.is_empty()).then(|| args.to_owned())
}

/// Where a pasted block ends in `rest`, the text after its tag's name: past
/// the `>` of its closing tag, `</pasted_content>` or one with attributes
/// such as `</pasted_content id="...">`. `None` when the opening tag or the
/// block is not closed.
fn pasted_end(rest: &str) -> Option<usize> {
    if !rest.starts_with(['>', ' ']) {
        return None;
    }
    let body = rest.find('>')? + 1;
    let close = format!("</{PASTED}");
    let mut from = body;
    loop {
        let at = from + rest[from..].find(&close)?;
        let tail = &rest[at + close.len()..];
        if tail.starts_with(['>', ' ']) {
            return Some(at + close.len() + tail.find('>')? + 1);
        }
        from = at + close.len();
    }
}

fn find_close_tag(haystack: &str, name: &str) -> Option<usize> {
    let mut search = haystack;
    let mut offset = 0;
    while let Some(pos) = search.find("</") {
        let tag_start = pos + 2;
        let candidate = &search[tag_start..];
        if candidate.starts_with(name) && candidate[name.len()..].starts_with('>') {
            return Some(offset + pos);
        }
        let advance = tag_start;
        offset += advance;
        search = &search[advance..];
    }
    None
}

/// How Claude Code opens the user turn it writes when a skill already loaded
/// in the session is invoked again. The harness wrote it, not the person.
pub(crate) const REINVOKED: &str = "(Re-invocation of /";

#[cfg(test)]
mod tests {
    use super::persons_words;

    #[test]
    fn persons_words_drops_what_the_host_wrote() {
        for raw in [
            "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n\
             <summary>Agent finished</summary>\n</task-notification>",
            "<system-reminder>a PR is open</system-reminder>\n  ",
            "<local-command-stdout>ok</local-command-stdout>",
            "I hit my usage limit while you were working, carry on from there.",
            "",
        ] {
            assert_eq!(persons_words(raw), None, "{raw}");
        }
        assert_eq!(
            persons_words(
                "<task-notification><task-id>a1</task-id></task-notification>\n\
                 retry the migration"
            )
            .as_deref(),
            Some("retry the migration")
        );
        assert_eq!(
            persons_words("no, use pnpm not npm").as_deref(),
            Some("no, use pnpm not npm")
        );
    }

    #[test]
    fn slash_command_keeps_its_typed_arguments() {
        let prompt = "<command-name>/review</command-name><command-args> retry the migration \
            </command-args><system-reminder>host output</system-reminder>";
        assert_eq!(
            persons_words(prompt).as_deref(),
            Some("retry the migration")
        );
        assert_eq!(
            persons_words("<command-name>/review</command-name><command-args></command-args>"),
            None
        );
    }

    #[test]
    fn pasted_text_is_excluded_from_the_typed_words() {
        let paste = "<pasted_content id=\"1\">copied text</pasted_content id=\"1\">";
        assert_eq!(persons_words(paste), None);
        assert_eq!(
            persons_words(&format!("{paste} retry the migration")).as_deref(),
            Some("retry the migration")
        );
    }
}
