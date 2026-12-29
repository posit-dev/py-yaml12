//! Build Saphyr nodes directly from parser events. The pinned YamlLoader
//! replaces duplicate keys before the application can see them.
use crate::tags;
use saphyr::{Mapping, Scalar, Tag, Yaml};
use saphyr_parser::{Event, Input, Marker, Parser, ScalarStyle, ScanError};
use std::borrow::Cow;
use std::collections::HashMap;

const MAX_BLOCK_DEPTH: usize = 256;
const MAX_ALIAS_DEPTH: usize = 512;
const MAX_ALIAS_NODES: usize = 100_000;

struct Collection<'a> {
    node: Yaml<'a>,
    key: Option<(Yaml<'a>, Marker)>,
    block: bool,
    anchor: usize,
    tag: Option<Cow<'a, Tag>>,
    start: Marker,
    // Include all children, even mapping keys, in the cost of copying an alias.
    count: usize,
    height: usize,
}

fn resolve_scalar<'a>(
    value: Cow<'a, str>,
    style: ScalarStyle,
    tag: Option<Cow<'a, Tag>>,
    handle_bang: bool,
    mark: Marker,
) -> Result<Yaml<'a>, ScanError> {
    let Some(mut tag) = tag else {
        return Ok(Yaml::Value(implicit_scalar(value, style)));
    };
    tags::resolve(&mut tag, "scalar").map_err(|err| ScanError::new_str(mark, &err))?;
    if tag.is_yaml_core_schema() {
        let scalar = explicit_scalar(value, &tag.suffix)
            .ok_or_else(|| ScanError::new_str(mark, "invalid YAML scalar value"))?;
        return Ok(Yaml::Value(scalar));
    }
    let string = Yaml::Value(Scalar::String(value));
    if tag.suffix == "!" && !handle_bang {
        return Ok(string);
    }
    Ok(Yaml::Tagged(tag, Box::new(string)))
}

fn implicit_scalar(value: Cow<'_, str>, style: ScalarStyle) -> Scalar<'_> {
    if style != ScalarStyle::Plain {
        return Scalar::String(value);
    }
    if value.is_empty() {
        return Scalar::Null;
    }
    // Rust accepts a second sign after a prefix, which YAML does not.
    if matches!(
        value.as_bytes(),
        [b'0', b'x' | b'o', b'+' | b'-', ..] | [b'+', b'+' | b'-', ..]
    ) {
        return Scalar::String(value);
    }
    Scalar::parse_from_cow(value)
}

pub(crate) fn explicit_scalar<'a>(value: Cow<'a, str>, kind: &str) -> Option<Scalar<'a>> {
    match kind {
        "str" => Some(Scalar::String(value)),
        "float" => saphyr::parse_core_schema_fp(&value).map(|v| Scalar::FloatingPoint(v.into())),
        _ => match (kind, implicit_scalar(value, ScalarStyle::Plain)) {
            ("int", v @ Scalar::Integer(_))
            | ("bool", v @ Scalar::Boolean(_))
            | ("null", v @ Scalar::Null) => Some(v),
            _ => None,
        },
    }
}

pub(crate) fn load<'a>(
    mut parser: Parser<'a, impl Input>,
    multi: bool,
    handle_bang: bool,
) -> Result<Vec<Yaml<'a>>, ScanError> {
    let mut docs = Vec::new();
    let mut stack: Vec<Collection<'a>> = Vec::new();
    let mut anchors: HashMap<usize, (Yaml<'a>, usize, usize)> = HashMap::new();
    let mut remaining = MAX_ALIAS_NODES;
    let mut open_depth = 0;

    while let Some(item) = parser.next() {
        let (event, span) = item?;
        let mark = span.start;
        let is_seq = matches!(event, Event::SequenceStart(..));
        let (node, anchor, start, count, height) = match event {
            Event::DocumentEnd if !multi => {
                // The parser reports trailing content on the next event, at
                // this same marker. Errors past an explicit end belong to
                // the next document, which the caller did not request.
                if let Some(Err(err)) = parser.next() {
                    if *err.marker() == mark {
                        return Err(err);
                    }
                }
                break;
            }
            Event::DocumentEnd => {
                anchors.clear();
                continue;
            }
            Event::StreamStart | Event::StreamEnd | Event::DocumentStart(_) | Event::Nothing => {
                continue
            }
            Event::Scalar(value, style, anchor, tag) => {
                let node = resolve_scalar(value, style, tag, handle_bang, mark)?;
                let height = 1 + usize::from(matches!(node, Yaml::Tagged(..)));
                (node, anchor, mark, 1, height)
            }
            Event::SequenceStart(anchor, mut tag) | Event::MappingStart(anchor, mut tag) => {
                // Block starts are synthetic tokens. A flow collection can
                // also contain synthetic mappings, but never block nodes.
                let block = span.is_empty() && stack.last().is_none_or(|p| p.block);
                if block && stack.len() == MAX_BLOCK_DEPTH {
                    return Err(ScanError::new_str(
                        mark,
                        "maximum block collection depth exceeded",
                    ));
                }
                let kind = if is_seq { "sequence" } else { "mapping" };
                if let Some(t) = &mut tag {
                    tags::resolve(t, kind).map_err(|err| ScanError::new_str(mark, &err))?;
                }
                let tag =
                    tag.filter(|t| !t.is_yaml_core_schema() && (t.suffix != "!" || handle_bang));
                open_depth += 1 + usize::from(tag.is_some());
                stack.push(Collection {
                    node: if is_seq {
                        Yaml::Sequence(Vec::new())
                    } else {
                        Yaml::Mapping(Mapping::new())
                    },
                    key: None,
                    block,
                    tag,
                    anchor,
                    start: mark,
                    count: 1,
                    height: 1,
                });
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => {
                let frame = stack.pop().unwrap();
                let tagged = usize::from(frame.tag.is_some());
                open_depth -= 1 + tagged;
                let node = match frame.tag {
                    Some(tag) => Yaml::Tagged(tag, Box::new(frame.node)),
                    None => frame.node,
                };
                (
                    node,
                    frame.anchor,
                    frame.start,
                    frame.count,
                    frame.height + tagged,
                )
            }
            Event::Alias(id) => {
                let (node, count, height) = anchors
                    .get(&id)
                    .ok_or_else(|| ScanError::new_str(mark, "unresolved YAML alias"))?;
                if open_depth + height > MAX_ALIAS_DEPTH {
                    return Err(ScanError::new_str(
                        mark,
                        "alias expansion exceeded the maximum nesting depth",
                    ));
                }
                remaining = remaining.checked_sub(*count).ok_or_else(|| {
                    ScanError::new_str(mark, "alias expansion exceeded the maximum node budget")
                })?;
                (node.clone(), 0, mark, *count, *height)
            }
        };
        if anchor != 0 {
            anchors.insert(anchor, (node.clone(), count, height));
        }
        let Some(parent) = stack.last_mut() else {
            docs.push(node);
            continue;
        };
        parent.count += count;
        parent.height = parent.height.max(1 + height);
        match &mut parent.node {
            Yaml::Sequence(seq) => seq.push(node),
            Yaml::Mapping(map) => match parent.key.take() {
                None => parent.key = Some((node, start)),
                Some((key, key_mark)) => {
                    if map.insert(key, node).is_some() {
                        return Err(ScanError::new_str(key_mark, "duplicated key in mapping"));
                    }
                }
            },
            _ => unreachable!("only collections are open"),
        }
    }
    Ok(docs)
}
