//! Rendering of stored log events back into human-readable text.

use std::fmt::Write as _;

use saluki_common::time::{Timestamp, TimestampFormat};

use super::event::DecodedEvent;
use super::segment::CompressedSegments;

/// Renders every event held in `segments`, oldest first, as newline-delimited text.
///
/// Each event is rendered on a single line, in a format close to the application's normal console output:
///
/// ```text
/// 2026-08-24T12:34:56.789Z DEBUG saluki_core::topology src/topology.rs:412: Flushed 37 events key=value
/// ```
///
/// Rendering is best-effort: a segment or event that fails to decode is replaced by a marker line and rendering
/// continues, so one corrupt segment can't cost us the rest of the captured history.
pub fn render_segments(segments: &CompressedSegments) -> Vec<u8> {
    let mut output = String::new();

    for segment in segments.iter_segments() {
        let mut reader = match segment.events() {
            Ok(reader) => reader,
            Err(e) => {
                let _ = writeln!(output, "<failed to decode segment: {}>", e);
                continue;
            }
        };

        loop {
            match reader.next() {
                Ok(Some(event)) => render_event(&mut output, &event),
                Ok(None) => break,
                Err(e) => {
                    let _ = writeln!(output, "<failed to decode event: {}>", e);
                    break;
                }
            }
        }
    }

    output.into_bytes()
}

fn render_event(output: &mut String, event: &DecodedEvent<'_>) {
    // A timestamp outside the supported range writes `unknown time`, as the application's own log lines do.
    match i128::try_from(event.timestamp_nanos)
        .ok()
        .and_then(Timestamp::from_unix_nanos)
    {
        Some(timestamp) => {
            let _ = write!(output, "{}", timestamp.format(TimestampFormat::Rfc3339UtcMillis));
        }
        None => output.push_str("unknown time"),
    }

    let _ = write!(output, " {} {}", event.level, event.target);

    if let Some(file) = event.file {
        match event.line {
            Some(line) => {
                let _ = write!(output, " {}:{}", file, line);
            }
            None => {
                let _ = write!(output, " {}", file);
            }
        }
    }

    let _ = write!(output, ": {}", event.message);

    for (key, value) in event.iter_fields() {
        let _ = write!(output, " {}={}", key, value);
    }

    output.push('\n');
}
