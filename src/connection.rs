// Copyright 2018 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;
use std::fs::File;
use std::io::{IoSlice, Read, Write};
use std::os::unix::io::FromRawFd;

use crate::common::ascii::{CR, CRLF_LEN, LF};
use crate::common::Body;
pub use crate::common::{ConnectionError, HttpHeaderError, RequestError};
use crate::headers::Headers;
use crate::request::{find, Request, RequestLine};
use crate::response::{Response, StatusCode};
use crate::server::MAX_PAYLOAD_SIZE;
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

const BUFFER_SIZE: usize = 1024;
const SCM_MAX_FD: usize = 253;

/// Describes the state machine of an HTTP connection.
enum ConnectionState {
    WaitingForRequestLine,
    WaitingForHeaders,
    WaitingForBody,
    RequestReady,
}

/// A response of which a part may already have been written to the stream.
///
/// Only the status line and the headers are serialized. The body is sent from the
/// `Response` that owns it, so that it is neither copied nor moved, whatever its size.
struct OutgoingResponse {
    /// The status line and the headers, in the form in which they are sent.
    head: Vec<u8>,
    /// The response, which holds the body that follows `head`.
    response: Response,
    /// How many bytes of `head` followed by the body the stream has accepted.
    bytes_written: usize,
}

impl OutgoingResponse {
    fn new(response: Response) -> Result<Self, std::io::Error> {
        let mut head = Vec::new();
        response.write_head(&mut head)?;
        Ok(Self {
            head,
            response,
            bytes_written: 0,
        })
    }

    /// Performs one vectored write of what is left of the head and of the body, and
    /// records what the stream accepted. Returns `true` once the response is complete.
    ///
    /// A write of zero bytes is reported as a `WriteZero` error, as in
    /// `Write::write_all`.
    fn write_to<W: Write>(&mut self, stream: &mut W) -> std::io::Result<bool> {
        // The body is handed to the stream as it is in the `Response`, next to what
        // is left of the head, so that no byte of it is copied here. The bytes that
        // were already sent stay where they are: `bytes_written` only narrows the
        // slices that the stream is given. The narrowing is done by hand rather
        // than with `IoSlice::advance_slices` to keep the crate building on Rust
        // older than 1.81, where that method was stabilized.
        let body = self.response.body_bytes();
        let head_sent = self.bytes_written.min(self.head.len());
        let body_sent = self.bytes_written - head_sent;
        let left = self.head.len() + body.len() - self.bytes_written;
        let unsent = [
            IoSlice::new(&self.head[head_sent..]),
            IoSlice::new(&body[body_sent..]),
        ];
        match stream.write_vectored(&unsent)? {
            0 => Err(std::io::ErrorKind::WriteZero.into()),
            count => {
                assert!(
                    count <= left,
                    "the stream reported more bytes than it was given"
                );
                self.bytes_written += count;
                Ok(count == left)
            }
        }
    }
}

/// A wrapper over a HTTP Connection.
pub struct HttpConnection<T> {
    /// A partial request that is still being received.
    pending_request: Option<Request>,
    /// Stream implementing `Read` and `Write`, capable of sending and
    /// receiving bytes.
    stream: T,
    /// The state of the connection regarding the current request that
    /// is being processed.
    state: ConnectionState,
    /// Buffer where we store the bytes we read from the stream.
    buffer: [u8; BUFFER_SIZE],
    /// The index in the buffer from where we have to start reading in
    /// the next `try_read` call.
    read_cursor: usize,
    /// Contains all bytes pertaining to the body of the request that
    /// is currently being processed.
    body_vec: Vec<u8>,
    /// Represents how many bytes from the body of the request are still
    /// to be read.
    body_bytes_to_be_read: usize,
    /// A queue of all requests that have been fully received and parsed.
    parsed_requests: VecDeque<Request>,
    /// A queue of requests that are waiting to be sent.
    response_queue: VecDeque<Response>,
    /// The response that is currently being sent.
    outgoing_response: Option<OutgoingResponse>,
    /// The list of files that has been received and which must be associated
    /// with the pending request.
    files: Vec<File>,
    /// Optional payload max size.
    payload_max_size: usize,
}

impl<T: Read + Write + ScmSocket> HttpConnection<T> {
    /// Creates an empty connection.
    pub fn new(stream: T) -> Self {
        Self {
            pending_request: None,
            stream,
            state: ConnectionState::WaitingForRequestLine,
            buffer: [0; BUFFER_SIZE],
            read_cursor: 0,
            body_vec: vec![],
            body_bytes_to_be_read: 0,
            parsed_requests: VecDeque::new(),
            response_queue: VecDeque::new(),
            outgoing_response: None,
            files: Vec::new(),
            payload_max_size: MAX_PAYLOAD_SIZE,
        }
    }

    /// This function sets the limit for PUT/PATCH requests. It overwrites the
    /// default limit of 0.05MiB with the one allowed by server.
    pub fn set_payload_max_size(&mut self, request_payload_max_size: usize) {
        self.payload_max_size = request_payload_max_size;
    }

    /// Tries to read new bytes from the stream and automatically update the request.
    /// Meant to be used only with non-blocking streams and an `EPOLL` structure.
    /// Should be called whenever an `EPOLLIN` event is signaled.
    ///
    /// # Errors
    /// `StreamError` is returned when an IO operation fails.
    /// `ConnectionClosed` is returned when a client prematurely closes the connection.
    /// `ParseError` is returned when a parsing operation fails.
    pub fn try_read(&mut self) -> Result<(), ConnectionError> {
        // Read some bytes from the stream, which will be appended to what is already
        // present in the buffer from a previous call of `try_read`. There are already
        // `read_cursor` bytes present in the buffer.
        let end_cursor = self.read_bytes()?;

        let mut line_start_index = 0;
        loop {
            match self.state {
                ConnectionState::WaitingForRequestLine => {
                    if !self.parse_request_line(&mut line_start_index, end_cursor)? {
                        // The request line is longer than BUFFER_SIZE bytes, so the request is invalid.
                        if end_cursor == BUFFER_SIZE && line_start_index == 0 {
                            return Err(ConnectionError::ParseError(RequestError::InvalidRequest));
                        } else {
                            // Move the incomplete request line to the beginning of the buffer and wait
                            // for the next `try_read` call to complete it.
                            // This can only happen if another request was sent before this one, as the
                            // limit for the length of a request line in this implementation is 1024 bytes.
                            self.shift_buffer_left(line_start_index, end_cursor)
                                .map_err(ConnectionError::ParseError)?;
                        }
                        return Ok(());
                    }
                }
                ConnectionState::WaitingForHeaders => {
                    if !self.parse_headers(&mut line_start_index, end_cursor)? {
                        // If we have parsed BUFFER_SIZE bytes and still haven't found the header
                        // line end sequence.
                        if line_start_index == 0 && end_cursor == BUFFER_SIZE {
                            // Header line is longer than BUFFER_SIZE bytes, so it is invalid.
                            let utf8_string = String::from_utf8_lossy(&self.buffer);
                            return Err(ConnectionError::ParseError(RequestError::HeaderError(
                                HttpHeaderError::SizeLimitExceeded(utf8_string.to_string()),
                            )));
                        }
                        // Move the incomplete header line from the end of the buffer to
                        // the beginning, so that we can append the rest of the line and
                        // parse it in the next `try_read` call.
                        self.shift_buffer_left(line_start_index, end_cursor)
                            .map_err(ConnectionError::ParseError)?;
                        return Ok(());
                    }
                    if matches!(self.state, ConnectionState::WaitingForBody) {
                        let request = self.pending_request.as_ref().unwrap();
                        if request.headers.expect() {
                            // Send expect.
                            let expect_response =
                                Response::new(request.http_version(), StatusCode::Continue);
                            self.response_queue.push_back(expect_response);
                        }
                    }
                }
                ConnectionState::WaitingForBody => {
                    if !self.parse_body(&mut line_start_index, end_cursor)? {
                        // Clear the buffer and reset the starting index.
                        for i in 0..BUFFER_SIZE {
                            self.buffer[i] = 0;
                        }
                        self.read_cursor = 0;
                        return Ok(());
                    }
                }
                ConnectionState::RequestReady => {
                    // This request is ready to be passed for handling.
                    // Update the state machine to expect a new request and push this request into
                    // the `parsed_requests` queue.
                    self.state = ConnectionState::WaitingForRequestLine;
                    self.body_bytes_to_be_read = 0;
                    let mut pending_request = self.pending_request.take().unwrap();
                    pending_request.files = self.files.drain(..).collect();
                    self.parsed_requests.push_back(pending_request);
                }
            };
        }
    }

    /// Reads a maximum of 1024 bytes from the stream into `buffer`.
    /// The return value represents the end index of what we have just appended.
    ///
    /// # Errors
    /// `StreamError` is returned if any error occurred while reading the stream.
    /// `ConnectionClosed` is returned if the client closed the connection.
    /// `Overflow` is returned if an arithmetic overflow occurs while parsing the request.
    fn read_bytes(&mut self) -> Result<usize, ConnectionError> {
        if self.read_cursor >= BUFFER_SIZE {
            return Err(ConnectionError::ParseError(RequestError::Overflow));
        }
        // Append new bytes to what we already have in the buffer.
        // The slice access is safe, the index is checked above.
        let (bytes_read, new_files) = self.recv_with_fds()?;

        // Update the internal list of files that must be associated with the
        // request.
        self.files.extend(new_files);

        // If the read returned 0 then the client has closed the connection.
        if bytes_read == 0 {
            return Err(ConnectionError::ConnectionClosed);
        }
        bytes_read
            .checked_add(self.read_cursor)
            .ok_or(ConnectionError::ParseError(RequestError::Overflow))
    }

    /// Receive data along with optional files descriptors.
    /// It is a wrapper around the same function from vmm-sys-util.
    ///
    /// # Errors
    /// `StreamError` is returned if any error occurred while reading the stream.
    fn recv_with_fds(&mut self) -> Result<(usize, Vec<File>), ConnectionError> {
        let buf = &mut self.buffer[self.read_cursor..];
        // We must allocate the maximum number of receivable file descriptors
        // if don't want to miss any of them. Allocating a too small number
        // would lead to the incapacity of receiving the file descriptors.
        let mut fds = [0; SCM_MAX_FD];
        let mut iovecs = [libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        }];

        // SAFETY: Safe because we have mutably borrowed buf and it's safe to write
        // arbitrary data to a slice.
        let (read_count, fd_count) = unsafe {
            self.stream
                .recv_with_fds(&mut iovecs, &mut fds)
                .map_err(ConnectionError::StreamReadError)?
        };

        Ok((
            read_count,
            fds.iter()
                .take(fd_count)
                .map(|fd| {
                    // SAFETY: Safe because all fds are owned by us after they have been
                    // received through the socket.
                    unsafe { File::from_raw_fd(*fd) }
                })
                .collect(),
        ))
    }

    /// Parses bytes in `buffer` for a valid request line.
    /// Returns `false` if there are no more bytes to be parsed in the buffer.
    ///
    /// # Errors
    /// `ParseError` is returned if unable to parse request line or the indices are out of bounds.
    fn parse_request_line(
        &mut self,
        start: &mut usize,
        end: usize,
    ) -> Result<bool, ConnectionError> {
        if end < *start {
            return Err(ConnectionError::ParseError(RequestError::Underflow));
        }
        if end > self.buffer.len() {
            return Err(ConnectionError::ParseError(RequestError::Overflow));
        }
        // The slice access is safe because `end` is checked to be smaller than the buffer size
        // and larger than `start`.
        match find(&self.buffer[*start..end], &[CR, LF]) {
            Some(line_end_index) => {
                // The unchecked addition `start + line_end_index` is safe because `line_end_index`
                // is returned by `find` and thus guaranteed to be in-bounds. This also makes the
                // slice access safe.
                let line = &self.buffer[*start..(*start + line_end_index)];

                // The unchecked addition is safe because of the previous `find()`.
                *start = *start + line_end_index + CRLF_LEN;

                // Form the request with a valid request line, which is the bare minimum
                // for a valid request.
                self.pending_request = Some(Request {
                    request_line: RequestLine::try_from(line)
                        .map_err(ConnectionError::ParseError)?,
                    headers: Headers::default(),
                    body: None,
                    files: Vec::new(),
                });
                self.state = ConnectionState::WaitingForHeaders;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Parses bytes in `buffer` for header fields.
    /// Returns `false` if there are no more bytes to be parsed in the buffer.
    ///
    /// # Errors
    /// `ParseError` is returned if unable to parse header or the indices are out of bounds.
    fn parse_headers(
        &mut self,
        line_start_index: &mut usize,
        end_cursor: usize,
    ) -> Result<bool, ConnectionError> {
        if end_cursor > self.buffer.len() {
            return Err(ConnectionError::ParseError(RequestError::Overflow));
        }
        if end_cursor < *line_start_index {
            return Err(ConnectionError::ParseError(RequestError::Underflow));
        }
        // Safe to access the slice as the bounds are checked above.
        match find(&self.buffer[*line_start_index..end_cursor], &[CR, LF]) {
            // `line_start_index` points to the end of the most recently found CR LF
            // sequence. That means that if we found the next CR LF sequence at this index,
            // they are, in fact, a CR LF CR LF sequence, which marks the end of the header
            // fields, per HTTP specification.

            // We have found the end of the header.
            Some(0) => {
                // The current state is `WaitingForHeaders`, ensuring a valid request formed from a
                // request line.
                let request = self
                    .pending_request
                    .as_mut()
                    .ok_or(ConnectionError::ParseError(
                        RequestError::HeadersWithoutPendingRequest,
                    ))?;
                if request.headers.content_length() == 0 {
                    self.state = ConnectionState::RequestReady;
                } else {
                    if request.headers.content_length() > self.payload_max_size {
                        return Err(ConnectionError::ParseError(
                            RequestError::SizeLimitExceeded(
                                self.payload_max_size,
                                request.headers.content_length(),
                            ),
                        ));
                    }
                    self.body_bytes_to_be_read = request.headers.content_length();
                    request.body = Some(Body::new(vec![]));
                    self.state = ConnectionState::WaitingForBody;
                }

                // Update the index for the next header.
                *line_start_index = line_start_index
                    .checked_add(CRLF_LEN)
                    .ok_or(ConnectionError::ParseError(RequestError::Overflow))?;
                Ok(true)
            }
            // We have found the end of a header line.
            Some(relative_line_end_index) => {
                let request = self
                    .pending_request
                    .as_mut()
                    .ok_or(ConnectionError::ParseError(
                        RequestError::HeadersWithoutPendingRequest,
                    ))?;
                // The `line_end_index` relative to the whole buffer.
                let line_end_index = relative_line_end_index
                    .checked_add(*line_start_index)
                    .ok_or(ConnectionError::ParseError(RequestError::Overflow))?;

                // Get the line slice and parse it.
                // The slice access is safe because `line_end_index` is a sum of `line_end_index`
                // and something else, and `line_end_index` itself is guaranteed to be within
                // `self.buffer`'s bounds by the `find()`.
                let line = &self.buffer[*line_start_index..line_end_index];
                match request.headers.parse_header_line(line) {
                    // If a header is unsupported we ignore it.
                    Ok(_)
                    | Err(RequestError::HeaderError(HttpHeaderError::UnsupportedValue(_, _))) => {}
                    // If parsing the header invalidates the request, we propagate
                    // the error.
                    Err(e) => return Err(ConnectionError::ParseError(e)),
                };

                // Update the `line_start_index` to where we finished parsing.
                *line_start_index = line_end_index
                    .checked_add(CRLF_LEN)
                    .ok_or(ConnectionError::ParseError(RequestError::Overflow))?;
                Ok(true)
            }
            // If we have an incomplete header line.
            None => Ok(false),
        }
    }

    /// Parses bytes in `buffer` to be put into the request body, if there should be one.
    /// Returns `false` if there are no more bytes to be parsed in the buffer.
    ///
    /// # Errors
    /// `ParseError` is returned when the body is larger than the specified content-length.
    fn parse_body(
        &mut self,
        line_start_index: &mut usize,
        end_cursor: usize,
    ) -> Result<bool, ConnectionError> {
        // If what we have just read is not enough to complete the request and
        // there are more bytes pertaining to the body of the request.
        if end_cursor > self.buffer.len() {
            return Err(ConnectionError::ParseError(RequestError::Overflow));
        }
        let start_to_end = end_cursor
            .checked_sub(*line_start_index)
            .ok_or(ConnectionError::ParseError(RequestError::Underflow))?;
        if self.body_bytes_to_be_read > start_to_end {
            // Append everything that we read to our current incomplete body and update
            // `body_bytes_to_be_read`.
            // The slice access is safe, otherwise `checked_sub` would have failed.
            self.body_vec
                .extend_from_slice(&self.buffer[*line_start_index..end_cursor]);
            // Safe to subtract directly as the `if` condition prevents underflow.
            self.body_bytes_to_be_read -= start_to_end;

            return Ok(false);
        }

        // Append only the remaining necessary bytes to the body of the request.
        let line_end = line_start_index
            .checked_add(self.body_bytes_to_be_read)
            .ok_or(ConnectionError::ParseError(RequestError::Overflow))?;
        // The slice access is safe as `line_end` is a sum of `line_start_index` + something else.
        self.body_vec
            .extend_from_slice(&self.buffer[*line_start_index..line_end]);
        *line_start_index = line_end;
        self.body_bytes_to_be_read = 0;

        let request = self
            .pending_request
            .as_mut()
            .ok_or(ConnectionError::ParseError(
                RequestError::BodyWithoutPendingRequest,
            ))?;
        // If there are no more bytes to be read for this request.
        // Assign the body of the request.
        let placeholder: Vec<_> = self
            .body_vec
            .drain(..request.headers.content_length())
            .collect();
        request.body = Some(Body::new(placeholder));

        // If we read more bytes than we should have into the body of the request.
        if !self.body_vec.is_empty() {
            return Err(ConnectionError::ParseError(RequestError::InvalidRequest));
        }

        self.state = ConnectionState::RequestReady;
        Ok(true)
    }

    /// Tries to write the first available response to the provided stream.
    /// Meant to be used only with non-blocking streams and an `EPOLL` structure.
    /// Should be called whenever an `EPOLLOUT` event is signaled. If no bytes
    /// were written to the stream or error occurred while trying to write to stream,
    /// we will discard all responses from response_queue because there is no way
    /// to deliver it to client.
    ///
    /// Each call performs a single vectored write on the stream, which is given what
    /// is left to send of the response: the status line and the headers, then the
    /// body. The stream may accept only a part of it, in which case `pending_write`
    /// keeps returning `true` and the next call resumes where this one stopped. A
    /// stream that does not override `Write::write_vectored` accepts the body no
    /// sooner than on the call that follows the one that completes the headers.
    ///
    /// # Errors
    /// `StreamWriteError` is returned when serializing the status line and the
    /// headers fails.
    /// `ConnectionClosed` is returned when the stream accepts no bytes or fails
    /// with an error other than `Interrupted`.
    /// `InvalidWrite` is returned when there is no response to send.
    pub fn try_write(&mut self) -> Result<(), ConnectionError> {
        let outgoing_response = match self.outgoing_response.as_mut() {
            Some(outgoing_response) => outgoing_response,
            None => {
                let response = self
                    .response_queue
                    .pop_front()
                    .ok_or(ConnectionError::InvalidWrite)?;
                self.outgoing_response.insert(
                    OutgoingResponse::new(response).map_err(ConnectionError::StreamWriteError)?,
                )
            }
        };

        match outgoing_response.write_to(&mut self.stream) {
            Ok(true) => {
                self.outgoing_response = None;
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(()),
            Err(_) => {
                self.clear_write_buffer();
                Err(ConnectionError::ConnectionClosed)
            }
        }
    }

    /// Discards all pending writes from the connection.
    pub fn clear_write_buffer(&mut self) {
        self.response_queue.clear();
        self.outgoing_response.take();
    }

    /// Send a response back to the source of a request.
    pub fn enqueue_response(&mut self, response: Response) {
        self.response_queue.push_back(response);
    }

    fn shift_buffer_left(
        &mut self,
        line_start_index: usize,
        end_cursor: usize,
    ) -> Result<(), RequestError> {
        if end_cursor > self.buffer.len() {
            return Err(RequestError::Overflow);
        }
        // We don't want to shift something that is already at the beginning.
        let delta_bytes = end_cursor
            .checked_sub(line_start_index)
            .ok_or(RequestError::Underflow)?;
        if line_start_index != 0 {
            // Move the bytes from `line_start_index` to the beginning of the buffer.
            for cursor in 0..delta_bytes {
                // The unchecked addition is safe, guaranteed by the result of the substraction
                // above.
                // The slice access is safe, as `line_start_index + cursor` is <= `end_cursor`,
                // checked at the start of the function.
                self.buffer[cursor] = self.buffer[line_start_index + cursor];
            }

            // Clear the rest of the buffer.
            for cursor in delta_bytes..end_cursor {
                self.buffer[cursor] = 0;
            }
        }

        // Update `read_cursor`.
        self.read_cursor = delta_bytes;
        Ok(())
    }

    /// Returns the first parsed request in the queue or `None` if the queue
    /// is empty.
    pub fn pop_parsed_request(&mut self) -> Option<Request> {
        self.parsed_requests.pop_front()
    }

    /// Returns `true` if there are bytes waiting to be written into the stream.
    pub fn pending_write(&self) -> bool {
        self.outgoing_response.is_some() || !self.response_queue.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom};
    use std::net::Shutdown;
    use std::os::unix::io::IntoRawFd;
    use std::os::unix::net::UnixStream;

    use super::*;
    use crate::common::{Method, Version};
    use crate::server::MAX_PAYLOAD_SIZE;

    use vmm_sys_util::tempfile::TempFile;

    #[test]
    fn test_try_read_expect() {
        // Test request with `Expect` header.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Expect: 100-continue\r\n\
                                 Content-Length: 26\r\n\
                                 Transfer-Encoding: chunked\r\n\r\n",
            )
            .unwrap();
        assert!(conn.try_read().is_ok());

        sender.write_all(b"this is not\n\r\na json \nbody").unwrap();
        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();

        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(26, true, true),
            body: Some(Body::new(b"this is not\n\r\na json \nbody".to_vec())),
            files: Vec::new(),
        };

        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_long_headers() {
        // Long request headers.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Expect: 100-continue\r\n\
                                 Transfer-Encoding: chunked\r\n",
            )
            .unwrap();

        for i in 0..90 {
            sender.write_all(b"Custom-Header-Testing: 1").unwrap();
            sender.write_all(i.to_string().as_bytes()).unwrap();
            sender.write_all(b"\r\n").unwrap();
        }
        sender
            .write_all(b"Content-Length: 26\r\n\r\nthis is not\n\r\na json \nbody")
            .unwrap();
        assert!(conn.try_read().is_ok());
        assert!(conn.try_read().is_ok());
        assert!(conn.try_read().is_ok());
        let request = conn.pop_parsed_request().unwrap();

        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(26, true, true),
            body: Some(Body::new(b"this is not\n\r\na json \nbody".to_vec())),
            files: Vec::new(),
        };
        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_split_ending() {
        // Long request with '\r\n' on BUFFER_SIZEth and 1025th positions in the request.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Expect: 100-continue\r\n\
                                 Transfer-Encoding: chunked\r\n",
            )
            .unwrap();

        for i in 0..32 {
            sender.write_all(b"Custom-Header-Testing: 1").unwrap();
            sender.write_all(i.to_string().as_bytes()).unwrap();
            sender.write_all(b"\r\n").unwrap();
        }
        sender
            .write_all(b"Head: aaaaa\r\nContent-Length: 26\r\n\r\nthis is not\n\r\na json \nbody")
            .unwrap();
        assert!(conn.try_read().is_ok());
        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();
        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(26, true, true),
            body: Some(Body::new(b"this is not\n\r\na json \nbody".to_vec())),
            files: Vec::new(),
        };
        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_invalid_request() {
        // Invalid request.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Expect: 100-continue\r\n\
                                 Transfer-Encoding: chunked\r\n",
            )
            .unwrap();

        for i in 0..40 {
            sender.write_all(b"Custom-Header-Testing: 1").unwrap();
            sender.write_all(i.to_string().as_bytes()).unwrap();
            sender.write_all(b"\r\n").unwrap();
        }
        sender
            .write_all(b"Content-Length: alpha\r\n\r\nthis is not\n\r\na json \nbody")
            .unwrap();
        assert!(conn.try_read().is_ok());
        let request_error = conn.try_read().unwrap_err();
        assert_eq!(
            request_error,
            ConnectionError::ParseError(RequestError::HeaderError(HttpHeaderError::InvalidValue(
                "Content-Length".to_string(),
                " alpha".to_string()
            )))
        );
    }

    #[test]
    fn test_try_read_long_request_body() {
        // Long request body.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Expect: 100-continue\r\n\
                                 Transfer-Encoding: chunked\r\n\
                                 Content-Length: 1400\r\n\r\n",
            )
            .unwrap();

        let mut request_body: Vec<u8> = Vec::with_capacity(1400);
        for _ in 0..100 {
            request_body.write_all(b"This is a test").unwrap();
        }
        sender.write_all(request_body.as_slice()).unwrap();
        assert!(conn.try_read().is_ok());
        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();
        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(1400, true, true),
            body: Some(Body::new(request_body)),
            files: Vec::new(),
        };

        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_large_req_line() {
        // Request line longer than BUFFER_SIZE bytes.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender.write_all(b"PATCH http://localhost/home").unwrap();

        let mut request_body: Vec<u8> = Vec::with_capacity(1400);
        for _ in 0..200 {
            request_body.write_all(b"/home").unwrap();
        }
        sender.write_all(request_body.as_slice()).unwrap();
        assert_eq!(
            conn.try_read().unwrap_err(),
            ConnectionError::ParseError(RequestError::InvalidRequest)
        );
    }

    #[test]
    fn test_try_read_large_header_line() {
        // Header line longer than BUFFER_SIZE bytes.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(b"PATCH http://localhost/home HTTP/1.1\r\nhead: ")
            .unwrap();

        let mut request_body: Vec<u8> = Vec::with_capacity(1030);
        for _ in 0..86 {
            request_body.write_all(b"abcdefghijkl").unwrap();
        }
        request_body.write_all(b"\r\n\r\n").unwrap();
        sender.write_all(request_body.as_slice()).unwrap();
        assert!(conn.try_read().is_ok());

        let expected_msg = &format!("head: {}", String::from_utf8(request_body).unwrap())[..1024];
        assert_eq!(
            conn.try_read().unwrap_err(),
            ConnectionError::ParseError(RequestError::HeaderError(
                HttpHeaderError::SizeLimitExceeded(expected_msg.to_string())
            ))
        );
    }

    #[test]
    fn test_try_read_no_body_request() {
        // Request without body.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Expect: 100-continue\r\n\
                                 Transfer-Encoding: chunked\r\n\r\n",
            )
            .unwrap();
        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();
        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(0, true, true),
            body: None,
            files: Vec::new(),
        };
        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_segmented_req_line() {
        // Segmented request line.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender.write_all(b"PATCH http://local").unwrap();
        assert!(conn.try_read().is_ok());

        sender.write_all(b"host/home HTTP/1.1\r\n\r\n").unwrap();

        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();
        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(0, false, false),
            body: None,
            files: Vec::new(),
        };
        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_long_req_line_b2b() {
        // Long request line after another request.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        // Req line 23 + 10*x + 13 = 36 + 10* x    984 free in first try read
        sender
            .write_all(b"PATCH http://localhost/home HTTP/1.1\r\n\r\nPATCH http://localhost/")
            .unwrap();

        let mut request_line: Vec<u8> = Vec::with_capacity(980);
        for _ in 0..98 {
            request_line.write_all(b"localhost/").unwrap();
        }
        request_line.write_all(b" HTTP/1.1\r\n\r\n").unwrap();
        sender.write_all(request_line.as_slice()).unwrap();

        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();
        let expected_request = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(0, false, false),
            body: None,
            files: Vec::new(),
        };
        assert_eq!(request, expected_request);

        conn.try_read().unwrap();
        let request = conn.pop_parsed_request().unwrap();
        let mut expected_request_as_bytes = Vec::new();
        expected_request_as_bytes
            .write_all(b"http://localhost/")
            .unwrap();
        expected_request_as_bytes.append(request_line.as_mut());
        let expected_request = Request {
            request_line: RequestLine::new(
                Method::Patch,
                std::str::from_utf8(&expected_request_as_bytes[..997]).unwrap(),
                Version::Http11,
            ),
            headers: Headers::new(0, false, false),
            body: None,
            files: Vec::new(),
        };
        assert_eq!(request, expected_request);
    }

    #[test]
    fn test_try_read_double_request() {
        // Double request in a single read.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Transfer-Encoding: chunked\r\n\
                                 Content-Length: 26\r\n\r\nthis is not\n\r\na json \nbody",
            )
            .unwrap();
        sender
            .write_all(
                b"PUT http://farhost/away HTTP/1.1\r\nContent-Length: 23\r\n\r\nthis is another request",
            )
            .unwrap();

        let expected_request_first = Request {
            request_line: RequestLine::new(Method::Patch, "http://localhost/home", Version::Http11),
            headers: Headers::new(26, false, true),
            body: Some(Body::new(b"this is not\n\r\na json \nbody".to_vec())),
            files: Vec::new(),
        };

        conn.try_read().unwrap();
        let request_first = conn.pop_parsed_request().unwrap();
        let request_second = conn.pop_parsed_request().unwrap();

        let expected_request_second = Request {
            request_line: RequestLine::new(Method::Put, "http://farhost/away", Version::Http11),
            headers: Headers::new(23, false, false),
            body: Some(Body::new(b"this is another request".to_vec())),
            files: Vec::new(),
        };
        assert_eq!(request_first, expected_request_first);
        assert_eq!(request_second, expected_request_second);
    }

    #[test]
    fn test_try_read_connection_closed() {
        // Connection abruptly closed.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PATCH http://localhost/home HTTP/1.1\r\n\
                                 Transfer-Encoding: chunked\r\n\
                                 Content-Len",
            )
            .unwrap();

        conn.try_read().unwrap();
        sender.shutdown(std::net::Shutdown::Both).unwrap();

        assert_eq!(
            conn.try_read().unwrap_err(),
            ConnectionError::ConnectionClosed
        );
    }

    #[test]
    fn test_enqueue_response() {
        // Response without body.
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(sender);

        let response = Response::new(Version::Http11, StatusCode::OK);
        let mut expected_response: Vec<u8> = vec![];
        response.write_all(&mut expected_response).unwrap();

        conn.enqueue_response(response);
        assert!(conn.try_write().is_ok());

        let mut response_buffer = vec![0u8; expected_response.len()];
        receiver.read_exact(&mut response_buffer).unwrap();
        assert_eq!(response_buffer, expected_response);

        // Response with body.
        let (sender, mut receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(sender);
        let mut response = Response::new(Version::Http11, StatusCode::OK);
        let mut body: Vec<u8> = vec![];
        body.write_all(br#"{ "json": "body", "hello": "world" }"#)
            .unwrap();
        response.set_body(Body::new(body));
        let mut expected_response: Vec<u8> = vec![];
        response.write_all(&mut expected_response).unwrap();

        conn.enqueue_response(response);
        assert!(conn.try_write().is_ok());

        let mut response_buffer = vec![0u8; expected_response.len()];
        receiver.read_exact(&mut response_buffer).unwrap();
        assert_eq!(response_buffer, expected_response);
    }

    #[test]
    fn test_try_read_negative_content_len() {
        // Request with negative `Content-Length` header.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PUT http://localhost/home HTTP/1.1\r\n\
                                 Content-Length: -1\r\n\r\n",
            )
            .unwrap();
        assert_eq!(
            conn.try_read().unwrap_err(),
            ConnectionError::ParseError(RequestError::HeaderError(HttpHeaderError::InvalidValue(
                "Content-Length".to_string(),
                " -1".to_string()
            )))
        );
    }

    #[test]
    fn test_payload_size_limit() {
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        conn.set_payload_max_size(5);
        sender
            .write_all(
                b"PUT http://localhost/home HTTP/1.1\r\n\
                                 Content-Length: 51200\r\n\r\naaaaaa",
            )
            .unwrap();
        assert_eq!(
            conn.try_read().unwrap_err(),
            ConnectionError::ParseError(RequestError::SizeLimitExceeded(5, MAX_PAYLOAD_SIZE))
        );
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn test_payload_size_limit_above_32_bits() {
        // A length that does not fit in 32 bits is compared with the limit as it is.
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);
        sender
            .write_all(
                b"PUT http://localhost/home HTTP/1.1\r\n\
                                 Content-Length: 4294967296\r\n\r\naaaaaa",
            )
            .unwrap();
        assert_eq!(
            conn.try_read().unwrap_err(),
            ConnectionError::ParseError(RequestError::SizeLimitExceeded(MAX_PAYLOAD_SIZE, 1 << 32))
        );
    }

    #[test]
    fn test_read_bytes() {
        let (mut sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);

        // Cursor positioned at buffer end. Read should fail.
        conn.read_cursor = BUFFER_SIZE;
        sender.write_all(b"hello\0").unwrap();
        assert_eq!(
            conn.read_bytes().unwrap_err(),
            ConnectionError::ParseError(RequestError::Overflow)
        );

        // Cursor positioned before buffer end. Partial read should succeed.
        conn.read_cursor = BUFFER_SIZE - 3;
        sender.write_all(b"hello\0").unwrap();
        assert_eq!(conn.read_bytes(), Ok(BUFFER_SIZE));

        // Read the remaining 9 bytes - 3 left from the first "hello" and the 2nd full "hello".
        conn.read_cursor = 0;
        assert_eq!(conn.read_bytes(), Ok(9));
        sender.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            conn.read_bytes().unwrap_err(),
            ConnectionError::ConnectionClosed
        );
    }

    #[test]
    fn test_read_bytes_with_files() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).expect("Can't modify socket");
        let mut conn = HttpConnection::new(receiver);

        // Create 3 files, edit the content and rewind back to the start.
        let mut file1 = TempFile::new().unwrap().into_file();
        let mut file2 = TempFile::new().unwrap().into_file();
        let mut file3 = TempFile::new().unwrap().into_file();
        file1.write_all(b"foo").unwrap();
        file1.seek(SeekFrom::Start(0)).unwrap();
        file2.write_all(b"bar").unwrap();
        file2.seek(SeekFrom::Start(0)).unwrap();
        file3.write_all(b"foobar").unwrap();
        file3.seek(SeekFrom::Start(0)).unwrap();

        // Send 2 file descriptors along with 3 bytes of data.
        assert_eq!(
            sender.send_with_fds(
                &[[1, 2, 3].as_ref()],
                &[file1.into_raw_fd(), file2.into_raw_fd()]
            ),
            Ok(3)
        );

        // Check we receive the right amount of data along with the right
        // amount of file descriptors.
        assert_eq!(conn.read_bytes(), Ok(3));
        assert_eq!(conn.files.len(), 2);

        // Check the content of the data received
        assert_eq!(conn.buffer[0], 1);
        assert_eq!(conn.buffer[1], 2);
        assert_eq!(conn.buffer[2], 3);

        // Check the file descriptors are usable by checking the content that
        // can be read.
        let mut buf = [0; 10];
        assert_eq!(conn.files[0].read(&mut buf).unwrap(), 3);
        assert_eq!(&buf[..3], b"foo");
        assert_eq!(conn.files[1].read(&mut buf).unwrap(), 3);
        assert_eq!(&buf[..3], b"bar");

        // Send the 3rd file descriptor along with 1 byte of data.
        assert_eq!(
            sender.send_with_fds(&[[10].as_ref()], &[file3.into_raw_fd()]),
            Ok(1)
        );

        // Check the amount of data along with the amount of file descriptors
        // are updated.
        assert_eq!(conn.read_bytes(), Ok(1));
        assert_eq!(conn.files.len(), 3);

        // Check the content of the new data received
        assert_eq!(conn.buffer[0], 10);

        // Check the latest file descriptor is usable by checking the content
        // that can be read.
        let mut buf = [0; 10];
        assert_eq!(conn.files[2].read(&mut buf).unwrap(), 6);
        assert_eq!(&buf[..6], b"foobar");

        sender.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            conn.read_bytes().unwrap_err(),
            ConnectionError::ConnectionClosed
        );
    }

    #[test]
    fn test_shift_buffer_left() {
        let (_, receiver) = UnixStream::pair().unwrap();
        let mut conn = HttpConnection::new(receiver);

        assert_eq!(
            conn.shift_buffer_left(0, conn.buffer.len() + 1)
                .unwrap_err(),
            RequestError::Overflow
        );
        assert_eq!(
            conn.shift_buffer_left(1, 0).unwrap_err(),
            RequestError::Underflow
        );
        assert!(conn.shift_buffer_left(1, conn.buffer.len()).is_ok());
    }

    #[test]
    fn test_parse_request_line() {
        let (_, receiver) = UnixStream::pair().unwrap();
        let mut conn = HttpConnection::new(receiver);

        // Error case: end past buffer end.
        assert_eq!(
            conn.parse_request_line(&mut 0, conn.buffer.len() + 1)
                .unwrap_err(),
            ConnectionError::ParseError(RequestError::Overflow)
        );

        // Error case: start is past end.
        assert_eq!(
            conn.parse_request_line(&mut 1, 0).unwrap_err(),
            ConnectionError::ParseError(RequestError::Underflow)
        );

        // OK case.
        assert_eq!(conn.parse_request_line(&mut 1, BUFFER_SIZE), Ok(false));

        // Error case: invalid content.
        conn.buffer[0..8].copy_from_slice(b"foo\r\nbar");
        assert_eq!(
            conn.parse_request_line(&mut 0, BUFFER_SIZE).unwrap_err(),
            ConnectionError::ParseError(RequestError::InvalidRequest)
        );

        // OK case.
        conn.buffer[0..29].copy_from_slice(b"GET http://foo/bar HTTP/1.1\r\n");
        assert_eq!(conn.parse_request_line(&mut 0, BUFFER_SIZE), Ok(true));
    }

    #[test]
    fn test_parse_headers() {
        let (_, receiver) = UnixStream::pair().unwrap();
        let mut conn = HttpConnection::new(receiver);

        // Error case: end_cursor past buffer end.
        assert_eq!(
            conn.parse_headers(&mut 0, conn.buffer.len() + 1)
                .unwrap_err(),
            ConnectionError::ParseError(RequestError::Overflow)
        );

        // Error case: line_start_index is past end_cursor.
        assert_eq!(
            conn.parse_headers(&mut 1, 0).unwrap_err(),
            ConnectionError::ParseError(RequestError::Underflow)
        );

        // Error case: no request pending.
        // CRLF can be at the start of the buffer...
        conn.buffer[0] = CR;
        conn.buffer[1] = LF;
        assert_eq!(
            conn.parse_headers(&mut 0, BUFFER_SIZE).unwrap_err(),
            ConnectionError::ParseError(RequestError::HeadersWithoutPendingRequest)
        );
        // ...or somewhere in the middle.
        conn.buffer[0] = 0;
        conn.buffer[1] = CR;
        conn.buffer[2] = LF;
        assert_eq!(
            conn.parse_headers(&mut 0, BUFFER_SIZE).unwrap_err(),
            ConnectionError::ParseError(RequestError::HeadersWithoutPendingRequest)
        );

        // Error case: invalid header.
        conn.pending_request = Some(Request {
            request_line: RequestLine::new(Method::Get, "http://foo/bar", Version::Http11),
            headers: Headers::new(0, true, true),
            body: None,
            files: Vec::new(),
        });
        assert_eq!(
            conn.parse_headers(&mut 0, BUFFER_SIZE).unwrap_err(),
            ConnectionError::ParseError(RequestError::HeaderError(HttpHeaderError::InvalidFormat(
                "\0".to_string()
            )))
        );

        // OK case: incomplete header line.
        let hdr = b"Custom-Header-Testing: 1";
        conn.buffer[..hdr.len()].copy_from_slice(hdr);
        assert_eq!(conn.parse_headers(&mut 0, hdr.len()), Ok(false));

        // OK case: complete header line.
        let hdr = b"Custom-Header-Testing: 1\r\n";
        conn.buffer[..hdr.len()].copy_from_slice(hdr);
        assert_eq!(conn.parse_headers(&mut 0, hdr.len()), Ok(true));

        // OK case: complete header line, end of header.
        let hdr = b"\r\n";
        conn.buffer[..hdr.len()].copy_from_slice(hdr);
        assert_eq!(conn.parse_headers(&mut 0, hdr.len()), Ok(true));
    }

    #[test]
    fn test_parse_body() {
        let (_, receiver) = UnixStream::pair().unwrap();
        let mut conn = HttpConnection::new(receiver);

        // Error case: end_cursor past buffer end.
        assert_eq!(
            conn.parse_body(&mut 0usize, conn.buffer.len() + 1)
                .unwrap_err(),
            ConnectionError::ParseError(RequestError::Overflow)
        );

        // Error case: line_start_index is past end_cursor.
        assert_eq!(
            conn.parse_body(&mut 1usize, 0usize).unwrap_err(),
            ConnectionError::ParseError(RequestError::Underflow)
        );

        // OK case: consume the buffer.
        conn.body_bytes_to_be_read = 1;
        assert_eq!(conn.parse_body(&mut 0usize, 0usize), Ok(false));

        // Error case: there's more body to be parsed, but no pending request set.
        assert_eq!(
            conn.parse_body(&mut 0, BUFFER_SIZE).unwrap_err(),
            ConnectionError::ParseError(RequestError::BodyWithoutPendingRequest)
        );

        // Error case: read more bytes than we should have into the body of the request.
        conn.pending_request = Some(Request {
            request_line: RequestLine::new(Method::Get, "http://foo/bar", Version::Http11),
            headers: Headers::new(0, true, true),
            body: None,
            files: Vec::new(),
        });
        conn.body_vec = vec![0xde, 0xad, 0xbe, 0xef];
        assert_eq!(
            conn.parse_body(&mut 0, BUFFER_SIZE).unwrap_err(),
            ConnectionError::ParseError(RequestError::InvalidRequest)
        );

        // OK case.
        conn.body_vec.clear();
        assert_eq!(conn.parse_body(&mut 0, BUFFER_SIZE), Ok(true));
    }

    /// What a `MockStream` does when it is asked to write.
    #[derive(Clone, Copy)]
    enum WriteStep {
        /// Accept at most this many bytes.
        Accept(usize),
        /// Fail with `ErrorKind::Interrupted`.
        Interrupted,
        /// Report that zero bytes were written.
        Zero,
        /// Fail with `ErrorKind::BrokenPipe`.
        Broken,
        /// Fail with `ErrorKind::WouldBlock`.
        WouldBlock,
    }

    /// A stream that records what is written to it and that lets a test decide the
    /// outcome of each write. Once the script is consumed, writes accept everything.
    struct MockStream {
        /// Whether a vectored write takes bytes from all the buffers that it is given.
        /// Otherwise it behaves like the default `Write::write_vectored`, which only
        /// writes the first buffer that is not empty.
        vectored: bool,
        script: VecDeque<WriteStep>,
        received: Vec<u8>,
        write_calls: usize,
        /// The address of the first non-empty buffer that the last write was given.
        last_write_addr: usize,
    }

    impl MockStream {
        fn new(script: &[WriteStep]) -> Self {
            Self {
                vectored: true,
                script: script.iter().copied().collect(),
                received: Vec::new(),
                write_calls: 0,
                last_write_addr: 0,
            }
        }

        fn not_vectored(script: &[WriteStep]) -> Self {
            Self {
                vectored: false,
                ..Self::new(script)
            }
        }

        fn next_limit(&mut self) -> std::io::Result<usize> {
            self.write_calls += 1;
            match self.script.pop_front() {
                None => Ok(usize::MAX),
                Some(WriteStep::Accept(limit)) => Ok(limit),
                Some(WriteStep::Interrupted) => Err(std::io::ErrorKind::Interrupted.into()),
                Some(WriteStep::Zero) => Ok(0),
                Some(WriteStep::Broken) => Err(std::io::ErrorKind::BrokenPipe.into()),
                Some(WriteStep::WouldBlock) => Err(std::io::ErrorKind::WouldBlock.into()),
            }
        }
    }

    impl Read for MockStream {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl Write for MockStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.last_write_addr = buf.as_ptr() as usize;
            let count = self.next_limit()?.min(buf.len());
            self.received.extend_from_slice(&buf[..count]);
            Ok(count)
        }

        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> std::io::Result<usize> {
            let first_non_empty = bufs.iter().find(|buf| !buf.is_empty());
            if !self.vectored {
                return self.write(first_non_empty.map_or(&[][..], |buf| &**buf));
            }
            self.last_write_addr = first_non_empty.map_or(0, |buf| buf.as_ptr() as usize);
            let mut left = self.next_limit()?;
            let mut written = 0;
            for buf in bufs {
                let count = left.min(buf.len());
                self.received.extend_from_slice(&buf[..count]);
                left -= count;
                written += count;
            }
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl ScmSocket for MockStream {
        fn socket_fd(&self) -> std::os::unix::io::RawFd {
            -1
        }
    }

    fn response_with_body(body: &[u8]) -> Response {
        let mut response = Response::new(Version::Http11, StatusCode::OK);
        response.set_body(Body::new(body.to_vec()));
        response
    }

    fn serialize(response: &Response) -> Vec<u8> {
        let mut bytes = Vec::new();
        response.write_all(&mut bytes).unwrap();
        bytes
    }

    // The number of bytes that precede the body in a serialized response.
    fn head_len(response: &Response) -> usize {
        let mut head = Vec::new();
        response.write_head(&mut head).unwrap();
        head.len()
    }

    // Calls `try_write` until nothing is pending and returns the number of calls.
    fn write_until_done<T: Read + Write + ScmSocket>(conn: &mut HttpConnection<T>) -> usize {
        let mut calls = 0;
        while conn.pending_write() {
            conn.try_write().unwrap();
            calls += 1;
        }
        calls
    }

    // Calling `try_write` with nothing queued is an `InvalidWrite` and does not touch
    // the stream.
    #[test]
    fn test_try_write_nothing_to_write() {
        let mut conn = HttpConnection::new(MockStream::new(&[]));
        assert!(!conn.pending_write());
        assert_eq!(conn.try_write().unwrap_err(), ConnectionError::InvalidWrite);
        assert_eq!(conn.stream.write_calls, 0);
    }

    // A `try_write` call performs exactly one write on the stream, and the write that
    // follows a partial one starts at the first unsent byte, which has not moved.
    #[test]
    fn test_try_write_one_write_per_call() {
        // A response that the stream accepts in full is sent by a single `try_write`
        // call, which performs a single write on the stream.
        let response = response_with_body(b"0123456789");
        let expected = serialize(&response);

        let mut conn = HttpConnection::new(MockStream::new(&[]));
        conn.enqueue_response(response);
        assert!(conn.pending_write());
        conn.try_write().unwrap();
        assert!(!conn.pending_write());
        assert_eq!(conn.stream.write_calls, 1);
        assert_eq!(conn.stream.received, expected);

        // A partial write is not retried by the same call.
        let response = response_with_body(b"0123456789");
        let mut conn = HttpConnection::new(MockStream::new(&[WriteStep::Accept(7)]));
        conn.enqueue_response(response);
        conn.try_write().unwrap();
        assert!(conn.pending_write());
        assert_eq!(conn.stream.write_calls, 1);
        assert_eq!(conn.stream.received, expected[..7]);
        let first_write_addr = conn.stream.last_write_addr;
        conn.try_write().unwrap();
        // The bytes that were left to send are written from where they were.
        assert_eq!(conn.stream.last_write_addr, first_write_addr + 7);
        assert!(!conn.pending_write());
        assert_eq!(conn.stream.write_calls, 2);
        assert_eq!(conn.stream.received, expected);
    }

    // Whatever number of bytes the stream accepts per write, it receives the response
    // once and in order, in the fewest calls that this allows.
    #[test]
    fn test_try_write_partial_writes() {
        let body: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        let response = response_with_body(&body);
        let expected = serialize(&response);

        // A stream that accepts a fixed number of bytes per write, for each size
        // between one byte and more than the whole response.
        for chunk in 1..=expected.len() + 1 {
            let script = vec![WriteStep::Accept(chunk); expected.len()];
            let mut conn = HttpConnection::new(MockStream::new(&script));
            conn.enqueue_response(response_with_body(&body));
            let calls = write_until_done(&mut conn);
            assert_eq!(calls, expected.len().div_ceil(chunk), "chunk size {chunk}");
            assert_eq!(conn.stream.write_calls, calls, "chunk size {chunk}");
            assert_eq!(conn.stream.received, expected, "chunk size {chunk}");
        }
    }

    // The body is written from where the `Response` holds it, not from a copy, and a
    // partial write of it does not move what is left.
    #[test]
    fn test_try_write_body_not_copied() {
        let body: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        let response = response_with_body(&body);
        let expected = serialize(&response);
        let head_len = head_len(&response);
        let body_addr = response.body_bytes().as_ptr() as usize;

        let mut conn = HttpConnection::new(MockStream::new(&[
            WriteStep::Accept(head_len),
            WriteStep::Accept(10),
        ]));
        conn.enqueue_response(response);
        conn.try_write().unwrap();
        assert_ne!(conn.stream.last_write_addr, body_addr);
        // The head has been sent: the next writes are given the bytes of the body,
        // where the `Response` holds them.
        conn.try_write().unwrap();
        assert_eq!(conn.stream.last_write_addr, body_addr);
        conn.try_write().unwrap();
        assert_eq!(conn.stream.last_write_addr, body_addr + 10);
        assert!(!conn.pending_write());
        assert_eq!(conn.stream.received, expected);
    }

    // A stream whose `write_vectored` is the default one takes the head and the body
    // in separate writes, and the response is still sent whole and in order.
    #[test]
    fn test_try_write_not_vectored() {
        let body: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        let response = response_with_body(&body);
        let expected = serialize(&response);
        let head_len = head_len(&response);

        // A stream that only takes the first buffer of a vectored write needs a call
        // for the headers and another one for the body.
        let mut conn = HttpConnection::new(MockStream::not_vectored(&[]));
        conn.enqueue_response(response_with_body(&body));
        conn.try_write().unwrap();
        assert!(conn.pending_write());
        assert_eq!(conn.stream.received, expected[..head_len]);
        conn.try_write().unwrap();
        assert!(!conn.pending_write());
        assert_eq!(conn.stream.received, expected);

        // Without a body, a single call is enough.
        let response = Response::new(Version::Http11, StatusCode::NoContent);
        let expected_no_body = serialize(&response);
        let mut conn = HttpConnection::new(MockStream::not_vectored(&[]));
        conn.enqueue_response(response);
        assert_eq!(write_until_done(&mut conn), 1);
        assert_eq!(conn.stream.received, expected_no_body);

        // Partial writes of every size: a write never spans the headers and the body.
        for chunk in 1..=expected.len() + 1 {
            let script = vec![WriteStep::Accept(chunk); expected.len()];
            let mut conn = HttpConnection::new(MockStream::not_vectored(&script));
            conn.enqueue_response(response_with_body(&body));
            let calls = write_until_done(&mut conn);
            assert_eq!(
                calls,
                head_len.div_ceil(chunk) + body.len().div_ceil(chunk),
                "chunk size {chunk}"
            );
            assert_eq!(conn.stream.received, expected, "chunk size {chunk}");
        }
    }

    // An interrupted write is retried by the next call: it is not an error, and no
    // byte is lost or sent twice.
    #[test]
    fn test_try_write_interrupted() {
        let response = response_with_body(b"0123456789");
        let expected = serialize(&response);
        let head_len = head_len(&response);

        // An interrupted write is not an error and it does not lose or repeat any byte,
        // be it the first write of a response or one after a partial write.
        let mut conn = HttpConnection::new(MockStream::new(&[
            WriteStep::Interrupted,
            WriteStep::Accept(head_len - 3),
            WriteStep::Interrupted,
            WriteStep::Accept(5),
            WriteStep::Interrupted,
        ]));
        conn.enqueue_response(response);
        conn.try_write().unwrap();
        assert!(conn.pending_write());
        assert!(conn.stream.received.is_empty());
        conn.try_write().unwrap();
        conn.try_write().unwrap();
        assert!(conn.pending_write());
        assert_eq!(conn.stream.received, expected[..head_len - 3]);
        conn.try_write().unwrap();
        conn.try_write().unwrap();
        assert!(conn.pending_write());
        assert_eq!(conn.stream.received, expected[..head_len + 2]);
        conn.try_write().unwrap();
        assert!(!conn.pending_write());
        assert_eq!(conn.stream.received, expected);
        assert_eq!(conn.stream.write_calls, 6);
    }

    // A write that fails, accepts nothing or would block ends the connection: the
    // response being sent and the queued ones are dropped, however much was sent.
    #[test]
    fn test_try_write_connection_closed() {
        let body = [b'x'; 64];
        let head_len = head_len(&response_with_body(&body));

        // The stream fails or accepts nothing: before anything was sent, inside the
        // headers, at the boundary between the headers and the body, inside the body.
        // A stream that would block is handled like one that failed: the caller is
        // expected to call `try_write` only when the stream is writable.
        for failure in [WriteStep::Zero, WriteStep::Broken, WriteStep::WouldBlock] {
            for sent in [0, 5, head_len, head_len + 10] {
                let mut script = vec![];
                if sent > 0 {
                    script.push(WriteStep::Accept(sent));
                }
                script.push(failure);
                let mut conn = HttpConnection::new(MockStream::new(&script));
                conn.enqueue_response(response_with_body(&body));
                conn.enqueue_response(response_with_body(b"second"));
                if sent > 0 {
                    conn.try_write().unwrap();
                    assert!(conn.pending_write());
                }
                assert_eq!(
                    conn.try_write().unwrap_err(),
                    ConnectionError::ConnectionClosed
                );
                // Both the response that was being sent and the queued one are dropped.
                assert!(!conn.pending_write());
                assert_eq!(conn.try_write().unwrap_err(), ConnectionError::InvalidWrite);
                assert_eq!(conn.stream.received.len(), sent);
            }
        }
    }

    // Responses are sent whole and in the order in which they were queued: a write
    // never carries bytes of two responses.
    #[test]
    fn test_try_write_queued_responses() {
        let bodies: [&[u8]; 4] = [b"first", b"", b"the third response", b"4"];
        let mut expected = vec![];
        let mut conn = HttpConnection::new(MockStream::new(&[]));
        for body in bodies {
            let response = response_with_body(body);
            expected.push(serialize(&response));
            conn.enqueue_response(response);
        }

        // Each call sends one response, in the order in which they were queued.
        let mut sent = vec![];
        for response in &expected {
            assert!(conn.pending_write());
            conn.try_write().unwrap();
            sent.extend_from_slice(response);
            assert_eq!(conn.stream.received, sent);
        }
        assert!(!conn.pending_write());
        assert_eq!(conn.stream.write_calls, bodies.len());

        // Same responses, three bytes per write: no byte of a response is sent before
        // the previous response is complete, and a write never spans two responses.
        let script = vec![WriteStep::Accept(3); sent.len()];
        let mut conn = HttpConnection::new(MockStream::new(&script));
        for body in bodies {
            conn.enqueue_response(response_with_body(body));
        }
        let calls = write_until_done(&mut conn);
        assert_eq!(
            calls,
            expected.iter().map(|r| r.len().div_ceil(3)).sum::<usize>()
        );
        assert_eq!(conn.stream.received, sent);

        // A response that is queued while another one is being sent.
        let mut conn = HttpConnection::new(MockStream::new(&[WriteStep::Accept(10)]));
        conn.enqueue_response(response_with_body(bodies[0]));
        conn.try_write().unwrap();
        conn.enqueue_response(response_with_body(bodies[1]));
        write_until_done(&mut conn);
        assert_eq!(
            conn.stream.received,
            [&expected[0][..], &expected[1][..]].concat()
        );
    }

    // `clear_write_buffer` also forgets a response that was partly sent, so that the
    // next response is sent from its first byte.
    #[test]
    fn test_clear_write_buffer() {
        let head_len = head_len(&response_with_body(&[b'a'; 100]));
        let expected_second = serialize(&response_with_body(b"second"));

        // Discard a response of which a part was sent, once inside the headers and once
        // inside the body. A response that is queued afterwards is sent from its start.
        for sent in [head_len - 1, head_len + 50] {
            let mut conn = HttpConnection::new(MockStream::new(&[WriteStep::Accept(sent)]));
            conn.enqueue_response(response_with_body(&[b'a'; 100]));
            conn.enqueue_response(response_with_body(b"discarded"));
            conn.try_write().unwrap();
            assert!(conn.pending_write());
            conn.clear_write_buffer();
            assert!(!conn.pending_write());
            assert_eq!(conn.try_write().unwrap_err(), ConnectionError::InvalidWrite);

            conn.enqueue_response(response_with_body(b"second"));
            assert!(conn.pending_write());
            conn.try_write().unwrap();
            assert!(!conn.pending_write());
            assert_eq!(conn.stream.received[sent..], expected_second);
        }
    }
}
