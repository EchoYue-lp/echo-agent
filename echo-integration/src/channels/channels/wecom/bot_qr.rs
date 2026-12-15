//! 智能机器人扫码配对。协议对照 @wecom/wecom-openclaw-cli 1.1.1 的
//! dist/utils/qrcode.js。临时查询码、授权链接和密钥只供原生进程使用。
use super::{error, valid};
use echo_core::error::Result;
use serde::Deserialize;
use std::time::Duration;
use url::Url;

const ORIGIN: &str = "https://work.weixin.qq.com/ai/qc/";
const LIMIT: usize = 64 * 1024;
pub const LIFETIME: Duration = Duration::from_secs(300);
pub const POLL_INTERVAL: Duration = Duration::from_secs(3);

pub struct BotQrApi {
    client: reqwest::Client,
    origin: Url,
}

pub struct Challenge {
    scode: String,
    url: String,
}

impl Challenge {
    pub fn qr_content(&self) -> &str {
        &self.url
    }
}

pub enum Progress {
    Waiting,
    Scanned,
    Expired,
    Cancelled,
    Authorized { bot_id: String, secret: String },
}

#[derive(Deserialize)]
struct Envelope<T> {
    errcode: Option<i64>,
    data: T,
}

#[derive(Deserialize)]
struct Generated {
    scode: String,
    auth_url: String,
}

#[derive(Deserialize)]
struct Query {
    status: String,
    bot_info: Option<BotInfo>,
}

#[derive(Deserialize)]
struct BotInfo {
    botid: String,
    secret: String,
}

impl BotQrApi {
    pub fn new() -> Result<Self> {
        Self::build(ORIGIN, true)
    }

    #[cfg(any(test, feature = "channel-test-support"))]
    pub fn for_local_fixture(address: std::net::SocketAddr) -> Result<Self> {
        if !address.ip().is_loopback() {
            return Err(error("扫码测试仅允许本地地址"));
        }
        Self::build(&format!("http://{address}/ai/qc/"), false)
    }

    fn build(origin: &str, https_only: bool) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .https_only(https_only)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12));
        if !https_only {
            builder = builder.no_proxy();
        }
        Ok(Self {
            client: builder
                .build()
                .map_err(|_| error("无法初始化企业微信扫码"))?,
            origin: Url::parse(origin).map_err(|_| error("企业微信扫码地址无效"))?,
        })
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
    ) -> Result<T> {
        let url = self
            .origin
            .join(endpoint)
            .map_err(|_| error("企业微信扫码地址无效"))?;
        // 不传播 reqwest 错误或远端文本，其中可能含 scode 或登录凭据。
        let mut response = self
            .client
            .get(url)
            .query(params)
            .send()
            .await
            .map_err(|_| error("无法访问企业微信扫码服务"))?;
        if !response.status().is_success() {
            return Err(error("企业微信扫码服务暂不可用"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| error("无法读取扫码结果"))?
        {
            if chunk.len() > LIMIT.saturating_sub(bytes.len()) {
                return Err(error("企业微信扫码响应超限"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let result: Envelope<T> =
            serde_json::from_slice(&bytes).map_err(|_| error("企业微信扫码响应无效"))?;
        if result.errcode.is_some_and(|code| code != 0) {
            return Err(error("企业微信拒绝了扫码请求"));
        }
        Ok(result.data)
    }

    pub async fn generate(&self) -> Result<Challenge> {
        let platform = match std::env::consts::OS {
            "macos" => "1",
            "windows" => "2",
            "linux" => "3",
            _ => "0",
        };
        let generated: Generated = self
            .get("generate", &[("source", "wecom-cli"), ("plat", platform)])
            .await?;
        let url = Url::parse(&generated.auth_url).map_err(|_| error("扫码链接无效"))?;
        let mut codes = url.query_pairs().filter(|(name, _)| name == "s");
        if !valid(&generated.scode)
            || generated.auth_url.len() > 2048
            || url.scheme() != "https"
            || url.host_str() != Some("work.weixin.qq.com")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/ai/qc/c"
            || url.fragment().is_some()
            || !codes.next().is_some_and(|(_, s)| s == generated.scode)
            || codes.next().is_some()
        {
            return Err(error("企业微信扫码链接与本次请求不符"));
        }
        Ok(Challenge {
            scode: generated.scode,
            url: generated.auth_url,
        })
    }

    pub async fn query(&self, challenge: &Challenge) -> Result<Progress> {
        let data: Query = self
            .get("query_result", &[("scode", &challenge.scode)])
            .await?;
        match data.status.as_str() {
            "success" => {
                let bot = data
                    .bot_info
                    .filter(|b| valid(&b.botid) && valid(&b.secret))
                    .ok_or_else(|| error("扫码结果缺少有效机器人凭据"))?;
                Ok(Progress::Authorized {
                    bot_id: bot.botid,
                    secret: bot.secret,
                })
            }
            "scan" | "scanned" | "confirming" => Ok(Progress::Scanned),
            "expired" | "expire" | "timeout" => Ok(Progress::Expired),
            "cancel" | "cancelled" | "canceled" | "reject" | "rejected" | "denied" => {
                Ok(Progress::Cancelled)
            }
            "failed" | "error" | "" => Err(error("企业微信扫码未完成")),
            // 官方工具只认 success，其余中间状态继续等待，截止时间由调用者统一约束。
            _ => Ok(Progress::Waiting),
        }
    }
}
