//! Source spans from the same TOML parser used by orch-manifest. Keep keys and
//! dependency strings only. Values such as commands and environment variables
//! must never be treated as uses of a service name.
use serde_json::{Value, json};
use std::ops::Range;
use toml_parser::{
    Source,
    parser::{Event, EventKind as Kind, RecursionGuard, parse_document},
};

type Span = Range<usize>;

pub struct Field {
    pub path: Vec<String>,
    pub span: Span,
}

impl Field {
    pub fn name(&self) -> &str {
        self.path.last().unwrap()
    }
    pub fn is_service(&self) -> bool {
        self.path.len() == 2 && self.path[0] == "service"
    }
}

pub struct Dependency {
    pub target: String,
    pub owner: String,
    pub span: Span,
}

pub struct Index<'a> {
    pub source: &'a str,
    pub fields: Vec<Field>,
    pub dependencies: Vec<Dependency>,
    pub sections: Vec<(Span, Vec<String>)>,
    lines: Vec<usize>,
}

impl<'a> Index<'a> {
    pub fn new(text: &'a str) -> Self {
        let source = Source::new(text);
        let mut events = Vec::<Event>::new();
        parse_document(
            &source.lex().into_vec(),
            &mut RecursionGuard::new(&mut events, 64),
            &mut (),
        );
        let mut index = Self {
            source: text,
            fields: Vec::new(),
            dependencies: Vec::new(),
            sections: Vec::new(),
            lines: std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect(),
        };
        let mut path = Vec::<String>::new();
        let mut section_depth = 0;
        let mut inline = Vec::<usize>::new();
        let mut arrays = 0usize;
        let mut last = 0;
        for event in events {
            let span = event.span().start()..event.span().end();
            match event.kind() {
                Kind::StdTableOpen => {
                    if let Some((range, _)) = index.sections.last_mut() {
                        range.end = last;
                    }
                    path.clear();
                    section_depth = 0;
                    inline.clear();
                    arrays = 0;
                    index.sections.push((span.clone(), Vec::new()));
                }
                Kind::StdTableClose => {
                    section_depth = path.len();
                    if let Some((_, section)) = index.sections.last_mut() {
                        section.clone_from(&path);
                    }
                }
                Kind::SimpleKey => {
                    let mut key = String::new();
                    if let Some(raw) = source.get(event) {
                        raw.decode_key(&mut key, &mut ());
                        path.push(key);
                        // Paths deeper than any manifest schema need no editor metadata.
                        if path.len() <= 6 {
                            index.fields.push(Field {
                                path: path.clone(),
                                span: span.clone(),
                            });
                        }
                    }
                }
                Kind::InlineTableOpen => inline.push(path.len()),
                Kind::InlineTableClose => {
                    inline.pop();
                }
                Kind::ArrayOpen => arrays += 1,
                Kind::ArrayClose => arrays = arrays.saturating_sub(1),
                Kind::Scalar
                    if arrays == 1
                        && path.len() == 3
                        && path[0] == "service"
                        && path[2] == "depends_on" =>
                {
                    if let Some(raw) = source.get(event) {
                        let mut target = String::new();
                        let _ = raw.decode_scalar(&mut target, &mut ());
                        index.dependencies.push(Dependency {
                            target,
                            owner: path[1].clone(),
                            span: span.clone(),
                        });
                    }
                }
                Kind::Newline | Kind::ValueSep if arrays == 0 => {
                    path.truncate(inline.last().copied().unwrap_or(section_depth));
                    continue;
                }
                Kind::Whitespace | Kind::Comment | Kind::Newline => continue,
                _ => {}
            }
            last = span.end;
        }
        if let Some((range, _)) = index.sections.last_mut() {
            range.end = last;
        }
        index
    }

    pub fn line(&self, offset: usize) -> usize {
        self.lines.partition_point(|start| *start <= offset) - 1
    }

    pub fn position(&self, offset: usize) -> Value {
        let line = self.line(offset);
        let character = self.source[self.lines[line]..offset].encode_utf16().count();
        json!({"line":line,"character":character})
    }

    pub fn range(&self, span: &Span) -> Value {
        json!({"start":self.position(span.start), "end":self.position(span.end)})
    }

    pub fn offset(&self, position: &Value) -> Option<usize> {
        let line = usize::try_from(position["line"].as_u64()?).ok()?;
        let start = *self.lines.get(line)?;
        let mut remaining = usize::try_from(position["character"].as_u64()?).ok()?;
        for (byte, ch) in self.source[start..].char_indices() {
            if remaining == 0 {
                return Some(start + byte);
            }
            if ch == '\n' {
                return None;
            }
            remaining = remaining.checked_sub(ch.len_utf16())?;
        }
        (remaining == 0).then_some(self.source.len())
    }

    pub fn service_at(&self, position: &Value) -> Option<&str> {
        let byte = self.offset(position)?;
        if let Some(field) = self
            .fields
            .iter()
            .find(|f| f.is_service() && f.span.contains(&byte))
        {
            return Some(field.name());
        }
        self.dependencies
            .iter()
            .find(|r| r.span.contains(&byte))
            .map(|r| r.target.as_str())
    }
}
