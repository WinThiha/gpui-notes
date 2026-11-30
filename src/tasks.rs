use markdown::{ParseOptions, mdast::Node, to_mdast};
use std::ops::Range;

pub struct NoteTask {
    pub label: String,
    pub checked: bool,
    pub marker: Range<usize>,
    pub line: Range<usize>,
}

pub fn index(text: &str) -> Vec<NoteTask> {
    let mut options = ParseOptions::gfm();
    options.constructs.math_flow = true;
    options.constructs.math_text = true;
    let mut tasks = Vec::new();
    if let Ok(root) = to_mdast(text, &options) {
        collect(&root, text, &mut tasks);
    }
    tasks
}

fn collect(node: &Node, text: &str, tasks: &mut Vec<NoteTask>) {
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
            let line_start = text[..start].rfind(['\r', '\n']).map_or(0, |i| i + 1);
            let line_end = text[start..]
                .find(['\r', '\n'])
                .map_or(text.len(), |i| start + i);
            tasks.push(NoteTask {
                label: task_label(paragraph),
                checked,
                marker: start..start + close + 1,
                line: line_start..line_end,
            });
        }
    }
    if let Some(children) = node.children() {
        for child in children {
            collect(child, text, tasks);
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
