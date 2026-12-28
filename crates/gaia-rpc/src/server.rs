//! HTTP and WebSocket (`rpc/jsonrpc/server`).

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts as _, State};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode, header};
use futures_util::{SinkExt as _, StreamExt as _};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rpc::events::ERR_UNSUBSCRIBED;
use rpc::json::{J, go_string};
use rpc::params::{self, Arg};
use rpc::server::{Id, RpcRequest, RpcResponse, parse_requests};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc};

use crate::lenient::Lenient;
use crate::routes::{self, Route};
use crate::{Env, encode};

/// How long a WebSocket client may be silent, how often it is asked for a sign of life,
/// and how long a message to it may take.
const SILENCE: Duration = Duration::from_secs(30);
const PING: Duration = Duration::from_secs(27);
const WRITE: Duration = Duration::from_secs(10);
/// Messages that wait for a WebSocket client.
const WRITE_BUFFER: usize = 200;
const MAX_HEADER: usize = 1 << 20;

/// Go's panic when a client leaves out the arguments.
const NO_ARGS: &str = "reflect: Call with too few input arguments";

pub(crate) async fn serve(listener: TcpListener, env: Arc<Env>) {
    let connections = Arc::new(Semaphore::new(env.config.max_connections));
    loop {
        let Ok(permit) = Arc::clone(&connections).acquire_owned().await else {
            return;
        };
        let (stream, client) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                // Too many open files, for example.
                tracing::warn!(%error, "cannot accept a client");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let app = Router::new().fallback(handle).with_state(Client {
            env: Arc::clone(&env),
            address: client,
        });
        let read_timeout = env.config.read_timeout;
        tokio::spawn(async move {
            let result = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(read_timeout)
                .max_buf_size(MAX_HEADER)
                .serve_connection(
                    TokioIo::new(Lenient::new(stream, permit)),
                    TowerToHyperService::new(app),
                )
                .with_upgrades()
                .await;
            if let Err(error) = result {
                tracing::debug!(%error, %client, "a connection failed");
            }
        });
    }
}

#[derive(Clone)]
struct Client {
    env: Arc<Env>,
    address: SocketAddr,
}

async fn handle(State(client): State<Client>, request: Request<Body>) -> Response<Body> {
    let mut response = client.respond(request).await;
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    let now = now.unwrap_or_default().as_secs();
    let headers = response.headers_mut();
    headers.insert("x-server-time", now.into());
    response
}

fn with_type(status: StatusCode, kind: &'static str, body: impl Into<Body>) -> Response<Body> {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    let kind = HeaderValue::from_static(kind);
    response.headers_mut().insert(header::CONTENT_TYPE, kind);
    response
}

const TEXT: &str = "text/plain; charset=utf-8";

fn json(status: StatusCode, body: String) -> Response<Body> {
    with_type(status, "application/json", body)
}

/// A good answer, which proxies may keep for a day or not at all.
fn answer(body: String, keep: bool) -> Response<Body> {
    let mut response = json(StatusCode::OK, body);
    if keep {
        let day = HeaderValue::from_static("public, max-age=86400");
        response.headers_mut().insert(header::CACHE_CONTROL, day);
    }
    response
}

fn failed(response: &RpcResponse) -> Response<Body> {
    json(StatusCode::INTERNAL_SERVER_ERROR, response.encode())
}

/// Requests in URLs have no ID.
fn no_id() -> Option<Id> {
    Some(Id::Int(-1))
}

/// Decodes one name or value of a query. `None` if it is wrong.
fn unescape(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut out = vec![];
    while let Some(byte) = bytes.next() {
        out.push(match byte {
            b'+' => b' ',
            b'%' => {
                let digit = |byte: Option<u8>| char::from(byte?).to_digit(16);
                let (high, low) = (digit(bytes.next())?, digit(bytes.next())?);
                u8::try_from(high * 16 + low).ok()?
            }
            byte => byte,
        });
    }
    Some(go_string(&out))
}

/// The first value with this name (`url.ParseQuery`). Go ignores wrong pairs.
fn value(query: &str, name: &str) -> Option<String> {
    let mut pairs = query.split('&').filter(|pair| !pair.contains(';'));
    pairs.find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (key, value) = (unescape(key)?, unescape(value)?);
        (key == name).then_some(value)
    })
}

/// The requests in a body. For Go, `null` is one without an ID.
fn requests(body: &str) -> Result<Vec<RpcRequest>, String> {
    if body.trim() == "null" {
        return Ok(vec![]);
    }
    parse_requests(body)
}

/// The first JSON value of a message. Go ignores the rest.
fn first_value(message: &str) -> &str {
    let message = message.trim_start();
    let (mut depth, mut in_text, mut escaped) = (0_usize, false, false);
    for (at, byte) in message.bytes().enumerate() {
        if in_text {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_text = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_text = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                b' ' | b'\t' | b'\r' | b'\n' if depth == 0 => return &message[..at],
                _ => continue,
            }
        }
        if depth == 0 && !in_text {
            return &message[..=at];
        }
    }
    message
}

/// The arguments of a JSON-RPC request.
fn json_args(route: &Route, params: &str) -> Result<Vec<Arg>, String> {
    let (names, types): (Vec<_>, Vec<_>) = route.args.iter().copied().unzip();
    params::json_args(&names, &types, params)
        .map_err(|e| format!("error converting json params to arguments: {e}"))
}

/// The routes, for a browser.
fn list(host: &str) -> Response<Body> {
    let mut page = String::from(
        "<html><body><br>Available endpoints:<br><br>Endpoints that require arguments:<br>",
    );
    for route in routes::ROUTES {
        let args: Vec<_> = (route.args.iter())
            .map(|(name, _)| format!("{name}=_"))
            .collect();
        let link = format!("//{host}/{}?{}", route.name, args.join("&"));
        let _ = write!(page, "<a href=\"{link}\">{link}</a></br>");
    }
    page.push_str("</body></html>");
    with_type(StatusCode::OK, "text/html", page)
}

impl Client {
    async fn respond(&self, request: Request<Body>) -> Response<Body> {
        let config = &self.env.config;
        let (mut parts, body) = request.into_parts();
        let path = parts.uri.path().to_owned();
        if path == "/websocket" {
            return match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                Ok(upgrade) => {
                    let client = self.clone();
                    let upgrade = upgrade.max_message_size(config.max_body);
                    upgrade.on_upgrade(move |socket| client.converse(socket))
                }
                Err(_) => with_type(StatusCode::BAD_REQUEST, TEXT, "Bad Request\n"),
            };
        }

        let body = axum::body::to_bytes(body, config.max_body);
        let body = match tokio::time::timeout(config.read_timeout, body).await {
            Ok(Ok(body)) => body,
            read => {
                let why = if read.is_err() {
                    "i/o timeout"
                } else {
                    "http: request body too large"
                };
                let error = format!("error reading request body: {why}");
                let error = RpcResponse::invalid_request(None, &error);
                let mut response = json(StatusCode::BAD_REQUEST, error.encode());
                let close = HeaderValue::from_static("close");
                response.headers_mut().insert(header::CONNECTION, close);
                return response;
            }
        };
        let body = go_string(&body);
        if body.trim_start().starts_with('[')
            && parse_requests(&body).is_ok_and(|requests| requests.len() > config.max_batch)
        {
            let error = format!(
                "batch request exceeds maximum ({}) allowed number of requests",
                config.max_batch
            );
            let error = RpcResponse::invalid_request(None, &error);
            return answer(error.encode(), false);
        }

        if path == "/" {
            if body.is_empty() {
                let host = parts.headers.get(header::HOST);
                return list(host.and_then(|host| host.to_str().ok()).unwrap_or_default());
            }
            return self.answer_json(&body).await;
        }
        let Some(route) = path.strip_prefix('/').and_then(routes::find) else {
            let mut response = with_type(StatusCode::NOT_FOUND, TEXT, "404 page not found\n");
            let nosniff = HeaderValue::from_static("nosniff");
            let headers = response.headers_mut();
            headers.insert("x-content-type-options", nosniff);
            return response;
        };
        let kind = parts.headers.get(header::CONTENT_TYPE);
        let is_form = [Method::POST, Method::PUT, Method::PATCH].contains(&parts.method)
            && kind.is_some_and(|kind| {
                kind.as_bytes()
                    .starts_with(b"application/x-www-form-urlencoded")
            });
        let form = if is_form { body.as_str() } else { "" };
        let query = parts.uri.query().unwrap_or_default();
        self.answer_uri(route, query, form).await
    }

    /// `makeHTTPHandler`
    async fn answer_uri(&self, route: &'static Route, query: &str, form: &str) -> Response<Body> {
        if route.subscribes() {
            let error = RpcResponse::method_not_found(no_id());
            return json(StatusCode::NOT_FOUND, error.encode());
        }
        let mut args = vec![];
        for (name, kind) in route.args {
            let text = [query, form].map(|pairs| value(pairs, name).unwrap_or_default());
            let text = text.into_iter().find(|text| !text.is_empty());
            args.push(match text {
                None => Arg::Null,
                Some(text) => match params::uri_arg(*kind, &text) {
                    Ok(arg) => arg,
                    Err(e) => {
                        let error = format!("error converting http params to arguments: {e}");
                        return failed(&RpcResponse::invalid_params(no_id(), &error));
                    }
                },
            });
        }
        let keep = route.may_keep(&args);
        match self.call(route, args).await {
            Ok(result) => answer(RpcResponse::ok(no_id(), &result).encode(), keep),
            Err(error) => failed(&RpcResponse::internal(no_id(), &error)),
        }
    }

    /// `makeJSONRPCHandler`
    async fn answer_json(&self, body: &str) -> Response<Body> {
        let requests = match requests(body) {
            Ok(requests) => requests,
            Err(error) => return failed(&RpcResponse::parse_error(&error)),
        };
        let mut keep = true;
        let mut responses = vec![];
        for request in requests {
            // Without an ID, the client does not want an answer, and nothing is done.
            let Some(id) = request.id else { continue };
            let route = routes::find(&request.method).filter(|route| !route.subscribes());
            let Some(route) = route else {
                responses.push(RpcResponse::method_not_found(Some(id)));
                keep = false;
                continue;
            };
            let args = if !request.params.is_empty() {
                json_args(route, &request.params)
            } else if route.args.is_empty() {
                Ok(vec![])
            } else {
                return failed(&RpcResponse::internal(no_id(), NO_ARGS));
            };
            let args = match args {
                Ok(args) => args,
                Err(error) => {
                    responses.push(RpcResponse::invalid_params(Some(id), &error));
                    keep = false;
                    continue;
                }
            };
            keep &= route.may_keep(&args);
            responses.push(match self.call(route, args).await {
                Ok(result) => RpcResponse::ok(Some(id), &result),
                Err(error) => RpcResponse::internal(Some(id), &error),
            });
        }
        let responses: Vec<_> = responses.iter().map(RpcResponse::encode).collect();
        match &responses[..] {
            [] => Response::new(Body::empty()),
            [response] => answer(response.clone(), keep),
            _ => answer(format!("[{}]", responses.join(",")), keep),
        }
    }

    async fn call(&self, route: &'static Route, mut args: Vec<Arg>) -> Result<J, String> {
        if route.name == "broadcast_tx_commit" {
            let tx = match args.pop() {
                Some(Arg::Bytes(tx)) => tx,
                _ => vec![],
            };
            let client = self.address.to_string();
            return self.env.broadcast_tx_commit(&client, tx).await;
        }
        let env = Arc::clone(&self.env);
        tokio::task::spawn_blocking(move || env.call(route.name, &args))
            .await
            .map_err(|e| e.to_string())?
    }

    /// Answers a WebSocket client until it leaves.
    async fn converse(self, socket: WebSocket) {
        let (mut sink, mut stream) = socket.split();
        let (out, mut waiting) = mpsc::channel::<String>(WRITE_BUFFER);
        let mut writer = tokio::spawn(async move {
            let mut ping = tokio::time::interval(PING);
            ping.tick().await;
            loop {
                let message = tokio::select! {
                    text = waiting.recv() => match text {
                        Some(text) => Message::Text(text),
                        None => break,
                    },
                    _ = ping.tick() => Message::Ping(vec![]),
                };
                let sent = tokio::time::timeout(WRITE, sink.send(message)).await;
                if !matches!(sent, Ok(Ok(()))) {
                    return;
                }
            }
            let _ = tokio::time::timeout(WRITE, sink.close()).await;
        });
        let id = self.address.to_string();
        loop {
            let message = tokio::select! {
                _ = &mut writer => break,
                message = tokio::time::timeout(SILENCE, stream.next()) => message,
            };
            let Ok(Some(Ok(message))) = message else {
                break;
            };
            let request = match message {
                Message::Text(text) => text,
                Message::Binary(bytes) => go_string(&bytes),
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => continue,
            };
            if let Some(response) = self.answer_message(&id, &request, &out).await
                && out.send(response.encode()).await.is_err()
            {
                break;
            }
        }
        // It has none if nothing was subscribed. This ends the tasks that hold `out`.
        let _ = self.env.bus.unsubscribe_all(&id);
        drop(out);
        if !writer.is_finished() {
            let _ = writer.await;
        }
    }

    async fn answer_message(
        &self,
        client: &str,
        message: &str,
        out: &mpsc::Sender<String>,
    ) -> Option<RpcResponse> {
        let message = first_value(message);
        // There are no batches here.
        let request = if message.starts_with('[') {
            Err("error unmarshaling request: json: cannot unmarshal array".to_owned())
        } else {
            requests(message)
        };
        let request = match request {
            Ok(requests) => requests.into_iter().next()?,
            Err(error) => {
                let error = error.replace("unexpected end of JSON input", "unexpected EOF");
                return Some(RpcResponse::parse_error(&error));
            }
        };
        let id = Some(request.id?);
        let Some(route) = routes::find(&request.method) else {
            return Some(RpcResponse::method_not_found(id));
        };
        let args = if !request.params.is_empty() {
            json_args(route, &request.params)
        } else if route.args.is_empty() {
            Ok(vec![])
        } else {
            let error = format!("WSJSONRPC: {NO_ARGS}");
            return Some(RpcResponse::internal(no_id(), &error));
        };
        let result = match args {
            Err(error) => Err(error),
            Ok(args) => {
                let query = args.first().map(Arg::str).unwrap_or_default();
                match route.name {
                    "subscribe" => self.subscribe(client, query, id.clone(), out),
                    "unsubscribe" => rpc::query::Query::new(query)
                        .map_err(|e| format!("failed to parse query: {e}"))
                        .and_then(|query| self.env.bus.unsubscribe(client, &query)),
                    "unsubscribe_all" => self.env.bus.unsubscribe_all(client),
                    _ => {
                        return Some(match self.call(route, args).await {
                            Ok(result) => RpcResponse::ok(id, &result),
                            Err(error) => RpcResponse::internal(id, &error),
                        });
                    }
                }
                .map(|()| J::Obj(vec![]))
            }
        };
        Some(match result {
            Ok(result) => RpcResponse::ok(id, &result),
            Err(error) => RpcResponse::internal(id, &error),
        })
    }

    /// Sends the events that match the query to the client, with the ID of its request.
    fn subscribe(
        &self,
        client: &str,
        query: &str,
        id: Option<Id>,
        out: &mpsc::Sender<String>,
    ) -> Result<(), String> {
        let env = &self.env;
        env.check_subscriptions(client)?;
        if query.len() > routes::MAX_QUERY {
            return Err("maximum query length exceeded".into());
        }
        let parsed = rpc::query::Query::new(query);
        let parsed = parsed.map_err(|e| format!("failed to parse query: {e}"))?;
        let buffer = env.config.event_buffer;
        let mut events = env.bus.subscribe(client, parsed, buffer)?;
        let (query, out) = (query.to_owned(), out.clone());
        tokio::spawn(async move {
            loop {
                let reason = tokio::select! {
                    event = events.out.recv() => match event {
                        Some(event) => {
                            let event = encode::event(&query, &event);
                            let event = RpcResponse::ok(id.clone(), &event).encode();
                            // A slow client misses this one.
                            let sent = tokio::time::timeout(WRITE, out.send(event)).await;
                            if matches!(sent, Ok(Err(_))) {
                                return;
                            }
                            continue;
                        }
                        None => (&mut events.cancelled).await,
                    },
                    reason = &mut events.cancelled => reason,
                };
                let reason = reason.unwrap_or_else(|_| "CometBFT exited".into());
                if reason != ERR_UNSUBSCRIBED {
                    let error = format!("subscription was canceled (reason: {reason})");
                    let _ = out.try_send(RpcResponse::server_error(id, &error).encode());
                }
                return;
            }
        });
        Ok(())
    }
}
