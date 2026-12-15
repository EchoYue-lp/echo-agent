//! 企业微信扫码授权登录协议（自建应用 OAuth）。
//!
//! 本模块只构造扫码链接、换取应用 access_token 并读取扫码成员身份。
//! 二维码展示、回调监听、身份绑定与配置提交由应用宿主负责；这里不保存凭据。

use echo_core::error::{ChannelError, ReactError, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::time::Duration;
use url::Url;

const API_ORIGIN: &str = "https://qyapi.weixin.qq.com/";
const LOGIN_ORIGIN: &str = "https://login.work.weixin.qq.com/";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

fn error(message: &str) -> ReactError {
    ReactError::Channel(Box::new(ChannelError::Other(message.into())))
}

/// 普通标识（企业 ID、应用 ID、code、成员 ID）不允许空白与控制字符。
fn valid_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

/// 应用密钥只检查为空与不可见控制字符，不假设其字符集。
fn valid_secret(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

/// 扫码后由 `cgi-bin/auth/getuserinfo` 返回的身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WecomLoginUser {
    pub user_id: Option<String>,
    pub openid: Option<String>,
    pub external_user_id: Option<String>,
}
impl WecomLoginUser {
    /// 企业成员 ID。非企业成员只有 openid / external_userid。
    pub fn member_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct UserInfoResponse {
    #[serde(default)]
    errcode: i64,
    #[serde(default)]
    userid: Option<String>,
    #[serde(default)]
    openid: Option<String>,
    #[serde(default)]
    external_userid: Option<String>,
}

/// 企业微信授权 HTTPS 客户端。生产构造只允许官方 HTTPS 源；
/// 回环夹具由显式测试 feature 开启。
#[derive(Clone)]
pub struct WecomAuthApi {
    client: reqwest::Client,
    api_origin: Url,
    login_origin: Url,
}

impl WecomAuthApi {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            // 授权响应不接受自动跳转，避免把凭据带到其它源。
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| error("企业微信授权客户端不可用"))?;
        Self::with_origins(client, API_ORIGIN, LOGIN_ORIGIN)
    }
    fn with_origins(client: reqwest::Client, api: &str, login: &str) -> Result<Self> {
        Ok(Self {
            client,
            api_origin: Url::parse(api).map_err(|_| error("企业微信接口地址无效"))?,
            login_origin: Url::parse(login).map_err(|_| error("企业微信登录地址无效"))?,
        })
    }
    /// 仅用于本地回环回归；生产构造仍为官方 HTTPS。
    #[cfg(any(test, feature = "channel-test-support"))]
    pub fn for_local_fixture(address: std::net::SocketAddr) -> Result<Self> {
        if !address.ip().is_loopback() {
            return Err(error("企业微信授权夹具需要本地回环地址"));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| error("企业微信授权夹具客户端不可用"))?;
        let origin = format!("http://{address}/");
        Self::with_origins(client, &origin, &origin)
    }

    /// 构造企业微信扫码授权登录链接（自建应用，`login_type=CorpApp`）。
    /// 回调地址必须与本企业应用中登记的可信域名对应。
    pub fn authorize_url(
        &self,
        corp_id: &str,
        agent_id: &str,
        redirect_uri: &str,
        state: &str,
    ) -> Result<String> {
        if !valid_id(corp_id, 64) || !valid_id(agent_id, 64) || !valid_id(state, 128) {
            return Err(error("企业微信授权参数无效"));
        }
        let redirect = Url::parse(redirect_uri).map_err(|_| error("企业微信授权回调地址无效"))?;
        if !matches!(redirect.scheme(), "http" | "https") || redirect.host_str().is_none() {
            return Err(error("企业微信授权回调地址无效"));
        }
        let mut url = self
            .login_origin
            .join("wwlogin/sso/login")
            .map_err(|_| error("企业微信登录地址无效"))?;
        url.query_pairs_mut()
            .append_pair("login_type", "CorpApp")
            .append_pair("appid", corp_id)
            .append_pair("agentid", agent_id)
            .append_pair("redirect_uri", redirect.as_str())
            .append_pair("state", state);
        Ok(url.to_string())
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let mut url = self
            .api_origin
            .join(endpoint)
            .map_err(|_| error("企业微信接口地址无效"))?;
        url.query_pairs_mut().extend_pairs(query.iter().copied());
        let request = self
            .client
            .get(url)
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| error("企业微信接口请求无法构造"))?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|_| error("企业微信接口不可用"))?;
        if !response.status().is_success() {
            return Err(error("企业微信接口返回错误状态"));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err(error("企业微信接口响应超限"));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| error("企业微信接口不可用"))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(error("企业微信接口响应超限"));
        }
        serde_json::from_slice(&bytes).map_err(|_| error("企业微信接口响应无法解析"))
    }

    /// 用扫码回调的 code 换取应用 access_token，并读取扫码人身份。
    pub async fn exchange_code(
        &self,
        corp_id: &str,
        secret: &str,
        code: &str,
    ) -> Result<WecomLoginUser> {
        if !valid_id(corp_id, 64) || !valid_secret(secret) || !valid_id(code, 512) {
            return Err(error("企业微信授权参数无效"));
        }
        let issued: TokenResponse = self
            .get_json(
                "cgi-bin/gettoken",
                &[("corpid", corp_id), ("corpsecret", secret)],
            )
            .await?;
        if issued.errcode != 0 {
            return Err(error("企业微信应用凭据未通过校验"));
        }
        let access_token = issued
            .access_token
            .filter(|value| valid_id(value, 512))
            .ok_or_else(|| error("企业微信未返回应用凭据"))?;
        let info: UserInfoResponse = self
            .get_json(
                "cgi-bin/auth/getuserinfo",
                &[("access_token", &access_token), ("code", code)],
            )
            .await?;
        if info.errcode != 0 {
            return Err(error("企业微信扫码授权未通过校验"));
        }
        let user = WecomLoginUser {
            user_id: info.userid.filter(|value| valid_id(value, 128)),
            openid: info.openid.filter(|value| valid_id(value, 128)),
            external_user_id: info.external_userid.filter(|value| valid_id(value, 128)),
        };
        if user.user_id.is_none() && user.openid.is_none() && user.external_user_id.is_none() {
            return Err(error("企业微信扫码响应缺少身份"));
        }
        Ok(user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corp_login_encodes_callback_and_distinguishes_external_identity()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let client = WecomAuthApi::new()?;
        let callback = "https://example.org/login?from=desktop&lang=zh";
        let login = Url::parse(&client.authorize_url("corp", "123", callback, "state+1")?)?;
        let fields = login
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(login.host_str(), Some("login.work.weixin.qq.com"));
        assert_eq!(
            fields.get("redirect_uri").map(|v| v.as_ref()),
            Some(callback)
        );
        assert_eq!(fields.get("state").map(|v| v.as_ref()), Some("state+1"));
        assert!(
            client
                .authorize_url("corp", "123", "file:///tmp/test", "state")
                .is_err()
        );
        assert!(
            WecomLoginUser {
                user_id: None,
                openid: Some("external".into()),
                external_user_id: None
            }
            .member_id()
            .is_none()
        );
        Ok(())
    }
}
