use saphyr::Tag;
use std::borrow::Cow;
use std::fmt::Write;

pub(crate) const PREFIX: &str = "tag:yaml.org,2002:";

pub(crate) fn verbatim(name: &str) -> Option<&str> {
    name.strip_prefix("!<")?
        .strip_suffix('>')
        .filter(|s| !s.is_empty())
}

fn is_scalar(suffix: &str) -> bool {
    matches!(suffix, "str" | "bool" | "null" | "int" | "float")
}

/// Only scalar handlers participate in implicit resolution. Other handlers
/// are looked up by their full resolved name when converting tagged nodes.
pub(crate) fn handler(name: &str) -> Tag {
    let name = if let Some(suffix) = name.strip_prefix("!!") {
        Cow::Owned(format!("{PREFIX}{suffix}"))
    } else {
        Cow::Borrowed(verbatim(name).unwrap_or(name))
    };
    if let Some(kind) = name.strip_prefix(PREFIX).filter(|s| is_scalar(s)) {
        Tag {
            handle: PREFIX.into(),
            suffix: kind.into(),
        }
    } else {
        Tag {
            handle: String::new(),
            suffix: name.into_owned(),
        }
    }
}

/// A %TAG directive can split a name anywhere. Use the core handle only
/// for the seven built-in tags. Keep the full resolved name for handlers.
pub(crate) fn resolve(tag: &mut Cow<Tag>, kind: &str) -> Result<(), String> {
    let tag = tag.to_mut();
    if !tag.is_yaml_core_schema() {
        tag.suffix.insert_str(0, &tag.handle);
        tag.handle.clear();
        if tag.suffix.starts_with(PREFIX) {
            tag.handle.push_str(PREFIX);
            tag.suffix.drain(..PREFIX.len());
        } else {
            return decode_tag_escapes(&mut tag.suffix);
        }
    }
    let expected = match tag.suffix.as_str() {
        suffix if is_scalar(suffix) => "scalar",
        "map" => "mapping",
        "seq" => "sequence",
        _ => {
            tag.suffix.insert_str(0, PREFIX);
            tag.handle.clear();
            return decode_tag_escapes(&mut tag.suffix);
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

// The pinned scanner permits only ASCII literals in tag names. For a
// two-byte escape like %C3%A9 it returns U+C3A9 instead of decoding UTF-8.
// Longer sequences fail in the scanner. Remove this with Saphyr 0.5.
fn decode_tag_escapes(name: &mut String) -> Result<(), String> {
    if name.is_ascii() {
        return Ok(());
    }
    let mut bytes = Vec::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii() {
            bytes.push(ch as u8);
        } else {
            bytes.extend_from_slice(&(ch as u16).to_be_bytes());
        }
    }
    *name = String::from_utf8(bytes).map_err(|_| "invalid UTF-8 in YAML tag")?;
    Ok(())
}

fn tag_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-#;/?:@&=+$_.~*'()".contains(&b)
}

fn uri_byte(b: u8) -> bool {
    tag_byte(b) || b"!,[]".contains(&b)
}

pub(crate) fn can_abbreviate(name: &str) -> bool {
    match name.strip_prefix('!').or_else(|| name.strip_prefix(PREFIX)) {
        Some(suffix) => !suffix.is_empty() && suffix.bytes().all(tag_byte),
        None => name.bytes().all(uri_byte),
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
pub(crate) fn parse(name: &str, kind: &str) -> Result<Tag, String> {
    use saphyr_parser::{Event, Parser};
    let name = name.trim();
    let invalid = || format!("invalid YAML tag `{name}`");
    if name.is_empty() {
        return Err("tag must not be empty".into());
    }
    if matches!(name, "!!" | "!<>" | PREFIX) || name.chars().any(char::is_whitespace) {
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
        // A tag on its own yields an empty scalar after the stream and
        // document starts.
        let Some(Ok((Event::Scalar(text, _, _, Some(tag)), _))) =
            Parser::new_from_str(&spelling).nth(2)
        else {
            return Err(invalid());
        };
        if !text.is_empty() {
            return Err(invalid());
        }
        Cow::Owned(tag.into_owned())
    };
    resolve(&mut tag, kind)?;
    Ok(tag.into_owned())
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
