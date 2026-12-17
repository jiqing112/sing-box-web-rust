// 网络诊断：通过本机 mixed 入站对常用站点发 HTTPS HEAD，返回 HTTP 状态码与总耗时。
// 思路吸取自 Clash-Lite 的「测试」页：单项/批量检查 Apple、Microsoft、Google、
// GitHub、YouTube、Wikipedia，延迟按 <100ms 绿 / <300ms 蓝 / <500ms 黄 / 其余红分级。

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};

use super::{err_json, json_ok, Server};

pub(crate) const SITES: [(&str, &str); 6] = [
    ("Apple", "www.apple.com"),
    ("Microsoft", "www.microsoft.com"),
    ("Google", "www.google.com"),
    ("GitHub", "github.com"),
    ("YouTube", "www.youtube.com"),
    ("Wikipedia", "www.wikipedia.org"),
];

/// 延迟分级：与 Clash-Lite 的 signal 阈值保持一致。
pub(crate) fn tier(ms: u64) -> &'static str {
    if ms < 100 {
        "lime"
    } else if ms < 300 {
        "teal"
    } else if ms < 500 {
        "amber"
    } else {
        "red"
    }
}

/// 按站点名筛选（大小写不敏感）；None 或空表示全部。
fn pick_sites(want: Option<&str>) -> Vec<(&'static str, &'static str)> {
    match want.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(name) => SITES
            .iter()
            .copied()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .collect(),
        None => SITES.to_vec(),
    }
}

/// 经本机 HTTP 代理对 https://host/ 发 HEAD，返回 (状态码, 总耗时毫秒)。
/// 不跟随重定向：3xx 本身也代表站点可达（与 curl --head 行为一致）。
async fn probe(host: &str, port: u16) -> Result<(u16, u64), String> {
    let proxy = reqwest::Proxy::all(&format!("http://127.0.0.1:{port}"))
        .map_err(|_| "无法创建代理客户端".to_string())?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法创建代理客户端".to_string())?;
    let started = Instant::now();
    match client
        .head(format!("https://{host}/"))
        .header("User-Agent", format!("sing-box-panel/{}", crate::api::VERSION))
        .send()
        .await
    {
        Ok(resp) => {
            let code = resp.status().as_u16();
            // 完成的请求耗时不会是 0（与节点测速里 0=超时 的语义区分）
            let ms = (started.elapsed().as_millis() as u64).max(1);
            Ok((code, ms))
        }
        Err(e) => Err(if e.is_timeout() {
            "超时".to_string()
        } else {
            "连接失败".to_string()
        }),
    }
}

impl Server {
    pub(crate) async fn h_diag_sites(
        State(app): State<Arc<Server>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        if let Some(resp) = app.authed(&headers) {
            return resp;
        }
        let want = if body.iter().all(|b| b.is_ascii_whitespace()) {
            None
        } else {
            match serde_json::from_slice::<Value>(&body) {
                Ok(v) => v
                    .get("site")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string()),
                Err(_) => {
                    return err_json(StatusCode::BAD_REQUEST, "bad_request", "无法解析请求体")
                }
            }
        };
        if let Some(name) = want.as_deref() {
            if pick_sites(Some(name)).is_empty() {
                return err_json(StatusCode::BAD_REQUEST, "bad_request", "未知站点");
            }
        }
        let set = app.store.settings();
        let port = if set.mixed_port > 0 {
            set.mixed_port as u16
        } else {
            7890
        };
        let running = app.sup.running();
        let sites = pick_sites(want.as_deref());
        let futs = sites.iter().map(|(name, host)| async move {
            match probe(host, port).await {
                Ok((code, ms)) => json!({
                    "name": name,
                    "host": host,
                    "ok": true,
                    "status": code,
                    "ms": ms,
                    "error": "",
                    "tier": tier(ms),
                }),
                Err(e) => json!({
                    "name": name,
                    "host": host,
                    "ok": false,
                    "status": null,
                    "ms": null,
                    "error": e,
                    "tier": "red",
                }),
            }
        });
        let results = futures_util::future::join_all(futs).await;
        json_ok(json!({"port": port, "running": running, "results": results}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_thresholds() {
        assert_eq!(tier(1), "lime");
        assert_eq!(tier(99), "lime");
        assert_eq!(tier(100), "teal");
        assert_eq!(tier(299), "teal");
        assert_eq!(tier(300), "amber");
        assert_eq!(tier(499), "amber");
        assert_eq!(tier(500), "red");
        assert_eq!(tier(5000), "red");
    }

    #[test]
    fn pick_sites_all_and_single() {
        assert_eq!(pick_sites(None).len(), 6);
        assert_eq!(pick_sites(Some("")).len(), 6);
        let one = pick_sites(Some("github"));
        assert_eq!(one, vec![("GitHub", "github.com")]);
        assert!(pick_sites(Some("unknown")).is_empty());
    }
}
