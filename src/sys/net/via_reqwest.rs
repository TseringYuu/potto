//! Transport of `potto dev` and `potto verify`.

use super::{FetchRequest, Response};
use crate::sys::SysError;
use std::error::Error;
use std::time::Duration;

pub(super) struct Body(reqwest::Response);

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, SysError> {
        let chunk = self.0.chunk().await.map_err(net_error)?;
        Ok(chunk.map(|bytes| bytes.to_vec()))
    }
}

pub(super) async fn send(req: &FetchRequest, within: Duration) -> Result<Response, SysError> {
    let mut client = reqwest::Client::builder()
        .timeout(within)
        .redirect(reqwest::redirect::Policy::none());
    if req.is_loopback() {
        client = client.no_proxy();
    }
    let mut outgoing = client
        .build()
        .map_err(net_error)?
        .request(req.method.clone(), req.url.clone())
        .headers(req.headers.clone());
    if let Some(body) = &req.body {
        if body.is_empty() {
            // reqwest treats an empty body like none and would not announce it.
            outgoing = outgoing.header(http::header::CONTENT_LENGTH, 0);
        }
        outgoing = outgoing.body(body.clone());
    }
    let resp = outgoing.send().await.map_err(net_error)?;
    Ok(Response {
        status: resp.status().as_u16(),
        headers: resp.headers().clone(),
        body: Body(resp),
    })
}

/// Nothing outlives the process: the sockets belong to it.
pub(super) fn shut_down() {}

/// reqwest only says "error sending request"; why is in the chain of causes.
fn net_error(err: reqwest::Error) -> SysError {
    let mut message = err.to_string();
    let mut cause = err.source();
    while let Some(inner) = cause {
        message = format!("{message}: {inner}");
        cause = inner.source();
    }
    ("NET_ERROR", message)
}
