use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use hyper::body::Frame;
use serde_json::Value;
use std::convert::Infallible;
use tokio::sync::broadcast;

/// Event names copied from Grok's failure at 2026-11-14 11:47:
/// `unknown variant responsesapi.websocket_timing, expected one of ...`.
/// The list is sorted for binary search. Any other SSE event name fails the turn.
const GROK_ACCEPTED_EVENTS: &[&str] = &[
    "error",
    "response.code_interpreter_call.completed",
    "response.code_interpreter_call.in_progress",
    "response.code_interpreter_call.interpreting",
    "response.code_interpreter_call_code.delta",
    "response.code_interpreter_call_code.done",
    "response.completed",
    "response.content_part.added",
    "response.content_part.done",
    "response.created",
    "response.custom_tool_call_input.delta",
    "response.custom_tool_call_input.done",
    "response.failed",
    "response.file_search_call.completed",
    "response.file_search_call.in_progress",
    "response.file_search_call.searching",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.image_generation_call.completed",
    "response.image_generation_call.generating",
    "response.image_generation_call.in_progress",
    "response.image_generation_call.partial_image",
    "response.in_progress",
    "response.incomplete",
    "response.mcp_call.completed",
    "response.mcp_call.failed",
    "response.mcp_call.in_progress",
    "response.mcp_call_arguments.delta",
    "response.mcp_call_arguments.done",
    "response.mcp_list_tools.completed",
    "response.mcp_list_tools.failed",
    "response.mcp_list_tools.in_progress",
    "response.output_item.added",
    "response.output_item.done",
    "response.output_text.annotation.added",
    "response.output_text.delta",
    "response.output_text.done",
    "response.queued",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
    "response.refusal.delta",
    "response.refusal.done",
    "response.web_search_call.completed",
    "response.web_search_call.in_progress",
    "response.web_search_call.searching",
];

#[derive(Default)]
struct GrokCompatFilter {
    buffer: Vec<u8>,
}

impl GrokCompatFilter {
    fn push(&mut self, chunk: &[u8], log_tx: &broadcast::Sender<String>, request_id: &str) -> Vec<u8> {
        self.buffer.extend_from_slice(chunk);
        let mut output = Vec::new();

        while let Some((pos, delim_len)) = find_frame_delimiter(&self.buffer) {
            let frame: Vec<u8> = self.buffer[..pos].to_vec();
            let delimiter: Vec<u8> = self.buffer[pos..pos + delim_len].to_vec();
            self.buffer.drain(..pos + delim_len);
            if let Some(event) = grok_incompatible_event_name(&frame) {
                log_dropped(log_tx, request_id, &event);
                continue;
            }
            output.extend(frame);
            output.extend(delimiter);
        }

        output
    }

    fn finish(&mut self, log_tx: &broadcast::Sender<String>, request_id: &str) -> Vec<u8> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        let rest = std::mem::take(&mut self.buffer);
        if let Some(event) = grok_incompatible_event_name(&rest) {
            log_dropped(log_tx, request_id, &event);
            Vec::new()
        } else {
            rest
        }
    }
}

fn log_dropped(log_tx: &broadcast::Sender<String>, request_id: &str, event: &str) {
    let message = format!("[Req] #{} dropped unsupported SSE event {event}", request_id);
    let _ = log_tx.send(message.clone());
    if let Some(logger) = crate::logger::AppLogger::get() {
        logger.log(&message);
    }
}

fn find_frame_delimiter(buffer: &[u8]) -> Option<(usize, usize)> {
    let lf = buffer.windows(2).position(|window| window == b"\n\n").map(|idx| (idx, 2));
    let crlf = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|idx| (idx, 4));
    match (lf, crlf) {
        (Some(lf_match), Some(crlf_match)) => Some(if lf_match.0 <= crlf_match.0 {
            lf_match
        } else {
            crlf_match
        }),
        (Some(lf_match), None) => Some(lf_match),
        (None, Some(crlf_match)) => Some(crlf_match),
        (None, None) => None,
    }
}

fn rejected_event_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || GROK_ACCEPTED_EVENTS.binary_search(&name).is_ok() {
        None
    } else {
        Some(name.to_string())
    }
}

/// `dropResponseMetadata` is the Grok compatibility switch. It drops native Responses
/// frames whose SSE name or JSON `type` is outside Grok's parser.
fn grok_incompatible_event_name(frame: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(frame);
    for line in text.split(['\n', '\r']) {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("event:") {
            if let Some(label) = rejected_event_name(name) {
                return Some(label);
            }
        }
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Some(label) = json_rejected_type(data) {
                return Some(label);
            }
            continue;
        }
        if let Some(label) = json_rejected_type(line) {
            return Some(label);
        }
    }
    None
}

fn json_rejected_type(data: &str) -> Option<String> {
    let name = serde_json::from_str::<Value>(data)
        .ok()?
        .get("type")?
        .as_str()?
        .to_string();
    rejected_event_name(&name)
}

enum FilterPhase {
    Reading,
    Done,
}

pub(super) fn filter_sse_bytes(
    bytes: &[u8],
    log_tx: &broadcast::Sender<String>,
    request_id: &str,
) -> Vec<u8> {
    let mut filter = GrokCompatFilter::default();
    let mut output = filter.push(bytes, log_tx, request_id);
    output.extend(filter.finish(log_tx, request_id));
    output
}

pub(super) fn map_native_passthrough_stream<S, E>(
    stream: S,
    log_tx: broadcast::Sender<String>,
    request_id: String,
    drop_response_metadata: bool,
) -> std::pin::Pin<Box<dyn Stream<Item = Result<Frame<Bytes>, Infallible>> + Send + Sync>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Sync + 'static,
    E: std::fmt::Display,
{
    if !drop_response_metadata {
        let forwarded: std::pin::Pin<
            Box<dyn Stream<Item = Result<Frame<Bytes>, Infallible>> + Send + Sync>,
        > = Box::pin(stream.scan((), move |_, result| {
            std::future::ready(match result {
                Ok(bytes) => Some(Ok(Frame::data(bytes))),
                Err(error) => {
                    let _ = log_tx.send(format!(
                        "[Error] #{} upstream stream error: {}",
                        request_id, error
                    ));
                    None
                }
            })
        }));
        return forwarded;
    }

    let stream = Box::pin(stream);
    let filtered = futures_util::stream::unfold(
        (stream, GrokCompatFilter::default(), FilterPhase::Reading),
        move |(mut stream, mut filter, phase)| {
            let log_tx = log_tx.clone();
            let request_id = request_id.clone();
            async move {
                match phase {
                    FilterPhase::Done => None,
                    FilterPhase::Reading => loop {
                        match stream.next().await {
                            Some(Ok(chunk)) => {
                                let output = filter.push(&chunk, &log_tx, &request_id);
                                if output.is_empty() {
                                    continue;
                                }
                                return Some((
                                    Ok(Frame::data(Bytes::from(output))),
                                    (stream, filter, FilterPhase::Reading),
                                ));
                            }
                            Some(Err(error)) => {
                                let _ = log_tx.send(format!(
                                    "[Error] #{} upstream stream error: {}",
                                    request_id, error
                                ));
                                let rest = filter.finish(&log_tx, &request_id);
                                if rest.is_empty() {
                                    return None;
                                }
                                return Some((
                                    Ok(Frame::data(Bytes::from(rest))),
                                    (stream, filter, FilterPhase::Done),
                                ));
                            }
                            None => {
                                let rest = filter.finish(&log_tx, &request_id);
                                if rest.is_empty() {
                                    return None;
                                }
                                return Some((
                                    Ok(Frame::data(Bytes::from(rest))),
                                    (stream, filter, FilterPhase::Done),
                                ));
                            }
                        }
                    },
                }
            }
        },
    );
    let filtered: std::pin::Pin<
        Box<dyn Stream<Item = Result<Frame<Bytes>, Infallible>> + Send + Sync>,
    > = Box::pin(filtered);
    filtered
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn frame_bytes(frames: Vec<Result<Frame<Bytes>, Infallible>>) -> Vec<u8> {
        frames
            .into_iter()
            .flat_map(|frame| {
                frame
                    .expect("infallible frame")
                    .into_data()
                    .expect("data frame")
                    .to_vec()
            })
            .collect()
    }

    #[test]
    fn accepted_events_match_grok_parser_order() {
        assert!(GROK_ACCEPTED_EVENTS.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(GROK_ACCEPTED_EVENTS.contains(&"response.queued"));
        assert!(GROK_ACCEPTED_EVENTS.contains(&"error"));
        assert!(!GROK_ACCEPTED_EVENTS.contains(&"responsesapi.websocket_timing"));
    }

    #[test]
    fn drops_metadata_event_and_keeps_text_that_mentions_the_name() {
        let frame = b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"see response.metadata\"}\n\n";
        assert!(grok_incompatible_event_name(frame).is_none());
        assert_eq!(
            grok_incompatible_event_name(
                b"event: response.metadata\ndata: {\"type\":\"response.metadata\",\"metadata\":{}}\n\n"
            )
            .as_deref(),
            Some("response.metadata")
        );
        assert_eq!(
            grok_incompatible_event_name(b"data: {\"type\":\"response.metadata\"}\n\n").as_deref(),
            Some("response.metadata")
        );
        assert_eq!(
            grok_incompatible_event_name(b"data: {\"type\":\"keepalive\"}\n\n").as_deref(),
            Some("keepalive")
        );
        assert_eq!(
            grok_incompatible_event_name(b"event: ping\ndata: {\"type\": \"ping\"}\n\n").as_deref(),
            Some("ping")
        );
        assert_eq!(
            grok_incompatible_event_name(
                b"event: codex.rate_limits\ndata: {\"type\":\"codex.rate_limits\",\"rate_limits\":{}}\n\n"
            )
            .as_deref(),
            Some("codex.rate_limits")
        );
        assert_eq!(
            grok_incompatible_event_name(b"data: {\"type\":\"codex.rate_limits\"}\n\n").as_deref(),
            Some("codex.rate_limits")
        );
        assert!(grok_incompatible_event_name(
            b"event: response.queued\ndata: {\"type\":\"response.queued\",\"response\":{\"status\":\"queued\"}}\n\n"
        )
        .is_none());
        assert_eq!(
            grok_incompatible_event_name(
                b"event: response.audio.done\ndata: {\"sequence_number\":2,\"type\":\"response.audio.done\"}\n\n"
            )
            .as_deref(),
            Some("response.audio.done")
        );
        assert_eq!(
            grok_incompatible_event_name(
                b"event: responsesapi.websocket_timing\ndata: {\"type\":\"responsesapi.websocket_timing\"}\n\n"
            )
            .as_deref(),
            Some("responsesapi.websocket_timing")
        );
        assert_eq!(
            grok_incompatible_event_name(b"{\"type\":\"response.metadata\",\"response_id\":\"resp_1\"}\n")
                .as_deref(),
            Some("response.metadata")
        );
        assert!(grok_incompatible_event_name(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"keepalive inside text\"}\n\n"
        )
        .is_none());
    }

    #[tokio::test]
    async fn stream_removes_metadata_frame_split_across_chunks() {
        let (log_tx, _log_rx) = broadcast::channel(8);
        let upstream = futures_util::stream::iter(vec![
            Ok::<_, &'static str>(Bytes::from_static(b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: response.meta")),
            Ok(Bytes::from_static(b"data\ndata: {\"type\":\"response.metadata\"}\n\n")),
            Ok(Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n")),
        ]);

        let frames: Vec<_> =
            map_native_passthrough_stream(upstream, log_tx, "req-meta".to_string(), true)
                .collect()
                .await;
        let payload = String::from_utf8(frame_bytes(frames)).expect("utf-8");

        assert!(payload.contains("response.created"));
        assert!(payload.contains("response.completed"));
        assert!(!payload.contains("response.metadata"));
    }

    #[tokio::test]
    async fn stream_flushes_partial_frame_on_upstream_error() {
        let (log_tx, _log_rx) = broadcast::channel(8);
        let upstream = futures_util::stream::iter(vec![
            Ok::<_, &'static str>(Bytes::from_static(b"first")),
            Err("stream failed"),
            Ok(Bytes::from_static(b"must-not-pass")),
        ]);

        let frames: Vec<_> =
            map_native_passthrough_stream(upstream, log_tx, "req-stream-error".to_string(), true)
                .collect()
                .await;

        assert_eq!(frame_bytes(frames), b"first");
    }

    #[tokio::test]
    async fn stream_keeps_metadata_when_filter_is_disabled() {
        let (log_tx, _log_rx) = broadcast::channel(8);
        let raw = b"event: response.metadata\ndata: {\"type\":\"response.metadata\"}\n\n";
        let upstream = futures_util::stream::iter(vec![Ok::<_, &'static str>(Bytes::from_static(raw))]);

        let frames: Vec<_> =
            map_native_passthrough_stream(upstream, log_tx, "req-keep".to_string(), false)
                .collect()
                .await;

        assert_eq!(frame_bytes(frames), raw);
    }

    #[tokio::test]
    async fn stream_removes_keepalive_and_ping_between_real_events() {
        let (log_tx, _log_rx) = broadcast::channel(8);
        let upstream = futures_util::stream::iter(vec![
            Ok::<_, &'static str>(Bytes::from_static(
                b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
            )),
            Ok(Bytes::from_static(b"data: {\"type\":\"keepalive\"}\n\n")),
            Ok(Bytes::from_static(
                b"event: ping\ndata: {\"type\": \"ping\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: codex.rate_limits\ndata: {\"type\":\"codex.rate_limits\",\"rate_limits\":{}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"keep going\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.queued\ndata: {\"type\":\"response.queued\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.audio.done\ndata: {\"sequence_number\":2,\"type\":\"response.audio.done\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: responsesapi.websocket_timing\ndata: {\"type\":\"responsesapi.websocket_timing\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n",
            )),
        ]);

        let frames: Vec<_> =
            map_native_passthrough_stream(upstream, log_tx, "req-keepalive".to_string(), true)
                .collect()
                .await;
        let payload = String::from_utf8(frame_bytes(frames)).expect("utf-8");

        assert!(payload.contains("response.created"));
        assert!(payload.contains("keep going"));
        assert!(payload.contains("response.completed"));
        assert!(payload.contains("response.queued"));
        assert!(!payload.contains("keepalive"));
        assert!(!payload.contains("\"ping\""));
        assert!(!payload.contains("codex.rate_limits"));
        assert!(!payload.contains("response.audio.done"));
        assert!(!payload.contains("responsesapi.websocket_timing"));
    }

    #[tokio::test]
    async fn stream_keeps_keepalive_when_filter_is_disabled() {
        let (log_tx, _log_rx) = broadcast::channel(8);
        let raw = b"data: {\"type\":\"keepalive\"}\n\n";
        let upstream = futures_util::stream::iter(vec![Ok::<_, &'static str>(Bytes::from_static(raw))]);

        let frames: Vec<_> =
            map_native_passthrough_stream(upstream, log_tx, "req-keepalive-off".to_string(), false)
                .collect()
                .await;

        assert_eq!(frame_bytes(frames), raw);
    }
}
