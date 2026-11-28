use super::{invalid, write_component};
use crate::{Error, Protocol, json::Writer};

/// The standard HTTP operation for a generation protocol. Streaming changes
/// the path and query only for Gemini GenerateContent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GenerationEndpoint {
    protocol: Protocol,
    stream: bool,
}

impl GenerationEndpoint {
    pub const fn new(protocol: Protocol, stream: bool) -> Self {
        Self { protocol, stream }
    }

    pub const fn api_version(self) -> &'static str {
        match self.protocol {
            Protocol::GeminiGenerateContent => "v1beta",
            _ => "v1",
        }
    }

    /// Fixed segments to append to a versioned provider base URL.
    pub const fn segments(self) -> &'static [&'static str] {
        match self.protocol {
            Protocol::OpenAiCompletions => &["completions"],
            Protocol::OpenAiChat => &["chat", "completions"],
            Protocol::OpenAiResponses => &["responses"],
            Protocol::AnthropicMessages => &["messages"],
            Protocol::GeminiGenerateContent => &["models"],
            Protocol::GeminiInteractions => &["interactions"],
        }
    }

    /// A Gemini action follows the model ID in the same path segment.
    pub const fn model_action(self) -> Option<&'static str> {
        match (self.protocol, self.stream) {
            (Protocol::GeminiGenerateContent, false) => Some("generateContent"),
            (Protocol::GeminiGenerateContent, true) => Some("streamGenerateContent"),
            _ => None,
        }
    }

    pub const fn query(self) -> Option<&'static str> {
        match (self.protocol, self.stream) {
            (Protocol::GeminiGenerateContent, true) => Some("alt=sse"),
            _ => None,
        }
    }

    pub const fn is_streaming(self) -> bool {
        self.stream
    }

    /// Parse an already URL-decoded Gemini model/action segment. Only the
    /// streaming representation query is part of this codec.
    pub fn parse_gemini_segment<'a>(
        segment: &'a str,
        query: Option<&str>,
    ) -> Result<(Self, &'a str), Error> {
        let (model, action) = segment
            .rsplit_once(':')
            .ok_or_else(|| invalid("model action", "expected a model and a Gemini operation"))?;
        let endpoint = [false, true]
            .into_iter()
            .map(|stream| Self::new(Protocol::GeminiGenerateContent, stream))
            .find(|endpoint| endpoint.model_action() == Some(action))
            .ok_or(Error::Unsupported {
                feature: "Gemini model operation",
            })?;
        if query.is_some() && query != endpoint.query() {
            return Err(invalid("query", "unexpected Gemini generation query"));
        }
        validate_model(model)?;
        Ok((endpoint, model))
    }

    /// Write the standard absolute path and any required streaming query.
    /// Gemini requires a model ID. The other protocols carry it in the body.
    pub fn write_path(self, model: Option<&str>, output: &mut [u8]) -> Result<usize, Error> {
        let mut writer = Writer::new(output);
        writer.byte(b'/');
        writer.raw(self.api_version().as_bytes());
        for segment in self.segments() {
            writer.byte(b'/');
            writer.raw(segment.as_bytes());
        }
        match (self.model_action(), model) {
            (Some(action), Some(model)) => {
                validate_model(model)?;
                writer.byte(b'/');
                write_component(&mut writer, model.as_bytes());
                writer.byte(b':');
                writer.raw(action.as_bytes());
            }
            (None, None) => {}
            _ => return Err(invalid("model", "model ID does not match endpoint")),
        }
        if let Some(query) = self.query() {
            writer.byte(b'?');
            writer.raw(query.as_bytes());
        }
        writer.finish()
    }
}

fn validate_model(model: &str) -> Result<(), Error> {
    if model.is_empty() || model.chars().any(char::is_control) {
        return Err(invalid(
            "model",
            "expected a nonempty model ID without control characters",
        ));
    }
    Ok(())
}
