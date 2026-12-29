//! Apply Python tag semantics to parser events before Saphyr resolves keys.
use crate::tags;
use saphyr::{Scalar, Tag, Yaml, YamlLoader};
use saphyr_parser::{Event, Input, Parser, ScalarStyle, ScanError, SpannedEventReceiver};
use std::borrow::Cow;

/// Check for YAML 1.2 core-schema integer syntax without parsing the value.
pub(crate) fn is_core_schema_integer(string: &str) -> bool {
    let decimal = string.strip_prefix(['+', '-']).unwrap_or(string);
    if !decimal.is_empty() && decimal.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }

    if let Some(octal) = string.strip_prefix("0o") {
        return !octal.is_empty() && octal.bytes().all(|byte| matches!(byte, b'0'..=b'7'));
    }

    if let Some(hexadecimal) = string.strip_prefix("0x") {
        return !hexadecimal.is_empty() && hexadecimal.bytes().all(|byte| byte.is_ascii_hexdigit());
    }

    false
}

fn implicit_kind(value: &str, style: ScalarStyle) -> &'static str {
    let scalar = Scalar::parse_from_cow_and_metadata(Cow::Borrowed(value), style, None)
        .expect("untagged scalars always resolve");
    match scalar {
        Scalar::Integer(_) => "int",
        Scalar::FloatingPoint(_) => "float",
        Scalar::Boolean(_) => "bool",
        Scalar::Null => "null",
        Scalar::String(_) => "str",
    }
}

pub(crate) fn load<'a>(
    parser: Parser<'a, impl Input>,
    multi: bool,
    handlers: impl Iterator<Item = &'a Tag>,
) -> Result<Vec<Yaml<'a>>, ScanError> {
    let mut handle_bang = false;
    let mut scalars = Vec::new();
    for tag in handlers {
        if tag.is_yaml_core_schema() {
            scalars.push(tag);
        } else if tag.suffix == "!" {
            handle_bang = true;
        }
    }
    let handler = |kind: &str| scalars.iter().copied().find(|t| t.suffix == kind);
    let integer = handler("int");
    let implicit_handler = |value: &str, style| {
        if let Some(int) = integer {
            // Give integer handlers all digits, even outside the i64 range.
            if style == ScalarStyle::Plain && is_core_schema_integer(value) {
                return Some(int);
            }
            if scalars.len() == 1 {
                return None;
            }
        }
        handler(implicit_kind(value, style))
    };

    let mut loader = YamlLoader::default();
    for item in parser {
        let (mut event, span) = item?;
        let resolve = |tag: &mut Option<Cow<'a, Tag>>, kind| -> Result<(), ScanError> {
            if let Some(t) = tag {
                tags::resolve(t, kind).map_err(|err| ScanError::new_str(span.start, &err))?;
                if t.suffix == "!" && !handle_bang {
                    *tag = None;
                }
            }
            Ok(())
        };
        let mut keep_text = false;
        match &mut event {
            Event::Scalar(value, style, _, tag) if tag.is_some() || !scalars.is_empty() => {
                if tag.is_some() {
                    resolve(tag, "scalar")?;
                    // Bare ! and custom tags preserve the decoded scalar text.
                    *style = ScalarStyle::SingleQuoted;
                }
                let matched = match tag.as_deref() {
                    Some(t) if t.is_yaml_core_schema() => handler(&t.suffix),
                    Some(_) => None,
                    None => implicit_handler(value, *style),
                };
                if let Some(t) = matched {
                    // Saphyr compares representations by text, style and tag.
                    // Normalize the style and tag so 16 and !!int "16" compare equal.
                    *tag = Some(Cow::Borrowed(t));
                    *style = ScalarStyle::Plain;
                    keep_text = true;
                } else if let Some(core) = tag.as_ref().filter(|t| t.is_yaml_core_schema()) {
                    // An explicit type takes precedence over quotes. Reject invalid
                    // values before Saphyr can compare two BadValue keys as equal.
                    *style = ScalarStyle::Plain;
                    if Scalar::parse_from_cow_and_metadata(Cow::Borrowed(value), *style, Some(core))
                        .is_none()
                    {
                        return Err(ScanError::new_str(span.start, "invalid YAML scalar value"));
                    }
                }
            }
            Event::MappingStart(_, tag) => resolve(tag, "mapping")?,
            Event::SequenceStart(_, tag) => resolve(tag, "sequence")?,
            _ => {}
        }
        let done = !multi && matches!(event, Event::DocumentEnd);
        loader.early_parse(!keep_text);
        loader.on_event(event, span);
        if let Some(err) = loader.error() {
            return Err(err.clone());
        }
        if done {
            break;
        }
    }
    Ok(loader.into_documents())
}
