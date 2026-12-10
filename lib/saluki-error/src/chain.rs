//! Chained `Display` formatting for errors.
//!
//! Many errors show only their own message in their `Display` form and keep their cause in `Error::source`. A `hyper`
//! error, for example, shows "connection error" and hides the I/O error that reset the connection. [`ErrorChain`]
//! shows the full chain on one line, in the style of Go error wrapping: `outer: inner: root`.

use std::{
    error::Error,
    fmt::{self, Write as _},
};

/// Formats an error and each error in its source chain, separated by `: `.
///
/// Use [`ErrorChainExt::display_chain`] to get an `ErrorChain` from an error. The output of
/// `error.display_chain().to_string()` is `outer: inner: root`.
///
/// # Duplicate links
///
/// Some errors already include the message of their source in their own message, such as an error with the message
/// `failed to read config: permission denied` and a source with the message `permission denied`. `ErrorChain` skips a
/// link when the last link it wrote is equal to it or ends with `: ` followed by it. It does not detect other forms,
/// such as a source message in parentheses, so these show the source message twice.
///
/// # Control characters
///
/// `ErrorChain` writes each control character, such as a newline, as an escape sequence, such as `\n`, so the output
/// stays on one line. It does not escape quotes. A log formatter that puts the output in quotes must escape them.
///
/// # Wrapped errors
///
/// A `std::io::Error` that wraps another error shows the `Display` form of that error, but its `source` skips that error.
/// `ErrorChain` formats the wrapped error in place of the `std::io::Error`, so the special cases below also apply to an
/// error that a `std::io::Error` wraps.
///
/// # Special cases
///
/// Some error types have a `Display` form that is not safe or not useful in a log. `ErrorChain` formats these types in
/// a different way, when the crate feature for the type is on:
///
/// - `h2` feature: an `h2::Error` for a GOAWAY frame from the remote peer shows only its reason code. The `Display` form
///   of `h2` also shows the debug data of the frame, which the peer controls.
/// - `tonic` feature: a `tonic::Status` shows its code and message without `Debug` quotes, and does not show its
///   source. The source shows as the next link, in its own `Display` form. With the `h2` feature also on, a status
///   whose source is a GOAWAY frame from the peer, directly or through a `std::io::Error`, does not show its message,
///   because `tonic` copies the debug data of the frame into it.
///
/// A `hyper` error needs no special case. Its `Display` form shows only the kind of the error, and its cause is its
/// source, so the cause shows as the next link.
///
/// # Allocation
///
/// To detect duplicate links, `ErrorChain` writes each link to a temporary `String`. Do not use it on a hot path.
#[derive(Clone, Copy)]
pub struct ErrorChain<'a> {
    error: &'a (dyn Error + 'static),
}

impl<'a> ErrorChain<'a> {
    /// Creates an `ErrorChain` that formats `error` and its source chain.
    pub fn new(error: &'a (dyn Error + 'static)) -> Self {
        Self { error }
    }
}

impl fmt::Display for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut previous: Option<String> = None;
        let mut current = Some(self.error);
        while let Some(error) = current {
            current = error.source();

            let mut link = String::new();
            write_link(error, &mut link)?;
            if link.is_empty() {
                continue;
            }

            if let Some(previous) = &previous {
                if is_included_in(&link, previous) {
                    continue;
                }
                f.write_str(": ")?;
            }
            write_escaped(&link, f)?;
            previous = Some(link);
        }
        Ok(())
    }
}

impl fmt::Debug for ErrorChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ErrorChain").field(&self.error).finish()
    }
}

/// Returns `true` if the message `previous` already shows the message `link`.
fn is_included_in(link: &str, previous: &str) -> bool {
    previous == link || previous.strip_suffix(link).is_some_and(|prefix| prefix.ends_with(": "))
}

/// Writes `text`, with each control character as an escape sequence.
fn write_escaped(text: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for c in text.chars() {
        if c.is_control() {
            write!(f, "{}", c.escape_default())?;
        } else {
            f.write_char(c)?;
        }
    }
    Ok(())
}

/// Returns the innermost error that `error` wraps through `std::io::Error`, or `error` if it is not such a wrapper.
///
/// A `std::io::Error` that wraps an error shows the `Display` form of that error, so the two have the same message.
fn unwrap_io_error<'a>(mut error: &'a (dyn Error + 'static)) -> &'a (dyn Error + 'static) {
    while let Some(inner) = error.downcast_ref::<std::io::Error>().and_then(std::io::Error::get_ref) {
        error = inner;
    }
    error
}

/// Writes one link of the chain, without its sources.
fn write_link(error: &(dyn Error + 'static), out: &mut String) -> fmt::Result {
    let error = unwrap_io_error(error);

    #[cfg(feature = "h2")]
    if let Some(h2_error) = error.downcast_ref::<h2::Error>() {
        return write_h2_error(h2_error, out);
    }

    #[cfg(feature = "tonic")]
    if let Some(status) = error.downcast_ref::<tonic::Status>() {
        return write_tonic_status(status, out);
    }

    write!(out, "{error}")
}

/// Writes an `h2` error. A GOAWAY frame from the peer shows only its reason code, never its debug data.
#[cfg(feature = "h2")]
fn write_h2_error(error: &h2::Error, out: &mut String) -> fmt::Result {
    if error.is_go_away() && error.is_remote() {
        return match error.reason() {
            Some(reason) => write!(out, "connection error received: {reason}"),
            None => out.write_str("connection error received"),
        };
    }
    write!(out, "{error}")
}

/// Writes a `tonic` status as its code and message. The source of the status is the next link of the chain.
#[cfg(feature = "tonic")]
fn write_tonic_status(status: &tonic::Status, out: &mut String) -> fmt::Result {
    write!(out, "code: '{}'", status.code())?;
    if !status.message().is_empty() && !has_remote_go_away_source(status) {
        write!(out, ", message: {}", status.message())?;
    }
    Ok(())
}

/// Returns `true` if the source of `status` is an `h2` error for a GOAWAY frame from the peer, directly or through a
/// `std::io::Error`.
///
/// `tonic` copies the `Display` form of an `h2` error, with the debug data of the frame, into the message of the status.
#[cfg(feature = "tonic")]
fn has_remote_go_away_source(status: &tonic::Status) -> bool {
    #[cfg(feature = "h2")]
    if let Some(h2_error) = status
        .source()
        .and_then(|source| unwrap_io_error(source).downcast_ref::<h2::Error>())
    {
        return h2_error.is_go_away() && h2_error.is_remote();
    }

    let _ = status;
    false
}

/// Extension trait to format an error with its source chain.
pub trait ErrorChainExt {
    /// Returns a value whose `Display` form shows this error and each error in its source chain, separated by `: `.
    ///
    /// See [`ErrorChain`] for the format.
    fn display_chain(&self) -> ErrorChain<'_>;
}

impl<E: Error + 'static> ErrorChainExt for E {
    fn display_chain(&self) -> ErrorChain<'_> {
        ErrorChain::new(self)
    }
}

impl ErrorChainExt for dyn Error + 'static {
    fn display_chain(&self) -> ErrorChain<'_> {
        ErrorChain::new(self)
    }
}

impl ErrorChainExt for dyn Error + Send + 'static {
    fn display_chain(&self) -> ErrorChain<'_> {
        ErrorChain::new(self)
    }
}

impl ErrorChainExt for dyn Error + Send + Sync + 'static {
    fn display_chain(&self) -> ErrorChain<'_> {
        ErrorChain::new(self)
    }
}

#[cfg(test)]
mod tests {
    use std::{error::Error, fmt, io};

    use super::{ErrorChain, ErrorChainExt as _};
    use crate::{generic_error, ErrorContext as _};

    /// An error with a fixed message and an optional source.
    #[derive(Debug)]
    struct TestError {
        message: &'static str,
        source: Option<Box<dyn Error + Send + Sync + 'static>>,
    }

    impl TestError {
        fn leaf(message: &'static str) -> Self {
            Self { message, source: None }
        }

        fn wrap(message: &'static str, source: impl Error + Send + Sync + 'static) -> Self {
            Self {
                message,
                source: Some(Box::new(source)),
            }
        }
    }

    impl fmt::Display for TestError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.message)
        }
    }

    impl Error for TestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.source.as_deref().map(|source| source as _)
        }
    }

    #[test]
    fn single_error_shows_its_message() {
        let error = TestError::leaf("root");
        assert_eq!(error.display_chain().to_string(), "root");
    }

    #[test]
    fn chain_shows_every_source_without_debug_quotes() {
        let error = TestError::wrap(
            "connection error",
            io::Error::new(io::ErrorKind::ConnectionReset, "reset by \"peer\""),
        );
        assert_eq!(error.display_chain().to_string(), "connection error: reset by \"peer\"");
    }

    #[test]
    fn chain_shows_three_links_in_order() {
        let error = TestError::wrap("outer", TestError::wrap("inner", TestError::leaf("root")));
        assert_eq!(error.display_chain().to_string(), "outer: inner: root");
    }

    #[test]
    fn link_that_ends_with_its_source_skips_the_source() {
        let error = TestError::wrap(
            "outer: inner: root",
            TestError::wrap("inner: root", TestError::leaf("root")),
        );
        assert_eq!(error.display_chain().to_string(), "outer: inner: root");
    }

    #[test]
    fn link_equal_to_its_source_skips_the_source() {
        let error = TestError::wrap("same", TestError::leaf("same"));
        assert_eq!(error.display_chain().to_string(), "same");
    }

    #[test]
    fn skipped_link_does_not_hide_later_links() {
        // The outer error repeats the message of its source, but not the message of the root.
        let error = TestError::wrap("outer: inner", TestError::wrap("inner", TestError::leaf("root")));
        assert_eq!(error.display_chain().to_string(), "outer: inner: root");
    }

    #[test]
    fn suffix_without_separator_is_not_a_duplicate() {
        let error = TestError::wrap("request timeout", TestError::leaf("timeout"));
        assert_eq!(error.display_chain().to_string(), "request timeout: timeout");
    }

    #[test]
    fn empty_link_is_skipped() {
        let error = TestError::wrap("outer", TestError::wrap("", TestError::leaf("root")));
        assert_eq!(error.display_chain().to_string(), "outer: root");
    }

    #[test]
    fn control_characters_are_escaped() {
        let error = TestError::wrap("outer\nline", TestError::leaf("tab\there\r\u{1b}"));
        assert_eq!(error.display_chain().to_string(), "outer\\nline: tab\\there\\r\\u{1b}");
    }

    #[test]
    fn duplicate_check_uses_the_unescaped_message() {
        let error = TestError::wrap("outer: two\nlines", TestError::leaf("two\nlines"));
        assert_eq!(error.display_chain().to_string(), "outer: two\\nlines");
    }

    #[test]
    fn io_error_wrapper_shows_the_wrapped_error_and_its_sources() {
        let error = io::Error::other(TestError::wrap("inner", TestError::leaf("root")));
        assert_eq!(error.display_chain().to_string(), "inner: root");

        let error = TestError::wrap("outer", io::Error::other(io::Error::other(TestError::leaf("root"))));
        assert_eq!(error.display_chain().to_string(), "outer: root");
    }

    #[test]
    fn boxed_trait_objects_have_display_chain() {
        let boxed: Box<dyn Error + Send + Sync> = Box::new(TestError::wrap("outer", TestError::leaf("root")));
        assert_eq!(boxed.display_chain().to_string(), "outer: root");

        let boxed: Box<dyn Error> = Box::new(TestError::wrap("outer", TestError::leaf("root")));
        assert_eq!(boxed.display_chain().to_string(), "outer: root");
        assert_eq!(ErrorChain::new(&*boxed).to_string(), "outer: root");
    }

    #[test]
    fn generic_error_shows_context_and_sources() {
        let result: Result<(), TestError> = Err(TestError::wrap("outer", TestError::leaf("root")));
        let error = result.error_context("while loading config").unwrap_err();
        assert_eq!(error.display_chain().to_string(), "while loading config: outer: root");

        let error = generic_error!("boom");
        assert_eq!(error.display_chain().to_string(), "boom");
    }

    #[cfg(feature = "h2")]
    mod h2_errors {
        use std::error::Error as _;

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use super::TestError;
        use crate::ErrorChainExt as _;

        /// Debug data that the peer puts in its GOAWAY frame. The quote and the newline must not reach a log.
        const DEBUG_DATA: &[u8] = b"peer \"secret\"\nline";

        /// Builds the bytes of an HTTP/2 frame on stream 0.
        fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
            let length = u32::try_from(payload.len()).unwrap().to_be_bytes();
            let mut bytes = vec![length[1], length[2], length[3], kind, 0, 0, 0, 0, 0];
            bytes.extend_from_slice(payload);
            bytes
        }

        /// Returns the error of an `h2` client connection after the peer sends a GOAWAY frame with debug data.
        pub(super) async fn remote_go_away(reason: h2::Reason) -> h2::Error {
            let (client_io, mut server_io) = tokio::io::duplex(64 * 1024);

            let mut go_away = Vec::new();
            go_away.extend_from_slice(&0u32.to_be_bytes());
            go_away.extend_from_slice(&u32::from(reason).to_be_bytes());
            go_away.extend_from_slice(DEBUG_DATA);

            // The peer sends an empty SETTINGS frame, which every HTTP/2 server sends first, then the GOAWAY frame.
            server_io.write_all(&frame(0x4, &[])).await.unwrap();
            server_io.write_all(&frame(0x7, &go_away)).await.unwrap();

            // Read what the client writes, so that the client never blocks on a full buffer.
            let reader = tokio::spawn(async move {
                let mut sink = Vec::new();
                let _ = server_io.read_to_end(&mut sink).await;
            });

            let (_send_request, connection) = h2::client::handshake(client_io).await.unwrap();
            let error = connection.await.expect_err("connection must fail on GOAWAY");
            reader.abort();
            error
        }

        #[tokio::test]
        async fn remote_go_away_shows_reason_without_debug_data() {
            let reason = h2::Reason::ENHANCE_YOUR_CALM;
            let error = remote_go_away(reason).await;
            assert!(error.is_go_away() && error.is_remote());

            // The `Display` form of `h2` shows the debug data, so this test covers the special case.
            assert!(error.to_string().contains("secret"));

            let expected = format!("connection error received: {reason}");
            assert_eq!(error.display_chain().to_string(), expected);

            // The special case also applies when the `h2` error is a source of another error.
            let wrapped = TestError::wrap("connection error", error);
            assert_eq!(
                wrapped.display_chain().to_string(),
                format!("connection error: {expected}")
            );
        }

        #[tokio::test]
        async fn remote_go_away_in_io_error_shows_reason_without_debug_data() {
            let reason = h2::Reason::ENHANCE_YOUR_CALM;
            let error = std::io::Error::other(remote_go_away(reason).await);

            // `std::io::Error` shows the `Display` form of `h2`, and its `source` skips the `h2` error.
            assert!(error.to_string().contains("secret"));
            assert!(error.source().is_none());

            let expected = format!("connection error received: {reason}");
            assert_eq!(error.display_chain().to_string(), expected);

            let wrapped = TestError::wrap("upgraded stream error", error);
            assert_eq!(
                wrapped.display_chain().to_string(),
                format!("upgraded stream error: {expected}")
            );
        }

        #[test]
        fn other_h2_errors_show_their_display_form() {
            let error = h2::Error::from(h2::Reason::PROTOCOL_ERROR);
            assert_eq!(error.display_chain().to_string(), error.to_string());
        }
    }

    #[cfg(feature = "tonic")]
    mod tonic_status {
        use super::TestError;
        use crate::ErrorChainExt as _;

        #[test]
        fn status_shows_code_and_message_without_debug_quotes() {
            let status = tonic::Status::not_found("no \"such\" thing");
            assert_eq!(
                status.display_chain().to_string(),
                format!("code: '{}', message: no \"such\" thing", tonic::Code::NotFound)
            );
        }

        #[test]
        fn status_without_message_shows_only_code() {
            let status = tonic::Status::new(tonic::Code::Unavailable, "");
            assert_eq!(
                status.display_chain().to_string(),
                format!("code: '{}'", tonic::Code::Unavailable)
            );
        }

        #[cfg(feature = "h2")]
        #[tokio::test]
        async fn status_from_remote_go_away_hides_message() {
            let reason = h2::Reason::ENHANCE_YOUR_CALM;
            let h2_error = super::h2_errors::remote_go_away(reason).await;
            let status = tonic::Status::from_error(Box::new(h2_error));
            assert!(status.message().contains("secret"));
            assert_eq!(
                status.display_chain().to_string(),
                format!("code: '{}': connection error received: {reason}", status.code())
            );
        }

        #[cfg(feature = "h2")]
        #[tokio::test]
        async fn status_from_remote_go_away_in_io_error_hides_message() {
            let reason = h2::Reason::ENHANCE_YOUR_CALM;
            let h2_error = super::h2_errors::remote_go_away(reason).await;
            let status = tonic::Status::from_error(Box::new(std::io::Error::other(h2_error)));
            assert!(status.message().contains("secret"));
            assert_eq!(
                status.display_chain().to_string(),
                format!("code: '{}': connection error received: {reason}", status.code())
            );
        }

        #[test]
        fn status_message_newline_is_escaped() {
            let status = tonic::Status::internal("first\nsecond");
            assert_eq!(
                status.display_chain().to_string(),
                format!("code: '{}', message: first\\nsecond", tonic::Code::Internal)
            );
        }

        #[test]
        fn status_source_shows_once_in_display_form() {
            // `Status::from_error` copies the message of the source into the message of the status.
            let status = tonic::Status::from_error(Box::new(TestError::wrap("outer", TestError::leaf("root"))));
            assert!(status.to_string().contains("source: TestError"));
            assert_eq!(
                status.display_chain().to_string(),
                format!("code: '{}', message: outer: root", tonic::Code::Unknown)
            );
        }
    }
}
