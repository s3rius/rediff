//! The app's HTTP client for gpui's remote asset loads — the avatars
//! the comment rows fetch ride it. GPUI's `App` stands a null client by
//! default and every remote load fails against it, so the app replaces
//! it at launch with this reqwest-backed one: the same HTTP stack the
//! core crate's GitHub client and the language-server downloads
//! already ride.

use std::sync::Arc;

use gpui_kit::http_client::{self, AsyncBody, HttpClient, Inner, RequestTimeout};

/// The client every gpui remote asset load rides: a reqwest `Client`
/// behind gpui's [`HttpClient`] trait.
///
/// The client's futures ride a runtime of the client's own: gpui polls
/// asset loads on its dispatcher threads, where no tokio runtime
/// stands — a reqwest future polled there finds no reactor and the
/// network panics. `send` therefore hands the future to this runtime —
/// its own thread drives it — and awaits the answer over a channel, so
/// whichever thread polls the future, the network never touches it.
#[derive(Debug)]
pub struct ReqwestHttpClient {
    client: reqwest::Client,
    runtime: Arc<tokio::runtime::Runtime>,
    user_agent: http_client::http::HeaderValue,
}

impl ReqwestHttpClient {
    /// The client: reqwest with the app's user agent and redirects
    /// followed up to a sane limit, over a runtime of one thread — the
    /// asset loads are few and small, and one thread drives them all.
    /// GPUI weighs redirects per request, but reqwest per client —
    /// gpui's only remote-asset consumer asks for every redirect
    /// followed, which the client's own policy covers; a build failure
    /// is a broken TLS stack, fatal like the runtime's.
    #[must_use]
    pub fn new() -> Self {
        let user_agent = http_client::http::HeaderValue::from_static(concat!(
            "rediff/",
            env!("CARGO_PKG_VERSION")
        ));
        let client = reqwest::Client::builder()
            .user_agent(user_agent.clone())
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .expect("the HTTP client builds");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("the HTTP client's runtime builds");
        Self {
            client,
            runtime: Arc::new(runtime),
            user_agent,
        }
    }
}

impl Default for ReqwestHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient for ReqwestHttpClient {
    fn user_agent(&self) -> Option<&http_client::http::HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&http_client::Url> {
        // reqwest reads the proxy environment variables itself.
        None
    }

    fn send(
        &self,
        req: http_client::http::Request<AsyncBody>,
    ) -> futures::future::BoxFuture<'static, anyhow::Result<http_client::http::Response<AsyncBody>>>
    {
        // The future outlives the call (`'static`), so the handles ride
        // into it — reqwest's `Client` clones as an `Arc` bump. The
        // request is handed to the client's runtime, whose own thread
        // drives it; the answer travels back over the channel. A caller
        // that drops the future first cancels the wait — the request
        // finishes on its own and the send finds no receiver.
        let client = self.client.clone();
        let runtime = self.runtime.clone();
        let (tx, rx) = futures::channel::oneshot::channel();
        runtime.spawn(async move {
            let _ = tx.send(fetch(client, req).await);
        });
        Box::pin(async move {
            rx.await
                .map_err(|_| anyhow::anyhow!("the HTTP request was cancelled"))?
        })
    }
}

/// One request's trip: gpui's request parts onto a reqwest builder —
/// the deadline rides as the request's own timeout — and the answer
/// back as gpui's shapes.
async fn fetch(
    client: reqwest::Client,
    req: http_client::http::Request<AsyncBody>,
) -> anyhow::Result<http_client::http::Response<AsyncBody>> {
    let (parts, body) = req.into_parts();
    // reqwest takes the address as a string or parsed URL — gpui's
    // request carries it as http's own URI shape, which displays back
    // to the same address.
    let mut builder = client
        .request(parts.method, parts.uri.to_string())
        .headers(parts.headers);
    if let Some(RequestTimeout(timeout)) = parts.extensions.get::<RequestTimeout>() {
        builder = builder.timeout(*timeout);
    }
    let response = builder.body(body_to_reqwest(body)?).send().await?;
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.bytes().await?;
    let mut answer = http_client::http::Response::builder()
        .status(status.as_u16())
        .body(AsyncBody::from_bytes(bytes))?;
    *answer.headers_mut() = headers;
    Ok(answer)
}

/// gpui's request body as reqwest's: the empty body as an empty one,
/// the in-memory body read out whole, the streaming body wrapped as a
/// byte stream — the three shapes [`Inner`] carries.
fn body_to_reqwest(body: AsyncBody) -> anyhow::Result<reqwest::Body> {
    match body.0 {
        Inner::Empty => Ok(reqwest::Body::default()),
        Inner::Bytes(mut cursor) => {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut cursor, &mut bytes)?;
            Ok(reqwest::Body::from(bytes))
        }
        Inner::AsyncReader(mut reader) => {
            // The reader becomes a stream of chunks: reqwest wraps
            // streams as request bodies. The buffer rides the closure —
            // the poll reads into it piece by piece, never holding two
            // chunks at once.
            let mut buffer = [0u8; 8192];
            let stream = futures::stream::poll_fn(move |cx| {
                match reader.as_mut().poll_read(cx, &mut buffer) {
                    std::task::Poll::Ready(Ok(0)) => std::task::Poll::Ready(None),
                    std::task::Poll::Ready(Ok(n)) => std::task::Poll::Ready(Some(Ok(
                        bytes::Bytes::copy_from_slice(&buffer[..n]),
                    ))),
                    std::task::Poll::Ready(Err(err)) => std::task::Poll::Ready(Some(Err(err))),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            });
            Ok(reqwest::Body::wrap_stream(stream))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    /// gpui's response body read out whole.
    fn read_body(body: &mut AsyncBody) -> Vec<u8> {
        let mut out = Vec::new();
        futures::executor::block_on(futures::AsyncReadExt::read_to_end(body, &mut out))
            .expect("the body reads");
        out
    }

    /// The runtime reqwest's client drives itself from: the socket
    /// tests block on it from a plain test thread.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the runtime builds")
    }

    /// The client builds against the system certificate store, and its
    /// user agent names the app — GitHub's endpoints answer without
    /// one, but a named client is a polite one.
    #[test]
    fn the_client_builds_and_names_the_app() {
        let client = ReqwestHttpClient::new();
        assert_eq!(
            client.user_agent().and_then(|agent| agent.to_str().ok()),
            Some(concat!("rediff/", env!("CARGO_PKG_VERSION"))),
        );
    }

    /// A request travels the adapter end to end: the local listener
    /// stands in for the remote host, the empty body rides as gpui's
    /// image loads send it, and the answer comes back as gpui's
    /// shapes — the status, the headers, and the body read out whole.
    #[test]
    fn a_request_travels_and_the_answer_comes_back() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the listener binds");
        let addr = listener.local_addr().expect("the listener's address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the connection lands");
            // The request head rides in; the answer goes out: a small
            // image's worth of bytes under a known length.
            let mut head = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut head);
            let body = b"avatar bytes";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\ncontent-type: image/png\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(body);
        });

        let client = ReqwestHttpClient::new();
        let request = http_client::http::Request::builder()
            .uri(format!("http://{addr}/avatar.png"))
            .body(AsyncBody::default())
            .expect("the request builds");
        let response = runtime()
            .block_on(client.send(request))
            .expect("the answer lands");
        server.join().expect("the listener thread finishes");

        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .map(|value| value.to_str().unwrap_or("")),
            Some("image/png"),
        );
        let mut body = response.into_body();
        assert_eq!(read_body(&mut body), b"avatar bytes");
    }

    /// The in-memory body rides out whole: the listener echoes the
    /// request's body back, and the answer carries every byte the
    /// posted payload stood with.
    #[test]
    fn the_in_memory_body_rides_out_whole() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the listener binds");
        let addr = listener.local_addr().expect("the listener's address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("the connection lands");
            // Read the request head to its end, then exactly the
            // declared body — and answer with the body itself.
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while stream.read(&mut byte).expect("the head reads") == 1 {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .expect("the request carries a length");
            let mut body = vec![0u8; length];
            std::io::Read::read_exact(&mut stream, &mut body).expect("the body reads");
            let response = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(&body);
        });

        let client = ReqwestHttpClient::new();
        let request = http_client::http::Request::builder()
            .method("POST")
            .uri(format!("http://{addr}/echo"))
            .body(AsyncBody::from("posted payload".to_owned()))
            .expect("the request builds");
        let response = runtime()
            .block_on(client.send(request))
            .expect("the answer lands");
        server.join().expect("the listener thread finishes");

        let mut body = response.into_body();
        assert_eq!(read_body(&mut body), b"posted payload");
    }
}
