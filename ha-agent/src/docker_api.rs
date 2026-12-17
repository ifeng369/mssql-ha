//! 从 SQL Server 容器环境变量读取 SA 密码：Linux 优先走 Docker/Podman 兼容 Unix socket HTTP API，失败后回落 docker/podman CLI inspect。
//! 仅读取 MSSQL_SA_PASSWORD / SA_PASSWORD，不记录密码日志；容器无此环境变量时返回 None。

use serde_json::Value;

#[cfg(any(unix, test))]
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[cfg(any(unix, test))]
fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = body.windows(2).position(|w| w == b"\r\n") else {
            if body.is_empty() { break; }
            return Err("chunk 缺少行结束".into());
        };
        let line = std::str::from_utf8(&body[..pos]).map_err(|_| "chunk 长度非法")?;
        let size_str = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| "chunk 长度解析失败")?;
        body = &body[pos + 2..];
        if size == 0 { break; }
        if body.len() < size { return Err("chunk 数据不足".into()); }
        out.extend_from_slice(&body[..size]);
        body = &body[size..];
        if body.starts_with(b"\r\n") { body = &body[2..]; }
    }
    Ok(out)
}

#[cfg(any(unix, test))]
fn parse_http_body(buf: &[u8]) -> Result<Vec<u8>, String> {
    let Some(head_end) = find_header_end(buf) else { return Err("HTTP 响应不完整".into()); };
    let head = String::from_utf8_lossy(&buf[..head_end]);
    let first = head.lines().next().unwrap_or("");
    if !first.contains(" 200") { return Err(format!("Docker API 返回异常：{}", first.trim())); }
    let mut chunked = false;
    let mut content_len: Option<usize> = None;
    for line in head.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else { continue; };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        }
        if key == "content-length" {
            content_len = val.parse::<usize>().ok();
        }
    }
    let body = &buf[head_end + 4..];
    if chunked {
        decode_chunked(body)
    } else if let Some(n) = content_len {
        Ok(body[..body.len().min(n)].to_vec())
    } else {
        Ok(body.to_vec())
    }
}

#[cfg(unix)]
mod unix_api {
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub async fn unix_get_json(socket: &str, path: &str) -> Result<Value, String> {
        let mut stream = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::UnixStream::connect(socket),
        )
        .await
        .map_err(|_| "连接 Docker socket 超时".to_string())?
        .map_err(|e| format!("连接 Docker socket 失败：{}", e))?;
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAccept: application/json\r\n\r\n",
            path
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), stream.write_all(req.as_bytes()))
            .await
            .map_err(|_| "发送 Docker API 请求超时".to_string())?
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > 4 * 1024 * 1024 { return Err("Docker API 响应过大".into()); }
                }
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err("读取 Docker API 响应超时".into()),
            }
        }
        let body = super::parse_http_body(&buf)?;
        serde_json::from_slice(&body).map_err(|e| format!("Docker API JSON 解析失败：{}", e))
    }
}

fn env_password(env: &Value) -> Option<String> {
    for item in env.as_array()? {
        let s = item.as_str()?;
        if let Some(v) = s.strip_prefix("MSSQL_SA_PASSWORD=") {
            if !v.is_empty() { return Some(v.to_string()); }
        }
        if let Some(v) = s.strip_prefix("SA_PASSWORD=") {
            if !v.is_empty() { return Some(v.to_string()); }
        }
    }
    None
}

#[cfg(any(unix, test))]
fn container_has_port(c: &Value, port: u16) -> bool {
    let Some(ports) = c.get("Ports").and_then(|p| p.as_array()) else { return false; };
    ports.iter().any(|p| {
        p.get("PublicPort").and_then(|x| x.as_u64()) == Some(port as u64)
            && p.get("Type").and_then(|x| x.as_str()).map(|t| t.eq_ignore_ascii_case("tcp")).unwrap_or(false)
    })
}

#[cfg(any(unix, test))]
fn looks_like_sql_container(c: &Value) -> bool {
    let mut text = String::new();
    if let Some(img) = c.get("Image").and_then(|x| x.as_str()) { text.push_str(img); text.push(' '); }
    if let Some(names) = c.get("Names").and_then(|x| x.as_array()) {
        for n in names { if let Some(s) = n.as_str() { text.push_str(s); text.push(' '); } }
    }
    let low = text.to_ascii_lowercase();
    low.contains("mssql") || low.contains("sqlserver") || low.contains("sql-server")
}

#[cfg(any(unix, test))]
fn pick_candidates(list: &[Value], port: u16) -> Vec<&Value> {
    let by_port: Vec<&Value> = list.iter().filter(|c| container_has_port(c, port)).collect();
    if !by_port.is_empty() { return by_port; }
    let sql_ones: Vec<&Value> = list.iter().filter(|c| looks_like_sql_container(c)).collect();
    if sql_ones.len() == 1 { sql_ones } else { Vec::new() }
}

#[cfg(unix)]
fn socket_candidates() -> Vec<String> {
    if let Some(s) = std::env::var("DOCKER_SOCKET").ok().filter(|s| !s.trim().is_empty()) {
        return vec![s];
    }
    let mut out = vec![
        "/var/run/docker.sock".to_string(),
        "/run/podman/podman.sock".to_string(),
    ];
    let uid = unsafe { libc::geteuid() };
    let user_socket = format!("/run/user/{}/podman/podman.sock", uid);
    if !out.contains(&user_socket) { out.push(user_socket); }
    out
}

#[cfg(unix)]
async fn socket_password(port: u16) -> Option<String> {
    for socket in socket_candidates() {
        let Ok(list) = unix_api::unix_get_json(&socket, "/containers/json").await else { continue; };
        let Some(arr) = list.as_array() else { continue; };
        for c in pick_candidates(arr, port) {
            let Some(id) = c.get("Id").and_then(|x| x.as_str()) else { continue; };
            let Ok(info) = unix_api::unix_get_json(&socket, &format!("/containers/{}/json", id)).await else { continue; };
            if let Some(pw) = env_password(&info["Config"]["Env"]) { return Some(pw); }
        }
    }
    None
}

async fn cli_inspect_password(port: u16) -> Option<String> {
    let (name, rt) = crate::mssql::container_for_port(port).await?;
    let mut c = tokio::process::Command::new(crate::mssql::runtime_executable(&rt));
    c.args(["inspect", "--format", "{{json .Config.Env}}", &name]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(8), c.output()).await.ok()?.ok()?;
    if !out.status.success() { return None; }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    env_password(&v)
}

/// 读取映射到指定端口的 SQL Server 容器环境变量里的 SA 密码。
/// Linux 优先直连 Docker Unix socket，失败再回落 docker/podman CLI inspect。
pub async fn sql_container_sa_password(port: u16) -> Option<String> {
    #[cfg(unix)]
    {
        if let Some(pw) = socket_password(port).await { return Some(pw); }
    }
    cli_inspect_password(port).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_password_from_env() {
        let env = serde_json::json!(["PATH=/usr/bin", "MSSQL_SA_PASSWORD=Abc123!@#", "OTHER=1"]);
        assert_eq!(env_password(&env).as_deref(), Some("Abc123!@#"));
        let old = serde_json::json!(["SA_PASSWORD=Legacy#1"]);
        assert_eq!(env_password(&old).as_deref(), Some("Legacy#1"));
        assert_eq!(env_password(&serde_json::json!(["A=B"])), None);
    }

    #[test]
    fn picks_container_by_port_then_unique_sql() {
        let list = serde_json::json!([
            {"Id": "a", "Image": "nginx", "Ports": [{"PublicPort": 8080, "Type": "tcp"}]},
            {"Id": "b", "Image": "mcr.microsoft.com/mssql/server:2022-latest", "Ports": [{"PublicPort": 1433, "Type": "tcp"}]}
        ]);
        let arr = list.as_array().unwrap();
        let picked = pick_candidates(arr, 1433);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0]["Id"], "b");

        let host_net = serde_json::json!([
            {"Id": "s", "Image": "mcr.microsoft.com/mssql/server:2022-latest", "Names": ["/sql01"]}
        ]);
        let arr = host_net.as_array().unwrap();
        assert_eq!(pick_candidates(arr, 1433)[0]["Id"], "s");

        let two_sql = serde_json::json!([
            {"Id": "s1", "Image": "mssql/server"},
            {"Id": "s2", "Image": "mssql/server"}
        ]);
        assert!(pick_candidates(two_sql.as_array().unwrap(), 1433).is_empty());
    }

    #[test]
    fn parses_content_length_and_chunked_http() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]";
        assert_eq!(parse_http_body(plain).unwrap(), b"[]");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n[{\"a\"\r\n2\r\n:1\r\n1\r\n}\r\n1\r\n]\r\n0\r\n\r\n";
        let body = parse_http_body(chunked).unwrap();
        assert_eq!(body, b"[{\"a\":1}]");

        let err = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        assert!(parse_http_body(err).is_err());
    }
}
