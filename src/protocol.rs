//! Request and complete-response adapters, with explicit source ownership.

pub mod anthropic;
mod decode;
mod encode;

pub(crate) use decode::stream_options;
pub use decode::{decode_request, decode_response, validate};
pub use encode::{encode_request, encode_response};

use crate::{
    Error, Format, Profile, Protocol,
    json::{Kind, Value},
};

/// Reject unknown wire versions rather than quietly applying a nearby schema.
pub fn validate_format(format: Format) -> Result<(), Error> {
    let version = match format.protocol {
        Protocol::AnthropicMessages => matches!(format.version, "2023-06-01" | "2026-10-21"),
        Protocol::GeminiGenerateContent => matches!(format.version, "v1" | "v1beta"),
        Protocol::GeminiInteractions => format.version == "v1",
        _ => format.version == "v1",
    };
    if !version {
        return Err(Error::Unsupported {
            feature: "protocol version",
        });
    }
    if !matches!(format.profile, Profile::Standard)
        && !matches!(
            format.protocol,
            Protocol::OpenAiChat | Protocol::OpenAiResponses | Protocol::OpenAiCompletions
        )
    {
        return Err(Error::Unsupported {
            feature: "profile is only defined for OpenAI-compatible protocols",
        });
    }
    Ok(())
}

pub(crate) fn invalid(field: &'static str, reason: &'static str) -> Error {
    Error::InvalidInput { field, reason }
}

/// Some compatible providers send the same reasoning delta under two names.
/// Prefer the canonical name only when both represent the same text.
pub(crate) fn chat_reasoning<'a, 't>(value: Value<'a, 't>) -> Result<Option<Value<'a, 't>>, Error> {
    let canonical = value.get("reasoning_content").filter(|v| !v.is_null());
    let alias = value.get("reasoning").filter(|v| !v.is_null());
    if let (Some(canonical), Some(alias)) = (canonical, alias)
        && !same_reasoning(canonical, alias)
    {
        return Err(invalid(
            "reasoning_content",
            "conflicting reasoning field aliases",
        ));
    }
    Ok(canonical.or(alias))
}

fn same_reasoning(left: Value<'_, '_>, right: Value<'_, '_>) -> bool {
    if left.kind() == Kind::Array && right.kind() == Kind::Array {
        let mut right = right.array();
        return left.array().all(|part| {
            right
                .next()
                .is_some_and(|other| same_reasoning_text(part, other))
        }) && right.next().is_none();
    }
    same_reasoning_text(left, right)
}

fn same_reasoning_text(left: Value<'_, '_>, right: Value<'_, '_>) -> bool {
    matches!((left.as_string(), right.as_string()), (Some(left), Some(right)) if left.bytes().eq(right.bytes()))
}
