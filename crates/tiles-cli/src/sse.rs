//! Reads the daemon's server-sent events

use serde_json::Value;

/// Takes the whole events out of `pending`, keeping their raw `data:` payload.
/// One cut off mid chunk waits for the next call
pub fn take_raw_events(pending: &mut String) -> Vec<(String, String)> {
    let mut events = vec![];
    while let Some(end) = pending.find("\n\n") {
        let block: String = pending.drain(..end + 2).collect();
        events.extend(raw_sse_event(&block));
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
}
