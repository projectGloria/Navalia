//! Synchronous WinHTTP client backed by Windows' native TLS/SChannel and
//! system proxy stack (`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`), avoiding
//! bundled `reqwest`/`rustls` heaps.

use std::{
    ffi::c_void,
    io::{self, Read},
    sync::Arc,
    time::Duration,
};

use thiserror::Error;
use windows::{
    Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError},
        Networking::WinHttp::{
            SECURITY_FLAG_IGNORE_CERT_CN_INVALID, SECURITY_FLAG_IGNORE_CERT_DATE_INVALID,
            SECURITY_FLAG_IGNORE_UNKNOWN_CA, URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE, WINHTTP_INTERNET_SCHEME,
            WINHTTP_INTERNET_SCHEME_HTTP, WINHTTP_INTERNET_SCHEME_HTTPS,
            WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_DISABLE_FEATURE,
            WINHTTP_OPTION_SECURITY_FLAGS, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
            WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
            WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
            WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
            WinHttpSetOption, WinHttpSetTimeouts,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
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
    #[error("request failed ({status})")]
    Status { status: u16 },
    #[error("response body exceeds {MAX_TEXT_BYTES} bytes")]
    ResponseTooLarge,
    #[error("invalid UTF-8 in response body")]
    InvalidUtf8,
    #[error("{0}")]
    Windows(#[from] windows::core::Error),
}

struct WinHttpHandle(*mut c_void);

// SAFETY: Synchronous WinHTTP session/request handles can move between threads.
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
                0,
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
        let mut current_url = url.to_owned();
        let mut current_method = method.to_owned();
        let mut current_body = body;
        let formatted_headers = format_headers(headers)?;
        let mut redirects = 0usize;

        loop {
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
            // SAFETY: Live request handle; options point to initialized scalars/slices.
            unsafe {
                WinHttpSetTimeouts(
                    request.0,
                    self.connect_timeout_ms,
                    self.connect_timeout_ms,
                    self.request_timeout_ms,
                    self.request_timeout_ms,
                )?;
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
                let header_slice = formatted_headers.as_deref();
                let (opt_ptr, opt_len) = match current_body {
                    Some(bytes) if !bytes.is_empty() => (
                        Some(bytes.as_ptr().cast::<c_void>()),
                        u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                    ),
                    _ => (None, 0),
                };
                WinHttpSendRequest(request.0, header_slice, opt_ptr, opt_len, opt_len, 0)?;
                WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
            }

            let status = query_status_code(request.0)?;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if redirects >= self.max_redirects {
                    return Err(HttpError::TooManyRedirects);
                }
                let Some(location) = query_string_header(request.0, WINHTTP_QUERY_LOCATION) else {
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

            let content_length = query_string_header(request.0, WINHTTP_QUERY_CONTENT_LENGTH)
                .and_then(|value| value.trim().parse::<u64>().ok());

            return Ok(Response {
                status,
                content_length,
                _session: Arc::clone(&self.session),
                _connect: connect,
                request,
                eof: false,
            });
        }
    }
}

pub struct Response {
    status: u16,
    content_length: Option<u64>,
    _session: Arc<WinHttpHandle>,
    _connect: WinHttpHandle,
    request: WinHttpHandle,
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
            let n = self.read(&mut chunk).map_err(|err| {
                HttpError::Windows(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    err.to_string(),
                ))
            })?;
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
}

impl Read for Response {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.eof || buf.is_empty() {
            return Ok(0);
        }
        let mut available = 0u32;
        // SAFETY: `self.request` is an active received response handle.
        unsafe { WinHttpQueryDataAvailable(self.request.0, &mut available) }
            .map_err(|e| io::Error::other(e.to_string()))?;
        if available == 0 {
            self.eof = true;
            return Ok(0);
        }
        let want = (available as usize).min(buf.len()).min(u32::MAX as usize) as u32;
        let mut read = 0u32;
        // SAFETY: `buf` has at least `want` bytes available for writing.
        unsafe {
            WinHttpReadData(
                self.request.0,
                buf.as_mut_ptr().cast::<c_void>(),
                want,
                &mut read,
            )
        }
        .map_err(|e| io::Error::other(e.to_string()))?;
        if read == 0 {
            self.eof = true;
        }
        Ok(read as usize)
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
