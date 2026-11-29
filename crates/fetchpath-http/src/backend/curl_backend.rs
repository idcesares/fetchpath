//! libcurl-backed implementation of [`HttpBackendSession`] (FP-152).

use super::{
    BackendError, BackendLaneHandler, BackendRequest, DetachedLane, HttpBackendSession,
    LaneCompletion,
};
use crate::{
    ConnectionPartition, TransferError, curl_error, http_only, http_version_for, request_headers,
};
use curl::easy::{Easy2, Handler, WriteError};
use curl::multi::{Easy2Handle, Multi};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

pub(crate) fn new_multi() -> Result<Multi, TransferError> {
    let mut multi = Multi::new();
    multi
        .pipelining(false, true)
        .map_err(|error| TransferError::Transport(error.to_string()))?;
    Ok(multi)
}

fn multi_error(error: curl::MultiError) -> TransferError {
    TransferError::Transport(error.to_string())
}

fn classify_curl_error(error: &curl::Error, status: Option<u32>) -> BackendError {
    if error.is_write_error() {
        return BackendError::WriteAborted;
    }
    if error.is_couldnt_resolve_host() {
        return BackendError::Dns(error.to_string());
    }
    if error.is_couldnt_resolve_proxy() {
        return BackendError::Proxy(error.to_string());
    }
    if error.is_ssl_connect_error() || error.is_peer_failed_verification() {
        return BackendError::Tls(error.to_string());
    }
    if error.is_couldnt_connect() {
        return BackendError::Connect(error.to_string());
    }
    if let Some(code) = status.filter(|code| *code >= 400) {
        return BackendError::HttpStatus {
            status: code,
            detail: format!("HTTP status {code}"),
        };
    }
    BackendError::Transport(error.to_string())
}

struct CurlBridge<H> {
    inner: Option<H>,
}

impl<H: BackendLaneHandler> Handler for CurlBridge<H> {
    fn header(&mut self, data: &[u8]) -> bool {
        self.inner.as_mut().is_none_or(|h| h.on_header(data))
    }

    fn progress(&mut self, _: f64, _: f64, _: f64, _: f64) -> bool {
        self.inner
            .as_mut()
            .is_none_or(BackendLaneHandler::on_progress)
    }

    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        Ok(self.inner.as_mut().map_or(0, |h| h.on_write(data)))
    }
}

pub(crate) struct CurlSession<H: BackendLaneHandler> {
    // Handles precede `multi` so they detach before `Multi` drops.
    handles: HashMap<usize, Easy2Handle<CurlBridge<H>>>,
    multi: Option<Multi>,
    pool: Option<Arc<ConnectionPartition>>,
    pool_tainted: bool,
}

impl<H: BackendLaneHandler> Drop for CurlSession<H> {
    fn drop(&mut self) {
        let Some(multi) = self.multi.take() else {
            return;
        };
        let mut all_detached = true;
        for (_, handle) in self.handles.drain() {
            match multi.remove2(handle) {
                Ok(easy) => drop(easy),
                Err(_) => all_detached = false,
            }
        }
        if all_detached
            && !self.pool_tainted
            && !std::thread::panicking()
            && let Some(pool) = self.pool.take()
        {
            pool.checkin(multi);
        }
    }
}

impl<H: BackendLaneHandler> CurlSession<H> {
    pub(crate) fn open(pool: Option<Arc<ConnectionPartition>>) -> Result<Self, TransferError> {
        let multi = match pool.as_ref() {
            Some(partition) => partition.checkout()?,
            None => new_multi()?,
        };
        Ok(Self {
            handles: HashMap::new(),
            multi: Some(multi),
            pool,
            pool_tainted: false,
        })
    }

    fn multi(&self) -> &Multi {
        self.multi
            .as_ref()
            .expect("curl multi handle lives until CurlSession::drop")
    }

    fn multi_mut(&mut self) -> &mut Multi {
        self.multi
            .as_mut()
            .expect("curl multi handle lives until CurlSession::drop")
    }
}

impl<H: BackendLaneHandler> HttpBackendSession<H> for CurlSession<H> {
    fn add_lane(
        &mut self,
        id: usize,
        request: BackendRequest,
        handler: H,
    ) -> Result<(), TransferError> {
        let mut easy = Easy2::new(CurlBridge {
            inner: Some(handler),
        });
        easy.url(request.url.as_str()).map_err(curl_error)?;
        http_only(easy.raw())?;
        easy.follow_location(false).map_err(curl_error)?;
        easy.fail_on_error(true).map_err(curl_error)?;
        easy.ssl_verify_peer(true).map_err(curl_error)?;
        easy.ssl_verify_host(true).map_err(curl_error)?;
        if let Some(ca_pem) = &request.tls_ca_pem {
            easy.ssl_cainfo_blob(ca_pem).map_err(curl_error)?;
            let mut ssl_opt = curl::easy::SslOpt::new();
            ssl_opt.revoke_best_effort(true);
            easy.ssl_options(&ssl_opt).map_err(curl_error)?;
        }
        easy.buffer_size(request.receive_buffer_bytes)
            .map_err(curl_error)?;
        easy.progress(true).map_err(curl_error)?;
        let ctx_stub = crate::RequestContext {
            http2_prior_knowledge: request.http2_prior_knowledge,
            ..crate::RequestContext::default()
        };
        easy.http_version(http_version_for(
            request.url.as_str(),
            &ctx_stub,
            &request.decision,
        ))
        .map_err(curl_error)?;
        easy.pipewait(request.pipewait).map_err(curl_error)?;
        if let Some(user_agent) = &request.user_agent {
            easy.useragent(user_agent).map_err(curl_error)?;
        }
        if let Some(proxy) = &request.proxy {
            easy.proxy(proxy).map_err(curl_error)?;
        }
        if !request.cookie_lines.is_empty()
            || request.referer.is_some()
            || !request.custom_headers.is_empty()
        {
            easy.cookie_file("").map_err(curl_error)?;
            for cookie in &request.cookie_lines {
                easy.cookie_list(cookie).map_err(curl_error)?;
            }
            if let Some(referer) = &request.referer {
                easy.referer(referer).map_err(curl_error)?;
            }
        } else {
            // Enable libcurl's in-memory cookie engine on the initial hop so
            // Set-Cookie on a redirect is captured and returned via cookies().
            easy.cookie_file("").map_err(curl_error)?;
        }
        if let Some(range) = &request.range {
            easy.range(range).map_err(curl_error)?;
        } else if request.allow_compression {
            easy.accept_encoding("").map_err(curl_error)?;
        }
        easy.http_headers(request_headers(
            request.if_range.as_deref(),
            request.allow_compression,
            &request.custom_headers,
        )?)
        .map_err(curl_error)?;
        if request.fresh_connect || self.pool_tainted {
            easy.fresh_connect(true).map_err(curl_error)?;
        }
        if request.forbid_reuse || self.pool_tainted {
            easy.forbid_reuse(true).map_err(curl_error)?;
        }
        let mut handle = self.multi().add2(easy).map_err(multi_error)?;
        handle.set_token(id).map_err(curl_error)?;
        self.handles.insert(id, handle);
        Ok(())
    }

    fn get_lane(&self, id: usize) -> Option<&H> {
        self.handles
            .get(&id)
            .and_then(|h| h.get_ref().inner.as_ref())
    }

    fn remove_lane(&mut self, id: usize) -> Result<DetachedLane<H>, TransferError> {
        let handle = self
            .handles
            .remove(&id)
            .ok_or_else(|| TransferError::Transport("unknown lane handle".into()))?;
        let mut easy = self.multi().remove2(handle).map_err(multi_error)?;
        let connections_opened = easy.num_connects().unwrap_or(0) as u32;
        let status_code = easy.response_code().ok().filter(|code| *code > 0);
        let response_cookies = easy
            .cookies()
            .map_err(curl_error)?
            .iter()
            .filter_map(|line| std::str::from_utf8(line).ok().map(str::to_owned))
            .collect();
        let handler = easy
            .get_mut()
            .inner
            .take()
            .ok_or_else(|| TransferError::Transport("lane handler already detached".into()))?;
        Ok(DetachedLane {
            handler,
            connections_opened,
            status_code,
            response_cookies,
            fallback_reason: None,
        })
    }

    fn perform(&mut self) -> Result<Vec<LaneCompletion>, TransferError> {
        self.multi().perform().map_err(multi_error)?;
        let mut raw = Vec::new();
        self.multi().messages(|message| {
            if let (Some(result), Ok(token)) = (message.result(), message.token()) {
                raw.push((token, result));
            }
        });
        let done = raw
            .into_iter()
            .map(|(id, result)| {
                let mapped = result.map_err(|error| {
                    let status = self
                        .handles
                        .get(&id)
                        .and_then(|h| h.get_ref().inner_status_hint());
                    classify_curl_error(&error, status)
                });
                LaneCompletion { id, result: mapped }
            })
            .collect();
        Ok(done)
    }

    fn wait(&mut self, timeout: Duration) -> Result<(), TransferError> {
        let waited = std::time::Instant::now();
        self.multi().wait(&mut [], timeout).map_err(multi_error)?;
        if let Some(rest) = timeout.checked_sub(waited.elapsed())
            && self.handles.is_empty()
        {
            std::thread::sleep(rest);
        }
        Ok(())
    }

    fn set_multiplexing(&mut self, enabled: bool) -> Result<(), TransferError> {
        self.multi_mut()
            .pipelining(false, enabled)
            .map_err(multi_error)
    }

    fn reset_pool(&mut self) -> Result<(), TransferError> {
        // Detach any remaining handles before recreating Multi.
        if let Some(multi) = self.multi.take() {
            for (_, handle) in self.handles.drain() {
                let _ = multi.remove2(handle);
            }
        }
        self.multi = Some(new_multi()?);
        Ok(())
    }

    fn taint_pool(&mut self) {
        self.pool_tainted = true;
    }
}

trait StatusHint {
    fn inner_status_hint(&self) -> Option<u32> {
        None
    }
}

impl<H> StatusHint for CurlBridge<H> {}
