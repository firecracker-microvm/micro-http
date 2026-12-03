# Unreleased

## Added

- Implemented `Eq` for `common::headers::Encoding`, `common::headers::MediaType`,
  `common::headers::Headers`, `common::HttpHeaderError`, `common::Body`, `common::Version`,
  `common::RequestError`, `request::Uri`, `request::RequestLine`, `response::StatusCode`,
  `response::ResponseHeaders`
- Allowed to set custom headers in HTTP responses.
- Added `RequestParser` for incremental parsing from caller-owned buffers, and
  `RequestParser::parse_complete` for parsing a buffer that holds exactly one
  complete request.

## Changed

- Mark `HttpServer::new_from_fd` as `unsafe` as the correctness of the unsafe code
  in this method relies on an invariant the caller has to uphold
- Always set 'Content-Length' in non-100/204 responses regardless of whether the
  body is empty. Otherwise, the client waits for the server to close the
  connection or for timeout to occur.
- `Content-Length` is now a `usize`. It was an `i32` for a response
  (`Response::set_content_length`, `Response::content_length` and
  `ResponseHeaders::set_content_length`) and a `u32` for a request
  (`Headers::content_length`). `Response::set_body` used to set a wrong
  `Content-Length` for a body of 2 GiB or more. A request that announces 4 GiB
  or more is no longer refused for an invalid header value: it is compared with
  the payload size limit like any other.
- `HttpConnection::try_write` no longer copies the body of a response, and no
  longer moves the bytes that are left to send after a partial write, which
  made the cost of sending a response grow with the square of its size. Each
  call sends what is left of the response with a single vectored write, the
  body straight from the `Response` that holds it. On a stream that does not
  override `Write::write_vectored` and so relies on its default, the body is
  now accepted no sooner than on the call after the one that completes the
  status line and the headers.
- Do not send 100 Continue once request body bytes have arrived with the
  headers.
- Ignore `Expect: 100-continue` in HTTP/1.0 requests instead of sending
  100 Continue.
- After a request fails to parse, `HttpConnection` reads no more requests:
  `try_read` returns `ConnectionClosed` from then on. It also drops the file
  descriptors that it has received. It used to go on parsing what followed the
  failed request.
- After a request that fails to parse, `HttpServer` sends the 400 response with
  `Connection: close` and then closes the connection. It used to keep the
  connection open. Responses that are provided afterwards for earlier requests
  on that connection are dropped.
- `Request::try_from` rejects trailing bytes even after a bodyless request and
  returns `RequestParser` errors for malformed requests, including short request
  lines, non-UTF-8 headers, and malformed headers before a missing terminator.
- Reject request and header lines containing bare CR or LF characters.
- Reject empty or non-token header names, including whitespace before the colon
  and folded header lines.
- Reject repeated Content-Length headers and non-digit values. Only SP and HTAB
  are accepted as surrounding whitespace.
- Reject every Transfer-Encoding request header instead of accepting or ignoring
  transfer codings the parser does not decode.
- Reject NUL, other C0 controls except HTAB, and DEL in header field values.
- Trim only SP and HTAB around header field values and `Accept-Encoding` list
  members. Other whitespace, such as NBSP, is now part of the value.
  `MediaType::try_from` and `Encoding::try_from` still trim all whitespace.

## Deprecated

- Deprecated `RequestError::HeadersWithoutPendingRequest` and
  `RequestError::BodyWithoutPendingRequest`. `RequestParser` never returns them.
- Deprecated `Headers::chunked()`. It always returns `false` because requests
  with Transfer-Encoding are rejected.

# v0.1.0

- micro-http v0.1.0 first release.
