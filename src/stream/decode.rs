use super::*;
use crate::json::Kind;

fn invalid(field: &'static str) -> Error {
    Error::InvalidInput {
        field,
        reason: "missing or invalid stream field",
    }
}
fn string<'a>(value: Value<'a, '_>, name: &'static str) -> Result<Text<'a>, Error> {
    value
        .get(name)
        .and_then(Value::as_string)
        .map(Text::Json)
        .ok_or_else(|| invalid(name))
}
fn optional<'a>(value: Value<'a, '_>, name: &'static str) -> Result<Option<Text<'a>>, Error> {
    match value.get(name) {
        None => Ok(None),
        Some(value) if value.kind() == Kind::Null => Ok(None),
        Some(value) => value
            .as_string()
            .map(Text::Json)
            .map(Some)
            .ok_or_else(|| invalid(name)),
    }
}
fn arguments<'a>(value: Value<'a, '_>) -> Result<Option<Text<'a>>, Error> {
    match value.get("arguments") {
        Some(value) if value.kind() == Kind::Object => Ok(Some(Text::Utf8(value.raw()))),
        _ => optional(value, "arguments"),
    }
}
fn object<'a, 't>(value: Value<'a, 't>, name: &'static str) -> Result<Value<'a, 't>, Error> {
    let value = value.get(name).ok_or_else(|| invalid(name))?;
    if value.kind() != Kind::Object {
        return Err(invalid(name));
    }
    Ok(value)
}
fn number(value: Value<'_, '_>, name: &'static str) -> Result<Option<u64>, Error> {
    match value.get(name) {
        None => Ok(None),
        Some(value) if value.is_null() => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| invalid(name)),
    }
}
fn index(value: Value<'_, '_>, name: &'static str) -> Result<u32, Error> {
    number(value, name)?
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| invalid(name))
}
fn eq(value: Value<'_, '_>, name: &str, expected: &str) -> bool {
    value
        .get(name)
        .and_then(Value::as_string)
        .is_some_and(|value| value.eq_str(expected))
}
fn is_null_or_empty(value: Value<'_, '_>) -> bool {
    value.kind() == Kind::Null
        || (value.kind() == Kind::Array && value.array().next().is_none())
        || (value.kind() == Kind::Object && value.object().next().is_none())
}
fn fields(value: Value<'_, '_>, known: &[&str]) -> Result<(), Error> {
    if value.kind() != Kind::Object {
        return Err(invalid("event"));
    }
    for (key, _) in value.object() {
        if !known.iter().any(|name| key.eq_str(name)) {
            return Err(Error::Unsupported {
                feature: "unknown stream field",
            });
        }
    }
    Ok(())
}
fn array(value: Value<'_, '_>, name: &'static str) -> Result<(), Error> {
    if value
        .get(name)
        .is_some_and(|value| value.kind() == Kind::Array)
    {
        Ok(())
    } else {
        Err(invalid(name))
    }
}
fn empty_only(value: Value<'_, '_>, name: &'static str) -> Result<(), Error> {
    if value
        .get(name)
        .is_some_and(|value| !is_null_or_empty(value))
    {
        return Err(Error::Unsupported { feature: name });
    }
    Ok(())
}

pub(super) fn error_payload<'a, 't>(value: Value<'a, 't>) -> Option<Value<'a, 't>> {
    value.get("error").filter(|error| !error.is_null())
}

fn failure(error: Value<'_, '_>, typed_envelope: bool, sink: &mut impl Sink) -> Result<(), Error> {
    fn text<'a>(value: Value<'a, '_>, name: &str) -> Option<Text<'a>> {
        value.get(name)?.as_string().map(Text::Json)
    }

    if let Some(message) = error.as_string() {
        return sink.failure(None, Text::Json(message));
    }
    let code_field = error.get("code");
    let number = code_field
        .filter(|code| code.kind() == Kind::Number)
        .map(|code| Text::Utf8(code.raw()));
    let code = text(error, "code")
        .or_else(|| {
            if typed_envelope {
                None
            } else {
                text(error, "type")
            }
        })
        .or_else(|| text(error, "status"))
        .or(number);
    let message = text(error, "message")
        .or(code)
        .ok_or_else(|| invalid("error"))?;
    sink.failure(code, message)
}

pub(super) fn event(
    format: Format,
    value: Value<'_, '_>,
    sink: &mut impl Sink,
) -> Result<(), Error> {
    if value.kind() != Kind::Object {
        return Err(invalid("event"));
    }
    if let Some(error) = error_payload(value) {
        return failure(error, false, sink);
    }
    match format.protocol {
        Protocol::OpenAiChat => chat(value, sink, false, format.profile),
        Protocol::OpenAiCompletions => chat(value, sink, true, format.profile),
        Protocol::AnthropicMessages => anthropic(value, sink),
        Protocol::OpenAiResponses => responses(value, sink),
        Protocol::GeminiGenerateContent => google(value, sink),
        Protocol::GeminiInteractions => interactions(value, sink),
    }
}

fn chat(
    value: Value<'_, '_>,
    sink: &mut impl Sink,
    legacy: bool,
    profile: Profile,
) -> Result<(), Error> {
    fields(
        value,
        &[
            "id",
            "object",
            "created",
            "model",
            "choices",
            "usage",
            "system_fingerprint",
            "service_tier",
        ],
    )?;
    for name in ["system_fingerprint", "service_tier"] {
        if value
            .get(name)
            .is_some_and(|value| value.kind() != Kind::Null)
        {
            sink.extension(if name == "system_fingerprint" {
                DroppedField::SystemFingerprint
            } else {
                DroppedField::ServiceTier
            })?;
        }
    }
    if let Some(usage) = value.get("usage")
        && usage.kind() != Kind::Null
    {
        sink.usage(usage_openai(usage, false)?)?;
    }
    sink.begin(
        optional(value, "id")?,
        optional(value, "model")?,
        number(value, "created")?,
    )?;
    array(value, "choices")?;
    for choice in value
        .get("choices")
        .ok_or_else(|| invalid("choices"))?
        .array()
    {
        fields(
            choice,
            if legacy {
                &["index", "text", "logprobs", "finish_reason"]
            } else {
                &["index", "delta", "logprobs", "finish_reason"]
            },
        )?;
        let choice_index = index(choice, "index")?;
        empty_only(choice, "logprobs")?;
        if legacy {
            if let Some(text) = optional(choice, "text")? {
                sink.delta(
                    Key {
                        choice: choice_index,
                        index: u32::MAX,
                        part: 0,
                    },
                    BlockKind::Text,
                    text,
                )?;
            }
        } else {
            let delta = object(choice, "delta")?;
            fields(
                delta,
                &[
                    "role",
                    "content",
                    "tool_calls",
                    "function_call",
                    "refusal",
                    "reasoning_content",
                    "reasoning",
                    "images",
                ],
            )?;
            if delta.get("role").is_some() && !eq(delta, "role", "assistant") {
                return Err(invalid("delta.role"));
            }
            if let Some(reasoning) = crate::protocol::chat_reasoning(delta)? {
                if !matches!(profile, Profile::OpenAiCompatible(_)) {
                    return Err(Error::Unsupported {
                        feature: "vendor reasoning requires OpenAiCompatible profile",
                    });
                }
                sink.delta(
                    Key {
                        choice: choice_index,
                        index: u32::MAX - 2,
                        part: 0,
                    },
                    BlockKind::Reasoning,
                    Text::Json(
                        reasoning
                            .as_string()
                            .ok_or_else(|| invalid("reasoning_content"))?,
                    ),
                )?;
            }
            if let Some(text) = optional(delta, "content")? {
                sink.delta(
                    Key {
                        choice: choice_index,
                        index: u32::MAX,
                        part: 0,
                    },
                    BlockKind::Text,
                    text,
                )?;
            }
            if let Some(text) = optional(delta, "refusal")? {
                sink.delta(
                    Key {
                        choice: choice_index,
                        index: u32::MAX - 1,
                        part: 0,
                    },
                    BlockKind::Refusal,
                    text,
                )?;
            }
            if let Some(images) = delta.get("images").filter(|v| !v.is_null()) {
                validate_images(images)?;
                if images.array().next().is_some() {
                    sink.images(choice_index, images.raw_value())?;
                }
            }
            if let Some(calls) = delta.get("tool_calls").filter(|v| v.kind() != Kind::Null) {
                if calls.kind() != Kind::Array {
                    return Err(invalid("tool_calls"));
                }
                for call in calls.array() {
                    fields(call, &["index", "id", "type", "function"])?;
                    if call.get("type").is_some() && !eq(call, "type", "function") {
                        return Err(Error::Unsupported {
                            feature: "non-function streamed tool",
                        });
                    }
                    let key = Key {
                        choice: choice_index,
                        // Sparse indexes must not force unbounded allocation;
                        // an unrepresentable index is a resource bound, not a
                        // malformed message.
                        index: match number(call, "index")? {
                            Some(number) => {
                                u32::try_from(number).map_err(|_| Error::LimitExceeded {
                                    kind: "tool index",
                                    limit: u32::MAX as usize,
                                })?
                            }
                            None => return Err(invalid("index")),
                        },
                        part: 0,
                    };
                    let function = object(call, "function")?;
                    fields(function, &["name", "arguments"])?;
                    let id = optional(call, "id")?;
                    let name = optional(function, "name")?;
                    if id.is_some() || name.is_some() {
                        sink.block(key, BlockKind::Tool, id, name, None)?;
                    }
                    if let Some(arguments) = arguments(function)? {
                        sink.delta(key, BlockKind::Tool, arguments)?;
                    }
                }
            }
            if let Some(function) = delta
                .get("function_call")
                .filter(|v| v.kind() != Kind::Null)
            {
                if delta
                    .get("tool_calls")
                    .is_some_and(|v| v.kind() != Kind::Null)
                {
                    return Err(invalid("function_call and tool_calls"));
                }
                fields(function, &["name", "arguments"])?;
                let key = Key {
                    choice: choice_index,
                    index: 0,
                    part: 0,
                };
                if let Some(name) = optional(function, "name")? {
                    sink.block(key, BlockKind::Tool, None, Some(name), None)?;
                }
                if let Some(arguments) = arguments(function)? {
                    sink.delta(key, BlockKind::Tool, arguments)?;
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason")
            && reason.kind() != Kind::Null
        {
            sink.choice(choice_index, finish_reason(reason, false)?)?;
        }
    }
    Ok(())
}

fn usage_openai(value: Value<'_, '_>, responses: bool) -> Result<Usage, Error> {
    let (input, output, input_details, output_details) = if responses {
        (
            "input_tokens",
            "output_tokens",
            "input_tokens_details",
            "output_tokens_details",
        )
    } else {
        (
            "prompt_tokens",
            "completion_tokens",
            "prompt_tokens_details",
            "completion_tokens_details",
        )
    };
    fields(
        value,
        &[
            input,
            output,
            "total_tokens",
            input_details,
            output_details,
            "prompt_cache_hit_tokens",
            "prompt_cache_miss_tokens",
            "cache_creation_input_tokens",
            "cache_creation_details",
            "cost",
            "x_details",
        ],
    )?;
    if let Some(details) = value.get("x_details") {
        if !responses {
            return Err(Error::Unsupported {
                feature: "unknown stream field",
            });
        }
        // This Responses audit breakdown may repeat aggregate usage. It cannot
        // supply missing counters or change the authoritative top-level totals.
        if details.kind() != Kind::Array
            || details.array().any(|entry| entry.kind() != Kind::Object)
        {
            return Err(invalid("x_details"));
        }
    }
    let mut usage = Usage {
        input: number(value, input)?,
        output: number(value, output)?,
        total: number(value, "total_tokens")?,
        cache_write: number(value, "cache_creation_input_tokens")?,
        cache_miss: number(value, "prompt_cache_miss_tokens")?,
        cost: value
            .get("cost")
            .filter(|v| !v.is_null())
            .map(|v| WireNumber::parse(v.raw()))
            .transpose()?,
        ..Usage::default()
    };
    if let Some(details) = value.get(input_details).filter(|v| !v.is_null()) {
        fields(
            details,
            &[
                "cached_tokens",
                "cached_creation_tokens",
                "cache_write_tokens",
                "cache_creation_input_tokens",
                "cache_write_tokens_details",
            ],
        )?;
        usage.cached = number(details, "cached_tokens")?;
        let alias = number(details, "cached_creation_tokens")?
            .max(number(details, "cache_write_tokens")?)
            .max(number(details, "cache_creation_input_tokens")?);
        if let Some(alias) = alias {
            let effective = match (
                usage.input,
                usage.uncached_input,
                usage.cached,
                usage.input_basis,
            ) {
                (Some(input), Some(uncached), cached, InputCount::Total) => Some(
                    input
                        .checked_sub(uncached)
                        .and_then(|v| v.checked_sub(cached.unwrap_or(0)))
                        .ok_or_else(|| invalid("input partition"))?,
                ),
                _ => usage.cache_write,
            };
            if effective.is_some_and(|v| v != alias) {
                return Err(invalid("cache creation aliases"));
            }
            usage.cache_write = Some(alias);
        }
        if let Some(ttl) = details
            .get("cache_write_tokens_details")
            .filter(|v| !v.is_null())
        {
            fields(ttl, &["ttl_30m_tokens", "ttl_12h_tokens"])?;
            usage.openai_cache_details = true;
            usage.cache_write_30m = number(ttl, "ttl_30m_tokens")?;
            usage.cache_write_12h = number(ttl, "ttl_12h_tokens")?;
        }
    }
    if let Some(details) = value.get(output_details).filter(|v| !v.is_null()) {
        fields(details, &["reasoning_tokens"])?;
        usage.reasoning = number(details, "reasoning_tokens")?;
    }
    if let Some(hit) = number(value, "prompt_cache_hit_tokens")? {
        if usage.cached.is_some_and(|v| v != hit) {
            return Err(invalid("cache read aliases"));
        }
        usage.cached = Some(hit);
    }
    if let Some(ttl) = value.get("cache_creation_details").filter(|v| !v.is_null()) {
        fields(
            ttl,
            &["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"],
        )?;
        usage.anthropic_cache_details = true;
        usage.cache_write_5m = number(ttl, "ephemeral_5m_input_tokens")?;
        usage.cache_write_1h = number(ttl, "ephemeral_1h_input_tokens")?;
    }
    validate_usage(usage)?;
    Ok(usage)
}

fn validate_usage(usage: Usage) -> Result<(), Error> {
    let add = |a: u64, b: u64| a.checked_add(b).ok_or_else(|| invalid("usage overflow"));
    if let (Some(input), Some(cached)) = (usage.input, usage.cached)
        && usage.input_basis == InputCount::Total
        && cached > input
    {
        return Err(invalid("cache usage"));
    }
    if let Some(miss) = usage.cache_miss {
        if usage.input.is_some_and(|v| miss > v) {
            return Err(invalid("cache miss usage"));
        }
        if let Some(hit) = usage.cached {
            let total = add(hit, miss)?;
            if usage.input.is_some_and(|v| v != total) {
                return Err(invalid("cache partition"));
            }
        }
    }
    for (short, long) in [
        (usage.cache_write_5m, usage.cache_write_1h),
        (usage.cache_write_30m, usage.cache_write_12h),
    ] {
        let known = add(short.unwrap_or(0), long.unwrap_or(0))?;
        let _ = known; // Raw receipt observations are not a selected accounting contract.
    }
    if let (Some(input), Some(output)) = (usage.input, usage.output) {
        let output = if usage.output_basis == OutputCount::Visible {
            add(output, usage.reasoning.unwrap_or(0))?
        } else {
            output
        };
        let known = add(add(input, output)?, usage.tool_use_prompt.unwrap_or(0))?;
        if usage.input_basis == InputCount::Total
            && usage
                .total
                .is_some_and(|v| known > v || (usage.tool_use_prompt.is_some() && known != v))
        {
            return Err(invalid("usage total"));
        }
    }
    Ok(())
}

pub(super) fn validate_lifetimes(usage: Usage) -> Result<(), Error> {
    for (short, long) in [
        (usage.cache_write_5m, usage.cache_write_1h),
        (usage.cache_write_30m, usage.cache_write_12h),
    ] {
        let known = short
            .unwrap_or(0)
            .checked_add(long.unwrap_or(0))
            .ok_or_else(|| invalid("usage overflow"))?;
        let effective = match (usage.input, usage.uncached_input, usage.input_basis) {
            (Some(input), Some(uncached), InputCount::Total) => Some(
                input
                    .checked_sub(uncached)
                    .and_then(|v| v.checked_sub(usage.cached.unwrap_or(0)))
                    .ok_or_else(|| invalid("input partition"))?,
            ),
            _ => usage.cache_write,
        };
        if effective.is_some_and(|v| known > v || (short.is_some() && long.is_some() && known != v))
        {
            return Err(invalid("cache lifetime totals"));
        }
    }
    Ok(())
}

pub(super) fn validate_images(value: Value<'_, '_>) -> Result<(), Error> {
    if value.kind() != Kind::Array {
        return Err(invalid("images"));
    }
    for image in value.array() {
        if !eq(image, "type", "image_url") {
            return Err(invalid("image.type"));
        }
        let url = string(object(image, "image_url")?, "url")?;
        if url.len() == 0 {
            return Err(invalid("image_url.url"));
        }
        if let Text::Json(url) = url
            && url.bytes().any(|b| b < 32 || b == 127)
        {
            return Err(invalid("image_url.url"));
        }
        number(image, "index")?;
    }
    Ok(())
}

fn usage_anthropic(value: Value<'_, '_>) -> Result<Usage, Error> {
    if value.is_null() {
        return Ok(Usage::default());
    }
    fields(
        value,
        &[
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "cache_creation",
            "server_tool_use",
            "service_tier",
            "inference_geo",
            "iterations",
        ],
    )?;
    for field in AnthropicUsageField::ALL {
        if let Some(detail) = value.get(field.name()) {
            validate_provider_usage(field, detail)?;
        }
    }
    let ttl = value.get("cache_creation").filter(|v| !v.is_null());
    if let Some(ttl) = ttl {
        fields(
            ttl,
            &["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"],
        )?;
    }
    let usage = Usage {
        cache_write_5m: ttl
            .map(|v| number(v, "ephemeral_5m_input_tokens"))
            .transpose()?
            .flatten(),
        cache_write_1h: ttl
            .map(|v| number(v, "ephemeral_1h_input_tokens"))
            .transpose()?
            .flatten(),
        anthropic_cache_details: ttl.is_some(),
        input: number(value, "input_tokens")?,
        output: number(value, "output_tokens")?,
        cached: number(value, "cache_read_input_tokens")?,
        cache_write: number(value, "cache_creation_input_tokens")?,
        input_basis: InputCount::Uncached,
        ..Usage::default()
    };
    validate_usage(usage)?;
    Ok(usage)
}

pub(super) fn validate_provider_usage(
    field: AnthropicUsageField,
    value: Value<'_, '_>,
) -> Result<(), Error> {
    if value.is_null() {
        return Ok(());
    }
    let valid = match field {
        AnthropicUsageField::ServerToolUse => {
            value.kind() == Kind::Object
                && value.object().all(|(_, value)| value.as_u64().is_some())
        }
        AnthropicUsageField::ServiceTier | AnthropicUsageField::InferenceGeo => {
            value.kind() == Kind::String
        }
        AnthropicUsageField::Iterations => {
            value.kind() == Kind::Array && value.array().all(|entry| entry.kind() == Kind::Object)
        }
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(field.name()))
    }
}

fn anthropic_usage(value: Value<'_, '_>, sink: &mut impl Sink) -> Result<(), Error> {
    let usage = usage_anthropic(value)?;
    // Details retain the provider namespace and exact JSON representation.
    for field in AnthropicUsageField::ALL {
        if let Some(detail) = value.get(field.name()) {
            sink.provider_usage(field, detail)?;
        }
    }
    sink.usage(usage)
}

fn validate_citation(value: Value<'_, '_>) -> Result<(), Error> {
    if value.kind() != Kind::Object || string(value, "type")?.len() == 0 {
        return Err(invalid("citation"));
    }
    for name in [
        "document_index",
        "start_char_index",
        "end_char_index",
        "start_page_number",
        "end_page_number",
        "start_block_index",
        "end_block_index",
        "search_result_index",
    ] {
        number(value, name)?;
    }
    for name in [
        "cited_text",
        "document_title",
        "title",
        "url",
        "encrypted_index",
    ] {
        optional(value, name)?;
    }
    Ok(())
}

pub(super) fn validate_provider_block(value: Value<'_, '_>) -> Result<ProviderBlock, Error> {
    if eq(value, "type", "text") {
        fields(value, &["type", "text", "citations"])?;
        string(value, "text")?;
        if let Some(citations) = value.get("citations").filter(|v| !v.is_null()) {
            if citations.kind() != Kind::Array {
                return Err(invalid("citations"));
            }
            for citation in citations.array() {
                validate_citation(citation)?;
            }
        }
        Ok(ProviderBlock::Text)
    } else if eq(value, "type", "redacted_thinking") {
        fields(value, &["type", "data"])?;
        string(value, "data")?;
        Ok(ProviderBlock::Opaque)
    } else if eq(value, "type", "server_tool_use") {
        fields(value, &["type", "id", "name", "input", "caller"])?;
        if string(value, "id")?.len() == 0 || string(value, "name")?.len() == 0 {
            return Err(invalid("server tool identity"));
        }
        object(value, "input")?;
        if let Some(caller) = value.get("caller").filter(|v| !v.is_null())
            && caller.kind() != Kind::Object
        {
            return Err(invalid("caller"));
        }
        Ok(ProviderBlock::Tool)
    } else if [
        "web_search_tool_result",
        "web_fetch_tool_result",
        "code_execution_tool_result",
        "bash_code_execution_tool_result",
        "text_editor_code_execution_tool_result",
        "tool_search_tool_result",
        "mcp_tool_result",
    ]
    .iter()
    .any(|name| eq(value, "type", name))
    {
        fields(value, &["type", "tool_use_id", "content", "is_error"])?;
        if string(value, "tool_use_id")?.len() == 0 {
            return Err(invalid("tool_use_id"));
        }
        let content = value.get("content").ok_or_else(|| invalid("content"))?;
        if !matches!(content.kind(), Kind::Array | Kind::Object | Kind::String) {
            return Err(invalid("tool result content"));
        }
        if let Some(is_error) = value.get("is_error").filter(|v| !v.is_null())
            && is_error.as_bool().is_none()
        {
            return Err(invalid("is_error"));
        }
        Ok(ProviderBlock::Opaque)
    } else {
        Err(Error::Unsupported {
            feature: "Anthropic provider block",
        })
    }
}

pub(super) fn validate_provider_delta(value: Value<'_, '_>) -> Result<(), Error> {
    fields(value, &["type", "citation"])?;
    if !eq(value, "type", "citations_delta") {
        return Err(invalid("provider delta type"));
    }
    validate_citation(object(value, "citation")?)
}
fn usage_google(value: Value<'_, '_>, interactions: bool) -> Result<Usage, Error> {
    if value.is_null() {
        return Ok(Usage::default());
    }
    let names = if interactions {
        [
            "total_input_tokens",
            "total_output_tokens",
            "total_tokens",
            "total_cached_tokens",
            "total_thought_tokens",
        ]
    } else {
        [
            "promptTokenCount",
            "candidatesTokenCount",
            "totalTokenCount",
            "cachedContentTokenCount",
            "thoughtsTokenCount",
        ]
    };
    let mut allowed = [""; 6];
    allowed[..5].copy_from_slice(&names);
    allowed[5] = "toolUsePromptTokenCount";
    fields(value, &allowed)?;
    let usage = Usage {
        tool_use_prompt: number(value, "toolUsePromptTokenCount")?,
        input: number(value, names[0])?,
        output: number(value, names[1])?,
        total: number(value, names[2])?,
        cached: number(value, names[3])?,
        reasoning: number(value, names[4])?,
        cache_write: None,
        input_basis: InputCount::Total,
        output_basis: OutputCount::Visible,
        ..Usage::default()
    };
    validate_usage(usage)?;
    Ok(usage)
}

fn finish_reason(value: Value<'_, '_>, google: bool) -> Result<FinishReason, Error> {
    let value = value.as_string().ok_or_else(|| invalid("finish reason"))?;
    if ["stop", "end_turn", "stop_sequence", "STOP"]
        .iter()
        .any(|name| value.eq_str(name))
    {
        Ok(FinishReason::Stop)
    } else if value.eq_str("CONTINUATION") && google {
        Ok(FinishReason::Continuation)
    } else if ["length", "max_tokens", "MAX_TOKENS"]
        .iter()
        .any(|name| value.eq_str(name))
    {
        Ok(FinishReason::Length)
    } else if ["tool_calls", "function_call", "tool_use"]
        .iter()
        .any(|name| value.eq_str(name))
    {
        Ok(FinishReason::ToolCalls)
    } else if [
        "content_filter",
        "refusal",
        "SAFETY",
        "RECITATION",
        "IMAGE_SAFETY",
        "BLOCKLIST",
        "PROHIBITED_CONTENT",
        "SPII",
    ]
    .iter()
    .any(|name| value.eq_str(name))
    {
        Ok(FinishReason::Safety)
    } else if google && value.eq_str("FINISH_REASON_UNSPECIFIED") {
        Err(invalid("finishReason"))
    } else {
        Err(Error::Unsupported {
            feature: "finish reason",
        })
    }
}

fn anthropic(value: Value<'_, '_>, sink: &mut impl Sink) -> Result<(), Error> {
    let event_type = value
        .get("type")
        .and_then(Value::as_string)
        .ok_or_else(|| invalid("type"))?;
    if event_type.eq_str("ping") {
        fields(value, &["type"])?;
        return Ok(());
    }
    if event_type.eq_str("message_start") {
        fields(value, &["type", "message"])?;
        let message = object(value, "message")?;
        fields(
            message,
            &[
                "id",
                "type",
                "role",
                "content",
                "model",
                "stop_reason",
                "stop_sequence",
                "usage",
            ],
        )?;
        if message.get("content").is_some() {
            array(message, "content")?;
        }
        if message.get("type").is_some() && !eq(message, "type", "message") {
            return Err(invalid("message.type"));
        }
        if message.get("role").is_some() && !eq(message, "role", "assistant") {
            return Err(invalid("message.role"));
        }
        empty_only(message, "content")?;
        if let Some(usage) = message.get("usage") {
            anthropic_usage(usage, sink)?;
        }
        return sink.begin(optional(message, "id")?, optional(message, "model")?, None);
    }
    if event_type.eq_str("content_block_start") {
        fields(value, &["type", "index", "content_block"])?;
        let key = Key {
            index: index(value, "index")?,
            ..Key::default()
        };
        let block = object(value, "content_block")?;
        if eq(block, "type", "tool_use") {
            fields(block, &["type", "id", "name", "input", "caller"])?;
            crate::protocol::anthropic::validate_direct_tool_caller(block)?;
            sink.block(
                key,
                BlockKind::Tool,
                Some(string(block, "id")?),
                Some(string(block, "name")?),
                None,
            )?;
            if let Some(input) = block.get("input") {
                if input.kind() != Kind::Object {
                    return Err(invalid("tool_use.input"));
                }
                if input.object().next().is_some() {
                    sink.delta(key, BlockKind::Tool, Text::Utf8(input.raw()))?;
                }
            }
        } else if eq(block, "type", "text") {
            fields(block, &["type", "text", "citations"])?;
            if block.get("citations").is_some() {
                validate_provider_block(block)?;
                return sink.provider_block(key, block);
            }
            sink.block(key, BlockKind::Text, None, None, None)?;
            if let Some(text) = optional(block, "text")?
                && text.len() != 0
            {
                sink.delta(key, BlockKind::Text, text)?;
            }
        } else if eq(block, "type", "thinking") {
            fields(block, &["type", "thinking", "signature"])?;
            sink.block(key, BlockKind::Reasoning, None, None, None)?;
            if let Some(text) = optional(block, "thinking")?
                && text.len() != 0
            {
                sink.delta(key, BlockKind::Reasoning, text)?;
            }
            if let Some(text) = optional(block, "signature")?
                && text.len() != 0
            {
                sink.signature(key, text, None)?;
            }
        } else {
            validate_provider_block(block)?;
            return sink.provider_block(key, block);
        }
        return Ok(());
    }
    if event_type.eq_str("content_block_delta") {
        fields(value, &["type", "index", "delta"])?;
        let key = Key {
            index: index(value, "index")?,
            ..Key::default()
        };
        let delta = object(value, "delta")?;
        if eq(delta, "type", "text_delta") {
            fields(delta, &["type", "text"])?;
            sink.delta(key, BlockKind::Text, string(delta, "text")?)
        } else if eq(delta, "type", "input_json_delta") {
            fields(delta, &["type", "partial_json"])?;
            sink.delta(key, BlockKind::Tool, string(delta, "partial_json")?)
        } else if eq(delta, "type", "thinking_delta") {
            fields(delta, &["type", "thinking"])?;
            sink.delta(key, BlockKind::Reasoning, string(delta, "thinking")?)
        } else if eq(delta, "type", "signature_delta") {
            fields(delta, &["type", "signature"])?;
            sink.signature(key, string(delta, "signature")?, None)
        } else if eq(delta, "type", "citations_delta") {
            validate_provider_delta(delta)?;
            sink.provider_delta(key, delta)
        } else {
            Err(Error::Unsupported {
                feature: "Anthropic stream delta",
            })
        }
    } else if event_type.eq_str("content_block_stop") {
        fields(value, &["type", "index"])?;
        sink.close(Key {
            index: index(value, "index")?,
            ..Key::default()
        })
    } else if event_type.eq_str("message_delta") {
        fields(value, &["type", "delta", "usage"])?;
        if let Some(usage) = value.get("usage") {
            anthropic_usage(usage, sink)?;
        }
        let delta = object(value, "delta")?;
        fields(delta, &["stop_reason", "stop_sequence"])?;
        let sequence = optional(delta, "stop_sequence")?;
        if eq(delta, "stop_reason", "stop_sequence") {
            let sequence = sequence.ok_or_else(|| invalid("stop_sequence"))?;
            if sequence.len() == 0 || sequence.len() > 1024 {
                return Err(invalid("stop_sequence"));
            }
            sink.stop_sequence(sequence)?;
        } else if sequence.is_some() {
            return Err(invalid("stop_sequence without matching reason"));
        }
        if let Some(reason) = delta.get("stop_reason")
            && reason.kind() != Kind::Null
        {
            sink.choice(0, finish_reason(reason, false)?)?;
        }
        Ok(())
    } else if event_type.eq_str("message_stop") {
        fields(value, &["type"])?;
        sink.finish(Completion::Completed)
    } else {
        Err(Error::Unsupported {
            feature: "Anthropic stream event",
        })
    }
}

fn responses(value: Value<'_, '_>, sink: &mut impl Sink) -> Result<(), Error> {
    let event_type = value
        .get("type")
        .and_then(Value::as_string)
        .ok_or_else(|| invalid("type"))?;
    if event_type.eq_str("error") {
        return failure(value, true, sink);
    }
    if event_type.eq_str("response.created") || event_type.eq_str("response.in_progress") {
        let response = object(value, "response")?;
        return sink.begin(
            optional(response, "id")?,
            optional(response, "model")?,
            number(response, "created_at")?,
        );
    }
    if event_type.eq_str("response.output_item.added") {
        let item = object(value, "item")?;
        let key = Key {
            index: index(value, "output_index")?,
            ..Key::default()
        };
        if let Some(tool) = responses_tool_kind(item)? {
            sink.block_with_responses_tool(
                key,
                BlockKind::Tool,
                Some(string(item, "call_id")?),
                Some(string(item, "name")?),
                optional(item, "id")?,
                (tool.custom || tool.namespace.is_some()).then_some(tool),
            )?;
            if let Some(input) = optional(item, responses_tool_input_field(tool.custom))?
                && input.len() != 0
            {
                sink.delta(key, BlockKind::Tool, input)?;
            }
        } else if eq(item, "type", "message") {
            if item.get("role").is_some() && !eq(item, "role", "assistant") {
                return Err(invalid("item.role"));
            }
            empty_only(item, "content")?;
        } else if eq(item, "type", "reasoning") {
            // Content and summary parts have separate index spaces.
            empty_only(item, "encrypted_content")?;
        } else {
            return Err(Error::Unsupported {
                feature: "Responses output item",
            });
        }
        return Ok(());
    }
    if event_type.eq_str("response.content_part.added") {
        let part = object(value, "part")?;
        let key = Key {
            index: index(value, "output_index")?,
            part: index(value, "content_index")?,
            choice: 0,
        };
        let kind = if eq(part, "type", "output_text") {
            BlockKind::Text
        } else if eq(part, "type", "refusal") {
            BlockKind::Refusal
        } else if eq(part, "type", "reasoning_text") {
            BlockKind::Reasoning
        } else {
            return Err(Error::Unsupported {
                feature: "Responses content part",
            });
        };
        empty_only(part, "annotations")?;
        sink.block(
            key,
            kind,
            optional(value, "item_id")?,
            None,
            optional(value, "item_id")?,
        )?;
        let field = if kind == BlockKind::Refusal {
            "refusal"
        } else {
            "text"
        };
        if let Some(text) = optional(part, field)?
            && text.len() != 0
        {
            sink.delta(key, kind, text)?;
        }
        return Ok(());
    }
    let custom = event_type.eq_str("response.custom_tool_call_input.delta")
        || event_type.eq_str("response.custom_tool_call_input.done");
    let tool_delta = event_type.eq_str("response.function_call_arguments.delta")
        || event_type.eq_str("response.custom_tool_call_input.delta");
    let tool_done = event_type.eq_str("response.function_call_arguments.done")
        || event_type.eq_str("response.custom_tool_call_input.done");
    if tool_delta || tool_done {
        let key = Key {
            index: index(value, "output_index")?,
            ..Key::default()
        };
        sink.check_responses_tool(
            key,
            ResponsesToolIdentity {
                kind: ResponsesToolKind {
                    custom,
                    namespace: optional(value, "namespace")?,
                },
                item_id: if custom {
                    Some(string(value, "item_id")?)
                } else {
                    optional(value, "item_id")?
                },
                call_id: None,
                name: optional(value, "name")?,
            },
        )?;
        return if tool_delta {
            sink.delta(key, BlockKind::Tool, string(value, "delta")?)
        } else {
            sink.snapshot(
                key,
                BlockKind::Tool,
                string(value, responses_tool_input_field(custom))?,
            )
        };
    }
    let kind = if event_type.eq_str("response.output_text.delta") {
        Some(BlockKind::Text)
    } else if event_type.eq_str("response.refusal.delta") {
        Some(BlockKind::Refusal)
    } else if event_type.eq_str("response.reasoning_summary_text.delta") {
        Some(BlockKind::ReasoningSummary)
    } else if event_type.eq_str("response.reasoning_text.delta") {
        Some(BlockKind::Reasoning)
    } else {
        None
    };
    if let Some(kind) = kind {
        let part = number(value, "content_index")?
            .or(number(value, "summary_index")?)
            .unwrap_or(0);
        let part = u32::try_from(part).map_err(|_| invalid("content_index"))?;
        return sink.delta(
            Key {
                index: index(value, "output_index")?,
                part,
                choice: 0,
            },
            kind,
            string(value, "delta")?,
        );
    }
    // Final snapshots are verified against accumulated deltas, never appended.
    if event_type.eq_str("response.output_text.done")
        || event_type.eq_str("response.refusal.done")
        || event_type.eq_str("response.reasoning_text.done")
    {
        let kind = if event_type.eq_str("response.refusal.done") {
            BlockKind::Refusal
        } else if event_type.eq_str("response.reasoning_text.done") {
            BlockKind::Reasoning
        } else {
            BlockKind::Text
        };
        let key = Key {
            index: index(value, "output_index")?,
            part: u32::try_from(number(value, "content_index")?.unwrap_or(0))
                .map_err(|_| invalid("content_index"))?,
            choice: 0,
        };
        return sink.snapshot(
            key,
            kind,
            string(
                value,
                if kind == BlockKind::Refusal {
                    "refusal"
                } else {
                    "text"
                },
            )?,
        );
    }
    if event_type.eq_str("response.content_part.done") {
        if value.get("part").is_none() {
            // A bare done closes the already indexed content block.
            return sink.close(Key {
                index: index(value, "output_index")?,
                part: index(value, "content_index")?,
                choice: 0,
            });
        }
        let part = object(value, "part")?;
        let kind = if eq(part, "type", "refusal") {
            BlockKind::Refusal
        } else if eq(part, "type", "output_text") {
            BlockKind::Text
        } else if eq(part, "type", "reasoning_text") {
            BlockKind::Reasoning
        } else {
            return Err(Error::Unsupported {
                feature: "Responses final content part",
            });
        };
        return sink.snapshot(
            Key {
                index: index(value, "output_index")?,
                part: index(value, "content_index")?,
                choice: 0,
            },
            kind,
            string(
                part,
                if kind == BlockKind::Refusal {
                    "refusal"
                } else {
                    "text"
                },
            )?,
        );
    }
    if event_type.eq_str("response.reasoning_summary_part.added") {
        let part = object(value, "part")?;
        if !eq(part, "type", "summary_text") {
            return Err(invalid("summary part type"));
        }
        let key = Key {
            choice: 0,
            index: index(value, "output_index")?,
            part: index(value, "summary_index")?,
        };
        sink.block(
            key,
            BlockKind::ReasoningSummary,
            None,
            None,
            optional(value, "item_id")?,
        )?;
        if let Some(text) = optional(part, "text")?
            && text.len() != 0
        {
            sink.delta(key, BlockKind::ReasoningSummary, text)?;
        }
        return Ok(());
    }
    if event_type.eq_str("response.reasoning_summary_part.done")
        || event_type.eq_str("response.reasoning_summary_text.done")
    {
        let text = if event_type.eq_str("response.reasoning_summary_part.done") {
            let part = object(value, "part")?;
            if !eq(part, "type", "summary_text") {
                return Err(invalid("summary part type"));
            }
            string(part, "text")?
        } else {
            string(value, "text")?
        };
        return sink.snapshot(
            Key {
                choice: 0,
                index: index(value, "output_index")?,
                part: index(value, "summary_index")?,
            },
            BlockKind::ReasoningSummary,
            text,
        );
    }
    if event_type.eq_str("response.output_item.done") {
        let key = Key {
            index: index(value, "output_index")?,
            ..Key::default()
        };
        let item = object(value, "item")?;
        if eq(item, "type", "message") {
            array(item, "content")?;
            if item
                .get("content")
                .is_some_and(|content| content.array().next().is_none())
            {
                // No content_part.added exists for an empty message. Represent
                // the completed item with an empty block, without fabricating a
                // text delta. A previous part at this key makes this duplicate
                // start fail lifecycle validation instead of discarding text.
                sink.block(
                    key,
                    BlockKind::Text,
                    optional(item, "id")?,
                    None,
                    optional(item, "id")?,
                )?;
            }
        }
        response_snapshot(item, key.index, sink)?;
        if eq(item, "status", "incomplete") {
            sink.incomplete(key)?;
        }
        return sink.close(key);
    }
    if [
        "response.completed",
        "response.incomplete",
        "response.failed",
    ]
    .iter()
    .any(|name| event_type.eq_str(name))
    {
        let response = object(value, "response")?;
        let id = optional(response, "id")?;
        let model = optional(response, "model")?;
        let created = number(response, "created_at")?;
        if id.is_some() || model.is_some() || created.is_some() {
            sink.begin(id, model, created)?;
        }
        if let Some(usage) = response.get("usage")
            && usage.kind() != Kind::Null
        {
            sink.usage(usage_openai(usage, true)?)?;
        }
        if let Some(error) = error_payload(response) {
            return failure(error, false, sink);
        }
        if event_type.eq_str("response.failed") {
            return Err(invalid("error"));
        }
        let completion = if event_type.eq_str("response.incomplete") {
            Completion::Incomplete
        } else {
            Completion::Completed
        };
        let mut tools = false;
        if let Some(output) = response.get("output") {
            if output.kind() != Kind::Array {
                return Err(invalid("output"));
            }
            for (output_index, item) in output.array().enumerate() {
                tools |= eq(item, "type", "function_call") || eq(item, "type", "custom_tool_call");
                response_snapshot(
                    item,
                    u32::try_from(output_index).map_err(|_| invalid("output_index"))?,
                    sink,
                )?;
            }
        }
        sink.choice(
            0,
            if completion == Completion::Incomplete {
                let details = object(response, "incomplete_details")?;
                if eq(details, "reason", "max_output_tokens") {
                    FinishReason::Length
                } else if eq(details, "reason", "content_filter") {
                    FinishReason::Safety
                } else {
                    return Err(Error::Unsupported {
                        feature: "Responses incomplete reason",
                    });
                }
            } else if tools {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            },
        )?;
        return sink.finish(completion);
    }
    Err(Error::Unsupported {
        feature: "Responses stream event",
    })
}

fn responses_tool_kind<'a>(item: Value<'a, '_>) -> Result<Option<ResponsesToolKind<'a>>, Error> {
    let custom = eq(item, "type", "custom_tool_call");
    if !custom && !eq(item, "type", "function_call") {
        return Ok(None);
    }
    Ok(Some(ResponsesToolKind {
        custom,
        namespace: optional(item, "namespace")?,
    }))
}

const fn responses_tool_input_field(custom: bool) -> &'static str {
    if custom { "input" } else { "arguments" }
}

fn response_snapshot(
    item: Value<'_, '_>,
    output_index: u32,
    sink: &mut impl Sink,
) -> Result<(), Error> {
    let key = Key {
        index: output_index,
        ..Key::default()
    };
    if let Some(tool) = responses_tool_kind(item)? {
        sink.check_responses_tool(
            key,
            ResponsesToolIdentity {
                kind: tool,
                item_id: optional(item, "id")?,
                call_id: optional(item, "call_id")?,
                name: optional(item, "name")?,
            },
        )?;
        return sink.snapshot(
            key,
            BlockKind::Tool,
            string(item, responses_tool_input_field(tool.custom))?,
        );
    }
    if eq(item, "type", "message") {
        array(item, "content")?;
        for (index, part) in item
            .get("content")
            .ok_or_else(|| invalid("content"))?
            .array()
            .enumerate()
        {
            let kind = if eq(part, "type", "refusal") {
                BlockKind::Refusal
            } else if eq(part, "type", "output_text") {
                BlockKind::Text
            } else {
                return Err(Error::Unsupported {
                    feature: "Responses final content",
                });
            };
            sink.snapshot(
                Key {
                    part: u32::try_from(index).map_err(|_| invalid("content_index"))?,
                    ..key
                },
                kind,
                string(
                    part,
                    if kind == BlockKind::Refusal {
                        "refusal"
                    } else {
                        "text"
                    },
                )?,
            )?;
        }
        return Ok(());
    }
    if eq(item, "type", "reasoning") {
        empty_only(item, "encrypted_content")?;
        if let Some(summary) = item.get("summary").filter(|v| !v.is_null()) {
            if summary.kind() != Kind::Array {
                return Err(invalid("summary"));
            }
            for (part, summary) in summary.array().enumerate() {
                if !eq(summary, "type", "summary_text") {
                    return Err(invalid("summary part type"));
                }
                sink.snapshot(
                    Key {
                        choice: 0,
                        index: output_index,
                        part: u32::try_from(part).map_err(|_| invalid("summary_index"))?,
                    },
                    BlockKind::ReasoningSummary,
                    string(summary, "text")?,
                )?;
            }
        }
        if let Some(content) = item.get("content").filter(|v| !v.is_null()) {
            if content.kind() != Kind::Array {
                return Err(invalid("reasoning content"));
            }
            for (part, text) in content.array().enumerate() {
                if !eq(text, "type", "reasoning_text") {
                    return Err(invalid("reasoning content type"));
                }
                sink.snapshot(
                    Key {
                        choice: 0,
                        index: output_index,
                        part: u32::try_from(part).map_err(|_| invalid("content_index"))?,
                    },
                    BlockKind::Reasoning,
                    string(text, "text")?,
                )?;
            }
        }
        return Ok(());
    }
    Err(Error::Unsupported {
        feature: "Responses final item",
    })
}

fn google(value: Value<'_, '_>, sink: &mut impl Sink) -> Result<(), Error> {
    fields(
        value,
        &[
            "candidates",
            "usageMetadata",
            "modelVersion",
            "responseId",
            "promptFeedback",
            "createTime",
        ],
    )?;
    if let Some(feedback) = value.get("promptFeedback")
        && feedback.get("blockReason").is_some()
    {
        string(feedback, "blockReason")?;
        sink.begin(
            optional(value, "responseId")?,
            optional(value, "modelVersion")?,
            None,
        )?;
        if let Some(usage) = value.get("usageMetadata") {
            sink.usage(usage_google(usage, false)?)?;
        }
        return sink.choice(0, FinishReason::Safety);
    }
    if let Some(usage) = value.get("usageMetadata") {
        sink.usage(usage_google(usage, false)?)?;
    }
    sink.begin(
        optional(value, "responseId")?,
        optional(value, "modelVersion")?,
        None,
    )?;
    let Some(candidates) = value.get("candidates") else {
        return Ok(());
    };
    if candidates.kind() != Kind::Array {
        return Err(invalid("candidates"));
    }
    for candidate in candidates.array() {
        fields(
            candidate,
            &[
                "index",
                "content",
                "finishReason",
                "safetyRatings",
                "citationMetadata",
                "tokenCount",
                "groundingMetadata",
                "avgLogprobs",
                "logprobsResult",
                "finishMessage",
                "continuationToken",
            ],
        )?;
        for name in ["citationMetadata", "logprobsResult"] {
            empty_only(candidate, name)?;
        }
        for (name, field) in [
            ("safetyRatings", DroppedField::SafetyRatings),
            ("finishMessage", DroppedField::FinishMessage),
            ("avgLogprobs", DroppedField::AverageLogprobs),
        ] {
            if candidate
                .get(name)
                .is_some_and(|value| !is_null_or_empty(value))
            {
                sink.extension(field)?;
            }
        }
        let choice = number(candidate, "index")?.unwrap_or(0);
        let choice = u32::try_from(choice).map_err(|_| invalid("index"))?;
        if let Some(metadata) = candidate.get("groundingMetadata") {
            validate_grounding(metadata)?;
            sink.grounding(choice, metadata.raw_value())?;
        }
        if let Some(content) = candidate.get("content") {
            fields(content, &["role", "parts"])?;
            if content.get("role").is_some() && !eq(content, "role", "model") {
                return Err(invalid("content.role"));
            }
            array(content, "parts")?;
            for (part_index, part) in content
                .get("parts")
                .ok_or_else(|| invalid("parts"))?
                .array()
                .enumerate()
            {
                fields(
                    part,
                    &[
                        "text",
                        "thought",
                        "thoughtSignature",
                        "functionCall",
                        "inlineData",
                        "fileData",
                        "functionResponse",
                        "executableCode",
                        "codeExecutionResult",
                    ],
                )?;
                if let Some(text) = optional(part, "text")? {
                    let kind = if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        BlockKind::ReasoningSummary
                    } else {
                        BlockKind::Text
                    };
                    let key = Key {
                        choice,
                        index: if kind == BlockKind::Text {
                            u32::MAX
                        } else {
                            u32::MAX - 2
                        },
                        part: u32::try_from(part_index).map_err(|_| invalid("parts"))?,
                    };
                    sink.gemini_part(
                        key,
                        kind,
                        Some(text),
                        optional(part, "thoughtSignature")?,
                        Text::Utf8(part.raw_value().raw()),
                    )?;
                } else if let Some(function) = part.get("functionCall") {
                    fields(function, &["id", "name", "args"])?;
                    let key = Key {
                        choice,
                        index: u32::try_from(part_index).map_err(|_| invalid("parts"))?,
                        part: 0,
                    };
                    let arguments = object(function, "args")?;
                    sink.complete_tool(
                        key,
                        optional(function, "id")?,
                        string(function, "name")?,
                        Text::Utf8(arguments.raw()),
                        optional(part, "thoughtSignature")?,
                    )?;
                } else if let Some(signature) = optional(part, "thoughtSignature")? {
                    sink.gemini_part(
                        Key {
                            choice,
                            index: u32::MAX - 2,
                            part: u32::try_from(part_index).map_err(|_| invalid("parts"))?,
                        },
                        BlockKind::ReasoningSummary,
                        None,
                        Some(signature),
                        Text::Utf8(part.raw_value().raw()),
                    )?;
                } else {
                    return Err(Error::Unsupported {
                        feature: "Gemini streamed media or server tool",
                    });
                }
            }
        }
        if let Some(token) = optional(candidate, "continuationToken")? {
            if token.len() == 0 {
                return Err(invalid("continuationToken"));
            }
            sink.continuation(choice, token)?;
        }
        if let Some(reason) = candidate.get("finishReason") {
            sink.choice(choice, finish_reason(reason, true)?)?;
        }
    }
    Ok(())
}

fn interactions(value: Value<'_, '_>, sink: &mut impl Sink) -> Result<(), Error> {
    let event_type = value
        .get("event_type")
        .and_then(Value::as_string)
        .ok_or_else(|| invalid("event_type"))?;
    if event_type.eq_str("interaction.created") {
        let interaction = object(value, "interaction")?;
        return sink.begin(
            optional(interaction, "id")?,
            optional(interaction, "model")?,
            None,
        );
    }
    if event_type.eq_str("interaction.status_update") {
        if eq(value, "status", "in_progress") || eq(value, "status", "requires_action") {
            return Ok(());
        }
        if eq(value, "status", "cancelled") {
            return sink.finish(Completion::Cancelled);
        }
        return Err(Error::Unsupported {
            feature: "Interactions status transition",
        });
    }
    if event_type.eq_str("step.start") {
        let key = Key {
            index: index(value, "index")?,
            ..Key::default()
        };
        let step = object(value, "step")?;
        if eq(step, "type", "model_output") {
            empty_only(step, "content")?;
            sink.block(key, BlockKind::Text, None, None, None)
        } else if eq(step, "type", "thought") {
            sink.block(key, BlockKind::ReasoningSummary, None, None, None)
        } else if eq(step, "type", "function_call") {
            sink.block(
                key,
                BlockKind::Tool,
                Some(string(step, "id")?),
                Some(string(step, "name")?),
                None,
            )?;
            if let Some(arguments) = step.get("arguments") {
                if arguments.kind() != Kind::Object {
                    return Err(invalid("arguments"));
                }
                if arguments.object().next().is_some() {
                    sink.delta(key, BlockKind::Tool, Text::Utf8(arguments.raw()))?;
                }
            }
            Ok(())
        } else {
            Err(Error::Unsupported {
                feature: "Interactions server-tool/agent step",
            })
        }
    } else if event_type.eq_str("step.delta") {
        let key = Key {
            index: index(value, "index")?,
            ..Key::default()
        };
        let delta = object(value, "delta")?;
        if eq(delta, "type", "text") {
            sink.delta(key, BlockKind::Text, string(delta, "text")?)
        } else if eq(delta, "type", "arguments_delta") {
            sink.delta(key, BlockKind::Tool, string(delta, "arguments")?)
        } else if eq(delta, "type", "thought_summary") {
            sink.delta(
                key,
                BlockKind::ReasoningSummary,
                string(object(delta, "content")?, "text")?,
            )
        } else if eq(delta, "type", "thought_signature") {
            sink.signature(key, string(delta, "signature")?, None)
        } else {
            Err(Error::Unsupported {
                feature: "Interactions media delta",
            })
        }
    } else if event_type.eq_str("step.stop") {
        if let Some(usage) = value.get("usage") {
            sink.usage(usage_google(usage, true)?)?;
        }
        sink.close(Key {
            index: index(value, "index")?,
            ..Key::default()
        })
    } else if event_type.eq_str("interaction.completed") {
        let interaction = object(value, "interaction")?;
        if let Some(usage) = interaction.get("usage") {
            sink.usage(usage_google(usage, true)?)?;
        }
        let completion = if eq(interaction, "status", "requires_action") {
            Completion::RequiresAction
        } else if eq(interaction, "status", "incomplete")
            || eq(interaction, "status", "budget_exceeded")
        {
            Completion::Incomplete
        } else if eq(interaction, "status", "cancelled") {
            Completion::Cancelled
        } else if eq(interaction, "status", "failed") {
            Completion::Failed
        } else if eq(interaction, "status", "completed") {
            Completion::Completed
        } else {
            return Err(invalid("interaction.status"));
        };
        sink.choice(
            0,
            match completion {
                Completion::RequiresAction => FinishReason::ToolCalls,
                Completion::Incomplete => FinishReason::Length,
                _ => FinishReason::Stop,
            },
        )?;
        sink.finish(completion)
    } else {
        Err(Error::Unsupported {
            feature: "Interactions stream event",
        })
    }
}

pub(super) fn validate_grounding(value: Value<'_, '_>) -> Result<(), Error> {
    if value.kind() != Kind::Object {
        return Err(invalid("groundingMetadata"));
    }
    if let Some(queries) = value.get("webSearchQueries") {
        if queries.kind() != Kind::Array {
            return Err(invalid("webSearchQueries"));
        }
        for query in queries.array() {
            if query.as_string().is_none() {
                return Err(invalid("webSearchQueries"));
            }
        }
    }
    if let Some(chunks) = value.get("groundingChunks") {
        if chunks.kind() != Kind::Array {
            return Err(invalid("groundingChunks"));
        }
        for chunk in chunks.array() {
            if let Some(web) = chunk.get("web") {
                string(web, "uri")?;
            }
        }
    }
    Ok(())
}
