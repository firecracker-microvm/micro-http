# Unreleased

## Added

- Implemented `Eq` for `common::headers::Encoding`, `common::headers::MediaType`,
  `common::headers::Headers`, `common::HttpHeaderError`, `common::Body`, `common::Version`,
  `common::RequestError`, `request::Uri`, `request::RequestLine`, `response::StatusCode`,
  `response::ResponseHeaders`
- Allowed to set custom headers in HTTP responses.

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

# v0.1.0

- micro-http v0.1.0 first release.
