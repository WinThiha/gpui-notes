use markdown::{ParseOptions, mdast::Node, to_mdast};
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Open,
    Done,
    Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SimpleDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl SimpleDate {
    pub fn parse(s: &str) -> Option<Self> {
        let [a, b, c, d, b'-', e, f, b'-', g, h] = *s.as_bytes() else {
            return None;
        };
        if ![a, b, c, d, e, f, g, h].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let year = s[..4].parse().ok()?;
        let month = s[5..7].parse().ok()?;
        let day = s[8..].parse().ok()?;
        let max_day = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            _ => return None,
        };
        (year > 0 && (1..=max_day).contains(&day)).then_some(Self { year, month, day })
    }

    pub fn format(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// The current civil date in UTC.
    pub fn today() -> Self {
        let days = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => (elapsed.as_secs() / 86_400) as i64,
            Err(error) => {
                let elapsed = error.duration();
                -((elapsed.as_secs() / 86_400) as i64)
                    - i64::from(elapsed.as_secs() % 86_400 != 0 || elapsed.subsec_nanos() != 0)
            }
        };
        Self::from_epoch_days(days)
    }

    pub fn add_days(self, days: i32) -> Self {
        // Count from March so the leap day falls at the end of the year.
        let month = i64::from(self.month);
        let year = i64::from(self.year) - i64::from(month <= 2);
        let era = year.div_euclid(400);
        let year_of_era = year.rem_euclid(400);
        let march_month = (month + 9) % 12;
        let day_of_year = (153 * march_month + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        Self::from_epoch_days(era * 146_097 + day_of_era - 719_468 + i64::from(days))
    }

    fn from_epoch_days(days: i64) -> Self {
        // Shift the Unix epoch to the Gregorian 400-year cycle starting in March.
        let days = days + 719_468;
        let era = days.div_euclid(146_097);
        let day_of_era = days.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let march_month = (5 * day_of_year + 2) / 153;
        let day = day_of_year - (153 * march_month + 2) / 5 + 1;
        let month = (march_month + 2) % 12 + 1;
        let year = era * 400 + year_of_era + i64::from(month <= 2);
        Self {
            year: year as i32,
            month: month as u8,
            day: day as u8,
        }
    }
}

pub struct NoteTask {
    pub label: String,
    pub checked: bool,
    pub status: TaskStatus,
    pub defer: Option<SimpleDate>,
    pub due: Option<SimpleDate>,
    pub(crate) defer_tokens: Vec<Range<usize>>,
    pub marker: Range<usize>,
    pub line: Range<usize>,
    pub item: Range<usize>,
    pub marker_end: usize,
    pub blockquote_depth: usize,
    pub list_id: Option<usize>,
}

impl NoteTask {
    pub fn is_open(&self) -> bool {
        self.status == TaskStatus::Open
    }

    pub fn is_done(&self) -> bool {
        self.status == TaskStatus::Done
    }

    pub fn is_dropped(&self) -> bool {
        self.status == TaskStatus::Dropped
    }

    pub fn is_deferred(&self, today: SimpleDate) -> bool {
        self.is_open() && self.defer.is_some_and(|date| date > today)
    }

    pub fn is_active_open(&self, today: SimpleDate) -> bool {
        self.is_open() && !self.is_deferred(today)
    }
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
        && let Some(position) = &item.position
        && let Some(paragraph) = item
            .children
            .iter()
            .find(|n| matches!(n, Node::Paragraph(_)))
        && let Some(paragraph_position) = paragraph.position()
        && let Some(status) = task_status(
            item.checked,
            &text[paragraph_position.start.offset..paragraph_position.end.offset],
        )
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

            let (label, defer, due, defer_tokens) = task_label(
                paragraph,
                text,
                marker.end,
                line_end,
                item.checked.is_none(),
            );
            tasks.push(NoteTask {
                label,
                checked: status == TaskStatus::Done,
                status,
                defer,
                due,
                defer_tokens,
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

fn task_status(checked: Option<bool>, paragraph: &str) -> Option<TaskStatus> {
    match checked {
        Some(true) => Some(TaskStatus::Done),
        Some(false) => Some(TaskStatus::Open),
        // GFM requires a label. Keep bare markers addressable after status or date edits.
        None => match paragraph.trim_end_matches([' ', '\t']) {
            "[ ]" => Some(TaskStatus::Open),
            "[x]" | "[X]" => Some(TaskStatus::Done),
            "[-]" => Some(TaskStatus::Dropped),
            body if body.starts_with("[-] ") || body.starts_with("[-]\t") => {
                Some(TaskStatus::Dropped)
            }
            _ => None,
        },
    }
}

pub(crate) fn date_token(token: &str, key: &str) -> Option<SimpleDate> {
    let (name, value) = token.split_once(':')?;
    name.eq_ignore_ascii_case(key).then_some(())?;
    SimpleDate::parse(value)
}

fn find_raw_date_token(
    text: &str,
    raw_start: usize,
    raw_end: usize,
    tail_start: usize,
    line_end: usize,
    word: &str,
) -> Option<Range<usize>> {
    if raw_start >= raw_end || word.is_empty() {
        return None;
    }
    let mut offset = raw_start;
    for part in text[raw_start..raw_end].split_inclusive(char::is_whitespace) {
        let token = part.trim_end();
        let tok_end = offset + token.len();
        if token == word {
            let left_ok = offset == tail_start || text[..offset].ends_with(char::is_whitespace);
            let right_ok = tok_end == line_end || text[tok_end..].starts_with(char::is_whitespace);
            if left_ok && right_ok {
                return Some(offset..tok_end);
            }
        }
        offset += part.len();
    }
    None
}

fn task_label(
    paragraph: &Node,
    source: &str,
    tail_start: usize,
    line_end: usize,
    strip_marker: bool,
) -> (
    String,
    Option<SimpleDate>,
    Option<SimpleDate>,
    Vec<Range<usize>>,
) {
    let mut label_buf = String::new();
    let mut defer = None;
    let mut due = None;
    let mut defer_tokens = Vec::new();
    let mut stripped_marker = !strip_marker;

    if let Some(children) = paragraph.children() {
        for child in children {
            if let Node::Text(text_node) = child {
                let mut val = text_node.value.as_str();
                if !stripped_marker {
                    stripped_marker = true;
                    if matches!(val.as_bytes(), [b'[', b' ' | b'x' | b'X' | b'-', b']', ..]) {
                        val = &val[3..];
                    }
                }
                let raw_bounds = text_node.position.as_ref().and_then(|pos| {
                    let start = pos.start.offset.min(source.len()).max(tail_start);
                    let end = pos.end.offset.min(source.len()).min(line_end);
                    (start < end).then_some((start, end))
                });
                if let Some((mut raw_cursor, raw_end)) = raw_bounds {
                    let (first_line, rest) = match val.find(['\r', '\n']) {
                        Some(idx) => (&val[..idx], &val[idx..]),
                        None => (val, ""),
                    };
                    for part in first_line.split_inclusive(char::is_whitespace) {
                        let word = part.trim_end();
                        if let Some(date) = date_token(word, "defer")
                            && let Some(range) = find_raw_date_token(
                                source, raw_cursor, raw_end, tail_start, line_end, word,
                            )
                        {
                            defer.get_or_insert(date);
                            raw_cursor = range.end;
                            defer_tokens.push(range);
                            if part.len() > word.len() {
                                label_buf.push(' ');
                            }
                        } else if let Some(date) = date_token(word, "due")
                            && let Some(range) = find_raw_date_token(
                                source, raw_cursor, raw_end, tail_start, line_end, word,
                            )
                        {
                            due.get_or_insert(date);
                            raw_cursor = range.end;
                            if part.len() > word.len() {
                                label_buf.push(' ');
                            }
                        } else {
                            label_buf.push_str(part);
                        }
                    }
                    label_buf.push_str(rest);
                } else {
                    label_buf.push_str(val);
                }
            } else {
                append_task_text(child, &mut label_buf);
            }
        }
    } else {
        append_task_text(paragraph, &mut label_buf);
    }

    let label = label_buf.split_whitespace().collect::<Vec<_>>().join(" ");
    let label = if label.is_empty() {
        "Untitled task".to_owned()
    } else {
        label
    };
    (label, defer, due, defer_tokens)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_status_dates_and_source_ranges() {
        let text = "> 1. [ ] Draft  DeFeR:2028-02-29 due:2028-03-02\n> 2. [x] Done\n> 3. [-]\tDropped\n> 4. [X] Finished\n> 5. [-]";
        let tasks = index(text);
        assert_eq!(tasks.len(), 5);
        assert_eq!(
            tasks.iter().map(|task| task.status).collect::<Vec<_>>(),
            [
                TaskStatus::Open,
                TaskStatus::Done,
                TaskStatus::Dropped,
                TaskStatus::Done,
                TaskStatus::Dropped
            ]
        );
        assert_eq!(
            tasks.iter().map(|task| task.checked).collect::<Vec<_>>(),
            [false, true, false, true, false]
        );
        let open = &tasks[0];
        assert_eq!(open.label, "Draft");
        assert_eq!(open.defer, SimpleDate::parse("2028-02-29"));
        assert_eq!(open.due, SimpleDate::parse("2028-03-02"));
        assert!(open.is_deferred(SimpleDate::parse("2028-02-28").unwrap()));
        assert!(open.is_active_open(SimpleDate::parse("2028-02-29").unwrap()));
        assert!(tasks[1].is_done());
        let dropped = &tasks[2];
        assert!(dropped.is_dropped());
        assert_eq!(dropped.label, "Dropped");
        assert_eq!(&text[dropped.marker.clone()], "[-]");
        assert_eq!(&text[dropped.line.clone()], "> 3. [-]\tDropped");
        assert_eq!(&text[dropped.item.clone()], "3. [-]\tDropped");
        assert_eq!(&text[dropped.item.start..dropped.marker_end], "3.");
        assert_eq!(dropped.blockquote_depth, 1);
        assert_eq!(dropped.list_id, open.list_id);
        assert_eq!(tasks[4].label, "Untitled task");
    }

    #[test]
    fn strips_only_valid_date_tokens_and_ignores_non_tasks() {
        let tasks = index(
            "- [ ] due:2030-01-01\n- [-] defer:2026-02-29  DUE:2030-01-02 **Keep**\n- [-]joined\n\n`- [-] code`",
        );
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].label, "Untitled task");
        assert_eq!(tasks[1].label, "defer:2026-02-29 Keep");
        assert_eq!(tasks[1].due, SimpleDate::parse("2030-01-02"));
    }

    #[test]
    fn ignores_formatted_and_continuation_line_date_tokens() {
        let text = concat!(
            "- [ ] Document `defer:2027-01-10` syntax\n",
            "- [ ] **defer:2027-01-10** and _due:2027-01-12_\n",
            "- [ ] Follow up with design team\n  defer:2027-01-10\n",
            "- [ ] defer:2027-01-10`code`\n",
            "- [ ] *Keep* defer:2027-01-15 due:2027-01-20\n",
        );
        let tasks = index(text);
        assert_eq!(tasks.len(), 5);

        assert_eq!(tasks[0].label, "Document defer:2027-01-10 syntax");
        assert_eq!(tasks[0].defer, None);
        assert!(tasks[0].defer_tokens.is_empty());

        assert_eq!(tasks[1].label, "defer:2027-01-10 and due:2027-01-12");
        assert_eq!(tasks[1].defer, None);
        assert_eq!(tasks[1].due, None);

        assert_eq!(tasks[2].label, "Follow up with design team defer:2027-01-10");
        assert_eq!(tasks[2].defer, None);
        assert!(tasks[2].defer_tokens.is_empty());

        assert_eq!(tasks[3].label, "defer:2027-01-10code");
        assert_eq!(tasks[3].defer, None);

        assert_eq!(tasks[4].label, "Keep");
        assert_eq!(tasks[4].defer, SimpleDate::parse("2027-01-15"));
        assert_eq!(tasks[4].due, SimpleDate::parse("2027-01-20"));
        assert_eq!(tasks[4].defer_tokens.len(), 1);
        assert_eq!(&text[tasks[4].defer_tokens[0].clone()], "defer:2027-01-15");
    }

    #[test]
    fn parses_strict_dates_and_crosses_calendar_boundaries() {
        for invalid in [
            "2028-2-09",
            "2028-02-9",
            "2028-02-30",
            "1900-02-29",
            "2028-00-12",
            "2028-13-01",
            "2028-12-00",
            "2028-12-01 ",
            "+028-12-01",
            "２０２８-01-01",
        ] {
            assert_eq!(SimpleDate::parse(invalid), None, "{invalid}");
        }
        let leap = SimpleDate::parse("2000-02-29").unwrap();
        assert_eq!(leap.add_days(-1).format(), "2000-02-28");
        assert_eq!(leap.add_days(1).format(), "2000-03-01");
        assert_eq!(leap.add_days(307).format(), "2001-01-01");
        assert_eq!(SimpleDate::from_epoch_days(0).format(), "1970-01-01");
        assert_eq!(SimpleDate::from_epoch_days(-1).format(), "1969-12-31");
    }
}
