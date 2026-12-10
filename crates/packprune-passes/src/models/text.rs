use std::collections::BTreeSet;

use packprune_pack::json::{self, TokenKind};

/// `json` without the members at `removed`; only the containers above a removal are compacted, every other byte kept.
pub(super) fn remove(json: &[u8], removed: &BTreeSet<String>) -> Vec<u8> {
    edit(json, removed, None)
}

pub(super) fn edit(
    json: &[u8],
    removed: &BTreeSet<String>,
    added: Option<(&str, &str)>,
) -> Vec<u8> {
    let mut touched = BTreeSet::new();
    let mut max_depth = 0usize;
    if added.is_some() {
        touched.insert(String::new());
    }
    for pointer in removed {
        max_depth = max_depth.max(pointer.bytes().filter(|&b| b == b'/').count());
        let mut ancestor = pointer.as_str();
        while let Some((parent, _)) = ancestor.rsplit_once('/') {
            touched.insert(parent.to_owned());
            ancestor = parent;
        }
    }
    struct Container {
        start: usize,
        member: Option<usize>,
        kept: usize,
        out: Vec<u8>,
    }
    impl Container {
        fn item(&mut self, source: &[u8], start: usize, bytes: &[u8], drop: bool) {
            let member = self.member.take().unwrap_or(start);
            if drop {
                return;
            }
            if self.kept > 0 {
                self.out.push(b',');
            }
            self.kept += 1;
            self.out.extend_from_slice(&source[member..start]);
            self.out.extend_from_slice(bytes);
        }
    }
    /// An untouched or wholly-removed subtree skipped without allocating buffers or formatting pointers.
    struct Skipped {
        start: usize,
        drop: bool,
        depth: usize,
    }
    let mut stack: Vec<Container> = Vec::new();
    let mut skip: Option<Skipped> = None;
    let mut ptr = String::new();
    let mut output = Vec::new();
    json::visit(json, |token, path| {
        if let Some(skipped) = &mut skip {
            match token.kind {
                TokenKind::StartObject | TokenKind::StartArray => skipped.depth += 1,
                TokenKind::EndObject | TokenKind::EndArray => {
                    skipped.depth -= 1;
                    if skipped.depth == 0 {
                        let done = skip.take().expect("skip active");
                        let bytes = &json[done.start..token.span.end];
                        if let Some(parent) = stack.last_mut() {
                            parent.item(json, done.start, bytes, done.drop);
                        } else {
                            output.extend_from_slice(&json[..done.start]);
                            output.extend_from_slice(bytes);
                            output.extend_from_slice(&json[token.span.end..]);
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        match token.kind {
            TokenKind::Name => {
                stack.last_mut().expect("member container").member = Some(token.span.start);
            }
            TokenKind::StartObject | TokenKind::StartArray => {
                let (drop, compact) = if path.depth() <= max_depth {
                    path.write_pointer(&mut ptr);
                    let drop = !stack.is_empty() && removed.contains(ptr.as_str());
                    let compact = !drop && touched.contains(ptr.as_str());
                    (drop, compact)
                } else {
                    (false, false)
                };
                if compact {
                    stack.push(Container {
                        start: token.span.start,
                        member: None,
                        kept: 0,
                        out: vec![json[token.span.start]],
                    });
                } else {
                    skip = Some(Skipped {
                        start: token.span.start,
                        drop,
                        depth: 1,
                    });
                }
            }
            TokenKind::EndObject | TokenKind::EndArray => {
                let mut container = stack.pop().expect("balanced by the tokenizer");
                if stack.is_empty()
                    && let Some((name, value)) = added
                {
                    if container.kept > 0 {
                        container.out.push(b',');
                    }
                    let mut writer = json::Writer::new(&mut container.out);
                    writer.name(name);
                    writer.string(value);
                }
                container.out.push(json[token.span.start]);
                if let Some(parent) = stack.last_mut() {
                    parent.item(json, container.start, &container.out, false);
                } else {
                    output.extend_from_slice(&json[..container.start]);
                    output.extend_from_slice(&container.out);
                    output.extend_from_slice(&json[token.span.end..]);
                }
            }
            _ => {
                if let Some(parent) = stack.last_mut() {
                    let drop = path.depth() <= max_depth && {
                        path.write_pointer(&mut ptr);
                        removed.contains(ptr.as_str())
                    };
                    parent.item(json, token.span.start, &json[token.span.clone()], drop);
                }
            }
        }
    })
    .expect("model JSON was parsed before editing");
    output
}
