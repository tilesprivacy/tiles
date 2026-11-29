//! Reads the daemon's server-sent events

use serde_json::Value;

/// Takes the whole events out of a raw byte buffer, decoding each complete frame as UTF-8.
/// Bytes belonging to an incomplete frame (including split multibyte UTF-8 characters) stay
/// buffered for the next call.
pub fn take_raw_events_bytes(pending: &mut Vec<u8>) -> Vec<(String, String)> {
    let mut events = vec![];
    while let Some((end, sep_len)) = find_frame_end(pending) {
        let frame_bytes: Vec<u8> = pending.drain(..end + sep_len).collect();
        let block = String::from_utf8_lossy(&frame_bytes[..end]);
        events.extend(raw_sse_event(&block));
    }
    events
}

/// Takes the whole events out of `pending`, keeping their raw `data:` payload.
/// One cut off mid chunk waits for the next call
pub fn take_raw_events(pending: &mut String) -> Vec<(String, String)> {
    let mut events = vec![];
    while let Some((end, sep_len)) = find_frame_end(pending.as_bytes()) {
        let block: String = pending.drain(..end + sep_len).collect();
        events.extend(raw_sse_event(&block[..end]));
    }
    events
}

/// Takes the whole events out of `pending` whose `data:` parses as JSON.
/// One cut off mid chunk waits for the next call
pub fn take_events(pending: &mut String) -> Vec<(String, Value)> {
    take_raw_events(pending)
        .into_iter()
        .filter_map(|(name, raw)| serde_json::from_str(&raw).ok().map(|data| (name, data)))
        .collect()
}

fn find_frame_end(bytes: &[u8]) -> Option<(usize, usize)> {
    for idx in 0..bytes.len() {
        if bytes[idx..].starts_with(b"\n\n") {
            return Some((idx, 2));
        }
        if bytes[idx..].starts_with(b"\r\n\r\n") {
            return Some((idx, 4));
        }
    }
    None
}

// keep-alives come back as none
fn raw_sse_event(block: &str) -> Option<(String, String)> {
    let mut name = None;
    let mut data_lines = Vec::new();
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            name = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some((name?, data_lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_alives_and_broken_events_are_skipped() {
        let mut pending =
            ":\n\nevent: error\ndata: not json\n\nevent: authorize\ndata: {\"url\":\"u\"}\n\n"
                .to_owned();

        let events = take_events(&mut pending);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "authorize");
    }

    #[test]
    fn raw_events_preserve_plain_text_and_wait_for_complete_frames() {
        let mut pending =
            ":\n\nevent: error\ndata: Pi didn't take the prompt\n\nevent: turn_end\ndata: {}"
                .to_owned();

        let first = take_raw_events(&mut pending);
        assert_eq!(
            first,
            vec![("error".to_owned(), "Pi didn't take the prompt".to_owned())]
        );
        assert_eq!(pending, "event: turn_end\ndata: {}");

        pending.push_str("\n\n");
        let second = take_raw_events(&mut pending);
        assert_eq!(second, vec![("turn_end".to_owned(), "{}".to_owned())]);
        assert!(pending.is_empty());
    }

    #[test]
    fn byte_buffered_events_preserve_multibyte_utf8_split_across_chunks() {
        // `é` is encoded in UTF-8 as [0xC3, 0xA9]; split right between the two bytes
        let full = "event: message_update\ndata: {\"delta\":\"café\"}\n\n".as_bytes();
        let split_at = full.iter().position(|&b| b == 0xC3).unwrap() + 1;

        let mut pending = Vec::new();
        pending.extend_from_slice(&full[..split_at]);
        assert!(take_raw_events_bytes(&mut pending).is_empty());

        pending.extend_from_slice(&full[split_at..]);
        assert_eq!(
            take_raw_events_bytes(&mut pending),
            vec![(
                "message_update".to_owned(),
                "{\"delta\":\"café\"}".to_owned()
            )]
        );
        assert!(pending.is_empty());
    }
}
