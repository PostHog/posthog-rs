//! Gzip for the SDK's own HTTP traffic, done here rather than by reqwest's
//! `gzip` feature: Cargo unifies features, so enabling it would make every
//! reqwest client in the app send `Accept-Encoding: gzip` and decode responses
//! (posthog-rs#444).
//!
//! Decoding matches reqwest's `gzip` feature, so the SDK behaves the same
//! whether or not another crate turns that feature on (reqwest then decodes
//! first and strips the header).

use std::fmt;
use std::io::{self, Read, Write};

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, CONTENT_ENCODING};

const READ_CHUNK_BYTES: usize = 8 * 1024;

#[derive(Debug)]
pub(crate) enum BodyError {
    Http(reqwest::Error),
    Io(io::Error),
    Json(serde_json::Error),
}

impl BodyError {
    pub(crate) fn without_url(self) -> Self {
        match self {
            BodyError::Http(error) => BodyError::Http(error.without_url()),
            // The body stream wraps reqwest errors in io::Error.
            BodyError::Io(error)
                if error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<reqwest::Error>()) =>
            {
                let inner = error.into_inner().expect("checked above");
                let http = inner.downcast::<reqwest::Error>().expect("checked above");
                BodyError::Http(http.without_url())
            }
            other => other,
        }
    }
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BodyError::Http(error) => error.fmt(f),
            BodyError::Io(error) => error.fmt(f),
            BodyError::Json(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for BodyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BodyError::Http(error) => error.source(),
            BodyError::Io(error) => error.source(),
            BodyError::Json(error) => error.source(),
        }
    }
}

fn accept_gzip(headers: &mut HeaderMap) {
    headers
        .entry(ACCEPT_ENCODING)
        .or_insert(HeaderValue::from_static("gzip"));
}

fn is_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_ENCODING)
        .is_some_and(|value| value.as_bytes() == b"gzip")
}

/// The decoded body, kept to `limit` bytes. Writing past the limit fails, so
/// a small compressed body can't decode into an unbounded allocation.
struct Capped {
    out: Vec<u8>,
    limit: usize,
}

impl Capped {
    fn is_full(&self) -> bool {
        self.out.len() >= self.limit
    }
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let room = self.limit - self.out.len();
        if room == 0 && !buf.is_empty() {
            return Err(io::Error::other("decoded body reached its size limit"));
        }
        let n = room.min(buf.len());
        self.out.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Decodes one gzip member fed in chunks, keeping the first `limit` decoded
/// bytes, as `Read::take(limit)` over the decoded stream would.
struct GzipBody {
    decoder: flate2::write::GzDecoder<Capped>,
    received: bool,
}

impl GzipBody {
    fn new(limit: usize) -> Self {
        GzipBody {
            decoder: flate2::write::GzDecoder::new(Capped {
                out: Vec::new(),
                limit,
            }),
            received: false,
        }
    }

    /// Returns whether more input is wanted: false once the member has ended
    /// or the limit is reached.
    fn feed(&mut self, mut chunk: &[u8]) -> io::Result<bool> {
        self.received |= !chunk.is_empty();
        while !chunk.is_empty() {
            match self.decoder.write(chunk) {
                Ok(0) => return Ok(false),
                Ok(n) => chunk = &chunk[n..],
                Err(_) if self.decoder.get_ref().is_full() => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(!self.decoder.get_ref().is_full())
    }

    fn finish(mut self) -> io::Result<Vec<u8>> {
        if !self.received {
            return Ok(Vec::new());
        }
        match self.decoder.try_finish() {
            Ok(()) => {}
            Err(_) if self.decoder.get_ref().is_full() => {}
            Err(error) => return Err(error),
        }
        Ok(std::mem::take(&mut self.decoder.get_mut().out))
    }
}

pub(crate) mod blocking {
    use super::*;
    use reqwest::blocking::{RequestBuilder, Response};
    #[cfg(not(feature = "async-client"))]
    use serde::de::DeserializeOwned;

    pub(crate) fn send(request: RequestBuilder) -> reqwest::Result<Response> {
        let (client, request) = request.build_split();
        let mut request = request?;
        accept_gzip(request.headers_mut());
        client.execute(request)
    }

    #[cfg(any(not(feature = "async-client"), feature = "stateful", test))]
    pub(crate) fn read(response: Response, limit: usize) -> Result<Vec<u8>, BodyError> {
        let mut out = Vec::new();
        if !is_gzip(response.headers()) {
            response
                .take(limit as u64)
                .read_to_end(&mut out)
                .map_err(BodyError::Io)?;
            return Ok(out);
        }
        decode(response, limit)
    }

    pub(crate) fn bytes(response: Response) -> Result<bytes::Bytes, BodyError> {
        if !is_gzip(response.headers()) {
            return response.bytes().map_err(BodyError::Http);
        }
        Ok(bytes::Bytes::from(decode(response, usize::MAX)?))
    }

    pub(crate) fn text(response: Response) -> Result<String, BodyError> {
        if !is_gzip(response.headers()) {
            return response.text().map_err(BodyError::Http);
        }
        let body = decode(response, usize::MAX)?;
        Ok(String::from_utf8(body)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    #[cfg(not(feature = "async-client"))]
    pub(crate) fn json<T: DeserializeOwned>(response: Response) -> Result<T, BodyError> {
        let body = bytes(response)?;
        serde_json::from_slice(&body).map_err(BodyError::Json)
    }

    fn decode(mut response: Response, limit: usize) -> Result<Vec<u8>, BodyError> {
        let mut body = GzipBody::new(limit);
        let mut chunk = vec![0; READ_CHUNK_BYTES];
        loop {
            let n = match response.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(BodyError::Io(error)),
            };
            if !body.feed(&chunk[..n]).map_err(BodyError::Io)? {
                break;
            }
        }
        body.finish().map_err(BodyError::Io)
    }
}

#[cfg(feature = "async-client")]
pub(crate) mod nonblocking {
    use super::*;
    use reqwest::{RequestBuilder, Response};
    use serde::de::DeserializeOwned;

    pub(crate) async fn send(request: RequestBuilder) -> reqwest::Result<Response> {
        let (client, request) = request.build_split();
        let mut request = request?;
        accept_gzip(request.headers_mut());
        client.execute(request).await
    }

    pub(crate) async fn read(mut response: Response, limit: usize) -> Result<Vec<u8>, BodyError> {
        if is_gzip(response.headers()) {
            return decode(response, limit).await;
        }
        let mut out = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(BodyError::Http)? {
            let n = chunk.len().min(limit - out.len());
            out.extend_from_slice(&chunk[..n]);
            if out.len() == limit {
                break;
            }
        }
        Ok(out)
    }

    pub(crate) async fn bytes(response: Response) -> Result<bytes::Bytes, BodyError> {
        if !is_gzip(response.headers()) {
            return response.bytes().await.map_err(BodyError::Http);
        }
        Ok(bytes::Bytes::from(decode(response, usize::MAX).await?))
    }

    pub(crate) async fn text(response: Response) -> Result<String, BodyError> {
        if !is_gzip(response.headers()) {
            return response.text().await.map_err(BodyError::Http);
        }
        let body = decode(response, usize::MAX).await?;
        Ok(String::from_utf8(body)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    pub(crate) async fn json<T: DeserializeOwned>(response: Response) -> Result<T, BodyError> {
        let body = bytes(response).await?;
        serde_json::from_slice(&body).map_err(BodyError::Json)
    }

    async fn decode(mut response: Response, limit: usize) -> Result<Vec<u8>, BodyError> {
        let mut body = GzipBody::new(limit);
        while let Some(chunk) = response.chunk().await.map_err(BodyError::Http)? {
            if !body.feed(&chunk).map_err(BodyError::Io)? {
                break;
            }
        }
        body.finish().map_err(BodyError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        crate::compression::gzip(bytes).unwrap()
    }

    fn decode_in_chunks(input: &[u8], chunk: usize, limit: usize) -> io::Result<Vec<u8>> {
        let mut body = GzipBody::new(limit);
        for part in input.chunks(chunk) {
            if !body.feed(part)? {
                break;
            }
        }
        body.finish()
    }

    /// Expected bodies are what reqwest's `gzip` feature produced.
    #[test]
    fn decoding_matches_the_reqwest_gzip_baseline() {
        let hello = gzip(b"hello");
        let with = |tail: &[u8]| [hello.as_slice(), tail].concat();
        let cases: [(&str, Vec<u8>, Option<&str>); 7] = [
            ("valid", hello.clone(), Some("hello")),
            ("empty", Vec::new(), Some("")),
            ("invalid", b"not gzip at all".to_vec(), None),
            ("trailing junk", with(b"junk"), Some("hello")),
            ("trailing zeros", with(&[0, 0, 0, 0]), Some("hello")),
            ("two members", with(&gzip(b"world")), Some("hello")),
            ("truncated", hello[..hello.len() - 4].to_vec(), None),
        ];
        for (name, input, expected) in cases {
            for chunk in [1, 3, input.len().max(1)] {
                let decoded = decode_in_chunks(&input, chunk, usize::MAX);
                assert_eq!(
                    decoded.ok().map(|bytes| String::from_utf8(bytes).unwrap()),
                    expected.map(str::to_owned),
                    "{name}, fed {chunk} bytes at a time"
                );
            }
        }
    }

    #[test]
    fn the_limit_applies_to_decoded_bytes_and_stops_reading() {
        let decoded = vec![b'a'; 4 << 20];
        let bomb = gzip(&decoded);
        assert!(bomb.len() < 16 * 1024);

        let mut body = GzipBody::new(4097);
        let mut fed = 0;
        for part in bomb.chunks(64) {
            fed += part.len();
            if !body.feed(part).unwrap() {
                break;
            }
        }
        assert!(fed < bomb.len(), "reading stops once the limit is reached");
        assert_eq!(body.finish().unwrap(), vec![b'a'; 4097]);

        let exact = decode_in_chunks(&gzip(b"hello"), 2, 5).unwrap();
        assert_eq!(exact, b"hello");
    }

    #[test]
    fn a_body_exactly_at_the_limit_is_whole_and_one_over_is_capped() {
        let body = vec![b'a'; 4096];
        let wire = gzip(&body);
        for chunk in [1, 7, wire.len()] {
            assert_eq!(
                decode_in_chunks(&wire, chunk, 4096).unwrap(),
                body,
                "at the limit, fed {chunk} bytes at a time"
            );
            assert_eq!(
                decode_in_chunks(&wire, chunk, 4095).unwrap(),
                &body[..4095],
                "one over the limit, fed {chunk} bytes at a time"
            );
        }
    }

    #[test]
    fn only_exactly_gzip_is_decoded() {
        for (value, expected) in [
            (Some("gzip"), true),
            (Some("GZIP"), false),
            (Some("x-gzip"), false),
            (Some("gzip, identity"), false),
            (Some("br"), false),
            (None, false),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(CONTENT_ENCODING, HeaderValue::from_static(value));
            }
            assert_eq!(is_gzip(&headers), expected, "{value:?}");
        }
    }

    #[test]
    fn accept_encoding_is_added_only_when_absent() {
        let mut headers = HeaderMap::new();
        accept_gzip(&mut headers);
        assert_eq!(headers[ACCEPT_ENCODING], "gzip");

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        accept_gzip(&mut headers);
        assert_eq!(headers[ACCEPT_ENCODING], "identity");
        assert_eq!(headers.get_all(ACCEPT_ENCODING).iter().count(), 1);
    }

    fn serve(response: Vec<u8>) -> (String, mpsc::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = io::BufReader::new(stream);
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                headers.push(line.trim_end().to_ascii_lowercase());
            }
            let _ = tx.send(headers);
            let _ = reader.into_inner().write_all(&response);
        });
        (url, rx)
    }

    fn response(status: &str, content_encoding: Option<&str>, body: &[u8]) -> Vec<u8> {
        let mut head = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
        if let Some(encoding) = content_encoding {
            head.push_str(&format!("content-encoding: {encoding}\r\n"));
        }
        if !status.starts_with("204") && !status.starts_with("304") {
            head.push_str(&format!("content-length: {}\r\n", body.len()));
        }
        head.push_str("\r\n");
        [head.as_bytes(), body].concat()
    }

    fn accept_encoding(headers: &[String]) -> Option<&str> {
        headers
            .iter()
            .find_map(|line| line.strip_prefix("accept-encoding:"))
            .map(str::trim)
    }

    /// Each response, the body the SDK reads from it, and the body a
    /// `HEAD` request reads.
    type WireCase = (&'static str, Vec<u8>, Option<Vec<u8>>);

    fn wire_cases() -> Vec<WireCase> {
        let hello = gzip(b"hello");
        vec![
            (
                "valid",
                response("200 OK", Some("gzip"), &hello),
                Some(b"hello".to_vec()),
            ),
            (
                "empty 200",
                response("200 OK", Some("gzip"), b""),
                Some(Vec::new()),
            ),
            (
                "empty 204",
                response("204 No Content", Some("gzip"), b""),
                Some(Vec::new()),
            ),
            (
                "empty 304",
                response("304 Not Modified", Some("gzip"), b""),
                Some(Vec::new()),
            ),
            (
                "invalid",
                response("200 OK", Some("gzip"), b"not gzip"),
                None,
            ),
            (
                "uppercase",
                response("200 OK", Some("GZIP"), &hello),
                Some(hello.clone()),
            ),
            (
                "x-gzip",
                response("200 OK", Some("x-gzip"), &hello),
                Some(hello.clone()),
            ),
            (
                "absent",
                response("200 OK", None, b"plain"),
                Some(b"plain".to_vec()),
            ),
        ]
    }

    #[test]
    fn blocking_requests_ask_for_gzip_and_read_the_decoded_body() {
        let client = reqwest::blocking::Client::new();
        for (name, wire, expected) in wire_cases() {
            let (url, requests) = serve(wire);
            let response = blocking::send(client.get(&url)).unwrap();
            assert_eq!(accept_encoding(&requests.recv().unwrap()), Some("gzip"));
            let read = blocking::read(response, usize::MAX).ok();
            assert_eq!(read, expected, "{name}");
        }

        let (url, requests) = serve(response("200 OK", None, b""));
        blocking::send(client.get(&url).header(ACCEPT_ENCODING, "identity")).unwrap();
        assert_eq!(accept_encoding(&requests.recv().unwrap()), Some("identity"));

        let (url, _) = serve(response("200 OK", Some("gzip"), &gzip(b"hello")));
        let response = blocking::send(client.head(&url)).unwrap();
        assert_eq!(blocking::bytes(response).unwrap(), &b""[..]);
    }

    #[test]
    fn blocking_readers_decode_and_cap_the_decoded_body() {
        let client = reqwest::blocking::Client::new();
        let get = |wire: Vec<u8>| blocking::send(client.get(serve(wire).0)).unwrap();
        let json = gzip(br#"{"quotaLimited":true}"#);

        assert_eq!(
            blocking::text(get(response("200 OK", Some("gzip"), &json))).unwrap(),
            r#"{"quotaLimited":true}"#
        );
        assert_eq!(
            blocking::bytes(get(response("200 OK", Some("gzip"), &json))).unwrap(),
            &br#"{"quotaLimited":true}"#[..]
        );
        #[cfg(not(feature = "async-client"))]
        assert_eq!(
            blocking::json::<serde_json::Value>(get(response("200 OK", Some("gzip"), &json)))
                .unwrap(),
            serde_json::json!({"quotaLimited": true})
        );

        let bomb = gzip(&vec![b' '; 4 << 20]);
        let read = blocking::read(get(response("200 OK", Some("gzip"), &bomb)), 4097).unwrap();
        assert_eq!(read.len(), 4097);
        let plain = vec![b' '; 8192];
        let read = blocking::read(get(response("200 OK", None, &plain)), 4097).unwrap();
        assert_eq!(read.len(), 4097);
    }

    #[test]
    fn without_url_unwraps_a_transport_error_from_the_decoder() {
        let client = reqwest::blocking::Client::new();
        let mut cut_off = response("200 OK", Some("gzip"), &gzip(b"hello"));
        cut_off.truncate(cut_off.len() - 8);
        let (url, _) = serve(cut_off);
        let error = blocking::bytes(blocking::send(client.get(&url)).unwrap()).unwrap_err();
        assert!(matches!(error, BodyError::Io(_)), "{:?}", error);
        let error = error.without_url();
        assert!(
            matches!(&error, BodyError::Http(http) if http.url().is_none()),
            "{:?}",
            error
        );
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn async_requests_ask_for_gzip_and_read_the_decoded_body() {
        let client = reqwest::Client::new();
        for (name, wire, expected) in wire_cases() {
            let (url, requests) = serve(wire);
            let response = nonblocking::send(client.get(&url)).await.unwrap();
            assert_eq!(accept_encoding(&requests.recv().unwrap()), Some("gzip"));
            let read = nonblocking::read(response, usize::MAX).await.ok();
            assert_eq!(read, expected, "{name}");
        }

        let (url, requests) = serve(response("200 OK", None, b""));
        nonblocking::send(client.get(&url).header(ACCEPT_ENCODING, "identity"))
            .await
            .unwrap();
        assert_eq!(accept_encoding(&requests.recv().unwrap()), Some("identity"));

        let (url, _) = serve(response("200 OK", Some("gzip"), &gzip(b"hello")));
        let response = nonblocking::send(client.head(&url)).await.unwrap();
        assert_eq!(nonblocking::bytes(response).await.unwrap(), &b""[..]);
    }

    #[cfg(feature = "async-client")]
    #[tokio::test]
    async fn async_readers_decode_and_cap_the_decoded_body() {
        let client = reqwest::Client::new();
        let json = gzip(br#"{"quotaLimited":true}"#);
        let wire = || response("200 OK", Some("gzip"), &json);
        let get = |wire: Vec<u8>| nonblocking::send(client.get(serve(wire).0));

        assert_eq!(
            nonblocking::text(get(wire()).await.unwrap()).await.unwrap(),
            r#"{"quotaLimited":true}"#
        );
        assert_eq!(
            nonblocking::bytes(get(wire()).await.unwrap())
                .await
                .unwrap(),
            &br#"{"quotaLimited":true}"#[..]
        );
        assert_eq!(
            nonblocking::json::<serde_json::Value>(get(wire()).await.unwrap())
                .await
                .unwrap(),
            serde_json::json!({"quotaLimited": true})
        );

        let bomb = gzip(&vec![b' '; 4 << 20]);
        let decoded = get(response("200 OK", Some("gzip"), &bomb)).await.unwrap();
        assert_eq!(nonblocking::read(decoded, 4097).await.unwrap().len(), 4097);
        let plain = get(response("200 OK", None, &[b' '; 8192])).await.unwrap();
        assert_eq!(nonblocking::read(plain, 4097).await.unwrap().len(), 4097);
    }
}
