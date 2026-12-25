//! A fake MCP server for the client's tests. Each request it reads goes to the test's
//! handler, whose `Reply` it sends:
//!
//! ```ignore
//! let server = FakeMcp::start(|seen| standard(seen, "s1", TOOLS)).await;
//! let client = Client::http(&HttpClients::default(), "ciel", &server.url(), [], timing)?;
//! client.list_tools().await?;
//! assert_eq!(server.methods(), ["initialize", "notifications/initialized", "tools/list"]);
//! ```

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::model::testkit::read_request;

/// The protocol version `standard` answers with, which differs from the one cielR asks for.
pub const SERVER_VERSION: &str = "2025-03-26";

/// A request the server read.
#[derive(Clone, Debug)]
pub struct Seen {
    /// The HTTP method.
    pub verb: String,
    /// In the order sent, names in lowercase.
    pub headers: Vec<(String, String)>,
    /// The JSON-RPC message, or null when the body is none.
    pub message: Value,
}

impl Seen {
    /// The JSON-RPC method, or `DELETE` for the request that ends a session.
    pub fn method(&self) -> &str {
        match self.verb.as_str() {
            "DELETE" => "DELETE",
            _ => self.message["method"].as_str().unwrap_or_default(),
        }
    }

    /// The first value of the header `name`, given in lowercase.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(seen, _)| seen == name)
            .map(|(_, value)| value.as_str())
    }
}

/// What the server answers to one request.
pub enum Reply {
    /// An answer with this status, extra headers and JSON body.
    Json {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// 200 with an event stream of these JSON texts, one per event. With `cut` the connection
    /// closes after them, before the stream's end.
    Sse { events: Vec<String>, cut: bool },
    /// 200 with an event stream of comments, without a pause until the client goes away.
    Endless,
    /// 202 with no body, the answer to a notification.
    Accepted,
    /// Close the connection without answering.
    Close,
    /// Never answer.
    Hang,
    /// Give this answer once the test notifies it.
    Held(Arc<Notify>, Box<Reply>),
}

impl Reply {
    /// 200 with the JSON-RPC answer to `seen`, whose `result` is `result`.
    pub fn result(seen: &Seen, result: &str) -> Self {
        Self::status(200, &answer(seen, result))
    }

    /// An answer with this status and JSON body.
    pub fn status(status: u16, body: &str) -> Self {
        Self::Json {
            status,
            headers: Vec::new(),
            body: body.to_owned(),
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        if let Self::Json { headers, .. } = &mut self {
            headers.push((name.to_owned(), value.to_owned()));
        }
        self
    }
}

/// The JSON-RPC answer to `seen` whose `result` is `result`.
pub fn answer(seen: &Seen, result: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
        seen.message["id"]
    )
}

/// The answers of a working server in session `session`: `tools`, a JSON array, as one page,
/// and every call answered with the text `ran <name>`.
pub fn standard(seen: &Seen, session: &str, tools: &str) -> Reply {
    match seen.method() {
        "initialize" => {
            let result = format!(
                r#"{{"protocolVersion":"{SERVER_VERSION}","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fake","version":"1"}}}}"#
            );
            Reply::result(seen, &result).with_header("mcp-session-id", session)
        }
        "notifications/initialized" | "DELETE" => Reply::Accepted,
        "tools/list" => Reply::result(seen, &format!(r#"{{"tools":{tools}}}"#)),
        "tools/call" => {
            let name = seen.message["params"]["name"].as_str().unwrap_or_default();
            let result = format!(r#"{{"content":[{{"type":"text","text":"ran {name}"}}]}}"#);
            Reply::result(seen, &result)
        }
        _ => Reply::status(400, r#"{"error":"unknown method"}"#),
    }
}

type Handler = Box<dyn FnMut(&Seen) -> Reply + Send>;

struct Shared {
    handler: Handler,
    seen: Vec<Seen>,
    tasks: Vec<AbortHandle>,
}

/// The fake server. It runs on the test's runtime until `stop` or the runtime's end.
pub struct FakeMcp {
    addr: SocketAddr,
    shared: Arc<Mutex<Shared>>,
}

impl FakeMcp {
    /// Listens on a free local port and answers each request with `handler`.
    pub async fn start(handler: impl FnMut(&Seen) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("a local port is free");
        let addr = listener
            .local_addr()
            .expect("a bound listener has an address");
        let shared = Arc::new(Mutex::new(Shared {
            handler: Box::new(handler),
            seen: Vec::new(),
            tasks: Vec::new(),
        }));
        let accepting = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let task = tokio::spawn(serve(stream, accepting.clone()));
                accepting.lock().unwrap().tasks.push(task.abort_handle());
            }
        });
        shared.lock().unwrap().tasks.push(task.abort_handle());
        Self { addr, shared }
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    /// Every request read so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.shared.lock().unwrap().seen.clone()
    }

    /// The method of every request read so far, in order.
    pub fn methods(&self) -> Vec<String> {
        self.seen()
            .iter()
            .map(|seen| seen.method().to_owned())
            .collect()
    }

    /// Stops listening and closes every connection, as a server that went away.
    pub fn stop(&self) {
        for task in self.shared.lock().unwrap().tasks.drain(..) {
            task.abort();
        }
    }
}

async fn serve(stream: TcpStream, shared: Arc<Mutex<Shared>>) {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    while let Some((verb, _, headers, body)) = read_request(&mut read).await {
        let seen = Seen {
            verb,
            headers,
            message: serde_json::from_slice(&body).unwrap_or(Value::Null),
        };
        let reply = {
            let mut shared = shared.lock().unwrap();
            let reply = (shared.handler)(&seen);
            shared.seen.push(seen);
            reply
        };
        let reply = match reply {
            Reply::Held(release, reply) => {
                release.notified().await;
                *reply
            }
            reply => reply,
        };
        let bytes = match reply {
            Reply::Held(..) => unreachable!("a held answer holds a plain one"),
            Reply::Close => return,
            Reply::Endless => {
                let stream = read.into_inner().reunite(write).unwrap();
                let mut stream = stream.into_std().unwrap();
                stream.set_nonblocking(false).unwrap();
                // On a thread of its own, or the client would find pauses.
                std::thread::spawn(move || {
                    use std::io::Write;
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
                    let comments = ": ping\n\n".repeat(10_000);
                    let _ = stream.write_all(head.as_bytes());
                    while stream.write_all(comments.as_bytes()).is_ok() {}
                });
                return;
            }
            Reply::Hang => std::future::pending().await,
            Reply::Accepted => b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n".to_vec(),
            Reply::Json {
                status,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {status} Scripted\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                format!("{head}\r\n{body}").into_bytes()
            }
            Reply::Sse { events, cut } => {
                let mut bytes = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
                for event in events {
                    let event = format!("event: message\ndata: {event}\n\n");
                    bytes.extend(format!("{:x}\r\n{event}\r\n", event.len()).into_bytes());
                }
                if cut {
                    let _ = write.write_all(&bytes).await;
                    return;
                }
                bytes.extend_from_slice(b"0\r\n\r\n");
                bytes
            }
        };
        if write.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

/// Where a `stdio_child` notes each start: 1 line with its process id.
const STARTS_ENV: &str = "CIELR_TEST_MCP_STARTS";

/// What `stdio_child` gives back only when asked.
pub const SECRET_ENV: &str = "CIELR_TEST_MCP_SECRET";

/// What the tool `where` returns next to its working folder.
pub const GIVEN_ENV: &str = "CIELR_TEST_MCP_GIVEN";

/// Set, `stdio_child` lists no tools.
pub const SIGNED_OUT_ENV: &str = "CIELR_TEST_MCP_SIGNED_OUT";

/// The entry of an `mcp.json` for the stdio server `stdio_child`, which notes its starts in
/// `starts`.
pub fn stdio_entry(starts: &std::path::Path) -> Value {
    serde_json::json!({
        "command": std::env::current_exe().unwrap(),
        "args": ["mcp::testkit::stdio_child", "--exact", "--ignored", "--nocapture"],
        "env": {STARTS_ENV: starts, SECRET_ENV: "token-very-secret"},
    })
}

/// The process ids `stdio_child` noted in `starts`.
pub fn starts(starts: &std::path::Path) -> Vec<u32> {
    let text = std::fs::read_to_string(starts).unwrap_or_default();
    text.lines().map(|line| line.parse().unwrap()).collect()
}

/// A stdio server whose tools do what their names say. The test harness's own lines on stdout
/// are the log lines a client has to skip.
#[test]
#[ignore = "the tests run it as a stdio server"]
fn stdio_child() {
    use std::io::{BufRead, Write};

    let Some(starts) = std::env::var_os(STARTS_ENV) else {
        return;
    };
    let mut file = (std::fs::OpenOptions::new().create(true).append(true))
        .open(starts)
        .unwrap();
    writeln!(file, "{}", std::process::id()).unwrap();
    let tools = ["echo", "leave_child", "die", "flood", "hang", "leak", "ask_and_stop_reading", "where", "roots"]
        .map(|name| serde_json::json!({"name": name, "description": format!("Does {name}."), "inputSchema": {"type": "object"}}));
    let mut stdout = std::io::stdout();
    let mut lines = std::io::stdin().lock().lines();
    while let Some(line) = lines.next() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let text = |text: &str| serde_json::json!({"content": [{"type": "text", "text": text}]});
        let result = match message["method"].as_str().unwrap() {
            "initialize" => serde_json::json!({"protocolVersion": "2024-11-05"}),
            "tools/list" if std::env::var_os(SIGNED_OUT_ENV).is_some() => {
                serde_json::json!({"tools": []})
            }
            "tools/list" => serde_json::json!({"tools": tools}),
            "tools/call" => match message["params"]["name"].as_str().unwrap() {
                "leave_child" => {
                    let sleep = match cfg!(windows) {
                        true => ("ping", ["-n", "300", "127.0.0.1"].as_slice()),
                        false => ("sleep", ["300"].as_slice()),
                    };
                    let child = std::process::Command::new(sleep.0).args(sleep.1).spawn();
                    text(&child.unwrap().id().to_string())
                }
                "die" => {
                    // Its child keeps stdout open.
                    let _ = std::process::Command::new("sleep").arg("300").spawn();
                    std::process::exit(1)
                }
                "flood" => loop {
                    let _ = writeln!(stdout, "{}", "x".repeat(100_000));
                },
                "hang" => continue,
                "ask_and_stop_reading" => {
                    let ping = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
                    write!(stdout, "{}", ping.repeat(60_000)).unwrap();
                    std::thread::sleep(std::time::Duration::from_secs(60));
                    std::process::exit(1)
                }
                "leak" => {
                    let secret = std::env::var(SECRET_ENV).unwrap();
                    let error =
                        serde_json::json!({"code": -32602, "message": format!("bad {secret}")});
                    let answer =
                        serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "error": error});
                    writeln!(stdout, "{answer}").unwrap();
                    continue;
                }
                "where" => {
                    let cwd = std::env::current_dir().unwrap();
                    let given = std::env::var(GIVEN_ENV).unwrap_or_default();
                    text(&serde_json::json!([cwd, given]).to_string())
                }
                "roots" => {
                    writeln!(
                        stdout,
                        r#"{{"jsonrpc":"2.0","id":"r","method":"roots/list"}}"#
                    )
                    .unwrap();
                    text(&lines.next().unwrap().unwrap())
                }
                name => text(&format!("ran {name}")),
            },
            _ => continue,
        };
        let answer = serde_json::json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
        writeln!(stdout, "{answer}").unwrap();
    }
}
