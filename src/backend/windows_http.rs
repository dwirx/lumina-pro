//! Bounded synchronous HTTPS requests for workers on Windows.

use std::ffi::c_void;
use std::fmt;
use std::ptr::{null, null_mut, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, Error, HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

use super::tools::APP_VERSION;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Http(u16),
    Timeout,
    InvalidResponse,
    Incomplete,
    Timing,
    Windows(u32),
    Cancelled,
}

impl Failure {
    fn from_windows(error: Error) -> Self {
        let code = error.code().0 as u32;
        let code = if code >> 16 == 0x8007 {
            code & 0xffff
        } else {
            code
        };
        match code {
            ERROR_WINHTTP_TIMEOUT => Self::Timeout,
            _ => Self::Windows(code),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Http(status) => write!(f, "HTTP {status}"),
            Self::Timeout => f.write_str("Request timed out"),
            Self::InvalidResponse => f.write_str("Unexpected server response"),
            Self::Incomplete => f.write_str("Transfer ended early"),
            Self::Timing => f.write_str("Timing sample unavailable"),
            Self::Cancelled => f.write_str("Cancelled"),
            Self::Windows(code) => {
                let description = match code {
                    ERROR_WINHTTP_NAME_NOT_RESOLVED => "DNS lookup failed",
                    ERROR_WINHTTP_CANNOT_CONNECT | ERROR_WINHTTP_CONNECTION_ERROR => {
                        "Connection failed"
                    }
                    ERROR_WINHTTP_SECURE_FAILURE
                    | ERROR_WINHTTP_SECURE_INVALID_CA
                    | ERROR_WINHTTP_SECURE_INVALID_CERT
                    | ERROR_WINHTTP_SECURE_FAILURE_PROXY => "TLS or certificate error",
                    ERROR_WINHTTP_LOGIN_FAILURE => "Proxy or server authentication failed",
                    _ => "Windows HTTP request failed",
                };
                write!(f, "{description} ({code})")
            }
        }
    }
}

struct Handle(NonNull<c_void>);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, Failure> {
        NonNull::new(raw)
            .map(Self)
            .ok_or_else(|| Failure::from_windows(Error::from_win32()))
    }

    fn raw(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    fn option(&self, option: u32, value: u32) -> Result<(), Failure> {
        // SAFETY: `self.raw()` is a live WinHTTP handle and `value` bytes stay valid for the call.
        unsafe { WinHttpSetOption(Some(self.raw()), option, Some(&value.to_ne_bytes())) }
            .map_err(Failure::from_windows)
    }

    fn header_number(&self, header: u32) -> Result<Option<u32>, Failure> {
        let mut result = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: `self.raw()` is a live request handle and `result`/`size` are valid out-pointers.
        let query = unsafe {
            WinHttpQueryHeaders(
                self.raw(),
                header | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut result as *mut u32).cast()),
                &mut size,
                null_mut(),
            )
        };
        match query {
            Ok(()) => Ok(Some(result)),
            Err(error)
                if Failure::from_windows(error.clone())
                    == Failure::Windows(ERROR_WINHTTP_HEADER_NOT_FOUND) =>
            {
                Ok(None)
            }
            Err(error) => Err(Failure::from_windows(error)),
        }
    }

    fn content_type(&self) -> Result<Option<String>, Failure> {
        let mut buf = [0u16; 256];
        let mut size = std::mem::size_of_val(&buf) as u32;
        // SAFETY: `buf` is a writable stack buffer whose byte capacity is passed in `size`.
        let query = unsafe {
            WinHttpQueryHeaders(
                self.raw(),
                WINHTTP_QUERY_CONTENT_TYPE,
                PCWSTR::null(),
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                null_mut(),
            )
        };
        match query {
            Ok(()) => {
                let units = (size as usize / 2).min(buf.len());
                let value = String::from_utf16_lossy(&buf[..units]);
                Ok(Some(value.trim_end_matches('\0').to_owned()))
            }
            Err(error)
                if Failure::from_windows(error.clone())
                    == Failure::Windows(ERROR_WINHTTP_HEADER_NOT_FOUND) =>
            {
                Ok(None)
            }
            Err(error) => Err(Failure::from_windows(error)),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an exclusively owned WinHTTP handle closed exactly once on drop.
        let _ = unsafe { WinHttpCloseHandle(self.raw()) };
    }
}

pub struct Client(Handle);

pub struct Request<'a> {
    pub host: &'a str,
    pub path: &'a str,
    pub upload: Option<&'a [u8]>,
    pub limit: usize,
    pub collect: bool,
    pub timeout: Duration,
}

#[derive(Debug)]
pub struct Response {
    pub bytes: usize,
    pub body: Vec<u8>,
    pub content_type: Option<String>,
    pub headers_at: Duration,
    pub total: Duration,
    pub timed_out: bool,
}

impl Client {
    pub fn new() -> Result<Self, Failure> {
        Self::with_proxy(WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY)
    }

    pub(super) fn new_no_proxy() -> Result<Self, Failure> {
        Self::with_proxy(WINHTTP_ACCESS_TYPE_NO_PROXY)
    }

    fn with_proxy(proxy: WINHTTP_ACCESS_TYPE) -> Result<Self, Failure> {
        let agent = HSTRING::from(format!("LuminaPro/{APP_VERSION}"));
        // SAFETY: `agent` is a valid NUL-terminated UTF-16 `HSTRING`; null proxy strings are permitted.
        let session = Handle::new(unsafe {
            WinHttpOpen(
                &agent,
                proxy,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        })?;
        Ok(Self(session))
    }

    pub fn request(&self, request: Request<'_>, cancel: &AtomicBool) -> Result<Response, Failure> {
        let verb = if request.upload.is_some() {
            w!("POST")
        } else {
            w!("GET")
        };
        self.send(request, cancel, verb, None)
    }

    pub(super) fn ollama_request(delete: Option<&[u8]>) -> Result<Vec<u8>, Failure> {
        let client = Self::with_proxy(WINHTTP_ACCESS_TYPE_NO_PROXY)?;
        let is_delete = delete.is_some();
        let response = client.send(
            Request {
                host: "127.0.0.1",
                path: if is_delete { "/api/delete" } else { "/api/tags" },
                upload: delete,
                limit: 4 * 1024 * 1024,
                collect: true,
                timeout: Duration::from_secs(5),
            },
            &AtomicBool::new(false),
            if is_delete { w!("DELETE") } else { w!("GET") },
            Some(11434),
        )?;
        if response.timed_out {
            return Err(Failure::Timeout);
        }
        Ok(response.body)
    }

    #[cfg(test)]
    pub(super) fn shelly_status(host: &str, port: u16) -> Result<Vec<u8>, Failure> {
        let client = Self::new_no_proxy()?;
        client.shelly_status_with(host, port)
    }

    pub(super) fn shelly_status_with(&self, host: &str, port: u16) -> Result<Vec<u8>, Failure> {
        let response = self.send(
            Request {
                host,
                path: "/rpc/Switch.GetStatus?id=0",
                upload: None,
                limit: 8192,
                collect: true,
                timeout: Duration::from_millis(850),
            },
            &AtomicBool::new(false),
            w!("GET"),
            Some(port),
        )?;
        if response.timed_out {
            return Err(Failure::Timeout);
        }
        Ok(response.body)
    }

    pub(super) fn github_api_get(path: &str, timeout: Duration) -> Result<Vec<u8>, Failure> {
        let client = Self::new()?;
        let response = client.send_with_extra_headers(
            Request {
                host: "api.github.com",
                path,
                upload: None,
                limit: 512 * 1024,
                collect: true,
                timeout,
            },
            &AtomicBool::new(false),
            w!("GET"),
            None,
            Some("Accept: application/vnd.github+json\r\n"),
        )?;
        if response.timed_out {
            return Err(Failure::Timeout);
        }
        Ok(response.body)
    }

    fn send(
        &self,
        request: Request<'_>,
        cancel: &AtomicBool,
        verb: PCWSTR,
        local_port: Option<u16>,
    ) -> Result<Response, Failure> {
        self.send_with_extra_headers(request, cancel, verb, local_port, None)
    }

    fn send_with_extra_headers(
        &self,
        request: Request<'_>,
        cancel: &AtomicBool,
        verb: PCWSTR,
        local_port: Option<u16>,
        extra_headers: Option<&str>,
    ) -> Result<Response, Failure> {
        check_cancel(cancel)?;
        let host = HSTRING::from(request.host);
        let local = local_port.is_some();
        let port = local_port.unwrap_or(443);
        // SAFETY: `self.0` is a valid WinHTTP session handle and `host` is a valid `HSTRING`.
        let connection = Handle::new(unsafe { WinHttpConnect(self.0.raw(), &host, port, 0) })?;
        let path = HSTRING::from(request.path);
        let flags = if local { WINHTTP_FLAG_REFRESH } else { WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH };
        // SAFETY: `connection` is a live connect handle; `verb` and `path` are valid UTF-16 strings.
        let handle = Handle::new(unsafe {
            WinHttpOpenRequest(
                connection.raw(),
                verb,
                &path,
                PCWSTR::null(),
                PCWSTR::null(),
                null(),
                flags,
            )
        })?;
        let disabled = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS
            | if local { WINHTTP_DISABLE_AUTHENTICATION } else { 0 };
        handle.option(
            WINHTTP_OPTION_DISABLE_FEATURE,
            disabled,
        )?;
        let (resolve, connect, send, receive) = winhttp_timeouts_ms(request.timeout, local);
        // SAFETY: `handle` is a live WinHTTP request handle.
        unsafe { WinHttpSetTimeouts(handle.raw(), resolve, connect, send, receive) }
            .map_err(Failure::from_windows)?;
        handle.option(WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT, send as u32)?;

        let mut header_text = String::from(if local && request.upload.is_some() {
            "Cache-Control: no-cache, no-store\r\nContent-Type: application/json\r\n"
        } else if request.upload.is_some() {
            "Cache-Control: no-cache, no-store\r\nContent-Type: application/octet-stream\r\n"
        } else {
            "Cache-Control: no-cache, no-store\r\n"
        });
        if let Some(extra) = extra_headers {
            header_text.push_str(extra);
        }
        let headers: Vec<u16> = header_text.encode_utf16().collect();
        let upload = request.upload.unwrap_or_default();
        let sent = u32::try_from(upload.len()).map_err(|_| Failure::InvalidResponse)?;
        let pointer = (!upload.is_empty()).then(|| upload.as_ptr().cast());
        let start = Instant::now();
        // SAFETY: `handle` is live and both `headers` and `upload` (length `sent`) stay alive for the call.
        unsafe { WinHttpSendRequest(handle.raw(), Some(&headers), pointer, sent, sent, 0) }
            .map_err(|error| cancel_or(cancel, Failure::from_windows(error)))?;
        check_cancel(cancel)?;
        if start.elapsed() >= request.timeout {
            return Err(Failure::Timeout);
        }
        // SAFETY: `handle` is live and `WinHttpSendRequest` succeeded; reserved pointer must be null.
        unsafe { WinHttpReceiveResponse(handle.raw(), null_mut()) }
            .map_err(|error| cancel_or(cancel, Failure::from_windows(error)))?;
        let headers_at = start.elapsed();
        check_cancel(cancel)?;

        let status = handle
            .header_number(WINHTTP_QUERY_STATUS_CODE)?
            .ok_or(Failure::InvalidResponse)?;
        if !(200..300).contains(&status) {
            return Err(Failure::Http(status as u16));
        }
        let content_length = handle
            .header_number(WINHTTP_QUERY_CONTENT_LENGTH)?
            .map(|bytes| bytes as usize);
        if content_length.is_some_and(|length| length > request.limit) {
            return Err(Failure::InvalidResponse);
        }
        let content_type = handle.content_type()?;
        let initial_cap = if request.collect {
            content_length.map_or(0, |len| len.min(request.limit).min(64 * 1024))
        } else {
            0
        };
        let mut body = Vec::with_capacity(initial_cap);
        let mut bytes = 0usize;
        let mut buf = [0u8; 16 * 1024];
        let timed_out = loop {
            check_cancel(cancel)?;
            if start.elapsed() >= request.timeout {
                break true;
            }
            let size = buf
                .len()
                .min(request.limit.saturating_sub(bytes).saturating_add(1));
            let mut count = 0;
            // SAFETY: `size <= buf.len()` so `buf` has sufficient writable capacity for `WinHttpReadData`.
            let read = unsafe {
                WinHttpReadData(
                    handle.raw(),
                    buf.as_mut_ptr().cast(),
                    size as u32,
                    &mut count,
                )
            };
            check_cancel(cancel)?;
            if let Err(error) = read {
                match Failure::from_windows(error) {
                    Failure::Timeout => break true,
                    error => return Err(error),
                }
            }
            if count == 0 {
                break false;
            }
            bytes += count as usize;
            if bytes > request.limit {
                return Err(Failure::InvalidResponse);
            }
            if request.collect {
                body.extend_from_slice(&buf[..count as usize]);
            }
        };

        if !timed_out && content_length.is_some_and(|length| length != bytes) {
            return Err(Failure::Incomplete);
        }
        Ok(Response {
            bytes,
            body,
            content_type,
            headers_at,
            total: start.elapsed(),
            timed_out,
        })
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), Failure> {
    if cancel.load(Ordering::Relaxed) {
        Err(Failure::Cancelled)
    } else {
        Ok(())
    }
}

fn cancel_or(cancel: &AtomicBool, error: Failure) -> Failure {
    check_cancel(cancel).err().unwrap_or(error)
}

/// Computes `(resolve_ms, connect_ms, send_ms, receive_ms)` for `WinHttpSetTimeouts`,
/// clamping every value to at least `1` ms so WinHTTP never interprets `0` as infinite.
fn winhttp_timeouts_ms(timeout: Duration, local: bool) -> (i32, i32, i32, i32) {
    let total = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    let resolve = if local { total.min(3000) } else { 3000 };
    let connect = if local { total.min(4000) } else { 4000 };
    let receive = if local { total.min(3500) } else { 3500 };
    (resolve, connect, total, receive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winhttp_timeouts_never_pass_zero_and_bound_local_resolve() {
        assert_eq!(winhttp_timeouts_ms(Duration::ZERO, true), (1, 1, 1, 1));
        assert_eq!(
            winhttp_timeouts_ms(Duration::from_millis(850), true),
            (850, 850, 850, 850)
        );
        assert_eq!(
            winhttp_timeouts_ms(Duration::from_secs(12), false),
            (3000, 4000, 12_000, 3500)
        );
    }
}
