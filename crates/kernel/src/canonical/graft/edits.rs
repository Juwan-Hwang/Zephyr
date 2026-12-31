//! Insert fields and sequence items at parser events, without re-emitting any
//! first-answer lines. Validate the resulting tree separately in the caller.
use super::{BTreeMap, BTreeSet, Config, Issue, Value};
use saphyr_parser::{Event, Marker, Parser};
use std::fmt::Write as _;

const MAX_OUTPUT: usize = 10 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Changes {
    pub variants: BTreeMap<usize, Value>,
    pub added: Vec<Value>,
    groups: BTreeSet<usize>,
    names: Vec<Value>,
}

#[derive(Clone, Copy)]
enum Path {
    Root,
    Proxies,
    Proxy(usize),
    Groups,
    Group(usize),
    Members(usize),
    Other,
}

struct Frame {
    path: Path,
    start: Marker,
    sequence: bool,
    index: usize,
    next: Option<Path>,
}

impl Frame {
    fn child(&mut self, event: &Event<'_>) -> Result<Path, Issue> {
        if self.sequence {
            let index = self.index;
            self.index += 1;
            return Ok(match self.path {
                Path::Proxies => Path::Proxy(index),
                Path::Groups => Path::Group(index),
                Path::Root | Path::Proxy(_) | Path::Group(_) | Path::Members(_) | Path::Other => {
                    Path::Other
                }
            });
        }
        if let Some(path) = self.next.take() {
            return Ok(path);
        }
        let Event::Scalar(key, ..) = event else {
            return Err(Issue::Layout);
        };
        self.next = Some(match (self.path, key.as_ref()) {
            (_, "<<") => return Err(Issue::Layout),
            (Path::Root, "proxies") => Path::Proxies,
            (Path::Root, "proxy-groups") => Path::Groups,
            (Path::Group(slot), "proxies") => Path::Members(slot),
            _ => Path::Other,
        });
        Ok(Path::Other)
    }
}

enum Insert<'a> {
    Field(Marker, &'a Value),
    Items(Marker, Marker, &'a [Value]),
}

impl Changes {
    pub fn extend_groups(&mut self, root: &mut Value, config: &Config) -> Result<(), Issue> {
        if self.added.is_empty() || config.proxies.is_empty() {
            return Ok(());
        }
        self.names = self
            .added
            .iter()
            .map(|p| p.get("name").cloned().ok_or(Issue::Conflict))
            .collect::<Result<_, _>>()?;
        let Some(groups) = root
            .get_mut("proxy-groups")
            .and_then(Value::as_sequence_mut)
        else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&self.names)
            .map_err(|_error| Issue::Layout)?
            .len();
        for (index, group) in groups.iter_mut().enumerate() {
            let Some(members) = group.get_mut("proxies").and_then(Value::as_sequence_mut) else {
                continue;
            };
            if members.len() < config.proxies.len() {
                continue;
            }
            let existing: BTreeSet<_> = members.iter().filter_map(Value::as_str).collect();
            if config
                .proxies
                .iter()
                .all(|proxy| existing.contains(proxy.name.as_str()))
            {
                if (self.groups.len() + 1).saturating_mul(bytes) > MAX_OUTPUT
                    || (self.groups.len() + 1).saturating_mul(self.names.len()) > 250_000
                {
                    return Err(Issue::Layout);
                }
                members.extend_from_slice(&self.names);
                self.groups.insert(index);
            }
        }
        Ok(())
    }

    fn insertions(&self, source: &str) -> Result<Vec<Insert<'_>>, Issue> {
        let mut stack: Vec<Frame> = Vec::new();
        let mut inserts = Vec::new();
        for item in Parser::new_from_iter(source.chars()) {
            let (event, span) = item.map_err(|_error| Issue::Layout)?;
            match event {
                Event::Scalar(_, _, 0, None)
                | Event::SequenceStart(0, None)
                | Event::MappingStart(0, None) => {
                    let path = stack
                        .last_mut()
                        .map_or(Ok(Path::Root), |parent| parent.child(&event))?;
                    if let Path::Proxy(index) = path {
                        if let Some(value) = self.variants.get(&index) {
                            inserts.push(Insert::Field(span.start, value));
                        }
                    }
                    if !matches!(event, Event::Scalar(..)) {
                        stack.push(Frame {
                            path,
                            start: span.start,
                            sequence: matches!(event, Event::SequenceStart(..)),
                            index: 0,
                            next: None,
                        });
                    }
                }
                Event::SequenceEnd | Event::MappingEnd => {
                    let frame = stack.pop().ok_or(Issue::Layout)?;
                    let values = match frame.path {
                        Path::Members(slot) if self.groups.contains(&slot) => &self.names,
                        Path::Proxies if !self.added.is_empty() => &self.added,
                        Path::Root
                        | Path::Proxies
                        | Path::Proxy(_)
                        | Path::Groups
                        | Path::Group(_)
                        | Path::Members(_)
                        | Path::Other => continue,
                    };
                    inserts.push(Insert::Items(frame.start, span.start, values));
                }
                Event::StreamStart
                | Event::DocumentStart(_)
                | Event::DocumentEnd
                | Event::StreamEnd
                | Event::Nothing => (),
                Event::Alias(_)
                | Event::Scalar(..)
                | Event::SequenceStart(..)
                | Event::MappingStart(..) => return Err(Issue::Layout),
            }
        }
        Ok(inserts)
    }

    pub fn apply(&self, source: &str) -> Result<String, Issue> {
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut output = String::with_capacity(source.len());
        let mut cursor = 0;
        let mut chars = source.char_indices().enumerate().peekable();
        // Markers count Unicode scalars. Walk the source once, including for
        // nested flow sequences, instead of indexing UTF-8 with these offsets.
        let mut byte = |mark: Marker| -> Result<usize, Issue> {
            while chars.peek().is_some_and(|(i, _)| *i < mark.index()) {
                chars.next();
            }
            match chars.peek() {
                Some((i, (pos, _))) if *i == mark.index() => Ok(*pos),
                None => Ok(source.len()),
                _ => Err(Issue::Layout),
            }
        };
        for insertion in self.insertions(source)? {
            match insertion {
                Insert::Field(start, value) => {
                    let at = byte(start)?;
                    let flow = source.get(at..).is_some_and(|s| s.starts_with('{'));
                    let pos = at + usize::from(flow);
                    output.push_str(source.get(cursor..pos).ok_or(Issue::Layout)?);
                    cursor = pos;
                    write!(output, "x-variants: {}", inline(value)?)
                        .map_err(|_error| Issue::Layout)?;
                    if flow {
                        output.push_str(", ");
                    } else {
                        output.push_str(newline);
                        output.push_str(&" ".repeat(start.col()));
                    }
                }
                Insert::Items(start, end, values) => {
                    let at = byte(end)?;
                    let flow = source.get(at..).is_some_and(|s| s.starts_with(']'));
                    if flow {
                        output.push_str(source.get(cursor..at).ok_or(Issue::Layout)?);
                        cursor = at;
                        if !output.trim_end().ends_with(',') {
                            output.push(',');
                        }
                        for (index, value) in values.iter().enumerate() {
                            if index > 0 {
                                output.push(',');
                            }
                            output.push(' ');
                            output.push_str(&inline(value)?);
                        }
                    } else {
                        let before = source.get(..at).ok_or(Issue::Layout)?;
                        let line = before.rfind('\n').map_or(0, |n| n + 1);
                        let pos = if before.get(line..).is_some_and(|s| s.trim().is_empty()) {
                            line
                        } else {
                            at
                        };
                        output.push_str(source.get(cursor..pos).ok_or(Issue::Layout)?);
                        cursor = pos;
                        if !output.ends_with('\n') {
                            output.push_str(newline);
                        }
                        if start.col().saturating_mul(values.len()) > MAX_OUTPUT {
                            return Err(Issue::Layout);
                        }
                        let indent = " ".repeat(start.col());
                        for value in values {
                            write!(output, "{indent}- {}{newline}", inline(value)?)
                                .map_err(|_error| Issue::Layout)?;
                        }
                    }
                }
            }
            if output.len() > MAX_OUTPUT {
                return Err(Issue::Layout);
            }
        }
        output.push_str(source.get(cursor..).ok_or(Issue::Layout)?);
        if output.len() > MAX_OUTPUT {
            return Err(Issue::Layout);
        }
        Ok(output)
    }
}

fn inline(value: &Value) -> Result<String, Issue> {
    serde_json::to_string(value).map_err(|_error| Issue::Layout)
}
