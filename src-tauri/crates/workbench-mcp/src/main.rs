mod protocol;

use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

const DEFAULT_HTTP_PORT: u16 = 48123;
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4096;
const MAX_CHUNK_TRAILERS: usize = 64;

enum Mode {
    Stdio,
    Http {
        host: String,
        port: u16,
        token: Option<String>,
    },
    Version,
    ConfigSnippets {
        port: u16,
    },
    Help,
}

fn parse_args() -> Result<Mode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut http = false;
    let mut host = "127.0.0.1".to_string();
    let mut port = DEFAULT_HTTP_PORT;
    let mut token = std::env::var("WORKBENCH_MCP_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut snippets = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--http" => http = true,
            "--stdio" => http = false,
            "--version" | "-v" | "-V" => return Ok(Mode::Version),
            "--help" | "-h" => return Ok(Mode::Help),
            "--config-snippets" => snippets = true,
            "--host" => {
                i += 1;
                host = args
                    .get(i)
                    .ok_or_else(|| "Missing value for --host".to_string())?
                    .clone();
            }
            "--port" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "Missing value for --port".to_string())?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port: {}", raw))?;
            }
            "--token" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "Missing value for --token".to_string())?;
                token = if raw.trim().is_empty() {
                    None
                } else {
                    Some(raw.trim().to_string())
                };
            }
            other => return Err(format!("Unknown argument: {}", other)),
        }
        i += 1;
    }

    if snippets {
        return Ok(Mode::ConfigSnippets { port });
    }
    if http {
        Ok(Mode::Http { host, port, token })
    } else {
        Ok(Mode::Stdio)
    }
}

fn run_stdio() -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("stdin read error: {}", e))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                writeln!(out, "{}", err).map_err(|we| format!("stdout write error: {}", we))?;
                out.flush().map_err(|we| format!("stdout flush error: {}", we))?;
                continue;
            }
        };

        if let Some(resp) = protocol::handle_message(&msg) {
            let serialized = serde_json::to_string(&resp)
                .map_err(|e| format!("serialize error: {}", e))?;
            writeln!(out, "{}", serialized).map_err(|e| format!("stdout write error: {}", e))?;
            out.flush().map_err(|e| format!("stdout flush error: {}", e))?;
        }
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        status,
        content_type,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_len: usize,
) -> Result<Option<String>, &'static str> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take((max_len + 1) as u64)
        .read_line(&mut line)
        .map_err(|_| "Incomplete chunk header line")?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > max_len {
        return Err("Chunk header line too long");
    }
    Ok(Some(line))
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, &'static str> {
    let mut body = Vec::new();
    loop {
        let Some(size_line) = read_bounded_line(reader, MAX_CHUNK_LINE_BYTES)? else {
            return Err("Unexpected EOF in chunked body");
        };
        let hex = size_line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(hex, 16).map_err(|_| "Invalid chunk size")?;
        if chunk_len == 0 {
            // Drain optional trailing headers up to the blank line
            let mut trailer_count = 0usize;
            loop {
                let Some(trailer) = read_bounded_line(reader, MAX_CHUNK_LINE_BYTES)? else {
                    return Err("Unexpected EOF in chunked trailer");
                };
                if trailer.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
                trailer_count += 1;
                if trailer_count > MAX_CHUNK_TRAILERS {
                    return Err("Too many chunk trailers");
                }
            }
            break;
        }
        if body.len().saturating_add(chunk_len) > max_bytes {
            return Err("Request body too large");
        }
        let start = body.len();
        body.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|_| "Incomplete chunk data")?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|_| "Missing CRLF after chunk")?;
        if &crlf != b"\r\n" {
            return Err("Invalid chunk terminator");
        }
    }
    Ok(body)
}

fn handle_http_conn(mut stream: TcpStream, required_token: Option<&str>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));

    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.trim().is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");

    let mut content_length: usize = 0;
    let mut is_chunked = false;
    let mut auth_header: Option<String> = None;
    let mut header_count = 0usize;
    loop {
        if header_count > 128 {
            write_http_response(&mut stream, "400 Bad Request", "application/json", r#"{"error":"Too many headers"}"#);
            return;
        }
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        header_count += 1;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if key == "authorization" {
                auth_header = Some(val.to_string());
            }
        }
    }

    if path == "/health" && method == "GET" {
        write_http_response(
            &mut stream,
            "200 OK",
            "application/json",
            &format!(
                r#"{{"status":"ok","name":"{}","version":"{}"}}"#,
                protocol::SERVER_NAME,
                protocol::SERVER_VERSION
            ),
        );
        return;
    }

    if path != "/mcp" {
        write_http_response(&mut stream, "404 Not Found", "application/json", r#"{"error":"Not found. Use POST /mcp or GET /health."}"#);
        return;
    }

    if let Some(expected) = required_token {
        let provided = auth_header
            .as_deref()
            .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
            .map(str::trim)
            .unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            write_http_response(
                &mut stream,
                "401 Unauthorized",
                "application/json",
                r#"{"error":"Unauthorized: missing or invalid Bearer token"}"#,
            );
            return;
        }
    }

    if method == "OPTIONS" {
        write_http_response(&mut stream, "204 No Content", "text/plain", "");
        return;
    }

    if method != "POST" {
        write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "application/json",
            r#"{"error":"Use POST /mcp with JSON-RPC 2.0 body"}"#,
        );
        return;
    }

    let body = if is_chunked {
        match read_chunked_body(&mut reader, MAX_HTTP_BODY_BYTES) {
            Ok(b) => b,
            Err("Request body too large") => {
                write_http_response(
                    &mut stream,
                    "413 Payload Too Large",
                    "application/json",
                    r#"{"error":"Request body too large"}"#,
                );
                return;
            }
            Err(msg) => {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    &format!(r#"{{"error":"{}"}}"#, msg),
                );
                return;
            }
        }
    } else {
        if content_length > MAX_HTTP_BODY_BYTES {
            write_http_response(
                &mut stream,
                "413 Payload Too Large",
                "application/json",
                r#"{"error":"Request body too large"}"#,
            );
            return;
        }
        let mut b = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut b).is_err() {
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "application/json",
                r#"{"error":"Incomplete request body"}"#,
            );
            return;
        }
        b
    };

    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let err = serde_json::json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {}", e) }
            });
            write_http_response(&mut stream, "400 Bad Request", "application/json", &err.to_string());
            return;
        }
    };

    if let Some(batch) = msg.as_array() {
        let mut responses = Vec::new();
        for item in batch {
            if let Some(r) = protocol::handle_message(item) {
                responses.push(r);
            }
        }
        if responses.is_empty() {
            write_http_response(&mut stream, "202 Accepted", "application/json", "");
        } else {
            let payload = serde_json::to_string(&responses).unwrap_or_else(|_| "[]".to_string());
            write_http_response(&mut stream, "200 OK", "application/json", &payload);
        }
    } else if let Some(resp) = protocol::handle_message(&msg) {
        let payload = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
        write_http_response(&mut stream, "200 OK", "application/json", &payload);
    } else {
        write_http_response(&mut stream, "202 Accepted", "application/json", "");
    }
}

fn run_http(host: &str, port: u16, token: Option<String>) -> Result<(), String> {
    if !is_loopback_host(host) && token.is_none() {
        return Err(
            "Refusing to bind non-loopback address without --token (or WORKBENCH_MCP_TOKEN)."
                .to_string(),
        );
    }
    let addr = format!("{}:{}", host, port);
    let listener =
        TcpListener::bind(&addr).map_err(|e| format!("Failed binding {}: {}", addr, e))?;
    eprintln!(
        "workbench-mcp {} listening on http://{}/mcp (auth: {})",
        protocol::SERVER_VERSION,
        addr,
        if token.is_some() { "bearer token" } else { "none (loopback only)" }
    );

    for stream in listener.incoming().flatten() {
        let tok = token.clone();
        std::thread::spawn(move || {
            handle_http_conn(stream, tok.as_deref());
        });
    }
    Ok(())
}

fn main() {
    let mode = match parse_args() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };

    match mode {
        Mode::Version => {
            println!("workbench-mcp {}", protocol::SERVER_VERSION);
        }
        Mode::Help => {
            println!(
                "workbench-mcp {}\n\nUsage:\n  workbench-mcp [OPTIONS]\n\nOptions:\n  --stdio                 Run MCP over stdin/stdout (default; Claude, Gemini, Codex)\n  --http                  Run MCP over Streamable HTTP POST /mcp (ChatGPT / remote)\n  --host <addr>           HTTP bind host (default: 127.0.0.1)\n  --port <port>           HTTP port (default: {})\n  --token <secret>        Bearer token for HTTP mode (or WORKBENCH_MCP_TOKEN env)\n  --config-snippets       Print ready-to-paste client configs as JSON\n  -v, --version           Print version\n  -h, --help              Print this help",
                protocol::SERVER_VERSION,
                DEFAULT_HTTP_PORT
            );
        }
        Mode::ConfigSnippets { port } => {
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| "workbench-mcp".to_string());
            let snippets = protocol::config_snippets(&exe, port);
            println!("{}", serde_json::to_string_pretty(&snippets).unwrap_or_default());
        }
        Mode::Stdio => {
            if let Err(e) = run_stdio() {
                eprintln!("workbench-mcp error: {}", e);
                std::process::exit(1);
            }
        }
        Mode::Http { host, port, token } => {
            if let Err(e) = run_http(&host, port, token) {
                eprintln!("workbench-mcp error: {}", e);
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn decodes_chunked_body_and_enforces_size_limit() {
        let raw = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let mut reader = BufReader::new(Cursor::new(raw.as_slice()));
        let body = read_chunked_body(&mut reader, 64).unwrap();
        assert_eq!(body, b"hello world");

        let mut reader2 = BufReader::new(Cursor::new(raw.as_slice()));
        assert_eq!(
            read_chunked_body(&mut reader2, 8).unwrap_err(),
            "Request body too large"
        );

        let long_size_line = format!("5;{}\r\nhello\r\n0\r\n\r\n", "a".repeat(MAX_CHUNK_LINE_BYTES));
        let mut reader3 = BufReader::new(Cursor::new(long_size_line.as_bytes()));
        assert_eq!(
            read_chunked_body(&mut reader3, 64).unwrap_err(),
            "Chunk header line too long"
        );

        let mut many_trailers = String::from("5\r\nhello\r\n0\r\n");
        for i in 0..=MAX_CHUNK_TRAILERS {
            many_trailers.push_str(&format!("X-T{}: v\r\n", i));
        }
        many_trailers.push_str("\r\n");
        let mut reader4 = BufReader::new(Cursor::new(many_trailers.as_bytes()));
        assert_eq!(
            read_chunked_body(&mut reader4, 64).unwrap_err(),
            "Too many chunk trailers"
        );

        let eof_trailer = b"5\r\nhello\r\n0\r\nX-A: 1\r\n";
        let mut reader5 = BufReader::new(Cursor::new(eof_trailer.as_slice()));
        assert_eq!(
            read_chunked_body(&mut reader5, 64).unwrap_err(),
            "Unexpected EOF in chunked trailer"
        );
    }
}
