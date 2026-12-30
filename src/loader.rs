//! Apply Python tag semantics to parser events before Saphyr resolves keys.
use crate::tags;
use saphyr::{Scalar, Tag, Yaml, YamlLoader};
use saphyr_parser::{Event, Input, Parser, ScalarStyle, ScanError, SpannedEventReceiver};
use std::borrow::Cow;

pub(crate) fn load<'a>(
    parser: Parser<'a, impl Input>,
    multi: bool,
    handle_bang: bool,
) -> Result<Vec<Yaml<'a>>, ScanError> {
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
        match &mut event {
            Event::Scalar(value, style, _, tag @ Some(_)) => {
                resolve(tag, "scalar")?;
                if let Some(core) = tag.as_ref().filter(|t| t.is_yaml_core_schema()) {
                    // An explicit type takes precedence over quotes. Reject invalid
                    // values before Saphyr can compare two BadValue keys as equal.
                    *style = ScalarStyle::Plain;
                    if Scalar::parse_from_cow_and_metadata(Cow::Borrowed(value), *style, Some(core))
                        .is_none()
                    {
                        return Err(ScanError::new_str(span.start, "invalid YAML scalar value"));
                    }
                } else {
                    // Bare ! and custom tags preserve the decoded scalar text.
                    *style = ScalarStyle::SingleQuoted;
                }
            }
            Event::MappingStart(_, tag) => resolve(tag, "mapping")?,
            Event::SequenceStart(_, tag) => resolve(tag, "sequence")?,
            _ => {}
        }
        let done = !multi && matches!(event, Event::DocumentEnd);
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
