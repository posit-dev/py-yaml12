use saphyr::Tag;
use saphyr_parser::{Event, Parser};
use std::borrow::Cow;
use std::fmt::Write;

const PREFIX: &str = "tag:yaml.org,2002:";

fn verbatim(name: &str) -> Option<&str> {
    name.strip_prefix("!<")?
        .strip_suffix('>')
        .filter(|s| !s.is_empty())
}

// A tag on its own yields an empty scalar after the stream and document starts.
fn parse_spelling(spelling: &str) -> Result<Tag, String> {
    match Parser::new_from_str(spelling).nth(2) {
        Some(Ok((Event::Scalar(text, _, _, Some(tag)), _))) if text.is_empty() => {
            Ok(tag.into_owned())
        }
        _ => Err(format!("invalid YAML tag `{spelling}`")),
    }
}

/// Handler keys are resolved names unless explicitly written as !! or !<...>.
fn handler_name(name: &str) -> Result<Cow<'_, str>, String> {
    if let Some(suffix) = name.strip_prefix("!!") {
        return Ok(Cow::Owned(format!("{PREFIX}{suffix}")));
    }
    if let Some(inner) = verbatim(name) {
        if inner.contains('%') {
            return Ok(Cow::Owned(parse_spelling(name)?.suffix));
        }
        return Ok(Cow::Borrowed(inner));
    }
    Ok(Cow::Borrowed(name))
}

fn is_scalar(suffix: &str) -> bool {
    matches!(suffix, "str" | "bool" | "null" | "int" | "float")
}

/// Only scalar handlers participate in implicit resolution. Other handlers
/// are looked up by their full resolved name when converting tagged nodes.
pub(crate) fn handler(name: &str) -> Result<Tag, String> {
    let name = handler_name(name)?;
    if let Some(kind) = name.strip_prefix(PREFIX).filter(|s| is_scalar(s)) {
        Ok(Tag {
            handle: PREFIX.into(),
            suffix: kind.into(),
        })
    } else {
        Ok(Tag {
            handle: String::new(),
            suffix: name.into_owned(),
        })
    }
}

/// A %TAG directive can split a name anywhere. Use the core handle only
/// for the seven built-in tags. Keep the full resolved name for handlers.
pub(crate) fn resolve(tag: &mut Cow<Tag>, kind: &str) -> Result<(), String> {
    let tag = tag.to_mut();
    if !tag.is_yaml_core_schema() {
        tag.suffix.insert_str(0, &tag.handle);
        tag.handle.clear();
        if tag.suffix.is_empty() {
            return Err("invalid YAML tag `!<>`".into());
        }
        if tag.suffix.starts_with(PREFIX) {
            tag.handle.push_str(PREFIX);
            tag.suffix.drain(..PREFIX.len());
        } else {
            return Ok(());
        }
    }
    let expected = match tag.suffix.as_str() {
        suffix if is_scalar(suffix) => "scalar",
        "map" => "mapping",
        "seq" => "sequence",
        _ => {
            tag.suffix.insert_str(0, PREFIX);
            tag.handle.clear();
            return Ok(());
        }
    };
    if kind != expected {
        return Err(format!(
            "YAML tag !!{} cannot be applied to a {kind}",
            tag.suffix
        ));
    }
    Ok(())
}

fn tag_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-#;/?:@&=+$_.~*'()".contains(&b)
}

fn uri_byte(b: u8) -> bool {
    tag_byte(b) || b"!,[]".contains(&b)
}

fn is_simple_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

pub(crate) fn normalize(tag: &str) -> Cow<'_, str> {
    let tag = tag.trim();
    if is_simple_name(tag) {
        return Cow::Owned(format!("!{tag}"));
    }
    Cow::Borrowed(
        verbatim(tag)
            .filter(|name| can_abbreviate(name))
            .unwrap_or(tag),
    )
}

fn can_abbreviate(name: &str) -> bool {
    match name.strip_prefix('!').or_else(|| name.strip_prefix(PREFIX)) {
        Some(suffix) => !suffix.is_empty() && suffix.bytes().all(tag_byte),
        // Yaml("value", "gizmo") denotes !gizmo, so keep !<gizmo> verbatim.
        None => !is_simple_name(name) && name.bytes().all(uri_byte),
    }
}

/// Yaml.tag doubles as input to the writer. Use verbatim syntax when a
/// resolved name could otherwise be interpreted twice, e.g. !<!!null>.
pub(crate) fn public_name(name: &str) -> Cow<'_, str> {
    if can_abbreviate(name) {
        return Cow::Borrowed(name);
    }
    let mut verbatim = String::from("!<");
    for byte in name.bytes() {
        if uri_byte(byte) {
            verbatim.push(byte as char);
        } else {
            write!(verbatim, "%{byte:02X}").unwrap();
        }
    }
    verbatim.push('>');
    Cow::Owned(verbatim)
}

/// Resolve a tag supplied to Yaml using the same rules as a parsed tag.
pub(crate) fn parse(name: &str, kind: &str) -> Result<Cow<'static, Tag>, String> {
    let invalid = || format!("invalid YAML tag `{name}`");
    if name.is_empty() {
        return Err("tag must not be empty".into());
    }
    if matches!(name, "!!" | PREFIX) || name.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    let mut tag = if let Some(suffix) = name.strip_prefix("!!").filter(|s| s.bytes().all(tag_byte))
    {
        Cow::Owned(Tag {
            handle: PREFIX.into(),
            suffix: suffix.into(),
        })
    } else if name == "!" || can_abbreviate(name) {
        Cow::Owned(Tag {
            handle: String::new(),
            suffix: name.into(),
        })
    } else {
        // Let the parser decode escapes in shorthand and verbatim tags.
        let spelling = if name.starts_with('!') {
            Cow::Borrowed(name)
        } else {
            Cow::Owned(format!("!<{name}>"))
        };
        Cow::Owned(parse_spelling(&spelling)?)
    };
    resolve(&mut tag, kind)?;
    Ok(tag)
}

pub(crate) fn for_output(name: &str) -> Tag {
    let name = if name == "!" {
        Cow::Borrowed(name)
    } else {
        public_name(name)
    };
    let suffix = if let Some(local) = name.strip_prefix('!') {
        local.to_owned()
    } else if let Some(short) = name.strip_prefix(PREFIX) {
        format!("!{short}")
    } else {
        format!("<{name}>")
    };
    Tag {
        handle: "!".into(),
        suffix,
    }
}
