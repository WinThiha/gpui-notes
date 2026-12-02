use markdown::{ParseOptions, mdast::Node, to_mdast};
use std::ops::Range;

pub struct NoteTask {
    pub label: String,
    pub checked: bool,
    pub marker: Range<usize>,
    pub line: Range<usize>,
    pub item: Range<usize>,
    pub marker_end: usize,
    pub blockquote_depth: usize,
    pub list_id: Option<usize>,
}

pub fn index(text: &str) -> Vec<NoteTask> {
    let mut options = ParseOptions::gfm();
    options.constructs.math_flow = true;
    options.constructs.math_text = true;
    let mut tasks = Vec::new();
    let mut next_list = 0;
    if let Ok(root) = to_mdast(text, &options) {
        collect(&root, text, None, &mut next_list, &mut tasks);
    }
    tasks
}

fn collect(
    node: &Node,
    text: &str,
    current_list: Option<(usize, bool)>,
    next_list: &mut usize,
    tasks: &mut Vec<NoteTask>,
) {
    let child_list = match node {
        Node::List(list) => {
            let id = *next_list;
            *next_list += 1;
            Some((id, list.ordered))
        }
        _ => None,
    };

    if let Node::ListItem(item) = node
        && let Some(checked) = item.checked
        && let Some(position) = &item.position
        && let Some(paragraph) = item
            .children
            .iter()
            .find(|n| matches!(n, Node::Paragraph(_)))
        && let Some(paragraph_position) = paragraph.position()
    {
        let from = item
            .children
            .iter()
            .take_while(|n| !matches!(n, Node::Paragraph(_)))
            .last()
            .and_then(Node::position)
            .map_or(position.start.offset, |p| p.end.offset);
        let source = &text[from..paragraph_position.end.offset];
        if let Some(open) = source.find('[')
            && let Some(close) = source[open..].find(']')
        {
            let start = from + open;
            let marker = start..start + close + 1;
            let line_start = text[..start].rfind(['\r', '\n']).map_or(0, |i| i + 1);
            let line_end = text[start..]
                .find(['\r', '\n'])
                .map_or(text.len(), |i| start + i);

            let raw_start = position.start.offset.min(text.len());
            let item_line_start = text[..raw_start].rfind(['\r', '\n']).map_or(0, |i| i + 1);
            let leading_prefix = &text[item_line_start..raw_start];
            let valid_prefix = leading_prefix
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t' | b'>'));
            let mut blockquote_depth = 0;
            let mut bq_end = 0;
            let mut has_bq_tab = false;
            if valid_prefix {
                for (idx, &b) in leading_prefix.as_bytes().iter().enumerate() {
                    if b == b'>' {
                        blockquote_depth += 1;
                        bq_end = idx + 1;
                        if leading_prefix.as_bytes().get(bq_end) == Some(&b'\t') {
                            has_bq_tab = true;
                        }
                    }
                }
                if blockquote_depth > 0 && leading_prefix.as_bytes().get(bq_end) == Some(&b' ') {
                    bq_end += 1;
                }
            }
            let item_start = if valid_prefix && !has_bq_tab {
                item_line_start + bq_end
            } else {
                raw_start
            };
            let mut item_end = position.end.offset.min(text.len());
            while item_end > item_start && matches!(text.as_bytes()[item_end - 1], b'\r' | b'\n') {
                item_end -= 1;
            }
            let clean_end = item_end == text.len()
                || matches!(text.as_bytes()[item_end], b'\r' | b'\n');

            let (list_id, marker_end) = if valid_prefix
                && !has_bq_tab
                && clean_end
                && item_start <= marker.start
                && marker.end <= item_end
            {
                match current_list {
                    Some((id, true)) => {
                        let digits = text[raw_start..]
                            .bytes()
                            .take_while(|b| b.is_ascii_digit())
                            .count();
                        let delim_pos = raw_start + digits;
                        let has_delim = text
                            .as_bytes()
                            .get(delim_pos)
                            .is_some_and(|b| matches!(b, b'.' | b')'));
                        let end = delim_pos + 1;
                        if digits > 0 && has_delim && end < marker.start {
                            (Some(id), end)
                        } else {
                            (None, raw_start)
                        }
                    }
                    Some((id, false)) => {
                        let has_bullet = text
                            .as_bytes()
                            .get(raw_start)
                            .is_some_and(|b| matches!(b, b'-' | b'*' | b'+'));
                        let end = raw_start + 1;
                        if has_bullet && end < marker.start {
                            (Some(id), end)
                        } else {
                            (None, raw_start)
                        }
                    }
                    None => (None, raw_start),
                }
            } else {
                (None, raw_start)
            };

            tasks.push(NoteTask {
                label: task_label(paragraph),
                checked,
                marker,
                line: line_start..line_end,
                item: item_start..item_end,
                marker_end,
                blockquote_depth,
                list_id,
            });
        }
    }
    if let Some(children) = node.children() {
        for child in children {
            collect(child, text, child_list, next_list, tasks);
        }
    }
}

fn task_label(paragraph: &Node) -> String {
    let mut text = String::new();
    append_task_text(paragraph, &mut text);
    let label = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() {
        "Untitled task".to_owned()
    } else {
        label
    }
}

fn append_task_text(node: &Node, text: &mut String) {
    match node {
        Node::Image(image) => text.push_str(&image.alt),
        Node::ImageReference(image) => text.push_str(&image.alt),
        _ => {
            if let Some(children) = node.children() {
                for child in children {
                    append_task_text(child, text);
                }
            } else {
                text.push_str(&node.to_string());
            }
        }
    }
}
