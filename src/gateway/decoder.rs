//! OpenAI Responses emits one JSON document per SSE data line. Decode bytes
//! before inspecting events so network boundaries can fall inside UTF-8.
use serde_json::{Value, json};

const MAX_LINE: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Decoder {
    line: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub(super) enum DecodeError {
    Oversized,
    Invalid,
}

#[derive(Debug, PartialEq)]
pub(super) enum Event {
    Forward(Value),
    Completed(Value),
    Incomplete(Value),
    Failed(Value),
    Error,
}

impl Decoder {
    pub(super) fn push<'a>(
        &'a mut self,
        bytes: &'a [u8],
    ) -> impl Iterator<Item = Result<Event, DecodeError>> + 'a {
        bytes
            .split_inclusive(|b| *b == b'\n')
            .filter_map(move |piece| {
                if piece.len() > MAX_LINE - self.line.len() {
                    self.line.clear();
                    return Some(Err(DecodeError::Oversized));
                }
                self.line.extend_from_slice(piece);
                if !self.line.ends_with(b"\n") {
                    return None;
                }
                let event = self
                    .line
                    .strip_prefix(b"data:")
                    .and_then(|raw| Event::parse(raw).transpose());
                self.line.clear();
                event
            })
    }
}

impl Event {
    fn parse(raw: &[u8]) -> Result<Option<Self>, DecodeError> {
        let mut event: Value = serde_json::from_slice(raw).map_err(|_| DecodeError::Invalid)?;
        let kind = event["type"].as_str().ok_or(DecodeError::Invalid)?;
        Ok(match kind {
            "response.output_item.added" | "response.output_item.done"
                if matches!(
                    event["item"]["type"].as_str(),
                    Some("message" | "function_call")
                ) =>
            {
                Some(Self::Forward(event))
            }
            "response.output_text.delta" | "response.refusal.delta" => Some(Self::Forward(event)),
            "response.completed" => {
                if event["response"]["status"] != "completed" {
                    return Err(DecodeError::Invalid);
                }
                Some(Self::Completed(event["response"].take()))
            }
            "response.incomplete" => Some(Self::Incomplete(event["response"].take())),
            "response.failed" => Some(Self::Failed(event["response"].take())),
            "error" => Some(Self::Error),
            // Ignore provider-internal output and unknown event types.
            _ => None,
        })
    }

    // Account for terminal usage before discarding private provider fields.
    pub(super) fn response(&self) -> Option<&Value> {
        match self {
            Self::Completed(response) | Self::Failed(response) | Self::Incomplete(response) => {
                Some(response)
            }
            Self::Forward(_) | Self::Error => None,
        }
    }

    pub(super) fn into_public(self) -> Result<Value, &'static str> {
        match self {
            Self::Forward(event) => Ok(event),
            Self::Completed(response) => Ok(json!({
                "type": "response.completed",
                "response": {"status": "completed", "usage": response["usage"]}
            })),
            Self::Incomplete(_) => Err("incomplete"),
            Self::Failed(_) | Self::Error => Err("provider_failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_boundary_keeps_utf8_and_multiple_events_intact() {
        let input = concat!(
            ": keepalive\r\n\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"café 🍵\"}\r\n\r\n",
            "data:{\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        )
        .as_bytes();
        let expected = [
            Event::Forward(json!({"type":"response.output_text.delta","delta":"café 🍵"})),
            Event::Completed(json!({"status":"completed"})),
        ];
        for i in 0..=input.len() {
            let mut decoder = Decoder::default();
            let mut events: Vec<_> = decoder.push(&input[..i]).map(Result::unwrap).collect();
            events.extend(decoder.push(&input[i..]).map(Result::unwrap));
            assert_eq!(events, expected, "split at byte {i}");
        }
    }

    #[test]
    fn only_public_items_and_final_usage_reach_pi() {
        let payload = concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\"}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",",
            "\"output\":[{\"type\":\"reasoning\"}],\"usage\":{\"total_tokens\":12}}}\n\n",
        );
        let events: Vec<_> = Decoder::default()
            .push(payload.as_bytes())
            .map(|event| event.unwrap().into_public().unwrap())
            .collect();
        assert_eq!(
            events,
            [
                json!({"type":"response.output_item.done","item":{"type":"function_call"}}),
                json!({"type":"response.completed","response":{"status":"completed","usage":{"total_tokens":12}}}),
            ]
        );
    }

    #[test]
    fn unsuccessful_responses_keep_usage_without_exposing_raw_output() {
        for (kind, reason) in [
            ("response.incomplete", "incomplete"),
            ("response.failed", "provider_failed"),
        ] {
            let line = format!(
                "data: {}\n\n",
                json!({
                    "type":kind, "response":{"usage":{"total_tokens":12},"output":["private"]}
                })
            );
            let event = Decoder::default()
                .push(line.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(event.response().unwrap()["usage"]["total_tokens"], 12);
            assert_eq!(event.into_public(), Err(reason));
        }
    }

    #[test]
    fn malformed_or_unfinished_data_cannot_complete_a_response() {
        for line in [
            "data: {bad}\n",
            "data: false\n",
            "data: {\"type\":\"response.completed\"}\n",
        ] {
            assert_eq!(
                Decoder::default().push(line.as_bytes()).next(),
                Some(Err(DecodeError::Invalid))
            );
        }
        assert!(
            Decoder::default()
                .push(b"data: {\"type\":\"response.completed\"")
                .next()
                .is_none()
        );
    }
}
