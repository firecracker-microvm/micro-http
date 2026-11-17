// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::common::ascii::{CR, LF};
use crate::common::{Body, HttpHeaderError, RequestError, Version};
use crate::headers::Headers;
use crate::request::{Request, RequestLine};

/// Describes where the next byte belongs within the current HTTP request.
#[derive(Debug)]
enum ParserState {
    /// No request is in progress; the next byte starts a request line.
    Idle,
    /// The request line has been parsed; the next byte belongs to a header
    /// line or to the empty line that ends the headers.
    InHeaders(Request),
    /// The headers have ended; the next byte belongs to the `Content-Length`
    /// bytes of the body.
    InBody { request: Request, body: Vec<u8> },
    /// A request failed to parse. Where that request ends is unknown, so no
    /// later byte can be attributed to a request.
    Failed,
}

/// Incrementally parses HTTP requests from a caller-owned buffer.
///
/// Complete lines and body bytes are consumed, but an incomplete trailing line
/// remains in the caller's buffer. The parser imposes no line or total request
/// size limit; callers must bound the bytes they buffer. An error makes the
/// parser fail: it discards the partial request and parses nothing more.
///
/// # Examples
///
/// ```
/// use micro_http::RequestParser;
///
/// let mut parser = RequestParser::new();
/// let first = b"GET / HTTP/1.1\r\nAccept: text/";
/// let (consumed, request) = parser.parse(first).unwrap();
/// assert_eq!(consumed, b"GET / HTTP/1.1\r\n".len());
/// assert!(request.is_none());
///
/// // Retain the unconsumed partial line and append the next bytes received.
/// let mut remaining = first[consumed..].to_vec();
/// remaining.extend_from_slice(b"plain\r\n\r\n");
/// let (consumed, request) = parser.parse(&remaining).unwrap();
/// assert_eq!(consumed, remaining.len());
/// assert_eq!(request.unwrap().uri().get_abs_path(), "/");
/// ```
#[derive(Debug)]
pub struct RequestParser {
    state: ParserState,
    payload_max_size: usize,
}

impl Default for RequestParser {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestParser {
    /// Creates a parser that accepts request bodies of any size. Callers that
    /// need a limit set one with [`set_payload_max_size`](Self::set_payload_max_size).
    pub fn new() -> Self {
        Self {
            state: ParserState::Idle,
            payload_max_size: usize::MAX,
        }
    }

    /// Sets the largest accepted request body, in bytes.
    ///
    /// A larger declared `Content-Length` returns
    /// [`RequestError::SizeLimitExceeded`] as soon as the headers end, before
    /// any body byte is consumed.
    pub fn set_payload_max_size(&mut self, size: usize) {
        self.payload_max_size = size;
    }

    /// Parses bytes starting at the first byte previous calls did not consume.
    ///
    /// Returns the consumed byte count and at most one completed request. Never
    /// consumes bytes beyond that request. After returning a request, the parser
    /// is ready for the next one. Empty lines before a request are consumed and
    /// ignored. An incomplete trailing line is not consumed; complete lines and
    /// partial bodies can be consumed without completing a request.
    ///
    /// # Errors
    /// Returns [`RequestError`] if the request is malformed or its declared body
    /// exceeds the payload limit. The parser has then failed. It does not report
    /// how many bytes it consumed, so the next request boundary cannot be located,
    /// and every later call returns [`RequestError::InvalidRequest`]. A caller
    /// should close the connection.
    pub fn parse(&mut self, buf: &[u8]) -> Result<(usize, Option<Request>), RequestError> {
        use HttpHeaderError::UnsupportedValue;

        let mut rest = buf;
        let request = loop {
            // Each arm owns the state it takes and yields the next one. The parser
            // is failed in the meantime, so an error leaves it failed. An arm that
            // needs more bytes puts its state back, and an arm that completes a
            // request leaves the parser idle.
            self.state = match std::mem::replace(&mut self.state, ParserState::Failed) {
                ParserState::Idle => {
                    // Ignore empty lines before a request line, even if they end
                    // in a bare LF (RFC 9112 section 2.2).
                    while let [LF, tail @ ..] | [CR, LF, tail @ ..] = rest {
                        rest = tail;
                    }
                    let Some(line) = Self::take_line(&mut rest)? else {
                        self.state = ParserState::Idle;
                        break None;
                    };
                    ParserState::InHeaders(Request {
                        request_line: RequestLine::try_from(line)?,
                        headers: Headers::default(),
                        body: None,
                        files: Vec::new(),
                    })
                }
                ParserState::InHeaders(mut request) => {
                    let Some(line) = Self::take_line(&mut rest)? else {
                        self.state = ParserState::InHeaders(request);
                        break None;
                    };
                    if !line.is_empty() {
                        match request.headers.parse_header_line(line) {
                            Ok(()) | Err(RequestError::HeaderError(UnsupportedValue(_, _))) => {}
                            Err(error) => return Err(error),
                        }
                        ParserState::InHeaders(request)
                    } else {
                        let length = request.headers.content_length();
                        if length == 0 {
                            self.state = ParserState::Idle;
                            break Some(request);
                        }
                        if length > self.payload_max_size {
                            return Err(RequestError::SizeLimitExceeded(
                                self.payload_max_size,
                                length,
                            ));
                        }
                        ParserState::InBody {
                            request,
                            body: Vec::new(),
                        }
                    }
                }
                ParserState::InBody {
                    mut request,
                    mut body,
                } => {
                    let remaining = request
                        .headers
                        .content_length()
                        .checked_sub(body.len())
                        .ok_or(RequestError::Underflow)?;
                    // Take the rest of the body, or all of `rest` if it is shorter.
                    let (chunk, tail) = rest.split_at_checked(remaining).unwrap_or((rest, &[]));
                    rest = tail;
                    body.extend_from_slice(chunk);
                    if chunk.len() < remaining {
                        self.state = ParserState::InBody { request, body };
                        break None;
                    }
                    request.body = Some(Body::new(body));
                    self.state = ParserState::Idle;
                    break Some(request);
                }
                ParserState::Failed => return Err(RequestError::InvalidRequest),
            };
        };
        let consumed = buf
            .len()
            .checked_sub(rest.len())
            .ok_or(RequestError::Underflow)?;
        Ok((consumed, request))
    }

    /// Parses `buf` as exactly one complete request, without keeping a parser.
    ///
    /// Use this when the whole request is already in memory. No body limit
    /// applies, since the body cannot be larger than `buf`.
    ///
    /// # Examples
    ///
    /// ```
    /// use micro_http::RequestParser;
    ///
    /// let request = RequestParser::parse_complete(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    /// assert_eq!(request.uri().get_abs_path(), "/");
    /// ```
    ///
    /// # Errors
    /// Returns [`RequestError::InvalidRequest`] if `buf` holds an incomplete
    /// request or bytes after the request, and the [`parse`](Self::parse) error
    /// if the request is malformed.
    pub fn parse_complete(buf: &[u8]) -> Result<Request, RequestError> {
        match Self::new().parse(buf)? {
            (consumed, Some(request)) if consumed == buf.len() => Ok(request),
            _ => Err(RequestError::InvalidRequest),
        }
    }

    /// Returns the version for a 100 Continue response if the headers of a
    /// request expecting one have ended, none of its body has arrived, and
    /// its version allows interim responses.
    pub(crate) fn expect_continue(&self) -> Option<Version> {
        match &self.state {
            ParserState::InBody { request, body }
                if body.is_empty()
                    && request.headers.expect()
                    && request.http_version().supports_interim_responses() =>
            {
                Some(request.http_version())
            }
            _ => None,
        }
    }

    /// Returns `true` if no request is in progress.
    pub(crate) fn is_idle(&self) -> bool {
        matches!(self.state, ParserState::Idle)
    }

    /// Returns `true` if a request has failed to parse, after which the parser
    /// parses nothing more.
    pub(crate) fn has_failed(&self) -> bool {
        matches!(self.state, ParserState::Failed)
    }

    /// Makes the parser fail, for an error that its caller found in a request.
    pub(crate) fn fail(&mut self) {
        self.state = ParserState::Failed;
    }

    /// Takes the line ending at the first CRLF off the front of `buf` and
    /// returns it without the CRLF. Returns `None`, leaving `buf` unchanged,
    /// if the line is incomplete.
    fn take_line<'a>(buf: &mut &'a [u8]) -> Result<Option<&'a [u8]>, RequestError> {
        let bytes = *buf;
        let Some(index) = bytes.iter().position(|byte| matches!(*byte, CR | LF)) else {
            // No CR or LF yet; wait for the rest of the line.
            return Ok(None);
        };
        let (line, terminator) = bytes.split_at(index);
        match terminator {
            // CRLF terminates the line; neither byte belongs to its contents.
            [CR, LF, rest @ ..] => {
                *buf = rest;
                Ok(Some(line))
            }
            // The buffer ends at CR; wait for its LF.
            [CR] => Ok(None),
            // A bare LF, or a CR followed by anything other than LF, is invalid.
            _ => Err(RequestError::InvalidRequest),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_error_fails_parser() {
        for (input, error) in [
            (b"foo\r\n".as_slice(), RequestError::InvalidRequest),
            (
                b"PUT / HTTP/1.1\r\nContent-Length: 1\r\nbad\r\n",
                RequestError::HeaderError(HttpHeaderError::InvalidFormat("bad".into())),
            ),
        ] {
            let mut parser = RequestParser::new();
            assert_eq!(parser.parse(input).unwrap_err(), error);
            // Where the failed request ends is unknown, so the parser rejects
            // even a valid request from then on.
            assert_eq!(
                parser.parse(b"GET / HTTP/1.1\r\n\r\n").unwrap_err(),
                RequestError::InvalidRequest
            );
        }
    }

    #[test]
    fn test_incremental_requests() {
        let headers = "PUT / HTTP/1.1\r\nX-Part: value\r\n\
                       content-length: \t0003 \t\r\nExpect: 100-continue\r\n\r\n";
        let long = "a".repeat(3000);
        let next =
            format!("GET /{long} HTTP/1.1\r\nX-Large: {long}\r\nExpect: 100-continue\r\n\r\n");
        let input = format!("{headers}abc{next}\n");
        let mut parser = RequestParser::default();
        parser.set_payload_max_size(3);

        // Split at every byte, including between CR and LF and within the body.
        for split in 0..headers.len() + 3 {
            let prefix = &input[..split];
            let (consumed, request) = parser.parse(prefix.as_bytes()).unwrap();
            let in_body = split >= headers.len();
            let expected = if in_body {
                split
            } else {
                prefix.rfind("\r\n").map_or(0, |i| i + "\r\n".len())
            };
            assert_eq!(consumed, expected, "split {split}");
            assert!(request.is_none());
            // Only a read that ends with the headers leaves the client waiting.
            assert_eq!(
                parser.expect_continue(),
                (split == headers.len()).then_some(Version::Http11),
                "split {split}"
            );

            let (rest, request) = parser.parse(&input.as_bytes()[consumed..]).unwrap();
            assert_eq!(consumed + rest, headers.len() + 3);
            let request = request.unwrap();
            assert_eq!(request.headers.custom_entries()["X-Part"], "value");
            assert_eq!(request.body.unwrap().raw(), b"abc");
            assert_eq!(parser.expect_continue(), None);

            // Long lines are the caller's responsibility, not the parser's.
            let (consumed, request) = parser.parse(&input.as_bytes()[consumed + rest..]).unwrap();
            assert_eq!(consumed, next.len());
            assert!(request.unwrap().body.is_none());
            assert_eq!(parser.expect_continue(), None);
        }
    }

    #[test]
    fn test_no_continue_for_http10() {
        // RFC 9110 section 10.1.1: ignore 100-continue in HTTP/1.0 requests.
        for (version, expected) in [("1.0", None), ("1.1", Some(Version::Http11))] {
            let input = format!(
                "PUT / HTTP/{version}\r\nContent-Length: 1\r\nExpect: 100-continue\r\n\r\n"
            );
            let mut parser = RequestParser::new();
            parser.parse(input.as_bytes()).unwrap();
            assert_eq!(parser.expect_continue(), expected, "HTTP/{version}");
        }
    }

    #[test]
    fn test_payload_limit_at_header_end() {
        // Without a limit, the largest declared length is accepted.
        let headers = format!("PUT / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", usize::MAX);
        let (consumed, request) = RequestParser::new().parse(headers.as_bytes()).unwrap();
        assert_eq!(consumed, headers.len());
        assert!(request.is_none());

        for (limit, suffix) in [(3, b"\r\n".as_slice()), (0, b"\r\nx")] {
            let mut parser = RequestParser::new();
            parser.set_payload_max_size(limit);
            let length = limit + 1;
            let headers = format!("PUT / HTTP/1.1\r\nContent-Length: {length}\r\n");
            let (consumed, request) = parser.parse(headers.as_bytes()).unwrap();
            assert_eq!(consumed, headers.len());
            assert!(request.is_none());
            assert_eq!(
                parser.parse(suffix).unwrap_err(),
                RequestError::SizeLimitExceeded(limit, length)
            );
            assert!(matches!(parser.state, ParserState::Failed));
        }
    }

    #[test]
    fn test_unsupported_header_values_are_ignored() {
        // `Accept: */*` is what curl sends by default.
        let request = RequestParser::parse_complete(
            b"GET / HTTP/1.1\r\nAccept: */*\r\nContent-Type: text/html\r\n\
              Expect: 102-processing\r\n\r\n",
        )
        .unwrap();
        assert_eq!(request.headers.accept(), crate::MediaType::PlainText);
        assert!(!request.headers.expect());
    }

    #[test]
    fn test_empty_lines_before_request_line() {
        let input = b"\r\n\nGET /a HTTP/1.1\r\n\r\n\nGET /b HTTP/1.1\r\n\r\n";
        let mut parser = RequestParser::new();
        let (first, request) = parser.parse(input).unwrap();
        assert_eq!(request.unwrap().uri().get_abs_path(), "/a");
        let (second, request) = parser.parse(&input[first..]).unwrap();
        assert_eq!(request.unwrap().uri().get_abs_path(), "/b");
        assert_eq!(first + second, input.len());

        // No request has to follow, and a CR waits for its LF.
        assert!(matches!(parser.parse(b"\n"), Ok((1, None))));
        assert!(matches!(parser.parse(b"\r"), Ok((0, None))));
        assert!(matches!(parser.parse(b"\r\n"), Ok((2, None))));
        assert!(parser.is_idle());
    }

    #[test]
    fn test_parse_complete() {
        let input = b"PUT / HTTP/1.1\r\nContent-Length: 1\r\n\r\nx";
        let request = RequestParser::parse_complete(input).unwrap();
        assert_eq!(request.body.unwrap().raw(), b"x");

        // A partial request or trailing bytes are not exactly one request.
        for input in [&input[..input.len() - 1], b"GET / HTTP/1.1\r\n\r\nx"] {
            assert_eq!(
                RequestParser::parse_complete(input).unwrap_err(),
                RequestError::InvalidRequest
            );
        }
        assert_eq!(
            RequestParser::parse_complete(b"PUT / HTTP/1.1\r\nbad\r\n\r\n").unwrap_err(),
            RequestError::HeaderError(HttpHeaderError::InvalidFormat("bad".into()))
        );
    }

    #[test]
    fn test_request_framing() {
        use RequestError::{HeaderError, InvalidRequest};

        let request_line = "PUT / HTTP/1.1\r\n";
        let with_length = "PUT / HTTP/1.1\r\ncontent-length: 0\r\n";
        let length = |raw: &str| {
            HeaderError(HttpHeaderError::InvalidValue(
                "Content-Length".into(),
                raw.into(),
            ))
        };
        let control = |name: &str| HeaderError(HttpHeaderError::InvalidFormat(name.into()));
        let coding = |raw: &str| {
            HeaderError(HttpHeaderError::UnsupportedFeature(
                "transfer-encoding".into(),
                raw.into(),
            ))
        };
        for (prefix, line, expected) in [
            ("", "PUT /\n HTTP/1.1", InvalidRequest),
            ("", "PUT /\r HTTP/1.1", InvalidRequest),
            (request_line, "X: a\nb", InvalidRequest),
            (request_line, "X: a\rb", InvalidRequest),
            (request_line, ": 0", InvalidRequest),
            (request_line, "Content-Length : 0", InvalidRequest),
            (request_line, "\tX: 0", InvalidRequest),
            (request_line, "X(: 0", InvalidRequest),
            (request_line, "X\u{a0}: 0", InvalidRequest),
            (with_length, "Content-Length: 0", length(" 0")),
            (with_length, "Content-Length: 1", length(" 1")),
            (request_line, "Content-Length: +0", length(" +0")),
            (request_line, "Content-Length: \t", length(" \t")),
            (request_line, "Content-Length: 0,0", length(" 0,0")),
            (request_line, "Content-Length: \u{a0}0", length(" \u{a0}0")),
            (
                request_line,
                "Content-Length: 0\x0b",
                control("Content-Length"),
            ),
            // Too large for a `usize`.
            (
                request_line,
                "Content-Length: 340282366920938463463374607431768211456",
                length(" 340282366920938463463374607431768211456"),
            ),
            (with_length, "transfer-encoding:chunked", coding("chunked")),
            (
                request_line,
                "transfer-encoding:    identity",
                coding("    identity"),
            ),
            (request_line, "transfer-encoding:", coding("")),
            (request_line, "X: a\0b", control("X")),
            (request_line, "Server: a\x01b", control("Server")),
            (
                request_line,
                "Content-Type: a\x7fb",
                control("Content-Type"),
            ),
        ] {
            let input = format!("{line}\r\n\r\n");
            let mut parser = RequestParser::new();
            parser.parse(prefix.as_bytes()).unwrap();
            assert_eq!(
                parser.parse(input.as_bytes()).unwrap_err(),
                expected,
                "{line:?}"
            );

            // Embedded CR or LF must fail even before a complete line arrives.
            if line.contains(['\r', '\n']) {
                let partial = format!("{prefix}{line}");
                assert_eq!(
                    RequestParser::new().parse(partial.as_bytes()).unwrap_err(),
                    expected,
                    "{line:?}"
                );
            }
        }

        let token = "!#$%&'*+-.^_`|~0123456789AZaz";
        let input = format!(
            "PUT / HTTP/1.1\r\ncontent-length:  0 \r\n{token}: a\tcafé\r\n\
             Empty:\r\nAccept: text/plain\r\n\r\n"
        );
        let mut parser = RequestParser::new();
        parser.set_payload_max_size(0);
        let (consumed, request) = parser.parse(input.as_bytes()).unwrap();
        assert_eq!(consumed, input.len());
        let request = request.unwrap();
        assert!(request.body.is_none());
        assert_eq!(request.headers.custom_entries()[token], "a\tcafé");
        assert_eq!(request.headers.custom_entries()["Empty"], "");
    }
}
