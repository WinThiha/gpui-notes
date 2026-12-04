//! VS Code style line commands, as pure functions over the note text.
//! Offsets are UTF-8 byte offsets; `sel` is the current selection.

use std::ops::Range;

/// Replace `range` with `text`, then select `select`.
pub struct Edit {
    pub range: Range<usize>,
    pub text: String,
    pub select: Range<usize>,
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(text: &str, pos: usize) -> usize {
    text[pos..].find('\n').map_or(text.len(), |i| pos + i)
}

/// The whole lines touched by the selection, without the final newline.
fn block(text: &str, sel: &Range<usize>) -> Range<usize> {
    // A selection that ends at the start of a line does not include that line.
    let end = if sel.end > sel.start && text[..sel.end].ends_with('\n') {
        sel.end - 1
    } else {
        sel.end
    };
    line_start(text, sel.start)..line_end(text, end)
}

pub fn extract_task_lines(text: &str, sel: Range<usize>) -> Vec<String> {
    text[block(text, &sel)]
        .lines()
        .map(|line| {
            let mut body = line.trim();
            let bytes = body.as_bytes();
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            let marker = match bytes {
                [b'-' | b'*' | b'+', ..] => 1,
                _ if digits > 0 && matches!(bytes.get(digits), Some(b'.' | b')')) => digits + 1,
                _ => 0,
            };
            if marker > 0
                && (body.len() == marker || body[marker..].starts_with(char::is_whitespace))
            {
                body = body[marker..].trim_start();
            }
            if matches!(body.as_bytes(), [b'[', b' ' | b'x' | b'X' | b'-', b']', ..])
                && (body.len() == 3 || body[3..].starts_with(char::is_whitespace))
            {
                body = body[3..].trim_start();
            }
            body
        })
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn shift(sel: &Range<usize>, by: isize) -> Range<usize> {
    (sel.start as isize + by) as usize..(sel.end as isize + by) as usize
}

pub fn move_lines_up(text: &str, sel: Range<usize>) -> Option<Edit> {
    let b = block(text, &sel);
    if b.start == 0 {
        return None;
    }
    let prev = line_start(text, b.start - 1)..b.start - 1;
    Some(Edit {
        range: prev.start..b.end,
        text: format!("{}\n{}", &text[b.clone()], &text[prev.clone()]),
        select: shift(&sel, -(prev.len() as isize + 1)),
    })
}

pub fn move_lines_down(text: &str, sel: Range<usize>) -> Option<Edit> {
    let b = block(text, &sel);
    if b.end == text.len() {
        return None;
    }
    let next = b.end + 1..line_end(text, b.end + 1);
    Some(Edit {
        range: b.start..next.end,
        text: format!("{}\n{}", &text[next.clone()], &text[b.clone()]),
        select: shift(&sel, next.len() as isize + 1),
    })
}

/// Duplicate the selected lines. The cursor stays on the upper copy when
/// `up` is set and moves to the lower copy otherwise.
pub fn copy_lines(text: &str, sel: Range<usize>, up: bool) -> Edit {
    let b = block(text, &sel);
    let copy = format!("\n{}", &text[b.clone()]);
    let select = if up { sel } else { shift(&sel, copy.len() as isize) };
    Edit {
        range: b.end..b.end,
        text: copy,
        select,
    }
}

pub fn delete_lines(text: &str, sel: Range<usize>) -> Edit {
    let b = block(text, &sel);
    let (range, cursor) = if b.end < text.len() {
        (b.start..b.end + 1, b.start)
    } else if b.start > 0 {
        (b.start - 1..b.end, line_start(text, b.start - 1))
    } else {
        (b.clone(), 0)
    };
    Edit {
        range,
        text: String::new(),
        select: cursor..cursor,
    }
}

/// The selected lines including the trailing newline (Ctrl+L).
pub fn select_lines(text: &str, sel: Range<usize>) -> Range<usize> {
    let b = block(text, &sel);
    b.start..(b.end + 1).min(text.len())
}

pub fn insert_line(text: &str, sel: Range<usize>, above: bool) -> Edit {
    let b = block(text, &sel);
    let (at, cursor) = if above { (b.start, b.start) } else { (b.end, b.end + 1) };
    Edit {
        range: at..at,
        text: "\n".to_string(),
        select: cursor..cursor,
    }
}

pub fn make_task(text: &str, sel: Range<usize>) -> Option<Edit> {
    let selected = block(text, &sel);
    if !text[selected.clone()].contains('\n') {
        return make_line_task(text, selected.start);
    }

    let mut updated = text.to_owned();
    let mut end = selected.end;
    let mut start = selected.start;
    for line in text[selected.clone()].split('\n') {
        let mut next = start + line.len() + 1;
        if !line.trim().is_empty()
            && let Some(edit) = make_line_task(&updated, start)
        {
            next = next - edit.range.len() + edit.text.len();
            end = end - edit.range.len() + edit.text.len();
            updated.replace_range(edit.range, &edit.text);
        }
        start = next;
    }
    let selection = selected.start..end;
    (updated != text).then(|| Edit {
        range: selected,
        text: updated[selection.clone()].to_owned(),
        select: selection,
    })
}

fn make_line_task(text: &str, start: usize) -> Option<Edit> {
    let end = line_end(text, start);
    let line = text[start..end].trim_end_matches('\r');
    let mut body = line.trim_start_matches([' ', '\t']);
    while let Some(quoted) = body.strip_prefix('>') {
        body = quoted.trim_start_matches([' ', '\t']);
    }
    let prefix = &line[..line.len() - body.len()];
    let quote_prefix = prefix.trim_end_matches([' ', '\t']);
    // Preserve a paragraph break after a task captured on a blank line.
    let separator = if body.is_empty()
        && end < text.len()
        && !text[end + 1..line_end(text, end + 1)]
            .trim_matches([' ', '\t', '\r', '>'])
            .is_empty()
    {
        Some(if text[..end].ends_with('\r') {
            "\r\n"
        } else {
            "\n"
        })
    } else {
        None
    };
    let bytes = body.as_bytes();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    let list_marker = match bytes {
        [b'-' | b'+' | b'*', ..] => 1,
        _ if (1..=9).contains(&digits) && matches!(bytes.get(digits), Some(b'.' | b')')) => {
            digits + 1
        }
        _ => 0,
    };
    let insert = if list_marker > 0 && body.len() == list_marker {
        body = "";
        " [ ] "
    } else if list_marker > 0 && body[list_marker..].starts_with([' ', '\t']) {
        body = body[list_marker..].trim_start_matches([' ', '\t']);
        if matches!(
            body.as_bytes(),
            [b'[', b' ' | b'\t' | b'x' | b'X', b']', ..]
        ) && (body.len() == 3 || body[3..].starts_with([' ', '\t']))
        {
            return None;
        }
        "[ ] "
    } else {
        "- [ ] "
    };
    let at = start + line.len() - body.len();
    let task_edit = |range: Range<usize>, mut replacement: String| {
        let cursor = range.start + replacement.len();
        if let Some(newline) = separator {
            replacement.push_str(newline);
            replacement.push_str(quote_prefix);
        }
        Edit {
            range,
            text: replacement,
            select: cursor..cursor,
        }
    };

    let edit = task_edit(at..at, insert.into());
    let indent = &prefix[quote_prefix.len()..];
    let indented_blank =
        insert == "- [ ] " && body.is_empty() && (indent.len() >= 4 || indent.contains('\t'));
    let ordered = start > 0 && digits > 0 && insert != "- [ ] " && &bytes[..digits] != b"1";
    if (indented_blank || ordered) && !indexes_task(text, &edit, body.is_empty()) {
        let (range, replacement) = if indented_blank {
            // Keep indentation that forms a nested item. Remove it if it forms code instead.
            let quote_end = start + quote_prefix.len() + usize::from(!quote_prefix.is_empty());
            (quote_end..at, insert.to_string())
        } else {
            // An ordered list must start at 1 to interrupt a paragraph.
            let newline = if text[..start].ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let replacement = format!("{quote_prefix}{newline}{}{insert}", &text[start..at]);
            (start..at, replacement)
        };
        let fallback = task_edit(range, replacement);
        if indexes_task(text, &fallback, body.is_empty()) {
            return Some(fallback);
        }
    }
    Some(edit)
}

fn indexes_task(text: &str, edit: &Edit, empty: bool) -> bool {
    let mut probe = text.to_owned();
    probe.replace_range(edit.range.clone(), &edit.text);
    let cursor = edit.select.start;
    if empty {
        // An empty marker becomes a task after the user types its label.
        probe.insert(cursor, 'x');
    }
    crate::tasks::index(&probe)
        .iter()
        .any(|task| task.marker.start == cursor - "[ ] ".len())
}

/// Ctrl+D: with nothing selected, the word under the cursor; otherwise the
/// next occurrence of the selected text, wrapping around.
pub fn next_occurrence(text: &str, sel: Range<usize>) -> Option<Range<usize>> {
    if sel.is_empty() {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let start = text[..sel.start]
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_word(*c))
            .last()
            .map_or(sel.start, |(i, _)| i);
        let end = text[sel.start..]
            .char_indices()
            .find(|(_, c)| !is_word(*c))
            .map_or(text.len(), |(i, _)| sel.start + i);
        return (start < end).then_some(start..end);
    }
    let needle = &text[sel.clone()];
    let found = text[sel.end..]
        .find(needle)
        .map(|i| sel.end + i)
        .or_else(|| text[..sel.start].find(needle))?;
    Some(found..found + needle.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_selected_lines_without_list_or_checkbox_prefixes() {
        let text = "before\r\n - [ ] one \r\n* [X] two\r\n+ three\r\n12. [-] four\r\n[x] five\r\n\r\n- [ ]\r\nafter";
        let start = text.find("one").unwrap();
        let end = text.find("after").unwrap();
        assert_eq!(
            extract_task_lines(text, start..end),
            ["one", "two", "three", "four", "five"]
        );
    }

    #[test]
    fn extracts_current_line_and_keeps_non_marker_prefixes() {
        let text = "-word\n[x]word\n1.partial";
        assert_eq!(extract_task_lines(text, 2..2), ["-word"]);
        assert_eq!(
            extract_task_lines(text, 0..text.len()),
            ["-word", "[x]word", "1.partial"]
        );
    }
}
