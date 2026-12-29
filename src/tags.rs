use saphyr::Tag;
use std::borrow::Cow;
use std::fmt::Write;

pub(crate) const PREFIX: &str = "tag:yaml.org,2002:";

pub(crate) fn verbatim(name: &str) -> Option<&str> {
    name.strip_prefix("!<")?
        .strip_suffix('>')
        .filter(|s| !s.is_empty())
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
            return Ok(());
        }
    }
    let expected = match tag.suffix.as_str() {
        "str" | "bool" | "null" | "int" | "float" => "scalar",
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
