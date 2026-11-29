use loomd_core::{CoreError, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Run a standards-compliant stdio MCP server (`loomd mcp-bridge`) that proxies JSON-RPC
/// requests over loopback HTTP to a live `loomd` Pi extension bridge instance.
pub async fn run_mcp_bridge_stdio(url: &str, token: &str) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match post_mcp_json(url, token, trimmed).await {
            Ok(body) => {
                let out = body.trim();
                if !out.is_empty() {
                    stdout.write_all(out.as_bytes()).await?;
                    stdout.write_all(b"\n").await?;
                    stdout.flush().await?;
                }
            }
            Err(err) => {
                // If the request had an id, emit a JSON-RPC error response.
                if let Ok(req) = serde_json::from_str::<serde_json::Value>(trimmed)
                    && let Some(id) = req.get("id")
                    && !id.is_null()
                {
                    let err_resp = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": format!("loomd mcp-bridge error: {err}")
                        }
                    });
                    stdout.write_all(err_resp.to_string().as_bytes()).await?;
                    stdout.write_all(b"\n").await?;
                    stdout.flush().await?;
                }
            }
        }
    }
    Ok(())
}

/// Minimal HTTP/1.1 POST client over loopback `TcpStream` (no extra HTTP crate required).
pub async fn post_mcp_json(url: &str, token: &str, body: &str) -> Result<String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| CoreError::Config(format!("invalid loopback MCP URL: {url}")))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };

    let mut stream = TcpStream::connect(host_port).await?;
    let req = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Authorization: Bearer {token}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let raw_str = String::from_utf8_lossy(&raw);
    let Some((headers, resp_body)) = raw_str.split_once("\r\n\r\n") else {
        return Err(CoreError::Protocol {
            provider: "mcp-bridge".to_owned(),
            message: "malformed HTTP response from pi-bridge".to_owned(),
        });
    };

    let status_line = headers.lines().next().unwrap_or_default();
    if !status_line.contains(" 200 ") {
        return Err(CoreError::Protocol {
            provider: "mcp-bridge".to_owned(),
            message: format!("HTTP error from pi-bridge: {status_line}"),
        });
    }

    let is_chunked = headers
        .lines()
        .any(|l| l.to_ascii_lowercase().contains("transfer-encoding: chunked"));
    if is_chunked {
        return Ok(decode_chunked(resp_body));
    }
    Ok(resp_body.to_owned())
}

fn decode_chunked(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some((size_line, after_size)) = rest.split_once("\r\n") {
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if len == 0 || after_size.len() < len {
            break;
        }
        out.push_str(&after_size[..len]);
        rest = after_size[len..].strip_prefix("\r\n").unwrap_or(&after_size[len..]);
    }
    out
}
