//! Decode complete SSE events before applying Lumi's provider event policy.
use rune_sse::{Options, Parser};
use serde_json::{Value, json};

const MAX_EVENT: usize = 32 * 1024 * 1024;

pub(super) struct Decoder {
    parser: Parser,
    partial: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Self {
        // The gateway never reconnects using a provider event ID.
        Self::new(
            Options::default()
                .with_max_id_len(0)
                .with_max_line_len(MAX_EVENT - 1)
                .with_max_event_len(MAX_EVENT),
        )
    }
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
    fn new(options: Options) -> Self {
        Self {
            parser: Parser::with_options(options),
            partial: Vec::new(),
        }
    }

    // SSE normally substitutes invalid UTF-8. Reject corrupt tool arguments
    // instead. Only a split code point (at most three bytes) needs saving.
    fn feed(&mut self, bytes: &[u8]) -> Result<(), DecodeError> {
        let mut joined;
        let input = if self.partial.is_empty() {
            bytes
        } else {
            joined = std::mem::take(&mut self.partial);
            joined.extend_from_slice(bytes);
            &joined
        };
        match std::str::from_utf8(input) {
            Ok(_) => self.parser.push(input),
            Err(e) => {
                let (valid, tail) = input.split_at(e.valid_up_to());
                self.parser.push(valid);
                if e.error_len().is_some() {
                    return Err(DecodeError::Invalid);
                }
                self.partial.extend_from_slice(tail);
            }
        }
        Ok(())
    }

    pub(super) fn push(
        &mut self,
        bytes: &[u8],
    ) -> impl Iterator<Item = Result<Event, DecodeError>> + '_ {
        let error = self.feed(bytes).err().map(Err);
        // Deliver complete events before any invalid bytes later in this chunk.
        std::iter::from_fn(|| self.parser.next_event())
            .filter_map(|result| match result {
                Ok(event) => Event::parse(&event.data).transpose(),
                Err(
                    rune_sse::Error::LineTooLong { .. } | rune_sse::Error::EventTooLarge { .. },
                ) => Some(Err(DecodeError::Oversized)),
                Err(_) => Some(Err(DecodeError::Invalid)),
            })
            .chain(error)
    }
}

impl Event {
    fn parse(raw: &str) -> Result<Option<Self>, DecodeError> {
        let mut event: Value = serde_json::from_str(raw).map_err(|_| DecodeError::Invalid)?;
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

    fn check_splits(input: &[u8], expected: &[Result<Event, DecodeError>]) {
        for cut in 0..=input.len() {
            let mut decoder = Decoder::default();
            let mut events: Vec<_> = decoder.push(&input[..cut]).collect();
            // The gateway terminates the stream on the first error.
            if !events.last().is_some_and(Result::is_err) {
                events.extend(decoder.push(&input[cut..]));
            }
            assert_eq!(events, expected, "split at byte {cut}");
        }
    }

    #[test]
    fn every_byte_boundary_keeps_utf8_and_multiple_events_intact() {
        let input = concat!(
            ": keepalive\r\n\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"café 🍵\"}\r\n\r\n",
            "data:{\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        )
        .as_bytes();
        let delta = json!({"type":"response.output_text.delta","delta":"café 🍵"});
        let complete = json!({"status":"completed"});
        check_splits(
            input,
            &[Ok(Event::Forward(delta)), Ok(Event::Completed(complete))],
        );
    }

    #[test]
    fn a_complete_response_precedes_later_malformed_utf8_at_every_split() {
        let response = json!({
            "id":"resp_demo","status":"completed",
            "usage":{"input_tokens":34,"output_tokens":8,"total_tokens":42}
        });
        let event = json!({"type":"response.completed","response":response});
        let mut stream = format!("data: {event}\n\n").into_bytes();
        stream.extend_from_slice(b"data: \xff\n\n");
        check_splits(
            &stream,
            &[Ok(Event::Completed(response)), Err(DecodeError::Invalid)],
        );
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
    fn waits_for_a_complete_event_before_reporting_completion() {
        let mut decoder = Decoder::default();
        let data = b"data: {\"type\":\"response.completed\",\ndata: \"response\":{\"status\":\"completed\"}}\n";
        assert!(decoder.push(data).next().is_none());
        assert!(matches!(
            decoder.push(b"\n").next(),
            Some(Ok(Event::Completed(_)))
        ));
    }

    #[test]
    fn limits_partial_lines_and_multiline_events() {
        let mut decoder = Decoder::new(
            Options::default()
                .with_max_line_len(16)
                .with_max_event_len(10),
        );
        assert!(decoder.push(b"data: 1234567890").next().is_none());
        assert_eq!(decoder.push(b"0").next(), Some(Err(DecodeError::Oversized)));
        assert_eq!(
            decoder.push(b"\n\ndata: 123456\ndata: 78901\n\n").next(),
            Some(Err(DecodeError::Oversized))
        );
    }

    #[test]
    fn malformed_utf8_cannot_change_a_tool_argument() {
        let mut decoder = Decoder::default();
        assert!(
            decoder
                .push(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"\xc3")
                .next()
                .is_none()
        );
        assert_eq!(
            decoder.push(b"!\"}\n\n").next(),
            Some(Err(DecodeError::Invalid))
        );
    }

    #[test]
    fn malformed_or_unfinished_data_cannot_complete_a_response() {
        for block in [
            "data: {bad}\n\n",
            "data: false\n\n",
            "data: {\"type\":\"response.completed\"}\n\n",
        ] {
            assert_eq!(
                Decoder::default().push(block.as_bytes()).next(),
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
