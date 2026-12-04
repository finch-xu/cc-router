use axum::http::StatusCode;
use bytes::Bytes;
use futures::stream::BoxStream;
use reqwest::header::HeaderMap as ReqHeaderMap;
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("{}", describe_error(.0))]
    Reqwest(#[from] reqwest::Error),
}

pub enum UpstreamResponse {
    NonStreaming {
        status: StatusCode,
        headers: ReqHeaderMap,
        body: Value,
        /// 原始响应文本。仅在非 2xx 时填充, 用于错误路径诊断展示;
        /// 成功路径不保留, 避免每个响应多 hold 一份 KB 级 String。
        body_text: Option<String>,
    },
    Streaming {
        status: StatusCode,
        headers: ReqHeaderMap,
        stream: BoxStream<'static, Result<Bytes, reqwest::Error>>,
    },
}

impl UpstreamResponse {
    /// Response headers of either variant (request-log capture).
    pub fn headers(&self) -> &ReqHeaderMap {
        match self {
            Self::NonStreaming { headers, .. } | Self::Streaming { headers, .. } => headers,
        }
    }
}

/// User-Agent reqwest adds to every upstream request that does not set one
/// (Codex / Kiro set their own). Shown in the request log's outbound table.
pub const DEFAULT_USER_AGENT: &str = concat!("cc-router/", env!("CARGO_PKG_VERSION"));

/// Observability only: reqwest/tower-http inserts this at send time when no
/// Accept-Encoding is set (including requests with Range in reqwest 0.13.5).
/// Do not set it on requests ourselves: let reqwest negotiate supported codecs.
/// The compression socket tests compare logs/preview with the actual wire header
/// so a dependency upgrade cannot silently make this value stale.
pub const DEFAULT_ACCEPT_ENCODING: &str = "zstd,gzip,deflate,br";

/// Idle limit of the production upstream client (see [`build_client`]).
pub const UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// The production upstream client.
///
/// `idle` is a read timeout, not a total one: it covers waiting for the response head and
/// every body read, and resets whenever bytes arrive. A total timeout cut long but healthy
/// streams at a fixed wall-clock cliff (issue #59); every request that fit in a total of
/// `idle` still fits here, so this only ever loosens. Streams the client abandons are not
/// leaked: every stream loop stops reading upstream once `client_tx.send` fails.
pub fn build_client(idle: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(idle)
        .user_agent(DEFAULT_USER_AGENT)
        // Request-log network timing (proxy/net_timing.rs): same system resolver as reqwest's
        // default, plus a timer around connect. Neither changes what goes over the wire.
        .dns_resolver(std::sync::Arc::new(crate::proxy::net_timing::TimedResolver))
        .connector_layer(crate::proxy::net_timing::TimedConnectLayer)
        .build()
}

/// User-facing text for an upstream network error. reqwest's own Display for a body read
/// timeout is the opaque "error decoding response body". No number in the text: the probe
/// client (30s total) reaches the same call sites.
pub fn describe_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return if e.is_connect() { "连接上游超时".into() } else { "等待上游数据超时, 连接已断开".into() };
    }
    e.to_string()
}

pub async fn send(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    headers: ReqHeaderMap,
    is_streaming: bool,
) -> Result<UpstreamResponse, UpstreamError> {
    send_inner(client, url, body, headers, is_streaming).await.0
}

/// [`send`] plus the attempt's network timing (DNS / connect / response head) for the
/// request log. Every send point that writes a log row uses this and puts the timing into
/// its `UpstreamHeaderCapture::net`.
pub async fn send_timed(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    headers: ReqHeaderMap,
    is_streaming: bool,
) -> (Result<UpstreamResponse, UpstreamError>, crate::proxy::net_timing::NetTiming) {
    crate::proxy::net_timing::measure(
        url,
        is_streaming,
        send_inner(client, url, body, headers, is_streaming),
    )
    .await
}

/// [`send_timed`] + 调试落盘: 出站请求体与上游响应体 (流式 = 原始字节流, 被消费完或丢弃时落盘;
/// 非流式 = 原始文本) 各落一份。`dump` 为 None 时与 [`send_timed`] 完全相同。
pub async fn send_timed_dumped(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    headers: ReqHeaderMap,
    is_streaming: bool,
    dump: Option<&crate::observability::body_dump::DumpTarget>,
) -> (Result<UpstreamResponse, UpstreamError>, crate::proxy::net_timing::NetTiming) {
    use crate::observability::body_dump::BodyDumpKind;
    let Some(dump) = dump else {
        return send_timed(client, url, body, headers, is_streaming).await;
    };
    dump.send(BodyDumpKind::UpstreamRequest, body.clone());
    let (result, net) = crate::proxy::net_timing::measure(
        url,
        is_streaming,
        send_inner_keep_text(client, url, body, headers, is_streaming, true),
    )
    .await;
    let result = result.map(|resp| match resp {
        UpstreamResponse::Streaming { status, headers, stream } => UpstreamResponse::Streaming {
            status,
            headers,
            stream: Box::pin(dump.tee(stream)),
        },
        UpstreamResponse::NonStreaming { status, headers, body, body_text } => {
            dump.send(BodyDumpKind::UpstreamResponse, body_text.clone().unwrap_or_default().into_bytes());
            // 保持 body_text 只在非 2xx 时填充的约定
            let body_text = if status.is_success() { None } else { body_text };
            UpstreamResponse::NonStreaming { status, headers, body, body_text }
        }
    });
    (result, net)
}

async fn send_inner(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    headers: ReqHeaderMap,
    is_streaming: bool,
) -> (Result<UpstreamResponse, UpstreamError>, crate::proxy::net_timing::ResponseConn) {
    send_inner_keep_text(client, url, body, headers, is_streaming, false).await
}

async fn send_inner_keep_text(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
    headers: ReqHeaderMap,
    is_streaming: bool,
    keep_text: bool,
) -> (Result<UpstreamResponse, UpstreamError>, crate::proxy::net_timing::ResponseConn) {
    let resp = match client.post(url).headers(headers).body(body).send().await {
        Ok(r) => r,
        Err(e) => return (Err(e.into()), Default::default()),
    };
    let conn = crate::proxy::net_timing::response_conn(&resp, std::time::Instant::now());
    (read_response(resp, is_streaming, keep_text).await, conn)
}

/// `keep_text`: 成功响应也保留原始文本 (调试落盘用, 由 [`send_timed_dumped`] 取走后再清掉)。
async fn read_response(
    resp: reqwest::Response,
    is_streaming: bool,
    keep_text: bool,
) -> Result<UpstreamResponse, UpstreamError> {

    let status = StatusCode::from_u16(resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let resp_headers = resp.headers().clone();

    if is_streaming && status.is_success() {
        Ok(UpstreamResponse::Streaming {
            status,
            headers: resp_headers,
            stream: Box::pin(resp.bytes_stream()),
        })
    } else {
        // 非流式：完整读取
        let text = resp.text().await?;
        let body = serde_json::from_str::<Value>(&text)
            .unwrap_or_else(|_| serde_json::json!({ "raw": text.clone() }));
        let body_text = if status.is_success() && !keep_text { None } else { Some(text) };
        Ok(UpstreamResponse::NonStreaming {
            status,
            headers: resp_headers,
            body,
            body_text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// One-shot HTTP/1.1 server: reads the request head, then runs `respond` on the socket.
    async fn serve_once<F, Fut>(respond: F) -> String
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            respond(sock).await;
        });
        format!("http://{addr}/v1/messages")
    }

    const SSE_HEAD: &[u8] =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";

    async fn write_chunk(sock: &mut tokio::net::TcpStream, data: &[u8]) {
        sock.write_all(format!("{:x}\r\n", data.len()).as_bytes()).await.unwrap();
        sock.write_all(data).await.unwrap();
        sock.write_all(b"\r\n").await.unwrap();
    }

    /// issue #59: a stream that keeps producing data must outlive the idle limit —
    /// only silence ends it, not total duration.
    #[tokio::test]
    async fn dumped_send_writes_request_and_raw_success_body() {
        use crate::observability::body_dump::{BodyDumpEntry, BodyDumpKind, DumpTarget};
        let url = serve_once(|mut sock| async move {
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"ok\":true}").await.unwrap();
        })
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<BodyDumpEntry>(8);
        let target = DumpTarget::new(tx, uuid::Uuid::new_v4());
        let client = build_client(Duration::from_secs(5)).unwrap();
        let (resp, _) = send_timed_dumped(&client, &url, b"{\"q\":1}".to_vec(), ReqHeaderMap::new(), false, Some(&target)).await;
        let UpstreamResponse::NonStreaming { body_text, body, .. } = resp.unwrap() else { panic!("expected non-streaming") };
        assert_eq!(body_text, None, "success keeps the body_text-only-on-error contract");
        assert_eq!(body["ok"], true);
        let req = rx.try_recv().unwrap();
        assert_eq!((req.kind, req.body.as_slice()), (BodyDumpKind::UpstreamRequest, &b"{\"q\":1}"[..]));
        let rsp = rx.try_recv().unwrap();
        assert_eq!((rsp.kind, rsp.body.as_slice()), (BodyDumpKind::UpstreamResponse, &b"{\"ok\":true}"[..]));
    }

    #[tokio::test]
    async fn steady_stream_outlives_the_idle_limit() {
        let url = serve_once(|mut sock| async move {
            sock.write_all(SSE_HEAD).await.unwrap();
            for _ in 0..8 {
                write_chunk(&mut sock, b"data: {}\n\n").await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            sock.write_all(b"0\r\n\r\n").await.unwrap();
        })
        .await;
        let client = build_client(Duration::from_millis(250)).unwrap();
        let resp = send(&client, &url, b"{}".to_vec(), ReqHeaderMap::new(), true).await.unwrap();
        let UpstreamResponse::Streaming { mut stream, .. } = resp else { panic!("expected streaming") };
        let mut chunks = 0;
        while let Some(c) = stream.next().await {
            c.expect("a stream with steady data must not time out");
            chunks += 1;
        }
        assert!(chunks > 0);
    }

    /// Silence mid-stream ends the stream with a timeout whose message says so
    /// (reqwest's own Display is the opaque "error decoding response body").
    #[tokio::test]
    async fn silent_stream_times_out_with_a_readable_message() {
        let url = serve_once(|mut sock| async move {
            sock.write_all(SSE_HEAD).await.unwrap();
            write_chunk(&mut sock, b"data: {}\n\n").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        })
        .await;
        let client = build_client(Duration::from_millis(200)).unwrap();
        let resp = send(&client, &url, b"{}".to_vec(), ReqHeaderMap::new(), true).await.unwrap();
        let UpstreamResponse::Streaming { mut stream, .. } = resp else { panic!("expected streaming") };
        stream.next().await.unwrap().unwrap();
        let err = stream.next().await.unwrap().expect_err("silence must time out");
        assert!(err.is_timeout());
        assert_eq!(describe_error(&err), "等待上游数据超时, 连接已断开");
    }

    /// The idle limit also covers waiting for the response head (non-streaming upstreams
    /// send nothing until they are done).
    #[tokio::test]
    async fn silent_response_head_times_out() {
        let url = serve_once(|sock| async move {
            // hold the socket open without answering
            let _keep = sock;
            tokio::time::sleep(Duration::from_secs(5)).await;
        })
        .await;
        let client = build_client(Duration::from_millis(200)).unwrap();
        let Err(UpstreamError::Reqwest(err)) =
            send(&client, &url, b"{}".to_vec(), ReqHeaderMap::new(), false).await
        else {
            panic!("expected a timeout error")
        };
        assert!(err.is_timeout());
        assert_eq!(describe_error(&err), "等待上游数据超时, 连接已断开");
    }
}
