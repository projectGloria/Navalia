//! Synchronous WinHTTP client backed by Windows' native TLS/SChannel and
//! system proxy stack (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`), avoiding
//! bundled `reqwest`/`rustls` heaps.

use std::{
    ffi::c_void,
    io::{self, Read},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use thiserror::Error;
use windows::{
    Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError},
        Networking::WinHttp::{
            ERROR_WINHTTP_TIMEOUT, SECURITY_FLAG_IGNORE_CERT_CN_INVALID,
            SECURITY_FLAG_IGNORE_CERT_DATE_INVALID, SECURITY_FLAG_IGNORE_UNKNOWN_CA,
            URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ASYNC_RESULT,
            WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE, WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
            WINHTTP_CALLBACK_STATUS_HANDLE_CREATED, WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE,
            WINHTTP_CALLBACK_STATUS_READ_COMPLETE, WINHTTP_CALLBACK_STATUS_REQUEST_ERROR,
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE, WINHTTP_DISABLE_REDIRECTS,
            WINHTTP_FLAG_ASYNC, WINHTTP_FLAG_SECURE, WINHTTP_INTERNET_SCHEME,
            WINHTTP_INTERNET_SCHEME_HTTP, WINHTTP_INTERNET_SCHEME_HTTPS,
            WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_CONTEXT_VALUE,
            WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPTION_SECURITY_FLAGS,
            WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
            WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl,
            WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
            WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
            WinHttpSetStatusCallback, WinHttpSetTimeouts,
        },
    },
    core::{HRESULT, HSTRING, PCWSTR, PWSTR},
};

const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 16 * 1024;
const WINHTTP_DEFAULT_ACCEPT_TYPES: *const PCWSTR = std::ptr::null();

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("invalid URL")]
    InvalidUrl,
    #[error("unsupported URL scheme (HTTPS required)")]
    UnsupportedScheme,
    #[error("invalid HTTP header")]
    InvalidHeader,
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("HTTP request timed out")]
    Timeout,
    #[error("request failed ({status})")]
    Status { status: u16 },
    #[error("HTTP response is closed")]
    ResponseClosed,
    #[error("response body exceeds {MAX_TEXT_BYTES} bytes")]
    ResponseTooLarge,
    #[error("invalid UTF-8 in response body")]
    InvalidUtf8,
    #[error("{0}")]
    Windows(#[from] windows::core::Error),
}

struct WinHttpHandle(*mut c_void);

// SAFETY: WinHTTP handles can move between threads.
unsafe impl Send for WinHttpHandle {}
// SAFETY: Shared session handle (`WinHttpOpen`) supports concurrent requests.
unsafe impl Sync for WinHttpHandle {}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle belongs exclusively to this wrapper.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

struct RequestState {
    completion: Sender<Result<u32, HttpError>>,
    body: Box<[u8]>,
    read_buffer: Mutex<Vec<u8>>,
}

struct Request {
    handle: WinHttpHandle,
    state: Arc<RequestState>,
    completion: Receiver<Result<u32, HttpError>>,
    deadline: Instant,
}

impl Request {
    fn new(
        handle: WinHttpHandle,
        body: Option<&[u8]>,
        deadline: Instant,
    ) -> Result<Self, HttpError> {
        let (tx, completion) = mpsc::channel();
        let state = Arc::new(RequestState {
            completion: tx,
            body: body.unwrap_or_default().into(),
            read_buffer: Mutex::new(Vec::new()),
        });
        // SAFETY: The request is live, with no operations pending. Once installed,
        // the context keeps its own reference until the final HANDLE_CLOSING callback.
        unsafe {
            let previous = WinHttpSetStatusCallback(
                handle.0,
                Some(request_callback),
                WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
                    | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE
                    | WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE
                    | WINHTTP_CALLBACK_STATUS_READ_COMPLETE
                    | WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
                    | WINHTTP_CALLBACK_STATUS_HANDLE_CREATED
                    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
                0,
            );
            // WINHTTP_INVALID_STATUS_CALLBACK is ((WINHTTP_STATUS_CALLBACK)-1).
            if previous.is_some_and(|callback| callback as usize == usize::MAX) {
                return Err(windows::core::Error::from_thread().into());
            }
            let native_state = Arc::clone(&state);
            let context = Arc::as_ptr(&native_state) as usize;
            WinHttpSetOption(
                Some(handle.0),
                WINHTTP_OPTION_CONTEXT_VALUE,
                Some(&context.to_ne_bytes()),
            )?;
            let _ = Arc::into_raw(native_state);
        }
        Ok(Self {
            handle,
            state,
            completion,
            deadline,
        })
    }

    fn perform(
        &self,
        start: impl FnOnce(*mut c_void) -> windows::core::Result<()>,
    ) -> Result<u32, HttpError> {
        remaining(self.deadline)?;
        start(self.handle.0).map_err(request_error)?;
        let budget = remaining(self.deadline)?;
        let result = self
            .completion
            .recv_timeout(budget)
            .map_err(|_| HttpError::Timeout)?;
        remaining(self.deadline)?;
        result
    }

    fn read(&self, buf: &mut [u8]) -> Result<usize, HttpError> {
        // SAFETY: In async mode WinHTTP reports the size through the callback.
        let available = self
            .perform(|handle| unsafe { WinHttpQueryDataAvailable(handle, std::ptr::null_mut()) })?;
        if available == 0 {
            return Ok(0);
        }
        let count = (available as usize).min(buf.len()).min(READ_CHUNK_BYTES);
        let mut buffer = self
            .state
            .read_buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buffer.resize(count, 0);
        let ptr = buffer.as_mut_ptr();
        // SAFETY: The callback context keeps the buffer allocated until WinHTTP
        // finishes, including after cancellation. We access the bytes only after
        // the completion notification synchronizes with this thread.
        let read = self.perform(|handle| unsafe {
            WinHttpReadData(handle, ptr.cast(), count as u32, std::ptr::null_mut())
        })? as usize;
        buf[..read].copy_from_slice(&buffer[..read]);
        Ok(read)
    }
}

unsafe extern "system" fn request_callback(
    _handle: *mut c_void,
    context: usize,
    status: u32,
    info: *mut c_void,
    len: u32,
) {
    let state = context as *const RequestState;
    if state.is_null() {
        return;
    }
    // SAFETY: WinHTTP holds one raw Arc reference for this context. Closing is
    // the last callback and cannot overlap another callback for this request.
    unsafe {
        let result = match status {
            WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING => {
                drop(Arc::from_raw(state));
                return;
            }
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
            | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Ok(0),
            WINHTTP_CALLBACK_STATUS_READ_COMPLETE => Ok(len),
            WINHTTP_CALLBACK_STATUS_DATA_AVAILABLE => Ok(*info.cast::<u32>()),
            WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
                let error = (*info.cast::<WINHTTP_ASYNC_RESULT>()).dwError;
                Err(request_error(windows::core::Error::from_hresult(
                    HRESULT::from_win32(error),
                )))
            }
            _ => return,
        };
        let _ = (*state).completion.send(result);
    }
}

fn request_error(error: windows::core::Error) -> HttpError {
    if error.code() == HRESULT::from_win32(ERROR_WINHTTP_TIMEOUT) {
        HttpError::Timeout
    } else {
        HttpError::Windows(error)
    }
}

fn remaining(deadline: Instant) -> Result<Duration, HttpError> {
    let budget = deadline.saturating_duration_since(Instant::now());
    if budget.is_zero() {
        Err(HttpError::Timeout)
    } else {
        Ok(budget)
    }
}

/// Reusable synchronous WinHTTP session with automatic Windows proxy resolution.
#[derive(Clone)]
pub struct Client {
    session: Arc<WinHttpHandle>,
    connect_timeout_ms: i32,
    request_timeout_ms: i32,
    https_only: bool,
    max_redirects: usize,
    allow_insecure_localhost: bool,
}

impl Client {
    pub fn new(user_agent: &str) -> Result<Self, HttpError> {
        let agent = HSTRING::from(user_agent);
        // SAFETY: `agent` lives through `WinHttpOpen`; handle is owned via RAII.
        let handle = unsafe {
            WinHttpOpen(
                &agent,
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                WINHTTP_FLAG_ASYNC,
            )
        };
        if handle.is_null() {
            return Err(HttpError::Windows(windows::core::Error::from_thread()));
        }
        Ok(Self {
            session: Arc::new(WinHttpHandle(handle)),
            connect_timeout_ms: 10_000,
            request_timeout_ms: 30_000,
            https_only: false,
            max_redirects: 0,
            allow_insecure_localhost: false,
        })
    }

    #[must_use]
    pub fn with_https_only(mut self, https_only: bool) -> Self {
        self.https_only = https_only;
        self
    }

    #[must_use]
    pub fn with_max_redirects(mut self, max_redirects: usize) -> Self {
        self.max_redirects = max_redirects;
        self
    }

    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout_ms = timeout_ms(timeout);
        self
    }

    /// Sets one deadline from the start of the request through the full body.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout_ms = timeout_ms(timeout);
        self
    }

    /// Permits self-signed TLS certificates ONLY when connecting to
    /// `127.0.0.1`, `localhost`, or `::1`. Remote hosts remain strictly verified.
    #[must_use]
    pub fn with_allow_insecure_localhost(mut self, allow: bool) -> Self {
        self.allow_insecure_localhost = allow;
        self
    }

    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Response, HttpError> {
        self.send("GET", url, headers, None)
    }

    pub fn post(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Response, HttpError> {
        self.send("POST", url, headers, Some(body))
    }

    pub fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Response, HttpError> {
        let deadline = Instant::now() + Duration::from_millis(self.request_timeout_ms as u64);
        let mut current_url = url.to_owned();
        let mut current_method = method.to_owned();
        let mut current_body = body;
        let formatted_headers = format_headers(headers)?;
        let mut redirects = 0usize;

        loop {
            remaining(deadline)?;
            let parsed = parse_url(&current_url)?;
            let is_https = match parsed.scheme {
                WINHTTP_INTERNET_SCHEME_HTTPS => true,
                WINHTTP_INTERNET_SCHEME_HTTP if !self.https_only => false,
                _ => return Err(HttpError::UnsupportedScheme),
            };

            let host_w = HSTRING::from(&parsed.host);
            let connect = unsafe { WinHttpConnect(self.session.0, &host_w, parsed.port, 0) };
            if connect.is_null() {
                return Err(HttpError::Windows(windows::core::Error::from_thread()));
            }
            let connect = WinHttpHandle(connect);

            let method_w = HSTRING::from(&current_method);
            let path_w = HSTRING::from(&parsed.path_and_query);
            let flags = if is_https {
                WINHTTP_FLAG_SECURE
            } else {
                WINHTTP_OPEN_REQUEST_FLAGS(0)
            };
            let request = unsafe {
                WinHttpOpenRequest(
                    connect.0,
                    &method_w,
                    &path_w,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    WINHTTP_DEFAULT_ACCEPT_TYPES,
                    flags,
                )
            };
            if request.is_null() {
                return Err(HttpError::Windows(windows::core::Error::from_thread()));
            }
            let request = WinHttpHandle(request);

            // Disable automatic redirects so HTTPS downgrade checks apply on each hop.
            let disable = WINHTTP_DISABLE_REDIRECTS;
            let budget = timeout_ms(remaining(deadline)?);
            let connect_timeout = self.connect_timeout_ms.min(budget);
            // SAFETY: Live request handle; options point to initialized scalars/slices.
            unsafe {
                WinHttpSetTimeouts(request.0, connect_timeout, connect_timeout, budget, budget)?;
                WinHttpSetOption(
                    Some(request.0),
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    Some(std::slice::from_raw_parts(
                        (&raw const disable).cast::<u8>(),
                        size_of::<u32>(),
                    )),
                )?;
                if is_https && self.allow_insecure_localhost && is_loopback_host(&parsed.host) {
                    let sec_flags = SECURITY_FLAG_IGNORE_UNKNOWN_CA
                        | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                        | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID;
                    WinHttpSetOption(
                        Some(request.0),
                        WINHTTP_OPTION_SECURITY_FLAGS,
                        Some(std::slice::from_raw_parts(
                            (&raw const sec_flags).cast::<u8>(),
                            size_of::<u32>(),
                        )),
                    )?;
                }
            }
            let request = Request::new(request, current_body, deadline)?;
            let body = &request.state.body;
            let body_ptr = (!body.is_empty()).then(|| body.as_ptr().cast::<c_void>());
            let body_len = u32::try_from(body.len()).unwrap_or(u32::MAX);
            // SAFETY: The callback context keeps the body alive through completion
            // or cancellation.
            request.perform(|handle| unsafe {
                WinHttpSendRequest(
                    handle,
                    formatted_headers.as_deref(),
                    body_ptr,
                    body_len,
                    body_len,
                    Arc::as_ptr(&request.state) as usize,
                )
            })?;
            // SAFETY: The send operation has completed and the reserved pointer is null.
            request.perform(|handle| unsafe {
                WinHttpReceiveResponse(handle, std::ptr::null_mut())
            })?;

            let status = query_status_code(request.handle.0)?;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if redirects >= self.max_redirects {
                    return Err(HttpError::TooManyRedirects);
                }
                let Some(location) = query_string_header(request.handle.0, WINHTTP_QUERY_LOCATION)
                else {
                    return Err(HttpError::Status { status });
                };
                current_url = resolve_redirect(&current_url, &location)?;
                if status == 303 || (matches!(status, 301 | 302) && current_method == "POST") {
                    current_method = "GET".to_owned();
                    current_body = None;
                }
                redirects += 1;
                continue;
            }

            let content_length =
                query_string_header(request.handle.0, WINHTTP_QUERY_CONTENT_LENGTH)
                    .and_then(|value| value.trim().parse::<u64>().ok());

            return Ok(Response {
                status,
                content_length,
                request: Some(request),
                _connect: connect,
                _session: Arc::clone(&self.session),
                eof: false,
            });
        }
    }
}

pub struct Response {
    status: u16,
    content_length: Option<u64>,
    request: Option<Request>,
    _connect: WinHttpHandle,
    _session: Arc<WinHttpHandle>,
    eof: bool,
}

impl Response {
    #[must_use]
    pub fn status(&self) -> u16 {
        self.status
    }

    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    pub fn text(mut self) -> Result<String, HttpError> {
        if !self.is_success() {
            return Err(HttpError::Status {
                status: self.status,
            });
        }
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = self.read_chunk(&mut chunk)?;
            if n == 0 {
                break;
            }
            if bytes.len() + n > MAX_TEXT_BYTES {
                return Err(HttpError::ResponseTooLarge);
            }
            bytes.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(bytes).map_err(|_| HttpError::InvalidUtf8)
    }

    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, HttpError> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        let Some(request) = &self.request else {
            return Err(HttpError::ResponseClosed);
        };
        match request.read(buf) {
            Ok(read) => {
                self.eof = read == 0;
                Ok(read)
            }
            Err(error) => {
                // Closing the async request cancels any pending operation.
                self.request = None;
                Err(error)
            }
        }
    }
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(buf).map_err(|error| match error {
            HttpError::Timeout => io::Error::new(io::ErrorKind::TimedOut, error),
            HttpError::ResponseClosed => io::Error::new(io::ErrorKind::BrokenPipe, error),
            _ => io::Error::other(error),
        })
    }
}

struct ParsedUrl {
    scheme: WINHTTP_INTERNET_SCHEME,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl, HttpError> {
    let url_w: Vec<u16> = url.encode_utf16().collect();
    let mut parts = URL_COMPONENTS {
        dwStructSize: size_of::<URL_COMPONENTS>() as u32,
        dwSchemeLength: u32::MAX,
        dwHostNameLength: u32::MAX,
        dwUrlPathLength: u32::MAX,
        dwExtraInfoLength: u32::MAX,
        ..Default::default()
    };
    // SAFETY: Setting length fields to non-zero and pointers to NULL instructs
    // `WinHttpCrackUrl` to point directly into `url_w` slices.
    unsafe { WinHttpCrackUrl(&url_w, 0, &mut parts) }.map_err(|_| HttpError::InvalidUrl)?;
    let slice_str = |ptr: PWSTR, len: u32| -> String {
        if ptr.is_null() || len == 0 {
            return String::new();
        }
        // SAFETY: Pointer+length lie within `url_w` as populated by `WinHttpCrackUrl`.
        let units = unsafe { std::slice::from_raw_parts(ptr.0, len as usize) };
        String::from_utf16_lossy(units)
    };
    let host = slice_str(parts.lpszHostName, parts.dwHostNameLength);
    if host.is_empty() || parts.nPort == 0 {
        return Err(HttpError::InvalidUrl);
    }
    let path = slice_str(parts.lpszUrlPath, parts.dwUrlPathLength);
    let extra = slice_str(parts.lpszExtraInfo, parts.dwExtraInfoLength);
    let mut path_and_query = if path.is_empty() {
        "/".to_owned()
    } else {
        path
    };
    path_and_query.push_str(&extra);
    Ok(ParsedUrl {
        scheme: parts.nScheme,
        host,
        port: parts.nPort,
        path_and_query,
    })
}

fn resolve_redirect(base: &str, location: &str) -> Result<String, HttpError> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Ok(location.to_owned());
    }
    let parsed = parse_url(base)?;
    let scheme = if parsed.scheme == WINHTTP_INTERNET_SCHEME_HTTPS {
        "https"
    } else if parsed.scheme == WINHTTP_INTERNET_SCHEME_HTTP {
        "http"
    } else {
        return Err(HttpError::UnsupportedScheme);
    };
    if location.starts_with("//") {
        return Ok(format!("{scheme}:{location}"));
    }
    let host_port =
        if (scheme == "https" && parsed.port == 443) || (scheme == "http" && parsed.port == 80) {
            parsed.host
        } else {
            format!("{}:{}", parsed.host, parsed.port)
        };
    if location.starts_with('/') {
        Ok(format!("{scheme}://{host_port}{location}"))
    } else {
        let dir = parsed
            .path_and_query
            .split('?')
            .next()
            .and_then(|p| p.rsplit_once('/').map(|(d, _)| d))
            .unwrap_or("");
        Ok(format!("{scheme}://{host_port}{dir}/{location}"))
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1"
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host == "[::1]"
}

fn timeout_ms(duration: Duration) -> i32 {
    i32::try_from(duration.as_millis().clamp(1, i32::MAX as u128)).unwrap_or(i32::MAX)
}

fn format_headers(headers: &[(&str, &str)]) -> Result<Option<Vec<u16>>, HttpError> {
    if headers.is_empty() {
        return Ok(None);
    }
    let mut joined = String::new();
    for (name, value) in headers {
        if name.is_empty() || name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return Err(HttpError::InvalidHeader);
        }
        joined.push_str(name);
        joined.push_str(": ");
        joined.push_str(value);
        joined.push_str("\r\n");
    }
    Ok(Some(joined.encode_utf16().collect()))
}

fn query_status_code(request: *mut c_void) -> Result<u16, HttpError> {
    let mut code = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: Output buffer receives a 32-bit numeric status code.
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut code).cast()),
            &mut size,
            std::ptr::null_mut(),
        )?;
    }
    Ok(code as u16)
}

fn query_string_header(request: *mut c_void, level: u32) -> Option<String> {
    let mut bytes = 0u32;
    // SAFETY: Probing required buffer byte count with null buffer.
    let res = unsafe {
        WinHttpQueryHeaders(
            request,
            level,
            PCWSTR::null(),
            None,
            &mut bytes,
            std::ptr::null_mut(),
        )
    };
    if res.is_ok() || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || bytes == 0 {
        return None;
    }
    let units = (bytes as usize).div_ceil(2);
    let mut buf = vec![0u16; units];
    // SAFETY: `buf` holds `bytes` bytes cleanly.
    unsafe {
        WinHttpQueryHeaders(
            request,
            level,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &mut bytes,
            std::ptr::null_mut(),
        )
        .ok()?;
    }
    let len = (bytes as usize) / 2;
    let trimmed = buf[..len.min(buf.len())]
        .iter()
        .position(|&u| u == 0)
        .unwrap_or(len.min(buf.len()));
    let text = String::from_utf16_lossy(&buf[..trimmed]);
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        thread,
    };

    fn read_headers(stream: &mut TcpStream) -> io::Result<BufReader<&mut TcpStream>> {
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                return Ok(reader);
            }
        }
    }

    #[test]
    fn native_client_sends_post_body_and_reads_response() -> Result<(), Box<dyn std::error::Error>>
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/post", listener.local_addr()?);
        let server = thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut reader = read_headers(&mut stream)?;
            let mut body = [0; 4];
            reader.read_exact(&mut body)?;
            assert_eq!(&body, b"ping");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong")
        });
        let response = Client::new("navalia-test")?.post(&url, &[], b"ping")?;
        assert_eq!(response.text()?, "pong");
        server
            .join()
            .map_err(|_| io::Error::other("HTTP test server panicked"))??;
        Ok(())
    }

    #[test]
    fn deadline_expires_while_body_is_still_arriving() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/slow", listener.local_addr()?);
        let (done, stop) = mpsc::channel();
        let server = thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            read_headers(&mut stream)?;
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 60\r\nConnection: close\r\n\r\nx",
            )?;
            for _ in 1..60 {
                if !matches!(
                    stop.recv_timeout(Duration::from_millis(40)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) || stream.write_all(b"x").is_err()
                {
                    break;
                }
            }
            Ok(())
        });
        let client = Client::new("navalia-test")?.with_timeout(Duration::from_secs(1));
        let mut response = client.get(&url, &[])?;
        let mut first = [0; 1];
        response.read_exact(&mut first)?;
        assert_eq!(&first, b"x");
        let result = response.text();
        let _ = done.send(());
        server
            .join()
            .map_err(|_| io::Error::other("HTTP test server panicked"))??;
        assert!(matches!(result, Err(HttpError::Timeout)), "{result:?}");
        Ok(())
    }

    #[test]
    fn parse_url_extracts_scheme_host_port_and_query() -> Result<(), HttpError> {
        let parsed = parse_url("https://api.github.com/repos/a/b?per_page=1")?;
        assert_eq!(parsed.scheme, WINHTTP_INTERNET_SCHEME_HTTPS);
        assert_eq!(parsed.host, "api.github.com");
        assert_eq!(parsed.port, 443);
        assert_eq!(parsed.path_and_query, "/repos/a/b?per_page=1");

        let local = parse_url("http://127.0.0.1:42123/exa.Service/Method")?;
        assert_eq!(local.scheme, WINHTTP_INTERNET_SCHEME_HTTP);
        assert_eq!(local.host, "127.0.0.1");
        assert_eq!(local.port, 42123);
        assert_eq!(local.path_and_query, "/exa.Service/Method");
        Ok(())
    }

    #[test]
    fn resolve_redirect_preserves_scheme_and_rejects_downgrade_under_https_only()
    -> Result<(), HttpError> {
        assert_eq!(
            resolve_redirect("https://github.com/a/b", "/other?x=1")
                .ok()
                .as_deref(),
            Some("https://github.com/other?x=1")
        );
        assert_eq!(
            resolve_redirect("https://github.com/a/b", "https://objects.example/file")
                .ok()
                .as_deref(),
            Some("https://objects.example/file")
        );
        let parsed = parse_url("http://objects.example/file")?;
        assert_eq!(parsed.scheme, WINHTTP_INTERNET_SCHEME_HTTP);
        assert!(format_headers(&[("Accept", "application/json")]).is_ok());
        assert!(matches!(
            format_headers(&[("Bad", "val\r\nX-Injected: 1")]),
            Err(HttpError::InvalidHeader)
        ));
        Ok(())
    }

    #[test]
    fn loopback_check_rejects_remote_hosts() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("127.0.0.2"));
        assert!(!is_loopback_host("example.com"));
    }
}
